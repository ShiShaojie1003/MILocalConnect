//! Compact context menu painted inside the resident tray window on right-click.
//!
//! The window has one GPUI entity so switching between the rich panel (left)
//! and this compact menu (right) only changes the surface in place. It never
//! destroys and recreates the native window under the pointer.

use gpui::{
    App, Entity, InteractiveElement, IntoElement, KeyDownEvent, ParentElement,
    StatefulInteractiveElement, Styled, div, px,
};

use crate::app::RootView;
use crate::ui::{self, argb};

/// The compact tray context menu is shown at 60% of its original design size.
fn menu_px(value: f32) -> gpui::Pixels {
    px(value * crate::tray::FLYOUT_SCALE)
}

fn tray_menu_item(
    id: &'static str,
    icon_path: &'static str,
    label: &'static str,
    colour: u32,
    p: &ui::Palette,
    on_click: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut App) + 'static,
) -> gpui::AnyElement {
    let hover = p.bg_tertiary;
    div()
        .id(id)
        .debug_selector(move || id.to_string())
        .w_full()
        .h(menu_px(38.))
        .px(menu_px(10.))
        .rounded(menu_px(7.))
        .flex()
        .flex_row()
        .items_center()
        .gap(menu_px(10.))
        .cursor_pointer()
        .text_size(menu_px(14.))
        .line_height(menu_px(20.))
        .font_weight(gpui::FontWeight::MEDIUM)
        .text_color(argb(colour))
        .hover(move |style| style.bg(argb(hover)))
        .child(ui::lab::svg_icon(
            icon_path,
            17. * crate::tray::FLYOUT_SCALE,
            colour,
        ))
        .child(label)
        .on_click(on_click)
        .into_any_element()
}

/// Right-click surface: restore the main window, refresh nearby devices, or
/// quit the resident app. The refresh result stays visible inline.
pub(crate) fn render_compact_menu(
    root: Entity<RootView>,
    focus: gpui::FocusHandle,
    cx: &mut App,
) -> gpui::AnyElement {
    let p = ui::palette_for_window(cx.window_appearance());
    let snapshot = root.read(cx).tray_snapshot();
    let refresh_root = root.clone();
    let refresh = tray_menu_item(
        "tray-menu-refresh",
        "icons/lab-refresh.svg",
        if snapshot.refreshing {
            "正在刷新设备…"
        } else {
            "刷新设备"
        },
        p.text,
        &p,
        move |_, _, app| {
            refresh_root.update(app, |root, cx| root.tray_refresh(cx));
        },
    );
    let refresh_result = snapshot.refresh_text.map(|text| {
        div()
            .id("tray-menu-refresh-result")
            .debug_selector(|| "tray-menu-refresh-result".into())
            .w_full()
            .px(menu_px(10.))
            .text_size(menu_px(12.))
            .line_height(menu_px(16.))
            .text_color(argb(p.muted()))
            .child(text)
            .into_any_element()
    });
    let open_root = root.clone();
    let open_main = tray_menu_item(
        "tray-menu-open",
        "icons/lab-home.svg",
        "打开主菜单",
        p.text,
        &p,
        move |_, _, app| {
            crate::tray::hide_flyout_window();
            open_root.update(app, |root, cx| root.tray_open_page(false, cx));
        },
    );
    let quit = tray_menu_item(
        "tray-menu-quit",
        "icons/power-regular.svg",
        "退出",
        p.text,
        &p,
        |_, _, cx| {
            crate::tray::hide_flyout_window();
            crate::request_quit(cx);
        },
    );

    div()
        .id("tray-context-menu")
        .debug_selector(|| "tray-context-menu".into())
        .track_focus(&focus)
        .on_key_down(move |event: &KeyDownEvent, _, cx| {
            if event.keystroke.key == "escape" {
                cx.stop_propagation();
                crate::tray::hide_flyout_window();
            }
        })
        .on_mouse_down_out(|_, _, _| crate::tray::hide_flyout_window())
        .size_full()
        .flex()
        .flex_col()
        .gap(menu_px(4.))
        .p(menu_px(8.))
        .rounded(menu_px(crate::tray::COMPACT_FLYOUT_RADIUS))
        .bg(argb(p.card_fill()))
        .border(menu_px(1.))
        .border_color(argb(p.design_stroke()))
        .text_color(argb(p.text))
        .child(
            div()
                .w_full()
                .h(menu_px(28.))
                .px(menu_px(6.))
                .flex()
                .flex_row()
                .items_center()
                .gap(menu_px(8.))
                .child(ui::brand_logo(
                    "tray-menu-brand",
                    22.0 * crate::tray::FLYOUT_SCALE,
                ))
                .child(
                    div()
                        .text_size(menu_px(14.))
                        .line_height(menu_px(20.))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child("MILocalConnect"),
                ),
        )
        .child(div().w_full().h(menu_px(1.)).bg(argb(p.divider)))
        .child(open_main)
        .child(refresh)
        .children(refresh_result)
        .child(quit)
        .into_any_element()
}
