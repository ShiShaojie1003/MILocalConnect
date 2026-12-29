//! Direct multi-touch `WM_POINTER*` subclass for Windows mirror windows.
//!
//! `gpui_platform_windows` 0.3 only enables DirectManipulation for
//! `PT_TOUCHPAD` and drops `PT_TOUCH` contacts. This subclass forwards direct
//! touches inside the fitted phone video rectangle straight into the shared
//! Rust [`mc_mirror::input::TouchTracker`], while leaving controls outside the
//! video (dock bar, right rail, buttons) and all mouse/touchpad input untouched.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mc_daemon::native_mirror::MirrorInputCommand;
use mc_mirror::input::{FitRect, PhonePoint, TouchTracker, to_phone_point};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::Pointer::{
    GetPointerInfo, POINTER_FLAG_CANCELED, POINTER_FLAG_INCONTACT, POINTER_INFO,
};
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    PT_TOUCH, SetForegroundWindow, WM_KILLFOCUS, WM_NCDESTROY, WM_POINTERCAPTURECHANGED,
    WM_POINTERDOWN, WM_POINTERUP, WM_POINTERUPDATE,
};

use super::MirrorLink;

const SUBCLASS_ID: usize = 0x4D43_4C02;
const DUPLICATE_CLICK_WINDOW: Duration = Duration::from_millis(200);
const DUPLICATE_CLICK_RADIUS_LOGICAL: f32 = 28.0;

/// Returns whether a mouse-down right after a direct touch lift is likely a
/// duplicate synthesized click for the same contact.
pub fn is_duplicate_post_touch_click(
    last_up: Option<(Instant, f32, f32)>,
    x: f32,
    y: f32,
    now: Instant,
) -> bool {
    let Some((at, lx, ly)) = last_up else {
        return false;
    };
    if now.saturating_duration_since(at) >= DUPLICATE_CLICK_WINDOW {
        return false;
    }
    let dx = x - lx;
    let dy = y - ly;
    dx * dx + dy * dy <= DUPLICATE_CLICK_RADIUS_LOGICAL * DUPLICATE_CLICK_RADIUS_LOGICAL
}

/// Latest logical canvas placement and video size synced from `MirrorView`.
#[derive(Debug, Clone, Copy)]
pub struct MirrorTouchGeometry {
    /// Canvas left edge in window logical coordinates.
    pub origin_x: f32,
    /// Canvas top edge in window logical coordinates.
    pub origin_y: f32,
    /// Fitted video rectangle in canvas logical coordinates.
    pub fit: FitRect,
    /// Phone video width in pixels.
    pub video_w: u32,
    /// Phone video height in pixels.
    pub video_h: u32,
}

impl Default for MirrorTouchGeometry {
    fn default() -> Self {
        Self {
            origin_x: 0.0,
            origin_y: 0.0,
            fit: FitRect {
                x: 0.0,
                y: 0.0,
                w: 0.0,
                h: 0.0,
            },
            video_w: 0,
            video_h: 0,
        }
    }
}

struct MirrorTouchState {
    geometry: Arc<Mutex<MirrorTouchGeometry>>,
    link: MirrorLink,
    tracker: TouchTracker,
    active: Arc<AtomicBool>,
    last_up: Arc<Mutex<Option<(Instant, f32, f32)>>>,
}

impl MirrorTouchState {
    fn sync_active(&self) {
        self.active
            .store(!self.tracker.is_empty(), Ordering::Relaxed);
    }

    fn record_up(&self, hwnd: HWND, screen_pt: POINT) {
        let mut client = screen_pt;
        let _ = unsafe { ScreenToClient(hwnd, &raw mut client) };
        let scale = dpi_scale(hwnd);
        if let Ok(mut guard) = self.last_up.lock() {
            *guard = Some((
                Instant::now(),
                client.x as f32 / scale,
                client.y as f32 / scale,
            ));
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

fn pointer_touch_info(wparam: WPARAM) -> Option<POINTER_INFO> {
    let pointer_id = (wparam.0 & 0xFFFF) as u32;
    let mut info = POINTER_INFO::default();
    unsafe { GetPointerInfo(pointer_id, &raw mut info) }.ok()?;
    (info.pointerType == PT_TOUCH).then_some(info)
}

fn screen_to_phone(
    hwnd: HWND,
    screen_pt: POINT,
    geometry: MirrorTouchGeometry,
    clamp_to_fit: bool,
) -> Option<PhonePoint> {
    if geometry.fit.is_empty() || geometry.video_w == 0 || geometry.video_h == 0 {
        return None;
    }
    let mut client = screen_pt;
    let _ = unsafe { ScreenToClient(hwnd, &raw mut client) };
    let scale = dpi_scale(hwnd);
    let mut local_x = client.x as f32 / scale - geometry.origin_x;
    let mut local_y = client.y as f32 / scale - geometry.origin_y;
    if clamp_to_fit {
        let max_x = (geometry.fit.x + geometry.fit.w - 0.5).max(geometry.fit.x);
        let max_y = (geometry.fit.y + geometry.fit.h - 0.5).max(geometry.fit.y);
        local_x = local_x.clamp(geometry.fit.x, max_x);
        local_y = local_y.clamp(geometry.fit.y, max_y);
    }
    to_phone_point(
        local_x,
        local_y,
        geometry.fit,
        geometry.video_w,
        geometry.video_h,
    )
}

fn send_frame(link: &MirrorLink, frame: Option<mc_mirror::wire::ProtoFinger>) {
    if let Some(frame) = frame {
        (link.send)(MirrorInputCommand::TouchFrame(frame));
    }
}

unsafe extern "system" fn mirror_touch_subclass(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _uid: usize,
    ref_data: usize,
) -> LRESULT {
    let ptr = ref_data as *mut MirrorTouchState;
    if ptr.is_null() {
        return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
    }
    let state = unsafe { &mut *ptr };

    match msg {
        WM_NCDESTROY => {
            state.active.store(false, Ordering::Relaxed);
            unsafe {
                let _ = RemoveWindowSubclass(hwnd, Some(mirror_touch_subclass), SUBCLASS_ID);
                drop(Box::from_raw(ptr));
            }
            unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
        }
        WM_KILLFOCUS => {
            send_frame(&state.link, state.tracker.cancel_all());
            state.sync_active();
            unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
        }
        WM_POINTERDOWN => {
            let Some(info) = pointer_touch_info(wparam) else {
                return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
            };
            let geometry = state.geometry.lock().map(|g| *g).unwrap_or_default();
            let Some(pt) = screen_to_phone(hwnd, info.ptPixelLocation, geometry, false) else {
                return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
            };
            if state.tracker.is_empty() {
                unsafe {
                    let _ = SetForegroundWindow(hwnd);
                }
            }
            let frame = state
                .tracker
                .pointer_down(u64::from(info.pointerId), pt.x, pt.y);
            state.sync_active();
            send_frame(&state.link, frame);
            LRESULT(0)
        }
        WM_POINTERUPDATE => {
            let Some(info) = pointer_touch_info(wparam) else {
                return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
            };
            let host_id = u64::from(info.pointerId);
            if !state.tracker.contains(host_id) {
                return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
            }
            if info.pointerFlags.0 & POINTER_FLAG_CANCELED.0 != 0 {
                send_frame(&state.link, state.tracker.cancel_all());
                state.sync_active();
                return LRESULT(0);
            }
            if info.pointerFlags.0 & POINTER_FLAG_INCONTACT.0 == 0 {
                let geometry = state.geometry.lock().map(|g| *g).unwrap_or_default();
                let pt = screen_to_phone(hwnd, info.ptPixelLocation, geometry, true);
                let frame = state
                    .tracker
                    .pointer_up(host_id, pt.map(|p| p.x), pt.map(|p| p.y));
                state.sync_active();
                if state.tracker.is_empty() {
                    state.record_up(hwnd, info.ptPixelLocation);
                }
                send_frame(&state.link, frame);
                return LRESULT(0);
            }
            let geometry = state.geometry.lock().map(|g| *g).unwrap_or_default();
            if let Some(pt) = screen_to_phone(hwnd, info.ptPixelLocation, geometry, true) {
                send_frame(&state.link, state.tracker.pointer_move(host_id, pt.x, pt.y));
            }
            LRESULT(0)
        }
        WM_POINTERUP => {
            let Some(info) = pointer_touch_info(wparam) else {
                return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
            };
            let host_id = u64::from(info.pointerId);
            if !state.tracker.contains(host_id) {
                return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
            }
            let geometry = state.geometry.lock().map(|g| *g).unwrap_or_default();
            let pt = screen_to_phone(hwnd, info.ptPixelLocation, geometry, true);
            let frame = state
                .tracker
                .pointer_up(host_id, pt.map(|p| p.x), pt.map(|p| p.y));
            state.sync_active();
            if state.tracker.is_empty() {
                state.record_up(hwnd, info.ptPixelLocation);
            }
            send_frame(&state.link, frame);
            LRESULT(0)
        }
        WM_POINTERCAPTURECHANGED => {
            let host_id = u64::from((wparam.0 & 0xFFFF) as u32);
            if state.tracker.contains(host_id) {
                send_frame(&state.link, state.tracker.pointer_up(host_id, None, None));
                state.sync_active();
                return LRESULT(0);
            }
            unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
        }
        _ => unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) },
    }
}

/// Installs the direct multi-touch subclass on a mirror window HWND.
pub fn install_mirror_touch(
    raw_hwnd: isize,
    geometry: Arc<Mutex<MirrorTouchGeometry>>,
    link: MirrorLink,
    active: Arc<AtomicBool>,
    last_up: Arc<Mutex<Option<(Instant, f32, f32)>>>,
) {
    if raw_hwnd == 0 {
        return;
    }
    let hwnd = HWND(raw_hwnd as *mut core::ffi::c_void);
    let state = Box::into_raw(Box::new(MirrorTouchState {
        geometry,
        link,
        tracker: TouchTracker::new(),
        active,
        last_up,
    }));
    let ok = unsafe {
        SetWindowSubclass(
            hwnd,
            Some(mirror_touch_subclass),
            SUBCLASS_ID,
            state as usize,
        )
    };
    if !ok.as_bool() {
        unsafe { drop(Box::from_raw(state)) };
    }
}
