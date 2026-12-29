//! Touch-drag-to-scroll subclass for the main Windows GPUI panel.
//!
//! `gpui_platform_windows` 0.3 only hooks DirectManipulation for `PT_TOUCHPAD`
//! and ignores `WM_POINTER*` (`PT_TOUCH`) messages. Subclassing the panel HWND
//! translates vertical single-finger touchscreen drags into `WM_MOUSEWHEEL`
//! events at the touch location while replaying short taps as left clicks so
//! buttons, tabs, and lists remain responsive on touchscreens.

use mc_mirror::input::{TouchScrollEnd, TouchScrollTracker, TouchScrollUpdate};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::Pointer::{GetPointerInfo, POINTER_FLAG_CANCELED, POINTER_INFO};
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    PT_TOUCH, PostMessageW, SPI_GETWHEELSCROLLLINES, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
    SendMessageW, SystemParametersInfoW, WHEEL_DELTA, WM_KILLFOCUS, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEWHEEL, WM_NCDESTROY, WM_POINTERCAPTURECHANGED, WM_POINTERDOWN, WM_POINTERUP,
    WM_POINTERUPDATE,
};

const SUBCLASS_ID: usize = 0x4D43_4C01;
const MK_LBUTTON: usize = 0x0001;
const BASE_DRAG_THRESHOLD_DIPS: f32 = 8.0;
const BASE_PX_PER_LINE_DIPS: f32 = 36.0;

struct PanelTouchState {
    tracker: TouchScrollTracker,
    remainder_lines: f32,
    last_scale: f32,
}

impl PanelTouchState {
    fn new(scale: f32) -> Self {
        Self {
            tracker: TouchScrollTracker::new(
                BASE_DRAG_THRESHOLD_DIPS * scale,
                BASE_PX_PER_LINE_DIPS * scale,
            ),
            remainder_lines: 0.0,
            last_scale: scale,
        }
    }

    fn sync_scale(&mut self, scale: f32) {
        if (self.last_scale - scale).abs() > 0.05 {
            self.tracker = TouchScrollTracker::new(
                BASE_DRAG_THRESHOLD_DIPS * scale,
                BASE_PX_PER_LINE_DIPS * scale,
            );
            self.remainder_lines = 0.0;
            self.last_scale = scale;
        }
    }
}

fn dpi_scale(hwnd: HWND) -> f32 {
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    if dpi == 0 {
        1.0
    } else {
        (dpi as f32 / 96.0).max(1.0)
    }
}

fn wheel_scroll_lines() -> f32 {
    let mut lines: u32 = 3;
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETWHEELSCROLLLINES,
            0,
            Some((&raw mut lines).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    if ok.is_ok() && lines > 0 && lines <= 20 {
        lines as f32
    } else {
        3.0
    }
}

fn pack_point_lparam(x: i32, y: i32) -> LPARAM {
    let lo = (x as i16) as u16 as usize;
    let hi = (y as i16) as u16 as usize;
    LPARAM(((hi << 16) | lo) as isize)
}

fn pointer_info(wparam: WPARAM) -> Option<POINTER_INFO> {
    let pointer_id = (wparam.0 & 0xFFFF) as u32;
    let mut info = POINTER_INFO::default();
    unsafe { GetPointerInfo(pointer_id, &raw mut info) }.ok()?;
    (info.pointerType == PT_TOUCH).then_some(info)
}

fn send_wheel_lines(hwnd: HWND, screen_pt: POINT, delta_lines: f32, state: &mut PanelTouchState) {
    state.remainder_lines += delta_lines;
    let units_per_line = WHEEL_DELTA as f32 / wheel_scroll_lines();
    let wheel_units = (state.remainder_lines * units_per_line).round() as i32;
    if wheel_units == 0 {
        return;
    }
    state.remainder_lines -= wheel_units as f32 / units_per_line;
    let clamped = wheel_units.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
    let wparam = WPARAM(((clamped as u16) as usize) << 16);
    let lparam = pack_point_lparam(screen_pt.x, screen_pt.y);
    unsafe {
        let _ = SendMessageW(hwnd, WM_MOUSEWHEEL, Some(wparam), Some(lparam));
    }
}

fn replay_tap(hwnd: HWND, screen_pt: POINT) {
    let mut client = screen_pt;
    let _ = unsafe { ScreenToClient(hwnd, &raw mut client) };
    let lparam = pack_point_lparam(client.x, client.y);
    unsafe {
        let _ = PostMessageW(Some(hwnd), WM_LBUTTONDOWN, WPARAM(MK_LBUTTON), lparam);
        let _ = PostMessageW(Some(hwnd), WM_LBUTTONUP, WPARAM(0), lparam);
    }
}

unsafe extern "system" fn panel_touch_subclass(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _uid: usize,
    ref_data: usize,
) -> LRESULT {
    let ptr = ref_data as *mut PanelTouchState;
    if ptr.is_null() {
        return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
    }
    let state = unsafe { &mut *ptr };

    match msg {
        WM_NCDESTROY => {
            unsafe {
                let _ = RemoveWindowSubclass(hwnd, Some(panel_touch_subclass), SUBCLASS_ID);
                drop(Box::from_raw(ptr));
            }
            unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
        }
        WM_KILLFOCUS => {
            state.tracker.cancel(None);
            state.remainder_lines = 0.0;
            unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
        }
        WM_POINTERDOWN => {
            let Some(info) = pointer_info(wparam) else {
                return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
            };
            state.sync_scale(dpi_scale(hwnd));
            if state.tracker.down(
                info.pointerId,
                info.ptPixelLocation.x as f32,
                info.ptPixelLocation.y as f32,
            ) {
                state.remainder_lines = 0.0;
                return LRESULT(0);
            }
            unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
        }
        WM_POINTERUPDATE => {
            let Some(info) = pointer_info(wparam) else {
                return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
            };
            if info.pointerFlags.0 & POINTER_FLAG_CANCELED.0 != 0 {
                state.tracker.cancel(Some(info.pointerId));
                state.remainder_lines = 0.0;
                return LRESULT(0);
            }
            match state.tracker.update(
                info.pointerId,
                info.ptPixelLocation.x as f32,
                info.ptPixelLocation.y as f32,
            ) {
                TouchScrollUpdate::Ignored => unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) },
                TouchScrollUpdate::Pending | TouchScrollUpdate::Horizontal => LRESULT(0),
                TouchScrollUpdate::ScrollLines(lines) => {
                    send_wheel_lines(hwnd, info.ptPixelLocation, lines, state);
                    LRESULT(0)
                }
            }
        }
        WM_POINTERUP => {
            let Some(info) = pointer_info(wparam) else {
                return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
            };
            match state.tracker.up(info.pointerId) {
                TouchScrollEnd::Ignored => unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) },
                TouchScrollEnd::Tap => {
                    state.remainder_lines = 0.0;
                    replay_tap(hwnd, info.ptPixelLocation);
                    LRESULT(0)
                }
                TouchScrollEnd::Scrolled => {
                    state.remainder_lines = 0.0;
                    LRESULT(0)
                }
            }
        }
        WM_POINTERCAPTURECHANGED => {
            let pointer_id = (wparam.0 & 0xFFFF) as u32;
            state.tracker.cancel(Some(pointer_id));
            state.remainder_lines = 0.0;
            unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
        }
        _ => unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) },
    }
}

/// Installs the `WM_POINTER*` touch-drag-to-scroll hook on the panel window.
pub fn install_panel_touch_scroll(raw_hwnd: isize) {
    if raw_hwnd == 0 {
        return;
    }
    let hwnd = HWND(raw_hwnd as *mut core::ffi::c_void);
    let state = Box::into_raw(Box::new(PanelTouchState::new(dpi_scale(hwnd))));
    let ok = unsafe {
        SetWindowSubclass(
            hwnd,
            Some(panel_touch_subclass),
            SUBCLASS_ID,
            state as usize,
        )
    };
    if !ok.as_bool() {
        unsafe { drop(Box::from_raw(state)) };
    }
}
