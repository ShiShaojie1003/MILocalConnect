//! Floating Fluent notification window.
//!
//! The main panel is usually hidden in the tray when files arrive or finish
//! sending, so `NotificationStyle::Custom` must not depend on that window
//! being visible. This transparent topmost popup renders one notification
//! record at a time outside the main panel and never activates.

use gpui::{
    Context, Entity, InteractiveElement, IntoElement, ParentElement, Render, SharedString,
    StatefulInteractiveElement, Styled, Window, div, px,
};
use mc_core::notification_center::{NotificationAction, NotificationCategory, NotificationRecord};

use crate::app::RootView;
use crate::ui::{self, argb};

/// Window title used to find the native popup window.
pub(crate) const WINDOW_TITLE: &str = "MILocalConnect 通知";
/// Visual toast card width in DIPs.
const CARD_W: f32 = 372.0;
/// Visual toast card height in DIPs.
const CARD_H: f32 = 132.0;
/// Transparent room around the card for its soft shadow, matching the shelf.
const SHADOW_PAD: f32 = 18.0;
/// Outer window width in DIPs.
pub(crate) const WINDOW_W: f32 = CARD_W + 2.0 * SHADOW_PAD;
/// Outer window height in DIPs.
pub(crate) const WINDOW_H: f32 = CARD_H + 2.0 * SHADOW_PAD;

/// View rendered inside the floating notification window.
pub struct NotificationToastView {
    root: Entity<RootView>,
    _subscription: gpui::Subscription,
}

impl NotificationToastView {
    /// Creates the view bound to the resident root state.
    pub fn new(root: Entity<RootView>, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let subscription = cx.observe(&root, |_, _, cx| cx.notify());
        Self {
            root,
            _subscription: subscription,
        }
    }
}

/// Label for the toast action button.
fn action_label(action: &NotificationAction) -> &'static str {
    match action {
        NotificationAction::RevealFiles { .. } => "打开所在文件夹",
        NotificationAction::OpenPhoneApp { .. } => "打开应用",
        NotificationAction::CopyClipboardText { .. } => "复制",
        NotificationAction::OpenTab { .. } => "查看",
        NotificationAction::ApproveTransfer { .. } => "查看通知",
    }
}

/// Theme tint matching the category's InfoBar severity.
fn tone(record: &NotificationRecord, p: &ui::Palette) -> u32 {
    if record.success {
        p.success
    } else if matches!(
        record.category,
        NotificationCategory::FileApproval | NotificationCategory::Connection
    ) {
        p.caution
    } else {
        p.critical
    }
}

impl Render for NotificationToastView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(record) = self.root.read(cx).notification_toast_record() else {
            return div().size_full().into_any_element();
        };
        let p = ui::palette_for_window(cx.window_appearance());
        let accent = tone(&record, &p);

        let close_root = self.root.clone();
        let close = ui::lab::icon_button(
            SharedString::from("notification-toast-close"),
            "icons/dismiss-regular.svg",
            14.,
            28.,
            p.muted(),
            &p,
            move |_, _, app| {
                close_root.update(app, |root, cx| root.dismiss_notification_toast(cx));
            },
        );

        let action_text = record.action.as_ref().map(action_label);
        let action_row = action_text.map(|label| {
            let action_root = self.root.clone();
            ui::button(
                SharedString::from("notification-toast-action"),
                label,
                ui::ButtonVariant::Standard,
                &p,
                move |_, _, app| {
                    action_root.update(app, |root, cx| root.activate_notification_toast(cx));
                },
            )
        });

        let body = match record.subtitle.as_deref() {
            Some(subtitle) if !subtitle.is_empty() => format!("{subtitle} · {}", record.body),
            _ => record.body.clone(),
        };

        let hover_root = self.root.clone();
        let card = div()
            .id("notification-toast")
            .debug_selector(|| "notification-toast".into())
            .w_full()
            .h_full()
            .rounded(px(18.))
            .bg(argb(p.card_fill()))
            .shadow(vec![ui::lab::soft_shadow(0.20, 20., 6.)])
            .flex()
            .flex_row()
            .gap(px(10.))
            .p(px(14.))
            .on_hover(move |hovered, _window, app| {
                let hovered = *hovered;
                hover_root.update(app, |root, cx| {
                    root.set_notification_toast_hovered(hovered, cx);
                });
            })
            .child(
                div()
                    .w(px(10.))
                    .h(px(10.))
                    .mt(px(5.))
                    .flex_shrink_0()
                    .rounded_full()
                    .bg(argb(accent)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .h_full()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(
                        div()
                            .w_full()
                            .h(px(22.))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .text_size(px(14.))
                                    .line_height(px(20.))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(argb(p.text))
                                    .child(record.title.clone()),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(px(11.))
                                    .line_height(px(16.))
                                    .text_color(argb(p.muted()))
                                    .child(record.category.label()),
                            )
                            .child(close),
                    )
                    .child(
                        div()
                            .w_full()
                            .h(px(38.))
                            .overflow_hidden()
                            .text_size(px(13.))
                            .line_height(px(18.))
                            .text_color(argb(p.text_secondary))
                            .child(body),
                    )
                    .children(action_row.map(|row| {
                        div()
                            .w_full()
                            .h(px(32.))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.))
                            .child(row)
                            .into_any_element()
                    })),
            );

        div()
            .size_full()
            .p(px(SHADOW_PAD))
            .child(card)
            .into_any_element()
    }
}
