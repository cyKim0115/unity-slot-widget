//! The small widget: what the close box leaves on screen when it is set to 「작은 위젯으로」
//! (`closeAction: "widget"`). The main window hides and a small window without a frame or a
//! taskbar button lists only the slots whose editor is open (src/mini/), or says the slots are empty
//! when none is. It shows itself once its page has read the slots, without taking the focus from
//! the window the person is working in. Its button at the top right, or a double press on the card, brings the
//! main window back and ends the mode; so do the tray icon and a second start of the app.
//!
//! The page refreshes and draws, then reports the height it needs (`mini_layout`); this side sizes,
//! places and shows or hides the window. A window in the lower half of its monitor keeps its bottom
//! edge when it grows or shrinks (by default it sits in the bottom-right corner, above the
//! taskbar), one in the upper half keeps its top edge. The window-state plugin keeps its position.
//!
//! So that the widget is up at once after the close box (not a WebView2 start and a core call of
//! one to two seconds later):
//! - while the close box is set to the widget, the window is made ahead, hidden, shortly after the
//!   main window first shows (`prepare`), else the first time the mode starts; it is kept, hidden,
//!   after the mode ends;
//! - the last slot document any page read (`remember`, from `get_dashboard`) is kept here; the page
//!   draws it as soon as the mode starts (`mini_cached`) and reads the slots again behind it, and a
//!   document another page reads while the mode is on reaches it as the event `mini-dashboard`.
//!
//! The window is transparent without an OS shadow: the page draws a card with rounded corners and
//! its shadow inside a margin of FRAME px (src/shell/frame.css), and the sizes here include it.
//!
//! Showing and hiding go through Win32 directly: tao's `show` activates the window, and a widget
//! that pops up while the person types elsewhere must not take the keyboard.
//!
//! A person can resize the widget by its edges (the page starts the native resize loop from the
//! margin, src/mini/main.ts). It is never narrower than WIDTH nor shorter than its content: the
//! least size follows the content as rows come and go. A height dragged above the content is kept
//! as a floor (`Sizes::floor`, saved in SIZE_FILE): the window grows past it when the content needs
//! more and comes back down to it, never below. Dragged back down to the content's height, the
//! floor is gone and the window follows the content again. The width the person chose stays (the
//! window-state plugin keeps it). A subclass of the window (`subclass`) tells a person's sizing
//! apart from the page's layouts: only the edges' resize loop (WM_SIZING) sets the floor.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tauri::{
    AppHandle, Emitter, Manager, PhysicalPosition, PhysicalSize, WebviewUrl, WebviewWindow, WebviewWindowBuilder,
};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    IsWindowVisible, SetWindowPos, ShowWindow, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SW_HIDE, SW_SHOWNOACTIVATE,
    WINDOWPOS, WM_DPICHANGED, WM_ENTERSIZEMOVE, WM_EXITSIZEMOVE, WM_SIZE, WM_SIZING, WM_WINDOWPOSCHANGING,
};

use crate::{appwindow, core, settings};

pub const MINI_LABEL: &str = "mini";
/// The transparent margin around the page's rounded card that holds its shadow, logical pixels
/// (`--frame-m` in src/shell/frame.css).
const FRAME: f64 = 8.0;
/// Width in logical pixels: a 288 px card and the margin on both sides (src/mini/mini.css draws to
/// the window's width).
const WIDTH: f64 = 288.0 + 2.0 * FRAME;
/// Height before the page has measured itself.
const FIRST_HEIGHT: f64 = 64.0;
/// Gap from the work area's edges to the card in the default corner, logical pixels.
const MARGIN: f64 = 12.0;

/// The mode is on: the main window was closed to the widget.
static ACTIVE: AtomicBool = AtomicBool::new(false);
/// The window is being made (on a thread of its own).
static CREATING: AtomicBool = AtomicBool::new(false);
/// The last slot document a page read, for the next start of the mode.
static LAST: Mutex<Option<Cached>> = Mutex::new(None);
/// After the main window first shows, made ahead this much later (not to slow its first paint).
const PREPARE_AFTER: Duration = Duration::from_millis(800);
/// How long `prepare` waits for the main window's first show.
const PREPARE_WAIT: Duration = Duration::from_secs(20);

/// A slot document with the wall time it was read (ms since 1970), as the page's refresh gets it.
#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Cached {
    result: serde_json::Value,
    received_at: u64,
}

/// The widget's height as its page and a person set it (see the module comment).
struct Sizes {
    /// The height the page's content needs, logical px: also the least the window may be.
    content: f64,
    /// A height a person dragged the window to above the content, logical px. None: the window
    /// follows the content (never dragged, or dragged back down to the content's height).
    floor: Option<f64>,
    /// Scale of the last layout.
    scale: f64,
    /// The least size given to the window (physical px), from the last layout; (0, 0) before one.
    min: (i32, i32),
    /// `floor` was read from SIZE_FILE.
    loaded: bool,
}

static SIZES: Mutex<Sizes> = Mutex::new(Sizes { content: 0.0, floor: None, scale: 1.0, min: (0, 0), loaded: false });
/// The window's size-move loop: none, moving (no WM_SIZING yet), or sizing by an edge.
static SIZE_LOOP: AtomicU8 = AtomicU8::new(LOOP_NONE);
const LOOP_NONE: u8 = 0;
const LOOP_MOVE: u8 = 1;
const LOOP_SIZE: u8 = 2;
/// A DPI change is resizing the window (its size goes through while moving).
static DPI_CHANGE: AtomicBool = AtomicBool::new(false);
/// For the subclass, which has no handle of its own.
static APP: OnceLock<AppHandle> = OnceLock::new();
/// The floor, in the app config folder (`{"floor": 420.0}` or `{"floor": null}`).
const SIZE_FILE: &str = ".mini-size.json";
/// The subclass's id on the window.
const SUBCLASS_ID: usize = 0x6d69_6e69;

fn sizes() -> std::sync::MutexGuard<'static, Sizes> {
    SIZES.lock().unwrap_or_else(|e| e.into_inner())
}

/// When the close box was last pressed: the timing lines of dev builds count from there.
static CLOSED_AT: Mutex<Option<Instant>> = Mutex::new(None);

/// Dev builds: a line with the milliseconds since the close box was pressed (`mark` starts the count).
pub fn trace(what: &str, mark: bool) {
    if !cfg!(debug_assertions) {
        return;
    }
    let Ok(mut at) = CLOSED_AT.lock() else {
        return;
    };
    if mark {
        *at = Some(Instant::now());
    }
    let ms = at.map(|t| t.elapsed().as_secs_f64() * 1000.0).unwrap_or(-1.0);
    eprintln!("[mini +{ms:.0}ms] {what}");
}

pub fn is_active() -> bool {
    ACTIVE.load(Ordering::SeqCst)
}

pub fn mini_window(app: &AppHandle) -> Option<WebviewWindow> {
    app.get_webview_window(MINI_LABEL)
}

/// The main window goes out of sight and the widget takes over. The widget shows once its page has
/// read the slots (an empty list too).
pub fn enter(app: &AppHandle) {
    if let Some(main) = appwindow::main_window(app) {
        let _ = main.hide();
    }
    if ACTIVE.swap(true, Ordering::SeqCst) {
        return;
    }
    if mini_window(app).is_some() {
        let _ = app.emit_to(MINI_LABEL, "mini-mode", true);
        return;
    }
    spawn_create(app, Duration::ZERO, false);
}

/// The close box is set to the widget: make the window ahead, hidden, so the first close does not
/// wait for a WebView2 start. Waits for the main window's first show (then PREPARE_AFTER). From
/// `apply_settings`: at start, after a save, after widget.json changed.
pub fn prepare(app: &AppHandle, s: &settings::WidgetSettings) {
    if s.close_action != "widget" || mini_window(app).is_some() {
        return;
    }
    spawn_create(app, PREPARE_AFTER, true);
}

/// Makes the window on a thread of its own (building a webview on the event loop's thread can wait
/// on itself). `ahead`: made before the mode starts; it then waits for the main window's first
/// show and gives up when the setting changed meanwhile.
fn spawn_create(app: &AppHandle, delay: Duration, ahead: bool) {
    if CREATING.swap(true, Ordering::SeqCst) {
        return;
    }
    let app = app.clone();
    std::thread::spawn(move || {
        if ahead {
            let started = Instant::now();
            while !appwindow::was_shown(&app) && started.elapsed() < PREPARE_WAIT {
                std::thread::sleep(Duration::from_millis(100));
            }
            std::thread::sleep(delay);
            if mini_window(&app).is_some() || (!is_active() && settings::load().close_action != "widget") {
                CREATING.store(false, Ordering::SeqCst);
                return;
            }
        }
        trace(if ahead { "create ahead: start" } else { "create: start" }, false);
        let made = create(&app);
        trace("create: built", false);
        CREATING.store(false, Ordering::SeqCst);
        if let Err(error) = made {
            eprintln!("mini widget: {error}");
            // Without a widget the app would be out of sight: bring the main window back
            if is_active() {
                crate::tray::show_widget(&app);
            }
        }
    });
}

/// Keeps a slot document a page read (any page, `get_dashboard`). While the mode is on it goes to
/// the widget's page at once too.
pub fn remember(app: &AppHandle, result: &core::DashboardResult) {
    let Ok(value) = serde_json::to_value(result) else {
        return;
    };
    let received_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let cached = Cached { result: value, received_at };
    if is_active() {
        let _ = app.emit_to(MINI_LABEL, "mini-dashboard", cached.clone());
    }
    if let Ok(mut last) = LAST.lock() {
        *last = Some(cached);
    }
}

/// The main window is back: the widget hides and its page stops refreshing.
pub fn leave(app: &AppHandle) {
    if !ACTIVE.swap(false, Ordering::SeqCst) {
        return;
    }
    if let Some(window) = mini_window(app) {
        hide(app, window);
    }
    let _ = app.emit_to(MINI_LABEL, "mini-mode", false);
}

fn create(app: &AppHandle) -> tauri::Result<()> {
    let saved = has_saved_state(app);
    let window = WebviewWindowBuilder::new(app, MINI_LABEL, WebviewUrl::App("mini.html".into()))
        .title(app.package_info().name.clone())
        .inner_size(WIDTH, FIRST_HEIGHT)
        // By its edges (the page starts the resize loop from the margin); the least size follows the content
        .resizable(true)
        .maximizable(false)
        .minimizable(false)
        .decorations(false)
        // Rounded corners: a transparent window, the page draws the card and its shadow (frame.css)
        .transparent(true)
        .shadow(false)
        .always_on_top(settings::load().mini_on_top)
        .skip_taskbar(true)
        .visible(false)
        .focused(false)
        .build()?;
    let _ = APP.set(app.clone());
    let subclassed = window.clone();
    let _ = app.run_on_main_thread(move || {
        if let Some(hwnd) = handle(&subclassed) {
            unsafe {
                let _ = SetWindowSubclass(hwnd, Some(subclass), SUBCLASS_ID, 0);
            }
        }
    });
    // The window-state plugin put it where it was last time; the first time, the corner
    if !saved {
        place_in_corner(app, &window);
    }
    Ok(())
}

/// The window-state file already has this window (then the plugin restores its position).
fn has_saved_state(app: &AppHandle) -> bool {
    let Ok(dir) = app.path().app_config_dir() else {
        return false;
    };
    let Ok(text) = std::fs::read_to_string(dir.join(appwindow::STATE_FILE)) else {
        return false;
    };
    serde_json::from_str::<serde_json::Value>(text.trim_start_matches('\u{feff}'))
        .ok()
        .and_then(|v| v.get(MINI_LABEL)?.get("width")?.as_u64())
        .is_some_and(|width| width > 0)
}

/// Bottom-right corner of the work area the main window is on (else the primary monitor's).
fn place_in_corner(app: &AppHandle, window: &WebviewWindow) {
    let monitor = appwindow::main_window(app)
        .and_then(|main| main.current_monitor().ok().flatten())
        .or_else(|| window.primary_monitor().ok().flatten());
    let (Some(monitor), Ok(size)) = (monitor, window.outer_size()) else {
        return;
    };
    let work = monitor.work_area();
    let area = Rect {
        x: work.position.x,
        y: work.position.y,
        w: work.size.width as i32,
        h: work.size.height as i32,
    };
    let scale = monitor.scale_factor();
    // The card keeps MARGIN to the edges; the window's own margin is only its shadow
    let margin = ((MARGIN - FRAME) * scale).round() as i32;
    // The width the layout gives it (the frame may still count invisible borders now)
    let width = (WIDTH * scale).round() as i32;
    let (x, y) = corner(area, width, size.height as i32, margin);
    let _ = window.set_position(PhysicalPosition::new(x, y));
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Rect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

fn corner(work: Rect, w: i32, h: i32, margin: i32) -> (i32, i32) {
    (
        (work.x + work.w - w - margin).max(work.x),
        (work.y + work.h - h - margin).max(work.y),
    )
}

/// Where the window goes when its content needs `w` x `h`: the bottom edge stays when the window is
/// in the lower half of the work area, else the top edge; then it is moved inside the work area.
/// Returns the rectangle and whether the bottom edge is the one kept.
fn fit(now: Rect, w: i32, h: i32, work: Rect) -> (Rect, bool) {
    let bottom = now.y + now.h / 2 > work.y + work.h / 2;
    let h = h.min(work.h).max(1);
    let y = if bottom { now.y + now.h - h } else { now.y };
    let x = now.x.clamp(work.x, (work.x + work.w - w).max(work.x));
    let y = y.clamp(work.y, (work.y + work.h - h).max(work.y));
    (Rect { x, y, w, h }, bottom)
}

/// The window's handle in this crate's `windows` version (tauri may use another one).
fn handle(window: &WebviewWindow) -> Option<HWND> {
    window.hwnd().ok().map(|h| HWND(h.0 as _))
}

fn hide(app: &AppHandle, window: WebviewWindow) {
    let _ = app.run_on_main_thread(move || {
        if let Some(hwnd) = handle(&window) {
            unsafe {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
        }
    });
}

/// What the page learns from a layout: whether the window is on screen and which edge it keeps
/// (the page lines its rows up against that edge while they come and go).
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Placement {
    shown: bool,
    anchor: &'static str,
    /// The height a person dragged the window to above the content, logical px (0: none). The page
    /// stretches its card to it.
    floor: f64,
}

impl Placement {
    fn hidden() -> Self {
        Placement { shown: false, anchor: "bottom", floor: 0.0 }
    }
}

/// The page needs `height` logical pixels (0: nothing to show). Sizes and places the window and
/// shows it without activating it, or hides it.
#[tauri::command]
pub fn mini_layout(app: AppHandle, height: f64) -> Placement {
    let Some(window) = mini_window(&app) else {
        return Placement::hidden();
    };
    if !is_active() || !height.is_finite() || height < 1.0 {
        hide(&app, window);
        return Placement::hidden();
    }
    let scale = window.scale_factor().unwrap_or(1.0);
    let (Ok(pos), Ok(size)) = (window.outer_position(), window.outer_size()) else {
        return Placement::hidden();
    };
    let now = Rect { x: pos.x, y: pos.y, w: size.width as i32, h: size.height as i32 };
    let work = window
        .current_monitor()
        .ok()
        .flatten()
        .map(|m| {
            let a = m.work_area();
            Rect { x: a.position.x, y: a.position.y, w: a.size.width as i32, h: a.size.height as i32 }
        })
        .unwrap_or(now);
    let (floor, before) = {
        let mut s = sizes();
        if !s.loaded {
            s.loaded = true;
            s.floor = load_floor(&app);
        }
        s.content = height;
        s.scale = scale;
        (s.floor, s.min)
    };
    // The width a person chose (never less than WIDTH); the height of the content or the floor
    let min_w = (WIDTH * scale).round() as i32;
    let h = (window_height(height, floor) * scale).ceil() as i32;
    let (target, bottom) = fit(now, now.w.max(min_w), h, work);
    let min = (min_w.min(target.w), ((height * scale).ceil() as i32).min(target.h));
    sizes().min = min;
    let _ = app.run_on_main_thread(move || {
        // The mode may have ended while this waited
        if !is_active() {
            return;
        }
        let Some(hwnd) = handle(&window) else {
            return;
        };
        // A smaller least size first, a larger one after: either way it never holds the window back
        // (tao applies it to the window's size at once)
        let least = PhysicalSize::new(min.0 as u32, min.1 as u32);
        let lower = min.1 < before.1 || min.0 < before.0;
        if min != before && lower {
            let _ = window.set_min_size(Some(least));
        }
        unsafe {
            let _ = SetWindowPos(hwnd, None, target.x, target.y, target.w, target.h, SWP_NOZORDER | SWP_NOACTIVATE);
        }
        if min != before && !lower {
            let _ = window.set_min_size(Some(least));
        }
        unsafe {
            if !IsWindowVisible(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                trace("shown", false);
            }
        }
    });
    Placement { shown: true, anchor: if bottom { "bottom" } else { "top" }, floor: floor.unwrap_or(0.0) }
}

/// The window's height (logical) for content that needs `content` and a person's `floor`.
fn window_height(content: f64, floor: Option<f64>) -> f64 {
    content.max(floor.unwrap_or(0.0))
}

/// The floor a person leaves by dragging the window to `h` physical px when the least height is
/// `least`: none at the least height (a pixel of rounding allowed), else `h` in logical px.
fn floor_for(h: i32, least: i32, scale: f64) -> Option<f64> {
    if h <= least + 1 || scale <= 0.0 {
        None
    } else {
        Some(h as f64 / scale)
    }
}

fn size_file(app: &AppHandle) -> Option<PathBuf> {
    app.path().app_config_dir().ok().map(|dir| dir.join(SIZE_FILE))
}

fn load_floor(app: &AppHandle) -> Option<f64> {
    let text = std::fs::read_to_string(size_file(app)?).ok()?;
    let value: serde_json::Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
    value.get("floor")?.as_f64().filter(|f| f.is_finite() && *f > 0.0)
}

/// Saves the floor once a person let go of the edge (off the window's thread).
fn save_floor(app: &AppHandle, floor: Option<f64>) {
    let Some(path) = size_file(app) else {
        return;
    };
    std::thread::spawn(move || {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let text = serde_json::json!({ "floor": floor }).to_string();
        if let Err(error) = std::fs::write(&path, text) {
            eprintln!("mini widget: size file: {error}");
        }
    });
}

/// A person is dragging an edge and the window is now `h` physical px tall: the floor follows,
/// and the page stretches its card to it at once (`mini-floor`, 0 for none).
fn sized_by_person(h: i32) {
    let floor = {
        let mut s = sizes();
        s.floor = floor_for(h, s.min.1, s.scale);
        s.floor
    };
    if let Some(app) = APP.get() {
        let _ = app.emit_to(MINI_LABEL, "mini-floor", floor.unwrap_or(0.0));
    }
}

/// Watches the window's own size-move loop (see the module comment). While the widget is dragged
/// (moved, not sized) its size stays: no snapping to half the screen, except for a DPI change.
unsafe extern "system" fn subclass(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    match msg {
        WM_ENTERSIZEMOVE => SIZE_LOOP.store(LOOP_MOVE, Ordering::SeqCst),
        WM_SIZING => SIZE_LOOP.store(LOOP_SIZE, Ordering::SeqCst),
        WM_WINDOWPOSCHANGING if SIZE_LOOP.load(Ordering::SeqCst) == LOOP_MOVE && !DPI_CHANGE.load(Ordering::SeqCst) => {
            let pos = lparam.0 as *mut WINDOWPOS;
            if !pos.is_null() {
                (*pos).flags |= SWP_NOSIZE;
            }
        }
        WM_DPICHANGED => {
            DPI_CHANGE.store(true, Ordering::SeqCst);
            let result = DefSubclassProc(hwnd, msg, wparam, lparam);
            DPI_CHANGE.store(false, Ordering::SeqCst);
            return result;
        }
        WM_SIZE if SIZE_LOOP.load(Ordering::SeqCst) == LOOP_SIZE => {
            sized_by_person(((lparam.0 as usize >> 16) & 0xffff) as i32);
        }
        WM_EXITSIZEMOVE => {
            if SIZE_LOOP.swap(LOOP_NONE, Ordering::SeqCst) == LOOP_SIZE {
                if let Some(app) = APP.get() {
                    save_floor(app, sizes().floor);
                }
            }
        }
        _ => {}
    }
    DefSubclassProc(hwnd, msg, wparam, lparam)
}

/// The last slot document a page read, to draw at once when the mode starts (the page decides
/// whether it is recent enough).
#[tauri::command]
pub fn mini_cached() -> Option<Cached> {
    trace("page asks mini_cached", false);
    LAST.lock().ok().and_then(|last| last.clone())
}

/// The page asks once it has loaded (the window may be made after the mode began).
#[tauri::command]
pub fn mini_active() -> bool {
    trace("page asks mini_active", false);
    is_active()
}

/// The widget's button or a double press on it: the main window comes back (ending the mode), with `slot` selected.
#[tauri::command]
pub fn mini_open_main(app: AppHandle, slot: Option<String>) {
    crate::tray::show_widget(&app);
    if let Some(slot) = slot.filter(|s| !s.is_empty()) {
        let _ = app.emit_to(appwindow::MAIN_LABEL, "select-slot", slot);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WORK: Rect = Rect { x: 0, y: 0, w: 1920, h: 1040 };

    #[test]
    fn the_corner_is_above_the_taskbar_on_the_right() {
        assert_eq!(corner(WORK, 288, 64, 12), (1620, 964));
        let left = Rect { x: -2560, y: 0, w: 2560, h: 1400 };
        assert_eq!(corner(left, 288, 64, 12), (-300, 1324));
    }

    #[test]
    fn a_low_window_keeps_its_bottom_edge() {
        let now = Rect { x: 1620, y: 964, w: 288, h: 64 };
        let (r, bottom) = fit(now, 288, 120, WORK);
        assert!(bottom);
        assert_eq!(r, Rect { x: 1620, y: 908, w: 288, h: 120 });
        // and shrinks back to the same bottom
        let (r, _) = fit(r, 288, 64, WORK);
        assert_eq!(r.y + r.h, 1028);
    }

    #[test]
    fn a_high_window_keeps_its_top_edge() {
        let now = Rect { x: 100, y: 40, w: 288, h: 64 };
        let (r, bottom) = fit(now, 288, 200, WORK);
        assert!(!bottom);
        assert_eq!(r, Rect { x: 100, y: 40, w: 288, h: 200 });
    }

    #[test]
    fn a_dragged_height_is_a_floor_until_dragged_back_down() {
        // Dragged 100 px above 120 px of content at 1.5x
        assert_eq!(floor_for(330, 180, 1.5), Some(220.0));
        // More rows than the floor: the content; fewer: back to the floor
        assert_eq!(window_height(260.0, Some(220.0)), 260.0);
        assert_eq!(window_height(90.0, Some(220.0)), 220.0);
        // Dragged back to the least height (a pixel of rounding): gone, the content again
        assert_eq!(floor_for(180, 180, 1.5), None);
        assert_eq!(floor_for(181, 180, 1.5), None);
        assert_eq!(window_height(90.0, None), 90.0);
    }

    #[test]
    fn the_window_stays_inside_the_work_area() {
        // Grown past the top: moved down
        let (r, _) = fit(Rect { x: 1620, y: 900, w: 288, h: 100 }, 288, 1200, WORK);
        assert_eq!((r.y, r.h), (0, 1040));
        // Dragged half off the right edge: moved in
        let (r, _) = fit(Rect { x: 1800, y: 40, w: 288, h: 64 }, 288, 64, WORK);
        assert_eq!(r.x, 1632);
    }
}
