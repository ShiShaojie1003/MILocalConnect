//! Compact GPUI flyout for live tray actions: dual-protocol radar, connected
//! Xiaomi devices with cast actions, recent clipboard rows and footer links.

use gpui::{
    Context, Entity, InteractiveElement, IntoElement, KeyDownEvent, ParentElement, Render,
    SharedString, StatefulInteractiveElement, Styled, div, px,
};
use mc_clipboard::pasteboard::Pasteboard;

use crate::app::RootView;
use crate::ui::{self, argb};

/// One device shown in the tray flyout.
#[derive(Clone)]
pub struct TrayDevice {
    /// Protocol-prefixed radar id.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Protocol caption.
    pub protocol: String,
    /// Whether the device is a Xiaomi peer and supports media actions.
    pub xiaomi: bool,
    /// Whether this Xiaomi peer is known to be connected.
    pub connected: bool,
    /// Whether this connected device can be cast to (phones/tablets only).
    pub castable: bool,
    /// Whether a LocalSend peer has not been refreshed recently.
    pub offline: bool,
    /// Device type for the visual glyph.
    pub icon: ui::DeviceIcon,
}

/// Recent in-memory clipboard history line.
#[derive(Clone)]
pub struct TrayClipboard {
    /// Detail text to copy.
    pub text: String,
    /// Only complete content can be copied.
    pub copyable: bool,
}

/// Immutable snapshot used only while the tray flyout is visible.
#[derive(Clone, Default)]
pub struct TraySnapshot {
    /// Current nearby devices from both protocols.
    pub devices: Vec<TrayDevice>,
    /// Xiaomi peers with a live connection; only these offer 投屏.
    pub connected: Vec<TrayDevice>,
    /// Newest three clipboard history entries.
    pub clipboard: Vec<TrayClipboard>,
    /// Visible text of the latest manual「刷新设备」outcome.
    pub refresh_text: Option<String>,
    /// Whether a manual refresh is still waiting for results.
    pub refreshing: bool,
}

/// Non-activating GPUI tray flyout.
pub struct TrayPanelView {
    root: Entity<RootView>,
    _subscriptions: Vec<gpui::Subscription>,
    focus: gpui::FocusHandle,
    active_revision: Option<u64>,
    /// `(cursor screen y in DIPs, starting height in DIPs)` while dragging the
    /// top edge to resize the flyout.
    resize_start: Option<(f64, u16)>,
    /// Latest height chosen during the current resize drag.
    resize_target: Option<u16>,
}

fn activation_dismissal(
    active_revision: &mut Option<u64>,
    active: bool,
    revision: u64,
    over_tray: bool,
) -> Option<u64> {
    if active {
        *active_revision = Some(revision);
        None
    } else {
        let previous = active_revision.take();
        if over_tray { None } else { previous }
    }
}

/// Normalizes line breaks for single-line clipboard previews while the
/// original text stays untouched for copying.
pub(crate) fn single_line(text: &str) -> String {
    text.split(['\r', '\n', '\u{0085}', '\u{2028}', '\u{2029}'])
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

impl TrayPanelView {
    /// Create the flyout bound to the resident main panel.
    pub fn new(root: Entity<RootView>, window: &mut gpui::Window, cx: &mut Context<Self>) -> Self {
        let subscriptions = vec![
            cx.observe(&root, |_, _, cx| cx.notify()),
            cx.observe_window_activation(window, |this, window, _| {
                let active = window.is_window_active();
                if let Some(revision) = activation_dismissal(
                    &mut this.active_revision,
                    active,
                    crate::tray::flyout_revision(),
                    !active && crate::tray::cursor_over_tray_icon(),
                ) {
                    crate::tray::dismiss_flyout_revision(revision);
                }
            }),
        ];
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        Self {
            root,
            _subscriptions: subscriptions,
            focus,
            active_revision: None,
            resize_start: None,
            resize_target: None,
        }
    }
}

impl Render for TrayPanelView {
    fn render(&mut self, _window: &mut gpui::Window, cx: &mut Context<Self>) -> impl IntoElement {
        use ui::lab;

        if crate::tray::flyout_kind() == crate::tray::TrayFlyoutKind::Compact {
            return crate::tray_menu::render_compact_menu(
                self.root.clone(),
                self.focus.clone(),
                cx,
            );
        }

        let root = self.root.clone();
        let snapshot = root.read(cx).tray_snapshot();
        let p = ui::palette_for_window(cx.window_appearance());
        let device_count = snapshot.devices.len();

        // Header: brand mark, nearby device count pill, refresh and close.
        let close = lab::icon_button(
            SharedString::from("tray-close"),
            "icons/dismiss-regular.svg",
            14.,
            28.,
            p.muted(),
            &p,
            cx.listener(|_, _, _, _cx| {
                crate::tray::hide_flyout_window();
            }),
        );
        let refresh_root = self.root.clone();
        let refresh = lab::icon_button(
            SharedString::from("tray-refresh"),
            "icons/lab-refresh.svg",
            16.,
            28.,
            p.muted(),
            &p,
            cx.listener(move |_, _, _, cx| {
                refresh_root.update(cx, |root, cx| root.tray_refresh(cx));
            }),
        );
        let header = div()
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.))
            .child(ui::brand_logo("tray-brand", 28.0))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .text_size(px(16.))
                    .line_height(px(22.))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(argb(p.text))
                    .child("附近设备"),
            )
            .child(lab::pill(&format!("{device_count} 台"), &p))
            .child(refresh)
            .child(close);
        // Visible outcome of the latest「刷新设备」request: shown directly
        // under the header so a click never appears to do nothing.
        let refresh_row = snapshot.refresh_text.clone().map(|text| {
            div()
                .id("tray-refresh-result")
                .debug_selector(|| "tray-refresh-result".into())
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .child(
                    div()
                        .w(px(6.))
                        .h(px(6.))
                        .rounded_full()
                        .bg(argb(if snapshot.refreshing {
                            p.accent
                        } else {
                            p.muted()
                        })),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(px(ui::CAPTION.size))
                        .line_height(px(ui::CAPTION.line))
                        .text_color(argb(p.muted()))
                        .child(text),
                )
                .into_any_element()
        });

        // Dual-protocol radar; online devices keep the first slots so stale
        // LocalSend peers cannot push live devices out of view. Offline nodes
        // stay muted like the main radar and never open the send picker.
        let mut ordered: Vec<&TrayDevice> = snapshot.devices.iter().collect();
        ordered.sort_by_key(|device| device.offline);
        let offline_ids: Vec<String> = ordered
            .iter()
            .filter(|device| device.offline)
            .map(|device| device.id.clone())
            .collect();
        let ids: Vec<String> = ordered.iter().map(|d| d.id.clone()).collect();
        let nodes: Vec<ui::RadarNode<'_>> = ordered
            .iter()
            .enumerate()
            .map(|(index, device)| ui::RadarNode {
                device: device.icon,
                id: &ids[index],
                name: &device.name,
                selected: false,
                offline: device.offline,
            })
            .collect();
        let radar_root = self.root.clone();
        let offline_ids_for_click = offline_ids.clone();
        let radar = lab::radar(
            &nodes,
            210.,
            &p,
            move |id, _window, app| {
                let device_id = id.to_string();
                if offline_ids_for_click.iter().any(|offline| offline == &device_id) {
                    radar_root.update(app, |root, cx| root.tray_note_offline(cx));
                    return;
                }
                crate::tray::hide_flyout_window();
                radar_root.update(app, |root, cx| root.tray_send_files_to(device_id, cx));
            },
            None,
        );
        let radar_block = div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(radar)
            .child(if snapshot.devices.is_empty() {
                lab::hint("附近未发现小米互传或 LocalSend 设备", &p)
            } else {
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.))
                    .child(div().w(px(6.)).h(px(6.)).rounded_full().bg(argb(p.accent)))
                    .child(lab::hint("蓝色节点 · 双协议设备雷达", &p))
                    .into_any_element()
            });

        // Devices beyond the radar's four slots remain reachable here so the
        // tray total always matches the main radar page.
        let more_devices: Vec<TrayDevice> = ordered.iter().skip(4).map(|d| (*d).clone()).collect();
        let more_block = (!more_devices.is_empty()).then(|| {
            let mut rows: Vec<gpui::AnyElement> = vec![lab::section_label("更多设备", &p)];
            let len = more_devices.len();
            for (index, device) in more_devices.into_iter().enumerate() {
                let last = index + 1 == len;
                let action = if device.offline {
                    lab::pill("离线", &p)
                } else {
                    let more_root = self.root.clone();
                    let device_id = device.id.clone();
                    ui::button(
                        SharedString::from(format!("tray-more-send-{index}")),
                        "发送",
                        ui::ButtonVariant::Standard,
                        &p,
                        cx.listener(move |_, _, _, cx| {
                            let device_id = device_id.clone();
                            crate::tray::hide_flyout_window();
                            more_root
                                .update(cx, |root, cx| root.tray_send_files_to(device_id, cx));
                        }),
                    )
                };
                rows.push(
                    div()
                        .w_full()
                        .debug_selector(move || format!("tray-more-row-{index}"))
                        .child(lab::row(
                            last,
                            &p,
                            vec![
                                lab::device_tile(device.icon, 32., device.xiaomi, &p),
                                lab::text_block(&device.name, &device.protocol, &p),
                                action,
                            ],
                        ))
                        .into_any_element(),
                );
            }
            div()
                .debug_selector(|| "tray-more-devices".into())
                .w_full()
                .flex()
                .flex_col()
                .gap(px(2.))
                .children(rows)
                .into_any_element()
        });

        // Connected Xiaomi devices with cast action; LocalSend never casts.
        let mut connected_children: Vec<gpui::AnyElement> =
            vec![lab::section_label("已连接的小米设备", &p)];
        if snapshot.connected.is_empty() {
            connected_children.push(lab::hint("暂无已连接的小米设备", &p));
        }
        let connected_len = snapshot.connected.len();
        for (index, device) in snapshot.connected.iter().cloned().enumerate() {
            let last = index + 1 == connected_len;
            let action = if device.castable {
                let mirror_id = device.id.clone();
                let mirror_root = self.root.clone();
                ui::button(
                    SharedString::from(format!("tray-mirror-{}", device.id)),
                    "投屏",
                    ui::ButtonVariant::Accent,
                    &p,
                    cx.listener(move |_, _, _, cx| {
                        let id = mirror_id.clone();
                        crate::tray::hide_flyout_window();
                        mirror_root.update(cx, |root, cx| {
                            root.tray_start_mirror(&id, cx);
                        });
                    }),
                )
            } else {
                lab::pill("已连接", &p)
            };
            connected_children.push(
                div()
                    .w_full()
                    .debug_selector(move || format!("tray-connected-row-{index}"))
                    .child(lab::row(
                        last,
                        &p,
                        vec![
                            lab::device_tile(device.icon, 36., true, &p),
                            lab::text_block(&device.name, &device.protocol, &p),
                            action,
                        ],
                    ))
                    .into_any_element(),
            );
        }
        let connected_block = div()
            .debug_selector(|| "tray-connected".into())
            .w_full()
            .flex()
            .flex_col()
            .gap(px(2.))
            .children(connected_children);

        // Recent clipboard entries, newest first, single-line ellipsis with a
        // dedicated copy button on the right.
        let mut clip_children: Vec<gpui::AnyElement> = vec![lab::section_label("最近剪贴板", &p)];
        if snapshot.clipboard.is_empty() {
            clip_children.push(lab::hint("暂无剪贴板记录", &p));
        }
        let clip_len = snapshot.clipboard.len();
        for (index, clip) in snapshot.clipboard.into_iter().enumerate() {
            let last = index + 1 == clip_len;
            let preview = single_line(&clip.text);
            let copy_text = clip.text.clone();
            let copy = if clip.copyable {
                lab::icon_button(
                    SharedString::from(format!("tray-copy-{index}")),
                    "icons/lab-copy.svg",
                    16.,
                    28.,
                    p.muted(),
                    &p,
                    move |_, _, _| {
                        let _ = mc_clipboard::pasteboard::SystemPasteboard::new()
                            .write_text_local_only(&copy_text);
                    },
                )
            } else {
                div().w(px(28.)).h(px(28.)).into_any_element()
            };
            clip_children.push(lab::row(
                last,
                &p,
                vec![
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(13.))
                        .line_height(px(18.))
                        .text_color(argb(if clip.copyable { p.text } else { p.muted() }))
                        .child(preview)
                        .into_any_element(),
                    copy,
                ],
            ));
        }
        let clipboard_block = div()
            .debug_selector(|| "tray-clipboard".into())
            .w_full()
            .flex()
            .flex_col()
            .gap(px(2.))
            .children(clip_children);

        // Footer: home on the left, settings on the right. Sending starts by
        // clicking a peer in the radar above; the shelf or main window keeps
        // its own entry points.
        let home_root = self.root.clone();
        let inbox_root = self.root.clone();
        let settings_root = self.root.clone();
        let footer = div()
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.))
            .pt(px(4.))
            .border_t_1()
            .border_color(argb(p.design_stroke()))
            .child(lab::flat_button(
                SharedString::from("tray-home"),
                Some("icons/lab-home.svg"),
                "主页",
                p.text,
                &p,
                cx.listener(move |_, _, _, cx| {
                    crate::tray::hide_flyout_window();
                    home_root.update(cx, |root, cx| root.tray_open_page(false, cx));
                }),
            ))
            .child(div().flex_1())
            .child(lab::icon_button(
                SharedString::from("tray-inbox"),
                "icons/lab-send.svg",
                18.,
                32.,
                p.text,
                &p,
                cx.listener(move |_, _, _, cx| {
                    crate::tray::hide_flyout_window();
                    inbox_root.update(cx, |root, _| root.open_inbox());
                }),
            ))
            .child(lab::icon_button(
                SharedString::from("tray-settings"),
                "icons/lab-settings.svg",
                18.,
                32.,
                p.text,
                &p,
                cx.listener(move |_, _, _, cx| {
                    crate::tray::hide_flyout_window();
                    settings_root.update(cx, |root, cx| root.tray_open_page(true, cx));
                }),
            ));

        // Top-edge resize handle: dragging it grows the flyout upward while
        // its bottom edge stays anchored above the tray icon. A short-lived
        // foreground loop (only while the button is held) drives the native
        // resize from the absolute cursor position, so it stays glued to the
        // pointer and persists the final height even if the window moves away
        // from GPUI's window-relative hover area mid-drag.
        let resize_down = cx.listener(|this, _event: &gpui::MouseDownEvent, window, cx| {
            if this.resize_start.is_some() {
                return;
            }
            let Some((_, cursor_y)) = crate::tray::cursor_screen_dips(window) else {
                return;
            };
            let height = this.root.read(cx).tray_panel_height();
            this.resize_start = Some((cursor_y, height));
            this.resize_target = Some(height);
            cx.notify();
            cx.spawn_in(window, async move |this, cx| {
                loop {
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(8))
                        .await;
                    if !crate::tray::left_mouse_button_down() {
                        break;
                    }
                    let updated = this.update_in(cx, |this, window, cx| {
                        let Some((start_y, start_height)) = this.resize_start else {
                            return;
                        };
                        let Some((_, cursor_y)) = crate::tray::cursor_screen_dips(window) else {
                            return;
                        };
                        let delta = start_y - cursor_y;
                        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                        let target = (f64::from(start_height) + delta).round().clamp(
                            f64::from(crate::settings::MIN_TRAY_PANEL_HEIGHT),
                            f64::from(crate::settings::MAX_TRAY_PANEL_HEIGHT),
                        ) as u16;
                        if this.resize_target != Some(target)
                            && crate::tray::resize_flyout_window(window, f32::from(target))
                        {
                            this.resize_target = Some(target);
                            cx.notify();
                        }
                    });
                    if updated.is_err() {
                        break;
                    }
                }
                // Persist the final height from the last tracked pointer
                // position, even if the window went away during the drag.
                let _ = this.update(cx, |this, cx| {
                    let Some((_, start_height)) = this.resize_start.take() else {
                        return;
                    };
                    let target = this.resize_target.take().unwrap_or(start_height);
                    this.root
                        .update(cx, |root, cx| root.set_tray_panel_height(target, cx));
                    cx.notify();
                });
            })
            .detach();
        });
        let resize_handle = div()
            .id("tray-resize")
            .debug_selector(|| "tray-resize".into())
            .w_full()
            .h(px(8.))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .cursor_row_resize()
            .on_mouse_down(gpui::MouseButton::Left, resize_down)
            .child(
                div()
                    .w(px(36.))
                    .h(px(3.))
                    .rounded(px(1.5))
                    .bg(argb(p.design_stroke())),
            );

        // The tray window has a transparent, composition-backed background;
        // only this large-radius rounded surface and its border are painted.
        div()
            .track_focus(&self.focus)
            .size_full()
            .flex()
            .flex_col()
            .rounded(px(crate::tray::FLYOUT_RADIUS))
            .bg(argb(p.card_fill()))
            .border_1()
            .border_color(argb(p.design_stroke()))
            .on_key_down(cx.listener(|_, event: &KeyDownEvent, _window, _cx| {
                if event.keystroke.key.eq_ignore_ascii_case("escape") {
                    crate::tray::hide_flyout_window();
                }
            }))
            .on_mouse_down_out(cx.listener(|_, _, _window, _cx| {
                crate::tray::hide_flyout_window();
            }))
            .child(resize_handle)
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.))
                    .flex()
                    .flex_col()
                    .gap(px(10.))
                    .px(px(16.))
                    .pb(px(16.))
                    // 16 px visual inset: 8 px drag handle + 8 px here.
                    .pt(px(8.))
                    .child(header)
                    .children(refresh_row)
                    .child(
                        div()
                            .id("tray-body")
                            .flex_1()
                            .min_h(px(0.))
                            .overflow_y_scroll()
                            .flex()
                            .flex_col()
                            .gap(px(10.))
                            .child(radar_block)
                            .children(more_block)
                            .child(connected_block)
                            .child(clipboard_block),
                    )
                    .child(footer),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod lifecycle_tests {
    use super::{activation_dismissal, single_line};

    #[test]
    fn clipboard_preview_normalizes_line_breaks_without_changing_original() {
        let original = "一\r\n二\r三\n四\u{0085}五\u{2028}六\u{2029}七";
        assert_eq!(single_line(original), "一 二 三 四 五 六 七");
        assert!(original.contains("\r\n"));
    }

    #[test]
    fn initial_inactive_does_not_dismiss_and_tray_click_is_single_toggle() {
        let mut active = None;
        assert_eq!(activation_dismissal(&mut active, false, 3, false), None);
        assert_eq!(activation_dismissal(&mut active, true, 3, false), None);
        assert_eq!(activation_dismissal(&mut active, false, 3, true), None);
        assert_eq!(activation_dismissal(&mut active, true, 7, false), None);
        assert_eq!(activation_dismissal(&mut active, false, 7, false), Some(7));
    }
}
