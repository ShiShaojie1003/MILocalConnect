//! Invisible drag-and-drop hot-zone window (EveryDrop-style).
//!
//! Windows Explorer / browsers / file managers only deliver drag-and-drop
//! notifications to windows registered as OLE drop targets under the cursor.
//! GPUI's own windows register their own `IDropTarget`, so this module keeps a
//! tiny layered popup window parked at the configured shelf anchor while the
//! shelf is hidden. It is almost fully transparent (alpha 1), topmost and
//! `WS_EX_TOOLWINDOW`, and registers an `IDropTarget` that only inspects
//! `CF_HDROP`. A file drag entering it wakes the GPUI shelf through atomics read
//! by the existing 60ms poll loop; a drop copies the paths into a queue handed
//! to `RootView` for staging.
//!
//! No global hooks, no driver, no high-frequency polling: the window is passive
//! and only reacts to OLE callbacks the system already delivers.

use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};

use windows::Win32::Foundation::{COLORREF, HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint,
};
use windows::Win32::System::Com::{FORMATETC, IDataObject, STGMEDIUM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Ole::{
    CF_HDROP, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE, IDropTarget, IDropTarget_Impl,
    OleInitialize, OleUninitialize, RegisterDragDrop, ReleaseStgMedium, RevokeDragDrop,
};
use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};
use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetCursorPos, GetWindowRect, HWND_TOPMOST,
    IsWindowVisible, LWA_ALPHA, RegisterClassW, SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SetLayeredWindowAttributes, SetWindowPos, ShowWindow,
    WINDOW_EX_STYLE, WINDOW_STYLE, WNDCLASSW, WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_POPUP,
};
use windows::core::{PCWSTR, Ref, w};

use crate::settings::{DropShelfPlacement, DropShelfPosition, default_drop_shelf_offset};

/// Hot-zone design width in DIPs.
pub(crate) const HOT_W_DIPS: f32 = 72.0;
/// Hot-zone design height in DIPs.
pub(crate) const HOT_H_DIPS: f32 = 56.0;
/// Work-area margin matching `tray::place_shelf`.
const MARGIN_DIPS: f32 = 12.0;

static HOT_ACTIVE: AtomicBool = AtomicBool::new(false);
static HOT_DROP: Mutex<Option<Vec<PathBuf>>> = Mutex::new(None);
static HOT_HWND: AtomicIsize = AtomicIsize::new(0);
static SHELF_VISIBLE: AtomicBool = AtomicBool::new(false);
static BUTTON_WAS_DOWN: AtomicBool = AtomicBool::new(false);
static DRAG_MOVED: AtomicBool = AtomicBool::new(false);
static PRESS_X: AtomicIsize = AtomicIsize::new(0);
static PRESS_Y: AtomicIsize = AtomicIsize::new(0);
/// Pointer movement in physical pixels that separates a drag from a click.
const DRAG_THRESHOLD_PX: isize = 4;
static CONFIG: Mutex<DropShelfPlacement> = Mutex::new(DropShelfPlacement::Preset {
    position: DropShelfPosition::BottomRight,
    offset: default_drop_shelf_offset(),
});

/// Whether a file drag is currently over the hidden hot-zone window.
pub(crate) fn active() -> bool {
    HOT_ACTIVE.load(Ordering::SeqCst)
}

/// Takes the paths of a drop that landed directly on the hot-zone window.
pub(crate) fn take_drop() -> Option<Vec<PathBuf>> {
    HOT_DROP.lock().ok().and_then(|mut guard| guard.take())
}

/// Simulates an active OLE drag over the hot zone in tests.
#[cfg(test)]
pub(crate) fn set_active_for_test(active: bool) {
    HOT_ACTIVE.store(active, Ordering::SeqCst);
}

/// Simulates a drop that landed on the hot zone in tests.
#[cfg(test)]
pub(crate) fn push_drop_for_test(paths: Vec<PathBuf>) {
    if let Ok(mut slot) = HOT_DROP.lock() {
        *slot = Some(paths);
    }
}

/// Clears the test-visible hot-zone state.
#[cfg(test)]
pub(crate) fn clear_for_test() {
    HOT_ACTIVE.store(false, Ordering::SeqCst);
    if let Ok(mut slot) = HOT_DROP.lock() {
        *slot = None;
    }
}

/// Updates the persisted placement so the hot zone follows the shelf.
pub(crate) fn configure(placement: DropShelfPlacement) {
    if let Ok(mut config) = CONFIG.lock() {
        *config = placement;
    }
    crate::tray::refresh_hotzone();
}

/// Hides the idle hot zone whenever the shelf is shown so shelf clicks and
/// hover work unobstructed. While the shelf is hidden the hot zone also stays
/// hidden: [`tick_interaction`] exposes it only while a file drag is in
/// progress, so the saved island position never blocks normal mouse input.
pub(crate) fn set_shelf_visible(visible: bool) {
    SHELF_VISIBLE.store(visible, Ordering::SeqCst);
    if !visible {
        reset_press();
        return;
    }
    reset_press();
    let raw = HOT_HWND.load(Ordering::SeqCst);
    if raw == 0 {
        return;
    }
    hide_window(HWND(raw as *mut core::ffi::c_void));
}

/// Whether the left mouse button is currently down.
fn left_button_down() -> bool {
    let state = unsafe { GetAsyncKeyState(i32::from(VK_LBUTTON.0)) };
    (state as u16 & 0x8000) != 0
}

fn reset_press() {
    BUTTON_WAS_DOWN.store(false, Ordering::SeqCst);
    DRAG_MOVED.store(false, Ordering::SeqCst);
}

/// Hides the invisible drop window and clears any drag-over state.
fn hide_window(hwnd: HWND) {
    HOT_ACTIVE.store(false, Ordering::SeqCst);
    if unsafe { IsWindowVisible(hwnd).as_bool() } {
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }
}

fn cursor_in_window(hwnd: HWND, cursor: POINT) -> bool {
    let mut rect = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut rect) }.is_ok()
        && cursor.x >= rect.left
        && cursor.x < rect.right
        && cursor.y >= rect.top
        && cursor.y < rect.bottom
}

/// Tracks the pointer and only exposes the invisible OLE drop window while a
/// left-button drag is over the saved island position.
///
/// Keeping the drop target hidden at rest is required because a layered,
/// topmost drop window still participates in normal hit-testing: while idle it
/// would swallow clicks around the island and show the app's busy cursor.
/// During a drag the window becomes visible before OLE hit-tests the drop
/// target, so `RegisterDragDrop` still receives `DragEnter`/`Drop`.
pub(crate) fn tick_interaction() {
    let raw = HOT_HWND.load(Ordering::SeqCst);
    if raw == 0 {
        return;
    }
    let hwnd = HWND(raw as *mut core::ffi::c_void);
    if SHELF_VISIBLE.load(Ordering::SeqCst) {
        reset_press();
        hide_window(hwnd);
        return;
    }
    let down = left_button_down();
    let mut cursor = POINT::default();
    let has_cursor = unsafe { GetCursorPos(&mut cursor) }.is_ok();
    if !down || !has_cursor {
        reset_press();
        hide_window(hwnd);
        return;
    }
    if !BUTTON_WAS_DOWN.swap(true, Ordering::SeqCst) {
        PRESS_X.store(cursor.x as isize, Ordering::SeqCst);
        PRESS_Y.store(cursor.y as isize, Ordering::SeqCst);
        DRAG_MOVED.store(false, Ordering::SeqCst);
    }
    if !DRAG_MOVED.load(Ordering::SeqCst) {
        let dx = cursor.x as isize - PRESS_X.load(Ordering::SeqCst);
        let dy = cursor.y as isize - PRESS_Y.load(Ordering::SeqCst);
        if dx * dx + dy * dy >= DRAG_THRESHOLD_PX * DRAG_THRESHOLD_PX {
            DRAG_MOVED.store(true, Ordering::SeqCst);
        }
    }
    let visible = unsafe { IsWindowVisible(hwnd).as_bool() };
    let over = DRAG_MOVED.load(Ordering::SeqCst) && cursor_in_window(hwnd, cursor);
    if over {
        if !visible {
            unsafe {
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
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
            crate::tray::keep_above_smooth_overlay(hwnd);
        }
    } else if visible && !HOT_ACTIVE.load(Ordering::SeqCst) {
        hide_window(hwnd);
    }
}

/// Pure placement of the hot zone inside a monitor work area, mirroring
/// [`crate::tray::place_shelf`]. Returns `(x, y, width, height)` in physical
/// pixels.
#[must_use]
pub(crate) fn hot_rect(
    work: (i32, i32, i32, i32),
    scale: f32,
    position: DropShelfPosition,
    offset_dips: u16,
) -> (i32, i32, i32, i32) {
    let (left, top, right, bottom) = work;
    let scale = if scale > 0.0 { scale } else { 1.0 };
    let margin = (MARGIN_DIPS * scale).round().max(0.0) as i32;
    let work_w = (right - left).max(1);
    let work_h = (bottom - top).max(1);
    let hot_w = ((HOT_W_DIPS * scale).round().max(1.0) as i32).min((work_w - 2 * margin).max(1));
    let hot_h = ((HOT_H_DIPS * scale).round().max(1.0) as i32).min((work_h - 2 * margin).max(1));
    let max_x = (right - margin - hot_w).max(left);
    let x = if position.is_right() {
        right - margin - hot_w
    } else if matches!(position, DropShelfPosition::TopCenter) {
        left + (work_w - hot_w) / 2
    } else {
        left + margin
    }
    .clamp(left, max_x);
    let lift = if position.is_bottom() {
        (f32::from(offset_dips) * scale).round().max(0.0) as i32
    } else {
        0
    };
    let max_y = (bottom - margin - hot_h).max(top);
    let y = if position.is_bottom() {
        bottom - margin - lift - hot_h
    } else {
        top + margin
    }
    .clamp(top, max_y);
    (x, y, hot_w, hot_h)
}

/// Re-asserts the hidden hot zone above Smooth's topmost shell overlay.
///
/// Smooth re-raises its full-screen overlay on foreground changes, which puts
/// our drop target below it and makes Smooth's own drop target receive files
/// dragged to the saved island position.
pub(crate) fn keep_above_smooth_overlay() {
    if SHELF_VISIBLE.load(Ordering::SeqCst) {
        return;
    }
    let raw = HOT_HWND.load(Ordering::SeqCst);
    if raw == 0 {
        return;
    }
    let hwnd = HWND(raw as *mut core::ffi::c_void);
    if !unsafe { IsWindowVisible(hwnd).as_bool() } {
        return;
    }
    crate::tray::keep_above_smooth_overlay(hwnd);
}

/// Recomputes and applies the hot-zone position from the stored configuration.
/// Safe to call from the tray thread message loop.
pub(crate) fn reposition() {
    let raw = HOT_HWND.load(Ordering::SeqCst);
    if raw == 0 {
        return;
    }
    let hwnd = HWND(raw as *mut core::ffi::c_void);
    let placement = CONFIG
        .lock()
        .map(|config| *config)
        .unwrap_or(DropShelfPlacement::Preset {
            position: DropShelfPosition::BottomRight,
            offset: default_drop_shelf_offset(),
        });
    let rect = crate::tray::shelf_hot_rect(placement).unwrap_or_else(|| unsafe {
        let monitor = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(monitor, &mut info).as_bool() {
            let area = info.rcWork;
            let dpi = GetDpiForSystem() as f32;
            let scale = if dpi > 0.0 { dpi / 96.0 } else { 1.0 };
            let (content_w, content_h) = crate::drop_shelf::shelf_window_size(false, 0);
            let (x, y, width, height) = crate::tray::positioned_shelf_rect(
                (area.left, area.top, area.right, area.bottom),
                scale,
                0,
                0,
                content_w,
                content_h,
                placement,
            );
            let capsule_w =
                ((crate::drop_shelf::SHELF_W * scale).round().max(1.0) as i32).min(width);
            let capsule_h =
                ((crate::drop_shelf::SHELF_H * scale).round().max(1.0) as i32).min(height);
            (
                x + (width - capsule_w) / 2,
                y + (height - capsule_h) / 2,
                capsule_w,
                capsule_h,
            )
        } else {
            (0, 0, 0, 0)
        }
    });
    if rect.2 <= 0 || rect.3 <= 0 {
        return;
    }
    let (x, y, w, h) = rect;
    unsafe {
        let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), x, y, w, h, SWP_NOACTIVATE);
    }
}

fn hdrop_format() -> FORMATETC {
    FORMATETC {
        cfFormat: CF_HDROP.0,
        ptd: std::ptr::null_mut(),
        dwAspect: 1, // DVASPECT_CONTENT
        lindex: -1,
        tymed: 1, // TYMED_HGLOBAL
    }
}

fn has_hdrop(data: &Ref<'_, IDataObject>) -> bool {
    let Some(object) = data.as_ref() else {
        return false;
    };
    let format = hdrop_format();
    unsafe { object.QueryGetData(&format).is_ok() }
}

fn read_hdrop(data: &Ref<'_, IDataObject>) -> Option<Vec<String>> {
    let object = data.as_ref()?;
    let format = hdrop_format();
    let mut medium: STGMEDIUM = unsafe { object.GetData(&format).ok()? };
    let mut paths = Vec::new();
    unsafe {
        if medium.u.hGlobal.0.is_null() {
            ReleaseStgMedium(&mut medium);
            return None;
        }
        let hdrop = HDROP(medium.u.hGlobal.0);
        let count = DragQueryFileW(hdrop, 0xFFFF_FFFF, None);
        for index in 0..count {
            let len = DragQueryFileW(hdrop, index, None) as usize;
            if len == 0 {
                continue;
            }
            let mut buffer = vec![0_u16; len + 1];
            let written = DragQueryFileW(hdrop, index, Some(&mut buffer)) as usize;
            if written > 0 {
                paths.push(String::from_utf16_lossy(&buffer[..written]));
            }
        }
        ReleaseStgMedium(&mut medium);
    }
    (!paths.is_empty()).then_some(paths)
}

#[windows::core::implement(IDropTarget)]
struct HotDropTarget;

impl IDropTarget_Impl for HotDropTarget_Impl {
    fn DragEnter(
        &self,
        pdataobj: Ref<'_, IDataObject>,
        _grfkeystate: MODIFIERKEYS_FLAGS,
        _pt: &windows::Win32::Foundation::POINTL,
        pdweffect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        unsafe {
            if has_hdrop(&pdataobj) {
                HOT_ACTIVE.store(true, Ordering::SeqCst);
                *pdweffect = DROPEFFECT_COPY;
            } else {
                *pdweffect = DROPEFFECT_NONE;
            }
        }
        Ok(())
    }

    fn DragOver(
        &self,
        _grfkeystate: MODIFIERKEYS_FLAGS,
        _pt: &windows::Win32::Foundation::POINTL,
        pdweffect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        unsafe {
            *pdweffect = if HOT_ACTIVE.load(Ordering::SeqCst) {
                DROPEFFECT_COPY
            } else {
                DROPEFFECT_NONE
            };
        }
        Ok(())
    }

    fn DragLeave(&self) -> windows::core::Result<()> {
        HOT_ACTIVE.store(false, Ordering::SeqCst);
        Ok(())
    }

    fn Drop(
        &self,
        pdataobj: Ref<'_, IDataObject>,
        _grfkeystate: MODIFIERKEYS_FLAGS,
        _pt: &windows::Win32::Foundation::POINTL,
        pdweffect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        HOT_ACTIVE.store(false, Ordering::SeqCst);
        let paths = read_hdrop(&pdataobj);
        if let Some(paths) = paths {
            let converted: Vec<PathBuf> = paths.into_iter().map(PathBuf::from).collect();
            if let Ok(mut slot) = HOT_DROP.lock() {
                *slot = Some(converted);
            }
            HOT_ACTIVE.store(false, Ordering::SeqCst);
            unsafe {
                *pdweffect = DROPEFFECT_COPY;
            }
        } else {
            HOT_ACTIVE.store(false, Ordering::SeqCst);
            unsafe {
                *pdweffect = DROPEFFECT_NONE;
            }
        }
        Ok(())
    }
}

/// Owns the hidden hot-zone window and its OLE registration on the tray
/// thread; dropping it revokes the drop target and destroys the window.
pub(crate) struct HotZone {
    hwnd: HWND,
    _target: IDropTarget,
}

impl Drop for HotZone {
    fn drop(&mut self) {
        HOT_ACTIVE.store(false, Ordering::SeqCst);
        HOT_HWND.store(0, Ordering::SeqCst);
        unsafe {
            let _ = RevokeDragDrop(self.hwnd);
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

const HOTZONE_CLASS: PCWSTR = w!("MclDragHotZone");
const HOTZONE_TITLE: PCWSTR = w!("MCL Drag Hotzone");

/// Creates the hot-zone window on the current (tray) thread. Returns `None`
/// when window creation or OLE drag-drop registration fails.
pub(crate) fn create() -> Option<HotZone> {
    unsafe {
        let com_ready = OleInitialize(None).is_ok();
        let zone = create_window();
        if zone.is_none() && com_ready {
            OleUninitialize();
        }
        zone
    }
}

unsafe fn create_window() -> Option<HotZone> {
    unsafe {
        let hinstance = windows::Win32::Foundation::HINSTANCE(GetModuleHandleW(None).ok()?.0);
        let class = WNDCLASSW {
            lpfnWndProc: Some(hot_wndproc),
            lpszClassName: HOTZONE_CLASS,
            hInstance: hinstance,
            ..Default::default()
        };
        RegisterClassW(&class);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(WS_EX_TOOLWINDOW.0 | WS_EX_TOPMOST.0 | WS_EX_LAYERED.0),
            HOTZONE_CLASS,
            HOTZONE_TITLE,
            WINDOW_STYLE(WS_POPUP.0),
            0,
            0,
            10,
            10,
            None,
            None,
            Some(hinstance),
            None,
        )
        .ok()?;
        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 1, LWA_ALPHA);
        let target: IDropTarget = HotDropTarget.into();
        if RegisterDragDrop(hwnd, &target).is_err() {
            let _ = DestroyWindow(hwnd);
            return None;
        }
        HOT_HWND.store(hwnd.0 as isize, Ordering::SeqCst);
        reposition();
        Some(HotZone {
            hwnd,
            _target: target,
        })
    }
}

unsafe extern "system" fn hot_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    let _ = (hwnd, msg, wparam, lparam);
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hot_rect_anchors_inside_the_work_area_for_every_position() {
        let work = (-1920, 0, 0, 1080);
        for position in DropShelfPosition::ALL {
            let (x, y, w, h) = hot_rect(work, 1.0, position, 12);
            assert!(w >= 72 && h >= 56, "{position:?} {w}x{h}");
            assert!(x >= work.0 && y >= work.1, "{position:?} {x},{y}");
            assert!(x + w <= work.2 && y + h <= work.3, "{position:?} {x},{y}");
        }
        let (tl, _, _, _) = hot_rect(work, 1.0, DropShelfPosition::TopLeft, 12);
        let (tr, _, _, _) = hot_rect(work, 1.0, DropShelfPosition::TopRight, 12);
        let (tc, _, _, _) = hot_rect(work, 1.0, DropShelfPosition::TopCenter, 12);
        assert_eq!(tl, work.0 + 12);
        assert_eq!(tr + 72, work.2 - 12);
        assert!((tc - (work.0 + (work.2 - work.0 - 72) / 2)).abs() <= 1);
    }

    #[test]
    fn bottom_lift_moves_hot_zone_up_and_dpi_scales_dimensions() {
        let work = (0, 0, 1920, 1080);
        let (_, y0, w0, h0) = hot_rect(work, 1.0, DropShelfPosition::BottomRight, 0);
        let (_, y1, _, _) = hot_rect(work, 1.0, DropShelfPosition::BottomRight, 100);
        assert_eq!(y0 - y1, 100);
        let (_, _, w2, h2) = hot_rect(work, 1.5, DropShelfPosition::BottomRight, 0);
        assert_eq!(w2, (72.0_f32 * 1.5).round() as i32);
        assert_eq!(h2, (56.0_f32 * 1.5).round() as i32);
        assert!(w0 == 72 && h0 == 56);
    }

    #[test]
    fn hot_zone_clamps_to_tiny_work_areas() {
        let work = (0, 0, 100, 80);
        let (x, y, w, h) = hot_rect(work, 1.0, DropShelfPosition::TopCenter, 0);
        assert!(w >= 1 && h >= 1);
        assert!(x >= work.0 && y >= work.1 && x + w <= work.2 && y + h <= work.3);
    }
}
