//! Floating quick-send island (capsule): stage dropped files, then choose a
//! nearby Xiaomi or LocalSend device; sending progress and completion come
//! from real service events correlated in [`RootView`].
//!
//! Visible states: dragging, staged, sending, done, failed. Idle is hidden;
//! the device picker is the expanded sub-state of staged. Layout follows the
//! reference capsule: 28px radius, 400px design width, soft shadow, a circular
//! blue send tile, action button and close, with the device list expanding
//! upward for bottom anchors and downward for top anchors.

use gpui::{
    App, Context, Entity, InteractiveElement, IntoElement, ParentElement, Render, SharedString,
    StatefulInteractiveElement, Styled, Window, div, px,
};

use crate::app::RootView;
use crate::service::Discovered;
use crate::ui::{self, argb};

/// Shelf design width in DIPs.
pub const SHELF_W: f32 = 400.0;
/// Capsule height in DIPs (the initial hidden window size).
pub const SHELF_H: f32 = 76.0;
/// Horizontal capsule padding.
const CAPSULE_PAD_X: f32 = 14.0;
/// Maximum number of device rows shown before the list scrolls.
const MAX_ROWS: usize = 4;
/// Height of one device row in the expanded picker.
const ROW_H: f32 = 52.0;

/// Identity and endpoint captured when the user chooses a Xiaomi device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ShelfTarget {
    pub(crate) did: String,
    pub(crate) ip: String,
    pub(crate) port: u16,
}

impl ShelfTarget {
    pub(crate) fn from_peer(peer: &Discovered) -> Self {
        Self {
            did: peer.did.clone(),
            ip: peer.ip.clone(),
            port: peer.port,
        }
    }
}

/// Final outcome published by the service event for a shelf send.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ShelfOutcome {
    /// The service confirmed delivery; the shelf shows this briefly then hides.
    Done {
        /// User-facing completion summary.
        summary: String,
    },
    /// The service reported a failure; the shelf offers retry or close.
    Failed(String),
}

/// Visible step of the shelf state machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ShelfPhase {
    /// No files staged and no drag over the shelf (hidden, or manually opened).
    Idle,
    /// A file drag is hovering over the drop zone.
    Dragging,
    /// Files are staged and waiting for an explicit device choice.
    Staged,
    /// A send request is in flight in the service worker.
    Sending,
    /// The service confirmed delivery (briefly visible before auto-hide).
    Done,
    /// The service rejected the transfer; retry or close.
    Failed,
}

/// Derives the visible phase from local staging and real service state.
pub(crate) fn shelf_phase(
    files: usize,
    drag_over: bool,
    sending: bool,
    outcome: Option<&ShelfOutcome>,
) -> ShelfPhase {
    if drag_over {
        ShelfPhase::Dragging
    } else if sending {
        ShelfPhase::Sending
    } else if let Some(outcome) = outcome {
        match outcome {
            ShelfOutcome::Done { .. } => ShelfPhase::Done,
            ShelfOutcome::Failed(_) => ShelfPhase::Failed,
        }
    } else if files > 0 {
        ShelfPhase::Staged
    } else {
        ShelfPhase::Idle
    }
}

/// Window size for the capsule, or for the capsule plus the expanded device
/// picker. The list is capped at [`MAX_ROWS`] visible rows.
pub(crate) fn shelf_window_size(expanded: bool, rows: usize) -> (f32, f32) {
    if !expanded {
        return (SHELF_W, SHELF_H);
    }
    let visible_rows = rows.clamp(1, MAX_ROWS);
    #[allow(clippy::cast_precision_loss)]
    let list_h = 88.0 + visible_rows as f32 * ROW_H + 44.0;
    (SHELF_W, SHELF_H + 10.0 + list_h)
}

/// Refuse ambiguous identities and changed endpoints rather than redirecting a send.
pub(crate) fn resolve_target<'a>(
    peers: &'a [Discovered],
    target: &ShelfTarget,
) -> Option<&'a Discovered> {
    if target.did.is_empty() || target.ip.is_empty() || target.port == 0 {
        return None;
    }
    let mut matches = peers.iter().filter(|peer| peer.did == target.did);
    let peer = matches.next()?;
    if matches.next().is_some() || peer.ip != target.ip || peer.port != target.port {
        return None;
    }
    Some(peer)
}

/// The view rendered inside the floating quick-send window. All durable state
/// lives in [`RootView`]; the view forwards interactions and paints events.
pub struct DropShelfView {
    root: Entity<RootView>,
    _subscription: gpui::Subscription,
}

impl DropShelfView {
    /// Builds the shelf on top of the resident panel's state.
    pub fn new(root: Entity<RootView>, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let subscription = cx.observe(&root, |_, _, cx| cx.notify());
        Self {
            root,
            _subscription: subscription,
        }
    }
}

/// A pill-shaped icon + label button used by the island actions.
fn action_button(
    id: &'static str,
    label: &str,
    accent: bool,
    p: &ui::Palette,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> gpui::AnyElement {
    let label = label.to_owned();
    let button = div()
        .id(id)
        .debug_selector(move || id.into())
        .h(px(32.))
        .px(px(12.))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(16.))
        .cursor_pointer()
        .text_size(px(13.))
        .line_height(px(18.))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .on_click(on_click)
        .child(label);
    if accent {
        button
            .bg(argb(p.accent))
            .text_color(argb(p.on_accent))
            .hover(move |style| style.opacity(0.9))
            .into_any_element()
    } else {
        button
            .bg(argb(p.bg_tertiary))
            .text_color(argb(p.text))
            .hover(move |style| style.bg(argb(p.control_hover)))
            .into_any_element()
    }
}

fn close_button(
    p: &ui::Palette,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> gpui::AnyElement {
    ui::lab::icon_button(
        SharedString::from("shelf-close"),
        "icons/dismiss-regular.svg",
        14.,
        30.,
        p.muted(),
        p,
        on_click,
    )
}

impl Render for DropShelfView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        use ui::lab;
        let p = ui::palette_for_window(window.appearance());
        let root = self.root.read(cx);
        let phase = root.shelf_phase();
        let expanded = root.shelf_expanded();
        let files = root.shelf_files_len();
        let message = root.shelf_message();
        let outcome = root.shelf_outcome();
        let progress = root.shelf_progress();
        let local_sending = root.shelf_local_sending();
        let discovering = root.shelf_discovering();
        let peers = root.shelf_peers();
        let local_peers = root.shelf_local_peers();
        let bottom = root.shelf_is_bottom();

        let total_devices = peers.len() + local_peers.len();
        let (title, subtitle) = match phase {
            ShelfPhase::Idle => (
                "快速传送".to_owned(),
                "拖拽文件到此，或点击选择文件".to_owned(),
            ),
            ShelfPhase::Dragging => (
                "松开以暂存文件".to_owned(),
                if total_devices > 0 {
                    format!("附近有 {total_devices} 台设备")
                } else {
                    "MILocalConnect".to_owned()
                },
            ),
            ShelfPhase::Staged => (
                format!(
                    "{} 个文件{}",
                    files,
                    if expanded {
                        " · 选择设备"
                    } else {
                        "已暂存"
                    }
                ),
                if expanded {
                    "点击设备立即发送".to_owned()
                } else {
                    "选择设备后开始发送".to_owned()
                },
            ),
            ShelfPhase::Sending => {
                let detail = if local_sending {
                    progress.map_or_else(
                        || "正在通过 LocalSend 传送".to_owned(),
                        |(sent, total)| {
                            if total > 0 {
                                format!("{} / {}", format_bytes(sent), format_bytes(total))
                            } else {
                                "正在通过 LocalSend 传送".to_owned()
                            }
                        },
                    )
                } else {
                    message.unwrap_or_else(|| "正在通过小米互传传送".to_owned())
                };
                ("正在传送".to_owned(), detail)
            }
            ShelfPhase::Done => (
                "传输完成".to_owned(),
                match outcome.as_ref() {
                    Some(ShelfOutcome::Done { summary }) => summary.clone(),
                    _ => String::new(),
                },
            ),
            ShelfPhase::Failed => (
                "传输中断".to_owned(),
                match outcome.as_ref() {
                    Some(ShelfOutcome::Failed(error)) => error.clone(),
                    _ => "发送失败".to_owned(),
                },
            ),
        };
        let percent = if phase == ShelfPhase::Sending && local_sending {
            progress.and_then(|(sent, total)| {
                (total > 0).then(|| ((sent as f64 / total as f64).clamp(0.0, 1.0) * 100.0).round())
            })
        } else {
            None
        };

        // Capsule action buttons per state.
        let mut extras: Vec<gpui::AnyElement> = Vec::new();
        match phase {
            ShelfPhase::Idle => {
                let root_pick = self.root.clone();
                extras.push(action_button(
                    "shelf-pick-files",
                    "选择文件",
                    true,
                    &p,
                    move |_, _, app| {
                        root_pick.update(app, |root, cx| root.shelf_pick_files(cx));
                    },
                ));
            }
            ShelfPhase::Staged => {
                let root_toggle = self.root.clone();
                extras.push(action_button(
                    "shelf-choose-toggle",
                    if expanded { "收起" } else { "选择设备" },
                    true,
                    &p,
                    move |_, _, app| {
                        root_toggle.update(app, |root, cx| root.shelf_toggle_choose(cx));
                    },
                ));
            }
            ShelfPhase::Sending => {
                if local_sending {
                    let root_cancel = self.root.clone();
                    extras.push(action_button(
                        "shelf-cancel",
                        "取消",
                        false,
                        &p,
                        move |_, _, app| {
                            root_cancel.update(app, |root, cx| root.shelf_cancel(cx));
                        },
                    ));
                }
                if let Some(pct) = percent {
                    extras.push(
                        div()
                            .flex_shrink_0()
                            .text_size(px(13.))
                            .line_height(px(18.))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(argb(p.accent_text))
                            .child(format!("{pct:.0}%"))
                            .into_any_element(),
                    );
                }
            }
            ShelfPhase::Done => {
                let root_open = self.root.clone();
                extras.push(action_button(
                    "shelf-open-folder",
                    "打开文件夹",
                    false,
                    &p,
                    move |_, _, app| {
                        root_open.update(app, |root, _cx| root.shelf_open_destination());
                    },
                ));
            }
            ShelfPhase::Failed => {
                let root_retry = self.root.clone();
                extras.push(action_button(
                    "shelf-retry",
                    "重试",
                    true,
                    &p,
                    move |_, _, app| {
                        root_retry.update(app, |root, cx| root.shelf_retry(cx));
                    },
                ));
            }
            ShelfPhase::Dragging => {}
        }
        let root_close = self.root.clone();
        let close = close_button(&p, move |_, _, app| {
            root_close.update(app, |root, cx| root.shelf_close(cx));
        });

        let circular_tile = div()
            .w(px(42.))
            .h(px(42.))
            .flex_shrink_0()
            .rounded_full()
            .bg(argb(if phase == ShelfPhase::Failed {
                p.critical
            } else if matches!(phase, ShelfPhase::Done) {
                p.success
            } else {
                p.accent
            }))
            .flex()
            .items_center()
            .justify_center()
            .child(lab::named_icon(
                if matches!(phase, ShelfPhase::Failed) {
                    "device"
                } else {
                    "send"
                },
                20.,
                p.on_accent,
            ));

        let mut capsule_children: Vec<gpui::AnyElement> = vec![
            circular_tile.into_any_element(),
            div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .flex_col()
                .gap(px(1.))
                .child(
                    div()
                        .text_size(px(14.))
                        .line_height(px(20.))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(argb(p.text))
                        .text_ellipsis()
                        .child(title),
                )
                .child(
                    div()
                        .text_size(px(12.))
                        .line_height(px(16.))
                        .text_color(argb(if phase == ShelfPhase::Failed {
                            p.critical
                        } else {
                            p.muted()
                        }))
                        .text_ellipsis()
                        .child(subtitle),
                )
                .into_any_element(),
        ];
        capsule_children.extend(extras);
        capsule_children.push(close);

        let progress_row: Option<gpui::AnyElement> = percent.map(|pct| {
            #[allow(clippy::cast_possible_truncation)]
            let fraction = (pct / 100.0).clamp(0.0, 1.0) as f32;
            div()
                .w_full()
                .pt(px(8.))
                .child(
                    div()
                        .w_full()
                        .h(px(4.))
                        .rounded(px(2.))
                        .bg(argb(p.bg_tertiary))
                        .overflow_hidden()
                        .child(
                            div()
                                .h_full()
                                .w(gpui::relative(fraction))
                                .rounded(px(2.))
                                .bg(argb(p.accent)),
                        ),
                )
                .into_any_element()
        });

        let capsule = div()
            .id("shelf-capsule")
            .debug_selector(|| "shelf-capsule".into())
            .w_full()
            .h(px(SHELF_H))
            .flex_shrink_0()
            .px(px(CAPSULE_PAD_X))
            .flex()
            .flex_col()
            .justify_center()
            .rounded(px(28.))
            .bg(argb(p.card_fill()))
            .border_1()
            .border_color(argb(
                if phase == ShelfPhase::Dragging || phase == ShelfPhase::Failed {
                    p.accent
                } else {
                    p.design_stroke()
                },
            ))
            .shadow(vec![lab::soft_shadow(0.22, 22., 8.)])
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(10.))
                    .children(capsule_children),
            )
            .children(progress_row);

        // Expanded device picker: sits above the capsule for bottom anchors
        // and below it for top anchors, so it always grows toward the screen.
        let picker = if expanded && phase == ShelfPhase::Staged {
            let title_row = div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .px(px(16.))
                .pt(px(12.))
                .child(
                    div()
                        .text_size(px(15.))
                        .line_height(px(22.))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(argb(p.text))
                        .child("选择设备"),
                )
                .child(lab::hint(&format!("{total_devices} 台可发送"), &p));
            let mut rows: Vec<gpui::AnyElement> = Vec::new();
            let mut index = 0_usize;
            for peer in &peers {
                let target = ShelfTarget::from_peer(peer);
                let button_target = target.clone();
                let root_send = self.root.clone();
                let row_selector = format!("shelf-peer-{index}");
                let send_selector = SharedString::from(format!("shelf-send-{index}"));
                rows.push(
                    div()
                        .w_full()
                        .debug_selector(move || row_selector.clone())
                        .px(px(16.))
                        .child(
                            div()
                                .w_full()
                                .min_h(px(ROW_H))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(10.))
                                .border_t_1()
                                .border_color(argb(p.design_stroke()))
                                .child(lab::device_tile(
                                    ui::DeviceIcon::xiaomi(peer.device_type),
                                    38.,
                                    true,
                                    &p,
                                ))
                                .child(lab::text_block(
                                    &peer.name,
                                    &format!("小米互传 · {}:{}", peer.ip, peer.port),
                                    &p,
                                ))
                                .child(ui::button(
                                    send_selector,
                                    "发送",
                                    ui::ButtonVariant::Accent,
                                    &p,
                                    cx.listener(move |_, _, _, cx| {
                                        let target = button_target.clone();
                                        root_send.update(cx, |root, cx| {
                                            root.shelf_send_to_xiaomi(target, cx);
                                        });
                                    }),
                                )),
                        )
                        .into_any_element(),
                );
                index += 1;
            }
            for peer in &local_peers {
                let send_peer = peer.clone();
                let root_send = self.root.clone();
                let row_selector = format!("shelf-peer-{index}");
                let send_selector = SharedString::from(format!("shelf-send-{index}"));
                rows.push(
                    div()
                        .w_full()
                        .debug_selector(move || row_selector.clone())
                        .px(px(16.))
                        .child(
                            div()
                                .w_full()
                                .min_h(px(ROW_H))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(10.))
                                .border_t_1()
                                .border_color(argb(p.design_stroke()))
                                .child(lab::device_tile(
                                    ui::DeviceIcon::localsend(&peer.device.info.device_type),
                                    38.,
                                    true,
                                    &p,
                                ))
                                .child(lab::text_block(
                                    peer.name(),
                                    &format!("{} · {}", peer.protocol_label(), peer.address()),
                                    &p,
                                ))
                                .child(ui::button(
                                    send_selector,
                                    "发送",
                                    ui::ButtonVariant::Accent,
                                    &p,
                                    cx.listener(move |_, _, _, cx| {
                                        let peer = send_peer.clone();
                                        root_send.update(cx, |root, cx| {
                                            root.shelf_send_to_local(peer, cx);
                                        });
                                    }),
                                )),
                        )
                        .into_any_element(),
                );
                index += 1;
            }
            if rows.is_empty() {
                let empty = if discovering {
                    "正在查找附近设备…"
                } else {
                    "附近未发现可发送设备；请确认接收服务已启动并打开小米互传"
                };
                rows.push(
                    div()
                        .w_full()
                        .px(px(16.))
                        .py(px(16.))
                        .child(lab::hint(empty, &p))
                        .into_any_element(),
                );
            }
            let footer = div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .px(px(16.))
                .py(px(10.))
                .child(
                    div()
                        .text_size(px(13.))
                        .line_height(px(18.))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(argb(p.text))
                        .child(format!("{files} 个文件")),
                )
                .child(lab::hint("仅发送文件，不投屏、不同步剪贴板", &p));
            let list_viewport = div()
                .id("shelf-peer-list")
                .w_full()
                .flex_1()
                .min_h(px(0.))
                .max_h(px(ROW_H * MAX_ROWS as f32))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .children(rows);
            div()
                .id("shelf-picker")
                .debug_selector(|| "shelf-picker".into())
                .w_full()
                .flex_1()
                .min_h(px(0.))
                .flex()
                .flex_col()
                .rounded(px(22.))
                .bg(argb(p.card_fill()))
                .border_1()
                .border_color(argb(p.design_stroke()))
                .shadow(vec![lab::soft_shadow(0.18, 18., 6.)])
                .overflow_hidden()
                .child(title_row)
                .child(list_viewport)
                .child(footer)
                .into_any_element()
        } else {
            div().into_any_element()
        };

        let root_over = self.root.clone();
        let root_exit = self.root.clone();
        let root_drop = self.root.clone();
        let content = if bottom {
            vec![picker, capsule.into_any_element()]
        } else {
            vec![capsule.into_any_element(), picker]
        };
        div()
            .id("shelf-root")
            .debug_selector(|| "shelf-root".into())
            .size_full()
            .flex()
            .flex_col()
            .justify_end()
            .gap(px(10.))
            .on_drag_move(cx.listener(
                move |_, event: &gpui::DragMoveEvent<gpui::ExternalPaths>, _window, cx| {
                    let over = event.bounds.contains(&event.event.position);
                    root_over.update(cx, |root, cx| root.set_shelf_drag_over(over, cx));
                },
            ))
            .on_file_drop_exit(
                cx.listener(move |_, _event: &gpui::FileDropEvent, _window, cx| {
                    root_exit.update(cx, |root, cx| root.set_shelf_drag_over(false, cx));
                }),
            )
            .on_drop(
                cx.listener(move |_, paths: &gpui::ExternalPaths, _window, cx| {
                    let paths = paths.paths().to_vec();
                    root_drop.update(cx, |root, cx| root.shelf_receive_drop_paths(paths, cx));
                }),
            )
            .children(content)
    }
}

fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    #[allow(clippy::cast_precision_loss)]
    let value = bytes as f64;
    if value >= GB {
        format!("{:.2} GB", value / GB)
    } else if value >= MB {
        format!("{:.1} MB", value / MB)
    } else if value >= KB {
        format!("{:.1} KB", value / KB)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(did: &str, ip: &str, port: u16) -> Discovered {
        Discovered {
            did: did.into(),
            name: "test".into(),
            ip: ip.into(),
            port,
            same_account: false,
            device_type: None,
            source: mc_core::peers::PeerSource::Manual,
        }
    }

    #[test]
    fn target_requires_unique_unchanged_identity_and_endpoint() {
        let original = peer("did", "192.0.2.1", 1234);
        let target = ShelfTarget::from_peer(&original);
        assert!(resolve_target(std::slice::from_ref(&original), &target).is_some());
        assert!(resolve_target(&[], &target).is_none());
        assert!(resolve_target(&[peer("did", "192.0.2.2", 1234)], &target).is_none());
        assert!(resolve_target(&[peer("did", "192.0.2.1", 1235)], &target).is_none());
        assert!(resolve_target(&[original.clone(), original], &target).is_none());
        assert!(
            resolve_target(
                &[peer("", "192.0.2.1", 1234)],
                &ShelfTarget {
                    did: String::new(),
                    ip: "192.0.2.1".into(),
                    port: 1234
                }
            )
            .is_none()
        );
    }

    #[test]
    fn shelf_phase_follows_drag_stage_send_and_terminal_outcomes() {
        let done = ShelfOutcome::Done {
            summary: "ok".to_owned(),
        };
        let failed = ShelfOutcome::Failed("offline".to_owned());
        assert_eq!(shelf_phase(0, false, false, None), ShelfPhase::Idle);
        assert_eq!(shelf_phase(0, true, false, None), ShelfPhase::Dragging);
        assert_eq!(shelf_phase(2, false, false, None), ShelfPhase::Staged);
        assert_eq!(
            shelf_phase(2, false, true, Some(&failed)),
            ShelfPhase::Sending,
            "an in-flight request always paints as sending"
        );
        assert_eq!(shelf_phase(2, false, false, Some(&done)), ShelfPhase::Done);
        assert_eq!(
            shelf_phase(2, false, false, Some(&failed)),
            ShelfPhase::Failed
        );
    }

    #[test]
    fn capsule_and_expanded_picker_sizes_are_bounded() {
        assert_eq!(shelf_window_size(false, 0), (SHELF_W, SHELF_H));
        let (w, h) = shelf_window_size(true, 2);
        assert_eq!(w, SHELF_W);
        assert!(h > SHELF_H);
        assert_eq!(shelf_window_size(true, 1), shelf_window_size(true, 0));
        assert_eq!(
            shelf_window_size(true, MAX_ROWS),
            shelf_window_size(true, MAX_ROWS + 10)
        );
    }
}
