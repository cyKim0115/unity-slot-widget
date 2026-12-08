/**
 * The small widget's page (mini.html; the window is src-tauri/src/mini.rs). It stands in for the
 * main window while the close box is set to 「작은 위젯으로」: only the slots whose editor is open,
 * one row each, under a title line. A row unfolds when its editor opens and folds away when it
 * closes, so the card grows and shrinks smoothly; with no editor open one row says the slots are
 * empty and the widget stays on screen. Only before the first read does the window stay hidden; it
 * then shows (without taking the focus) and the card fades in.
 *
 * - Draws at once when the mode starts: the window is made ahead (mini.rs `prepare`) and the last
 *   slot document the app read is drawn first (`mini_cached`), then read again behind it; a
 *   document the main page reads meanwhile arrives as `mini-dashboard`.
 * - Refreshes like the main page, with `-Git basic` only: every `startingSecs` while an editor is
 *   starting, else every `idleSecs`, and at once on a quick signal (signals.rs sends them here while
 *   the mode is on, also while this window is hidden). A read refused because another one runs
 *   (`busy`, the main page's) is tried again after BUSY_RETRY_MS.
 * - Reports the height it needs (`mini_layout`); Rust sizes, places, shows or hides the window and
 *   says which edge it keeps. The card lines up against that edge, so it grows and shrinks away
 *   from it and the other rows stay where they are on screen. The window is never resized frame by
 *   frame (WebView2 stutters): it takes its new height at once before the card grows (the room
 *   outside the card is transparent) and after it has shrunk; the card's height is what animates
 *   (SIZE_MS, none with reduced motion).
 * - The button at the top right brings the main window back on one press. On the card itself one
 *   press opens nothing: a double press does, with that row's slot selected (none from the title
 *   line). Dragging moves the widget; a press on the button never starts a drag or half a double press.
 * - The margin around the card is the resize border, as on the main window (src/shell/frame.ts).
 *   Rust keeps the window at least as tall as the content and remembers a height dragged above it
 *   as a floor (mini.rs `Sizes`); the card stretches to the floor (`applyFloor`), and the height
 *   reported here is always the content's own, never the stretched card's.
 * - A right press opens a native menu (it may reach past this small window): on a slot row, bring
 *   its Unity window to the front, open its folder, open it in Explorer and its log, like the main
 *   window's slot menu; elsewhere, keep the widget on top (`miniOnTop`). One menu at a time: a
 *   right press while one is being made or is up does nothing (`menuBusy`).
 *
 * Browser preview: http://localhost:1431/mini.html?sample=dashboard (backend.ts stands in for Rust;
 * the page draws itself 288 px wide). `?only=<slot>,<slot>` lists only those slots, and
 * `miniPreview.only([...])` in the console changes that, to watch rows come and go.
 */
import { CheckMenuItem, Menu, MenuItem, PredefinedMenuItem } from "@tauri-apps/api/menu";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { receiveAliases } from "../aliases";
import { call, inTauri, on } from "../backend";
import { formatDuration, resolveLang, setLang, t } from "../i18n";
import { elapsedSince, nowFor } from "../model";
import { getSettings, patchSettings, receiveSettings } from "../settings";
import { CURSORS, edgeAt, type ResizeEdge } from "../shell/frame";
import { initTheme } from "../shell/theme";
import type { Dashboard, DashboardResult, OpenTarget, Slot, WidgetSettings } from "../types";
import { checkSchema, emptyRow, errorRow, miniRow, openSlots, rowKey, rowSignature, usableCache, type Cached } from "./rows";

const STARTING_CAP_MS = 5 * 60_000;
/** Every size change: rows unfolding and folding, a row drawn at another height, the card coming and going. */
const SIZE_MS = 200;
/** One curve for rows that come and go together, so the card's height moves in one direction. */
const SIZE_EASING = "cubic-bezier(0.2, 0, 0, 1)";
const BUSY_RETRY_MS = 1000;
/** Width the preview draws (src-tauri/src/mini.rs WIDTH: the card and its margin). */
const PREVIEW_WIDTH = 304;

interface Placement {
  shown: boolean;
  anchor: "top" | "bottom";
  /** A height a person dragged the window to above the content, logical px (0: none). */
  floor?: number;
}

const card = document.getElementById("mini-card") as HTMLDivElement;
const list = document.getElementById("mini-list") as HTMLUListElement;
const head = document.getElementById("mini-head") as HTMLElement;
const title = document.getElementById("mini-title") as HTMLSpanElement;
const expand = document.getElementById("mini-expand") as HTMLButtonElement;
const theme = initTheme();
const reduced = matchMedia("(prefers-reduced-motion: reduce)");

let active = false;
let doc: Dashboard | null = null;
let receivedAt = 0;
let failed = false;
/** The last read was refused because another one ran: try again soon. */
let busy = false;
let running = false;
let again = false;
let timer: number | undefined;
let signalTimer: number | undefined;
/** The window is on screen, its content this tall (logical px; the window may be taller, `floor`). */
let shown = false;
let height = 0;
/** A height a person dragged the window to above the content (logical px, 0: none). */
let floor = 0;
/** Rows on screen by key; a row that is leaving is no longer here. */
const rows = new Map<string, HTMLElement>();
const signatures = new WeakMap<HTMLElement, string>();
/** One update at a time (an animation may still be playing when the next refresh lands). */
let queue: Promise<void> = Promise.resolve();
/** Browser preview: only these slots (null: all). */
let previewOnly: Set<string> | null = null;

const sleep = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));
const motion = () => !reduced.matches && !document.hidden;

// ---------------------------------------------------------------- settings

function applySettings() {
  const s = getSettings();
  setLang(resolveLang(s.language));
  theme.apply(s.theme, s.themeDurationMs);
  title.textContent = t("mini.title");
  expand.title = t("mini.expand");
  expand.setAttribute("aria-label", t("mini.expand"));
  list.setAttribute("aria-label", t("mini.label"));
  document.title = t("mini.label");
  document.body.title = t("mini.hint");
}

async function reloadSettings() {
  const [settings, aliases] = await Promise.all([
    call<WidgetSettings>("get_settings").catch(() => null),
    call<Record<string, string>>("get_project_aliases").catch(() => null),
  ]);
  receiveSettings(settings);
  receiveAliases(aliases);
  applySettings();
}

// ---------------------------------------------------------------- refresh

function anyStarting(): boolean {
  const now = nowFor(doc, receivedAt);
  return (doc?.slots ?? []).some((s) => {
    if (s.editor?.state !== "starting") return false;
    const ms = elapsedSince(s.editor.startedAt, now);
    return ms === null || ms < STARTING_CAP_MS;
  });
}

function schedule() {
  window.clearTimeout(timer);
  if (!active) return;
  const s = getSettings();
  const ms = busy ? BUSY_RETRY_MS : (anyStarting() ? s.startingSecs : s.idleSecs) * 1000;
  timer = window.setTimeout(() => void refresh(), ms);
}

async function refresh() {
  if (!active) return;
  if (running) {
    again = true;
    return;
  }
  running = true;
  try {
    const result = await call<DashboardResult>("get_dashboard", { git: "basic" });
    checkSchema(result.document);
    doc = result.document;
    receivedAt = Date.now();
    failed = false;
    busy = false;
  } catch (e) {
    busy = String(e) === "busy";
    if (!busy) failed = true;
  } finally {
    running = false;
  }
  if (!active) return;
  update();
  schedule();
  if (again) {
    again = false;
    void refresh();
  }
}

function onSignal() {
  window.clearTimeout(signalTimer);
  signalTimer = window.setTimeout(() => void refresh(), 500);
}

/** Takes a remembered document when it is newer than the one on screen; true when taken. */
function takeCached(cached: Cached | null): boolean {
  const use = usableCache(cached, Date.now(), doc ? receivedAt : 0);
  if (!use) return false;
  doc = use.result.document;
  receivedAt = use.receivedAt;
  failed = false;
  return true;
}

/**
 * The mode began (or the page loaded into it): the settings and the last document the app read
 * together, draw that at once, then read the slots again.
 */
async function start() {
  if (active) return;
  active = true;
  const [settings, aliases, cached] = await Promise.all([
    call<WidgetSettings>("get_settings").catch(() => null),
    call<Record<string, string>>("get_project_aliases").catch(() => null),
    call<Cached | null>("mini_cached").catch(() => null),
  ]);
  if (!active) return;
  receiveSettings(settings);
  receiveAliases(aliases);
  applySettings();
  if (takeCached(cached)) update();
  void refresh();
}

/** A document another page read while the mode is on (the main page's last refresh). */
function onDashboard(cached: Cached) {
  if (!active || !takeCached(cached)) return;
  busy = false;
  update();
  schedule();
}

/** The main window is back: Rust has hidden the window; forget the rows so the next start begins clean. */
function stop() {
  active = false;
  window.clearTimeout(timer);
  window.clearTimeout(signalTimer);
  doc = null;
  failed = false;
  busy = false;
  shown = false;
  height = 0;
  rows.clear();
  list.replaceChildren();
  for (const run of card.getAnimations()) run.cancel();
  card.classList.remove("entering");
}

// ---------------------------------------------------------------- drawing

function fromHtml(html: string): HTMLElement {
  const box = document.createElement("template");
  box.innerHTML = html.trim();
  return box.content.firstElementChild as HTMLElement;
}

/** The rows that should be on screen now: key and HTML, in order. */
function wanted(): Array<{ key: string; html: string }> {
  if (!doc) return failed ? [{ key: "error", html: errorRow() }] : [];
  const now = nowFor(doc, receivedAt);
  const settings = getSettings();
  const open = openSlots(doc)
    .filter((s) => !previewOnly || previewOnly.has(s.name))
    .map((s) => ({ key: rowKey(s), html: miniRow(s, now, settings) }));
  return open.length ? open : [{ key: "empty", html: emptyRow() }];
}

/**
 * Brings the list to what `wanted` says without moving rows that stay: new rows go in at their own
 * height (`step` folds them before anything paints), changed rows are drawn again, rows that went
 * are marked as leaving and stay in place until they have folded away.
 */
function apply(): { entering: HTMLElement[]; leaving: HTMLElement[] } {
  const want = wanted();
  const keys = new Set(want.map((w) => w.key));
  const leaving: HTMLElement[] = [];
  for (const [key, el] of rows) {
    if (keys.has(key)) continue;
    rows.delete(key);
    el.classList.add("leaving");
    leaving.push(el);
  }
  const entering: HTMLElement[] = [];
  for (const w of want) {
    const old = rows.get(w.key);
    const sig = rowSignature(w.html);
    if (old && signatures.get(old) === sig) continue;
    const el = fromHtml(w.html);
    signatures.set(el, sig);
    if (old) old.replaceWith(el);
    else {
      list.append(el);
      entering.push(el);
    }
    rows.set(w.key, el);
  }
  // Row order (leaving rows keep their place among the others); move only when it changed
  const children = Array.from(list.children) as HTMLElement[];
  const sorted = [...children].sort((a, b) => {
    const x = a.dataset.sort ?? "";
    const y = b.dataset.sort ?? "";
    return x < y ? -1 : x > y ? 1 : 0;
  });
  if (sorted.some((el, i) => el !== children[i])) list.append(...sorted);
  document.body.classList.toggle("stale", failed && doc !== null);
  document.body.title = failed && doc ? t("mini.stale") : t("mini.hint");
  return { entering, leaving };
}

/** Waits for the animations, or a timer: a covered window may not run them. */
async function settle(runs: Animation[]) {
  if (!runs.length) return;
  await Promise.race([Promise.all(runs.map((r) => r.finished.catch(() => undefined))), sleep(SIZE_MS + 150)]);
}

/** The card comes (`appear`) or goes: a fade and a slight scale from the edge the window keeps. */
function cardMotion(appear: boolean): Animation {
  card.style.transformOrigin = document.body.dataset.anchor === "top" ? "center top" : "center bottom";
  const away = { opacity: 0, transform: "scale(0.96)" };
  const here = { opacity: 1, transform: "none" };
  return card.animate(appear ? [away, here] : [here, away], {
    duration: SIZE_MS,
    easing: appear ? "ease-out" : "ease-in",
    fill: appear ? "none" : "forwards",
  });
}

/** The card and the transparent margin around it (frame.css). */
const marginPx = () => parseFloat(getComputedStyle(document.body).paddingTop) || 0;

/**
 * The card stretches to the height a person dragged the window to (0: as tall as its rows). A
 * min-height: the card still grows past it with its rows, and animates as before.
 */
function applyFloor(px: number) {
  floor = Number.isFinite(px) && px > 0 ? px : 0;
  card.style.minHeight = floor ? `${Math.max(0, floor - 2 * marginPx())}px` : "";
}

/** Asks for the window at `h` logical px of content (0 hides it); Rust makes it at least `floor` tall. */
async function layout(h: number) {
  let place: Placement | null = null;
  try {
    place = await call<Placement | null>("mini_layout", { height: h });
  } catch {
    place = null;
  }
  shown = place?.shown ?? h > 0;
  height = shown ? h : 0;
  document.body.dataset.anchor = place?.anchor ?? "bottom";
  if (shown) applyFloor(place?.floor ?? 0);
  if (!inTauri) {
    // The preview has no window: draw its frame
    document.documentElement.style.width = `${PREVIEW_WIDTH}px`;
    document.documentElement.style.height = shown ? `${h}px` : "0px";
    document.documentElement.style.visibility = shown ? "visible" : "hidden";
  }
}

async function step() {
  if (!active) return;
  const margin = marginPx();
  const before = card.offsetHeight;
  const { entering, leaving } = apply();
  const leavingHeights = leaving.map((el) => el.offsetHeight);
  // The rows' own height, not the card's (stretched to a dragged floor)
  const target = head.offsetHeight + list.offsetHeight - leavingHeights.reduce((sum, h) => sum + h, 0);
  const full = Math.ceil(target + 2 * margin);

  // Nothing read yet (no document, no error): the card fades out, then the window hides
  if (!rows.size) {
    const run = shown && motion() ? cardMotion(false) : null;
    if (run) await settle([run]);
    for (const el of leaving) el.remove();
    if (active) await layout(0);
    run?.cancel();
    return;
  }

  // Coming up: drawn at full size, invisible until the window is up, then the card fades in.
  // Not skipped for a window that may not count as visible yet: its animation starts once it does.
  if (!shown) {
    const animate = !reduced.matches;
    if (animate) card.classList.add("entering");
    for (const el of leaving) el.remove();
    await layout(full);
    card.classList.remove("entering");
    if (active && shown && animate) {
      // Not awaited (the next update may run meanwhile); ended by the timer if frames stall
      const run = cardMotion(true);
      void settle([run]).then(() => {
        if (run.playState === "running") run.finish();
      });
    }
    return;
  }

  if (!motion()) {
    for (const el of leaving) el.remove();
    if (active && full !== height) await layout(full);
    return;
  }

  // Rows that come in start folded, so nothing moves before the window has room
  const enteringHeights = entering.map((el) => el.offsetHeight);
  for (const el of entering) {
    el.style.height = "0px";
    el.style.opacity = "0";
  }
  const now = card.offsetHeight;
  // Room first: the window takes its new height at once (outside the card it is transparent)
  if (full > height) await layout(full);
  if (!active) return;
  const timing = { duration: SIZE_MS, easing: SIZE_EASING, fill: "forwards" as FillMode };
  const runs: Animation[] = [];
  entering.forEach((el, i) =>
    runs.push(el.animate([{ height: "0px", opacity: 0 }, { height: `${enteringHeights[i]}px`, opacity: 1 }], timing)),
  );
  leaving.forEach((el, i) =>
    runs.push(el.animate([{ height: `${leavingHeights[i]}px`, opacity: 1 }, { height: "0px", opacity: 0 }], timing)),
  );
  // Only a row drawn again at another height: the card follows it smoothly
  if (!entering.length && !leaving.length && now !== before) {
    runs.push(card.animate([{ height: `${before}px` }, { height: `${now}px` }], { duration: SIZE_MS, easing: SIZE_EASING }));
  }
  await settle(runs);
  for (const el of entering) {
    el.style.height = "";
    el.style.opacity = "";
  }
  for (const run of runs) run.cancel();
  for (const el of leaving) el.remove();
  // Then the window lets go of the room it no longer needs
  if (active && full < height) await layout(full);
}

function update() {
  queue = queue.then(step).catch(() => undefined);
}

/** Running times, every second while on screen. */
function tick() {
  if (!shown) return;
  const now = nowFor(doc, receivedAt);
  list.querySelectorAll<HTMLElement>("[data-since]").forEach((el) => {
    const ms = elapsedSince(el.dataset.since, now);
    if (ms !== null) el.textContent = formatDuration(ms);
  });
}

// ---------------------------------------------------------------- right-click menu

/** The last menu and its items (resources in Rust): closed when the next one opens, after its choice has run. */
let lastMenu: { menu: Menu; items: { close(): Promise<void> }[] } | null = null;
/**
 * A menu is being made or is on screen. Tauri's popup holds this page's resource table while the
 * menu is up and waits for the main thread, which runs the menu; the menu calls of a second right
 * press (new, close) lock that table on the main thread, so the whole app froze. One menu at a
 * time, and no menu call is sent while one is up.
 */
let menuBusy = false;

/** Never throws: the widget has no status line, a failed open leaves things as they were. */
const quiet = (command: string, args: Record<string, unknown>) => () => void call(command, args).catch(() => undefined);

/** A slot row's items, like the main window's slot menu (src/main.ts `slotMenu`). */
async function slotItems(slot: Slot) {
  const pid = slot.editor?.pid;
  const target: OpenTarget = getSettings().openTarget;
  const items = [
    await MenuItem.new({
      text: t("menu.focusUnity"),
      enabled: !!pid && slot.editor?.state !== "batch",
      action: quiet("focus_editor", { pid }),
    }),
    await PredefinedMenuItem.new({ item: "Separator" }),
    await MenuItem.new({ text: t("menu.open", { app: t(`open.${target}`) }), action: quiet("open_with", { path: slot.path, target }) }),
  ];
  // Open already is Explorer: one item is enough
  if (target !== "explorer") {
    items.push(await MenuItem.new({ text: t("menu.openExplorer"), action: quiet("open_with", { path: slot.path, target: "explorer" }) }));
  }
  items.push(await MenuItem.new({ text: t("btn.log"), action: quiet("open_log", { path: slot.path }) }));
  return items;
}

/** Anywhere else on the widget. */
async function widgetItems() {
  const onTop = getSettings().miniOnTop;
  return [await CheckMenuItem.new({ text: t("menu.onTop"), checked: onTop, action: () => void patchSettings({ miniOnTop: !onTop }) })];
}

async function showMenu(e: MouseEvent) {
  e.preventDefault();
  if (!inTauri || menuBusy) return;
  menuBusy = true;
  const name = (e.target as Element | null)?.closest<HTMLElement>("[data-slot]")?.dataset.slot;
  const slot = name ? doc?.slots?.find((s) => s.name === name) : undefined;
  try {
    // Waited for: a close still on its way could reach Rust while the next menu is up
    const old = lastMenu;
    lastMenu = null;
    if (old) await Promise.all([old.menu, ...old.items].map((r) => r.close().catch(() => undefined)));
    const items = slot ? await slotItems(slot) : await widgetItems();
    const menu = await Menu.new({ items });
    lastMenu = { menu, items };
    // Resolves once the menu is gone
    await menu.popup();
  } catch {
    // No menu this time
  } finally {
    menuBusy = false;
  }
}

// ---------------------------------------------------------------- press, drag and resize

/** The edge under a point in the margin around the card (null on the card). */
function marginEdge(e: MouseEvent): ResizeEdge | null {
  if (!inTauri || (e.target !== document.body && e.target !== document.documentElement)) return null;
  return edgeAt(e.clientX, e.clientY, window.innerWidth, window.innerHeight, marginPx());
}

/**
 * The button opens the main window on one press. On the card a double press without moving opens
 * it (that row's slot selected); one press opens nothing. Moving a few pixels drags the widget
 * instead. A press in the margin resizes the widget by that edge.
 */
function bindPointer() {
  let press: { x: number; y: number } | null = null;
  /** The last press ended on the card without dragging: the next one may make it a double press. */
  let firstHalf = false;
  const onButton = (target: EventTarget | null) => target instanceof Element && target.closest("#mini-expand") !== null;
  // A quick second press on it does not ask again (`detail` 0 is the keyboard)
  expand.addEventListener("click", (e) => {
    if (e.detail <= 1) void call("mini_open_main", { slot: null });
  });
  document.addEventListener("mousedown", (e) => {
    // The button only clicks: no drag, and it is no half of a double press on the card
    if (onButton(e.target)) {
      press = null;
      firstHalf = false;
      return;
    }
    const edge = e.button === 0 ? marginEdge(e) : null;
    if (edge) {
      // The native resize loop; Rust keeps the least size and the floor
      e.preventDefault();
      press = null;
      firstHalf = false;
      void getCurrentWindow().startResizeDragging(edge);
      return;
    }
    press = e.button === 0 ? { x: e.screenX, y: e.screenY } : null;
  });
  document.addEventListener("mousemove", (e) => {
    if (!press) {
      const edge = e.buttons ? null : marginEdge(e);
      document.body.style.cursor = edge ? CURSORS[edge] : "";
      return;
    }
    if (!(e.buttons & 1)) {
      press = null;
      return;
    }
    if (Math.abs(e.screenX - press.x) + Math.abs(e.screenY - press.y) < 4) return;
    press = null;
    firstHalf = false;
    if (inTauri) void getCurrentWindow().startDragging();
  });
  document.addEventListener("mouseup", (e) => {
    if (e.button !== 0 || !press) return;
    press = null;
    // The margin around the card (its shadow) opens nothing
    if (!card.contains(e.target as Node)) {
      firstHalf = false;
      return;
    }
    // `detail` counts presses within the system's double-click time and distance
    if (e.detail < 2 || !firstHalf) {
      firstHalf = true;
      return;
    }
    firstHalf = false;
    const slot = (e.target as Element).closest<HTMLElement>("[data-slot]")?.dataset.slot ?? null;
    void call("mini_open_main", { slot });
  });
  document.addEventListener("contextmenu", (e) => void showMenu(e));
}

// ---------------------------------------------------------------- boot

async function boot() {
  bindPointer();
  if (!inTauri) {
    const only = new URLSearchParams(location.search).get("only");
    if (only) previewOnly = new Set(only.split(",").filter(Boolean));
    (window as unknown as { miniPreview: unknown }).miniPreview = {
      only(names: string[] | null) {
        previewOnly = names ? new Set(names) : null;
        update();
      },
    };
  }
  await on<boolean>("mini-mode", (on) => (on ? void start() : stop()));
  await on("slot-signal", onSignal);
  await on<Cached>("mini-dashboard", onDashboard);
  // A person is dragging an edge: the card follows the window at once
  await on<number>("mini-floor", (px) => {
    if (shown) applyFloor(px);
  });
  // widget.json changed: language, theme, nicknames, intervals, a sample file; read the slots again too
  await on("settings-file-changed", () => void reloadSettings().then(() => refresh()));
  window.setInterval(tick, 1000);
  if (await call<boolean>("mini_active").catch(() => false)) await start();
}

void boot();
