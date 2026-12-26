//! Windows appearance bridge for the GPUI shell: high-contrast detection, a
//! system-colour palette, and the DWM window backdrop.
//!
//! These are host appearance concerns rather than shared protocol state. The
//! caller applies them when creating a window and again after a settings
//! change; nothing here installs a timer or polls in the background.

use std::mem::size_of;

use windows::Win32::Foundation::{ERROR_SUCCESS, HWND};
use windows::Win32::Graphics::Dwm::{
    DWM_SYSTEMBACKDROP_TYPE, DWM_WINDOW_CORNER_PREFERENCE, DWMNCRENDERINGPOLICY, DWMNCRP_DISABLED,
    DWMSBT_MAINWINDOW, DWMSBT_TRANSIENTWINDOW, DWMWA_BORDER_COLOR, DWMWA_CAPTION_COLOR,
    DWMWA_NCRENDERING_POLICY, DWMWA_SYSTEMBACKDROP_TYPE, DWMWA_TEXT_COLOR,
    DWMWA_WINDOW_CORNER_PREFERENCE, DwmIsCompositionEnabled, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    COLOR_GRAYTEXT, COLOR_HIGHLIGHT, COLOR_HIGHLIGHTTEXT, COLOR_WINDOW, COLOR_WINDOWFRAME,
    COLOR_WINDOWTEXT, GetSysColor, SYS_COLOR_INDEX,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
use windows::Win32::UI::WindowsAndMessaging::{
    SPI_GETHIGHCONTRAST, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
};
use windows::core::{BOOL, PCSTR, w};

use crate::ui::Palette;

/// Whether Windows is currently running a high-contrast theme.
///
/// Reads `SPI_GETHIGHCONTRAST` synchronously and reports the
/// `HCF_HIGHCONTRASTON` flag. A failed query is treated as "not high
/// contrast" so callers keep their normal palette.
#[must_use]
pub fn high_contrast() -> bool {
    let size = u32::try_from(size_of::<HIGHCONTRASTW>()).unwrap_or(0);
    let mut settings = HIGHCONTRASTW {
        cbSize: size,
        ..HIGHCONTRASTW::default()
    };
    let result = unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            size,
            Some(std::ptr::from_mut(&mut settings).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    result.is_ok_and(|()| settings.dwFlags.contains(HCF_HIGHCONTRASTON))
}

/// Rewrites a palette with the live Win32 system colours.
///
/// Only the guaranteed high-contrast pairs are used: normal text is
/// `COLOR_WINDOWTEXT` on `COLOR_WINDOW`, accent/status fills are
/// `COLOR_HIGHLIGHT` with `COLOR_HIGHLIGHTTEXT` foregrounds, disabled text is
/// `COLOR_GRAYTEXT`, and outlines use `COLOR_WINDOWFRAME`. All surfaces are
/// opaque so the theme's contrast cannot be diluted by the Fluent overlay
/// alpha values. The caller should invoke this only when [`high_contrast`]
/// is true.
#[must_use]
pub fn contrast_palette(p: Palette) -> Palette {
    contrast_palette_with_colors(
        p,
        ContrastColors {
            window: system_color(COLOR_WINDOW),
            window_text: system_color(COLOR_WINDOWTEXT),
            highlight: system_color(COLOR_HIGHLIGHT),
            highlight_text: system_color(COLOR_HIGHLIGHTTEXT),
            gray_text: system_color(COLOR_GRAYTEXT),
            frame: system_color(COLOR_WINDOWFRAME),
        },
    )
}

#[derive(Clone, Copy)]
struct ContrastColors {
    window: u32,
    window_text: u32,
    highlight: u32,
    highlight_text: u32,
    gray_text: u32,
    frame: u32,
}

fn contrast_palette_with_colors(mut p: Palette, colors: ContrastColors) -> Palette {
    let ContrastColors {
        window,
        window_text,
        highlight,
        highlight_text,
        gray_text,
        frame,
    } = colors;

    p.bg = window;
    p.bg_secondary = window;
    p.bg_tertiary = window;
    p.layer = window;
    p.layer_alt = window;
    p.card_stroke = frame;
    p.divider = frame;
    p.control = window;
    p.control_hover = window;
    p.control_pressed = window;
    p.control_disabled = window;
    p.control_alt = window;
    p.control_alt_hover = window;
    p.control_alt_pressed = window;
    p.control_stroke = frame;
    p.control_strong_stroke = window_text;
    p.control_strong_fill = window_text;
    p.subtle_hover = window;
    p.subtle_pressed = window;
    p.text = window_text;
    p.text_secondary = window_text;
    p.text_tertiary = window_text;
    p.text_disabled = gray_text;
    p.accent = highlight;
    p.accent_hover = highlight;
    p.accent_pressed = highlight;
    p.accent_text = highlight;
    p.accent_text_hover = highlight;
    p.accent_text_pressed = highlight;
    p.on_accent = highlight_text;
    p.success = highlight;
    p.critical = highlight;
    p.caution = highlight;
    p.attention = highlight;
    p.success_bg = window;
    p.critical_bg = window;
    p.caution_bg = window;
    p.attention_bg = window;
    p.focus_outer = window_text;
    p.focus_inner = window;
    p.dark = color_is_dark(window);
    p.high_contrast = true;
    p
}

/// Asks DWM for Mica (regular windows) or the transient Acrylic backdrop
/// (menus/flyouts) using `DWMWA_SYSTEMBACKDROP_TYPE`.
///
/// Returns `true` only when DWM accepted the backdrop attribute. It returns
/// `false` without touching the window when high contrast is active, the
/// Windows "Transparency effects" setting is off or unreadable, DWM
/// composition is unavailable, or the OS rejects the attribute (Windows
/// versions before 11 22H2 do not implement it). The caller should then keep
/// painting an opaque background. This requests a backdrop only; the caller
/// remains responsible for transparent client areas.
///
/// There is no timer here: call once after window creation and again after
/// the relevant system settings change.
#[must_use]
pub fn apply_backdrop(hwnd: HWND, transient: bool) -> bool {
    if hwnd.0.is_null() || high_contrast() || !transparency_effects_enabled() {
        return false;
    }
    let composition_enabled = unsafe { DwmIsCompositionEnabled() };
    if !composition_enabled.is_ok_and(|enabled| enabled.as_bool()) {
        return false;
    }

    let backdrop = if transient {
        DWMSBT_TRANSIENTWINDOW
    } else {
        DWMSBT_MAINWINDOW
    };
    let size = u32::try_from(size_of::<DWM_SYSTEMBACKDROP_TYPE>()).unwrap_or(0);
    unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE,
            std::ptr::from_ref(&backdrop).cast(),
            size,
        )
    }
    .is_ok()
}

/// Converts a palette `0xAARRGGBB` colour into a Win32 `COLORREF` (`0x00BBGGRR`).
const fn argb_to_colorref(argb: u32) -> u32 {
    let red = (argb >> 16) & 0xFF;
    let green = (argb >> 8) & 0xFF;
    let blue = argb & 0xFF;
    red | (green << 8) | (blue << 16)
}

/// Paints the native caption bar with the panel's own background and text
/// colours so the system titlebar blends into the workspace instead of
/// leaving a separate dark strip above it.
///
/// Uses `DWMWA_CAPTION_COLOR`, `DWMWA_TEXT_COLOR` and `DWMWA_BORDER_COLOR`,
/// which Windows 11 (build 22000+) implements; older systems reject the
/// attributes and keep their default frame. Returns `true` when the caption
/// colour was accepted.
pub fn set_titlebar_colors(hwnd: HWND, background_argb: u32, text_argb: u32) -> bool {
    if hwnd.0.is_null() {
        return false;
    }
    let caption = argb_to_colorref(background_argb);
    let text = argb_to_colorref(text_argb);
    let size = u32::try_from(size_of::<u32>()).unwrap_or(0);
    unsafe {
        let caption_applied = DwmSetWindowAttribute(
            hwnd,
            DWMWA_CAPTION_COLOR,
            std::ptr::from_ref(&caption).cast(),
            size,
        )
        .is_ok();
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_TEXT_COLOR,
            std::ptr::from_ref(&text).cast(),
            size,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            std::ptr::from_ref(&caption).cast(),
            size,
        );
        caption_applied
    }
}

/// `DWMWCP_DONOTROUND` / `DWMWCP_ROUND` from `DWM_WINDOW_CORNER_PREFERENCE`.
const DWMWCP_DONOTROUND: i32 = 1;
const DWMWCP_ROUND: i32 = 2;

/// Forces square (or rounded) DWM corners on a top-level window.
///
/// Windows 11 rounds every top-level window by default, which leaves an
/// undesired rounded mask around custom popups whose content is rectangular.
/// Returns `true` only when DWM accepted the attribute (Windows 11 22000+).
pub fn set_window_corner(hwnd: HWND, round: bool) -> bool {
    if hwnd.0.is_null() {
        return false;
    }
    let preference = DWM_WINDOW_CORNER_PREFERENCE(if round {
        DWMWCP_ROUND
    } else {
        DWMWCP_DONOTROUND
    });
    let size = u32::try_from(size_of::<DWM_WINDOW_CORNER_PREFERENCE>()).unwrap_or(0);
    unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            std::ptr::from_ref(&preference).cast(),
            size,
        )
    }
    .is_ok()
}

/// Turns off DWM's non-client rendering for a borderless DirectComposition
/// popup while leaving its client surface (and client-drawn shadows) intact.
///
/// `DWMWA_BORDER_COLOR` alone is not enough on Windows 11: DWM can still draw
/// a thin accent line and a rectangular frame shadow in the invisible padding
/// of a transparent popup. Disabling non-client rendering removes those
/// artifacts, so only the rounded island and the shadow painted by GPUI are
/// visible. Returns `true` when DWM accepted the policy.
pub fn disable_non_client_rendering(hwnd: HWND) -> bool {
    if hwnd.0.is_null() {
        return false;
    }
    let policy = DWMNCRENDERINGPOLICY(DWMNCRP_DISABLED.0);
    let size = u32::try_from(size_of::<DWMNCRENDERINGPOLICY>()).unwrap_or(0);
    unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_NCRENDERING_POLICY,
            std::ptr::from_ref(&policy).cast(),
            size,
        )
    }
    .is_ok()
}

/// Clears the legacy DWM accent policy that GPUI installs for
/// `WindowBackgroundAppearance::Transparent` (`ACCENT_ENABLE_TRANSPARENTGRADIENT`).
///
/// On a DirectComposition (`WS_EX_NOREDIRECTIONBITMAP`) window that accent
/// makes DWM show only the frame while the GPU-presented content stays
/// invisible. Resetting the policy to `ACCENT_DISABLED` keeps GPUI's
/// transparent clear colour while letting the composed surface show.
pub fn clear_window_composition(hwnd: HWND) -> bool {
    if hwnd.0.is_null() {
        return false;
    }
    #[repr(C)]
    struct AccentPolicy {
        state: i32,
        flags: i32,
        gradient_color: u32,
        animation_id: i32,
    }
    #[repr(C)]
    struct WindowCompositionAttributeData {
        attribute: i32,
        data: *mut core::ffi::c_void,
        size: usize,
    }
    type SetWindowCompositionAttribute =
        unsafe extern "system" fn(HWND, *mut WindowCompositionAttributeData) -> BOOL;
    const WCA_ACCENT_POLICY: i32 = 19;
    const ACCENT_DISABLED: i32 = 0;
    unsafe {
        let Ok(user32) = GetModuleHandleA(PCSTR::from_raw(c"user32.dll".as_ptr().cast())) else {
            return false;
        };
        let Some(proc) = GetProcAddress(
            user32,
            PCSTR::from_raw(c"SetWindowCompositionAttribute".as_ptr().cast()),
        ) else {
            return false;
        };
        // SAFETY: `SetWindowCompositionAttribute` has this exact signature in
        // user32; the procedure address comes from the live module.
        let set_window_composition_attribute: SetWindowCompositionAttribute =
            std::mem::transmute(proc);
        let accent = AccentPolicy {
            state: ACCENT_DISABLED,
            flags: 0,
            gradient_color: 0,
            animation_id: 0,
        };
        let mut data = WindowCompositionAttributeData {
            attribute: WCA_ACCENT_POLICY,
            data: std::ptr::from_ref(&accent).cast_mut().cast(),
            size: size_of::<AccentPolicy>(),
        };
        set_window_composition_attribute(hwnd, &mut data).as_bool()
    }
}

/// Reads and converts one Win32 system colour into `0xAARRGGBB`.
fn system_color(index: SYS_COLOR_INDEX) -> u32 {
    colorref_to_argb(unsafe { GetSysColor(index) })
}

/// Converts a Win32 `COLORREF` (`0x00BBGGRR`) into the palette's `0xAARRGGBB`.
fn colorref_to_argb(colorref: u32) -> u32 {
    let red = colorref & 0xFF;
    let green = (colorref >> 8) & 0xFF;
    let blue = (colorref >> 16) & 0xFF;
    0xFF00_0000 | (red << 16) | (green << 8) | blue
}

/// Whether the background should be treated as a dark theme by the palette's
/// light/dark helper methods.
fn color_is_dark(argb: u32) -> bool {
    let red = (argb >> 16) & 0xFF;
    let green = (argb >> 8) & 0xFF;
    let blue = argb & 0xFF;
    red * 299 + green * 587 + blue * 114 < 128_000
}

/// Reads `HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize`
/// `EnableTransparency`. A missing value or failed read is treated as off, so
/// the caller falls back to an opaque window rather than guessing.
fn transparency_effects_enabled() -> bool {
    let mut enabled: u32 = 0;
    let mut bytes = u32::try_from(size_of::<u32>()).unwrap_or(0);
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("EnableTransparency"),
            RRF_RT_REG_DWORD,
            None,
            Some(std::ptr::from_mut(&mut enabled).cast()),
            Some(std::ptr::from_mut(&mut bytes)),
        )
    };
    status == ERROR_SUCCESS && bytes == 4 && enabled != 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::WindowAppearance;

    #[test]
    fn contrast_palette_uses_injected_system_colors_for_both_backgrounds() {
        for (window, dark) in [(0xFF10_2030, true), (0xFFF0_E0D0, false)] {
            let colors = ContrastColors {
                window,
                window_text: 0xFF12_3456,
                highlight: 0xFF23_4567,
                highlight_text: 0xFF34_5678,
                gray_text: 0xFF45_6789,
                frame: 0xFF56_789A,
            };
            for appearance in [WindowAppearance::Light, WindowAppearance::Dark] {
                let p = contrast_palette_with_colors(*crate::ui::palette(appearance), colors);
                assert!(p.high_contrast);
                assert_eq!(p.dark, dark);
                assert_eq!(p.surface(), window);
                assert_eq!(p.card_fill(), window);
                assert_eq!(p.design_stroke(), 0xFF56_789A);
                assert_eq!(p.muted(), 0xFF12_3456);
                assert_eq!(p.accent, 0xFF23_4567);
                assert_eq!(p.on_accent, 0xFF34_5678);
                assert_eq!(p.text_disabled, 0xFF45_6789);
            }
        }
    }
}
