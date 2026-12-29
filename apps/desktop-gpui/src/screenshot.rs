//! Off-screen screenshot mode: `MILocalConnect --screenshot <dir>`.
//!
//! Renders the real windows for the README without ever putting them on
//! screen or taking focus: the panel is created hidden, parked outside the
//! virtual screen, shown with `SW_SHOWNA` (no activation), staged with a demo
//! scene page by page and captured with `PrintWindow(PW_RENDERFULLCONTENT)`.
//! The same pass also captures the tray flyout and the quick-send shelf at an
//! off-screen position. Safe to run while a game is in the foreground and
//! while the resident instance is running: the single-instance check and the
//! tray are skipped and the receiver stays disabled.
//!
//! Scheduling goes through the poller (60ms tick) like the tray requests do:
//! the capture thread only flips atomics, the view stages itself on the main
//! thread, and the thread captures once the motion has settled.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::Duration;

use crate::tray;
use crate::ui::PANEL_W;

/// Page (nav tab) to stage next (`u8::MAX` = none).
static NEXT_PAGE: AtomicU8 = AtomicU8::new(u8::MAX);
/// Settings sub-page to stage next (`u8::MAX` = none).
static NEXT_SECTION: AtomicU8 = AtomicU8::new(u8::MAX);
/// Shelf demo state to stage next (`0` = none).
static NEXT_SHELF: AtomicU8 = AtomicU8::new(0);
/// Set once every shot has been captured; the poller hides and quits then.
static FINISHED: AtomicBool = AtomicBool::new(false);
/// Whether this process is the `--screenshot` pass.
static ACTIVE: AtomicBool = AtomicBool::new(false);

/// One main-window shot: output name, nav tab index and optional settings section.
struct PageShot {
    /// File stem: `windows-<name>.png`.
    name: &'static str,
    /// Nav tab index, matching `Tab::from_index`.
    tab: u8,
    /// Settings sub-page index, in `SettingsSection::ALL` order.
    section: Option<u8>,
}

/// Sidebar tabs in order, then every settings sub-page in tab order.
const PAGE_SHOTS: [PageShot; 14] = [
    PageShot {
        name: "overview",
        tab: 0,
        section: None,
    },
    PageShot {
        name: "radar",
        tab: 1,
        section: None,
    },
    PageShot {
        name: "transfers",
        tab: 2,
        section: None,
    },
    PageShot {
        name: "clipboard",
        tab: 3,
        section: None,
    },
    PageShot {
        name: "notifications",
        tab: 4,
        section: None,
    },
    PageShot {
        name: "desktop",
        tab: 5,
        section: None,
    },
    PageShot {
        name: "camera",
        tab: 6,
        section: None,
    },
    PageShot {
        name: "settings-general",
        tab: 7,
        section: Some(0),
    },
    PageShot {
        name: "settings-protocol",
        tab: 7,
        section: Some(1),
    },
    PageShot {
        name: "settings-privacy",
        tab: 7,
        section: Some(2),
    },
    PageShot {
        name: "settings-account",
        tab: 7,
        section: Some(3),
    },
    PageShot {
        name: "settings-diagnostics",
        tab: 7,
        section: Some(4),
    },
    PageShot {
        name: "settings-receive",
        tab: 7,
        section: Some(5),
    },
    PageShot {
        name: "settings-about",
        tab: 7,
        section: Some(6),
    },
];

/// Shelf demo states staged and captured after the panel pages.
/// The expanded picker goes first: it forces the hidden shelf to settle on its
/// real size before the collapsed capsule is staged.
const SHELF_SHOTS: [(&str, u8, f32, f32); 3] = [
    ("shelf-picker", 2, 400.0, 322.0),
    ("shelf", 1, 400.0, 88.0),
    ("shelf-sending", 3, 400.0, 88.0),
];

/// Marks this process as a screenshot pass so placement helpers park the
/// tray flyout and the shelf off-screen instead of near the cursor.
pub fn mark_active() {
    ACTIVE.store(true, Ordering::SeqCst);
}

/// Whether this process is running the `--screenshot` pass.
#[must_use]
pub fn is_active() -> bool {
    ACTIVE.load(Ordering::SeqCst)
}

/// The page the capture thread wants staged next, if any.
pub fn take_page_request() -> Option<(u8, Option<u8>)> {
    let page = NEXT_PAGE.swap(u8::MAX, Ordering::SeqCst);
    if page == u8::MAX {
        return None;
    }
    let section = NEXT_SECTION.swap(u8::MAX, Ordering::SeqCst);
    Some((page, (section != u8::MAX).then_some(section)))
}

/// The shelf state the capture thread wants staged next, if any.
pub fn take_shelf_request() -> Option<u8> {
    let shelf = NEXT_SHELF.swap(0, Ordering::SeqCst);
    (shelf != 0).then_some(shelf)
}

/// Whether the capture thread is done and the panel should hide and quit.
#[must_use]
pub fn finished() -> bool {
    FINISHED.load(Ordering::SeqCst)
}

/// Whether `args` select screenshot mode; returns the output directory.
#[must_use]
pub fn parse_args(args: impl IntoIterator<Item = String>) -> Option<PathBuf> {
    let mut args = args.into_iter().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--screenshot" {
            return args.next().map(PathBuf::from);
        }
    }
    None
}

/// Runs the capture sequence on a new thread and returns immediately.
pub fn spawn(dir: PathBuf) {
    std::thread::Builder::new()
        .name("mcl-screenshot".to_owned())
        .spawn(move || capture_all(dir))
        .expect("spawn the screenshot thread");
}

fn wait_for_window(
    find: impl Fn() -> Option<windows::Win32::Foundation::HWND>,
) -> Option<windows::Win32::Foundation::HWND> {
    for _ in 0..80 {
        if let Some(hwnd) = find() {
            return Some(hwnd);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    None
}

/// Waits briefly for a window's client area to reach the expected DIP size.
fn wait_for_client_size(hwnd: windows::Win32::Foundation::HWND, expected_w: f32, expected_h: f32) {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::UI::HiDpi::GetDpiForWindow;
    use windows::Win32::UI::WindowsAndMessaging::GetClientRect;
    let scale = unsafe { GetDpiForWindow(hwnd) } as f32 / 96.0;
    let target_w = (expected_w * scale).round() as i32;
    let target_h = (expected_h * scale).round() as i32;
    for _ in 0..40 {
        let mut rect = RECT::default();
        if unsafe { GetClientRect(hwnd, &mut rect) }.is_ok()
            && (rect.right - rect.left - target_w).abs() <= 2
            && (rect.bottom - rect.top - target_h).abs() <= 2
        {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn capture_all(dir: PathBuf) {
    let _ = std::fs::create_dir_all(&dir);
    // The window exists before the app callback returns, but allow gpui a
    // moment to finish creating it.
    let Some(hwnd) = wait_for_window(tray::find_panel_hwnd) else {
        eprintln!("<- screenshot: panel window not found");
        std::process::exit(2);
    };
    unsafe {
        park_off_screen(hwnd);
        let _ = show(hwnd, true);
    }
    for shot in &PAGE_SHOTS {
        NEXT_SECTION.store(shot.section.unwrap_or(u8::MAX), Ordering::SeqCst);
        NEXT_PAGE.store(shot.tab, Ordering::SeqCst);
        // Flyout motion (200ms) plus the page fade (180ms), with margin.
        std::thread::sleep(Duration::from_millis(900));
        let path = dir.join(format!("windows-{}.png", shot.name));
        match capture(hwnd, &path) {
            Ok(size) => eprintln!("<= screenshot {} ({size:?})", path.display()),
            Err(error) => eprintln!("<- screenshot {} failed: {error}", path.display()),
        }
    }

    // Tray flyout: request it from the poller, wait for the window, capture.
    tray::request_flyout_for_screenshot();
    if let Some(flyout) = wait_for_window(tray::find_flyout_hwnd) {
        std::thread::sleep(Duration::from_millis(700));
        let path = dir.join("windows-tray.png");
        match capture(flyout, &path) {
            Ok(size) => eprintln!("<= screenshot {} ({size:?})", path.display()),
            Err(error) => eprintln!("<- screenshot {} failed: {error}", path.display()),
        }
        tray::dismiss_flyout();
        std::thread::sleep(Duration::from_millis(400));
    } else {
        eprintln!("<- screenshot: tray flyout window not found");
    }

    // Quick-send shelf: stage each state, let the reveal/resize ticks settle.
    for (name, state, expected_w, expected_h) in SHELF_SHOTS {
        NEXT_SHELF.store(state, Ordering::SeqCst);
        let Some(shelf) = wait_for_window(tray::find_shelf_hwnd) else {
            eprintln!("<- screenshot: shelf window not found");
            break;
        };
        std::thread::sleep(Duration::from_millis(900));
        wait_for_client_size(shelf, expected_w, expected_h);
        std::thread::sleep(Duration::from_millis(350));
        let path = dir.join(format!("windows-{name}.png"));
        match capture(shelf, &path) {
            Ok(size) => eprintln!("<= screenshot {} ({size:?})", path.display()),
            Err(error) => eprintln!("<- screenshot {} failed: {error}", path.display()),
        }
    }

    FINISHED.store(true, Ordering::SeqCst);
}

/// Moves the window left of every monitor, without activating it.
unsafe fn park_off_screen(hwnd: windows::Win32::Foundation::HWND) {
    use windows::Win32::UI::HiDpi::GetDpiForSystem;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, SM_XVIRTUALSCREEN, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SetWindowPos,
    };
    let scale = unsafe { GetDpiForSystem() } as f32 / 96.0;
    let left = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
    let width = (PANEL_W * scale) as i32;
    // 64 physical px of margin so no shadow touches the first monitor.
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            None,
            left - width - 64,
            0,
            0,
            0,
            SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER,
        );
    }
}

/// Shows (`SW_SHOWNA`, never activating) or hides the window.
unsafe fn show(hwnd: windows::Win32::Foundation::HWND, visible: bool) -> Result<(), String> {
    use windows::Win32::UI::WindowsAndMessaging::{SW_HIDE, SW_SHOWNA, ShowWindow};
    unsafe { ShowWindow(hwnd, if visible { SW_SHOWNA } else { SW_HIDE }) }
        .ok()
        .map_err(|error| error.to_string())
}

/// Captures the window into a PNG; returns the pixel size written.
fn capture(hwnd: windows::Win32::Foundation::HWND, path: &Path) -> Result<(u32, u32), String> {
    use image::{ImageBuffer, Rgba};
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS,
        DeleteDC, GetDC, HGDIOBJ, ReleaseDC, SelectObject,
    };
    use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
    use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, PW_RENDERFULLCONTENT};

    unsafe {
        let mut rect = RECT::default();
        GetClientRect(hwnd, &mut rect).map_err(|error| error.to_string())?;
        let width = rect.right - rect.left;
        let height = rect.bottom - rect.top;
        if width <= 0 || height <= 0 {
            return Err("empty client rect".to_owned());
        }
        let hdc_window = GetDC(Some(hwnd));
        let hdc_mem = CreateCompatibleDC(Some(hdc_window));
        // Top-down 32-bit DIB so row 0 is the top of the window.
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let bitmap = CreateDIBSection(Some(hdc_mem), &info, DIB_RGB_COLORS, &mut bits, None, 0)
            .map_err(|error| format!("CreateDIBSection: {error}"))?;
        let previous = SelectObject(hdc_mem, HGDIOBJ(bitmap.0));
        let printed =
            PrintWindow(hwnd, hdc_mem, PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT)).as_bool();
        let len = width as usize * height as usize * 4;
        let bgra: &[u8] = if printed && !bits.is_null() {
            std::slice::from_raw_parts(bits.cast::<u8>(), len)
        } else {
            &[]
        };
        let mut rgba = Vec::with_capacity(len);
        for px in bgra.as_chunks::<4>().0 {
            rgba.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
        }
        SelectObject(hdc_mem, previous);
        let _ = DeleteDC(hdc_mem);
        ReleaseDC(Some(hwnd), hdc_window);
        if bgra.is_empty() {
            return Err("PrintWindow returned no pixels".to_owned());
        }
        let image = ImageBuffer::<Rgba<u8>, Vec<u8>>::from_raw(width as u32, height as u32, rgba)
            .ok_or("image buffer size mismatch")?;
        image
            .save(path)
            .map_err(|error| format!("write {}: {error}", path.display()))?;
        Ok((width as u32, height as u32))
    }
}
