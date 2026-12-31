//! Win32 notification-area icon for the GPUI shell.
//!
//! The tray owns a hidden message window on its own thread. Left click
//! toggles the GPUI panel window, and right click toggles the tray flyout.

use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU8, AtomicU64, Ordering};

use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows::Win32::UI::Shell::{
    ABM_GETTASKBARPOS, APPBARDATA, ExtractIconExW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP,
    NIIF_INFO, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFY_ICON_DATA_FLAGS, NOTIFY_ICON_INFOTIP_FLAGS,
    NOTIFYICONDATAW, NOTIFYICONIDENTIFIER, SHAppBarMessage, Shell_NotifyIconGetRect,
    Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DestroyIcon,
    DispatchMessageW, EnumWindows, FindWindowW, GW_HWNDPREV, GetClassNameW, GetClientRect,
    GetCursorPos, GetForegroundWindow, GetMessageW, GetWindow, GetWindowRect,
    GetWindowThreadProcessId, HICON, HWND_NOTOPMOST, HWND_TOPMOST, IDI_APPLICATION, IsIconic,
    IsWindowVisible, IsZoomed, KillTimer, LoadIconW, PostMessageW,
    RegisterClassW, RegisterWindowMessageW, SPI_GETCLIENTAREAANIMATION, SPI_GETWORKAREA, SW_HIDE,
    SW_SHOW, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
    SWP_SHOWWINDOW, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SetForegroundWindow, SetTimer,
    SetWindowPos, ShowWindow, SystemParametersInfoW, TranslateMessage, WINDOW_EX_STYLE,
    WINDOW_STYLE, WM_APP, WM_LBUTTONUP, WM_RBUTTONUP, WM_TIMER, WNDCLASSW,
};
use windows::core::{BOOL, PCWSTR, w};

/// Set when the tray menu asks the app to exit; the close interceptor then
/// lets the window go instead of hiding it.
pub static QUIT_REQUESTED: AtomicBool = AtomicBool::new(false);
static SHELF_CLOSE_REQUESTED: AtomicBool = AtomicBool::new(false);
static APP_QUIT_REQUESTED: AtomicBool = AtomicBool::new(false);

/// Consumes a pending application exit request.
pub fn take_app_quit_request() -> bool {
    APP_QUIT_REQUESTED.swap(false, Ordering::SeqCst)
}

/// Process id of the shell, captured at startup so the tray callback can
/// restrict its window search to this process.
static MAIN_PID: OnceLock<u32> = OnceLock::new();

/// Window handle of the panel, stored as an isize because HWND is !Send.
static PANEL_HWND: AtomicIsize = AtomicIsize::new(0);

/// Bind the main window once, before the tray thread starts, and install the
/// direct-touch scroll handler on its client area.
pub fn bind_panel(window: &gpui::Window) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    if let Ok(handle) = HasWindowHandle::window_handle(window)
        && let RawWindowHandle::Win32(raw) = handle.as_raw()
    {
        PANEL_HWND.store(raw.hwnd.get(), Ordering::SeqCst);
        crate::touch::install_panel_touch_scroll(raw.hwnd.get());
    }
}

/// Window title of the GPUI panel window.
const PANEL_TITLE: &str = "MILocalConnect";
/// Base message id for tray callback events.
const WM_TRAY_CALLBACK: u32 = WM_APP + 1;
/// Ends a shelf preview the same way releasing a drag does.
const WM_SHELF_HIDE: u32 = WM_APP + 3;
/// Tray-thread message asking to reposition the hidden drag hot zone.
const WM_HOTZONE_REFRESH: u32 = WM_APP + 4;
/// Tray-thread message running one raw shelf window operation (show/hide/
/// accent reset). Cross-thread Win32 calls behave like an external caller and
/// let GPUI process the resulting window messages from its normal loop.
const WM_SHELF_OP: u32 = WM_APP + 5;
/// Cross-process request from a second launch to reveal the main window.
const WM_OPEN_PANEL_REQUEST: u32 = WM_APP + 6;
/// Tray-thread message running one raw notification-window operation.
const WM_NOTIFICATION_OP: u32 = WM_APP + 7;
/// Win32 power broadcast sent to top-level windows when the system suspends or wakes.
const WM_POWERBROADCAST: u32 = 0x0218;
/// System resumed from sleep/hibernation following user activity.
const PBT_APMRESUMESUSPEND: usize = 0x0007;
/// System resumed automatically from a low-power state.
const PBT_APMRESUMEAUTOMATIC: usize = 0x0012;
/// Periodic health-check timer id on the tray host window.
const TRAY_HEALTH_TIMER: usize = 0x4D43;
/// How often the tray icon is checked for still being known to Explorer.
const TRAY_HEALTH_INTERVAL_MS: u32 = 30_000;
/// `TaskbarCreated` broadcast id registered at startup (0 until registered).
static TASKBAR_CREATED_MSG: AtomicU32 = AtomicU32::new(0);
/// Owned HICON kept alive for the tray thread's lifetime so the icon can be
/// re-registered without reloading it or leaking handles.
static TRAY_ICON: AtomicIsize = AtomicIsize::new(0);
/// Set while the icon is known to be missing so repeated health checks do not
/// flood the log (an icon hidden in the overflow area can also make
/// `Shell_NotifyIconGetRect` fail even though the icon is present).
static TRAY_ICON_WARNED: AtomicBool = AtomicBool::new(false);
/// Which resident tray surface the latest click asked to show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TrayFlyoutKind {
    /// The original rich panel: radar, connected devices, clipboard and footer.
    Rich,
    /// The compact two-action menu.
    Compact,
}

// Low bit is desired visibility; upper bits identify the latest user action.
static FLYOUT_DESIRED: AtomicU64 = AtomicU64::new(0);
static FLYOUT_KIND: AtomicU8 = AtomicU8::new(0);
static FLYOUT_DISCOVER_REQUESTED: AtomicBool = AtomicBool::new(false);

/// The tray surface requested by the latest left/right click.
pub(crate) fn flyout_kind() -> TrayFlyoutKind {
    if FLYOUT_KIND.load(Ordering::SeqCst) == 1 {
        TrayFlyoutKind::Compact
    } else {
        TrayFlyoutKind::Rich
    }
}

/// Whether the GPUI tray flyout is requested.
pub fn flyout_requested() -> bool {
    flyout_revision() & 1 != 0
}

pub(crate) fn flyout_revision() -> u64 {
    FLYOUT_DESIRED.load(Ordering::SeqCst)
}

fn next_flyout_state(state: u64, visible: bool) -> u64 {
    (state.wrapping_add(2) & !1) | u64::from(visible)
}

fn toggle_flyout(kind: TrayFlyoutKind) -> bool {
    let previous_kind = flyout_kind();
    FLYOUT_KIND.store(u8::from(kind == TrayFlyoutKind::Compact), Ordering::SeqCst);
    let previous = FLYOUT_DESIRED
        .try_update(Ordering::SeqCst, Ordering::SeqCst, |state| {
            let same_surface = previous_kind == kind;
            let visible = !same_surface || state & 1 == 0;
            Some(next_flyout_state(state, visible))
        })
        .expect("flyout update is infallible");
    previous & 1 == 0 || previous_kind != kind
}

/// A delayed failure or focus event must not cancel a newer user action.
pub(crate) fn dismiss_flyout_revision(revision: u64) {
    let _ = FLYOUT_DESIRED.compare_exchange(
        revision,
        next_flyout_state(revision, false),
        Ordering::SeqCst,
        Ordering::SeqCst,
    );
}

/// Consumes the discovery request associated with opening the rich tray panel.
pub fn take_flyout_discover_request() -> bool {
    FLYOUT_DISCOVER_REQUESTED.swap(false, Ordering::SeqCst)
}

/// Requests dismissal, superseding any in-flight opening.
pub fn dismiss_flyout() {
    let _ = FLYOUT_DESIRED.try_update(Ordering::SeqCst, Ordering::SeqCst, |state| {
        Some(next_flyout_state(state, false))
    });
}

/// A click on the tray icon is itself the toggle; do not also dismiss on blur.
pub(crate) fn cursor_over_tray_icon() -> bool {
    let hwnd = HWND(TRAY_HWND.load(Ordering::SeqCst) as *mut core::ffi::c_void);
    if hwnd.0.is_null() {
        return false;
    }
    let id = NOTIFYICONIDENTIFIER {
        cbSize: std::mem::size_of::<NOTIFYICONIDENTIFIER>() as u32,
        hWnd: hwnd,
        uID: 1,
        ..Default::default()
    };
    let mut point = POINT::default();
    let Ok(rect) = (unsafe { Shell_NotifyIconGetRect(&id) }) else {
        return false;
    };
    (unsafe { GetCursorPos(&mut point).is_ok() })
        && point.x >= rect.left
        && point.x < rect.right
        && point.y >= rect.top
        && point.y < rect.bottom
}

fn own_flyout_hwnd() -> Option<HWND> {
    let title = to_wide("MILocalConnect 托盘面板");
    let hwnd = unsafe { FindWindowW(PCWSTR::null(), PCWSTR(title.as_ptr())) }.ok()?;
    let mut pid = 0_u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    (pid == std::process::id() && !hwnd.0.is_null()).then_some(hwnd)
}

/// The tray flyout window belonging to this process, for the screenshot pass.
pub(crate) fn find_flyout_hwnd() -> Option<HWND> {
    own_flyout_hwnd()
}

/// Requests the tray flyout for the screenshot pass, which has no tray icon.
pub(crate) fn request_flyout_for_screenshot() {
    FLYOUT_KIND.store(0, Ordering::SeqCst);
    let _ = FLYOUT_DESIRED.try_update(Ordering::SeqCst, Ordering::SeqCst, |state| {
        Some(next_flyout_state(state, true))
    });
}

/// Shows the tray flyout off-screen without focusing it (screenshot pass).
pub(crate) fn show_flyout_window_for_screenshot() -> bool {
    use windows::Win32::UI::HiDpi::GetDpiForWindow;
    let Some(hwnd) = own_flyout_hwnd() else {
        return false;
    };
    unsafe {
        let _ = crate::appearance::set_window_corner(hwnd, false);
        let dpi = GetDpiForWindow(hwnd) as f32;
        let scale = if dpi > 0.0 { dpi / 96.0 } else { 1.0 };
        let (width, height) = flyout_size(flyout_kind());
        let width = (width * scale).round().max(1.0) as i32;
        let height = (height * scale).round().max(1.0) as i32;
        SetWindowPos(
            hwnd,
            None,
            -6000,
            -6000,
            width,
            height,
            SWP_NOACTIVATE | SWP_NOZORDER | SWP_SHOWWINDOW,
        )
        .is_ok()
    }
}

/// Shows the tray flyout anchored above the cursor within the work area.
pub fn show_flyout_window() -> bool {
    let Some(hwnd) = own_flyout_hwnd() else {
        return false;
    };
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
    };
    unsafe {
        // The flyout paints its own large rounded surface on a transparent
        // window; turn off the system corner mask so that radius is preserved.
        let _ = crate::appearance::set_window_corner(hwnd, false);
        let mut point = POINT::default();
        if GetCursorPos(&mut point).is_err() {
            return false;
        }
        let monitor = MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return false;
        }
        let area = info.rcWork;
        let dpi = windows::Win32::UI::HiDpi::GetDpiForWindow(hwnd) as f32;
        let scale = if dpi > 0.0 { dpi / 96.0 } else { 1.0 };
        let area_width = (area.right - area.left).max(1);
        let area_height = (area.bottom - area.top).max(1);
        let margin = ((12.0 * scale).round() as i32)
            .min((area_width - 1) / 2)
            .min((area_height - 1) / 2);
        let bottom_edge = flyout_bottom_edge(area, taskbar_rect());
        let available_height = (bottom_edge - area.top - 2 * margin).max(1);
        let (width, height_dips) = flyout_size(flyout_kind());
        let width = ((width * scale).round() as i32)
            .min(area_width - 2 * margin)
            .max(1);
        let height = ((height_dips * scale).round() as i32)
            .min(available_height)
            .max(1);
        let x = (point.x - width / 2).clamp(area.left + margin, area.right - width - margin);
        let min_y = area.top + margin;
        let max_y = (bottom_edge - height - margin).max(min_y);
        let y = (point.y - height).clamp(min_y, max_y);
        if SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            x,
            y,
            width,
            height,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        )
        .is_err()
        {
            return false;
        }
    }
    unsafe {
        if !SetForegroundWindow(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_HIDE);
            return false;
        }
    }
    true
}

/// Cursor position in logical (DIP) screen coordinates using `window`'s DPI.
///
/// Drag handlers need screen-space deltas because the window itself moves
/// while being resized, which keeps window-relative coordinates constant.
pub fn cursor_screen_dips(window: &gpui::Window) -> Option<(f64, f64)> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let handle = HasWindowHandle::window_handle(window).ok()?;
    let RawWindowHandle::Win32(raw) = handle.as_raw() else {
        return None;
    };
    let hwnd = HWND(raw.hwnd.get() as *mut core::ffi::c_void);
    let mut point = POINT::default();
    unsafe {
        GetCursorPos(&mut point).ok()?;
    }
    let dpi = unsafe { windows::Win32::UI::HiDpi::GetDpiForWindow(hwnd) };
    let scale = if dpi > 0 {
        f64::from(dpi) / 96.0
    } else {
        f64::from(window.scale_factor())
    };
    Some((f64::from(point.x) / scale, f64::from(point.y) / scale))
}

/// Hides the tray flyout without affecting background services.
pub fn hide_flyout_window() {
    if let Some(hwnd) = own_flyout_hwnd() {
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }
    dismiss_flyout();
}

/// Window title of the compact drag-and-drop send shelf.
pub const SHELF_TITLE: &str = "MILocalConnect 快传";
/// Rich tray panel width in DIPs.
pub const FLYOUT_W: f32 = 340.0;
/// Large corner radius of the rich tray flyout in DIPs.
pub const FLYOUT_RADIUS: f32 = 24.0;
/// Compact tray menu dimensions in DIPs. Height is the exact content sum:
/// 16 padding + 28 header + 1 divider + 3x38 items + 4x4 gaps = 175.
pub const COMPACT_FLYOUT_W: f32 = 236.0;
pub const COMPACT_FLYOUT_H: f32 = 175.0;
/// Corner radius of the compact tray menu in DIPs.
pub const COMPACT_FLYOUT_RADIUS: f32 = 12.0;

/// Current taskbar bounds. For an auto-hidden taskbar this is still its docked
/// strip, which is exactly what the flyout must stay clear of when Windows
/// reports the whole monitor as the work area.
fn taskbar_rect() -> Option<RECT> {
    let mut data = APPBARDATA {
        cbSize: u32::try_from(std::mem::size_of::<APPBARDATA>()).ok()?,
        ..Default::default()
    };
    // SAFETY: `data` is a correctly sized APPBARDATA and the call only reads
    // the taskbar bounds into it.
    if unsafe { SHAppBarMessage(ABM_GETTASKBARPOS, &mut data) } == 0 {
        return None;
    }
    Some(data.rc)
}

/// Lowest pixel the flyout may occupy, excluding its usual outer margin.
///
/// A visible bottom taskbar is already excluded from the work area. When it is
/// auto-hidden the work area reaches the monitor edge, so use the taskbar's
/// docked top edge instead and lift the flyout above it. Top, left and right
/// taskbars never reduce the bottom edge.
fn flyout_bottom_edge(work: RECT, taskbar: Option<RECT>) -> i32 {
    let Some(bar) = taskbar else {
        return work.bottom;
    };
    let bar_width = bar.right - bar.left;
    let bar_height = bar.bottom - bar.top;
    let is_bottom_dock =
        bar_width > bar_height && bar_height > 0 && bar.top > work.top && bar.bottom >= work.bottom;
    if is_bottom_dock {
        bar.top.min(work.bottom)
    } else {
        work.bottom
    }
}

/// Initial/logical size of the tray surface selected by the latest click.
pub(crate) fn flyout_size(kind: TrayFlyoutKind) -> (f32, f32) {
    match kind {
        TrayFlyoutKind::Rich => (
            FLYOUT_W,
            f32::from(crate::settings::Settings::load().effective_tray_panel_height()),
        ),
        TrayFlyoutKind::Compact => (COMPACT_FLYOUT_W, COMPACT_FLYOUT_H),
    }
}

/// Resizes the tray flyout to `height_dips` DIPs while keeping its bottom edge
/// anchored (the flyout opens above the tray icon), clamped to the work area.
///
/// The native move and resize are done in a single synchronous `SetWindowPos`
/// so the top edge tracks the pointer exactly. GPUI receives `WM_MOVE` and
/// `WM_SIZE` from that call and updates its renderer/input bounds immediately;
/// an extra `Window::resize` would schedule a second, asynchronous
/// `SetWindowPos` against stale bounds and make the flyout jump under the
/// pointer (and lose the drag).
pub fn resize_flyout_window(window: &mut gpui::Window, height_dips: f32) -> bool {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
    };
    let Ok(handle) = window.window_handle() else {
        return false;
    };
    let RawWindowHandle::Win32(raw) = handle.as_raw() else {
        return false;
    };
    let hwnd = HWND(raw.hwnd.get() as *mut core::ffi::c_void);
    let height_dips = height_dips.max(1.0);
    unsafe {
        let dpi = windows::Win32::UI::HiDpi::GetDpiForWindow(hwnd);
        let scale = if dpi > 0 {
            f64::from(dpi) / 96.0
        } else {
            f64::from(window.scale_factor())
        };
        let mut outer = RECT::default();
        if GetWindowRect(hwnd, &mut outer).is_err() {
            return false;
        }
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: u32::try_from(std::mem::size_of::<MONITORINFO>()).unwrap_or(0),
            ..Default::default()
        };
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return false;
        }
        let area = info.rcWork;
        let margin = (12.0 * scale).round() as i32;
        let bottom_edge = flyout_bottom_edge(area, taskbar_rect());
        let width = (outer.right - outer.left).max(1);
        // Keep the bottom edge anchored inside the work area and cap the
        // height by the space above it, so dragging past the top of the screen
        // stops at the margin instead of pushing the bottom edge downward.
        let bottom = outer.bottom.clamp(
            area.top + margin + 1,
            (bottom_edge - margin).max(area.top + margin + 1),
        );
        let max_h = (bottom - (area.top + margin)).max(1);
        let target_h = ((f64::from(height_dips) * scale).round() as i32).clamp(1, max_h);
        let x = outer.left.clamp(
            area.left + margin,
            (area.right - margin - width).max(area.left),
        );
        let y = bottom - target_h;
        SetWindowPos(
            hwnd,
            None,
            x,
            y,
            width,
            target_h,
            SWP_NOZORDER | SWP_NOACTIVATE,
        )
        .is_ok()
    }
}

/// Whether the primary mouse button is currently held down.
///
/// Used by the flyout's top-edge resize loop so the resize keeps tracking the
/// pointer even if the native window moves under it and GPUI stops receiving
/// window-relative move/up events.
pub fn left_mouse_button_down() -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};
    // SAFETY: `GetAsyncKeyState` only queries thread-independent key state.
    let state = unsafe { GetAsyncKeyState(i32::from(VK_LBUTTON.0)) };
    (state as u16 & 0x8000) != 0
}

/// A file drag is in progress: the poll loop should show the send shelf.
static SHELF_SHOW_REQUESTED: AtomicBool = AtomicBool::new(false);
/// The user released a drag that had shown the shelf.
static SHELF_RELEASE_REQUESTED: AtomicBool = AtomicBool::new(false);

/// Requests the manual quick-send shelf from the rich tray panel footer.
pub fn request_shelf_show() {
    SHELF_SHOW_REQUESTED.store(true, Ordering::SeqCst);
}

/// Consumes the request to show the quick-send shelf.
pub fn take_shelf_show_request() -> bool {
    SHELF_SHOW_REQUESTED.swap(false, Ordering::SeqCst)
}

/// Consumes the diagnostic shelf release request.
pub fn take_shelf_release_request() -> bool {
    SHELF_RELEASE_REQUESTED.swap(false, Ordering::SeqCst)
}

/// Whether the tray menu asked for an exit.
#[must_use]
pub fn quit_requested() -> bool {
    QUIT_REQUESTED.load(Ordering::SeqCst)
}

/// Consumes a pending shelf close request.
pub fn take_shelf_close_request() -> bool {
    SHELF_CLOSE_REQUESTED.swap(false, Ordering::SeqCst)
}

/// Updates the placement of the invisible OLE drag hot zone.
pub(crate) fn configure_hotzone(placement: crate::settings::DropShelfPlacement) {
    crate::drag_hotzone::configure(placement);
}

/// Whether a file drag is currently hovering the hidden hot zone.
pub(crate) fn drag_hot_active() -> bool {
    crate::drag_hotzone::active()
}

/// Takes paths dropped directly onto the hidden hot zone.
pub(crate) fn take_drag_hot_drop() -> Option<Vec<PathBuf>> {
    crate::drag_hotzone::take_drop()
}

/// Keeps the hidden hot zone beneath a visible shelf and back on top when hidden.
pub(crate) fn notify_shelf_visibility(visible: bool) {
    crate::drag_hotzone::set_shelf_visible(visible);
}

/// Class name of Smooth's full-screen / bar overlay windows.
///
/// Smooth (`fursonek/smooth`) keeps a topmost shell overlay above the desktop
/// and re-raises it on every foreground change. Our island and drag hot zone
/// are topmost as well, so without re-asserting our own z-order they end up
/// underneath Smooth's overlay: the island is hidden and Smooth's own drop
/// target intercepts files dragged to the saved position.
const SMOOTH_OVERLAY_CLASS: &str = "SmoothShell";

/// Whether a Smooth overlay window currently sits above `hwnd` in z-order.
fn smooth_overlay_above(hwnd: HWND) -> bool {
    let mut current = hwnd;
    for _ in 0..128 {
        let Ok(previous) = (unsafe { GetWindow(current, GW_HWNDPREV) }) else {
            return false;
        };
        if previous.0.is_null() {
            return false;
        }
        let mut class = [0_u16; 64];
        let len = unsafe { GetClassNameW(previous, &mut class) };
        if len > 0 && String::from_utf16_lossy(&class[..len as usize]) == SMOOTH_OVERLAY_CLASS {
            return true;
        }
        current = previous;
    }
    false
}

/// Re-asserts `hwnd` as the topmost window when a Smooth overlay rose above it.
pub(crate) fn keep_above_smooth_overlay(hwnd: HWND) {
    if hwnd.0.is_null() || !smooth_overlay_above(hwnd) {
        return;
    }
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
        );
    }
}

/// Keeps whichever floating MCL surface is currently visible above Smooth.
///
/// Called once per poll tick (60ms); it does no Win32 z-order work unless a
/// Smooth overlay is actually above us. The hot zone is only raised while the
/// shelf is hidden so it never covers the shelf's own drop target.
pub(crate) fn keep_surfaces_above_smooth() {
    if let Some(hwnd) = own_shelf_hwnd()
        && unsafe { IsWindowVisible(hwnd).as_bool() }
    {
        keep_above_smooth_overlay(hwnd);
        return;
    }
    crate::drag_hotzone::keep_above_smooth_overlay();
    // Keep the visible toast above the invisible hot zone after both have
    // been brought over Smooth.
    if let Some(hwnd) = own_notification_hwnd()
        && unsafe { IsWindowVisible(hwnd).as_bool() }
    {
        keep_above_smooth_overlay(hwnd);
    }
}

/// Asks the tray thread to re-apply the stored hot-zone placement.
pub(crate) fn refresh_hotzone() {
    let raw = TRAY_HWND.load(Ordering::SeqCst);
    if raw == 0 {
        return;
    }
    let hwnd = HWND(raw as *mut core::ffi::c_void);
    unsafe {
        let _ = PostMessageW(Some(hwnd), WM_HOTZONE_REFRESH, WPARAM(0), LPARAM(0));
    }
}

/// Starts the tray icon thread.
pub fn start() -> Result<(), String> {
    bind_process_id();
    std::thread::Builder::new()
        .name("mcl-tray".to_owned())
        .spawn(tray_thread)
        .map_err(|error| format!("无法启动托盘线程：{error}"))?;
    Ok(())
}

/// Records this process id so `find_panel_hwnd` only matches our own window.
///
/// Called by `start`, and by the screenshot mode, which runs without a tray.
pub fn bind_process_id() {
    let _ = MAIN_PID.set(std::process::id());
}

/// The shelf window belonging to this process, if it has been created yet.
fn own_shelf_hwnd() -> Option<HWND> {
    let title = to_wide(SHELF_TITLE);
    let hwnd = unsafe { FindWindowW(PCWSTR::null(), PCWSTR(title.as_ptr())) }.ok()?;
    let mut pid = 0_u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    (pid == std::process::id() && !hwnd.0.is_null()).then_some(hwnd)
}

/// The quick-send shelf window belonging to this process, for the screenshot pass.
pub(crate) fn find_shelf_hwnd() -> Option<HWND> {
    own_shelf_hwnd()
}

/// Whether the drag-and-drop shelf is currently on screen.
#[must_use]
pub fn is_shelf_window_visible() -> bool {
    own_shelf_hwnd().is_some_and(|hwnd| unsafe { IsWindowVisible(hwnd).as_bool() })
}

/// Whether the main panel is currently on screen.
#[must_use]
pub fn is_panel_window_visible() -> bool {
    find_panel_hwnd().is_some_and(|hwnd| unsafe { IsWindowVisible(hwnd).as_bool() })
}

/// The floating notification window belonging to this process.
fn own_notification_hwnd() -> Option<HWND> {
    let title = to_wide(crate::notification_toast::WINDOW_TITLE);
    let hwnd = unsafe { FindWindowW(PCWSTR::null(), PCWSTR(title.as_ptr())) }.ok()?;
    let mut pid = 0_u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    (pid == std::process::id() && !hwnd.0.is_null()).then_some(hwnd)
}

/// Reveal state of the notification window's DWM accent, mirroring the shelf.
/// 0 = accent present/hidden, 1 = shown off-screen, 2 = accent cleared
/// off-screen, 3 = accent cleared/hidden (ready), 4 = shown normally.
static NOTIFICATION_REVEAL_STATE: AtomicU8 = AtomicU8::new(0);
static NOTIFICATION_REVEAL_TICKS: AtomicU8 = AtomicU8::new(0);

const NOTIFY_OP_SHOW_OFFSCREEN: usize = 1;
const NOTIFY_OP_CLEAR_ACCENT: usize = 2;
const NOTIFY_OP_HIDE: usize = 3;
const NOTIFY_OP_SHOW_TOP: usize = 4;

const NOTIFY_SHOW_TICKS: u8 = 2;
const NOTIFY_CLEAR_TICKS: u8 = 4;

/// Runs one raw notification-window operation on the tray thread (or inline
/// when the tray host is unavailable, such as the screenshot pass).
fn run_notification_op(op: usize) {
    let Some(hwnd) = own_notification_hwnd() else {
        return;
    };
    unsafe {
        match op {
            NOTIFY_OP_SHOW_OFFSCREEN => {
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    -4000,
                    -4000,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            }
            NOTIFY_OP_CLEAR_ACCENT => {
                let _ = crate::appearance::clear_window_composition(hwnd);
            }
            NOTIFY_OP_HIDE => {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
            NOTIFY_OP_SHOW_TOP => {
                let Some((left, top, right, bottom)) = primary_work_area() else {
                    return;
                };
                let dpi = windows::Win32::UI::HiDpi::GetDpiForWindow(hwnd) as f32;
                let scale = if dpi > 0.0 { dpi / 96.0 } else { 1.0 };
                let margin = (12.0 * scale).round().max(0.0) as i32;
                let width = ((crate::notification_toast::WINDOW_W * scale).round().max(1.0)
                    as i32)
                    .min((right - left - 2 * margin).max(1));
                let height = ((crate::notification_toast::WINDOW_H * scale).round().max(1.0)
                    as i32)
                    .min((bottom - top - 2 * margin).max(1));
                let x = (right - margin - width).max(left + margin);
                let y = (bottom - margin - height).max(top + margin);
                let _ = SetWindowPos(
                    hwnd,
                    Some(HWND_TOPMOST),
                    x,
                    y,
                    width,
                    height,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
            }
            _ => {}
        }
    }
}

fn post_notification_op(op: usize) {
    let raw = TRAY_HWND.load(Ordering::SeqCst);
    if raw != 0 {
        let hwnd = HWND(raw as *mut core::ffi::c_void);
        unsafe {
            if PostMessageW(Some(hwnd), WM_NOTIFICATION_OP, WPARAM(op), LPARAM(0)).is_ok() {
                return;
            }
        }
    }
    run_notification_op(op);
}

/// Starts the one-time off-screen accent reset before any notification is shown.
pub(crate) fn prewarm_notification_window() {
    if NOTIFICATION_REVEAL_STATE.load(Ordering::SeqCst) != 0 {
        return;
    }
    if own_notification_hwnd().is_none() {
        return;
    }
    post_notification_op(NOTIFY_OP_SHOW_OFFSCREEN);
    NOTIFICATION_REVEAL_TICKS.store(0, Ordering::SeqCst);
    NOTIFICATION_REVEAL_STATE.store(1, Ordering::SeqCst);
}

/// Advances the notification window accent reset by one poll tick.
pub(crate) fn tick_notification_reveal() {
    let state = NOTIFICATION_REVEAL_STATE.load(Ordering::SeqCst);
    if !matches!(state, 1..=2) {
        return;
    }
    let ticks = NOTIFICATION_REVEAL_TICKS.fetch_add(1, Ordering::SeqCst) + 1;
    match state {
        1 if ticks >= NOTIFY_SHOW_TICKS => {
            post_notification_op(NOTIFY_OP_CLEAR_ACCENT);
            NOTIFICATION_REVEAL_TICKS.store(0, Ordering::SeqCst);
            NOTIFICATION_REVEAL_STATE.store(2, Ordering::SeqCst);
        }
        2 if ticks >= NOTIFY_CLEAR_TICKS => {
            post_notification_op(NOTIFY_OP_HIDE);
            NOTIFICATION_REVEAL_TICKS.store(0, Ordering::SeqCst);
            NOTIFICATION_REVEAL_STATE.store(3, Ordering::SeqCst);
        }
        _ => {}
    }
}

/// Shows the floating Fluent notification at the bottom-right of the primary
/// work area without taking focus. Returns whether it is ready and shown.
pub(crate) fn show_notification_window() -> bool {
    if own_notification_hwnd().is_none() {
        return false;
    }
    match NOTIFICATION_REVEAL_STATE.load(Ordering::SeqCst) {
        4 => {
            post_notification_op(NOTIFY_OP_SHOW_TOP);
            true
        }
        3 => {
            post_notification_op(NOTIFY_OP_SHOW_TOP);
            NOTIFICATION_REVEAL_STATE.store(4, Ordering::SeqCst);
            true
        }
        0 => {
            prewarm_notification_window();
            false
        }
        _ => false,
    }
}

/// Hides the floating notification window.
pub(crate) fn hide_notification_window() {
    if let Some(hwnd) = own_notification_hwnd() {
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
        if NOTIFICATION_REVEAL_STATE.load(Ordering::SeqCst) == 4 {
            NOTIFICATION_REVEAL_STATE.store(3, Ordering::SeqCst);
        }
    }
}

/// Pure placement for the quick-send shelf inside one monitor work area.
///
/// `work` is the monitor work area in physical pixels `(left, top, right,
/// bottom)`; `scale` is its DPI scale factor. The returned `(x, y, width,
/// height)` is in physical pixels. The shelf shrinks to fit a work area that
/// is smaller than its design size, and the bottom lift offset only moves
/// bottom anchors upward (clamped inside the work area).
#[must_use]
pub(crate) fn place_shelf(
    work: (i32, i32, i32, i32),
    scale: f32,
    design_w: f32,
    design_h: f32,
    position: crate::settings::DropShelfPosition,
    offset_dips: u16,
) -> (i32, i32, i32, i32) {
    let (left, top, right, bottom) = work;
    let scale = if scale > 0.0 { scale } else { 1.0 };
    let margin = (12.0 * scale).round().max(0.0) as i32;
    let work_w = (right - left).max(1);
    let work_h = (bottom - top).max(1);
    let width = ((design_w * scale).round().max(1.0) as i32).min((work_w - 2 * margin).max(1));
    let height = ((design_h * scale).round().max(1.0) as i32).min((work_h - 2 * margin).max(1));
    let lift = if position.is_bottom() {
        (f32::from(offset_dips) * scale).round().max(0.0) as i32
    } else {
        0
    };
    let max_x = (right - margin - width).max(left);
    let max_y = (bottom - margin - height).max(top);
    let x = if position.is_right() {
        right - margin - width
    } else if matches!(position, crate::settings::DropShelfPosition::TopCenter) {
        left + (work_w - width) / 2
    } else {
        left + margin
    }
    .clamp(left, max_x);
    let y = if position.is_bottom() {
        bottom - margin - lift - height
    } else {
        top + margin
    }
    .clamp(top, max_y);
    (x, y, width, height)
}

fn primary_work_area() -> Option<(i32, i32, i32, i32)> {
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint,
    };
    unsafe {
        let monitor = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return None;
        }
        let area = info.rcWork;
        Some((area.left, area.top, area.right, area.bottom))
    }
}

/// Physical pixels the window frame adds around the GPUI client surface.
fn shelf_frame_extents(hwnd: HWND) -> (i32, i32) {
    unsafe {
        let mut outer = RECT::default();
        let mut client = RECT::default();
        if GetWindowRect(hwnd, &mut outer).is_err() || GetClientRect(hwnd, &mut client).is_err() {
            return (0, 0);
        }
        (
            ((outer.right - outer.left) - (client.right - client.left)).max(0),
            ((outer.bottom - outer.top) - (client.bottom - client.top)).max(0),
        )
    }
}

/// Places a shelf window in one primary work area.
///
/// Presets keep their historical edge, margin and lift semantics. A saved
/// position stores the top-left corner as a fraction of the available travel
/// range, so the whole window stays inside the work area at any size or DPI.
#[must_use]
pub(crate) fn positioned_shelf_rect(
    work: (i32, i32, i32, i32),
    scale: f32,
    frame_w: i32,
    frame_h: i32,
    content_w: f32,
    content_h: f32,
    placement: crate::settings::DropShelfPlacement,
) -> (i32, i32, i32, i32) {
    use crate::settings::DropShelfPlacement;

    let (left, top, right, bottom) = work;
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let scale_dimension = |value: f32, frame: i32| {
        let size = if value.is_finite() {
            value.max(1.0)
        } else {
            1.0
        };
        ((size * scale).round().max(1.0) as i32).saturating_add(frame.max(0))
    };
    let outer_w = scale_dimension(content_w, frame_w);
    let outer_h = scale_dimension(content_h, frame_h);
    let work_w = (right - left).max(1);
    let work_h = (bottom - top).max(1);

    match placement {
        DropShelfPlacement::Normalized { x, y } => {
            let width = outer_w.min(work_w);
            let height = outer_h.min(work_h);
            let nx = if x.is_finite() {
                x.clamp(0.0, 1.0)
            } else {
                0.0
            };
            let ny = if y.is_finite() {
                y.clamp(0.0, 1.0)
            } else {
                0.0
            };
            let collapsed_h =
                scale_dimension(crate::drop_shelf::shelf_window_size(false, 0).1, frame_h)
                    .min(work_h);
            let travel_x = (work_w - width).max(0);
            let travel_y = (work_h - collapsed_h).max(0);
            let x = left + (f64::from(nx) * f64::from(travel_x)).round() as i32;
            let collapsed_y = top + (f64::from(ny) * f64::from(travel_y)).round() as i32;
            // A bottom-half shelf grows upward, a top-half shelf grows
            // downward. Keep the capsule itself at the saved position while
            // the device picker opens or closes.
            let shift = if placement.is_bottom() {
                (height - collapsed_h).max(0)
            } else {
                0
            };
            let y = (collapsed_y - shift).clamp(top, top + (work_h - height).max(0));
            (x, y, width, height)
        }
        DropShelfPlacement::Preset { position, offset } => {
            let margin = (12.0 * scale).round().max(0.0) as i32;
            let width = outer_w.min((work_w - 2 * margin).max(1));
            let height = outer_h.min((work_h - 2 * margin).max(1));
            let lift = if position.is_bottom() {
                (f32::from(offset) * scale).round().max(0.0) as i32
            } else {
                0
            };
            let max_x = (right - margin - width).max(left);
            let x = if position.is_right() {
                right - margin - width
            } else if matches!(position, crate::settings::DropShelfPosition::TopCenter) {
                left + (work_w - width) / 2
            } else {
                left + margin
            }
            .clamp(left, max_x);
            let max_y = (bottom - margin - height).max(top);
            let y = if position.is_bottom() {
                bottom - margin - lift - height
            } else {
                top + margin
            }
            .clamp(top, max_y);
            (x, y, width, height)
        }
    }
}

/// Positions the shelf at its saved placement or legacy preset.
pub fn position_shelf_window(
    placement: crate::settings::DropShelfPlacement,
    expanded: bool,
    rows: usize,
) {
    let Some(hwnd) = own_shelf_hwnd() else {
        return;
    };
    if crate::screenshot::is_active() {
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                None,
                -6000,
                -6000,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        return;
    }
    let Some(work) = primary_work_area() else {
        return;
    };
    let dpi = unsafe { windows::Win32::UI::HiDpi::GetDpiForWindow(hwnd) } as f32;
    let scale = if dpi > 0.0 { dpi / 96.0 } else { 1.0 };
    let (frame_w, frame_h) = shelf_frame_extents(hwnd);
    let (content_w, content_h) = crate::drop_shelf::shelf_window_size(expanded, rows);
    let (x, y, _width, _height) = positioned_shelf_rect(
        work, scale, frame_w, frame_h, content_w, content_h, placement,
    );
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            None,
            x,
            y,
            0,
            0,
            // GPUI's Window::resize owns native resizing: it updates the
            // renderer and input layout together. Resizing synchronously here
            // leaves DirectComposition at the old height, so an expanded
            // picker is laid out in a clipped surface. Reposition only; the
            // poller asks GPUI to resize the window to the same content size.
            SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER,
        );
    }
}

static SHELF_DRAG_ACTIVE: AtomicBool = AtomicBool::new(false);
static SHELF_DRAG_GRAB_X: AtomicIsize = AtomicIsize::new(0);
static SHELF_DRAG_GRAB_Y: AtomicIsize = AtomicIsize::new(0);

/// Starts the placement editor drag without entering Win32's modal move loop.
/// GPUI invokes this from inside an update, where a nested `SendMessageW`
/// loop would re-enter the already borrowed app state. The poll loop advances
/// the window from the physical cursor position instead.
pub(crate) fn begin_shelf_drag() {
    let Some(hwnd) = own_shelf_hwnd() else {
        return;
    };
    let mut cursor = POINT::default();
    let mut outer = RECT::default();
    unsafe {
        if GetCursorPos(&mut cursor).is_err() || GetWindowRect(hwnd, &mut outer).is_err() {
            return;
        }
        let _ = SetCapture(hwnd);
    }
    SHELF_DRAG_GRAB_X.store(cursor.x as isize - outer.left as isize, Ordering::SeqCst);
    SHELF_DRAG_GRAB_Y.store(cursor.y as isize - outer.top as isize, Ordering::SeqCst);
    SHELF_DRAG_ACTIVE.store(true, Ordering::SeqCst);
}

/// Stops the placement editor drag and hands mouse input back to the desktop.
pub(crate) fn end_shelf_drag() {
    if SHELF_DRAG_ACTIVE.swap(false, Ordering::SeqCst) {
        unsafe {
            let _ = ReleaseCapture();
        }
    }
}

/// Moves the placement preview with the physical cursor while the mouse
/// button is held, clamped so the whole window stays in the primary work area.
/// Returns whether the window moved on this tick.
pub(crate) fn advance_shelf_drag() -> bool {
    if !SHELF_DRAG_ACTIVE.load(Ordering::SeqCst) {
        return false;
    }
    if !left_mouse_button_down() {
        end_shelf_drag();
        return false;
    }
    let Some(hwnd) = own_shelf_hwnd() else {
        end_shelf_drag();
        return false;
    };
    let Some(work) = primary_work_area() else {
        return false;
    };
    let mut cursor = POINT::default();
    let mut outer = RECT::default();
    if unsafe { GetCursorPos(&mut cursor) }.is_err() {
        return false;
    }
    if unsafe { GetWindowRect(hwnd, &mut outer) }.is_err() {
        return false;
    }
    let grab_x = SHELF_DRAG_GRAB_X.load(Ordering::SeqCst);
    let grab_y = SHELF_DRAG_GRAB_Y.load(Ordering::SeqCst);
    let width = outer.right - outer.left;
    let height = outer.bottom - outer.top;
    let min_x = work.0;
    let min_y = work.1;
    let max_x = (work.2 - width).max(min_x);
    let max_y = (work.3 - height).max(min_y);
    let x = (cursor.x as isize - grab_x).clamp(min_x as isize, max_x as isize) as i32;
    let y = (cursor.y as isize - grab_y).clamp(min_y as isize, max_y as isize) as i32;
    if x == outer.left && y == outer.top {
        return false;
    }
    unsafe {
        SetWindowPos(
            hwnd,
            None,
            x,
            y,
            0,
            0,
            SWP_NOACTIVATE | SWP_NOSIZE | SWP_NOZORDER,
        )
        .is_ok()
    }
}

/// The rectangle of the fully visible 60% capsule (excluding its soft shadow)
/// inside the hidden hot-zone window.
pub(crate) fn shelf_hot_rect(
    placement: crate::settings::DropShelfPlacement,
) -> Option<(i32, i32, i32, i32)> {
    let hwnd = own_shelf_hwnd()?;
    let work = primary_work_area()?;
    let dpi = unsafe { windows::Win32::UI::HiDpi::GetDpiForWindow(hwnd) } as f32;
    let scale = if dpi > 0.0 { dpi / 96.0 } else { 1.0 };
    let (frame_w, frame_h) = shelf_frame_extents(hwnd);
    let (content_w, content_h) = crate::drop_shelf::shelf_window_size(false, 0);
    let (x, y, width, height) = positioned_shelf_rect(
        work, scale, frame_w, frame_h, content_w, content_h, placement,
    );
    let capsule_w = (crate::drop_shelf::SHELF_W * scale).round().max(1.0) as i32;
    let capsule_h = (crate::drop_shelf::SHELF_H * scale).round().max(1.0) as i32;
    let capsule_w = capsule_w.min(width);
    let capsule_h = capsule_h.min(height);
    Some((
        x + (width - capsule_w) / 2,
        y + (height - capsule_h) / 2,
        capsule_w,
        capsule_h,
    ))
}

/// Reads the current window rectangle back as a normalized primary-work-area
/// placement. Called only after a successful drag in the placement editor.
pub(crate) fn current_shelf_placement() -> Option<(f32, f32)> {
    let hwnd = own_shelf_hwnd()?;
    let work = primary_work_area()?;
    let mut outer = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut outer) }.is_err() {
        return None;
    }
    Some(normalized_shelf_origin(work, &outer))
}

fn normalized_shelf_origin(work: (i32, i32, i32, i32), outer: &RECT) -> (f32, f32) {
    let (left, top, right, bottom) = work;
    let width = outer.right - outer.left;
    let height = outer.bottom - outer.top;
    let travel_x = ((right - left) - width).max(0);
    let travel_y = ((bottom - top) - height).max(0);
    let x = if travel_x > 0 {
        ((outer.left - left) as f32 / travel_x as f32).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let y = if travel_y > 0 {
        ((outer.top - top) as f32 / travel_y as f32).clamp(0.0, 1.0)
    } else {
        0.0
    };
    (x, y)
}

/// Reveal state of the shelf window's DWM accent.
///
/// GPUI's `Transparent` appearance installs a DWM accent policy that hides
/// the DirectComposition surface (only the frame/old pixels stayed visible).
/// DWM only accepts the accent reset while the window is visible and only
/// rebuilds the composed surface after an off-screen show/clear/hide cycle
/// followed by a fresh show, so the very first reveal runs that sequence with
/// the window parked off-screen (nothing can flash on screen because the
/// accent still hides the content) and then repositions it at its anchor.
/// Later reveals reuse the already reset accent.
///
/// The raw Win32 calls are posted to the tray thread instead of running
/// inline on the GPUI thread: calling them from inside the GPUI update cycle
/// left the composed surface stale, while cross-thread calls are processed
/// through the normal window-message loop (the same way an external caller
/// behaves) and make DWM rebuild the surface.
///
/// States: 0 = accent present, hidden; 1 = accent present, shown off-screen;
/// 2 = accent cleared off-screen; 3 = accent cleared, hidden (ready to be
/// positioned and shown); 4 = accent cleared, shown normally.
static SHELF_REVEAL_STATE: AtomicU8 = AtomicU8::new(0);
static SHELF_REVEAL_TICKS: AtomicU8 = AtomicU8::new(0);
static SHELF_REVEAL_WANTED: AtomicBool = AtomicBool::new(false);

/// Poll ticks (`POLL_INTERVAL`, 60 ms) spent in each reveal stage.
const REVEAL_SHOW_TICKS: u8 = 4;
const REVEAL_CLEAR_TICKS: u8 = 8;
const REVEAL_HIDE_TICKS: u8 = 5;

const SHELF_OP_SHOW_OFFSCREEN: usize = 1;
const SHELF_OP_CLEAR_ACCENT: usize = 2;
const SHELF_OP_HIDE: usize = 3;
const SHELF_OP_SHOW_TOP: usize = 4;

/// Shows the shelf topmost without activating it.
fn shelf_show_topmost(hwnd: HWND) {
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
        );
    }
}

/// Executes one raw shelf window operation.
fn run_shelf_op(op: usize) {
    let Some(hwnd) = own_shelf_hwnd() else {
        return;
    };
    unsafe {
        match op {
            SHELF_OP_SHOW_OFFSCREEN => {
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    -4000,
                    -4000,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            }
            SHELF_OP_CLEAR_ACCENT => {
                let _ = crate::appearance::clear_window_composition(hwnd);
            }
            SHELF_OP_HIDE => {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
            SHELF_OP_SHOW_TOP => shelf_show_topmost(hwnd),
            _ => {}
        }
    }
}

/// Runs a raw shelf operation on the tray thread, falling back to the caller
/// when the tray host is not available.
fn post_shelf_op(op: usize) {
    let raw = TRAY_HWND.load(Ordering::SeqCst);
    if raw != 0 {
        let hwnd = HWND(raw as *mut core::ffi::c_void);
        unsafe {
            if PostMessageW(Some(hwnd), WM_SHELF_OP, WPARAM(op), LPARAM(0)).is_ok() {
                return;
            }
        }
    }
    run_shelf_op(op);
}

/// Requests the positioned send shelf to be shown topmost without taking
/// focus away from the window the file is being dragged from.
pub fn show_shelf_window() {
    SHELF_REVEAL_WANTED.store(true, Ordering::SeqCst);
    match SHELF_REVEAL_STATE.load(Ordering::SeqCst) {
        4 => post_shelf_op(SHELF_OP_SHOW_TOP),
        3 => {
            post_shelf_op(SHELF_OP_SHOW_TOP);
            SHELF_REVEAL_STATE.store(4, Ordering::SeqCst);
        }
        0 => {
            // Park the window off-screen while the accent still hides the
            // content; the poll loop clears the accent on a later tick and
            // hands back control once the surface can be rebuilt.
            post_shelf_op(SHELF_OP_SHOW_OFFSCREEN);
            SHELF_REVEAL_TICKS.store(0, Ordering::SeqCst);
            SHELF_REVEAL_STATE.store(1, Ordering::SeqCst);
        }
        _ => {}
    }
}

/// Advances the shelf accent reveal by one poll tick. Returns `true` on the
/// tick the accent reset is settled and the caller should reposition the
/// (still hidden) shelf at its anchor and call [`show_shelf_window`] again.
pub fn tick_shelf_reveal() -> bool {
    if !SHELF_REVEAL_WANTED.load(Ordering::SeqCst) {
        return false;
    }
    let state = SHELF_REVEAL_STATE.load(Ordering::SeqCst);
    if !matches!(state, 1..=3) {
        return false;
    }
    let ticks = SHELF_REVEAL_TICKS.fetch_add(1, Ordering::SeqCst) + 1;
    match state {
        1 if ticks >= REVEAL_SHOW_TICKS => {
            post_shelf_op(SHELF_OP_CLEAR_ACCENT);
            SHELF_REVEAL_TICKS.store(0, Ordering::SeqCst);
            SHELF_REVEAL_STATE.store(2, Ordering::SeqCst);
            false
        }
        2 if ticks >= REVEAL_CLEAR_TICKS => {
            post_shelf_op(SHELF_OP_HIDE);
            SHELF_REVEAL_TICKS.store(0, Ordering::SeqCst);
            SHELF_REVEAL_STATE.store(3, Ordering::SeqCst);
            false
        }
        3 if ticks >= REVEAL_HIDE_TICKS => {
            SHELF_REVEAL_TICKS.store(0, Ordering::SeqCst);
            true
        }
        _ => false,
    }
}

/// Resizes one of this process's GPUI windows to `content_width × content_height`
/// logical pixels while keeping it centred on its old position and clamped to
/// the monitor's work area. Used when a mirrored phone rotates between portrait
/// and landscape: the window must grow sideways, not become a small landscape
/// letterbox inside a tall portrait frame.
pub fn fit_own_window_content(
    window: &mut gpui::Window,
    content_width: f32,
    content_height: f32,
) -> bool {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
    };

    let hwnd = {
        let Ok(handle) = window.window_handle() else {
            return false;
        };
        let RawWindowHandle::Win32(raw) = handle.as_raw() else {
            return false;
        };
        HWND(raw.hwnd.get() as *mut core::ffi::c_void)
    };
    unsafe {
        let dpi = windows::Win32::UI::HiDpi::GetDpiForWindow(hwnd);
        let scale = if dpi > 0 {
            f64::from(dpi) / 96.0
        } else {
            f64::from(window.scale_factor())
        };
        let mut outer = RECT::default();
        let mut client = RECT::default();
        if GetWindowRect(hwnd, &mut outer).is_err() || GetClientRect(hwnd, &mut client).is_err() {
            return false;
        }
        let frame_w = ((outer.right - outer.left) - (client.right - client.left)).max(0);
        let frame_h = ((outer.bottom - outer.top) - (client.bottom - client.top)).max(0);
        let target_w =
            ((f64::from(content_width.max(1.0)) * scale).round() as i32).saturating_add(frame_w);
        let target_h =
            ((f64::from(content_height.max(1.0)) * scale).round() as i32).saturating_add(frame_h);

        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: u32::try_from(std::mem::size_of::<MONITORINFO>()).unwrap_or(0),
            ..Default::default()
        };
        let mut work = RECT::default();
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            let _ = SystemParametersInfoW(
                SPI_GETWORKAREA,
                0,
                Some((&mut work as *mut RECT).cast()),
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
            );
        } else {
            work = info.rcWork;
        }

        let old_cx = (outer.left + outer.right) / 2;
        let old_cy = (outer.top + outer.bottom) / 2;
        let max_x = (work.right - target_w).max(work.left);
        let max_y = (work.bottom - target_h).max(work.top);
        let x = (old_cx - target_w / 2).clamp(work.left, max_x);
        let y = (old_cy - target_h / 2).clamp(work.top, max_y);
        // Move only here; let GPUI's own `Window::resize` change the size. A
        // synchronous SetWindowPos resize re-enters GPUI's renderer resize
        // from inside the effect cycle and left the swap chain/UI at a stale
        // size (white area after shrinking back from landscape). GPUI's resize
        // queues the native size change on its foreground executor, so the
        // renderer, input hitboxes and window bounds always agree.
        let moved = SetWindowPos(
            hwnd,
            None,
            x,
            y,
            0,
            0,
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOSIZE,
        )
        .is_ok();
        if !moved {
            return false;
        }
    }
    window.resize(gpui::size(
        gpui::px(content_width.max(1.0)),
        gpui::px(content_height.max(1.0)),
    ));
    true
}

/// Hides the send shelf; the window and its view stay alive for the next drag.
pub fn hide_shelf_window() {
    end_shelf_drag();
    SHELF_REVEAL_WANTED.store(false, Ordering::SeqCst);
    let state = SHELF_REVEAL_STATE.load(Ordering::SeqCst);
    SHELF_REVEAL_TICKS.store(0, Ordering::SeqCst);
    if let Some(hwnd) = own_shelf_hwnd() {
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }
    SHELF_REVEAL_STATE.store(if state >= 2 { 3 } else { 0 }, Ordering::SeqCst);
}

/// Tray thread body: register the class, add the icon, pump messages.
fn tray_thread() {
    eprintln!("[tray] 线程已启动");
    unsafe {
        let class_name = w!("MclTrayHost");
        let hinstance = HINSTANCE(GetModuleHandleW(None).expect("GetModuleHandleW failed").0);
        let wc = WNDCLASSW {
            lpfnWndProc: Some(tray_wndproc),
            lpszClassName: class_name,
            hInstance: hinstance,
            ..Default::default()
        };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class_name,
            w!("MclTrayHost"),
            WINDOW_STYLE(0),
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            0,
            0,
            None,
            None,
            Some(hinstance),
            None,
        )
        .expect("CreateWindowExW for tray host");
        // Publish the host window immediately: even if the first icon
        // registration fails, the message loop below keeps running and retries,
        // and other threads may still reach the window.
        TRAY_HWND.store(hwnd.0 as isize, Ordering::SeqCst);

        // Explorer broadcasts TaskbarCreated after it (re)starts. Every
        // notification-area icon registered with the old Explorer is dropped
        // at that moment, so the tray must re-add its icon on that message.
        let taskbar_created = RegisterWindowMessageW(w!("TaskbarCreated"));
        if taskbar_created == 0 {
            eprintln!("[tray] 无法注册 TaskbarCreated 消息");
        } else {
            TASKBAR_CREATED_MSG.store(taskbar_created, Ordering::SeqCst);
        }

        // The icon is already embedded in the executable's resources. Extract
        // it directly instead of requiring write access to AppData: read-only
        // or otherwise protected profiles must still get a working tray icon.
        let hicon = load_app_icon();
        TRAY_ICON.store(hicon.0 as isize, Ordering::SeqCst);

        let nid = tray_icon_data(hwnd);
        // Explorer may still be bringing up the taskbar just after login, or
        // may briefly reject NIM_ADD right after a previous tray host exited.
        // Keep trying for a short while instead of giving up the icon (and
        // the only way to reach a quiet login launch) on the first failure.
        let mut added = BOOL(0);
        for attempt in 0..20 {
            added = Shell_NotifyIconW(NIM_ADD, &nid);
            if added.as_bool() {
                break;
            }
            if attempt < 19 {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
        eprintln!("[tray] Shell_NotifyIconW = {:?}", added);
        if !added.as_bool() {
            // Never abandon the message loop: the periodic health timer below
            // keeps retrying, and Explorer may not be ready yet (for example
            // when autostarting at login) or may restart it later. Returning
            // here is how the icon could stay missing for the whole session.
            TRAY_ICON_WARNED.store(true, Ordering::SeqCst);
            crate::logger::write_line(
                "WARN",
                "托盘图标注册失败（Shell_NotifyIconW），将定时重试直到成功",
            );
            eprintln!("<- 托盘图标注册失败，将定时重试");
        } else {
            TRAY_ICON_WARNED.store(false, Ordering::SeqCst);
        }

        // Periodic health check: Explorer can silently drop a notification
        // icon (display/DPI changes, shell glitches, sleep/resume). Without a
        // watchdog the icon disappears until the next restart.
        if SetTimer(Some(hwnd), TRAY_HEALTH_TIMER, TRAY_HEALTH_INTERVAL_MS, None) == 0 {
            crate::logger::write_line("WARN", "无法安装托盘图标健康检查定时器");
            eprintln!("[tray] 无法安装托盘图标健康检查定时器");
        }

        // The hidden OLE drop-target hot zone must live on this message-pumping
        // thread so Explorer/browser drags can reach it. Keep it alive until
        // the loop exits; dropping revokes the drop target and destroys it.
        let hotzone = crate::drag_hotzone::create();
        if hotzone.is_none() {
            eprintln!("[tray] 拖拽热区注册失败，无法通过文件拖入呼出悬浮岛");
        }
        let _hotzone = hotzone;

        let mut msg = Default::default();
        loop {
            let result = GetMessageW(&mut msg, None, 0, 0);
            // 0 is WM_QUIT; -1 is a message-loop error. Both end the pump;
            // treating -1 as "true" would spin forever.
            if result.0 == 0 || result.0 == -1 {
                break;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        drop(_hotzone);

        let _ = KillTimer(Some(hwnd), TRAY_HEALTH_TIMER);
        TRAY_HWND.store(0, Ordering::SeqCst);
        TASKBAR_CREATED_MSG.store(0, Ordering::SeqCst);
        let mut cleanup = nid;
        cleanup.uFlags = NOTIFY_ICON_DATA_FLAGS(NIF_MESSAGE.0);
        let _ = Shell_NotifyIconW(NIM_DELETE, &cleanup);
        TRAY_ICON.store(0, Ordering::SeqCst);
        let _ = DestroyIcon(hicon);
    }
}

/// Builds the notification-area data for the tray icon (uid 1).
fn tray_icon_data(hwnd: HWND) -> NOTIFYICONDATAW {
    let mut tips = [0_u16; 128];
    for (slot, unit) in tips.iter_mut().zip("MILocalConnect".encode_utf16()) {
        *slot = unit;
    }
    let icon = TRAY_ICON.load(Ordering::SeqCst) as *mut core::ffi::c_void;
    NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NOTIFY_ICON_DATA_FLAGS(NIF_MESSAGE.0 | NIF_ICON.0 | NIF_TIP.0),
        uCallbackMessage: WM_TRAY_CALLBACK,
        hIcon: HICON(icon),
        szTip: tips,
        ..Default::default()
    }
}

/// Whether Explorer still knows about our notification-area icon.
fn tray_icon_registered(hwnd: HWND) -> bool {
    let id = NOTIFYICONIDENTIFIER {
        cbSize: std::mem::size_of::<NOTIFYICONIDENTIFIER>() as u32,
        hWnd: hwnd,
        uID: 1,
        guidItem: Default::default(),
    };
    unsafe { Shell_NotifyIconGetRect(&id).is_ok() }
}

/// Adds or refreshes the tray icon with the current icon handle.
fn add_tray_icon(hwnd: HWND) -> bool {
    let nid = tray_icon_data(hwnd);
    unsafe { Shell_NotifyIconW(NIM_ADD, &nid).as_bool() }
}

/// Re-adds the icon after Explorer restarted its taskbar.
fn handle_taskbar_created(hwnd: HWND) {
    crate::logger::write_line("INFO", "收到 TaskbarCreated，资源管理器已重启，重新注册托盘图标");
    TRAY_ICON_WARNED.store(false, Ordering::SeqCst);
    if add_tray_icon(hwnd) {
        crate::logger::write_line("INFO", "托盘图标已重新注册（资源管理器重启）");
        eprintln!("[tray] 托盘图标已重新注册（资源管理器重启）");
    } else {
        TRAY_ICON_WARNED.store(true, Ordering::SeqCst);
        crate::logger::write_line(
            "WARN",
            "托盘图标重新注册失败（资源管理器重启），将继续定时重试",
        );
    }
}

/// Periodic watchdog: re-add the icon if Explorer no longer lists it.
fn check_tray_icon(hwnd: HWND) {
    if tray_icon_registered(hwnd) {
        TRAY_ICON_WARNED.store(false, Ordering::SeqCst);
        return;
    }
    let first = !TRAY_ICON_WARNED.swap(true, Ordering::SeqCst);
    if first {
        crate::logger::write_line("WARN", "托盘图标已丢失（Shell_NotifyIconGetRect 查询不到），正在重新注册");
    }
    let added = add_tray_icon(hwnd);
    if added {
        if first {
            crate::logger::write_line("INFO", "托盘图标已重新注册（健康检查）");
        }
    } else if first {
        crate::logger::write_line("WARN", "托盘图标重新注册失败（健康检查），将继续定时重试");
    }
}

/// Loads the application icon from this executable's embedded resources.
fn load_app_icon() -> HICON {
    unsafe {
        if let Ok(executable) = std::env::current_exe() {
            let wide = to_wide(&executable.to_string_lossy());
            let mut icon = HICON::default();
            if ExtractIconExW(PCWSTR(wide.as_ptr()), 0, Some(&mut icon), None, 1) > 0
                && !icon.0.is_null()
            {
                return icon;
            }
        }
        LoadIconW(None, IDI_APPLICATION).unwrap_or_default()
    }
}

/// The tray host window procedure.
unsafe extern "system" fn tray_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_TIMER && wparam.0 == TRAY_HEALTH_TIMER {
        check_tray_icon(hwnd);
        return LRESULT(0);
    }
    let taskbar_created = TASKBAR_CREATED_MSG.load(Ordering::SeqCst);
    if taskbar_created != 0 && msg == taskbar_created {
        handle_taskbar_created(hwnd);
        return LRESULT(0);
    }
    if msg == WM_SHELF_HIDE {
        SHELF_RELEASE_REQUESTED.store(true, Ordering::SeqCst);
        return LRESULT(0);
    }
    if msg == WM_HOTZONE_REFRESH {
        crate::drag_hotzone::reposition();
        return LRESULT(0);
    }
    if msg == WM_SHELF_OP {
        run_shelf_op(wparam.0);
        return LRESULT(0);
    }
    if msg == WM_NOTIFICATION_OP {
        run_notification_op(wparam.0);
        return LRESULT(0);
    }
    if msg == WM_OPEN_PANEL_REQUEST {
        SHOW_REQUESTED.store(true, Ordering::SeqCst);
        return LRESULT(0);
    }
    if msg == WM_POWERBROADCAST && matches!(wparam.0, PBT_APMRESUMESUSPEND | PBT_APMRESUMEAUTOMATIC)
    {
        WAKE_REQUESTED.store(true, Ordering::SeqCst);
        return LRESULT(1);
    }
    if msg == WM_TRAY_CALLBACK {
        match (lparam.0 & 0xFFFF) as u32 {
            WM_LBUTTONUP => {
                if toggle_flyout(TrayFlyoutKind::Rich) {
                    FLYOUT_DISCOVER_REQUESTED.store(true, Ordering::SeqCst);
                }
            }
            WM_RBUTTONUP => {
                toggle_flyout(TrayFlyoutKind::Compact);
            }
            _ => {}
        }
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// Left click toggles the main panel: visible panels hide, hidden ones show.
///
/// The click point is captured because the panel is anchored to the tray
/// icon: the window centres horizontally on it and sits just above.
fn toggle_panel() {
    let mut point = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut point);
    }
    CLICK_X.store(point.x, Ordering::SeqCst);
    CLICK_Y.store(point.y, Ordering::SeqCst);
    let Some(hwnd) = find_panel_hwnd() else {
        return;
    };
    unsafe {
        if IsWindowVisible(hwnd).as_bool() {
            // The view fades out first and then hides itself.
            request_hide();
        } else {
            show_panel();
        }
    }
}

/// Requests the gpui main loop to reveal the panel.
///
/// The poll loop positions the window first and only then shows it, so the
/// panel never paints a frame at its creation position before moving, and
/// the view plays its open animation on that first visible frame.
pub(crate) fn show_panel() {
    SHOW_REQUESTED.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Consumes a pending show request (polled from the gpui main loop).
pub fn take_show_request() -> bool {
    SHOW_REQUESTED.swap(false, std::sync::atomic::Ordering::SeqCst)
}

static SHOW_REQUESTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Requests the gpui main loop to dismiss the panel with its close
/// animation. The tray thread cannot hide the window directly: the fade has
/// to be rendered first, and only then is the Win32 window hidden.
pub(crate) fn request_hide() {
    HIDE_REQUESTED.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Consumes a pending hide request (polled from the gpui main loop).
pub fn take_hide_request() -> bool {
    HIDE_REQUESTED.swap(false, std::sync::atomic::Ordering::SeqCst)
}

static HIDE_REQUESTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Consumes a pending system-wake notification delivered via `WM_POWERBROADCAST`.
pub fn take_wake_request() -> bool {
    WAKE_REQUESTED.swap(false, Ordering::SeqCst)
}

static WAKE_REQUESTED: AtomicBool = AtomicBool::new(false);

/// Whether Windows has visual animations enabled (Settings → Accessibility →
/// Visual effects). Off means the user asked for no motion, so the panel
/// shows and hides instantly instead.
#[must_use]
pub fn animations_enabled() -> bool {
    let mut enabled = BOOL(0);
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some((&mut enabled as *mut BOOL).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    ok.is_ok() && enabled.as_bool()
}

/// Screen coordinates of the last tray click (the tray icon position).
static CLICK_X: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
static CLICK_Y: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

/// Consumes the last tray-click position (physical pixels).
#[must_use]
pub fn take_click_point() -> Option<(i32, i32)> {
    let x = CLICK_X.swap(0, Ordering::SeqCst);
    let y = CLICK_Y.swap(0, Ordering::SeqCst);
    if x == 0 && y == 0 { None } else { Some((x, y)) }
}

/// Tray host window, stored once the icon is registered so other threads can
/// raise balloon notifications through it.
static TRAY_HWND: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

/// Action requested when the user clicks a synced phone notification toast.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToastActivation {
    /// Target phone short DID when known.
    pub peer_did: String,
    /// Target phone socket address (`ip:port`) when known.
    pub peer_addr: String,
    /// Source Android package name (e.g. `com.tencent.mm`).
    pub package_name: String,
    /// Human-readable app name (e.g. `微信`).
    pub app_name: String,
}

static TOAST_ACTIVATIONS: OnceLock<std::sync::Mutex<Vec<ToastActivation>>> = OnceLock::new();

fn toast_activations() -> &'static std::sync::Mutex<Vec<ToastActivation>> {
    TOAST_ACTIVATIONS.get_or_init(|| std::sync::Mutex::new(Vec::new()))
}

/// Drains any pending phone-notification toast clicks.
#[must_use]
pub fn take_toast_activations() -> Vec<ToastActivation> {
    toast_activations()
        .lock()
        .map(|mut q| std::mem::take(&mut *q))
        .unwrap_or_default()
}

/// Windows toast notification permission state reported by `ToastNotifier::Setting`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationPermission {
    /// Notifications are enabled and allowed to show banners.
    Enabled,
    /// Disabled specifically for MILocalConnect in Windows Settings.
    DisabledForApp,
    /// Disabled globally by the user (or Focus Assist / Do Not Disturb).
    DisabledForUser,
    /// Blocked by enterprise Group Policy.
    DisabledByPolicy,
    /// Could not query WinRT toast notifier (e.g. headless test or missing AUMID).
    Unknown,
}

impl NotificationPermission {
    /// Human-readable warning text when notifications cannot pop banners, or `None` when OK.
    #[must_use]
    pub const fn warning(self) -> Option<&'static str> {
        match self {
            Self::Enabled | Self::Unknown => None,
            Self::DisabledForApp => Some("Windows 设置中已关闭 MILocalConnect 的通知横幅权限"),
            Self::DisabledForUser => Some("系统全局通知已关闭，无法弹出通知横幅"),
            Self::DisabledByPolicy => Some("系统组策略已禁用应用通知横幅"),
        }
    }
}

/// Queries Windows' `ToastNotifier.Setting` to detect disabled toast permissions.
#[must_use]
pub fn check_notification_permission() -> NotificationPermission {
    use windows::UI::Notifications::{NotificationSetting, ToastNotificationManager};
    use windows::core::HSTRING;

    let Ok(notifier) = ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(
        crate::APP_USER_MODEL_ID,
    )) else {
        return NotificationPermission::Unknown;
    };
    match notifier.Setting() {
        Ok(NotificationSetting::Enabled) => NotificationPermission::Enabled,
        Ok(NotificationSetting::DisabledForApplication) => NotificationPermission::DisabledForApp,
        Ok(NotificationSetting::DisabledForUser) => NotificationPermission::DisabledForUser,
        Ok(NotificationSetting::DisabledByGroupPolicy) => NotificationPermission::DisabledByPolicy,
        _ => NotificationPermission::Unknown,
    }
}

/// Writes the embedded notification icon to `%APPDATA%\MILocalConnect\icon.png`
/// and returns its path.
///
/// Windows' `IconUri` for an unpackaged AUMID and third-party notification
/// shells (Smooth resolves the icon through WIC and cannot decode a `.exe`)
/// both need a real image file, not the executable path.
fn materialize_app_icon() -> Option<PathBuf> {
    const ICON_PNG: &[u8] = include_bytes!("../assets/logo.png");
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::current_exe().ok()?.parent().map(PathBuf::from))?;
    let dir = base.join("MILocalConnect");
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join("icon.png");
    if std::fs::read(&path).ok().as_deref() != Some(ICON_PNG) {
        std::fs::write(&path, ICON_PNG).ok()?;
    }
    Some(path)
}

/// Registers this unpackaged app's AUMID under the current user.
///
/// Windows silently drops WinRT toasts from an unpackaged desktop app that has
/// only called `SetCurrentProcessExplicitAppUserModelID` but never registered
/// the AUMID (`HKCU\Software\Classes\AppUserModelId\<id>`); the toast call can
/// even return success. The registration also gives the app its name/icon
/// under Settings → Notifications.
pub fn register_app_identity() {
    use windows::Win32::Foundation::WIN32_ERROR;
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey,
        RegCreateKeyExW, RegSetValueExW,
    };
    use windows::core::{HSTRING, PCWSTR, w};

    unsafe {
        let subkey = HSTRING::from(format!(
            "Software\\Classes\\AppUserModelId\\{}",
            crate::APP_USER_MODEL_ID
        ));
        let mut key = HKEY::default();
        let status = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            &subkey,
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut key,
            None,
        );
        if status != WIN32_ERROR(0) {
            return;
        }
        let write = |name: PCWSTR, value: &str| {
            let mut data: Vec<u8> = value.encode_utf16().flat_map(u16::to_le_bytes).collect();
            data.extend_from_slice(&[0, 0]);
            let _ = RegSetValueExW(key, name, None, REG_SZ, Some(&data));
        };
        write(w!("DisplayName"), "MILocalConnect");
        if let Some(icon) = materialize_app_icon() {
            write(w!("IconUri"), &icon.to_string_lossy());
        } else if let Ok(exe) = std::env::current_exe() {
            write(w!("IconUri"), &exe.to_string_lossy());
        }
        write(w!("IconBackgroundColor"), "FF0078D4");
        let _ = RegCloseKey(key);
    }
}

/// Shows a Windows 11 toast notification for an arriving file.
///
/// Uses the WinRT toast API rather than the legacy `NIF_INFO` balloon: the
/// balloon is silently swallowed into the notification centre on Windows 11,
/// while a WinRT toast pops immediately. Requires an `AppUserModelID` on the
/// process (set in `main`), otherwise Windows drops the toast.
pub fn notify(title: &str, body: &str) {
    notify_with_activation(title, body, None);
}

/// Shows a Windows 11 toast notification that opens a phone app window when clicked.
pub fn notify_phone_app(title: &str, body: &str, activation: Option<ToastActivation>) {
    notify_with_activation(title, body, activation);
}

fn notify_with_activation(title: &str, body: &str, activation: Option<ToastActivation>) {
    use windows::Data::Xml::Dom::XmlDocument;
    use windows::Foundation::TypedEventHandler;
    use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};
    use windows::core::{HSTRING, IInspectable};

    let xml = format!(
        "<toast><visual><binding template=\"ToastGeneric\">\
         <text>{}</text><text>{}</text></binding></visual></toast>",
        escape_xml(title),
        escape_xml(body)
    );
    let xml = xml.replace("\\\n", "").replace("  ", "");

    let result = (|| -> windows::core::Result<()> {
        let doc = XmlDocument::new()?;
        doc.LoadXml(&HSTRING::from(xml.as_str()))?;
        let toast = ToastNotification::CreateToastNotification(&doc)?;
        if let Some(target) = activation {
            let handler =
                TypedEventHandler::<ToastNotification, IInspectable>::new(move |_sender, _args| {
                    if let Ok(mut queue) = toast_activations().lock() {
                        queue.push(target.clone());
                    }
                    Ok(())
                });
            let _ = toast.Activated(&handler);
        }
        let notifier = ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(
            crate::APP_USER_MODEL_ID,
        ))?;
        notifier.Show(&toast)?;
        Ok(())
    })();
    if result.is_err() {
        // Fall back to the tray balloon so the user still gets *something*.
        notify_balloon(title, body);
    }
}

/// Escapes the five XML entities so a filename cannot break the toast payload.
fn escape_xml(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// Legacy `NIF_INFO` balloon, used only if the WinRT toast path fails.
fn notify_balloon(title: &str, body: &str) {
    let raw = TRAY_HWND.load(std::sync::atomic::Ordering::SeqCst);
    if raw == 0 {
        return;
    }
    let hwnd = HWND(raw as *mut core::ffi::c_void);
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NOTIFY_ICON_DATA_FLAGS(NIF_INFO.0),
        ..Default::default()
    };
    for (slot, unit) in nid.szInfo.iter_mut().zip(body.encode_utf16()) {
        *slot = unit;
    }
    for (slot, unit) in nid.szInfoTitle.iter_mut().zip(title.encode_utf16()) {
        *slot = unit;
    }
    nid.dwInfoFlags = NOTIFY_ICON_INFOTIP_FLAGS(NIIF_INFO.0);
    unsafe {
        let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
    }
}

/// Hides the panel window (used by the close interceptor).
pub fn hide_panel() {
    if let Some(hwnd) = find_panel_hwnd() {
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }
}

/// Restores foreground focus to the still-visible main panel after a file
/// drag that started while it was open ends.
pub fn activate_panel_window() {
    if let Some(hwnd) = find_panel_hwnd() {
        unsafe {
            let _ = BringWindowToTop(hwnd);
            let _ = SetForegroundWindow(hwnd);
            if GetForegroundWindow() == hwnd {
                return;
            }
            // SetForegroundWindow alone can be denied after a cross-process
            // OLE drag: the foreground window belongs to Explorer. Fall back to
            // attaching to its input queue briefly so focus can return.
            let foreground = GetForegroundWindow();
            let mut foreground_pid = 0_u32;
            let foreground_thread = GetWindowThreadProcessId(foreground, Some(&mut foreground_pid));
            let current_thread = GetCurrentThreadId();
            let attached = foreground_thread != 0
                && foreground_thread != current_thread
                && AttachThreadInput(current_thread, foreground_thread, true).as_bool();
            let _ = BringWindowToTop(hwnd);
            let _ = SetForegroundWindow(hwnd);
            if attached {
                let _ = AttachThreadInput(current_thread, foreground_thread, false);
            }
        }
    }
}

/// Resting position of the panel in DIPs: bottom-right of the primary work
/// area, leaving a small margin so it sits just above the tray.
///
/// Uses the work area rather than the full display bounds so the panel never
/// hides behind the taskbar, and the system DPI so the result is in the same
/// logical coordinate space the window is created in.
#[must_use]
#[allow(dead_code)]
pub fn panel_origin_dips() -> Option<(f32, f32)> {
    unsafe {
        let mut area = RECT::default();
        let ok = SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some((&mut area as *mut RECT).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
        if !ok.is_ok() {
            return None;
        }
        let dpi = windows::Win32::UI::HiDpi::GetDpiForSystem() as f32;
        let scale = if dpi > 0.0 { dpi / 96.0 } else { 1.0 };
        let width = crate::ui::PANEL_W * scale;
        let height = crate::ui::PANEL_H * scale;
        let x = (area.right as f32 - width - 12.0) / scale;
        let y = (area.bottom as f32 - height - 12.0) / scale;
        Some((x, y))
    }
}

/// Initial placement of the send shelf before its window exists: computed
/// from the primary monitor's work area and system DPI, in DIPs.
#[must_use]
pub fn shelf_origin_dips(placement: crate::settings::DropShelfPlacement) -> Option<(f32, f32)> {
    unsafe {
        let work = primary_work_area()?;
        let dpi = windows::Win32::UI::HiDpi::GetDpiForSystem() as f32;
        let scale = if dpi > 0.0 { dpi / 96.0 } else { 1.0 };
        let (content_w, content_h) = crate::drop_shelf::shelf_window_size(false, 0);
        let (x, y, _, _) =
            positioned_shelf_rect(work, scale, 0, 0, content_w, content_h, placement);
        Some((x as f32 / scale, y as f32 / scale))
    }
}

/// Positions the full workspace in the work area while keeping the current
/// window size, so manual resizing and maximizing are preserved between tray
/// shows. The window is clamped to the work area when it would hang off-screen.
///
/// The tray click point is ignored because the workspace is no longer a flyout.
pub fn position_panel_near(cursor: Option<(i32, i32)>) {
    let Some(hwnd) = find_panel_hwnd() else {
        return;
    };
    unsafe {
        if IsZoomed(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return;
        }
        let mut area = RECT::default();
        let ok = SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some((&mut area as *mut RECT).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
        if !ok.is_ok() {
            eprintln!("[pos] SystemParametersInfoW failed");
            return;
        }
        let mut outer = RECT::default();
        if GetWindowRect(hwnd, &mut outer).is_err() {
            return;
        }
        let dpi = windows::Win32::UI::HiDpi::GetDpiForWindow(hwnd) as f32;
        let scale = if dpi > 0.0 { dpi / 96.0 } else { 1.0 };
        let margin = ((8.0 * scale).round() as i32).max(1);
        let max_width = (area.right - area.left - 2 * margin).max(1);
        let max_height = (area.bottom - area.top - 2 * margin).max(1);
        let width = (outer.right - outer.left).clamp(1, max_width);
        let height = (outer.bottom - outer.top).clamp(1, max_height);

        let _ = cursor;
        let x = (area.left + (area.right - area.left - width) / 2)
            .clamp(area.left + margin, area.right - width - margin);
        let y = (area.top + (area.bottom - area.top - height) / 2)
            .clamp(area.top + margin, area.bottom - height - margin);
        eprintln!("[pos] workspace -> {},{} {}x{}", x, y, width, height);
        let moved = SetWindowPos(
            hwnd,
            Some(windows::Win32::UI::WindowsAndMessaging::HWND_TOP),
            x,
            y,
            width,
            height,
            windows::Win32::UI::WindowsAndMessaging::SWP_NOZORDER,
        );
        eprintln!("[pos] SetWindowPos = {}", moved.is_ok());
    }
}

/// Opens the native folder picker and returns the chosen directory.
///
/// Backed by `rfd` (native IFileDialog on Windows). The dialog is modal, so
/// call this off the gpui main thread; rfd brings up its own STA apartment on
/// the calling thread — do NOT pre-initialise COM as MTA here, or its
/// `CoInitializeEx(APARTMENTTHREADED)` fails with RPC_E_CHANGED_MODE and the
/// picker silently returns None.
#[must_use]
pub fn pick_folder(title: &str) -> Option<std::path::PathBuf> {
    rfd::FileDialog::new().set_title(title).pick_folder()
}

/// Opens the native multi-file picker and returns the chosen files.
///
/// Empty when the user cancels. Same threading rule as [`pick_folder`]:
/// call it off the gpui main thread.
#[must_use]
pub fn pick_files(title: &str) -> Option<Vec<std::path::PathBuf>> {
    rfd::FileDialog::new().set_title(title).pick_files()
}

/// Opens the native multi-folder picker and returns the chosen directories.
#[must_use]
pub fn pick_folders(title: &str) -> Option<Vec<std::path::PathBuf>> {
    rfd::FileDialog::new().set_title(title).pick_folders()
}

/// Opens the native single-file picker for a WAV notification tone.
///
/// Same threading rule as [`pick_folder`]: call it off the gpui main thread.
#[must_use]
pub fn pick_sound_file(title: &str) -> Option<std::path::PathBuf> {
    rfd::FileDialog::new()
        .set_title(title)
        .add_filter("WAV 音频", &["wav"])
        .pick_file()
}

/// Opens Windows Explorer with `path` selected, falling back to opening `fallback_dir`
/// if the exact file no longer exists on disk.
pub fn reveal_in_explorer(path: &std::path::Path, fallback_dir: &std::path::Path) {
    if path.exists() {
        let arg = format!("/select,{}", path.display());
        let _ = std::process::Command::new("explorer").arg(arg).spawn();
    } else {
        let _ = std::fs::create_dir_all(fallback_dir);
        let _ = std::process::Command::new("explorer")
            .arg(fallback_dir)
            .spawn();
    }
}

/// Toggles always-on-top (`HWND_TOPMOST` / `HWND_NOTOPMOST`) on one of this
/// process's top-level windows matched by exact title.
pub fn set_window_topmost_by_title(title: &str, topmost: bool) -> bool {
    let wide = to_wide(title);
    let Ok(hwnd) = (unsafe { FindWindowW(PCWSTR::null(), PCWSTR(wide.as_ptr())) }) else {
        return false;
    };
    if hwnd.0.is_null() {
        return false;
    }
    let mut pid = 0_u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid != std::process::id() {
        return false;
    }
    let insert_after = if topmost {
        HWND_TOPMOST
    } else {
        HWND_NOTOPMOST
    };
    unsafe {
        SetWindowPos(
            hwnd,
            Some(insert_after),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        )
        .is_ok()
    }
}

/// The GPUI panel window handle, if it exists right now.
///
/// Re-enumerates on every call so a recreated window is always found.
#[must_use]
pub fn find_panel_hwnd() -> Option<HWND> {
    PANEL_HWND.store(0, Ordering::SeqCst);
    unsafe {
        let _ = EnumWindows(Some(enumerate_panel), LPARAM(0));
    }
    let ptr = PANEL_HWND.load(Ordering::SeqCst);
    if ptr == 0 {
        None
    } else {
        Some(HWND(ptr as *mut core::ffi::c_void))
    }
}

/// Second-instance path: ask the *resident* instance to open its panel.
///
/// The show request is a static in this process, so a second launch must not
/// flip it here — nothing would ever see it. The resident tray host window is
/// found across processes and asked to reveal the main window directly. Tray
/// clicks open the context menu, so they no longer share this path.
pub fn show_resident_panel() {
    unsafe {
        let _ = EnumWindows(Some(enumerate_tray_host), LPARAM(0));
    }
}

/// EnumWindows callback: the tray host of another process.
unsafe extern "system" fn enumerate_tray_host(hwnd: HWND, _lparam: LPARAM) -> BOOL {
    let mut pid = 0_u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid == std::process::id() {
        return BOOL(1);
    }
    let mut class = [0_u16; 64];
    let class_len =
        unsafe { windows::Win32::UI::WindowsAndMessaging::GetClassNameW(hwnd, &mut class) };
    if String::from_utf16_lossy(&class[..class_len.max(0) as usize]) != "MclTrayHost" {
        return BOOL(1);
    }
    // A second launch always reveals the main window, independently of the
    // tray icon's left-click behavior.
    unsafe {
        let _ = PostMessageW(Some(hwnd), WM_OPEN_PANEL_REQUEST, WPARAM(0), LPARAM(0));
    }
    BOOL(0)
}

/// Second-instance path: search all processes for the panel and raise it.
pub fn show_panel_via_existing() {
    SHOW_ANY.store(true, Ordering::SeqCst);
    unsafe {
        let _ = EnumWindows(Some(enumerate_panel), LPARAM(0));
    }
    SHOW_ANY.store(false, Ordering::SeqCst);
}

static SHOW_ANY: AtomicBool = AtomicBool::new(false);

/// EnumWindows callback: match panel class + title (+ this process unless
/// scanning for a second-instance raise).
unsafe extern "system" fn enumerate_panel(hwnd: HWND, _lparam: LPARAM) -> BOOL {
    let mut pid = 0_u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if !SHOW_ANY.load(Ordering::SeqCst) {
        let Some(target) = MAIN_PID.get() else {
            return BOOL(1);
        };
        if pid != *target {
            return BOOL(1);
        }
    }
    // Do not match the Win32 window class: that internal name belongs to the
    // UI framework and can change between versions. The title is ours and the
    // PID check above keeps the match unique to this app.
    let mut title = [0_u16; 128];
    let title_len =
        unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowTextW(hwnd, &mut title) };
    let title = String::from_utf16_lossy(&title[..title_len.max(0) as usize]);
    if title != PANEL_TITLE {
        return BOOL(1);
    }
    let mut rect = RECT::default();
    unsafe {
        let _ = GetWindowRect(hwnd, &mut rect);
    }
    if (rect.right - rect.left) < 100 {
        return BOOL(1);
    }
    if SHOW_ANY.load(Ordering::SeqCst) {
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetForegroundWindow(hwnd);
        }
    } else {
        PANEL_HWND.store(hwnd.0 as isize, Ordering::SeqCst);
    }
    BOOL(0)
}

/// UTF-16 helper for Win32 string parameters.
fn to_wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod flyout_tests {
    use super::next_flyout_state;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn stale_focus_or_open_failure_cannot_cancel_later_click() {
        let opened = next_flyout_state(0, true);
        let closed = next_flyout_state(opened, false);
        let reopened = next_flyout_state(closed, true);
        let state = AtomicU64::new(reopened);
        assert!(
            state
                .compare_exchange(
                    opened,
                    next_flyout_state(opened, false),
                    Ordering::SeqCst,
                    Ordering::SeqCst
                )
                .is_err()
        );
        assert_eq!(state.load(Ordering::SeqCst), reopened);
    }
}

#[cfg(test)]
mod shelf_geometry_tests {
    use super::{normalized_shelf_origin, place_shelf, positioned_shelf_rect};
    use crate::settings::{DropShelfPlacement, DropShelfPosition};
    use windows::Win32::Foundation::RECT;

    #[test]
    fn shelf_anchors_at_five_positions_with_dpi_and_lift() {
        let work = (0, 40, 1920, 1040);
        // Right-bottom at 100%: 12 DIP margin + 12 DIP lift.
        assert_eq!(
            place_shelf(work, 1.0, 360.0, 360.0, DropShelfPosition::BottomRight, 12),
            (1548, 656, 360, 360)
        );
        assert_eq!(
            place_shelf(work, 1.0, 360.0, 360.0, DropShelfPosition::BottomLeft, 12),
            (12, 656, 360, 360)
        );
        assert_eq!(
            place_shelf(work, 1.0, 360.0, 360.0, DropShelfPosition::TopLeft, 12),
            (12, 52, 360, 360)
        );
        assert_eq!(
            place_shelf(work, 1.0, 360.0, 360.0, DropShelfPosition::TopCenter, 12),
            (780, 52, 360, 360)
        );
        assert_eq!(
            place_shelf(work, 1.0, 360.0, 360.0, DropShelfPosition::TopRight, 12),
            (1548, 52, 360, 360)
        );
        // 150% DPI scales both the margin, size and lift.
        assert_eq!(
            place_shelf(work, 1.5, 360.0, 360.0, DropShelfPosition::BottomRight, 12),
            (1362, 464, 540, 540)
        );
    }

    #[test]
    fn shelf_shrinks_and_clamps_when_work_area_is_small_or_offset_on_another_monitor() {
        // Secondary monitor to the right of the primary and a short work area:
        // height shrinks to fit, the bottom lift clamps to the top edge, and
        // the width still fits at design size.
        let work = (1920, 0, 2560, 300);
        let (x, y, w, h) =
            place_shelf(work, 1.0, 360.0, 360.0, DropShelfPosition::BottomRight, 400);
        assert_eq!((x, y, w, h), (2188, 0, 360, 276));
        // A narrow work area shrinks the width too, keeping both margins.
        let narrow = (1920, 0, 2200, 300);
        let (x, y, w, h) = place_shelf(
            narrow,
            1.0,
            360.0,
            360.0,
            DropShelfPosition::BottomRight,
            400,
        );
        assert_eq!((x, y, w, h), (1932, 0, 256, 276));
        // Negative-coordinate monitor on the left/above still clamps inside.
        let left = (-1280, -200, 0, 700);
        let (x, y, w, h) = place_shelf(left, 1.0, 360.0, 360.0, DropShelfPosition::TopRight, 12);
        assert_eq!((x, y, w, h), (-372, -188, 360, 360));
    }

    #[test]
    fn saved_position_keeps_the_capsule_fixed_when_the_picker_opens() {
        let work = (40, 60, 1960, 1140);
        let (collapsed_w, collapsed_h) = crate::drop_shelf::shelf_window_size(false, 0);
        let (expanded_w, expanded_h) = crate::drop_shelf::shelf_window_size(true, 2);
        assert_eq!(collapsed_w, expanded_w);

        let bottom = DropShelfPlacement::Normalized { x: 0.25, y: 0.75 };
        let (x, top_y, w, collapsed_outer_h) =
            positioned_shelf_rect(work, 1.0, 0, 0, collapsed_w, collapsed_h, bottom);
        let (ex, ey, ew, eh) =
            positioned_shelf_rect(work, 1.0, 0, 0, expanded_w, expanded_h, bottom);
        assert_eq!((x, w, collapsed_outer_h), (451, 276, 89));
        assert_eq!((ex, ew), (x, w));
        // The capsule stays at the bottom of the window, halfway down the
        // available travel range.
        assert_eq!(ey + eh, top_y + collapsed_outer_h);
        assert_eq!(ey, top_y - (eh - collapsed_outer_h));

        let top = DropShelfPlacement::Normalized { x: 0.25, y: 0.25 };
        let (_, collapsed_y, _, _) =
            positioned_shelf_rect(work, 1.0, 0, 0, collapsed_w, collapsed_h, top);
        let (_, expanded_y, _, _) =
            positioned_shelf_rect(work, 1.0, 0, 0, expanded_w, expanded_h, top);
        assert_eq!(collapsed_y, expanded_y, "a top-half picker grows downward");
    }

    #[test]
    fn dragged_window_round_trips_through_normalized_placement() {
        let work = (40, 60, 1960, 1140);
        let placement = DropShelfPlacement::Normalized { x: 0.31, y: 0.67 };
        let (content_w, content_h) = crate::drop_shelf::shelf_window_size(false, 0);
        let (x, y, width, height) =
            positioned_shelf_rect(work, 1.5, 4, 6, content_w, content_h, placement);
        let outer = RECT {
            left: x,
            top: y,
            right: x + width,
            bottom: y + height,
        };
        let (nx, ny) = normalized_shelf_origin(work, &outer);
        assert!((nx - 0.31).abs() < 0.002, "{nx}");
        assert!((ny - 0.67).abs() < 0.004, "{ny}");
        let restored = DropShelfPlacement::Normalized { x: nx, y: ny };
        assert_eq!(
            positioned_shelf_rect(work, 1.5, 4, 6, content_w, content_h, restored),
            (x, y, width, height)
        );
    }
}

#[cfg(test)]
mod flyout_geometry_tests {
    use super::flyout_bottom_edge;
    use windows::Win32::Foundation::RECT;

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn auto_hidden_bottom_taskbar_lifts_the_flyout_off_the_dock() {
        // Auto-hide: Windows reports the full monitor as the work area while
        // the docked taskbar still occupies the bottom 48 px.
        let work = rect(0, 0, 1920, 1080);
        let bar = rect(0, 1032, 1920, 1080);
        assert_eq!(flyout_bottom_edge(work, Some(bar)), 1032);
        // With a 12 px outer margin the flyout bottom sits 12 px above the
        // dock, strictly above where the plain work-area clamp would put it.
        let (_, height_dips) = super::flyout_size(super::TrayFlyoutKind::Rich);
        let height = height_dips.round() as i32;
        let top = flyout_bottom_edge(work, Some(bar)) - height - 12;
        assert_eq!(top, 1080 - 48 - 12 - height);
        assert!(top < work.bottom - height - 12);
    }

    #[test]
    fn visible_bottom_taskbar_and_other_edges_keep_the_work_area_edge() {
        let work = rect(0, 0, 1920, 1032);
        let visible_bottom = rect(0, 1032, 1920, 1080);
        assert_eq!(flyout_bottom_edge(work, Some(visible_bottom)), 1032);
        // Top, left and right taskbars must not lift the bottom edge.
        assert_eq!(flyout_bottom_edge(work, Some(rect(0, 0, 1920, 48))), 1032);
        assert_eq!(flyout_bottom_edge(work, Some(rect(0, 0, 62, 1080))), 1032);
        assert_eq!(
            flyout_bottom_edge(work, Some(rect(1858, 0, 1920, 1080))),
            1032
        );
        assert_eq!(flyout_bottom_edge(work, None), 1032);
    }
}
