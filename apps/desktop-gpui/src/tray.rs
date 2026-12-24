//! Win32 notification-area icon for the GPUI shell.
//!
//! The tray owns a hidden message window on its own thread. Left click
//! toggles the GPUI panel window, and right click toggles the tray flyout.

use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU8, AtomicU64, Ordering};

use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFY_ICON_DATA_FLAGS, NOTIFY_ICON_INFOTIP_FLAGS, NOTIFYICONDATAW, NOTIFYICONIDENTIFIER,
    Shell_NotifyIconGetRect, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DispatchMessageW,
    EnumWindows, FindWindowW, GetClientRect, GetCursorPos, GetForegroundWindow, GetMessageW,
    GetWindowRect, GetWindowThreadProcessId, HICON, HWND_NOTOPMOST, HWND_TOPMOST, IMAGE_ICON,
    IsWindowVisible, LR_LOADFROMFILE, LoadImageW, PostMessageW, RegisterClassW,
    SPI_GETCLIENTAREAANIMATION, SPI_GETWORKAREA, SW_HIDE, SW_SHOW, SW_SHOWNOACTIVATE,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW,
    SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SetForegroundWindow, SetWindowPos, ShowWindow,
    SystemParametersInfoW, TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_LBUTTONUP,
    WM_RBUTTONUP, WNDCLASSW,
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

/// Window title of the GPUI panel window.
const PANEL_TITLE: &str = "MILocalConnect";
/// Base message id for tray callback events.
const WM_TRAY_CALLBACK: u32 = WM_APP + 1;
/// Internal watcher hook used to exercise the shelf in diagnostics.
const WM_SHELF_SHOW: u32 = WM_APP + 2;
/// Ends a shelf preview the same way releasing a drag does.
const WM_SHELF_HIDE: u32 = WM_APP + 3;
/// Tray-thread message asking to reposition the hidden drag hot zone.
const WM_HOTZONE_REFRESH: u32 = WM_APP + 4;
/// Tray-thread message running one raw shelf window operation (show/hide/
/// accent reset). Cross-thread Win32 calls behave like an external caller and
/// let GPUI process the resulting window messages from its normal loop.
const WM_SHELF_OP: u32 = WM_APP + 5;
/// Win32 power broadcast sent to top-level windows when the system suspends or wakes.
const WM_POWERBROADCAST: u32 = 0x0218;
/// System resumed from sleep/hibernation following user activity.
const PBT_APMRESUMESUSPEND: usize = 0x0007;
/// System resumed automatically from a low-power state.
const PBT_APMRESUMEAUTOMATIC: usize = 0x0012;
// Low bit is desired visibility; upper bits identify the latest user action.
static FLYOUT_DESIRED: AtomicU64 = AtomicU64::new(0);
static FLYOUT_DISCOVER_REQUESTED: AtomicBool = AtomicBool::new(false);

/// Whether the compact GPUI tray flyout is requested.
pub fn flyout_requested() -> bool {
    flyout_revision() & 1 != 0
}

pub(crate) fn flyout_revision() -> u64 {
    FLYOUT_DESIRED.load(Ordering::SeqCst)
}

fn next_flyout_state(state: u64, visible: bool) -> u64 {
    (state.wrapping_add(2) & !1) | u64::from(visible)
}

fn toggle_flyout() -> bool {
    let previous = FLYOUT_DESIRED
        .try_update(Ordering::SeqCst, Ordering::SeqCst, |state| {
            Some(next_flyout_state(state, state & 1 == 0))
        })
        .expect("flyout update is infallible");
    previous & 1 == 0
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

/// Consumes the discovery request associated with an opening click.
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
        let width = (FLYOUT_W * scale).round().max(1.0) as i32;
        let height = (f32::from(crate::settings::Settings::load().effective_tray_panel_height())
            * scale)
            .round()
            .max(1.0) as i32;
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
        // The flyout is a square-cornered rectangular panel: drop the Win11
        // rounded mask so the complete rectangular surface is visible.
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
        let width = ((FLYOUT_W * scale).round() as i32)
            .min(area_width - 2 * margin)
            .max(1);
        let height_dips =
            f32::from(crate::settings::Settings::load().effective_tray_panel_height());
        let height = ((height_dips * scale).round() as i32)
            .min(area_height - 2 * margin)
            .max(1);
        let x = (point.x - width / 2).clamp(area.left + margin, area.right - width - margin);
        let y = (point.y - height).clamp(area.top + margin, area.bottom - height - margin);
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
/// Tray flyout width in DIPs.
pub const FLYOUT_W: f32 = 340.0;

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
        let width = (outer.right - outer.left).max(1);
        // Keep the bottom edge anchored inside the work area and cap the
        // height by the space above it, so dragging past the top of the screen
        // stops at the margin instead of pushing the bottom edge downward.
        let bottom = outer.bottom.clamp(
            area.top + margin + 1,
            (area.bottom - margin).max(area.top + margin + 1),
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

/// Requests the manual quick-send shelf (tray flyout fallback).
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

/// Updates the anchor of the invisible OLE drag hot zone (EveryDrop-style).
pub(crate) fn configure_hotzone(position: crate::settings::DropShelfPosition, offset_dips: u16) {
    crate::drag_hotzone::configure(position, offset_dips);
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
    let icon_path = write_icon_file()?;
    std::thread::Builder::new()
        .name("mcl-tray".to_owned())
        .spawn(move || tray_thread(icon_path))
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

/// Positions the send shelf on the active monitor's work area, honouring the
/// configured anchor position, bottom lift and per-monitor DPI.
pub fn position_shelf_window(position: crate::settings::DropShelfPosition, offset_dips: u16) {
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
    };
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
    unsafe {
        let mut cursor = POINT::default();
        let monitor = if GetCursorPos(&mut cursor).is_ok() {
            MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST)
        } else {
            windows::Win32::Graphics::Gdi::MonitorFromWindow(
                hwnd,
                windows::Win32::Graphics::Gdi::MONITOR_DEFAULTTOPRIMARY,
            )
        };
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return;
        }
        let area = info.rcWork;
        let dpi = windows::Win32::UI::HiDpi::GetDpiForWindow(hwnd) as f32;
        let scale = if dpi > 0.0 { dpi / 96.0 } else { 1.0 };
        // Account for the invisible DWM frame so the client area matches the
        // shelf design size in DIPs after placement.
        let mut outer = RECT::default();
        let mut client = RECT::default();
        let _ = GetWindowRect(hwnd, &mut outer);
        let _ = GetClientRect(hwnd, &mut client);
        let frame_w = ((outer.right - outer.left) - (client.right - client.left)).max(0);
        let frame_h = ((outer.bottom - outer.top) - (client.bottom - client.top)).max(0);
        let design_w =
            crate::drop_shelf::SHELF_W + f32::from(i16::try_from(frame_w).unwrap_or(0)) / scale;
        let design_h =
            crate::drop_shelf::SHELF_H + f32::from(i16::try_from(frame_h).unwrap_or(0)) / scale;
        let (x, y, width, height) = place_shelf(
            (area.left, area.top, area.right, area.bottom),
            scale,
            design_w,
            design_h,
            position,
            offset_dips,
        );
        let _ = SetWindowPos(
            hwnd,
            None,
            x,
            y,
            width,
            height,
            SWP_NOACTIVATE | SWP_NOZORDER,
        );
    }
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
fn tray_thread(icon_path: PathBuf) {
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

        let hicon = LoadImageW(
            None,
            PCWSTR(to_wide(&icon_path.to_string_lossy()).as_ptr()),
            IMAGE_ICON,
            32,
            32,
            LR_LOADFROMFILE,
        )
        .unwrap_or_default();

        let mut tips = [0_u16; 128];
        for (slot, unit) in tips.iter_mut().zip("MILocalConnect".encode_utf16()) {
            *slot = unit;
        }
        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 1,
            uFlags: NOTIFY_ICON_DATA_FLAGS(NIF_MESSAGE.0 | NIF_ICON.0 | NIF_TIP.0),
            uCallbackMessage: WM_TRAY_CALLBACK,
            hIcon: HICON(hicon.0),
            szTip: tips,
            ..Default::default()
        };
        let added = Shell_NotifyIconW(NIM_ADD, &nid);
        eprintln!("[tray] Shell_NotifyIconW = {:?}", added);
        if !added.as_bool() {
            eprintln!("<- 托盘图标注册失败");
            return;
        }
        eprintln!("[tray] 图标已注册");
        TRAY_HWND.store(hwnd.0 as isize, std::sync::atomic::Ordering::SeqCst);

        // The hidden OLE drop-target hot zone must live on this message-pumping
        // thread so Explorer/browser drags can reach it. Keep it alive until
        // the loop exits; dropping revokes the drop target and destroys it.
        let hotzone = crate::drag_hotzone::create();
        if hotzone.is_none() {
            eprintln!("[tray] 拖拽热区注册失败，悬浮岛仅能通过托盘「手动快传」打开");
        }
        let _hotzone = hotzone;

        let mut msg = Default::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        drop(_hotzone);

        nid.uFlags = NOTIFY_ICON_DATA_FLAGS(NIF_MESSAGE.0);
        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
    }
}

/// The tray host window procedure.
unsafe extern "system" fn tray_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_SHELF_SHOW {
        SHELF_SHOW_REQUESTED.store(true, Ordering::SeqCst);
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
    if msg == WM_POWERBROADCAST && matches!(wparam.0, PBT_APMRESUMESUSPEND | PBT_APMRESUMEAUTOMATIC)
    {
        WAKE_REQUESTED.store(true, Ordering::SeqCst);
        return LRESULT(1);
    }
    if msg == WM_TRAY_CALLBACK {
        match (lparam.0 & 0xFFFF) as u32 {
            WM_LBUTTONUP => {
                eprintln!("[tray] 左键消息到达");
                toggle_panel();
            }
            WM_RBUTTONUP if toggle_flyout() => {
                FLYOUT_DISCOVER_REQUESTED.store(true, Ordering::SeqCst);
            }
            _ => {}
        }
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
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
        if let Ok(exe) = std::env::current_exe() {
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

/// Left click toggles: visible panels hide, hidden ones show.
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
        eprintln!("[tray] toggle: find_panel_hwnd = None");
        return;
    };
    unsafe {
        if IsWindowVisible(hwnd).as_bool() {
            // Not hidden here: the view fades out first, then hides itself.
            request_hide();
            eprintln!("[tray] toggle: hide requested");
        } else {
            eprintln!("[tray] toggle: requesting show");
            show_panel();
        }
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
pub fn shelf_origin_dips(
    position: crate::settings::DropShelfPosition,
    offset_dips: u16,
) -> Option<(f32, f32)> {
    use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITORINFO, MonitorFromPoint};
    unsafe {
        let monitor = MonitorFromPoint(
            POINT { x: 0, y: 0 },
            windows::Win32::Graphics::Gdi::MONITOR_DEFAULTTOPRIMARY,
        );
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return None;
        }
        let area = info.rcWork;
        let dpi = windows::Win32::UI::HiDpi::GetDpiForSystem() as f32;
        let scale = if dpi > 0.0 { dpi / 96.0 } else { 1.0 };
        let (x, y, _, _) = place_shelf(
            (area.left, area.top, area.right, area.bottom),
            scale,
            crate::drop_shelf::SHELF_W,
            crate::drop_shelf::SHELF_H,
            position,
            offset_dips,
        );
        Some((x as f32 / scale, y as f32 / scale))
    }
}

/// Positions the full workspace in the work area and resets it to design size at the
/// window DPI — undoing any Aero Snap maximize or manual resize that
/// happened while dragging the titlebar.
///
/// The tray click point is ignored because the workspace is no longer a flyout.
pub fn position_panel_near(cursor: Option<(i32, i32)>) {
    let Some(hwnd) = find_panel_hwnd() else {
        return;
    };
    unsafe {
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
        let dpi = windows::Win32::UI::HiDpi::GetDpiForWindow(hwnd) as f32;
        let scale = if dpi > 0.0 { dpi / 96.0 } else { 1.0 };
        let width = (crate::ui::PANEL_W * scale) as i32;
        let height = (crate::ui::PANEL_H * scale) as i32;

        let _ = cursor;
        let mut x = area.left + ((area.right - area.left - width) / 2).max(8);
        let mut y = area.top + ((area.bottom - area.top - height) / 2).max(8);

        // Clamp inside the work area so the panel never hangs off-screen.
        if x < area.left + 8 {
            x = area.left + 8;
        }
        if x + width > area.right - 8 {
            x = area.right - width - 8;
        }
        if y < area.top + 8 {
            y = area.top + 8;
        }
        if y + height > area.bottom - 8 {
            y = area.bottom - height - 8;
        }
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
/// found across processes and handed the same message a left click produces,
/// so the panel is positioned for the click and plays its open animation.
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
    // WM_TRAY_CALLBACK carrying WM_LBUTTONUP: exactly what a left click does.
    unsafe {
        let _ = PostMessageW(Some(hwnd), WM_TRAY_CALLBACK, WPARAM(0), LPARAM(0x0202));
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

/// Writes the embedded icon to the settings directory for LoadImage.
fn write_icon_file() -> Result<PathBuf, String> {
    const ICON: &[u8] = include_bytes!("../assets/icon.ico");
    let base = std::env::var_os("APPDATA").map_or_else(|| PathBuf::from("."), PathBuf::from);
    let dir = base.join("MILocalConnect");
    std::fs::create_dir_all(&dir).map_err(|error| format!("无法创建数据目录：{error}"))?;
    let path = dir.join("icon.ico");
    std::fs::write(&path, ICON).map_err(|error| format!("无法写入图标：{error}"))?;
    Ok(path)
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
    use super::place_shelf;
    use crate::settings::DropShelfPosition;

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
}
