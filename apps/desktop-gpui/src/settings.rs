//! Persisted user preferences for the desktop shell.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Primary mirror placement and playback preferences in logical coordinates.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub(crate) struct MirrorLayout {
    /// Last visible, non-maximised normal window (x, y, width, height).
    pub bounds: Option<[f32; 4]>,
    /// Whether the user collapsed the side rail.
    pub rail_hidden: bool,
    /// User-adjusted main window gain. Standalone applications retain their own levels.
    pub last_volume: Option<f32>,
}

impl MirrorLayout {
    pub(crate) fn starting_volume(&self, default: f32) -> f32 {
        self.last_volume
            .filter(|v| v.is_finite())
            .unwrap_or(default)
            .clamp(0., 1.)
    }

    pub(crate) fn opening_bounds(self, cx: &gpui::App) -> gpui::Bounds<gpui::Pixels> {
        let screens = cx.displays();
        let target = self
            .bounds
            .and_then(|[x, y, w, h]| {
                let centre = gpui::point(gpui::px(x + w / 2.), gpui::px(y + h / 2.));
                screens
                    .iter()
                    .find(|display| display.bounds().contains(&centre))
                    .cloned()
            })
            .or_else(|| cx.primary_display());
        let visible = target
            .map(|display| display.visible_bounds())
            .unwrap_or_else(|| {
                gpui::Bounds::new(
                    gpui::point(gpui::px(0.), gpui::px(0.)),
                    gpui::size(gpui::px(1280.), gpui::px(1024.)),
                )
            });
        self.fit(visible)
    }

    fn fit(self, visible: gpui::Bounds<gpui::Pixels>) -> gpui::Bounds<gpui::Pixels> {
        use gpui::{Bounds, point, px, size};
        let left = f32::from(visible.left()) + 8.;
        let top = f32::from(visible.top()) + 8.;
        let max_w = (f32::from(visible.size.width) - 16.).max(320.);
        let max_h = (f32::from(visible.size.height) - 52.).max(540.);
        let saved = self
            .bounds
            .filter(|r| r.iter().all(|v| v.is_finite()) && r[2] >= 320. && r[3] >= 540.);
        let [x, y, w, h] = saved.unwrap_or([
            left + (max_w - 468.) / 2.,
            top + (max_h - 950.) / 2.,
            468.,
            950.,
        ]);
        let w = w.min(max_w);
        let h = h.min(max_h);
        Bounds::new(
            point(
                px(x.clamp(left, left + (max_w - w))),
                px(y.clamp(top, top + (max_h - h))),
            ),
            size(px(w), px(h)),
        )
    }
}

/// Where the manual quick-send shelf is anchored on the active monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DropShelfPosition {
    /// Left edge, top of the work area.
    TopLeft,
    /// Horizontally centred at the top of the work area.
    TopCenter,
    /// Right edge, top of the work area.
    TopRight,
    /// Left edge, above the bottom work-area edge (plus lift offset).
    BottomLeft,
    /// Right edge, above the bottom work-area edge (plus lift offset).
    #[default]
    BottomRight,
}

/// Effective placement of the quick-send island.
///
/// Older settings only knew a handful of fixed anchors. A position saved from
/// Settings is expressed as a fraction of the primary work area so the island
/// stays at the same relative spot when the monitor's resolution or DPI
/// changes. Fixed presets remain the fallback for legacy settings files.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DropShelfPlacement {
    /// Legacy edge/corner anchor with its bottom lift offset.
    Preset {
        /// Selected edge/corner.
        position: DropShelfPosition,
        /// Bottom lift in DIPs.
        offset: u16,
    },
    /// Top-left of the shelf window, normalized within the work area.
    Normalized {
        /// Horizontal fraction in `0.0..=1.0`.
        x: f32,
        /// Vertical fraction in `0.0..=1.0`.
        y: f32,
    },
}

impl DropShelfPlacement {
    /// Whether the island opens its device picker upward.
    #[must_use]
    pub fn is_bottom(self) -> bool {
        match self {
            Self::Preset { position, .. } => position.is_bottom(),
            Self::Normalized { y, .. } => y >= 0.5,
        }
    }
}

impl DropShelfPosition {
    /// All choices in Settings navigation order.
    pub const ALL: [Self; 5] = [
        Self::TopLeft,
        Self::TopCenter,
        Self::TopRight,
        Self::BottomLeft,
        Self::BottomRight,
    ];

    /// Human-readable label in Settings.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::TopLeft => "左上",
            Self::TopCenter => "正上",
            Self::TopRight => "右上",
            Self::BottomLeft => "左下",
            Self::BottomRight => "右下",
        }
    }

    /// Stable selector suffix used by UI tests.
    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::TopLeft => "top-left",
            Self::TopCenter => "top-center",
            Self::TopRight => "top-right",
            Self::BottomLeft => "bottom-left",
            Self::BottomRight => "bottom-right",
        }
    }

    /// Whether the anchor sits at the bottom edge (so the lift offset applies).
    #[must_use]
    pub const fn is_bottom(self) -> bool {
        matches!(self, Self::BottomLeft | Self::BottomRight)
    }

    /// Whether the anchor sits at the right edge.
    #[must_use]
    pub const fn is_right(self) -> bool {
        matches!(self, Self::TopRight | Self::BottomRight)
    }
}

/// Minimum allowed bottom lift offset in DIPs.
pub const MIN_DROP_SHELF_OFFSET: u16 = 0;
/// Default LocalSend TCP port (multicast discovery always uses 53317).
pub const DEFAULT_LOCALSEND_PORT: u16 = 53317;
/// Maximum number of persisted transfer history entries.
pub const MAX_HISTORY: usize = 80;

/// A device pinned by the user: sorted first in the radar and used by the
/// LocalSend "only auto-save favorites" policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FavoriteDevice {
    /// Stable identity: LocalSend fingerprint, `ip:<ip>:<port>` fallback, or
    /// the Xiaomi device id for phones.
    pub id: String,
    /// `localsend` or `xiaomi`.
    pub protocol: String,
    /// Display name captured when favorited.
    pub alias: String,
    /// Last known IPv4 address.
    pub ip: String,
    /// Last known service port.
    pub port: u16,
    /// Unix milliseconds when the device was favorited.
    pub added_ms: i64,
}

impl Default for FavoriteDevice {
    fn default() -> Self {
        Self {
            id: String::new(),
            protocol: "localsend".to_owned(),
            alias: String::new(),
            ip: String::new(),
            port: DEFAULT_LOCALSEND_PORT,
            added_ms: 0,
        }
    }
}

/// One persisted transfer history row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HistoryEntry {
    /// `inbound` or `outbound`.
    pub direction: String,
    /// File name shown in the list.
    pub name: String,
    /// Size in bytes.
    pub size: u64,
    /// Peer caption, e.g. `Pixel · LocalSend`.
    pub peer: String,
    /// Local path of the received file or the first sent file.
    pub path: Option<String>,
    /// Unix milliseconds of completion.
    pub at_ms: i64,
}

impl Default for HistoryEntry {
    fn default() -> Self {
        Self {
            direction: "inbound".to_owned(),
            name: String::new(),
            size: 0,
            peer: String::new(),
            path: None,
            at_ms: 0,
        }
    }
}

/// Current Unix time in milliseconds.
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| i64::try_from(duration.as_millis()).unwrap_or(i64::MAX))
}
/// Maximum allowed bottom lift offset in DIPs.
pub const MAX_DROP_SHELF_OFFSET: u16 = 400;
/// Default bottom lift offset in DIPs.
pub const fn default_drop_shelf_offset() -> u16 {
    12
}

/// Minimum tray flyout height in DIPs (header, radar and footer stay usable).
pub const MIN_TRAY_PANEL_HEIGHT: u16 = 320;
/// Maximum tray flyout height in DIPs.
pub const MAX_TRAY_PANEL_HEIGHT: u16 = 1200;
/// Default tray flyout height in DIPs.
pub const fn default_tray_panel_height() -> u16 {
    700
}

/// User preferences stored as JSON under the roaming app-data directory.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Schema revision of this file. Files written before the audible-by-default
    /// mirror change have no revision (0) and are migrated once by [`Self::load`].
    #[serde(default)]
    pub settings_revision: u32,
    /// Name advertised over mDNS and shown in Xiaomi Share.
    pub device_name: String,
    /// Selected Lyra computer `device_type` advertised to Xiaomi phones
    /// (`21` OtherPc by default on Windows; `13..=17` Mac models).
    #[serde(default = "default_device_type")]
    pub device_type: u8,
    /// Whether the cross-device clipboard channel is served.
    pub clipboard: bool,
    /// Whether the LocalSend v2 service (HTTPS receiver + multicast discovery) is enabled.
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub localsend: bool,
    /// Whether the receiver starts with the shell.
    pub autostart_service: bool,
    /// Whether Windows launches the shell at login (mirrors the HKCU Run
    /// value; the registry is the truth, this is what the toggle shows).
    pub launch_at_login: bool,
    /// Directory received files are published to; `None` uses the default
    /// `%USERPROFILE%\Downloads\MiConnect`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbox_dir: Option<String>,
    /// UDP port the receiver binds.
    ///
    /// Fixed rather than ephemeral: the phone remembers the port it discovered
    /// and keeps dialling it, so a restart that moved to a new port broke
    /// sharing until the phone forgot the device. 0 means "pick one".
    #[serde(default = "default_listen_port")]
    pub listen_port: u16,
    /// Whether lock-screen phone notifications are forwarded to Windows toasts
    /// (`notifi_trans`, same-account phones only). Off by default: the phone
    /// must approve the subscription on first use.
    pub notification_sync: bool,
    /// Whether all Xiaomi devices on the LAN can discover and send to this PC.
    ///
    /// Defaults to `false` (same-account only): suppresses multicast mDNS
    /// announcements, replies unicast only to verified same-account peer IPs,
    /// and rejects unsolicited connections from non-same-account peers.
    #[serde(default)]
    pub discoverable_by_everyone: bool,
    /// Legacy automatic-drag preference; the manual shelf does not depend on it.
    #[serde(default)]
    pub drop_shelf_enabled: bool,
    /// Anchor corner/edge of the quick-send shelf within the monitor work area.
    #[serde(default)]
    pub drop_shelf_position: DropShelfPosition,
    /// Extra lift from the bottom work-area edge in DIPs for bottom anchors.
    #[serde(default = "default_drop_shelf_offset")]
    pub drop_shelf_offset: u16,
    /// Horizontal fraction of the work area saved from Settings. Both
    /// coordinates must be present to override the legacy preset below.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drop_shelf_x: Option<f32>,
    /// Vertical fraction of the work area saved from Settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drop_shelf_y: Option<f32>,
    /// Whether clicking outside the main panel dismisses it like a Win11
    /// flyout. Disable this to keep the panel open while working in other apps.
    #[serde(default = "default_true")]
    pub hide_panel_on_blur: bool,
    /// Expanded sidebar width in device-independent pixels, clamped to 64–320.
    #[serde(default = "default_sidebar_width")]
    pub sidebar_width: u16,
    /// Whether the sidebar is displayed in its compact form.
    #[serde(default)]
    pub sidebar_collapsed: bool,
    /// User-chosen tray flyout height in DIPs, clamped to 320–1200.
    #[serde(default = "default_tray_panel_height")]
    pub tray_panel_height: u16,
    /// Preferred phone short DID pinned by the user, sorted first and used by
    /// the quick-send shelf and clipboard auto-connect.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_did: Option<String>,
    /// Whether the Xiaomi account certificate bundle is used (turning this off
    /// switches back to anonymous `00 40 0e` discovery).
    #[serde(default = "default_true")]
    pub use_account: bool,
    /// Preferred standalone app display scale (`native` / `tablet` / `compact` / `high_res`).
    #[serde(default = "default_app_display_scale")]
    pub app_display_scale: String,
    /// Default local audio playback volume for mirror windows (`0.0` muted .. `1.0`).
    #[serde(default = "default_mirror_volume")]
    pub mirror_default_volume: f32,
    /// Last normal mirror layout, saved separately from the media session.
    pub(crate) mirror_layout: MirrorLayout,
    /// User-selectable mouse-wheel travel in phone pixels per host scroll line.
    #[serde(default = "default_mirror_wheel_pixels_per_line")]
    pub mirror_wheel_pixels_per_line: u32,
    /// Whether Windows Hello biometric unlock is advertised to the phone.
    #[serde(default = "default_true")]
    pub windows_hello_unlock: bool,
    /// Notification presentation mode (`custom` / `system` / `off`).
    /// Kept in sync with [`Self::notification_prefs`] for backwards compatibility.
    #[serde(default)]
    pub notification_style: mc_core::file_notification::NotificationStyle,
    /// Full custom notification preferences (style, sound, duration, per-event toggles).
    #[serde(default)]
    pub notification_prefs: mc_core::notification_center::NotificationPreferences,
    /// Unix timestamp (seconds) of the last automatic GitHub release check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_update_check_unix: Option<u64>,
    /// LocalSend alias; empty falls back to `device_name`.
    #[serde(default)]
    pub localsend_alias: String,
    /// LocalSend device model advertised to peers.
    #[serde(default = "default_localsend_model")]
    pub localsend_device_model: String,
    /// LocalSend device type: `mobile`, `desktop`, `web` or `headless`.
    #[serde(default = "default_localsend_type")]
    pub localsend_device_type: String,
    /// LocalSend TCP port (0 picks an ephemeral port; multicast stays on 53317).
    #[serde(default = "default_localsend_port")]
    pub localsend_port: u16,
    /// Advertise HTTPS to LocalSend peers (off = plain HTTP).
    #[serde(default = "default_true")]
    pub localsend_encrypt: bool,
    /// Whether incoming requests require the PIN below.
    #[serde(default)]
    pub localsend_pin_enabled: bool,
    /// 4-8 digit receive PIN.
    #[serde(default)]
    pub localsend_pin: String,
    /// Quick Save: automatically accept incoming requests.
    #[serde(default)]
    pub localsend_auto_save: bool,
    /// With Quick Save on, only auto-accept favorited senders.
    #[serde(default)]
    pub localsend_auto_save_favorites_only: bool,
    /// Automatically dismiss the receive prompt when a transfer ends.
    #[serde(default)]
    pub localsend_auto_finish: bool,
    /// Verify SHA-256 checksums of incoming files when provided.
    #[serde(default = "default_true")]
    pub localsend_verify_checksums: bool,
    /// Persist transfer history rows.
    #[serde(default = "default_true")]
    pub localsend_save_history: bool,
    /// Send SHA-256 checksums for outgoing files.
    #[serde(default)]
    pub localsend_create_checksums: bool,
    /// Favorited devices (LocalSend and Xiaomi).
    #[serde(default)]
    pub favorites: Vec<FavoriteDevice>,
    /// Persisted transfer history, newest first.
    #[serde(default)]
    pub transfer_history: Vec<HistoryEntry>,
}

const fn default_true() -> bool {
    true
}

const fn default_device_type() -> u8 {
    mc_proto::platform::default_lyra_device_type()
}

const fn default_sidebar_width() -> u16 {
    228
}

const fn default_localsend_port() -> u16 {
    DEFAULT_LOCALSEND_PORT
}

fn default_localsend_model() -> String {
    "Windows".to_owned()
}

fn default_localsend_type() -> String {
    "desktop".to_owned()
}

const fn is_true(value: &bool) -> bool {
    *value
}

const fn default_mirror_volume() -> f32 {
    DEFAULT_MIRROR_VOLUME
}

const fn default_mirror_wheel_pixels_per_line() -> u32 {
    mc_mirror::input::DEFAULT_WHEEL_SWIPE_PIXELS_PER_LINE
}

/// Current settings schema revision.
pub const SETTINGS_REVISION: u32 = 2;
/// Default local mirror volume: audible at full volume instead of the old mute.
pub const DEFAULT_MIRROR_VOLUME: f32 = 1.0;
/// Upper bound for the percent value accepted by the mirror-volume input.
pub const MAX_MIRROR_VOLUME: f32 = 1.0;

/// Rounds a `0.0..=1.0` local mirror volume to the percentage shown in Settings.
#[must_use]
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
pub fn mirror_volume_percent(volume: f32) -> u32 {
    (volume.clamp(0.0, MAX_MIRROR_VOLUME) * 100.0).round() as u32
}

fn default_app_display_scale() -> String {
    mc_core::mirror::AppDisplayScale::default()
        .as_str()
        .to_owned()
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            settings_revision: SETTINGS_REVISION,
            device_name: mc_daemon::platform::host_name()
                .unwrap_or_else(|| "MILocalConnect-Windows".to_owned()),
            device_type: default_device_type(),
            clipboard: true,
            localsend: true,
            autostart_service: true,
            launch_at_login: false,
            inbox_dir: None,
            listen_port: default_listen_port(),
            notification_sync: false,
            discoverable_by_everyone: false,
            drop_shelf_enabled: false,
            drop_shelf_position: DropShelfPosition::default(),
            drop_shelf_offset: default_drop_shelf_offset(),
            drop_shelf_x: None,
            drop_shelf_y: None,
            hide_panel_on_blur: true,
            sidebar_width: default_sidebar_width(),
            sidebar_collapsed: false,
            tray_panel_height: default_tray_panel_height(),
            pinned_did: None,
            use_account: true,
            app_display_scale: default_app_display_scale(),
            mirror_default_volume: DEFAULT_MIRROR_VOLUME,
            mirror_layout: MirrorLayout::default(),
            mirror_wheel_pixels_per_line: mc_mirror::input::DEFAULT_WHEEL_SWIPE_PIXELS_PER_LINE,
            windows_hello_unlock: true,
            notification_style: mc_core::file_notification::NotificationStyle::Custom,
            notification_prefs: mc_core::notification_center::NotificationPreferences::default(),
            last_update_check_unix: None,
            localsend_alias: String::new(),
            localsend_device_model: default_localsend_model(),
            localsend_device_type: default_localsend_type(),
            localsend_port: DEFAULT_LOCALSEND_PORT,
            localsend_encrypt: true,
            localsend_pin_enabled: false,
            localsend_pin: String::new(),
            localsend_auto_save: false,
            localsend_auto_save_favorites_only: false,
            localsend_auto_finish: false,
            localsend_verify_checksums: true,
            localsend_save_history: true,
            localsend_create_checksums: false,
            favorites: Vec::new(),
            transfer_history: Vec::new(),
        }
    }
}

impl Settings {
    /// Path of the settings file under the roaming app-data directory.
    #[must_use]
    pub fn path() -> PathBuf {
        let base = std::env::var_os("APPDATA").map_or_else(|| PathBuf::from("."), PathBuf::from);
        base.join("MILocalConnect").join("settings.json")
    }

    /// Loads the settings, falling back to defaults on any error.
    #[must_use]
    pub fn load() -> Self {
        let raw = std::fs::read_to_string(Self::path()).ok();
        let has_notif_prefs = raw
            .as_deref()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
            .and_then(|value| value.get("notification_prefs").cloned())
            .is_some();
        let mut settings: Self = raw
            .as_deref()
            .and_then(|text| serde_json::from_str(text).ok())
            .unwrap_or_default();
        if !has_notif_prefs {
            // Keep the previous single-style choice when upgrading.
            settings.notification_prefs.style = settings.notification_style;
        } else {
            settings.notification_style = settings.notification_prefs.style;
        }
        settings.notification_prefs.duration_secs =
            settings.notification_prefs.effective_duration_secs();
        let needs_migration = settings.settings_revision < SETTINGS_REVISION;
        settings.migrate();
        if needs_migration {
            // Persist the revision as well as the new volume so later explicit
            // mute choices at 0% are not mistaken for the old silent default.
            settings.save();
        }
        settings.device_type = mc_proto::platform::set_lyra_device_type(settings.device_type);
        settings
    }

    /// Writes the settings back to disk, ignoring failures.
    pub fn save(&self) {
        let mut persisted = self.clone();
        persisted.notification_style = persisted.notification_prefs.style;
        persisted.notification_prefs.duration_secs =
            persisted.notification_prefs.effective_duration_secs();
        let path = Self::path();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(text) = serde_json::to_string_pretty(&persisted) {
            let _ = std::fs::write(path, text);
        }
    }

    /// Default directory received files are published to.
    #[must_use]
    pub fn default_inbox_dir() -> PathBuf {
        std::env::var_os("USERPROFILE")
            .map_or_else(std::env::temp_dir, PathBuf::from)
            .join("Downloads")
            .join("MiConnect")
    }

    /// Effective inbox: the user's choice when set, otherwise the default.
    #[must_use]
    pub fn inbox_dir(&self) -> PathBuf {
        self.inbox_dir
            .as_ref()
            .map_or_else(Self::default_inbox_dir, PathBuf::from)
    }

    /// Effective LocalSend alias: explicit alias or the shared device name.
    #[must_use]
    pub fn localsend_device_name(&self) -> String {
        let alias = self.localsend_alias.trim();
        if alias.is_empty() {
            self.device_name.clone()
        } else {
            alias.to_owned()
        }
    }

    /// Effective receive PIN (`None` unless enabled with 4-8 ASCII digits).
    #[must_use]
    pub fn localsend_pin(&self) -> Option<String> {
        let pin = self.localsend_pin.trim();
        (self.localsend_pin_enabled
            && (4..=8).contains(&pin.len())
            && pin.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| pin.to_owned())
    }

    /// Whether `id` is favorited.
    #[must_use]
    pub fn is_favorite(&self, id: &str) -> bool {
        self.favorites.iter().any(|favorite| favorite.id == id)
    }

    /// Adds or removes a favorite; returns whether it is now favorited.
    pub fn toggle_favorite(&mut self, favorite: FavoriteDevice) -> bool {
        if let Some(index) = self
            .favorites
            .iter()
            .position(|existing| existing.id == favorite.id)
        {
            self.favorites.remove(index);
            false
        } else {
            self.favorites.push(favorite);
            true
        }
    }

    /// Appends a transfer history row, honoring `localsend_save_history`.
    pub fn record_history(&mut self, entry: HistoryEntry) {
        if !self.localsend_save_history {
            return;
        }
        self.transfer_history.insert(0, entry);
        self.transfer_history.truncate(MAX_HISTORY);
    }

    /// Effective mouse-wheel travel per line, clamped to the Settings range.
    #[must_use]
    pub fn effective_mirror_wheel_pixels_per_line(&self) -> u32 {
        self.mirror_wheel_pixels_per_line.clamp(
            mc_mirror::input::MIN_WHEEL_SWIPE_PIXELS_PER_LINE,
            mc_mirror::input::MAX_WHEEL_SWIPE_PIXELS_PER_LINE,
        )
    }

    /// Mirror volume clamped to `0.0..=1.0`.
    #[must_use]
    pub fn effective_mirror_volume(&self) -> f32 {
        self.mirror_default_volume.clamp(0.0, 1.0)
    }

    /// Validated phone-visible computer identity.
    #[must_use]
    pub fn effective_device_type(&self) -> u8 {
        mc_proto::platform::normalize_lyra_device_type(self.device_type)
    }

    /// Expanded sidebar width constrained to the supported layout range.
    #[must_use]
    pub fn effective_sidebar_width(&self) -> u16 {
        self.sidebar_width.clamp(64, 320)
    }

    /// Bottom lift offset constrained to the supported range.
    #[must_use]
    pub fn effective_drop_shelf_offset(&self) -> u16 {
        self.drop_shelf_offset
            .clamp(MIN_DROP_SHELF_OFFSET, MAX_DROP_SHELF_OFFSET)
    }

    /// Effective island placement: a position saved from Settings wins over
    /// the legacy preset. Missing or non-finite coordinates fall back cleanly.
    #[must_use]
    pub fn drop_shelf_placement(&self) -> DropShelfPlacement {
        match (self.drop_shelf_x, self.drop_shelf_y) {
            (Some(x), Some(y)) if x.is_finite() && y.is_finite() => {
                DropShelfPlacement::Normalized {
                    x: x.clamp(0.0, 1.0),
                    y: y.clamp(0.0, 1.0),
                }
            }
            _ => DropShelfPlacement::Preset {
                position: self.drop_shelf_position,
                offset: self.effective_drop_shelf_offset(),
            },
        }
    }

    /// Remembers a dragged island position as fractions of its work area.
    pub fn set_drop_shelf_placement(&mut self, x: f32, y: f32) {
        self.drop_shelf_x = Some(x.clamp(0.0, 1.0));
        self.drop_shelf_y = Some(y.clamp(0.0, 1.0));
    }

    /// Tray flyout height constrained to the supported layout range.
    #[must_use]
    pub fn effective_tray_panel_height(&self) -> u16 {
        self.tray_panel_height
            .clamp(MIN_TRAY_PANEL_HEIGHT, MAX_TRAY_PANEL_HEIGHT)
    }

    /// One-time migration of files written by older versions.
    ///
    /// * Revision 0 persisted a muted `mirror_default_volume: 0.0` default;
    ///   revision 1 adopts the audible default while preserving later explicit
    ///   mutes.
    /// * Revision 1 and older persisted the hardcoded `"MILocalConnect-Windows"`
    ///   device name, making two Windows PCs look identical in nearby-device
    ///   lists; revision 2 replaces that untouched default with the real host
    ///   name while preserving custom names.
    fn migrate(&mut self) {
        if self.settings_revision < 1 && self.mirror_default_volume <= 0.000_1 {
            self.mirror_default_volume = DEFAULT_MIRROR_VOLUME;
        }
        if self.settings_revision < 2 && self.device_name == "MILocalConnect-Windows" {
            self.device_name = mc_daemon::platform::host_name()
                .unwrap_or_else(|| "MILocalConnect-Windows".to_owned());
        }
        if self.settings_revision < SETTINGS_REVISION {
            self.settings_revision = SETTINGS_REVISION;
        }
        self.mirror_default_volume = self.effective_mirror_volume();
        self.sidebar_width = self.effective_sidebar_width();
        self.drop_shelf_offset = self.effective_drop_shelf_offset();
        self.tray_panel_height = self.effective_tray_panel_height();
    }
}

/// Port the receiver binds unless the user overrides it.
///
/// Matches the range Xiaomi's own client uses so the value looks plausible to
/// the peer; the exact number does not matter as long as it is stable.
#[must_use]
pub const fn default_listen_port() -> u16 {
    60562
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sidebar_settings_round_trip_and_legacy_defaults() {
        let legacy: Settings = serde_json::from_str(r#"{"sidebar_width":275}"#).unwrap();
        assert!(!legacy.sidebar_collapsed);
        assert_eq!(legacy.effective_sidebar_width(), 275);
        let missing: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(missing.effective_sidebar_width(), 228);
        let mut settings = legacy;
        settings.sidebar_collapsed = true;
        let json = serde_json::to_string(&settings).unwrap();
        let restored: Settings = serde_json::from_str(&json).unwrap();
        assert!(restored.sidebar_collapsed);
        assert_eq!(restored.effective_sidebar_width(), 275);
        for (input, expected) in [(0, 64), (321, 320)] {
            let mut settings: Settings =
                serde_json::from_str(&format!(r#"{{"sidebar_width":{input}}}"#)).unwrap();
            settings.migrate();
            assert_eq!(settings.sidebar_width, expected);
        }
    }

    #[test]
    fn tray_panel_height_round_trips_defaults_and_clamps() {
        assert_eq!(Settings::default().effective_tray_panel_height(), 700);
        let legacy: Settings = serde_json::from_str(r#"{"device_name":"old"}"#).unwrap();
        assert_eq!(legacy.tray_panel_height, 700);
        assert_eq!(legacy.effective_tray_panel_height(), 700);

        let settings = Settings {
            tray_panel_height: 860,
            ..Default::default()
        };
        let restored: Settings =
            serde_json::from_str(&serde_json::to_string(&settings).unwrap()).unwrap();
        assert_eq!(restored.effective_tray_panel_height(), 860);

        for (input, expected) in [(10, MIN_TRAY_PANEL_HEIGHT), (5000, MAX_TRAY_PANEL_HEIGHT)] {
            let mut settings: Settings =
                serde_json::from_str(&format!(r#"{{"tray_panel_height":{input}}}"#)).unwrap();
            assert_eq!(settings.effective_tray_panel_height(), expected);
            settings.migrate();
            assert_eq!(settings.tray_panel_height, expected);
        }
    }

    #[test]
    fn mirror_volume_defaults_to_full_and_clamps() {
        let mut settings = Settings::default();
        assert_eq!(settings.mirror_default_volume, 1.0);

        settings.mirror_default_volume = 1.5;
        assert_eq!(settings.effective_mirror_volume(), 1.0);
        settings.mirror_default_volume = -0.5;
        assert_eq!(settings.effective_mirror_volume(), 0.0);
    }

    #[test]
    fn legacy_wheel_speed_setting_is_ignored_after_switching_to_raw_scroll() {
        let settings: Settings = serde_json::from_str(
            r#"{"device_name":"old","mirror_wheel_lines":240,"mirror_default_volume":0.7}"#,
        )
        .expect("legacy settings still load");
        assert_eq!(settings.device_name, "old");
        assert_eq!(settings.mirror_default_volume, 0.7);
    }

    #[test]
    fn revision_zero_migrates_the_old_muted_default_to_audible() {
        let mut old: Settings = serde_json::from_str(
            r#"{"device_name":"old","mirror_default_volume":0.0,"mirror_wheel_lines":30}"#,
        )
        .expect("old settings");
        assert_eq!(old.settings_revision, 0);
        old.migrate();
        assert_eq!(old.settings_revision, SETTINGS_REVISION);
        assert_eq!(old.mirror_default_volume, 1.0);
    }

    #[test]
    fn explicit_mute_at_the_current_revision_is_preserved() {
        let mut settings: Settings =
            serde_json::from_str(r#"{"settings_revision":1,"mirror_default_volume":0.0}"#)
                .expect("current settings");
        settings.migrate();
        assert_eq!(settings.mirror_default_volume, 0.0);
        assert_eq!(settings.settings_revision, SETTINGS_REVISION);
    }

    #[test]
    fn hide_panel_on_blur_defaults_on_and_preserves_an_explicit_choice() {
        assert!(Settings::default().hide_panel_on_blur);
        let legacy: Settings = serde_json::from_str(r#"{"device_name":"old"}"#).unwrap();
        assert!(legacy.hide_panel_on_blur);
        let pinned: Settings = serde_json::from_str(r#"{"hide_panel_on_blur":false}"#).unwrap();
        assert!(!pinned.hide_panel_on_blur);
    }

    #[test]
    fn drop_shelf_defaults_off_but_preserves_explicit_preference() {
        assert!(!Settings::default().drop_shelf_enabled);
        let legacy: Settings = serde_json::from_str(r#"{"device_name":"old"}"#).unwrap();
        assert!(!legacy.drop_shelf_enabled);
        let enabled: Settings = serde_json::from_str(r#"{"drop_shelf_enabled":true}"#).unwrap();
        assert!(enabled.drop_shelf_enabled);
    }

    #[test]
    fn drop_shelf_position_and_offset_round_trip_and_clamp() {
        let mut settings = Settings::default();
        assert_eq!(settings.drop_shelf_position, DropShelfPosition::BottomRight);
        assert_eq!(settings.drop_shelf_offset, 12);
        settings.drop_shelf_position = DropShelfPosition::TopCenter;
        settings.drop_shelf_offset = 600;
        let json = serde_json::to_string(&settings).unwrap();
        let mut restored: Settings = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.drop_shelf_position, DropShelfPosition::TopCenter);
        assert_eq!(restored.effective_drop_shelf_offset(), 400);
        restored.migrate();
        assert_eq!(restored.drop_shelf_offset, 400);
        let legacy: Settings =
            serde_json::from_str(r#"{"drop_shelf_position":"top-left"}"#).unwrap();
        assert_eq!(legacy.drop_shelf_position, DropShelfPosition::TopLeft);
        assert_eq!(legacy.drop_shelf_offset, 12);
        assert!(DropShelfPosition::BottomLeft.is_bottom());
        assert!(!DropShelfPosition::TopLeft.is_bottom());
        assert!(DropShelfPosition::TopRight.is_right());
    }

    #[test]
    fn saved_drop_shelf_position_overrides_legacy_preset_and_survives_round_trip() {
        let mut settings = Settings::default();
        assert_eq!(
            settings.drop_shelf_placement(),
            DropShelfPlacement::Preset {
                position: DropShelfPosition::BottomRight,
                offset: 12,
            }
        );
        settings.drop_shelf_position = DropShelfPosition::TopLeft;
        settings.set_drop_shelf_placement(0.25, 0.75);
        assert!(settings.drop_shelf_placement().is_bottom());
        assert_eq!(
            settings.drop_shelf_placement(),
            DropShelfPlacement::Normalized { x: 0.25, y: 0.75 }
        );
        let restored: Settings =
            serde_json::from_str(&serde_json::to_string(&settings).unwrap()).unwrap();
        assert_eq!(
            restored.drop_shelf_placement(),
            DropShelfPlacement::Normalized { x: 0.25, y: 0.75 }
        );
        // One missing coordinate cannot place the island and uses the preset.
        let partial: Settings =
            serde_json::from_str(r#"{"drop_shelf_x":0.4,"drop_shelf_position":"top-right"}"#)
                .unwrap();
        assert_eq!(
            partial.drop_shelf_placement(),
            DropShelfPlacement::Preset {
                position: DropShelfPosition::TopRight,
                offset: 12,
            }
        );
        assert_eq!(
            DropShelfPlacement::Normalized { x: 0.4, y: 0.9 }.is_bottom(),
            true
        );
    }

    #[test]
    fn revision_one_migrates_legacy_default_windows_name_but_preserves_custom_name() {
        let mut legacy: Settings = serde_json::from_str(
            r#"{"settings_revision":1,"device_name":"MILocalConnect-Windows"}"#,
        )
        .unwrap();
        legacy.migrate();
        assert_eq!(legacy.settings_revision, SETTINGS_REVISION);
        if let Some(host) = mc_daemon::platform::host_name() {
            assert_eq!(legacy.device_name, host);
        }

        let mut custom: Settings =
            serde_json::from_str(r#"{"settings_revision":1,"device_name":"Office-PC"}"#).unwrap();
        custom.migrate();
        assert_eq!(custom.settings_revision, SETTINGS_REVISION);
        assert_eq!(custom.device_name, "Office-PC");

        let mut explicit: Settings = serde_json::from_str(
            r#"{"settings_revision":2,"device_name":"MILocalConnect-Windows"}"#,
        )
        .unwrap();
        explicit.migrate();
        assert_eq!(explicit.device_name, "MILocalConnect-Windows");
    }
}
