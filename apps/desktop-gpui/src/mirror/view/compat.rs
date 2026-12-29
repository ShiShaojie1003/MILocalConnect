//! Local compatibility shims for the ported mirror chrome.
//!
//! The upstream chrome references icon variants, a palette helper and shared
//! `ui` helpers that live outside this module's edit scope in this workspace.
//! Everything needed is implemented here so the mirror UI stays
//! self-contained: vector-painted glyphs for the new icons and a palette
//! alpha-tint extension trait.

use gpui::prelude::*;
use gpui::{AnyElement, App, PathBuilder, SharedString, Window, point, px};

use crate::ui::{self, argb, Icon, Palette};

/// Tint the palette's accent colour with an explicit alpha byte.
pub(crate) trait PaletteExt {
    fn accent_tint(&self, alpha: u8) -> u32;
}

impl PaletteExt for Palette {
    fn accent_tint(&self, alpha: u8) -> u32 {
        (self.accent & 0x00FF_FFFF) | ((alpha as u32) << 24)
    }
}

/// Glyphs used by the mirror chrome and launch prompt.
///
/// Existing `ui::Icon` variants are delegated to the shared icon renderer;
/// the newer Fluent icons are painted locally as stroked vector paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Glyph {
    Back,
    Home,
    Recents,
    Lock,
    Muted,
    Speaker,
    Pin,
    Panel,
    Dismiss,
    Cast,
    Phone,
}

impl Glyph {
    pub(crate) fn is_navigation(self) -> bool {
        matches!(self, Self::Back | Self::Home | Self::Recents)
    }
}

/// Render a mirror glyph at `size`, tinted with `colour`.
pub(crate) fn icon(glyph: Glyph, size: f32, colour: u32, filled: bool) -> AnyElement {
    match glyph {
        Glyph::Dismiss => ui::icon(Icon::Dismiss, size, colour, filled),
        Glyph::Cast => ui::icon(Icon::Cast, size, colour, filled),
        Glyph::Phone => ui::icon(Icon::Phone, size, colour, filled),
        _ => painted_icon(glyph, size, colour),
    }
}

fn painted_icon(glyph: Glyph, size: f32, colour: u32) -> AnyElement {
    // Icon geometry is authored in a 24x24 viewbox and scaled to `size`.
    let stroke = (size * 1.8 / 24.0).max(1.25);
    gpui::canvas(
        move |_, _, _| {},
        move |bounds, _, window, _| {
            let s = size / 24.0;
            let ox = bounds.origin.x;
            let oy = bounds.origin.y;
            let pt = move |x: f32, y: f32| point(ox + px(x * s), oy + px(y * s));
            let mut b = PathBuilder::stroke(px(stroke));
            match glyph {
                Glyph::Back => {
                    b.move_to(pt(19., 12.));
                    b.line_to(pt(5., 12.));
                    b.move_to(pt(11., 6.));
                    b.line_to(pt(5., 12.));
                    b.line_to(pt(11., 18.));
                }
                Glyph::Home => {
                    b.move_to(pt(3., 11.));
                    b.line_to(pt(12., 3.));
                    b.line_to(pt(21., 11.));
                    b.move_to(pt(5.5, 9.5));
                    b.line_to(pt(5.5, 20.));
                    b.line_to(pt(18.5, 20.));
                    b.line_to(pt(18.5, 9.5));
                    b.move_to(pt(10., 20.));
                    b.line_to(pt(10., 14.5));
                    b.line_to(pt(14., 14.5));
                    b.line_to(pt(14., 20.));
                }
                Glyph::Recents => {
                    // Clock circle approximated with a 28-segment polyline.
                    let (cx, cy, r) = (12.0f32, 12.0f32, 9.0f32);
                    let steps = 28;
                    for i in 0..=steps {
                        let a = i as f32 / steps as f32 * std::f32::consts::TAU;
                        let p = pt(cx + r * a.cos(), cy + r * a.sin());
                        if i == 0 {
                            b.move_to(p);
                        } else {
                            b.line_to(p);
                        }
                    }
                    b.close();
                    b.move_to(pt(12., 7.));
                    b.line_to(pt(12., 12.));
                    b.line_to(pt(15.5, 14.));
                }
                Glyph::Lock => {
                    b.move_to(pt(5., 11.));
                    b.line_to(pt(19., 11.));
                    b.line_to(pt(19., 20.));
                    b.line_to(pt(5., 20.));
                    b.close();
                    b.move_to(pt(8., 11.));
                    b.line_to(pt(8., 7.5));
                    b.cubic_bezier_to(pt(16., 7.5), pt(8., 2.5), pt(16., 2.5));
                    b.line_to(pt(16., 11.));
                    b.move_to(pt(12., 14.5));
                    b.line_to(pt(12., 16.5));
                }
                Glyph::Speaker | Glyph::Muted => {
                    b.move_to(pt(4., 9.5));
                    b.line_to(pt(8., 9.5));
                    b.line_to(pt(12.5, 5.5));
                    b.line_to(pt(12.5, 18.5));
                    b.line_to(pt(8., 14.5));
                    b.line_to(pt(4., 14.5));
                    b.close();
                    if glyph == Glyph::Muted {
                        b.move_to(pt(16., 9.5));
                        b.line_to(pt(21., 14.5));
                        b.move_to(pt(21., 9.5));
                        b.line_to(pt(16., 14.5));
                    } else {
                        b.move_to(pt(15.5, 8.8));
                        b.cubic_bezier_to(pt(15.5, 15.2), pt(18.2, 10.), pt(18.2, 14.));
                        b.move_to(pt(18., 6.2));
                        b.cubic_bezier_to(pt(18., 17.8), pt(22.2, 8.5), pt(22.2, 15.5));
                    }
                }
                Glyph::Pin => {
                    b.move_to(pt(8., 4.));
                    b.line_to(pt(16., 4.));
                    b.move_to(pt(9., 4.));
                    b.line_to(pt(9., 10.));
                    b.line_to(pt(6.5, 13.));
                    b.line_to(pt(17.5, 13.));
                    b.line_to(pt(15., 10.));
                    b.line_to(pt(15., 4.));
                    b.move_to(pt(12., 13.));
                    b.line_to(pt(12., 20.));
                }
                Glyph::Panel => {
                    b.move_to(pt(4., 5.));
                    b.line_to(pt(20., 5.));
                    b.line_to(pt(20., 19.));
                    b.line_to(pt(4., 19.));
                    b.close();
                    b.move_to(pt(15., 5.));
                    b.line_to(pt(15., 19.));
                }
                Glyph::Dismiss | Glyph::Cast | Glyph::Phone => {}
            }
            if let Ok(path) = b.build() {
                window.paint_path(path, argb(colour));
            }
        },
    )
    .size(px(size))
    .flex_shrink_0()
    .into_any_element()
}

/// Local `tray::fit_own_window_content` has no `centre` switch (always
/// centred); keep the upstream call shape used by the mirror view.
pub(crate) fn fit_own_window_content(
    window: &mut gpui::Window,
    content_width: f32,
    content_height: f32,
    _centre: bool,
) -> bool {
    crate::tray::fit_own_window_content(window, content_width, content_height)
}

/// Pin the exact mirror window always-on-top (local tray has no mirror-specific
/// helper; local `tray::set_window_topmost_by_title` targets by title and would
/// hit the wrong window when two phones share a name).
pub(crate) fn pin_mirror_window(window: &gpui::Window, topmost: bool) -> bool {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        HWND_NOTOPMOST, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos,
    };
    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return false;
    };
    let RawWindowHandle::Win32(raw) = handle.as_raw() else {
        return false;
    };
    let hwnd = HWND(raw.hwnd.get() as *mut core::ffi::c_void);
    let insert_after = if topmost { HWND_TOPMOST } else { HWND_NOTOPMOST };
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

/// Flat icon button matching `ui::icon_button` but accepting a mirror glyph.
pub(crate) fn icon_button(
    id: SharedString,
    glyph: Glyph,
    glyph_size: f32,
    box_size: f32,
    colour: u32,
    p: &Palette,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    const BTN_RADIUS: f32 = 4.0;
    gpui::div()
        .id(id.clone())
        .debug_selector({
            let id = id.clone();
            move || id.to_string()
        })
        .w(px(box_size))
        .h(px(box_size))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(BTN_RADIUS))
        .cursor_pointer()
        .hover(move |style| style.bg(argb(p.subtle_hover)))
        .active(move |style| style.bg(argb(p.subtle_pressed)))
        .on_click(on_click)
        .child(icon(glyph, glyph_size, colour, false))
        .into_any_element()
}
