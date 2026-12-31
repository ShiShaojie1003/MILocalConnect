//! Root panel view: service switches, live log and the in-app QR login.
//!
//! UI pieces come from `crate::ui`; this module holds the state, the
//! in-process service handle and the login flow wiring.

use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gpui::{
    Animation, AnimationExt, AppContext, Context, Entity, InteractiveElement, IntoElement,
    ParentElement, Render, SharedString, StatefulInteractiveElement, Styled, Window, div,
    ease_out_quint, px,
};

use mc_clipboard::pasteboard::{Pasteboard, SystemPasteboard};
use mc_core::clipboard::{
    AccountPrerequisites, AutoConnectConditions, ClipboardRetryEvent, ClipboardRetryState,
    ConnectionAttempt, ConnectionDemand, ServiceLinkState, should_auto_connect,
};
use mc_core::file_notification::{
    FileReceiveNotificationState, NotificationStyle, ReceivedFileItem, TransferDirection,
    TransferProgress,
};
use mc_core::mirror::{AppDisplayScale, AppViewport, initial_app_viewport};
use mc_core::notification_center::{
    ApprovalState, NotificationAction, NotificationCategory, NotificationFilter,
    NotificationHistory, NotificationPreferences, NotificationRecord,
};
use mc_localsend::LocalSendEvent;

use crate::input::{TextInput, TextInputEvent};
use crate::login::{self, LoginEvent, QrMatrix};
use crate::service::{Service, ServiceEvent};
use crate::settings::{MAX_MIRROR_VOLUME, Settings, mirror_volume_percent};
use crate::ui::{self, argb, opaque};

/// GitHub repository shown in the About card.
const REPO_URL: &str = "https://github.com/ShiShaojie1003/MILocalConnect";

/// How often the view folds worker and tray events.
const POLL_INTERVAL: Duration = Duration::from_millis(60);

/// Top edge of the status bar, i.e. the bottom edge of the page.
/// The log tooltip's inset from the panel's left and right edges.
const LOG_MARGIN: f32 = 12.0;
/// Gap between the log tooltip and the status bar.
const LOG_GAP: f32 = 8.0;
const LOG_BOTTOM_INSET: f32 = 36.0;
/// Maximum height of the log tooltip.
const LOG_MAX_H: f32 = 220.0;
/// How many recent log entries the tooltip shows.
const LOG_ROWS: usize = 8;
/// The Win11 flyout motion: fade in while rising 12px from the tray.
const OPEN_ANIMATION: Duration = Duration::from_millis(200);
const OPEN_SLIDE: f32 = 12.0;
/// Dismissal is quicker and travels less.
const CLOSE_ANIMATION: Duration = Duration::from_millis(130);
const CLOSE_SLIDE: f32 = 8.0;
/// Sidebar fold/unfold motion duration.
const SIDEBAR_ANIMATION: Duration = Duration::from_millis(200);
/// Which tab of the main window is showing.
///
/// Mirrors the macOS app's four sections so the two shells present the same
/// information architecture; only the visual language differs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    /// Discovery, sending and the transfer history.
    Share,
    /// Overview dashboard.
    Overview,
    /// Dedicated file-transfer queue.
    Transfers,
    /// Cross-device clipboard.
    Clipboard,
    /// Xiaomi notification forwarding.
    Notifications,
    /// Xiaomi desktop sharing.
    Desktop,
    /// Xiaomi phone camera.
    Camera,
    /// Xiaomi account management (kept as an alias for the Settings sub-page).
    #[allow(dead_code)]
    Account,
    /// Advertised name, inbox directory and behaviour switches.
    Settings,
}

impl Tab {
    /// The tab at a strip index (out of range wraps to Share).
    const fn from_index(index: u8) -> Self {
        match index {
            0 => Self::Overview,
            2 => Self::Transfers,
            3 => Self::Clipboard,
            4 => Self::Notifications,
            5 => Self::Desktop,
            6 => Self::Camera,
            7 => Self::Settings,
            _ => Self::Share,
        }
    }

    /// Index into the tab strip.
    const fn index(self) -> u8 {
        match self {
            Self::Overview => 0,
            Self::Share => 1,
            Self::Transfers => 2,
            Self::Clipboard => 3,
            Self::Notifications => 4,
            Self::Desktop => 5,
            Self::Camera => 6,
            Self::Account | Self::Settings => 7,
        }
    }
}

/// Direction of a completed transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Direction {
    /// The phone sent this to us.
    Inbound,
    /// We sent this to the phone.
    Outbound,
}

/// One row of the transfer history.
#[derive(Debug, Clone)]
struct Transfer {
    direction: Direction,
    name: String,
    size: String,
    /// Peer the files went to, for outbound rows.
    peer: Option<String>,
    /// Full path on disk for inbound files, used to select the exact file in Explorer.
    path: Option<std::path::PathBuf>,
}

/// Direction of one row in the clipboard sync log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClipboardDirection {
    /// A phone sent this text to us.
    Incoming,
    /// We pushed this text to a connected phone.
    Outgoing,
}

/// One row of the clipboard sync log: what moved and its text preview.
#[derive(Debug, Clone)]
struct ClipboardLog {
    direction: ClipboardDirection,
    summary: String,
    detail: String,
    peer_name: Option<String>,
    complete: bool,
    observed_at: Option<std::time::SystemTime>,
}

impl ClipboardLog {
    fn metadata(&self) -> String {
        let time = self
            .observed_at
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or_else(
                || "时间不可用".to_owned(),
                |d| format!("UTC Unix 秒 {}", d.as_secs()),
            );
        format!(
            "{} · {}",
            self.peer_name.as_deref().unwrap_or("设备名称不可用"),
            time
        )
    }
}

/// How many clipboard sync rows are kept, newest first (same as macOS).
const CLIPBOARD_LOG_LIMIT: usize = 30;

/// A nearby phone the user can send to.
type Peer = crate::service::Discovered;

/// A row in the unified radar, retaining protocol identity and capabilities.
#[derive(Debug, Clone)]
enum RadarPeer {
    /// Xiaomi's Lyra/KCP peer.
    Xiaomi(Peer),
    /// LocalSend v2 peer discovered over multicast or manual probe.
    LocalSend(crate::localsend::Peer),
}

impl RadarPeer {
    fn icon(&self) -> ui::DeviceIcon {
        match self {
            Self::Xiaomi(peer) => ui::DeviceIcon::xiaomi(peer.device_type),
            Self::LocalSend(peer) => ui::DeviceIcon::localsend(&peer.device.info.device_type),
        }
    }

    /// Stable selection key; protocol-prefixed so equal names never merge.
    fn id(&self) -> String {
        match self {
            Self::Xiaomi(peer) => format!("mi:{}", peer.did),
            Self::LocalSend(peer) => peer.id(),
        }
    }

    /// Display name advertised by the device.
    fn name(&self) -> &str {
        match self {
            Self::Xiaomi(peer) => &peer.name,
            Self::LocalSend(peer) => peer.name(),
        }
    }

    /// Whether the peer has not been refreshed recently.
    fn offline(&self) -> bool {
        match self {
            Self::Xiaomi(_) => false,
            Self::LocalSend(peer) => peer.offline(),
        }
    }
}

/// Protocol filter of the radar page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RadarFilter {
    /// Both Xiaomi and LocalSend devices.
    All,
    /// Xiaomi Lyra/KCP devices only.
    Xiaomi,
    /// LocalSend v2 devices only.
    LocalSend,
}

impl RadarFilter {
    /// Label shown on the filter button.
    fn label(self) -> &'static str {
        match self {
            Self::All => "全部协议",
            Self::Xiaomi => "仅小米互传",
            Self::LocalSend => "仅 LocalSend",
        }
    }

    /// Short selector suffix used by the headless tests.
    fn key(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Xiaomi => "xiaomi",
            Self::LocalSend => "localsend",
        }
    }
}

/// Sub-page of the Settings section, switched inside the same window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingsSection {
    /// Theme, startup and panel behaviour.
    General,
    /// Xiaomi service, LocalSend and device name.
    Protocol,
    /// Notification presentation, sound, approvals and device identity.
    Privacy,
    /// Xiaomi account and trusted devices.
    Account,
    /// Network diagnostics, logs and decoder checks.
    Diagnostics,
    /// Receive directory, confirmation and floating shelf.
    Receive,
    /// Version, update check and links.
    About,
}

impl SettingsSection {
    /// All sub-pages in navigation order.
    const ALL: [Self; 7] = [
        Self::General,
        Self::Protocol,
        Self::Privacy,
        Self::Account,
        Self::Diagnostics,
        Self::Receive,
        Self::About,
    ];

    /// Label shown on the sub-page tab.
    const fn label(self) -> &'static str {
        match self {
            Self::General => "常规",
            Self::Protocol => "协议",
            Self::Privacy => "通知与隐私",
            Self::Account => "账号",
            Self::Diagnostics => "诊断",
            Self::Receive => "接收与悬浮岛",
            Self::About => "关于",
        }
    }

    /// Selector suffix used by the headless tests.
    const fn key(self) -> &'static str {
        match self {
            Self::General => "general",
            Self::Protocol => "protocol",
            Self::Privacy => "privacy",
            Self::Account => "account",
            Self::Diagnostics => "diagnostics",
            Self::Receive => "receive",
            Self::About => "about",
        }
    }
}

/// Receiver state as the panel shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Status {
    /// Not running.
    Stopped,
    /// Running and listening on the given port.
    Running(u16),
}

/// Login screen state.
#[derive(Debug, Clone)]
enum LoginView {
    /// No login in flight.
    Idle,
    /// QR code is on screen waiting for the phone.
    Waiting {
        /// Rasterised code.
        matrix: QrMatrix,
        /// Prompt from Passport.
        tips: String,
    },
    /// Signed in.
    Done,
    /// Could not sign in.
    Failed,
}

/// A Win11 InfoBar message, replaced by the next one and dismissed by the
/// user (or on its own for routine success, which only needs a moment).
#[derive(Debug, Clone)]
struct Banner {
    severity: ui::Severity,
    title: Option<String>,
    message: String,
    /// Optional inline action button `(label, target_uri_or_url)`.
    action: Option<(String, String)>,
    /// When set, the bar clears itself once this instant has passed.
    expires: Option<Instant>,
}

impl Banner {
    /// A success bar that clears itself after a short while.
    fn transient(title: &str, message: impl Into<String>) -> Self {
        Self {
            severity: ui::Severity::Success,
            title: Some(title.to_owned()),
            message: message.into(),
            action: None,
            expires: Some(Instant::now() + Duration::from_secs(8)),
        }
    }

    /// An error bar that stays until dismissed.
    fn error(message: impl Into<String>) -> Self {
        Self {
            severity: ui::Severity::Error,
            title: None,
            message: message.into(),
            action: None,
            expires: None,
        }
    }

    /// A warning bar with an external URI action (e.g. Microsoft Store HEVC extension).
    fn warning_with_action(
        title: &str,
        message: impl Into<String>,
        action_label: &str,
        action_target: &str,
    ) -> Self {
        Self {
            severity: ui::Severity::Warning,
            title: Some(title.to_owned()),
            message: message.into(),
            action: Some((action_label.to_owned(), action_target.to_owned())),
            expires: None,
        }
    }

    /// Whether the bar has outlived its own deadline.
    fn expired(&self) -> bool {
        self.expires
            .is_some_and(|deadline| Instant::now() >= deadline)
    }
}

/// One running sidebar fold/unfold transition.
#[derive(Debug, Clone, Copy)]
struct SidebarTransition {
    from: f32,
    to: f32,
    epoch: u64,
}

/// The currently visible floating Fluent notification.
#[derive(Debug, Clone)]
struct ActiveNotificationToast {
    /// Notification content shown in the popup window.
    record: NotificationRecord,
    /// Remaining auto-dismiss time while hovered or before the first frame.
    remaining: Duration,
    /// Absolute deadline; `None` while the pointer pauses the countdown.
    expires_at: Option<Instant>,
}

impl ActiveNotificationToast {
    fn new(record: NotificationRecord, duration: Duration) -> Self {
        Self {
            record,
            remaining: duration,
            expires_at: Some(Instant::now() + duration),
        }
    }

    fn pause(&mut self, now: Instant) {
        if let Some(deadline) = self.expires_at.take() {
            self.remaining = deadline.saturating_duration_since(now);
        }
    }

    fn resume(&mut self, now: Instant) {
        if self.expires_at.is_none() {
            self.expires_at = Some(now + self.remaining);
        }
    }
}

/// A scrollbar thumb being dragged.
#[derive(Debug, Clone, Copy)]
struct ScrollDrag {
    /// Page whose scrollbar is dragged.
    key: &'static str,
    /// Pointer y when the drag started.
    pointer_y: f32,
    /// Scroll offset y (negative) when the drag started.
    offset_y: f32,
}

/// Per-page scrollbar interaction state (Win11 auto-hide).
#[derive(Default)]
struct ScrollbarRuntime {
    /// The pointer is over the 12px scrollbar column.
    hovered: bool,
    /// Bumped on hover changes; the expand / collapse timers check it.
    hover_gen: u64,
    /// Bumped on scroll activity and hover changes; the fade-out timer checks it.
    activity_gen: u64,
}

/// What a switch looked like on its previous frame, so a state change can
/// animate from there and a first frame paints statically (no slide-in).
#[derive(Debug, Clone, Copy)]
struct SwitchPaint {
    /// The state painted last frame.
    last: ui::SwitchVisual,
    /// The state the current transition starts from.
    from: ui::SwitchVisual,
    /// Bumped on every state change; identifies the animation.
    epoch: u32,
}

/// The panel's visibility as the render saw it; see [`RootView::animate_reveal`].
#[derive(Debug, Clone, Copy)]
struct RevealState {
    revealed: bool,
    closing: bool,
    reveal_epoch: usize,
    close_epoch: usize,
}

/// Lock-screen notification subscription state, mirrored from the receiver.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct NotificationSync {
    state: String,
    subscribed_count: usize,
    message: String,
}

impl NotificationSync {
    /// One-line status for the settings page.
    fn summary(&self) -> String {
        match self.state.as_str() {
            "active" => format!("已订阅手机上 {} 个应用的通知", self.subscribed_count),
            "awaiting_phone_permission" => {
                let _ = &self.message;
                "请在手机上点击「允许」以开启通知同步".to_owned()
            }
            "switch_off" => "手机端的跨设备通知开关未开启".to_owned(),
            "waiting_mesh" => "正在等待同账号手机上线…".to_owned(),
            "subscribing" => "正在向手机申请通知同步…".to_owned(),
            "error" => format!("同步失败：{}", self.message),
            _ => "开启后，同账号手机锁屏时收到的通知会显示为 Windows 通知".to_owned(),
        }
    }
}

/// An incoming file offer waiting for the user's decision.
#[derive(Debug, Clone)]
struct PendingApproval {
    offer_id: u64,
    peer_did: String,
    sender_name: String,
    file_count: usize,
    total_bytes: u64,
    summary: String,
}

/// Local wall-clock `HH:MM` label used by the in-app notification history.
fn now_clock_label() -> String {
    #[cfg(target_os = "windows")]
    {
        // SAFETY: `GetLocalTime` fills and returns a SYSTEMTIME value.
        let time = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
        return format!("{:02}:{:02}", time.wHour, time.wMinute);
    }
    #[cfg(not(target_os = "windows"))]
    {
        "刚刚".to_owned()
    }
}

/// Unique key for event notifications that can occur repeatedly.
fn notification_uid(prefix: &str) -> String {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    format!("{prefix}-{nonce}")
}

/// Plays the configured notification sound asynchronously on Windows.
#[cfg(target_os = "windows")]
fn play_notification_sound(prefs: &NotificationPreferences) {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Media::Audio::{
        SND_ALIAS, SND_ASYNC, SND_FILENAME, SND_NODEFAULT, PlaySoundW,
    };

    let (text, flags) = match &prefs.sound {
        mc_core::notification_center::NotificationSound::CustomFile(path)
            if !path.trim().is_empty() =>
        {
            (
                path.trim().to_owned(),
                SND_FILENAME | SND_ASYNC | SND_NODEFAULT,
            )
        }
        mc_core::notification_center::NotificationSound::System(preset) => (
            preset.windows_sound_alias().to_owned(),
            SND_ALIAS | SND_ASYNC | SND_NODEFAULT,
        ),
        _ => return,
    };
    let wide: Vec<u16> = std::ffi::OsStr::new(&text)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: `wide` is a NUL-terminated UTF-16 string that outlives this call;
    // PlaySoundW copies/plays asynchronously and does not retain the pointer.
    unsafe {
        let _ = PlaySoundW(windows::core::PCWSTR(wide.as_ptr()), None, flags);
    }
}

#[cfg(not(target_os = "windows"))]
fn play_notification_sound(_prefs: &NotificationPreferences) {}

/// A direct standalone-app launch waiting for its private primary mirror
/// session to stream and for the phone keyguard to clear.
struct PendingAppWindow {
    launch_id: u64,
    peer: Peer,
    package: String,
    app_label: String,
    primary: crate::mirror::MirrorSession,
    opener: crate::mirror::SubscreenOpener,
    send: Arc<dyn Fn(mc_daemon::native_mirror::MirrorInputCommand) + Send + Sync>,
    host: Arc<Mutex<crate::mirror::AppHostStatus>>,
    viewport: AppViewport,
    scale: AppDisplayScale,
    volume: f32,
    fit: gpui::Size<u32>,
    hevc_available: bool,
    started_at: Instant,
    last_status_notice: Option<String>,
    cancelled: Arc<AtomicBool>,
    prompt_state: Arc<Mutex<crate::mirror::launch_prompt::LaunchPromptState>>,
    prompt_window: Option<gpui::WindowHandle<crate::mirror::launch_prompt::AppLaunchPromptView>>,
    prompt_opening: bool,
}

impl PendingAppWindow {
    /// Human-readable target for banners and logs.
    fn label(&self) -> String {
        if self.app_label.is_empty() {
            "应用接力".to_owned()
        } else {
            self.app_label.clone()
        }
    }
}

/// Formats a byte count for display (e.g. `1.4 MB`).
fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    let value = bytes as f64;
    if value < KIB {
        format!("{bytes} B")
    } else if value < KIB * KIB {
        format!("{:.1} KB", value / KIB)
    } else if value < KIB * KIB * KIB {
        format!("{:.1} MB", value / (KIB * KIB))
    } else {
        format!("{:.2} GB", value / (KIB * KIB * KIB))
    }
}

/// One line in the activity log.
#[derive(Debug, Clone)]
struct LogEntry {
    level: ui::LogLevel,
    message: String,
}

impl LogEntry {
    fn info(message: impl Into<String>) -> Self {
        Self {
            level: ui::LogLevel::Info,
            message: message.into(),
        }
    }
    fn success(message: impl Into<String>) -> Self {
        Self {
            level: ui::LogLevel::Success,
            message: message.into(),
        }
    }
    fn warn(message: impl Into<String>) -> Self {
        Self {
            level: ui::LogLevel::Warn,
            message: message.into(),
        }
    }
    fn error(message: impl Into<String>) -> Self {
        Self {
            level: ui::LogLevel::Error,
            message: message.into(),
        }
    }
}

/// Interval between automatic GitHub release checks (7 days, matching macOS).
const AUTO_UPDATE_INTERVAL_SECS: u64 = 7 * 24 * 60 * 60;

/// Result of the background folder picker, consumed by the poll loop.
static PICK_RESULT: Mutex<Option<Option<String>>> = Mutex::new(None);
/// Whether a fresh picker result is waiting for the main loop.
static PICK_DONE: AtomicBool = AtomicBool::new(false);
/// Result of the background file/folder picker (empty when cancelled).
static FILES_RESULT: Mutex<Option<Vec<std::path::PathBuf>>> = Mutex::new(None);
/// Whether a fresh file-picker result is waiting for the main loop.
static FILES_DONE: AtomicBool = AtomicBool::new(false);
/// Result of the background update check, consumed by the poll loop.
static UPDATE_RESULT: Mutex<Option<Result<crate::update::ReleaseInfo, String>>> = Mutex::new(None);
/// Whether a fresh update-check result is waiting for the main loop.
static UPDATE_DONE: AtomicBool = AtomicBool::new(false);
/// Result of the background notification-sound picker, consumed by the poll loop.
static SOUND_PICK_RESULT: Mutex<Option<Option<String>>> = Mutex::new(None);
/// Whether a fresh sound-picker result is waiting for the main loop.
static SOUND_PICK_DONE: AtomicBool = AtomicBool::new(false);

/// State of the GitHub release update check shown in the About card.
#[derive(Debug, Clone)]
enum UpdateState {
    /// No check has been requested in this session.
    Idle,
    /// A background HTTP request is in flight.
    Checking,
    /// The latest release is not newer than this build.
    UpToDate(String),
    /// A newer release tag and its release page are available.
    Available { version: String, url: String },
    /// The check failed (network, HTTP or malformed response).
    Failed(String),
}

/// Whether the view may really start the receiver. Headless layout tests
/// clear it so that exercising the start/stop button never binds a socket.
static SERVICE_ENABLED: AtomicBool = AtomicBool::new(true);
/// Set while a native file/folder picker owned by the panel is open.
///
/// Opening a dialog deactivates the panel window; the focus-loss auto-hide
/// must not dismiss the panel underneath its own modal dialog.
static NATIVE_DIALOG_ACTIVE: AtomicBool = AtomicBool::new(false);
/// Mirror/camera activity seen by the latest poll, including pending launches.
/// The delayed idle trim backs out when this becomes non-zero again.
static MEDIA_ACTIVE: AtomicUsize = AtomicUsize::new(0);

/// Delay before an automatic receiver restart: 1s, 2s, 4s, 8s, 16s, then 30s.
fn receiver_restart_delay(attempts: u32) -> Duration {
    let seconds = match attempts {
        0 | 1 => 1,
        2 => 2,
        3 => 4,
        4 => 8,
        5 => 16,
        _ => 30,
    };
    Duration::from_secs(seconds)
}

/// Drops the idle working set while the tray app is not showing any window.
///
/// The decoder frees the driver-owned buffers through `IDXGIDevice3::Trim`;
/// this additionally lets Windows page out the UI/runtime pages that were
/// touched while streaming or while the panel was open. The short delay leaves
/// room for the asynchronous decoder teardown, and the trim is skipped if a
/// media session, panel or drop shelf became active meanwhile.
pub(crate) fn schedule_idle_working_set_trim() {
    let _ = std::thread::Builder::new()
        .name("mcl-idle-trim".to_owned())
        .spawn(|| {
            std::thread::sleep(Duration::from_millis(600));
            if MEDIA_ACTIVE.load(Ordering::Acquire) != 0
                || crate::tray::is_panel_window_visible()
                || crate::tray::is_shelf_window_visible()
            {
                return;
            }
            unsafe {
                let _ = windows::Win32::System::Threading::SetProcessWorkingSetSize(
                    windows::Win32::System::Threading::GetCurrentProcess(),
                    usize::MAX,
                    usize::MAX,
                );
            }
        });
}

/// Keeps the receiver from binding a port: the screenshot mode runs next to
/// the resident instance and must not touch the network or the user's files.
pub fn disable_service_for_screenshots() {
    SERVICE_ENABLED.store(false, Ordering::SeqCst);
}

/// How long a manual refresh listens for LocalSend `announce` responses.
const REFRESH_LOCALSEND_WINDOW: Duration = Duration::from_millis(3500);
/// Overall deadline for a manual refresh before it reports a timeout.
const REFRESH_TIMEOUT: Duration = Duration::from_secs(14);
/// Deadline after which the UI stops waiting for a Xiaomi discovery round.
const DISCOVERY_WATCHDOG: Duration = Duration::from_secs(12);

/// Panel view model.
pub struct RootView {
    appearance: gpui::WindowAppearance,
    /// Appearance last applied to the native caption bar (colour matches the
    /// panel background; `None` until the first frame applies it).
    caption_appearance: Option<gpui::WindowAppearance>,
    settings: Settings,
    service: Service,
    status: Status,
    log: Vec<LogEntry>,
    login: LoginView,
    login_events: Arc<Mutex<Vec<(usize, LoginEvent)>>>,
    login_generation: usize,
    login_in_flight: bool,
    /// Masked account display name once signed in; `None` when signed out.
    account_name: Option<String>,
    /// Which tab is showing.
    tab: Tab,
    /// Transfers completed since the panel opened, newest first.
    transfers: Vec<Transfer>,
    /// Clipboard updates sent or received in this session, newest first.
    clipboard_logs: Vec<ClipboardLog>,
    /// Selected clipboard history record for the full-text view.
    clipboard_detail: Option<ClipboardLog>,
    /// Last pointer x during a sidebar resize gesture.
    nav_drag_x: Option<f32>,
    /// Active fold/unfold width transition, if any.
    sidebar_transition: Option<SidebarTransition>,
    /// Monotonic animation generation for sidebar transitions.
    sidebar_transition_epoch: u64,
    /// Peers seen since the receiver started.
    peers: Vec<Peer>,
    /// Peers with a live primary link reported by `PeerConnected` events.
    connected_peers: Vec<String>,
    /// LocalSend v2 protocol runtime: discovery, receiver and sender.
    localsend: crate::localsend::Runtime,
    /// Selected radar row id (`mi:<did>` or `ls:<key>`).
    radar_selected: Option<String>,
    /// Active protocol filter on the radar page.
    radar_filter: RadarFilter,
    /// Active sub-page of the Settings tab.
    settings_section: SettingsSection,
    /// DID the receiver is advertising, when running.
    did: String,
    /// Account hash the receiver advertises with, when signed in.
    account_hash: String,
    /// Files picked for the next send, empty until the user chooses some.
    picked: Vec<std::path::PathBuf>,
    /// Device chosen from the tray radar. The next accepted file selection is
    /// sent straight to it instead of being staged for a manual target pick;
    /// cancelled dialogs clear it so a later shelf pick is never redirected.
    pending_tray_target: Option<String>,
    /// Human-readable label of the outgoing files, for the history row.
    pending_send_name: String,
    /// While an mDNS discovery round is running.
    discovering: bool,
    /// The in-flight manual discovery round must drop peers not seen in it.
    strict_peer_refresh: bool,
    /// Next periodic peer refresh while clipboard/notification sync is enabled.
    next_mesh_discovery_at: Option<Instant>,
    /// When the running Xiaomi discovery round started, for the UI watchdog.
    discovering_since: Option<Instant>,
    /// Visible outcome of the latest manual「刷新设备」request, shown next to
    /// every refresh entry point (radar toolbar, diagnostics, tray flyout and
    /// compact tray menu).
    refresh_feedback: Option<String>,
    /// A manual refresh is waiting for discovery results.
    refresh_in_flight: bool,
    /// When the active manual refresh was requested (watchdog deadline).
    refresh_started_at: Option<Instant>,
    /// A manual refresh was clicked while a Xiaomi round was already running;
    /// the strict round starts as soon as that round reports back.
    refresh_pending_xiaomi: bool,
    /// Xiaomi discovery is part of the active manual refresh.
    refresh_waits_xiaomi: bool,
    /// Finished Xiaomi part of the active manual refresh: nearby count.
    refresh_xiaomi_count: Option<usize>,
    /// LocalSend announcement is part of the active manual refresh.
    refresh_waits_localsend: bool,
    /// LocalSend announce window: start time and ids heard inside it.
    refresh_localsend: Option<(Instant, Vec<String>)>,
    /// Finished LocalSend part of the active manual refresh: heard count.
    refresh_localsend_count: Option<usize>,
    /// Whether the receiver should be running. Set when the user or autostart
    /// brings it up and cleared only by an explicit stop, so a worker that
    /// vanishes unexpectedly is restarted without resurrecting a user stop.
    receiver_desired: bool,
    /// Set once a vanished worker has been noticed and the automatic restart
    /// cycle is active; cleared when the fresh worker reports `Started`.
    receiver_down: bool,
    /// When the next automatic restart attempt is due.
    receiver_restart_at: Option<Instant>,
    /// Consecutive automatic restart attempts, for capped backoff.
    receiver_restart_attempts: u32,
    /// Hover flags for Fluent fade transitions, keyed by element name.
    hovered: std::cell::RefCell<std::collections::HashMap<String, ui::HoverFlag>>,

    /// The tab that was selected before the current one; the navigation
    /// indicator slides from here to `tab`.
    tab_previous: Tab,
    /// Bumped on every tab switch so the page transition replays.
    tab_epoch: usize,
    /// Whether the log drawer at the bottom is expanded.
    log_open: bool,
    /// Set while the pointer is over the close button (drives the white glyph).
    close_hovered: bool,
    /// Bumped every time the panel is revealed, so the open animation replays.
    reveal_epoch: usize,
    /// Whether the panel has been revealed since it was last hidden. While
    /// false the root renders fully transparent, so the frame Windows shows
    /// on the next `SW_SHOW` is blank and the open animation starts from
    /// nothing instead of flashing stale content.
    revealed: bool,
    /// Whether the panel window was active since it was last shown. Focus-loss
    /// auto-hide ignores deactivation until the panel has actually been active
    /// once, so showing it without foreground rights does not dismiss it.
    panel_was_active: bool,
    /// Deadline for the delayed focus-loss close. The delay leaves time for a
    /// file drag to start from Explorer: a drag keeps the open panel instead.
    auto_close_at: Option<Instant>,
    /// A file drag started while the panel was open; re-focus it when the drag ends.
    kept_panel_for_drag: bool,
    /// When to bring the kept-open panel back to the foreground after a drag.
    reactivate_panel_at: Option<Instant>,
    /// While the close animation is playing; the window is hidden when it ends.
    closing: bool,
    /// Bumped every time a close starts, so the close animation restarts.
    close_epoch: usize,
    /// The InfoBar under the tabs, when there is something to say.
    banner: Option<Banner>,
    /// Notification subscription state reported by the receiver.
    notification_sync: NotificationSync,
    /// Desktop QQ / WeChat clients detected on this PC; their phone packages
    /// are withheld from notification sync while they remain running.
    local_clients: crate::local_clients::LocalClients,
    /// Last process scan time for [`Self::poll_local_clients`].
    local_clients_checked_at: Option<Instant>,
    /// Local Fluent notification history (newest first, bounded by mc-core).
    notification_history: NotificationHistory,
    /// Selected filter chip in the Notifications tab.
    notification_filter: NotificationFilter,
    /// Live incoming/outgoing transfer progress cards.
    active_transfers: Vec<TransferProgress>,
    /// Incoming file offers awaiting an explicit Accept / Reject.
    pending_approvals: Vec<PendingApproval>,
    /// Active floating Fluent notification (Custom presentation style).
    notification_toast: Option<ActiveNotificationToast>,
    /// Floating notifications waiting for the current one to finish.
    notification_toast_queue: VecDeque<NotificationRecord>,
    /// Whether the native notification window is currently shown.
    notification_toast_visible: bool,
    /// Hovering the toast pauses its countdown.
    notification_toast_hovered: bool,
    /// Coalesces bursts of received Xiaomi files into one notification.
    receive_notification_batch: FileReceiveNotificationState,
    /// One scroll handle per page, kept so the overlay scrollbar can read the
    /// offset and total range back and drive them on drag or track press.
    scroll_handles: std::cell::RefCell<std::collections::HashMap<&'static str, gpui::ScrollHandle>>,
    /// Bumped whenever the log tooltip opens, so its flyout motion replays.
    log_epoch: u32,
    /// Set by the screenshot mode: a staged demo scene is on screen and the
    /// panel reports itself online regardless of the (disabled) receiver.
    demo: bool,
    /// Open mirror windows by peer DID, so a second 投屏 raises the window.
    mirror_windows: Vec<(String, gpui::WindowHandle<crate::mirror::view::MirrorView>)>,
    /// Compact recent-apps picker windows opened by device-card「独立应用」.
    app_picker_windows: Vec<(
        String,
        gpui::WindowHandle<crate::mirror::picker::AppPickerView>,
    )>,
    /// Direct app-window launches waiting for the phone to stream and unlock.
    pending_app_windows: Vec<PendingAppWindow>,
    /// App/mirror/camera windows whose async `open_window` call has not
    /// resolved yet. While any is nonzero the Mesh must stay paused so the
    /// poll between `pause_mesh_for_media` and window registration cannot
    /// auto-reconnect and race the media primary's computer-type registration.
    app_windows_opening: usize,
    /// Local mirror-volume preference shared with all open mirror windows.
    mirror_default_volume: Arc<AtomicU32>,
    /// Mouse-wheel travel in phone pixels per host line, shared live.
    mirror_wheel_pixels_per_line: Arc<AtomicU32>,
    /// Open phone camera windows by peer DID.
    camera_windows: Vec<(String, gpui::WindowHandle<crate::camera::view::CameraView>)>,
    /// Whether any mirror or camera window was open on the previous poll tick.
    had_media_window: bool,
    /// Whether the media session temporarily disconnected the same-account
    /// Mesh to avoid the notification Mesh's TYPE_PAD colliding with the
    /// mirror/camera TYPE_COMPUTER registration.
    media_mesh_paused: bool,
    /// Whether notification sync was temporarily disabled for media; restored
    /// after the last mirror/camera window closes.
    media_notifications_suspended: bool,
    /// Shared clipboard retry / backoff state machine (`mc-core::clipboard`).
    clipboard_retry: ClipboardRetryState,
    /// Monotonic clock epoch used by [`clipboard_retry`].
    clock_origin: Instant,
    /// Whether a clipboard mesh connect attempt is currently in flight.
    clipboard_connecting: bool,
    /// When the in-flight mesh handshake began; cleared on every terminal event.
    clipboard_connect_started: Option<Instant>,
    /// Whether the user manually disconnected the clipboard mesh.
    clipboard_user_disconnected: bool,
    /// Whether the `00150323` mesh is currently synced with a same-account phone.
    mesh_synced: bool,
    /// DID of the peer owning the current mesh; unrelated peer disconnects must
    /// not clear this state or trigger a reconnect loop.
    mesh_peer_did: Option<String>,
    /// Last checked Windows toast notification permission state.
    notif_permission: crate::tray::NotificationPermission,
    /// Editable device name input in Settings.
    device_name_input: Entity<TextInput>,
    /// Numeric local mirror volume input in Settings (percent, 0–100).
    mirror_volume_input: Entity<TextInput>,
    /// Mouse-wheel pixels-per-line input in Settings.
    mirror_wheel_input: Entity<TextInput>,
    /// LocalSend device alias input in Settings.
    localsend_alias_input: Entity<TextInput>,
    /// LocalSend listen port input in Settings.
    localsend_port_input: Entity<TextInput>,
    /// LocalSend optional PIN input in Settings.
    localsend_pin_input: Entity<TextInput>,
    /// Manual `IP:port` input shared by the Share & Clipboard pages.
    manual_addr_input: Entity<TextInput>,
    /// Whether a manual address probe should also connect the clipboard mesh on success.
    manual_probe_connect_mesh: bool,
    /// An in-flight scrollbar thumb drag: which page, where the pointer went
    /// down and the offset at that moment.
    scroll_drag: Option<ScrollDrag>,
    /// Per-page scrollbar hover / auto-hide state.
    scrollbars: std::cell::RefCell<std::collections::HashMap<&'static str, ScrollbarRuntime>>,
    /// Last seen scroll offset per page, to notice wheel / drag / page scrolling.
    scroll_last_offset: std::cell::RefCell<std::collections::HashMap<&'static str, f32>>,
    /// Last painted switch state per switch id, for the knob animation.
    switch_paints: std::cell::RefCell<std::collections::HashMap<&'static str, SwitchPaint>>,
    /// Hidden compact send shelf created at startup; shown by a global file drag.
    shelf_window: Option<gpui::WindowHandle<crate::drop_shelf::DropShelfView>>,
    /// Whether the shelf window is currently on screen.
    shelf_visible: bool,
    /// Whether Settings is previewing the shelf for drag-to-reposition editing.
    shelf_placement_editing: bool,
    /// Whether the rich tray panel's manual quick-send opened the shelf. This
    /// is an explicit user action, so an empty picker stays up until closed.
    shelf_manual_open: bool,
    /// Whether the shelf is currently presenting an incoming LocalSend
    /// request / receive progress. Driven by `tick_shelf` from session state.
    shelf_receive_shown: bool,
    /// Received Xiaomi files represented by the shelf's current completion
    /// card. Multiple files in one burst share one card.
    shelf_xiaomi_receipts: Vec<(std::path::PathBuf, String, u64)>,
    /// Set when a Xiaomi file arrives while the shelf is hidden; the next
    /// shelf tick shows the completion card without waiting for a drag.
    shelf_xiaomi_receive_pending: bool,
    /// Whether the pointer is currently over the shelf window.
    shelf_hovered: bool,
    /// Remaining auto-hide delay captured when the pointer entered the shelf.
    shelf_hover_paused_remaining: Option<Duration>,
    /// When to auto-hide the shelf (after drag release or a started send).
    shelf_hide_at: Option<Instant>,
    /// Outbound send request id submitted by the shelf, if still in flight.
    shelf_task: Option<u64>,
    /// Final outcome of the shelf's last send, read by the shelf view.
    shelf_outcome: Option<crate::drop_shelf::ShelfOutcome>,
    /// Files staged in the quick-send island, cleared when the shelf closes.
    shelf_files: Vec<std::path::PathBuf>,
    /// Whether the expanded device picker is open under the capsule.
    shelf_expanded: bool,
    /// Whether an internal file drag is currently over the shelf window.
    shelf_drag_over: bool,
    /// Grace deadline before hiding an empty shelf after its drag ended.
    /// This is kept separately from the derived phase: once a drag leaves,
    /// the phase immediately becomes `Idle`, so it cannot drive the hide.
    shelf_drag_lost_at: Option<Instant>,
    /// Last Xiaomi device chosen in the shelf, kept for retry.
    shelf_last_target: Option<crate::drop_shelf::ShelfTarget>,
    /// Last LocalSend device chosen in the shelf, kept for retry.
    shelf_local_last: Option<crate::localsend::Peer>,
    /// In-flight LocalSend task started by the shelf, if any.
    shelf_local_task: Option<String>,
    /// Real progress bytes `(sent, total)` reported for the shelf's LocalSend task.
    shelf_progress: Option<(u64, u64)>,
    /// Whether the shelf's active transfer is paused.
    shelf_paused: bool,
    /// Transient shelf hint (for example "正在通过小米互传发送…").
    shelf_message: Option<String>,
    /// Last window size applied to the shelf view, in DIPs.
    shelf_applied_size: (f32, f32),
    /// A resize was just requested; re-anchor the native window on a later tick.
    shelf_reposition_pending: bool,
    /// Edge detector for the drag hot-zone wake signal.
    shelf_hot_was_active: bool,
    /// Update-check result shown in Settings → About.
    update_state: UpdateState,
}

impl RootView {
    /// Whether a peer currently has a live primary link reported by the
    /// receiver (`PeerConnected` / `PeerDisconnected`), not merely a mirror window.
    fn peer_is_connected(&self, did: &str) -> bool {
        self.connected_peers
            .iter()
            .any(|connected| connected.eq_ignore_ascii_case(did))
    }

    /// Connected Xiaomi peers, shared by the overview card and the tray flyout.
    fn connected_xiaomi_peers(&self) -> Vec<Peer> {
        self.peers
            .iter()
            .filter(|peer| self.peer_is_connected(&peer.did))
            .cloned()
            .collect()
    }

    /// Snapshot of both discovery protocols, connected Xiaomi devices and the
    /// latest three clipboard rows.
    ///
    /// Built from the same [`RadarPeer`] list and connection predicate as the
    /// main radar/overview so the tray never diverges on offline state.
    pub(crate) fn tray_snapshot(&self) -> crate::tray_panel::TraySnapshot {
        let devices: Vec<crate::tray_panel::TrayDevice> = self
            .all_radar_peers()
            .into_iter()
            .map(|peer| match peer {
                RadarPeer::Xiaomi(peer) => {
                    let connected = self.peer_is_connected(&peer.did);
                    crate::tray_panel::TrayDevice {
                        id: format!("mi:{}", peer.did),
                        name: peer.name.clone(),
                        protocol: "小米互传".to_owned(),
                        xiaomi: true,
                        connected,
                        castable: connected && !peer.is_computer(),
                        offline: false,
                        icon: ui::DeviceIcon::xiaomi(peer.device_type),
                    }
                }
                RadarPeer::LocalSend(peer) => crate::tray_panel::TrayDevice {
                    id: peer.id(),
                    name: peer.name().to_owned(),
                    protocol: peer.protocol_label().to_owned(),
                    xiaomi: false,
                    connected: false,
                    castable: false,
                    offline: peer.offline(),
                    icon: ui::DeviceIcon::localsend(&peer.device.info.device_type),
                },
            })
            .collect();
        let connected: Vec<_> = devices
            .iter()
            .filter(|device| device.xiaomi && device.connected)
            .cloned()
            .collect();
        let clipboard = self
            .clipboard_logs
            .iter()
            .take(3)
            .map(|entry| crate::tray_panel::TrayClipboard {
                text: entry.detail.clone(),
                copyable: entry.complete,
            })
            .collect();
        crate::tray_panel::TraySnapshot {
            devices,
            connected,
            clipboard,
            refresh_text: self.refresh_feedback.clone(),
            refreshing: self.refresh_in_flight,
        }
    }

    /// Whether the active manual refresh has heard back from every protocol
    /// it asked.
    fn refresh_ready(&self) -> bool {
        self.refresh_in_flight
            && (!self.refresh_waits_xiaomi || self.refresh_xiaomi_count.is_some())
            && (!self.refresh_waits_localsend || self.refresh_localsend_count.is_some())
    }

    /// Settles the active manual refresh and returns the visible result line.
    fn complete_refresh(&mut self, timed_out: bool) -> String {
        let xiaomi = self.refresh_xiaomi_count.unwrap_or(0);
        let localsend = self.refresh_localsend_count.unwrap_or(0);
        let total = xiaomi + localsend;
        let message = if timed_out {
            format!(
                "刷新超时：已发现 {total} 台设备（小米 {xiaomi} · LocalSend {localsend}），请确认手机与电脑在同一局域网"
            )
        } else if total == 0 {
            "刷新完成：未发现附近设备（请确认手机与电脑在同一局域网，且接收服务已启动）".to_owned()
        } else {
            format!("刷新完成：发现 {total} 台设备（小米 {xiaomi} · LocalSend {localsend}）")
        };
        self.refresh_in_flight = false;
        self.refresh_started_at = None;
        self.refresh_pending_xiaomi = false;
        self.refresh_waits_xiaomi = false;
        self.refresh_waits_localsend = false;
        self.refresh_xiaomi_count = None;
        self.refresh_localsend_count = None;
        self.refresh_localsend = None;
        self.refresh_feedback = Some(message.clone());
        message
    }

    /// Starts mirror for a Xiaomi device selected in the tray flyout.
    pub(crate) fn tray_start_mirror(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(did) = id.strip_prefix("mi:") else {
            return;
        };
        if let Some(peer) = self.peers.iter().find(|peer| peer.did == did).cloned() {
            self.start_mirror(peer, false, cx);
        }
    }

    /// Navigates to overview or settings and raises the main window.
    pub(crate) fn tray_open_page(&mut self, settings: bool, _cx: &mut Context<Self>) {
        if settings {
            self.tab = Tab::Settings;
        } else {
            self.tab = Tab::Overview;
        }
        crate::tray::show_panel();
    }

    /// Clicking a device on the tray radar picks files and sends them to that
    /// device. The native picker runs modally; its accepted selection is
    /// dispatched from the poll loop without replacing files staged elsewhere.
    pub(crate) fn tray_send_files_to(&mut self, device_id: String, cx: &mut Context<Self>) {
        let is_known = self
            .peers
            .iter()
            .any(|peer| format!("mi:{}", peer.did) == device_id)
            || self
                .localsend
                .peers
                .iter()
                .any(|peer| peer.id() == device_id && !peer.offline());
        if !is_known {
            self.push_log(LogEntry::warn("目标设备已离线，无法发送文件"));
            self.refresh_feedback = Some("目标设备已离线，请刷新设备后重试".to_owned());
            self.banner = Some(Banner::error("目标设备已离线，请刷新后重试"));
            cx.notify();
            return;
        }
        if self.service.is_busy() {
            self.log
                .push(LogEntry::warn("已有任务正在进行，请稍候再试"));
            self.banner = Some(Banner::error("已有任务正在进行，请稍候再试"));
            cx.notify();
            return;
        }
        if !SERVICE_ENABLED.load(Ordering::SeqCst) || NATIVE_DIALOG_ACTIVE.load(Ordering::SeqCst) {
            return;
        }
        self.pending_tray_target = Some(device_id);
        if !self.pick_files() {
            self.pending_tray_target = None;
        }
    }

    /// Shows an inline tray message when the user clicks an offline device.
    pub(crate) fn tray_note_offline(&mut self, cx: &mut Context<Self>) {
        self.push_log(LogEntry::warn("目标设备已离线，无法发送文件"));
        self.refresh_feedback = Some("目标设备已离线，请刷新设备后重试".to_owned());
        cx.notify();
    }

    /// Broadcasts discovery on every running protocol (Xiaomi and LocalSend).
    ///
    /// Shared by every refresh entry point: the radar page, Settings →
    /// Diagnostics and the tray flyout header, so one click always asks both
    /// stacks for nearby devices and always reports a visible result.
    pub(crate) fn refresh_all_protocols(&mut self, cx: &mut Context<Self>) -> bool {
        let xiaomi_running = self.service.is_running();
        let localsend_running = self.localsend.is_running();
        if !xiaomi_running && !localsend_running {
            self.refresh_feedback = Some("未刷新：请先启动小米接收服务或 LocalSend 协议".to_owned());
            self.banner = Some(Banner::error(
                "请先启动小米接收服务或 LocalSend 协议，再刷新设备",
            ));
            cx.notify();
            return false;
        }
        let now = Instant::now();
        let mut xiaomi_started = false;
        let mut xiaomi_queued = false;
        if xiaomi_running {
            if !self.discovering && self.service.discover_strict() {
                self.strict_peer_refresh = true;
                self.discovering = true;
                self.discovering_since = Some(now);
                xiaomi_started = true;
            } else {
                // Never silently drop the click while a round is in flight:
                // queue a strict round that starts when it reports back.
                self.refresh_pending_xiaomi = true;
                xiaomi_queued = true;
            }
        }
        let localsend_started = self.localsend.refresh();
        self.refresh_waits_xiaomi = xiaomi_started || xiaomi_queued;
        self.refresh_waits_localsend = localsend_started;
        self.refresh_xiaomi_count = None;
        self.refresh_localsend_count = None;
        if localsend_started {
            self.refresh_localsend = Some((now, Vec::new()));
        } else {
            self.refresh_localsend = None;
        }
        self.refresh_in_flight = true;
        self.refresh_started_at = Some(now);
        self.refresh_feedback = Some(if xiaomi_queued && !xiaomi_started {
            "正在刷新设备…（等待本轮设备发现结束后重新查找）".to_owned()
        } else {
            "正在刷新设备…".to_owned()
        });
        let included_xiaomi = xiaomi_started || xiaomi_queued;
        self.push_log(LogEntry::info(match (included_xiaomi, localsend_started) {
            (true, true) => "正在广播查找附近的 LocalSend / 小米设备…",
            (true, false) => "正在广播查找附近的小米设备…",
            (false, true) => "正在广播查找附近的 LocalSend 设备…",
            (false, false) => "正在刷新设备…",
        }));
        cx.notify();
        true
    }

    /// Refreshes both discovery protocols from the tray flyout header.
    pub(crate) fn tray_refresh(&mut self, cx: &mut Context<Self>) {
        let _ = self.refresh_all_protocols(cx);
    }

    /// Current persisted tray flyout height in DIPs.
    pub(crate) fn tray_panel_height(&self) -> u16 {
        self.settings.effective_tray_panel_height()
    }

    /// Persists the tray flyout height chosen by dragging its top edge.
    pub(crate) fn set_tray_panel_height(&mut self, height: u16, cx: &mut Context<Self>) {
        let clamped = height.clamp(
            crate::settings::MIN_TRAY_PANEL_HEIGHT,
            crate::settings::MAX_TRAY_PANEL_HEIGHT,
        );
        if self.settings.tray_panel_height != clamped {
            self.settings.tray_panel_height = clamped;
            self.settings.save();
        }
        cx.notify();
    }

    /// Sends external files dropped onto a radar device node straight to it.
    ///
    /// Works for both protocols: a Xiaomi peer starts an immediate Xiaomi
    /// transfer, a LocalSend peer starts a pinned HTTPS/HTTP LocalSend task.
    pub(crate) fn radar_drop_peer(
        &mut self,
        id: &str,
        paths: &[std::path::PathBuf],
        cx: &mut Context<Self>,
    ) {
        self.radar_drop_peer_detached(id, paths);
        cx.notify();
    }

    /// Core radar send without a repaint handle, shared with the tray picker
    /// result consumed by `poll` (which reports through its return value).
    fn radar_drop_peer_detached(&mut self, id: &str, paths: &[std::path::PathBuf]) {
        let files = mc_daemon::native_send::expand_send_paths(paths);
        if files.is_empty() {
            self.push_log(LogEntry::warn("拖入路径中未找到可发送的常规文件"));
            return;
        }
        let count = files.len();
        if let Some(peer) = self
            .peers
            .iter()
            .find(|peer| format!("mi:{}", peer.did) == id)
            .cloned()
        {
            let name = peer.name.clone();
            self.send_files_now(peer, files);
            self.banner = Some(Banner::transient(
                "已加入发送",
                format!("{count} 个文件 → {name}"),
            ));
            return;
        }
        let Some(local) = self
            .localsend
            .peers
            .iter()
            .find(|peer| peer.id() == id)
            .cloned()
        else {
            self.push_log(LogEntry::warn("目标设备已离线，无法发送文件"));
            self.banner = Some(Banner::error("目标设备已离线，请刷新后重试"));
            return;
        };
        if !self.localsend.is_running() {
            self.banner = Some(Banner::error(
                "LocalSend 协议未启用，请先在设置 → 协议中开启",
            ));
            return;
        }
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let name = local.name().to_owned();
        let target = mc_localsend::sender::SendTarget {
            ip: local.device.ip.clone(),
            port: local.device.port,
            protocol: local.device.protocol.clone(),
            fingerprint: (!local.device.info.fingerprint.is_empty())
                .then(|| local.device.info.fingerprint.clone()),
        };
        if let Some(task_id) = self
            .localsend
            .send(local.id(), name.clone(), target, files, stamp)
        {
            self.push_log(LogEntry::info(format!(
                "开始通过 LocalSend 向 {name} 发送 {count} 项（{task_id}）"
            )));
            self.banner = Some(Banner::transient(
                "已加入发送",
                format!("{count} 个文件 → {name}"),
            ));
        } else {
            let message = "无法启动 LocalSend 发送任务".to_owned();
            self.localsend.note_peer_error(&local.id(), message.clone());
            self.banner = Some(Banner::error(message));
        }
    }

    /// Builds the panel, starts the receiver if configured, and polls events.
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let appearance = cx.window_appearance();
        let settings = Settings::load();
        // The Run key is the truth for "start with Windows"; the JSON copy
        // only remembers what the toggle last showed.
        let launch_at_login = crate::autostart::is_enabled();
        let autostart = settings.autostart_service;
        let mut view = Self::build(
            appearance,
            Settings {
                launch_at_login,
                ..settings
            },
            window,
            cx,
        );
        if autostart {
            view.start_service();
        }
        if view.settings.localsend {
            view.start_localsend();
        }
        if SERVICE_ENABLED.load(Ordering::SeqCst) {
            view.notif_permission = crate::tray::check_notification_permission();
            let now_secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            let due = view
                .settings
                .last_update_check_unix
                .is_none_or(|last| now_secs.saturating_sub(last) >= AUTO_UPDATE_INTERVAL_SECS);
            if due {
                view.settings.last_update_check_unix = Some(now_secs);
                view.settings.save();
                view.check_for_update(cx);
            }
        }
        cx.observe_window_activation(window, |this, window, _cx| {
            if window.is_window_active() {
                this.panel_was_active = true;
                this.auto_close_at = None;
                return;
            }
            if !this.panel_was_active {
                return;
            }
            this.panel_was_active = false;
            // Clicking another window (or the desktop) dismisses the panel,
            // matching a Win11 flyout. Give a to-be-started file drag a short
            // grace period first: dragging a file from Explorer deactivates
            // the panel on mouse-down, and that drag should still be able to
            // drop into the open panel. Never hide under our own file dialog.
            // The main window now behaves like a normal workspace and remains
            // open while the user switches to Explorer or another app.
            this.auto_close_at = None;
        })
        .detach();
        view
    }

    /// Builds the panel from explicit settings without starting the receiver.
    ///
    /// The production constructor layers the saved settings and the autostart
    /// preference on top of this; headless layout tests call it directly with
    /// deterministic state.
    fn build(
        appearance: gpui::WindowAppearance,
        settings: Settings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let device_name_input = cx.new(|cx| {
            TextInput::new(
                "settings-device-name-input",
                settings.device_name.clone(),
                "输入本机广播名称",
                cx,
            )
        });
        cx.subscribe(&device_name_input, |this, _, event: &TextInputEvent, cx| {
            if let TextInputEvent::Submitted(name) = event {
                this.apply_device_name(name.clone(), cx);
            }
        })
        .detach();
        let manual_addr_input = cx.new(|cx| {
            TextInput::new(
                "manual-peer-addr-input",
                "",
                "IP:端口，例如 192.168.1.2:35863",
                cx,
            )
        });
        cx.subscribe(&manual_addr_input, |this, _, event: &TextInputEvent, cx| {
            if let TextInputEvent::Submitted(addr) = event {
                let connect_mesh = this.tab == Tab::Clipboard;
                this.probe_manual_addr(addr.clone(), connect_mesh, cx);
            }
        })
        .detach();

        let wheel_pixels = settings.effective_mirror_wheel_pixels_per_line();
        let mirror_wheel_input = cx.new(|cx| {
            TextInput::new(
                "settings-mirror-wheel-input",
                wheel_pixels.to_string(),
                "输入 1–1024",
                cx,
            )
        });
        cx.subscribe(
            &mirror_wheel_input,
            |this, _, event: &TextInputEvent, cx| {
                if let TextInputEvent::Submitted(raw) = event {
                    this.apply_mirror_wheel_input(raw.clone(), cx);
                }
            },
        )
        .detach();
        let wheel_atomic = Arc::new(AtomicU32::new(wheel_pixels));
        let volume = settings.effective_mirror_volume();
        let mirror_volume_input = cx.new(|cx| {
            TextInput::new(
                "settings-mirror-volume-input",
                mirror_volume_percent(volume).to_string(),
                "输入 0–100",
                cx,
            )
        });
        cx.subscribe(
            &mirror_volume_input,
            |this, _, event: &TextInputEvent, cx| {
                if let TextInputEvent::Submitted(raw) = event {
                    this.apply_mirror_volume_input(raw.clone(), cx);
                }
            },
        )
        .detach();
        let localsend_alias_input = cx.new(|cx| {
            TextInput::new(
                "settings-localsend-alias-input",
                settings.localsend_alias.clone(),
                "留空则使用本机广播名称",
                cx,
            )
        });
        cx.subscribe(&localsend_alias_input, |this, _, event: &TextInputEvent, cx| {
            if let TextInputEvent::Submitted(raw) = event {
                this.apply_localsend_alias(raw.clone(), cx);
            }
        })
        .detach();
        let localsend_port_input = cx.new(|cx| {
            TextInput::new(
                "settings-localsend-port-input",
                settings.localsend_port.to_string(),
                "1024–65535",
                cx,
            )
        });
        cx.subscribe(&localsend_port_input, |this, _, event: &TextInputEvent, cx| {
            if let TextInputEvent::Submitted(raw) = event {
                this.apply_localsend_port(raw.clone(), cx);
            }
        })
        .detach();
        let localsend_pin_input = cx.new(|cx| {
            TextInput::new(
                "settings-localsend-pin-input",
                settings.localsend_pin.clone(),
                "4–8 位数字，留空表示不设 PIN",
                cx,
            )
        });
        cx.subscribe(&localsend_pin_input, |this, _, event: &TextInputEvent, cx| {
            if let TextInputEvent::Submitted(raw) = event {
                this.apply_localsend_pin(raw.clone(), cx);
            }
        })
        .detach();

        let mirror_default_volume = Arc::new(AtomicU32::new(volume.to_bits()));
        let view = Self {
            appearance,
            caption_appearance: None,
            close_hovered: false,
            reveal_epoch: 0,
            settings,
            service: Service::new(),
            status: Status::Stopped,
            log: vec![LogEntry::info("面板已就绪，点击开关启动互传")],
            login: LoginView::Idle,
            login_events: Arc::new(Mutex::new(Vec::new())),
            login_generation: 0,
            login_in_flight: false,
            account_name: login::masked_account_name(),
            tab: Tab::Share,
            transfers: Vec::new(),
            clipboard_logs: Vec::new(),
            clipboard_detail: None,
            nav_drag_x: None,
            sidebar_transition: None,
            sidebar_transition_epoch: 0,
            peers: Vec::new(),
            connected_peers: Vec::new(),
            localsend: crate::localsend::Runtime::default(),
            radar_selected: None,
            radar_filter: RadarFilter::All,
            settings_section: SettingsSection::General,
            did: String::new(),
            account_hash: String::new(),
            picked: Vec::new(),
            pending_tray_target: None,
            pending_send_name: String::new(),
            discovering: false,
            strict_peer_refresh: false,
            next_mesh_discovery_at: None,
            discovering_since: None,
            refresh_feedback: None,
            refresh_in_flight: false,
            refresh_started_at: None,
            refresh_pending_xiaomi: false,
            refresh_waits_xiaomi: false,
            refresh_xiaomi_count: None,
            refresh_waits_localsend: false,
            refresh_localsend: None,
            refresh_localsend_count: None,
            receiver_desired: false,
            receiver_down: false,
            receiver_restart_at: None,
            receiver_restart_attempts: 0,
            hovered: std::cell::RefCell::new(std::collections::HashMap::new()),
            tab_previous: Tab::Share,
            tab_epoch: 0,
            log_open: false,
            banner: None,
            notification_sync: NotificationSync::default(),
            local_clients: if cfg!(test) {
                crate::local_clients::LocalClients::default()
            } else {
                crate::local_clients::detect()
            },
            local_clients_checked_at: Some(Instant::now()),
            notification_history: NotificationHistory::default(),
            notification_filter: NotificationFilter::All,
            active_transfers: Vec::new(),
            pending_approvals: Vec::new(),
            notification_toast: None,
            notification_toast_queue: VecDeque::new(),
            notification_toast_visible: false,
            notification_toast_hovered: false,
            receive_notification_batch: FileReceiveNotificationState::default(),
            revealed: false,
            panel_was_active: false,
            auto_close_at: None,
            kept_panel_for_drag: false,
            reactivate_panel_at: None,
            closing: false,
            close_epoch: 0,
            log_epoch: 0,
            demo: false,
            mirror_windows: Vec::new(),
            app_picker_windows: Vec::new(),
            pending_app_windows: Vec::new(),
            app_windows_opening: 0,
            mirror_default_volume,
            mirror_wheel_pixels_per_line: wheel_atomic,
            camera_windows: Vec::new(),
            had_media_window: false,
            media_mesh_paused: false,
            media_notifications_suspended: false,
            clipboard_retry: ClipboardRetryState::default(),
            clock_origin: Instant::now(),
            clipboard_connecting: false,
            clipboard_connect_started: None,
            clipboard_user_disconnected: false,
            mesh_synced: false,
            mesh_peer_did: None,
            notif_permission: crate::tray::NotificationPermission::Unknown,
            device_name_input,
            mirror_volume_input,
            mirror_wheel_input,
            localsend_alias_input,
            localsend_port_input,
            localsend_pin_input,
            manual_addr_input,
            manual_probe_connect_mesh: false,
            scroll_handles: std::cell::RefCell::new(std::collections::HashMap::new()),
            scroll_drag: None,
            scrollbars: std::cell::RefCell::new(std::collections::HashMap::new()),
            scroll_last_offset: std::cell::RefCell::new(std::collections::HashMap::new()),
            switch_paints: std::cell::RefCell::new(std::collections::HashMap::new()),
            shelf_window: None,
            shelf_visible: false,
            shelf_placement_editing: false,
            shelf_manual_open: false,
            shelf_receive_shown: false,
            shelf_xiaomi_receipts: Vec::new(),
            shelf_xiaomi_receive_pending: false,
            shelf_hovered: false,
            shelf_hover_paused_remaining: None,
            shelf_hide_at: None,
            shelf_task: None,
            shelf_outcome: None,
            shelf_files: Vec::new(),
            shelf_expanded: false,
            shelf_drag_over: false,
            shelf_drag_lost_at: None,
            shelf_last_target: None,
            shelf_local_last: None,
            shelf_local_task: None,
            shelf_progress: None,
            shelf_paused: false,
            shelf_message: None,
            shelf_applied_size: crate::drop_shelf::shelf_window_size(false, 0),
            shelf_reposition_pending: false,
            shelf_hot_was_active: false,
            update_state: UpdateState::Idle,
        };

        cx.observe_window_appearance(window, |this, _window, cx| {
            this.appearance = cx.window_appearance();
            cx.notify();
        })
        .detach();

        // Automatic re-enrollment changed the DID several times on startup and
        // left HyperOS subscriptions/share targets pointing at stale identities.
        // Keep the stable enrolled identity by default; migration is explicit
        // opt-in only for deliberate experiments.
        if !cfg!(test) && std::env::var_os("MCL_AUTO_MIGRATE_IDENTITY").is_some() {
            login::migrate_platform_identity_if_needed(
                Arc::clone(&view.login_events),
                view.login_generation,
                Arc::new(|| {}),
            );
        }
        crate::tray::configure_hotzone(view.settings.drop_shelf_placement());
        view.spawn_poller(cx);
        view
    }

    /// The tab that is showing (tests read it after a simulated click).
    #[cfg(all(test, feature = "headless-tests"))]
    fn current_tab(&self) -> Tab {
        self.tab
    }

    /// Registers the hidden shelf window created alongside the panel.
    pub(crate) fn attach_shelf(
        &mut self,
        shelf: gpui::WindowHandle<crate::drop_shelf::DropShelfView>,
    ) {
        self.shelf_window = Some(shelf);
    }

    /// Snapshot of the nearby devices for the shelf's render.
    pub(crate) fn shelf_peers(&self) -> Vec<crate::service::Discovered> {
        self.peers.clone()
    }

    /// Whether discovery is currently running (shown on the shelf).
    pub(crate) fn shelf_discovering(&self) -> bool {
        self.discovering
    }

    /// Clears any finished/failed shelf outcome so a fresh staged drop starts
    /// from a clean state machine.
    #[cfg(test)]
    pub(crate) fn reset_shelf_state(&mut self, cx: &mut Context<Self>) {
        self.shelf_task = None;
        self.shelf_local_task = None;
        self.shelf_outcome = None;
        self.shelf_progress = None;
        self.shelf_hide_at = None;
        cx.notify();
    }

    /// Final outcome of the shelf's send, if any.
    pub(crate) fn shelf_outcome(&self) -> Option<crate::drop_shelf::ShelfOutcome> {
        self.shelf_outcome.clone()
    }

    /// Whether the shelf's active transfer is paused.
    pub(crate) fn shelf_paused(&self) -> bool {
        self.shelf_paused
    }

    /// Tracks pointer presence over the shelf; completion cards stay visible
    /// while hovered and restart their five-second hide countdown on leave.
    pub(crate) fn set_shelf_hovered(&mut self, hovered: bool, cx: &mut Context<Self>) {
        if self.shelf_hovered == hovered {
            return;
        }
        self.shelf_hovered = hovered;
        if hovered {
            if let Some(deadline) = self.shelf_hide_at.take() {
                self.shelf_hover_paused_remaining =
                    Some(deadline.saturating_duration_since(Instant::now()));
            }
        } else if let Some(remaining) = self.shelf_hover_paused_remaining.take() {
            let delay = if matches!(
                self.shelf_outcome,
                Some(crate::drop_shelf::ShelfOutcome::Done { .. })
            ) {
                Duration::from_secs(5)
            } else {
                remaining
            };
            self.shelf_hide_at = Some(Instant::now() + delay);
        }
        cx.notify();
    }

    fn schedule_shelf_completion_hide(&mut self) {
        let delay = Duration::from_secs(5);
        if self.shelf_hovered {
            self.shelf_hide_at = None;
            self.shelf_hover_paused_remaining = Some(delay);
        } else {
            self.shelf_hover_paused_remaining = None;
            self.shelf_hide_at = Some(Instant::now() + delay);
        }
    }

    /// Pauses or resumes the shelf's active Xiaomi send, LocalSend send or
    /// LocalSend receive.
    pub(crate) fn shelf_toggle_pause(&mut self, cx: &mut Context<Self>) {
        let next = !self.shelf_paused;
        let mut toggled = false;
        if let Some(task_id) = self.shelf_local_task.clone() {
            if self.localsend.set_paused(&task_id, next) {
                toggled = true;
            }
        } else if self.shelf_task.is_some() {
            self.service.set_send_paused(next);
            toggled = true;
        } else if self
            .shelf_receive_session()
            .is_some_and(|session| session.state == "active")
        {
            self.localsend.set_receive_paused(next);
            toggled = true;
        }
        if toggled {
            self.shelf_paused = next;
            cx.notify();
        }
    }

    /// Whether the shelf's send is still in flight.
    pub(crate) fn shelf_sending(&self) -> bool {
        self.shelf_task.is_some() || self.shelf_local_task.is_some()
    }

    /// Whether the in-flight shelf send is a cancellable LocalSend task.
    pub(crate) fn shelf_local_sending(&self) -> bool {
        self.shelf_local_task.is_some()
    }

    /// Whether the shelf is anchored at the bottom edge (picker expands upward).
    pub(crate) fn shelf_is_bottom(&self) -> bool {
        self.settings.drop_shelf_placement().is_bottom()
    }

    /// Whether the shelf is currently shown only for position editing.
    pub(crate) fn shelf_placement_editing(&self) -> bool {
        self.shelf_placement_editing
    }

    /// Number of files staged in the shelf.
    pub(crate) fn shelf_files_len(&self) -> usize {
        self.shelf_files.len()
    }

    /// The files the staged capsule can hand to an external OLE drop target.
    pub(crate) fn shelf_files_for_drag(&self) -> Vec<std::path::PathBuf> {
        self.shelf_files.clone()
    }

    /// Whether the expanded device picker is open.
    pub(crate) fn shelf_expanded(&self) -> bool {
        self.shelf_expanded
    }

    /// Current shelf phase derived from real staging and service events.
    pub(crate) fn shelf_phase(&self) -> crate::drop_shelf::ShelfPhase {
        if self.shelf_receive_session().is_some() {
            return crate::drop_shelf::ShelfPhase::Receiving;
        }
        let drag = self.shelf_drag_over || crate::tray::drag_hot_active();
        crate::drop_shelf::shelf_phase(
            self.shelf_files.len(),
            drag,
            self.shelf_sending(),
            self.shelf_outcome.as_ref(),
        )
    }

    /// Whether the shelf is only an empty drag-preview and should disappear
    /// once the drag has left. Staged files, sends and outcomes keep it up.
    fn shelf_hover_is_transient(&self, hot_active: bool) -> bool {
        self.shelf_visible
            && self.shelf_files.is_empty()
            && !self.shelf_sending()
            && self.shelf_receive_session().is_none()
            && self.shelf_outcome.is_none()
            && !self.shelf_manual_open
            && !hot_active
            && !self.shelf_drag_over
    }

    /// The LocalSend receive session currently presented on the shelf:
    /// a pending request waiting for confirmation or an active transfer.
    pub(crate) fn shelf_receive_session(&self) -> Option<mc_localsend::server::SessionSnapshot> {
        self.localsend
            .sessions
            .iter()
            .find(|session| session.state == "pending" || session.state == "active")
            .cloned()
    }

    /// Progress `(received, total)` of the shelf's active receive session.
    pub(crate) fn shelf_receive_progress(&self) -> Option<(u64, u64)> {
        let session = self.shelf_receive_session()?;
        Some((session.received_bytes, session.total_size))
    }

    /// Accepts the pending request shown on the shelf.
    pub(crate) fn shelf_accept_receive(&mut self, session_id: &str, cx: &mut Context<Self>) {
        if self.localsend.accept(session_id) {
            self.shelf_paused = false;
            self.localsend.set_receive_paused(false);
            self.push_log(LogEntry::info("已接受 LocalSend 接收请求"));
            self.banner = Some(Banner::transient("正在接收文件", "已接受传输请求，正在保存"));
        }
        cx.notify();
    }

    /// Declines the pending request shown on the shelf.
    pub(crate) fn shelf_decline_receive(&mut self, session_id: &str, cx: &mut Context<Self>) {
        if self.localsend.decline(session_id) {
            self.push_log(LogEntry::warn("已拒绝 LocalSend 接收请求"));
            self.shelf_receive_shown = false;
            self.shelf_manual_open = false;
            self.shelf_outcome = None;
            self.shelf_paused = false;
            self.localsend.set_receive_paused(false);
            self.shelf_hide_at = Some(Instant::now() + Duration::from_millis(260));
        }
        cx.notify();
    }

    /// Closes the receive island once a session reached its terminal state.
    fn finish_localsend_receive_island(&mut self, session: &mc_localsend::server::SessionSnapshot) {
        self.shelf_receive_shown = false;
        self.shelf_manual_open = false;
        self.shelf_paused = false;
        self.localsend.set_receive_paused(false);
        if self.settings.localsend_auto_finish {
            self.shelf_outcome = None;
            self.shelf_hide_at = Some(Instant::now());
        } else if self.shelf_visible {
            let open_file = if session.files.len() == 1 {
                session
                    .files
                    .first()
                    .and_then(|file| file.saved_path.as_ref())
                    .map(std::path::PathBuf::from)
            } else {
                None
            };
            self.shelf_outcome = Some(crate::drop_shelf::ShelfOutcome::Done {
                summary: format!("已接收 {} 个文件", session.files.len()),
                open_file,
                sent: false,
            });
            self.schedule_shelf_completion_hide();
        }
    }

    /// Transient hint shown while sending or after a rejected drop.
    pub(crate) fn shelf_message(&self) -> Option<String> {
        self.shelf_message.clone()
    }

    /// Real LocalSend progress `(sent, total)` for the shelf's task.
    pub(crate) fn shelf_progress(&self) -> Option<(u64, u64)> {
        self.shelf_progress
    }

    /// Nearby LocalSend devices offered by the shelf picker.
    pub(crate) fn shelf_local_peers(&self) -> Vec<crate::localsend::Peer> {
        if !self.localsend.is_running() {
            return Vec::new();
        }
        self.localsend
            .peers
            .iter()
            .filter(|peer| !peer.offline())
            .cloned()
            .collect()
    }

    /// Surfaces a Xiaomi file receipt on the island. Consecutive arrivals in
    /// the same burst update one card; multiples keep the folder action.
    fn queue_xiaomi_receive_shelf(&mut self, path: &std::path::Path, name: String, bytes: u64) {
        if self.shelf_sending() || self.shelf_placement_editing || self.shelf_receive_shown {
            return;
        }
        let continuing = (self.shelf_visible || self.shelf_xiaomi_receive_pending)
            && matches!(
                self.shelf_outcome,
                Some(crate::drop_shelf::ShelfOutcome::Done { sent: false, .. })
            )
            && !self.shelf_xiaomi_receipts.is_empty();
        if !continuing {
            self.shelf_clear_state();
            self.shelf_xiaomi_receive_pending = true;
        }
        let path = path.to_path_buf();
        self.shelf_xiaomi_receipts
            .push((path.clone(), name, bytes));
        let (summary, open_file) = if self.shelf_xiaomi_receipts.len() == 1 {
            let (_, name, bytes) = &self.shelf_xiaomi_receipts[0];
            (
                format!("已接收 {name}（{}）", format_bytes(*bytes)),
                Some(path),
            )
        } else {
            let total: u64 = self
                .shelf_xiaomi_receipts
                .iter()
                .map(|(_, _, bytes)| *bytes)
                .sum();
            (
                format!(
                    "已接收 {} 个文件（{}）",
                    self.shelf_xiaomi_receipts.len(),
                    format_bytes(total)
                ),
                None,
            )
        };
        self.shelf_expanded = false;
        self.shelf_message = None;
        self.shelf_outcome = Some(crate::drop_shelf::ShelfOutcome::Done {
            summary,
            open_file,
            sent: false,
        });
        self.schedule_shelf_completion_hide();
    }

    /// Clears temporary shelf staging and send state without touching the window.
    fn shelf_clear_state(&mut self) {
        crate::shelf_drag_out::reset();
        self.shelf_files.clear();
        self.shelf_expanded = false;
        self.shelf_manual_open = false;
        self.shelf_xiaomi_receipts.clear();
        self.shelf_xiaomi_receive_pending = false;
        self.shelf_hovered = false;
        self.shelf_hover_paused_remaining = None;
        self.shelf_drag_over = false;
        self.shelf_drag_lost_at = None;
        self.shelf_last_target = None;
        self.shelf_local_last = None;
        self.shelf_local_task = None;
        self.shelf_progress = None;
        self.shelf_paused = false;
        self.service.set_send_paused(false);
        self.localsend.set_receive_paused(false);
        self.shelf_message = None;
        self.shelf_task = None;
        self.shelf_outcome = None;
        self.shelf_hide_at = None;
    }

    /// Places and shows the shelf window at the configured anchor.
    fn show_shelf_at_anchor(&mut self, cx: &mut Context<Self>) {
        let rows = self.shelf_peers().len() + self.shelf_local_peers().len();
        let desired = crate::drop_shelf::shelf_window_size(self.shelf_expanded, rows);
        if let Some(shelf) = self.shelf_window {
            let _ = shelf.update(cx, |_view, window, _cx| {
                window.resize(gpui::size(gpui::px(desired.0), gpui::px(desired.1)));
            });
        }
        self.shelf_applied_size = desired;
        crate::tray::position_shelf_window(
            self.settings.drop_shelf_placement(),
            self.shelf_expanded,
            rows,
        );
        crate::tray::show_shelf_window();
        self.shelf_visible = true;
        self.shelf_hide_at = None;
        self.shelf_drag_lost_at = None;
        crate::tray::notify_shelf_visibility(true);
    }

    /// Shows a preview capsule for dragging the island to a new position.
    pub(crate) fn begin_shelf_placement_editing(&mut self, cx: &mut Context<Self>) {
        if self.shelf_placement_editing || self.shelf_sending() {
            return;
        }
        self.shelf_placement_editing = true;
        self.shelf_clear_state();
        let collapsed = crate::drop_shelf::shelf_window_size(false, 0);
        if let Some(shelf) = self.shelf_window {
            let _ = shelf.update(cx, |_view, window, _cx| {
                window.resize(gpui::size(gpui::px(collapsed.0), gpui::px(collapsed.1)));
            });
        }
        self.shelf_applied_size = collapsed;
        self.shelf_reposition_pending = false;
        crate::tray::position_shelf_window(self.settings.drop_shelf_placement(), false, 0);
        crate::tray::show_shelf_window();
        self.shelf_visible = true;
        crate::tray::notify_shelf_visibility(true);
        cx.notify();
    }

    /// Saves the dragged window position and returns to hidden-until-dragged.
    pub(crate) fn save_shelf_placement_edit(&mut self, cx: &mut Context<Self>) {
        if !self.shelf_placement_editing {
            return;
        }
        let Some((x, y)) = crate::tray::current_shelf_placement() else {
            return;
        };
        self.settings.set_drop_shelf_placement(x, y);
        self.settings.save();
        crate::tray::end_shelf_drag();
        self.shelf_placement_editing = false;
        self.shelf_clear_state();
        crate::tray::hide_shelf_window();
        self.shelf_visible = false;
        self.shelf_reposition_pending = false;
        crate::tray::notify_shelf_visibility(false);
        crate::tray::configure_hotzone(self.settings.drop_shelf_placement());
        cx.notify();
    }

    /// Leaves placement editing without changing the saved position.
    pub(crate) fn cancel_shelf_placement_edit(&mut self, cx: &mut Context<Self>) {
        if !self.shelf_placement_editing {
            return;
        }
        crate::tray::end_shelf_drag();
        self.shelf_placement_editing = false;
        self.shelf_clear_state();
        crate::tray::hide_shelf_window();
        self.shelf_visible = false;
        self.shelf_reposition_pending = false;
        crate::tray::notify_shelf_visibility(false);
        cx.notify();
    }

    /// Starts a send only after the explicitly chosen identity is revalidated.
    pub(crate) fn shelf_send_files(
        &mut self,
        files: Vec<std::path::PathBuf>,
        target: &crate::drop_shelf::ShelfTarget,
        cx: &mut Context<Self>,
    ) -> Result<String, String> {
        if files.is_empty() {
            return Err("只能发送常规文件".to_owned());
        }
        if self.service.is_busy() {
            return Err("已有任务正在进行，请稍候再试".to_owned());
        }
        let Some(peer) = crate::drop_shelf::resolve_target(&self.peers, target).cloned() else {
            return Err("设备已离线、地址改变或身份不唯一，请重新选择设备".to_owned());
        };
        let count = files.len();
        let label = if count == 1 {
            files[0].file_name().map_or_else(
                || "文件".to_owned(),
                |name| name.to_string_lossy().into_owned(),
            )
        } else {
            format!("{count} 个文件")
        };
        self.pending_send_name.clone_from(&label);
        let Some(request_id) = self.service.send(&peer, files) else {
            return Err("发送失败：接收服务未启动或正忙".to_owned());
        };
        let message = format!("正在发送 {label} → {}…", peer.name);
        self.shelf_task = Some(request_id);
        self.shelf_local_task = None;
        self.shelf_last_target = Some(target.clone());
        self.shelf_local_last = None;
        self.shelf_progress = None;
        self.shelf_paused = false;
        self.service.set_send_paused(false);
        self.shelf_expanded = false;
        self.shelf_outcome = None;
        self.shelf_hide_at = None;
        self.shelf_message = Some(message.clone());
        self.log.push(LogEntry::info(format!(
            "正在发送 {label} 到 {}…",
            peer.name
        )));
        cx.notify();
        Ok(message)
    }

    /// Sends the staged shelf files to an explicitly chosen Xiaomi device.
    pub(crate) fn shelf_send_to_xiaomi(
        &mut self,
        target: crate::drop_shelf::ShelfTarget,
        cx: &mut Context<Self>,
    ) {
        self.shelf_expanded = false;
        let files = self.shelf_files.clone();
        if let Err(message) = self.shelf_send_files(files, &target, cx) {
            self.shelf_message = Some(message);
        }
        cx.notify();
    }

    /// Sends the staged shelf files to a LocalSend device with real progress
    /// events and cancellation.
    pub(crate) fn shelf_send_to_local(
        &mut self,
        peer: crate::localsend::Peer,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.shelf_files.is_empty() {
            self.shelf_message = Some("请先暂存要发送的文件".to_owned());
            cx.notify();
            return false;
        }
        if !self.localsend.is_running() {
            self.shelf_message = Some("LocalSend 协议未启用，请先在设置中开启".to_owned());
            cx.notify();
            return false;
        }
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let paths = self.shelf_files.clone();
        let count = paths.len();
        let name = peer.name().to_owned();
        let target = mc_localsend::sender::SendTarget {
            ip: peer.device.ip.clone(),
            port: peer.device.port,
            protocol: peer.device.protocol.clone(),
            fingerprint: (!peer.device.info.fingerprint.is_empty())
                .then(|| peer.device.info.fingerprint.clone()),
        };
        let Some(task_id) = self
            .localsend
            .send(peer.id(), name.clone(), target, paths, stamp)
        else {
            self.shelf_message = Some("无法启动 LocalSend 发送任务".to_owned());
            cx.notify();
            return false;
        };
        self.shelf_local_task = Some(task_id);
        self.shelf_local_last = Some(peer);
        self.shelf_last_target = None;
        self.shelf_task = None;
        self.shelf_outcome = None;
        self.shelf_progress = None;
        self.shelf_paused = false;
        self.shelf_expanded = false;
        self.shelf_hide_at = None;
        self.shelf_message = None;
        self.push_log(LogEntry::info(format!(
            "开始通过 LocalSend 向 {name} 发送 {count} 项"
        )));
        cx.notify();
        true
    }

    /// Applies real LocalSend progress for the shelf's correlated task.
    pub(crate) fn shelf_local_progress(
        &mut self,
        task_id: &str,
        sent_bytes: u64,
        total_bytes: u64,
    ) -> bool {
        if self.shelf_local_task.as_deref() == Some(task_id) {
            self.shelf_progress = Some((sent_bytes, total_bytes));
            true
        } else {
            false
        }
    }

    /// Applies a terminal LocalSend snapshot for the shelf's correlated task.
    pub(crate) fn shelf_local_finished(
        &mut self,
        task_id: &str,
        phase: &str,
        error: Option<&str>,
        target_name: &str,
    ) -> bool {
        if self.shelf_local_task.as_deref() != Some(task_id) {
            return false;
        }
        self.shelf_local_task = None;
        self.shelf_progress = None;
        self.shelf_paused = false;
        self.localsend.set_receive_paused(false);
        match phase {
            "completed" => {
                self.shelf_outcome = Some(crate::drop_shelf::ShelfOutcome::Done {
                    summary: format!("已发送到 {target_name}"),
                    open_file: None,
                    sent: true,
                });
                self.schedule_shelf_completion_hide();
            }
            "cancelled" => {
                self.shelf_clear_state();
                crate::tray::hide_shelf_window();
                self.shelf_visible = false;
                crate::tray::notify_shelf_visibility(false);
            }
            _ => {
                let error = error.unwrap_or("LocalSend 发送失败").to_owned();
                self.shelf_outcome = Some(crate::drop_shelf::ShelfOutcome::Failed(error));
                self.shelf_hide_at = None;
            }
        }
        true
    }

    /// Cancels the shelf's in-flight LocalSend task and clears temporary state.
    pub(crate) fn shelf_cancel(&mut self, cx: &mut Context<Self>) {
        if let Some(task_id) = self.shelf_local_task.take() {
            self.localsend.cancel(&task_id);
            self.push_log(LogEntry::warn("已取消悬浮岛的 LocalSend 传输"));
        }
        self.shelf_clear_state();
        crate::tray::hide_shelf_window();
        self.shelf_visible = false;
        crate::tray::notify_shelf_visibility(false);
        cx.notify();
    }

    /// Retries the shelf's last failed send, or reopens the device picker.
    pub(crate) fn shelf_retry(&mut self, cx: &mut Context<Self>) {
        if !matches!(
            self.shelf_outcome,
            Some(crate::drop_shelf::ShelfOutcome::Failed(_))
        ) || self.shelf_files.is_empty()
        {
            return;
        }
        self.shelf_outcome = None;
        self.shelf_task = None;
        self.shelf_local_task = None;
        self.shelf_progress = None;
        self.shelf_hide_at = None;
        self.shelf_message = None;
        if let Some(target) = self.shelf_last_target.clone() {
            let files = self.shelf_files.clone();
            if let Err(message) = self.shelf_send_files(files, &target, cx) {
                self.shelf_message = Some(message);
            }
        } else if let Some(peer) = self.shelf_local_last.clone() {
            self.shelf_send_to_local(peer, cx);
        } else {
            self.shelf_expanded = true;
        }
        cx.notify();
    }

    /// Opens the device picker under the capsule. Kept separate from the
    /// collapse control so a second click on "选择设备" never hides the list.
    pub(crate) fn shelf_toggle_choose(&mut self, cx: &mut Context<Self>) {
        if self.shelf_files.is_empty() || self.shelf_sending() {
            return;
        }
        if !self.shelf_expanded {
            self.shelf_expanded = true;
            if self.peers.is_empty() && !self.discovering && self.service.discover() {
                self.discovering = true;
            }
            if self.localsend.is_running() {
                self.localsend.refresh();
            }
            cx.notify();
        }
    }

    /// Collapses the island from the staged-state "收起" button and restores
    /// the initial empty state.
    pub(crate) fn shelf_collapse(&mut self, cx: &mut Context<Self>) {
        if self.shelf_placement_editing || self.shelf_sending() {
            return;
        }
        self.dismiss_shelf(cx);
    }

    /// Opens the native file picker from the manual shelf; the pick result is
    /// staged by the poll loop while the shelf is visible.
    pub(crate) fn shelf_pick_files(&mut self, cx: &mut Context<Self>) {
        self.pick_files();
        cx.notify();
    }

    /// Opens the single received file with its default app, or the receive
    /// directory for sends and multi-file receives.
    pub(crate) fn shelf_open_destination(&mut self) {
        if let Some(crate::drop_shelf::ShelfOutcome::Done {
            open_file: Some(path),
            ..
        }) = &self.shelf_outcome
            && path.exists()
        {
            let target = path.to_string_lossy().into_owned();
            self.push_log(LogEntry::info(format!("打开接收文件：{target}")));
            Self::open_external(&target);
            return;
        }
        self.open_inbox();
    }

    /// Stages dropped paths without touching widget notifications.
    fn shelf_stage_paths_raw(&mut self, paths: &[std::path::PathBuf]) -> bool {
        if self.shelf_sending() {
            self.shelf_message = Some("正在发送，请等待当前任务完成".to_owned());
            return false;
        }
        let files = mc_daemon::native_send::expand_send_paths(paths);
        if files.is_empty() {
            self.shelf_message = Some("未找到可发送的常规文件；原暂存文件未改变".to_owned());
            return false;
        }
        self.shelf_files = files;
        self.shelf_expanded = false;
        self.shelf_drag_over = false;
        self.shelf_drag_lost_at = None;
        self.shelf_last_target = None;
        self.shelf_local_last = None;
        self.shelf_task = None;
        self.shelf_local_task = None;
        self.shelf_outcome = None;
        self.shelf_progress = None;
        self.shelf_hide_at = None;
        self.shelf_message = None;
        true
    }

    /// Stages files dropped on the shelf window or on the drag hot-zone.
    pub(crate) fn shelf_receive_drop_paths(
        &mut self,
        paths: Vec<std::path::PathBuf>,
        cx: &mut Context<Self>,
    ) {
        if self.shelf_sending() {
            self.shelf_message = Some("正在发送，请等待当前任务完成".to_owned());
            cx.notify();
            return;
        }
        if matches!(
            self.shelf_outcome,
            Some(crate::drop_shelf::ShelfOutcome::Done { .. })
        ) {
            self.shelf_message = Some("已完成发送，小窗即将关闭".to_owned());
            cx.notify();
            return;
        }
        if self.shelf_stage_paths_raw(&paths) {
            if !self.shelf_visible || !crate::tray::is_shelf_window_visible() {
                self.show_shelf_at_anchor(cx);
            }
            if self.peers.is_empty() && !self.discovering && self.service.discover() {
                self.discovering = true;
            }
            cx.notify();
        } else {
            cx.notify();
        }
    }

    /// Tracks an internal file drag over the shelf window; leaving an empty
    /// dragging shelf starts the short hide grace timer in the poll loop.
    pub(crate) fn set_shelf_drag_over(&mut self, over: bool, cx: &mut Context<Self>) {
        if self.shelf_placement_editing
            || self.shelf_sending()
            || matches!(
                self.shelf_outcome,
                Some(crate::drop_shelf::ShelfOutcome::Done { .. })
            )
        {
            return;
        }
        if self.shelf_drag_over != over {
            self.shelf_drag_over = over;
            self.shelf_drag_lost_at = None;
            if over && !self.shelf_visible {
                self.show_shelf_at_anchor(cx);
            }
            cx.notify();
        }
    }

    /// Per-tick shelf housekeeping: wake from the drag hot-zone, stage files
    /// dropped there, resize/re-anchor the window and apply auto-hide timers.
    fn tick_shelf(&mut self, cx: &mut Context<Self>) -> bool {
        let mut changed = false;
        let reveal_finished = crate::tray::tick_shelf_reveal();
        if self.shelf_placement_editing {
            if reveal_finished {
                // The first reveal parks off-screen to reset DirectComposition.
                // Re-apply the saved spot before showing the editing preview.
                self.show_shelf_at_anchor(cx);
                changed = true;
            }
            changed |= crate::tray::advance_shelf_drag();
            return changed;
        }
        if reveal_finished {
            // First reveal finished its accent reset off-screen: bring the
            // hidden shelf to its anchor and show the rebuilt surface.
            self.show_shelf_at_anchor(cx);
            changed = true;
        }
        // Incoming LocalSend requests / active receives surface on the island
        // even when the shelf was hidden: the phone is pushing while the panel
        // is usually closed. A running outgoing send keeps the shelf until it
        // finishes, then the receive takes over.
        let receiving = self.shelf_receive_session().is_some();
        if receiving && !self.shelf_receive_shown && !self.shelf_sending() {
            self.shelf_receive_shown = true;
            self.shelf_clear_state();
            self.shelf_manual_open = true;
            self.show_shelf_at_anchor(cx);
            if self.peers.is_empty() && !self.discovering && self.service.discover() {
                self.discovering = true;
            }
            changed = true;
        }
        if !receiving && self.shelf_receive_shown {
            self.shelf_receive_shown = false;
            self.shelf_manual_open = false;
            self.shelf_paused = false;
            self.localsend.set_receive_paused(false);
            self.shelf_hide_at = Some(Instant::now() + Duration::from_millis(200));
            changed = true;
        }
        if crate::shelf_drag_out::take_completed() {
            // Explorer (or another OLE target) accepted the staged files.
            // Dismiss the island and restore its initial empty state.
            self.dismiss_shelf(cx);
            changed = true;
        }
        if crate::tray::take_shelf_close_request() {
            self.shelf_clear_state();
            crate::tray::hide_shelf_window();
            self.shelf_visible = false;
            crate::tray::notify_shelf_visibility(false);
            changed = true;
        }
        let shelf_visible = crate::tray::is_shelf_window_visible();
        if self.shelf_visible != shelf_visible {
            self.shelf_visible = shelf_visible;
            if !shelf_visible {
                self.shelf_hide_at = None;
                self.shelf_drag_lost_at = None;
            }
        }
        if crate::tray::take_shelf_show_request() {
            self.shelf_clear_state();
            self.shelf_manual_open = true;
            self.show_shelf_at_anchor(cx);
            if self.peers.is_empty() && !self.discovering && self.service.discover() {
                self.discovering = true;
            }
            changed = true;
        }
        if self.shelf_xiaomi_receive_pending {
            self.shelf_xiaomi_receive_pending = false;
            if !self.shelf_sending()
                && !self.shelf_placement_editing
                && !self.shelf_receive_shown
            {
                self.show_shelf_at_anchor(cx);
                changed = true;
            }
        }
        // Hot-zone wake: a file drag over the configured anchor's hot corner
        // shows the capsule in its dragging state.
        let hot_active = crate::tray::drag_hot_active();
        if hot_active && !self.shelf_hot_was_active && !self.shelf_sending() {
            self.shelf_clear_state();
            self.show_shelf_at_anchor(cx);
            if self.peers.is_empty() && !self.discovering && self.service.discover() {
                self.discovering = true;
            }
            changed = true;
        }
        self.shelf_hot_was_active = hot_active;
        if let Some(paths) = crate::tray::take_drag_hot_drop()
            && self.shelf_stage_paths_raw(&paths)
        {
            if !crate::tray::is_shelf_window_visible() {
                self.show_shelf_at_anchor(cx);
            }
            if self.peers.is_empty() && !self.discovering && self.service.discover() {
                self.discovering = true;
            }
            changed = true;
        }
        if crate::tray::take_shelf_release_request() && self.kept_panel_for_drag {
            // Let the OLE drop finish before restoring focus.
            self.reactivate_panel_at = Some(Instant::now() + Duration::from_millis(220));
        }
        if self
            .reactivate_panel_at
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            self.reactivate_panel_at = None;
            self.kept_panel_for_drag = false;
            if self.revealed && !self.closing {
                crate::tray::activate_panel_window();
            }
        }
        // A shelf shown for a hover, but with nothing staged, is transient.
        // Once the drag has left (or was cancelled), hide it after a short
        // grace period. The phase is already `Idle` here, so the grace timer
        // must not depend on it. Staged files, active sends and retryable
        // failures stay visible for their own controls and timers.
        let empty_after_drag = self.shelf_hover_is_transient(hot_active);
        if empty_after_drag {
            let deadline = *self
                .shelf_drag_lost_at
                .get_or_insert_with(|| Instant::now() + Duration::from_millis(120));
            if Instant::now() >= deadline {
                self.shelf_drag_lost_at = None;
                self.shelf_clear_state();
                crate::tray::hide_shelf_window();
                self.shelf_visible = false;
                crate::tray::notify_shelf_visibility(false);
                changed = true;
            }
        } else {
            self.shelf_drag_lost_at = None;
        }
        // Completion auto-hide, paused while the pointer rests on the shelf.
        if !self.shelf_hovered
            && self
                .shelf_hide_at
                .is_some_and(|deadline| Instant::now() >= deadline)
        {
            self.shelf_clear_state();
            crate::tray::hide_shelf_window();
            self.shelf_visible = false;
            crate::tray::notify_shelf_visibility(false);
            changed = true;
        }
        // Resize to fit the expanded picker / capsule and re-anchor once the
        // native resize has landed.
        let peers = self.shelf_peers().len() + self.shelf_local_peers().len();
        let desired = crate::drop_shelf::shelf_window_size(self.shelf_expanded, peers);
        if desired != self.shelf_applied_size {
            self.shelf_applied_size = desired;
            if let Some(shelf) = self.shelf_window {
                let _ = shelf.update(cx, |_view, window, _cx| {
                    window.resize(gpui::size(gpui::px(desired.0), gpui::px(desired.1)));
                });
            }
            self.shelf_reposition_pending = true;
            changed = true;
        }
        if self.shelf_reposition_pending && self.shelf_visible {
            crate::tray::position_shelf_window(
                self.settings.drop_shelf_placement(),
                self.shelf_expanded,
                peers,
            );
            self.shelf_reposition_pending = false;
        }
        if self.shelf_visible
            && let Some(shelf) = self.shelf_window
        {
            let _ = shelf.update(cx, |_shelf, _window, cx| cx.notify());
        }
        changed
    }

    /// Hides the quick-send shelf and clears its temporary state.
    pub(crate) fn dismiss_shelf(&mut self, cx: &mut Context<Self>) {
        self.shelf_placement_editing = false;
        self.shelf_clear_state();
        crate::tray::hide_shelf_window();
        self.shelf_visible = false;
        self.kept_panel_for_drag = false;
        crate::tray::notify_shelf_visibility(false);
        cx.notify();
    }

    /// Background poll loop that folds worker events into the view.
    ///
    /// 60ms rather than 150ms: the tray's show/hide requests are picked up
    /// here, and the open/close animations should start on the click, not a
    /// sixth of a second later. The tick only swaps two atomics and drains a
    /// usually-empty event queue. The timer is the executor's, not smol's, so
    /// a test clock can advance it.
    fn spawn_poller(&self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(POLL_INTERVAL).await;
                let _ = this.update(cx, |view, cx| {
                    if crate::tray::take_app_quit_request() {
                        crate::QUITTING.store(true, Ordering::SeqCst);
                        cx.quit();
                        return;
                    }
                    let mut changed = view.poll();
                    changed |= view.poll_local_clients(cx);
                    changed |= view.tick_shelf(cx);
                    crate::drag_hotzone::tick_interaction();
                    crate::tray::keep_surfaces_above_smooth();
                    changed |= view.advance_app_launches(cx);
                    changed |= view.reconcile_media_windows(cx);
                    changed |= view.tick_scrollbars(cx);
                    for activation in crate::tray::take_toast_activations() {
                        view.open_app_from_notification(activation, cx);
                        changed = true;
                    }
                    if let Some((tab, section)) = crate::screenshot::take_page_request() {
                        view.stage_screenshot(tab, section, cx);
                        changed = true;
                    }
                    if let Some(shelf) = crate::screenshot::take_shelf_request() {
                        view.stage_screenshot_shelf(shelf, cx);
                        changed = true;
                    }
                    if crate::screenshot::finished() {
                        crate::tray::hide_panel();
                        cx.quit();
                        return;
                    }
                    if crate::tray::take_show_request() {
                        // Position and size the window before revealing it.
                        crate::tray::position_panel_near(crate::tray::take_click_point());
                        crate::tray::show_panel_via_existing();
                        view.reveal();
                        changed = true;
                    }
                    if crate::tray::take_hide_request() {
                        view.auto_close_at = None;
                        crate::tray::hide_panel();
                        view.revealed = false;
                        changed = true;
                    }
                    if crate::tray::take_wake_request() {
                        view.handle_system_wake();
                        changed = true;
                    }
                    if crate::tray::take_flyout_discover_request()
                        && crate::tray::flyout_requested()
                        && view.peers.is_empty()
                        && !view.discovering
                        && view.service.discover()
                    {
                        view.discovering = true;
                    }
                    // Window creation reads RootView; defer until its update has ended.
                    cx.defer(crate::reconcile_flyout);
                    if changed {
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    /// Marks the panel as shown: the next frame starts the open animation.
    fn reveal(&mut self) {
        self.revealed = true;
        self.closing = false;
        self.reveal_epoch = self.reveal_epoch.wrapping_add(1);
        self.auto_close_at = None;
        self.kept_panel_for_drag = false;
        self.reactivate_panel_at = None;
    }

    /// Dismisses the panel with the close animation, then hides the window.
    ///
    /// A close already in flight is left alone, and a reveal that lands while
    /// the animation plays wins: the pending hide then does nothing.
    pub fn request_close(&mut self, cx: &mut Context<Self>) {
        self.auto_close_at = None;
        self.reactivate_panel_at = None;
        self.kept_panel_for_drag = false;
        if self.closing {
            return;
        }
        if !self.revealed {
            // The view already believes it is hidden; make sure Win32 agrees
            // so the panel can never be left visible with no way to dismiss.
            crate::tray::hide_panel();
            schedule_idle_working_set_trim();
            return;
        }
        if !crate::tray::animations_enabled() {
            crate::tray::hide_panel();
            self.revealed = false;
            schedule_idle_working_set_trim();
            cx.notify();
            return;
        }
        self.closing = true;
        self.close_epoch = self.close_epoch.wrapping_add(1);
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(CLOSE_ANIMATION).await;
            let _ = this.update(cx, |view, cx| {
                if view.closing {
                    crate::tray::hide_panel();
                    view.closing = false;
                    view.revealed = false;
                    schedule_idle_working_set_trim();
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Appends a log line both to the in-memory flyout and to the rotating log file.
    fn push_log(&mut self, entry: LogEntry) {
        let tag = match entry.level {
            ui::LogLevel::Info => "INFO",
            ui::LogLevel::Success => "OK",
            ui::LogLevel::Warn => "WARN",
            ui::LogLevel::Error => "ERROR",
        };
        crate::logger::write_line(tag, &entry.message);
        self.log.push(entry);
    }

    /// Monotonic seconds elapsed since this view was created (clock for `mc-core::clipboard`).
    fn now_secs(&self) -> f64 {
        self.clock_origin.elapsed().as_secs_f64()
    }

    /// Sorts `self.peers` keeping the pinned device first, then same-account
    /// peers, then phones before other computers.
    fn sort_peers_with_pin(&mut self) {
        let pinned = self.settings.pinned_did.as_deref();
        self.peers.sort_by(|a, b| {
            let a_pin = pinned.is_some_and(|p| p.eq_ignore_ascii_case(&a.did));
            let b_pin = pinned.is_some_and(|p| p.eq_ignore_ascii_case(&b.did));
            b_pin
                .cmp(&a_pin)
                .then_with(|| b.same_account.cmp(&a.same_account))
                .then_with(|| a.is_computer().cmp(&b.is_computer()))
                .then_with(|| a.name.cmp(&b.name))
                .then_with(|| a.did.cmp(&b.did))
        });
    }

    /// Toggles the pinned preferred device and persists to `settings.json`.
    fn toggle_pin_peer(&mut self, did: String, cx: &mut Context<Self>) {
        if self
            .settings
            .pinned_did
            .as_deref()
            .is_some_and(|p| p.eq_ignore_ascii_case(&did))
        {
            self.settings.pinned_did = None;
            self.push_log(LogEntry::info(format!("已取消首选设备 {did}")));
        } else {
            self.settings.pinned_did = Some(did.clone());
            self.push_log(LogEntry::info(format!("已固定首选设备 {did}")));
        }
        self.settings.save();
        self.sort_peers_with_pin();
        cx.notify();
    }

    /// Updates the advertised device name from the Settings input and restarts the service.
    fn apply_device_name(&mut self, raw: String, cx: &mut Context<Self>) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            self.banner = Some(Banner::error("本机广播名称不能为空"));
            cx.notify();
            return;
        }
        if trimmed == self.settings.device_name {
            return;
        }
        self.settings.device_name = trimmed.to_owned();
        self.settings.save();
        self.push_log(LogEntry::success(format!(
            "本机广播名称已更新为「{trimmed}」"
        )));
        self.banner = Some(Banner::transient(
            "已保存名称",
            format!("本机广播名称已改为「{trimmed}」，正在重启服务…"),
        ));
        self.restart_service();
        if self.localsend.is_running() {
            self.localsend.stop();
            self.start_localsend();
        }
        cx.notify();
    }

    /// Saves the dedicated LocalSend device alias and restarts the protocol.
    fn apply_localsend_alias(&mut self, raw: String, cx: &mut Context<Self>) {
        let trimmed = raw.trim().to_owned();
        if trimmed == self.settings.localsend_alias {
            return;
        }
        self.settings.localsend_alias = trimmed;
        self.settings.save();
        let effective = self.settings.localsend_device_name();
        self.push_log(LogEntry::success(format!(
            "LocalSend 设备名称已更新为「{effective}」"
        )));
        self.banner = Some(Banner::transient(
            "已保存 LocalSend 名称",
            format!("LocalSend 将以「{effective}」广播"),
        ));
        self.restart_localsend();
        cx.notify();
    }

    /// Validates and saves the LocalSend listen port, then restarts it.
    fn apply_localsend_port(&mut self, raw: String, cx: &mut Context<Self>) {
        let parsed = raw.trim().parse::<u16>();
        let port = parsed.ok().filter(|port| *port >= 1024);
        let Some(port) = port else {
            self.banner = Some(Banner::error("LocalSend 端口需为 1024–65535 的整数"));
            self.localsend_port_input.update(cx, |input, cx| {
                input.set_text(self.settings.localsend_port.to_string(), cx);
            });
            cx.notify();
            return;
        };
        if port == self.settings.localsend_port {
            return;
        }
        self.settings.localsend_port = port;
        self.settings.save();
        self.push_log(LogEntry::success(format!("LocalSend 端口已改为 {port}")));
        self.restart_localsend();
        cx.notify();
    }

    /// Validates and saves the optional LocalSend PIN (4–8 digits).
    fn apply_localsend_pin(&mut self, raw: String, cx: &mut Context<Self>) {
        let pin = raw.trim().to_owned();
        if !pin.is_empty()
            && (!(4..=8).contains(&pin.len()) || !pin.chars().all(|c| c.is_ascii_digit()))
        {
            self.banner = Some(Banner::error("LocalSend PIN 需为 4–8 位数字，或留空关闭"));
            self.localsend_pin_input.update(cx, |input, cx| {
                input.set_text(self.settings.localsend_pin.clone(), cx);
            });
            cx.notify();
            return;
        }
        if pin == self.settings.localsend_pin {
            return;
        }
        self.settings.localsend_pin = pin;
        self.settings.localsend_pin_enabled = if self.settings.localsend_pin.is_empty() {
            false
        } else {
            true
        };
        self.settings.save();
        self.sync_localsend_policy();
        self.push_log(LogEntry::info(if self.settings.localsend_pin_enabled {
            "LocalSend PIN 已设置"
        } else {
            "LocalSend PIN 已清除"
        }));
        cx.notify();
    }

    /// Probes a manually entered `IP:port` peer address and adds it to the device list.
    fn probe_manual_addr(&mut self, raw: String, connect_mesh: bool, cx: &mut Context<Self>) {
        let trimmed = raw.trim().to_owned();
        if trimmed.is_empty() {
            return;
        }
        self.manual_probe_connect_mesh = connect_mesh;
        let mut probed = false;
        if self.localsend.is_running() && self.localsend.probe(&trimmed) {
            self.push_log(LogEntry::info(format!(
                "正在探测 LocalSend 地址 {trimmed}…"
            )));
            probed = true;
        }
        if self.service.is_running() && self.service.probe_manual(trimmed.clone()) {
            self.push_log(LogEntry::info(format!("正在探测地址 {trimmed}…")));
            probed = true;
        }
        if !probed {
            self.banner = Some(Banner::error(
                "请先启动小米接收服务或 LocalSend 协议后再手动探测地址",
            ));
        }
        cx.notify();
    }

    /// Directory holding the LocalSend identity and temporary uploads.
    fn localsend_data_dir() -> std::path::PathBuf {
        Settings::path()
            .parent()
            .map_or_else(std::env::temp_dir, |dir| dir.join("localsend"))
    }

    /// Starts the LocalSend receiver and multicast discovery if not running.
    fn start_localsend(&mut self) -> bool {
        if self.localsend.is_running() {
            return true;
        }
        let config = mc_localsend::LocalSendConfig {
            device_name: self.settings.localsend_device_name(),
            device_model: self.settings.localsend_device_model.clone(),
            device_type: self.settings.localsend_device_type.clone(),
            inbox_dir: self.settings.inbox_dir(),
            data_dir: Self::localsend_data_dir(),
            port: self.settings.localsend_port,
            discovery: true,
            encrypt: self.settings.localsend_encrypt,
            pin: self.settings.localsend_pin(),
            verify_checksums: self.settings.localsend_verify_checksums,
            create_checksums: self.settings.localsend_create_checksums,
            auto_accept: None,
        };
        match self.localsend.start(&config) {
            Ok(port) => {
                self.sync_localsend_policy();
                let scheme = if self.settings.localsend_encrypt {
                    "HTTPS"
                } else {
                    "HTTP"
                };
                self.push_log(LogEntry::success(format!(
                    "LocalSend 协议已启动，{scheme} 端口 {port}"
                )));
                true
            }
            Err(error) => {
                self.localsend.error = Some(error.clone());
                self.push_log(LogEntry::error(format!("LocalSend 启动失败：{error}")));
                self.banner = Some(Banner::error(format!("LocalSend 启动失败：{error}")));
                false
            }
        }
    }

    /// Pushes the quick-save / PIN / checksum / inbox policy into the running
    /// LocalSend receiver. Identity settings (alias, model, type, port, HTTPS)
    /// require [`Self::restart_localsend`] instead.
    fn sync_localsend_policy(&mut self) {
        let mut favorites = std::collections::HashSet::new();
        for favorite in &self.settings.favorites {
            if favorite.protocol != "localsend" {
                continue;
            }
            let id = favorite.id.trim();
            if id.is_empty() {
                continue;
            }
            if id.starts_with("ip:") {
                favorites.insert(id.to_owned());
            } else {
                favorites.insert(id.to_ascii_uppercase());
                if !favorite.ip.is_empty() {
                    favorites.insert(crate::localsend::ip_match_key(&favorite.ip, favorite.port));
                }
            }
        }
        self.localsend
            .set_policy(crate::localsend::AutoAcceptPolicy {
                auto_save: self.settings.localsend_auto_save,
                favorites_only: self.settings.localsend_auto_save_favorites_only,
                favorites,
            });
        self.localsend.set_pin(self.settings.localsend_pin());
        self.localsend
            .set_verify_checksums(self.settings.localsend_verify_checksums);
        self.localsend
            .set_create_checksums(self.settings.localsend_create_checksums);
        self.localsend.set_inbox_dir(self.settings.inbox_dir());
    }

    /// Stable favorite id for a LocalSend peer: the uppercase fingerprint,
    /// falling back to the normalized `ip:<ip>:<port>` key.
    fn localsend_favorite_id(peer: &crate::localsend::Peer) -> String {
        let fingerprint = peer.device.info.fingerprint.trim();
        if fingerprint.is_empty() {
            crate::localsend::ip_match_key(&peer.device.ip, peer.device.port)
        } else {
            fingerprint.to_ascii_uppercase()
        }
    }

    /// Favorites or unfavorites a discovered LocalSend peer, persists the
    /// change and pushes the updated Quick Save policy into the receiver.
    fn toggle_favorite_local(&mut self, peer: &crate::localsend::Peer) {
        let id = Self::localsend_favorite_id(peer);
        let alias = peer.name().to_owned();
        let favorite = crate::settings::FavoriteDevice {
            id,
            protocol: "localsend".to_owned(),
            alias: alias.clone(),
            ip: crate::localsend::normalize_ip(&peer.device.ip),
            port: peer.device.port,
            added_ms: crate::settings::now_ms(),
        };
        let added = self.settings.toggle_favorite(favorite);
        self.settings.save();
        self.sync_localsend_policy();
        if added {
            self.push_log(LogEntry::success(format!("已收藏设备：{alias}")));
            self.banner = Some(Banner::transient("LocalSend", format!("已收藏设备：{alias}")));
        } else {
            self.push_log(LogEntry::info(format!("已取消收藏：{alias}")));
            self.banner = Some(Banner::transient("LocalSend", format!("已取消收藏：{alias}")));
        }
    }

    /// Removes a favorite by id and pushes the updated policy.
    fn remove_favorite_device(&mut self, favorite: &crate::settings::FavoriteDevice) {
        self.settings
            .favorites
            .retain(|existing| existing.id != favorite.id);
        self.settings.save();
        self.sync_localsend_policy();
        self.push_log(LogEntry::info(format!("已取消收藏：{}", favorite.alias)));
        self.banner = Some(Banner::transient(
            "LocalSend",
            format!("已取消收藏：{}", favorite.alias),
        ));
    }

    /// Restarts LocalSend after identity settings changed (keeps discovery
    /// and re-applies the policy).
    fn restart_localsend(&mut self) {
        if !self.settings.localsend {
            return;
        }
        self.stop_localsend();
        let _ = self.start_localsend();
    }

    /// Appends a row to the persisted transfer history when the user enabled
    /// "保存传输记录".
    fn record_transfer_history(
        &mut self,
        direction: &str,
        name: &str,
        size: u64,
        peer: &str,
        path: Option<String>,
    ) {
        if !self.settings.localsend_save_history {
            return;
        }
        self.settings.record_history(crate::settings::HistoryEntry {
            direction: direction.to_owned(),
            name: name.to_owned(),
            size,
            peer: peer.to_owned(),
            path,
            at_ms: crate::settings::now_ms(),
        });
        self.settings.save();
    }

    /// Stops the LocalSend receiver and discovery workers.
    fn stop_localsend(&mut self) {
        if self.localsend.is_running() {
            self.localsend.stop();
            self.push_log(LogEntry::warn("LocalSend 协议已停止"));
        }
        if self
            .radar_selected
            .as_deref()
            .is_some_and(|id| id.starts_with("ls:"))
        {
            self.radar_selected = None;
        }
    }

    /// Toggles the LocalSend protocol switch and persists the choice.
    fn toggle_localsend(&mut self, cx: &mut Context<Self>) {
        self.settings.localsend = !self.settings.localsend;
        if self.settings.localsend {
            self.start_localsend();
        } else {
            self.stop_localsend();
            self.localsend.error = None;
        }
        self.settings.save();
        cx.notify();
    }

    /// Switches the visible tab, remembering where the indicator slides from.
    fn switch_tab(&mut self, next: Tab, cx: &mut Context<Self>) {
        if next != self.tab {
            self.tab_previous = self.tab;
            self.tab = next;
            self.tab_epoch = self.tab_epoch.wrapping_add(1);
        }
        cx.notify();
    }

    /// Applies a notification preference change, mirrors the legacy style field
    /// and persists it immediately.
    fn update_notification_preferences(
        &mut self,
        update: impl FnOnce(&mut NotificationPreferences),
    ) {
        update(&mut self.settings.notification_prefs);
        self.settings.notification_prefs.duration_secs =
            self.settings.notification_prefs.effective_duration_secs();
        self.settings.notification_style = self.settings.notification_prefs.style;
        self.settings.save();
    }

    /// Adds an entry to the local Fluent notification center and, depending on
    /// the saved preferences, presents it as a floating Fluent toast or a
    /// Windows toast.
    fn record_local_notification(&mut self, record: NotificationRecord) {
        self.record_local_notification_with_sound(record, true);
    }

    /// Shared presentation funnel for every notification record.
    fn record_local_notification_with_sound(
        &mut self,
        record: NotificationRecord,
        allow_sound: bool,
    ) {
        let category = record.category;
        let prefs = self.settings.notification_prefs.clone();
        let show_popup = prefs.should_show_popup(category);
        self.notification_history.record(record.clone());
        if !show_popup {
            return;
        }
        if allow_sound && prefs.should_play_sound(category) {
            play_notification_sound(&prefs);
        }
        match prefs.style {
            NotificationStyle::Custom => {
                self.enqueue_notification_toast(record, prefs.effective_duration_secs());
            }
            NotificationStyle::System => {
                if let Some(NotificationAction::OpenPhoneApp {
                    peer_did,
                    peer_addr,
                    package_name,
                    app_name,
                }) = &record.action
                {
                    crate::tray::notify_phone_app(
                        &record.title,
                        &record.body,
                        Some(crate::tray::ToastActivation {
                            peer_did: peer_did.clone(),
                            peer_addr: peer_addr.clone(),
                            package_name: package_name.clone(),
                            app_name: app_name.clone(),
                        }),
                    );
                } else {
                    crate::tray::notify(&record.title, &record.body);
                }
            }
            NotificationStyle::Off => {}
        }
    }

    /// Queues or updates the floating Fluent notification outside the main window.
    fn enqueue_notification_toast(&mut self, record: NotificationRecord, duration_secs: u16) {
        let duration = Duration::from_secs(u64::from(duration_secs));
        if let Some(active) = self.notification_toast.as_mut()
            && active.record.id == record.id
        {
            active.record = record;
            active.remaining = duration;
            if !self.notification_toast_hovered {
                active.expires_at = Some(Instant::now() + duration);
            }
            return;
        }
        if let Some(queued) = self
            .notification_toast_queue
            .iter_mut()
            .find(|queued| queued.id == record.id)
        {
            *queued = record;
            return;
        }
        if self.notification_toast.is_none() {
            self.notification_toast = Some(ActiveNotificationToast::new(record, duration));
        } else {
            if self.notification_toast_queue.len() >= 16 {
                self.notification_toast_queue.pop_front();
            }
            self.notification_toast_queue.push_back(record);
        }
    }

    /// Shows the next queued notification, if the active slot is empty.
    fn show_next_notification_toast(&mut self) -> bool {
        if self.notification_toast.is_some() {
            return false;
        }
        let Some(record) = self.notification_toast_queue.pop_front() else {
            return false;
        };
        let duration = Duration::from_secs(u64::from(
            self.settings
                .notification_prefs
                .effective_duration_secs(),
        ));
        self.notification_toast = Some(ActiveNotificationToast::new(record, duration));
        self.notification_toast_hovered = false;
        true
    }

    /// Advances past the active notification and reveals the next queued one.
    fn advance_notification_toast(&mut self) {
        self.notification_toast = None;
        self.notification_toast_hovered = false;
        self.show_next_notification_toast();
    }

    /// Keeps the native notification window in step with the active toast.
    fn sync_notification_toast_window(&mut self) -> bool {
        let visible = self.notification_toast.is_some();
        if visible {
            if self.notification_toast_visible {
                return false;
            }
            if crate::tray::show_notification_window() {
                self.notification_toast_visible = true;
                return true;
            }
            false
        } else {
            if !self.notification_toast_visible {
                return false;
            }
            crate::tray::hide_notification_window();
            self.notification_toast_visible = false;
            true
        }
    }

    /// Per-tick timer, queue and native window reconciliation for the toast.
    fn tick_notification_toast(&mut self) -> bool {
        let mut changed = false;
        crate::tray::prewarm_notification_window();
        crate::tray::tick_notification_reveal();
        let now = Instant::now();
        if self
            .notification_toast
            .as_ref()
            .and_then(|toast| toast.expires_at)
            .is_some_and(|deadline| now >= deadline)
        {
            self.advance_notification_toast();
            changed = true;
        }
        if self.show_next_notification_toast() {
            changed = true;
        }
        if self.sync_notification_toast_window() {
            changed = true;
        }
        changed
    }

    /// Coalesces a received Xiaomi file into the pending receive notification batch.
    fn queue_received_file_notification(&mut self, path: String, filename: String, bytes: u64) {
        self.receive_notification_batch.push(
            ReceivedFileItem {
                path,
                filename,
                bytes,
            },
            self.now_secs(),
        );
    }

    /// Flushes a due Xiaomi file-receive notification batch.
    fn flush_receive_notifications(&mut self) -> bool {
        let now = self.now_secs();
        let mut changed = false;
        while let Some(batch) = self.receive_notification_batch.poll(now) {
            let record = NotificationRecord {
                id: batch.notification_id,
                category: NotificationCategory::FileReceive,
                title: batch.title,
                subtitle: None,
                body: format!("{}，已保存到接收目录", batch.body),
                time_label: now_clock_label(),
                success: true,
                unread: true,
                action: Some(NotificationAction::RevealFiles {
                    paths: batch.paths,
                    fallback_dir: batch.fallback_dir,
                }),
                approval: None,
            };
            self.record_local_notification_with_sound(record, !batch.is_update);
            changed = true;
        }
        changed
    }

    /// Snapshot consumed by the floating notification window.
    pub(crate) fn notification_toast_record(&self) -> Option<NotificationRecord> {
        self.notification_toast
            .as_ref()
            .map(|toast| toast.record.clone())
    }

    /// Pauses or resumes the active toast while the pointer is over it.
    pub(crate) fn set_notification_toast_hovered(
        &mut self,
        hovered: bool,
        cx: &mut Context<Self>,
    ) {
        if self.notification_toast_hovered == hovered {
            return;
        }
        self.notification_toast_hovered = hovered;
        let now = Instant::now();
        if let Some(toast) = self.notification_toast.as_mut() {
            if hovered {
                toast.pause(now);
            } else {
                toast.resume(now);
            }
        }
        cx.notify();
    }

    /// Dismisses the active toast and advances to the queued one.
    pub(crate) fn dismiss_notification_toast(&mut self, cx: &mut Context<Self>) {
        self.advance_notification_toast();
        self.sync_notification_toast_window();
        cx.notify();
    }

    /// Executes the active toast's action and advances the queue.
    pub(crate) fn activate_notification_toast(&mut self, cx: &mut Context<Self>) {
        let Some(active) = self.notification_toast.take() else {
            return;
        };
        let action = active.record.action;
        self.notification_toast_hovered = false;
        self.show_next_notification_toast();
        self.sync_notification_toast_window();
        if let Some(action) = action {
            let opens_main = matches!(
                action,
                NotificationAction::OpenTab { .. } | NotificationAction::ApproveTransfer { .. }
            );
            if matches!(action, NotificationAction::ApproveTransfer { .. }) {
                self.tab = Tab::Notifications;
            }
            self.run_notification_action(action, cx);
            if opens_main {
                crate::tray::show_panel();
            }
        }
        cx.notify();
    }

    /// Resolves a pending incoming file offer and updates its history card.
    fn respond_to_file_offer(&mut self, offer_id: u64, accept: bool, cx: &mut Context<Self>) {
        if self.service.respond_file_offer(offer_id, accept) {
            self.notification_history.resolve_approval(offer_id, accept);
            self.pending_approvals.retain(|item| item.offer_id != offer_id);
            let message = if accept {
                "已接受文件传输，正在准备接收…"
            } else {
                "已拒绝本次文件传输"
            };
            self.push_log(if accept {
                LogEntry::info(message)
            } else {
                LogEntry::warn(message)
            });
            self.banner = Some(Banner::transient("文件传输", message));
        } else {
            self.banner = Some(Banner::error("回应文件传输请求失败：接收服务未运行或请求已过期"));
            if !self.service.is_running() {
                self.pending_approvals.retain(|item| item.offer_id != offer_id);
            }
        }
        cx.notify();
    }

    /// Executes the click action attached to a local notification history card.
    fn run_notification_action(&mut self, action: NotificationAction, cx: &mut Context<Self>) {
        match action {
            NotificationAction::RevealFiles {
                paths,
                fallback_dir,
            } => {
                let fallback = std::path::PathBuf::from(fallback_dir);
                let target = paths
                    .first()
                    .map(std::path::PathBuf::from)
                    .unwrap_or_else(|| fallback.clone());
                crate::tray::reveal_in_explorer(&target, &fallback);
            }
            NotificationAction::OpenPhoneApp {
                peer_did,
                peer_addr,
                package_name,
                app_name,
            } => {
                self.open_app_from_notification(
                    crate::tray::ToastActivation {
                        peer_did,
                        peer_addr,
                        package_name,
                        app_name,
                    },
                    cx,
                );
            }
            NotificationAction::CopyClipboardText { text } => {
                match SystemPasteboard::new().write_text_local_only(&text) {
                    Ok(()) => {
                        self.banner = Some(Banner::transient("已复制", "剪贴板内容已写回本机"));
                        self.push_log(LogEntry::info("已从通知中心复制剪贴板内容"));
                    }
                    Err(error) => {
                        self.banner = Some(Banner::error(format!("复制失败：{error}")));
                    }
                }
            }
            NotificationAction::OpenTab { tab } => {
                let next = match tab.as_str() {
                    "clipboard" => Some(Tab::Clipboard),
                    "share" => Some(Tab::Share),
                    "transfers" => Some(Tab::Transfers),
                    "notifications" => Some(Tab::Notifications),
                    "desktop" => Some(Tab::Desktop),
                    "settings" => Some(Tab::Settings),
                    _ => None,
                };
                if let Some(next) = next {
                    self.switch_tab(next, cx);
                }
            }
            NotificationAction::ApproveTransfer { offer_id } => {
                if self.pending_approvals.iter().any(|item| item.offer_id == offer_id) {
                    self.banner = Some(Banner {
                        severity: ui::Severity::Warning,
                        title: Some("文件传输请求".to_owned()),
                        message: "请在通知卡片中点「接收」或「拒绝」完成确认".to_owned(),
                        action: None,
                        expires: None,
                    });
                }
            }
        }
        cx.notify();
    }

    /// Toggles the sidebar fold state, animating the width with a nonlinear
    /// ease when the OS allows motion.
    fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        let current = self.sidebar_transition.map_or_else(
            || {
                if self.settings.sidebar_collapsed {
                    64.0
                } else {
                    f32::from(self.settings.effective_sidebar_width())
                }
            },
            |transition| transition.to,
        );
        self.settings.sidebar_collapsed = !self.settings.sidebar_collapsed;
        self.settings.save();
        let target = if self.settings.sidebar_collapsed {
            64.0
        } else {
            f32::from(self.settings.effective_sidebar_width())
        };
        self.sidebar_transition_epoch = self.sidebar_transition_epoch.wrapping_add(1);
        let epoch = self.sidebar_transition_epoch;
        if crate::tray::animations_enabled() && (target - current).abs() > 0.5 {
            self.sidebar_transition = Some(SidebarTransition {
                from: current,
                to: target,
                epoch,
            });
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(SIDEBAR_ANIMATION + Duration::from_millis(10))
                    .await;
                let _ = this.update(cx, |view, cx| {
                    if view
                        .sidebar_transition
                        .is_some_and(|transition| transition.epoch == epoch)
                    {
                        view.sidebar_transition = None;
                        cx.notify();
                    }
                });
            })
            .detach();
        } else {
            self.sidebar_transition = None;
        }
        cx.notify();
    }

    #[cfg(test)]
    fn adjust_sidebar_width(&mut self, delta: f32) {
        if self.settings.sidebar_collapsed {
            return;
        }
        let width = (f32::from(self.settings.sidebar_width) + delta).clamp(64., 320.);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let width = width.round() as u16;
        if width != self.settings.sidebar_width {
            self.settings.sidebar_width = width;
        }
    }

    /// Sends the currently picked files to a discovered LocalSend device.
    fn send_to_local(&mut self, peer: crate::localsend::Peer, cx: &mut Context<Self>) {
        if self.picked.is_empty() {
            self.banner = Some(Banner::error("请先选择要发送的文件，再点击发送"));
            cx.notify();
            return;
        }
        if !self.localsend.is_running() {
            self.banner = Some(Banner::error(
                "LocalSend 协议未启用，请先在设置 → 协议中开启",
            ));
            cx.notify();
            return;
        }
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let paths = self.picked.clone();
        let count = paths.len();
        let name = peer.name().to_owned();
        let target = mc_localsend::sender::SendTarget {
            ip: peer.device.ip.clone(),
            port: peer.device.port,
            protocol: peer.device.protocol.clone(),
            fingerprint: (!peer.device.info.fingerprint.is_empty())
                .then(|| peer.device.info.fingerprint.clone()),
        };
        if let Some(task_id) = self
            .localsend
            .send(peer.id(), name.clone(), target, paths, stamp)
        {
            self.push_log(LogEntry::info(format!(
                "开始通过 LocalSend 向 {name} 发送 {count} 项（{task_id}）"
            )));
        } else {
            let message = "无法启动 LocalSend 发送任务".to_owned();
            self.localsend.note_peer_error(&peer.id(), message.clone());
            self.banner = Some(Banner::error(message));
        }
        cx.notify();
    }

    /// Drains LocalSend events, updates shell state and returns whether
    /// anything changed.
    fn poll_localsend(&mut self) -> bool {
        let events = self.localsend.drain();
        if events.is_empty() {
            return false;
        }
        for event in events {
            self.handle_localsend_event(event);
        }
        true
    }

    /// Applies one LocalSend event and feeds its user-visible outcome through
    /// the shared notification presentation funnel.
    fn handle_localsend_event(&mut self, event: LocalSendEvent) {
        self.localsend.apply(&event);
        match event {
                LocalSendEvent::Discovered(device) => {
                    if let Some((_, keys)) = self.refresh_localsend.as_mut() {
                        let key = device.key();
                        if !keys.contains(&key) {
                            keys.push(key);
                        }
                    }
                    self.push_log(LogEntry::info(format!(
                        "发现 LocalSend 设备：{}（{}:{}）",
                        device.info.alias, device.ip, device.port
                    )));
                }
                LocalSendEvent::Incoming(session) => {
                    let count = session.files.len();
                    let auto = self.localsend.policy().auto_save
                        && self.localsend.policy().accepts(&session.sender);
                    if auto {
                        self.push_log(LogEntry::info(format!(
                            "已自动接受来自 {} 的 LocalSend 传输请求（{count} 个文件）",
                            session.sender.alias
                        )));
                    } else {
                        self.push_log(LogEntry::info(format!(
                            "收到来自 {} 的 LocalSend 传输请求（{count} 个文件），等待确认",
                            session.sender.alias
                        )));
                    }
                    self.record_local_notification(NotificationRecord {
                        id: notification_uid("localsend-incoming"),
                        category: NotificationCategory::FileReceive,
                        title: if auto {
                            "正在接收文件".to_owned()
                        } else {
                            "收到文件传输请求".to_owned()
                        },
                        subtitle: Some(format!("LocalSend · {}", session.sender.alias)),
                        body: if auto {
                            format!("{} 正在发送 {count} 个文件", session.sender.alias)
                        } else {
                            format!(
                                "{} 想要发送 {count} 个文件，请到「文件传输」页接受或拒绝",
                                session.sender.alias
                            )
                        },
                        time_label: now_clock_label(),
                        success: true,
                        unread: true,
                        action: Some(NotificationAction::OpenTab {
                            tab: "transfers".to_owned(),
                        }),
                        approval: None,
                    });
                }
                LocalSendEvent::ReceiveUpdate(session) => {
                    let _ = session;
                }
                LocalSendEvent::ReceiveDone(session) => {
                    let mut history = Vec::new();
                    for file in &session.files {
                        let Some(saved_path) = &file.saved_path else {
                            continue;
                        };
                        let name = file
                            .saved_name
                            .clone()
                            .unwrap_or_else(|| file.file_name.clone());
                        history.push((name.clone(), file.size, saved_path.clone()));
                        if self.settings.localsend_save_history {
                            self.transfers.insert(
                                0,
                                Transfer {
                                    direction: Direction::Inbound,
                                    name: name.clone(),
                                    size: format_bytes(file.size),
                                    peer: Some(format!("{} · LocalSend", session.sender.alias)),
                                    path: Some(std::path::PathBuf::from(saved_path)),
                                },
                            );
                        }
                    }
                    for (name, size, saved_path) in history {
                        self.record_transfer_history(
                            "inbound",
                            &name,
                            size,
                            &format!("{} · LocalSend", session.sender.alias),
                            Some(saved_path),
                        );
                    }
                    self.transfers.truncate(50);
                    self.push_log(LogEntry::success(format!(
                        "已通过 LocalSend 接收来自 {} 的 {} 个文件",
                        session.sender.alias,
                        session.files.len()
                    )));
                    self.finish_localsend_receive_island(&session);
                    let saved_paths: Vec<String> = session
                        .files
                        .iter()
                        .filter_map(|file| file.saved_path.clone())
                        .collect();
                    let fallback_dir =
                        self.settings.inbox_dir().to_string_lossy().into_owned();
                    self.record_local_notification(NotificationRecord {
                        id: format!("localsend-received-{}", session.session_id),
                        category: NotificationCategory::FileReceive,
                        title: "已接收文件".to_owned(),
                        subtitle: Some(format!("LocalSend · {}", session.sender.alias)),
                        body: format!(
                            "{} 发来的 {} 个文件已保存到接收目录",
                            session.sender.alias,
                            session.files.len()
                        ),
                        time_label: now_clock_label(),
                        success: true,
                        unread: true,
                        action: Some(NotificationAction::RevealFiles {
                            paths: saved_paths,
                            fallback_dir,
                        }),
                        approval: None,
                    });
                }
                LocalSendEvent::ReceiveRemoved(_) => {}
                LocalSendEvent::SendUpdate { task_id, snapshot } => {
                    self.shelf_local_progress(&task_id, snapshot.sent_bytes, snapshot.total_bytes);
                }
                LocalSendEvent::SendFinished {
                    task_id,
                    snapshot,
                    local_paths,
                } => {
                    let shelf_task = self.shelf_local_task.as_deref() == Some(task_id.as_str());
                    let target_name = self
                        .localsend
                        .tasks
                        .iter()
                        .find(|task| task.id == task_id)
                        .map_or_else(
                            || "LocalSend 设备".to_owned(),
                            |task| task.target_name.clone(),
                        );
                    let completed = snapshot.phase == "completed";
                    if completed {
                        let size = format_bytes(snapshot.sent_bytes);
                        let label = local_paths
                            .first()
                            .and_then(|path| path.file_name())
                            .map_or_else(
                                || target_name.clone(),
                                |name| name.to_string_lossy().into_owned(),
                            );
                        if self.settings.localsend_save_history {
                            self.transfers.insert(
                                0,
                                Transfer {
                                    direction: Direction::Outbound,
                                    name: label.clone(),
                                    size: size.clone(),
                                    peer: Some(format!("{target_name} · LocalSend")),
                                    path: local_paths.first().cloned(),
                                },
                            );
                            self.transfers.truncate(50);
                        }
                        self.record_transfer_history(
                            "outbound",
                            &label,
                            snapshot.sent_bytes,
                            &format!("{target_name} · LocalSend"),
                            local_paths
                                .first()
                                .map(|path| path.to_string_lossy().into_owned()),
                        );
                        self.push_log(LogEntry::success(format!(
                            "LocalSend 已发送到 {target_name}（{}）",
                            snapshot.files.len()
                        )));
                        self.record_local_notification(NotificationRecord {
                            id: format!("localsend-sent-{task_id}"),
                            category: NotificationCategory::FileSend,
                            title: "发送完成".to_owned(),
                            subtitle: Some(format!("LocalSend · {target_name}")),
                            body: format!(
                                "已通过 LocalSend 发送到 {target_name} · {size}"
                            ),
                            time_label: now_clock_label(),
                            success: true,
                            unread: true,
                            action: Some(NotificationAction::OpenTab {
                                tab: "transfers".to_owned(),
                            }),
                            approval: None,
                        });
                    } else if snapshot.phase == "cancelled" {
                        self.push_log(LogEntry::warn(format!(
                            "已取消发送到 {target_name} 的 LocalSend 传输"
                        )));
                    } else {
                        let error = snapshot
                            .error
                            .clone()
                            .unwrap_or_else(|| "传输失败".to_owned());
                        self.push_log(LogEntry::error(format!(
                            "LocalSend 发送到 {target_name} 失败：{error}"
                        )));
                        self.record_local_notification(NotificationRecord {
                            id: notification_uid("localsend-send-failed"),
                            category: NotificationCategory::FileSend,
                            title: "发送失败".to_owned(),
                            subtitle: Some(format!("LocalSend · {target_name}")),
                            body: format!("发送到 {target_name} 失败：{error}"),
                            time_label: now_clock_label(),
                            success: false,
                            unread: true,
                            action: Some(NotificationAction::OpenTab {
                                tab: "transfers".to_owned(),
                            }),
                            approval: None,
                        });
                    }
                    if shelf_task {
                        self.shelf_local_finished(
                            &task_id,
                            &snapshot.phase,
                            snapshot.error.as_deref(),
                            &target_name,
                        );
                    }
                }
                LocalSendEvent::Log { level, message } => {
                    let entry = match level {
                        "error" => LogEntry::error(message),
                        "warn" => LogEntry::warn(message),
                        _ => LogEntry::info(message),
                    };
                    self.push_log(entry);
                }
        }
    }

    /// Evaluates `mc_core::clipboard::should_auto_connect` and initiates mesh connection when due.
    fn maybe_auto_connect_clipboard(&mut self) {
        let demand = match (self.settings.clipboard, self.settings.notification_sync) {
            (false, false) => ConnectionDemand::None,
            (true, false) => ConnectionDemand::ClipboardOnly,
            (false, true) => ConnectionDemand::NotificationOnly,
            (true, true) => ConnectionDemand::Both,
        };
        let cert_enrolled = self.account_name.is_some()
            && !self.account_hash.is_empty()
            && self.account_hash != "0000";
        let conditions = AutoConnectConditions {
            connection_demand: demand,
            service_running: self.service.is_running(),
            // The receiver Mesh is always paused for media. Mirror owns its
            // own 00150323 registration and clipboard bridge for the session,
            // so allowing the receiver to reconnect would create a competing
            // registration for the same DID and make HyperOS reject cast.
            mirror_open: self.media_session_active(),
            attempt: ConnectionAttempt {
                connecting: self.clipboard_connecting,
                user_disconnected: self.clipboard_user_disconnected,
            },
            account: AccountPrerequisites {
                use_account: self.settings.use_account,
                cert_enrolled,
            },
            service_link: ServiceLinkState {
                clipboard_active: self.mesh_synced,
                mesh_synced: self.mesh_synced,
            },
        };
        if !should_auto_connect(&self.clipboard_retry, &conditions, self.now_secs()) {
            return;
        }
        let mesh_peer = self
            .peers
            .iter()
            .find(|peer| peer.same_account && !peer.is_computer())
            .and_then(|peer| {
                format!("{}:{}", peer.ip, peer.port)
                    .parse::<std::net::SocketAddr>()
                    .ok()
            });
        if let Some(addr) = mesh_peer
            && self.service.connect_mesh(addr)
        {
            self.clipboard_connecting = true;
            self.clipboard_connect_started = Some(Instant::now());
            self.push_log(LogEntry::info(format!(
                "正在建立同账号剪贴板连接（{addr}）…"
            )));
        }
    }

    /// Manually connects the `00150323` clipboard mesh to the preferred same-account peer
    /// (or the address typed in the manual address box).
    fn manual_connect_clipboard(&mut self, cx: &mut Context<Self>) {
        if self.media_session_active() {
            self.banner = Some(Banner::transient(
                "投屏中",
                "剪贴板由投屏通道自动同步，退出投屏后可恢复独立连接",
            ));
            cx.notify();
            return;
        }
        if !self.service.is_running() {
            self.banner = Some(Banner::error("请先启动接收服务"));
            cx.notify();
            return;
        }
        self.clipboard_user_disconnected = false;
        self.clipboard_retry
            .apply(ClipboardRetryEvent::ManualConnect, self.now_secs());
        let manual = self.manual_addr_input.read(cx).text().trim().to_owned();
        if !manual.is_empty() {
            if let Ok(addr) = manual.parse::<std::net::SocketAddr>() {
                if self.service.connect_mesh(addr) {
                    self.clipboard_connecting = true;
                    self.clipboard_connect_started = Some(Instant::now());
                    self.push_log(LogEntry::info(format!("正在手动连接剪贴板 {addr}…")));
                }
                cx.notify();
                return;
            }
            self.probe_manual_addr(manual, true, cx);
            return;
        }
        let mesh_peer = self
            .peers
            .iter()
            .find(|peer| peer.same_account && !peer.is_computer())
            .or_else(|| self.peers.iter().find(|peer| peer.same_account))
            .and_then(|peer| {
                format!("{}:{}", peer.ip, peer.port)
                    .parse::<std::net::SocketAddr>()
                    .ok()
            });
        if let Some(addr) = mesh_peer {
            if self.service.connect_mesh(addr) {
                self.clipboard_connecting = true;
                self.clipboard_connect_started = Some(Instant::now());
                self.push_log(LogEntry::info(format!("正在连接同账号剪贴板 {addr}…")));
            }
        } else {
            self.banner = Some(Banner::error(
                "未发现同账号手机，请先刷新设备或填写手机 IP:端口",
            ));
        }
        cx.notify();
    }

    /// Manually disconnects the clipboard mesh and inhibits auto-reconnect until re-enabled.
    fn manual_disconnect_clipboard(&mut self, cx: &mut Context<Self>) {
        self.clipboard_user_disconnected = true;
        self.clipboard_connecting = false;
        self.clipboard_connect_started = None;
        self.mesh_synced = false;
        self.mesh_peer_did = None;
        let _ = self.service.disconnect_mesh();
        self.push_log(LogEntry::info("已手动断开跨设备剪贴板连接"));
        cx.notify();
    }

    /// Pauses the same-account Mesh while a mirror or phone-camera session is
    /// open, matching the macOS client. The phone's DevRepo can only hold one
    /// immutable device type per DID at a time: keeping the notification Mesh
    /// (`TYPE_PAD`) alive alongside the cast primary (`TYPE_COMPUTER`) makes
    /// HyperOS reject synergy or tear down the mirror when the type changes.
    /// Closing the last media window reconnects the Mesh and resubscribes
    /// notifications automatically.
    ///
    /// Always queue `DisconnectMesh`: an inbound phone link can exist even
    /// when the optimistic `mesh_synced` flag is false. Wait briefly after a
    /// successful command so the receiver's persisted offline transition
    /// reaches the phone before the camera/mirror primary starts handshaking.
    fn pause_mesh_for_media(&mut self) {
        if self.media_mesh_paused {
            return;
        }
        let was_active = self.mesh_synced || self.clipboard_connecting;
        let disconnect_sent = self.service.disconnect_mesh();
        if self.settings.notification_sync && !self.media_notifications_suspended {
            self.media_notifications_suspended = self.service.set_notification_sync(false);
        }
        self.media_mesh_paused = true;
        self.mesh_synced = false;
        self.mesh_peer_did = None;
        self.clipboard_connecting = false;
        self.clipboard_connect_started = None;
        if was_active {
            self.push_log(LogEntry::info(
                "投屏/相机期间已暂停接收端同步连接，结束后自动恢复",
            ));
        }
        if disconnect_sent {
            std::thread::sleep(Duration::from_millis(80));
        }
    }

    /// Whether a mirror, camera, app window or pending launch owns the media slot.
    fn media_session_active(&self) -> bool {
        !self.mirror_windows.is_empty()
            || !self.camera_windows.is_empty()
            || !self.pending_app_windows.is_empty()
            || self.app_windows_opening > 0
    }

    /// Periodic mDNS/unicast discovery is only safe while no same-account Mesh
    /// is synced, no outbound Mesh handshake is in flight, and no media primary
    /// owns the phone's DID route.
    fn mesh_discovery_due(&self, now: Instant) -> bool {
        !self.mesh_synced
            && !self.clipboard_connecting
            && !self.media_session_active()
            && !self.discovering
            && self
                .next_mesh_discovery_at
                .is_some_and(|deadline| now >= deadline)
    }

    /// After Windows wakes from sleep/hibernation, the phone may have switched
    /// networks or UDP ports while the old UDP session looks half-open. Tear
    /// down stale Mesh state, reset the reconnect window, and trigger discovery.
    fn handle_system_wake(&mut self) {
        if !self.service.is_running()
            || self.media_session_active()
            || self.clipboard_user_disconnected
            || !(self.settings.clipboard || self.settings.notification_sync)
        {
            return;
        }
        let _ = self.service.disconnect_mesh();
        self.mesh_synced = false;
        self.mesh_peer_did = None;
        self.clipboard_connecting = false;
        self.clipboard_connect_started = None;
        self.clipboard_retry
            .apply(ClipboardRetryEvent::PeerDisconnected, self.now_secs());
        if !self.discovering && self.service.discover() {
            self.discovering = true;
            self.next_mesh_discovery_at = Some(Instant::now() + Duration::from_secs(8));
        }
        self.push_log(LogEntry::info(
            "系统已从休眠唤醒，正在重新发现设备并恢复同步连接…",
        ));
    }

    /// Prunes closed mirror/camera windows and schedules clipboard resumption once all close.
    fn reconcile_media_windows(&mut self, cx: &mut Context<Self>) -> bool {
        self.mirror_windows
            .retain(|(_, handle)| handle.update(cx, |_, _, _| {}).is_ok());
        self.camera_windows
            .retain(|(_, handle)| handle.update(cx, |_, _, _| {}).is_ok());
        let any_open = !self.mirror_windows.is_empty() || !self.camera_windows.is_empty();
        // A direct app-window launch already owns a mirror session while it
        // waits for the phone to unlock; keep the clipboard mesh paused too.
        let any_media =
            any_open || !self.pending_app_windows.is_empty() || self.app_windows_opening > 0;
        MEDIA_ACTIVE.store(usize::from(any_media), Ordering::Release);
        if self.had_media_window && !any_media {
            self.had_media_window = false;
            if self.media_notifications_suspended && self.settings.notification_sync {
                self.media_notifications_suspended = false;
                if self.service.is_running() {
                    // Do not flip the type-14 clipboard Mesh into a PAD Mesh
                    // in place: HyperOS caches the device type per DID and an
                    // in-place change leaves the next media/cast offer at
                    // status 3. Take it down and let the next connection do a
                    // fresh PAD registration.
                    let _ = self.service.disconnect_mesh();
                    let _ = self.service.set_notification_sync(true);
                    std::thread::sleep(Duration::from_millis(80));
                }
                self.mesh_synced = false;
                self.mesh_peer_did = None;
                self.clipboard_connecting = false;
                self.clipboard_connect_started = None;
                self.push_log(LogEntry::info("投屏/相机窗口已关闭，正在恢复通知同步"));
            } else {
                self.media_notifications_suspended = false;
            }
            if self.media_mesh_paused {
                self.media_mesh_paused = false;
                self.clipboard_retry
                    .apply(ClipboardRetryEvent::ResumeAfterMirror, self.now_secs());
                self.push_log(LogEntry::info(
                    "投屏/相机窗口已关闭，即将恢复同账号同步连接与通知订阅",
                ));
            }
            schedule_idle_working_set_trim();
            return true;
        }
        self.had_media_window = any_media;
        if !any_media {
            self.maybe_auto_connect_clipboard();
        }
        false
    }

    fn build_mirror_options(&self, peer: &Peer) -> Option<mc_daemon::native_mirror::MirrorOptions> {
        let ip = peer.ip.parse::<std::net::IpAddr>().ok()?;
        let (identity, identity_bundle) = self.service.mirror_identity();
        let sync_clipboard = self.settings.clipboard
            && self.settings.use_account
            && identity_bundle.is_some()
            && self.service.is_running()
            && !self.clipboard_user_disconnected;
        let trust_pub = self
            .settings
            .windows_hello_unlock
            .then(|| crate::trust::load_public_key_pkcs1(&crate::trust::default_key_path()))
            .flatten();
        let hello_avail =
            self.settings.windows_hello_unlock && crate::trust::is_windows_hello_available();
        let reporting_service = self.service.event_reporter();
        Some(mc_daemon::native_mirror::MirrorOptions {
            identity,
            name: self.settings.device_name.clone(),
            peer: std::net::SocketAddr::new(ip, peer.port),
            identity_bundle,
            width: 1080,
            height: 2400,
            duration: None,
            trust_rsa_pub_pkcs1: trust_pub,
            touch_id_available: hello_avail,
            inbox_dir: Some(self.settings.inbox_dir()),
            on_file_received: Some(Arc::new(move |path, name, bytes| {
                reporting_service.report_received_file(path, name, bytes);
            })),
            sync_clipboard,
            // The GPUI host polls its own clipboard, so the mirror loop must not
            // import the macOS-only external clipboard command path.
            external_clipboard: false,
        })
    }

    fn current_app_display_scale(&self) -> AppDisplayScale {
        AppDisplayScale::parse(&self.settings.app_display_scale).unwrap_or_default()
    }

    /// Applies and persists mouse-wheel pixels per line to all open windows.
    fn set_mirror_wheel_lines(&mut self, pixels: u32, cx: &mut Context<Self>) {
        let pixels = pixels.clamp(
            mc_mirror::input::MIN_WHEEL_SWIPE_PIXELS_PER_LINE,
            mc_mirror::input::MAX_WHEEL_SWIPE_PIXELS_PER_LINE,
        );
        self.settings.mirror_wheel_pixels_per_line = pixels;
        self.mirror_wheel_pixels_per_line
            .store(pixels, Ordering::Relaxed);
        self.settings.save();
        self.mirror_wheel_input.update(cx, |input, cx| {
            input.set_text(pixels.to_string(), cx);
        });
    }

    /// Parses the wheel sensitivity input; invalid values revert.
    fn apply_mirror_wheel_input(&mut self, raw: String, cx: &mut Context<Self>) {
        match raw.trim().parse::<u32>() {
            Ok(requested) => {
                let pixels = requested.clamp(
                    mc_mirror::input::MIN_WHEEL_SWIPE_PIXELS_PER_LINE,
                    mc_mirror::input::MAX_WHEEL_SWIPE_PIXELS_PER_LINE,
                );
                self.set_mirror_wheel_lines(pixels, cx);
            }
            Err(_) => {
                let current = self.settings.mirror_wheel_pixels_per_line.to_string();
                self.mirror_wheel_input.update(cx, |input, cx| {
                    input.set_text(current, cx);
                });
                self.push_log(LogEntry::warn(
                    "滚轮速度需要输入 1–1024 的整数（手机像素/行）",
                ));
            }
        }
        cx.notify();
    }

    /// Applies and persists a 0–100 local mirror-volume percentage, updating
    /// open mirror windows and subscreens live through their shared atomic.
    fn set_mirror_volume_percent(&mut self, percent: u32, cx: &mut Context<Self>) {
        let max_percent = mirror_volume_percent(MAX_MIRROR_VOLUME);
        let percent = percent.min(max_percent);
        let volume = f32::from(u16::try_from(percent).unwrap_or(u16::MAX)) / 100.0;
        self.settings.mirror_default_volume = volume;
        self.mirror_default_volume
            .store(volume.to_bits(), Ordering::Relaxed);
        self.settings.save();
        self.mirror_volume_input.update(cx, |input, cx| {
            input.set_text(percent.to_string(), cx);
        });
    }

    /// Parses and applies the Settings volume input (`0`–`100`, optional `%`);
    /// invalid text reverts and is reported in the log.
    fn apply_mirror_volume_input(&mut self, raw: String, cx: &mut Context<Self>) {
        let cleaned = raw.trim().trim_end_matches('%').trim();
        let max_percent = mirror_volume_percent(MAX_MIRROR_VOLUME);
        match cleaned.parse::<u32>() {
            Ok(requested) => {
                if requested > max_percent {
                    self.push_log(LogEntry::warn(format!(
                        "音量超出范围，已限制为 {max_percent}%"
                    )));
                }
                self.set_mirror_volume_percent(requested, cx);
            }
            Err(_) => {
                let current = mirror_volume_percent(self.settings.effective_mirror_volume());
                self.mirror_volume_input.update(cx, |input, cx| {
                    input.set_text(current.to_string(), cx);
                });
                self.push_log(LogEntry::warn(format!(
                    "音量需要输入 0–{max_percent} 的整数百分比"
                )));
            }
        }
        cx.notify();
    }

    /// Checks whether the Windows OEM HEVC Video Extension is installed; if absent,
    /// surfaces a warning banner with a one-click Microsoft Store link and returns `false`.
    fn check_hevc_and_warn(&mut self, cx: &mut Context<Self>) -> bool {
        let available = crate::mirror::decoder::is_hevc_decoder_available();
        if !available {
            self.banner = Some(Banner::warning_with_action(
                "未安装 HEVC 视频扩展",
                "未检测到 Windows HEVC 解码器（OEM 扩展），若手机发送 HEVC 画面将无法解码。",
                "前往 Microsoft Store 安装",
                crate::mirror::decoder::HEVC_EXTENSION_STORE_URL,
            ));
            self.push_log(LogEntry::warn(
                "未检测到 Windows HEVC 视频扩展，请前往 Microsoft Store 安装 OEM HEVC 扩展",
            ));
            cx.notify();
        }
        available
    }

    /// Closes any open recent-apps picker window.
    fn close_app_pickers(&mut self, cx: &mut Context<Self>) {
        let handles = std::mem::take(&mut self.app_picker_windows);
        for (_, handle) in handles {
            let _ = handle.update(cx, |_, window, _| window.remove_window());
        }
    }

    /// Closes pickers just after the current effect cycle. A picker's own
    /// click/key listener is still updating its entity while it calls back into
    /// `start_app_window`, so closing the handle synchronously would re-enter
    /// that entity update.
    fn schedule_close_app_pickers(&mut self, cx: &mut Context<Self>) {
        if self.app_picker_windows.is_empty() {
            return;
        }
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(1))
                .await;
            let _ = this.update(cx, |this, cx| this.close_app_pickers(cx));
        })
        .detach();
    }

    /// Shows the compact recent-apps picker for「独立应用」without opening or
    /// raising the phone-screen mirror window (macOS `RecentAppsView` parity).
    /// Choosing an app later calls [`Self::start_app_window`], which uses a
    /// private hidden primary session or the already-open mirror as host.
    fn start_independent_app_picker(&mut self, peer: Peer, cx: &mut Context<Self>) {
        if let Some((_, handle)) = self
            .app_picker_windows
            .iter()
            .find(|(did, _)| did == &peer.did)
            && handle
                .update(cx, |_, window, _| window.activate_window())
                .is_ok()
        {
            return;
        }
        self.close_app_pickers(cx);
        let Some(options) = self.build_mirror_options(&peer) else {
            self.push_log(LogEntry::warn(format!(
                "无法打开独立应用选择器：{} 地址无效",
                peer.ip
            )));
            return;
        };
        let root = cx.weak_entity();
        let callback_peer = peer.clone();
        let on_open: crate::mirror::picker::OpenAppCallback =
            Rc::new(move |package, label, app: &mut gpui::App| {
                if let Some(root) = root.upgrade() {
                    let peer = callback_peer.clone();
                    root.update(app, |this, cx| {
                        this.start_app_window(peer.clone(), package.clone(), label.clone(), cx);
                    });
                }
            });
        let title = format!("独立应用 · {}", peer.name);
        let bounds = cx.primary_display().map_or_else(
            || {
                gpui::Bounds::new(
                    gpui::point(px(240.), px(180.)),
                    gpui::size(px(380.), px(430.)),
                )
            },
            |display| {
                let display = display.visible_bounds();
                gpui::Bounds::new(
                    gpui::point(
                        display.origin.x + (display.size.width - px(380.)) / 2.,
                        display.origin.y + (display.size.height - px(430.)) / 2.,
                    ),
                    gpui::size(px(380.), px(430.)),
                )
            },
        );
        let peer_name = peer.name.clone();
        let did = peer.did.clone();
        let opened = cx.open_window(
            gpui::WindowOptions {
                window_bounds: Some(gpui::WindowBounds::Windowed(bounds)),
                window_min_size: Some(gpui::size(px(340.), px(390.))),
                is_resizable: true,
                show: true,
                kind: gpui::WindowKind::Normal,
                titlebar: Some(gpui::TitlebarOptions {
                    title: Some(title.into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            move |_window, cx| {
                cx.new(|cx| {
                    crate::mirror::picker::AppPickerView::new(options, peer_name, on_open, cx)
                })
            },
        );
        cx.spawn(async move |this, cx| match opened.await {
            Ok(handle) => {
                let _ = this.update(cx, |this, cx| {
                    this.app_picker_windows
                        .retain(|(_, handle)| handle.update(cx, |_, _, _| {}).is_ok());
                    this.app_picker_windows.push((did.clone(), handle));
                    cx.notify();
                });
            }
            Err(error) => {
                let _ = this.update(cx, |this, cx| {
                    this.push_log(LogEntry::error(format!("无法打开独立应用选择器：{error}")));
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Opens the mirror window for a phone, or raises it when already open.
    ///
    /// With `open_app_picker`, the window also opens the recent-apps drawer so
    /// the device-card「独立应用」entry goes straight to choosing a phone app.
    /// The window owns the session: closing it tears the control channel down.
    fn start_mirror(&mut self, peer: Peer, open_app_picker: bool, cx: &mut Context<Self>) {
        if let Some((_, handle)) = self.mirror_windows.iter().find(|(did, _)| *did == peer.did)
            && handle
                .update(cx, |view, window, cx| {
                    window.activate_window();
                    if open_app_picker {
                        view.open_app_picker(cx);
                    }
                })
                .is_ok()
        {
            return;
        }
        let Some(options) = self.build_mirror_options(&peer) else {
            self.push_log(LogEntry::warn(format!("无法投屏到 {}：地址无效", peer.ip)));
            return;
        };
        let hevc_available = self.check_hevc_and_warn(cx);
        self.pause_mesh_for_media();
        let query_opts = options.clone();
        let session = crate::mirror::MirrorSession::start(
            options,
            gpui::size(420, 880),
            self.settings.mirror_default_volume,
        );
        let title = format!("投屏 · {}", peer.name);
        let config = crate::mirror::view::MirrorWindowConfig {
            title: title.clone(),
            peer_name: peer.name.clone(),
            initial_volume: self.settings.mirror_default_volume,
            wheel_pixels_per_line: Arc::clone(&self.mirror_wheel_pixels_per_line),
            default_volume: Arc::clone(&self.mirror_default_volume),
            inbox_dir: self.settings.inbox_dir(),
            is_app_window: false,
            display_scale: self.current_app_display_scale(),
            windows_hello_enabled: self.settings.windows_hello_unlock,
            hevc_available,
            query_options: Some(query_opts),
            on_scale_changed: Some(Arc::new(|scale: AppDisplayScale| {
                let mut s = Settings::load();
                s.app_display_scale = scale.as_str().to_owned();
                s.save();
            })),
            on_show_main: None,
        };
        let bounds = cx.primary_display().map_or_else(
            || {
                gpui::Bounds::new(
                    gpui::point(px(200.), px(200.)),
                    gpui::size(px(420.), px(950.)),
                )
            },
            |display| {
                let display = display.bounds();
                gpui::Bounds::new(
                    gpui::point(
                        display.origin.x + (display.size.width - px(420.)) / 2.,
                        display.origin.y + (display.size.height - px(950.)) / 2.,
                    ),
                    gpui::size(px(420.), px(950.)),
                )
            },
        );
        self.app_windows_opening += 1;
        let opened = cx.open_window(
            gpui::WindowOptions {
                window_bounds: Some(gpui::WindowBounds::Windowed(bounds)),
                window_min_size: Some(gpui::size(px(320.), px(540.))),
                is_resizable: true,
                show: true,
                kind: gpui::WindowKind::Normal,
                titlebar: Some(gpui::TitlebarOptions {
                    title: Some(title.into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            |_window, cx| {
                cx.new(|cx| crate::mirror::view::MirrorView::with_session(session, config, cx))
            },
        );
        cx.spawn(async move |this, cx| match opened.await {
            Ok(handle) => {
                let message = format!("正在连接 {} 投屏…", peer.name);
                let _ = this.update(cx, |this, cx| {
                    this.app_windows_opening = this.app_windows_opening.saturating_sub(1);
                    this.mirror_windows.push((peer.did.clone(), handle));
                    this.had_media_window = true;
                    this.push_log(LogEntry::info(message));
                    if open_app_picker {
                        let _ = handle.update(cx, |view, _window, cx| view.open_app_picker(cx));
                    }
                    cx.notify();
                });
            }
            Err(error) => {
                let message = format!("无法打开投屏窗口：{error}");
                let _ = this.update(cx, |this, cx| {
                    this.app_windows_opening = this.app_windows_opening.saturating_sub(1);
                    this.push_log(LogEntry::error(message));
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Opens an app-relay (empty `package`) or standalone app window directly for `peer`.
    ///
    /// The request is queued until the private primary mirror is streaming and
    /// the phone keyguard has cleared. Opening a subscreen earlier makes the
    /// phone show its lock screen (or the previous task for relay) instead of
    /// the requested app.
    fn start_app_window(
        &mut self,
        peer: Peer,
        package: String,
        app_label: String,
        cx: &mut Context<Self>,
    ) {
        // Choosing in (or otherwise launching after) the compact picker closes it.
        self.schedule_close_app_pickers(cx);
        // If the phone is already mirrored, route the app/relay request
        // through that primary session. Besides avoiding a second phone
        // mirror connection, its view already owns the keyguard/Windows Hello
        // flow and will open the subscreen once the phone is unlocked.
        let package_for_view = package.clone();
        let label_for_view = app_label.clone();
        if let Some((_, handle)) = self.mirror_windows.iter().find(|(key, _)| key == &peer.did)
            && handle
                .update(cx, |view, window, cx| {
                    window.activate_window();
                    view.request_subscreen(package_for_view, label_for_view, cx);
                })
                .is_ok()
        {
            return;
        }
        let Some(options) = self.build_mirror_options(&peer) else {
            self.push_log(LogEntry::warn(format!(
                "无法打开应用窗口：{} 地址无效",
                peer.ip
            )));
            return;
        };
        let hevc_available = self.check_hevc_and_warn(cx);
        self.pause_mesh_for_media();
        let scale = self.current_app_display_scale();
        let viewport = initial_app_viewport(scale);
        let primary = crate::mirror::MirrorSession::start(options, gpui::size(420, 880), 0.0);
        let link = primary.link();
        let Some(opener) = link.open_subscreen.clone() else {
            return;
        };
        let send = Arc::clone(&link.send);
        let volume = self.settings.mirror_default_volume;
        let host = primary.start_app_host(self.settings.windows_hello_unlock);
        static NEXT_LAUNCH_ID: AtomicU64 = AtomicU64::new(1);
        let launch_id = NEXT_LAUNCH_ID.fetch_add(1, Ordering::Relaxed);
        let label_preview = if app_label.is_empty() {
            "应用接力".to_owned()
        } else {
            app_label.clone()
        };
        let prompt_state = Arc::new(Mutex::new(
            crate::mirror::launch_prompt::LaunchPromptState {
                kind: crate::mirror::launch_prompt::LaunchPromptKind::WaitingUnlock,
                title: format!("正在打开 {label_preview}"),
                subtitle: peer.name.clone(),
                detail: "等待手机解锁…".to_owned(),
                can_trust_action: false,
                bound: false,
            },
        ));
        let pending = PendingAppWindow {
            launch_id,
            peer,
            package,
            app_label,
            primary,
            opener,
            send,
            host,
            viewport,
            scale,
            volume,
            fit: gpui::size(960, 640),
            hevc_available,
            started_at: Instant::now(),
            last_status_notice: None,
            cancelled: Arc::new(AtomicBool::new(false)),
            prompt_state,
            prompt_window: None,
            prompt_opening: false,
        };
        self.push_log(LogEntry::info(format!(
            "正在打开 {} 独立应用窗口，等待手机投屏就绪…",
            pending.label()
        )));
        self.pending_app_windows.push(pending);
        cx.notify();
    }

    /// Shows or updates the centered main-screen prompt for a pending app launch.
    fn show_pending_launch_prompt(
        &mut self,
        index: usize,
        state: crate::mirror::launch_prompt::LaunchPromptState,
        cx: &mut Context<Self>,
    ) {
        let Some(pending) = self.pending_app_windows.get_mut(index) else {
            return;
        };
        if let Ok(mut guard) = pending.prompt_state.lock() {
            *guard = state;
        }
        if let Some(handle) = pending.prompt_window.as_ref()
            && handle
                .update(cx, |view, window, cx| {
                    view.sync_from_shared();
                    window.activate_window();
                    cx.notify();
                })
                .is_ok()
        {
            return;
        }
        pending.prompt_window = None;
        if pending.prompt_opening {
            return;
        }
        pending.prompt_opening = true;
        let launch_id = pending.launch_id;
        let shared = Arc::clone(&pending.prompt_state);
        let send = Arc::clone(&pending.send);
        let host = Arc::clone(&pending.host);
        let cancelled = Arc::clone(&pending.cancelled);
        let hello_enabled = self.settings.windows_hello_unlock;
        let title = format!("MiConnectLite · {}", pending.label());
        let bounds = crate::mirror::launch_prompt::centered_bounds(cx);
        let on_trust: std::rc::Rc<dyn Fn(bool)> = std::rc::Rc::new(move |bound| {
            if !hello_enabled {
                return;
            }
            send(if bound {
                mc_daemon::native_mirror::MirrorInputCommand::TrustUnlock { unlock_ui: true }
            } else {
                mc_daemon::native_mirror::MirrorInputCommand::TrustBind { unlock_ui: true }
            });
            if let Ok(mut guard) = host.lock() {
                guard.authenticating = true;
            }
        });
        let on_cancel: std::rc::Rc<dyn Fn(&mut gpui::App)> = std::rc::Rc::new(move |_app| {
            cancelled.store(true, Ordering::Relaxed);
        });
        let opened = cx.open_window(
            gpui::WindowOptions {
                window_bounds: Some(gpui::WindowBounds::Windowed(bounds)),
                is_resizable: false,
                focus: true,
                show: true,
                kind: gpui::WindowKind::Normal,
                titlebar: Some(gpui::TitlebarOptions {
                    title: Some(title.into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            move |_window, cx| {
                cx.new(|_cx| {
                    crate::mirror::launch_prompt::AppLaunchPromptView::new(
                        shared,
                        Some(on_trust),
                        Some(on_cancel),
                    )
                })
            },
        );
        cx.spawn(async move |this, cx| {
            if let Ok(handle) = opened.await {
                let _ = this.update(cx, |this, cx| {
                    if let Some(pending) = this
                        .pending_app_windows
                        .iter_mut()
                        .find(|p| p.launch_id == launch_id)
                    {
                        pending.prompt_opening = false;
                        pending.prompt_window = Some(handle);
                        let _ = handle.update(cx, |view, window, cx| {
                            view.sync_from_shared();
                            window.activate_window();
                            cx.notify();
                        });
                    } else {
                        let _ = handle.update(cx, |_, window, _| window.remove_window());
                    }
                });
            }
        })
        .detach();
    }

    /// Surfaces a standalone-app launch failure prominently on the main screen
    /// (updating any existing launch prompt or opening a centered error prompt).
    fn show_launch_failure_prompt(
        &mut self,
        pending: PendingAppWindow,
        reason: &str,
        cx: &mut Context<Self>,
    ) {
        let label = pending.label();
        let title = format!("无法打开 {label}");
        self.banner = Some(Banner::error(format!("{title}：{reason}")));
        self.push_log(LogEntry::error(format!("独立应用窗口失败：{reason}")));

        let error_state = crate::mirror::launch_prompt::LaunchPromptState {
            kind: crate::mirror::launch_prompt::LaunchPromptKind::Error,
            title: title.clone(),
            subtitle: pending.peer.name.clone(),
            detail: reason.to_owned(),
            can_trust_action: false,
            bound: false,
        };
        if let Some(handle) = pending.prompt_window.as_ref()
            && handle
                .update(cx, |view, window, cx| {
                    view.set_state(error_state.clone());
                    window.activate_window();
                    cx.notify();
                })
                .is_ok()
        {
            return;
        }
        let shared = Arc::new(Mutex::new(error_state));
        let bounds = crate::mirror::launch_prompt::centered_bounds(cx);
        let opened = cx.open_window(
            gpui::WindowOptions {
                window_bounds: Some(gpui::WindowBounds::Windowed(bounds)),
                is_resizable: false,
                focus: true,
                show: true,
                kind: gpui::WindowKind::Normal,
                titlebar: Some(gpui::TitlebarOptions {
                    title: Some(format!("MiConnectLite · {title}").into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            move |_window, cx| {
                cx.new(|_cx| {
                    crate::mirror::launch_prompt::AppLaunchPromptView::new(shared, None, None)
                })
            },
        );
        cx.spawn(async move |_this, cx| {
            if let Ok(handle) = opened.await {
                let _ = handle.update(cx, |_, window, _| window.activate_window());
            }
        })
        .detach();
    }

    /// Advances queued direct app-window launches once their private primary
    /// session is streaming and the phone is unlocked.
    fn advance_app_launches(&mut self, cx: &mut Context<Self>) -> bool {
        if self.pending_app_windows.is_empty() {
            return false;
        }
        let now = Instant::now();
        let mut changed = false;
        let mut index = 0;
        while index < self.pending_app_windows.len() {
            if self.pending_app_windows[index]
                .cancelled
                .load(Ordering::Relaxed)
            {
                let pending = self.pending_app_windows.remove(index);
                if let Some(handle) = pending.prompt_window.as_ref() {
                    let _ = handle.update(cx, |_, window, _| window.remove_window());
                }
                self.push_log(LogEntry::info(format!("已取消打开 {}", pending.label())));
                changed = true;
                continue;
            }
            let status = self.pending_app_windows[index]
                .host
                .lock()
                .map(|guard| guard.clone())
                .unwrap_or_default();
            if let Some(reason) = status.stopped.clone() {
                let pending = self.pending_app_windows.remove(index);
                self.show_launch_failure_prompt(pending, &reason, cx);
                changed = true;
                continue;
            }
            if status.ready() {
                let pending = self.pending_app_windows.remove(index);
                if let Some(handle) = pending.prompt_window.as_ref() {
                    let _ = handle.update(cx, |_, window, _| window.remove_window());
                }
                if pending.last_status_notice.is_some()
                    && self
                        .banner
                        .as_ref()
                        .and_then(|banner| banner.title.as_deref())
                        == Some("等待手机解锁")
                {
                    self.banner = None;
                }
                match (pending.opener)(
                    pending.package.clone(),
                    pending.viewport,
                    pending.volume,
                    pending.fit,
                ) {
                    Ok(subscreen) => self.open_app_subscreen_window(pending, subscreen, cx),
                    Err(error) => {
                        self.banner = Some(Banner::error(format!("无法启动独立应用窗口：{error}")));
                        self.push_log(LogEntry::error(format!("独立应用窗口失败：{error}")));
                    }
                }
                changed = true;
                continue;
            }
            if status.authenticating || status.locked {
                let label = self.pending_app_windows[index].label();
                let peer_name = self.pending_app_windows[index].peer.name.clone();
                let hello_enabled = self.settings.windows_hello_unlock;
                let notice = if status.authenticating {
                    format!("正在等待 Windows Hello 解锁确认以打开 {label}…")
                } else if !status.message.is_empty() && status.message != "手机已锁屏" {
                    format!(
                        "手机处于锁屏状态（{}），解锁后将自动打开 {label}",
                        status.message
                    )
                } else if hello_enabled && !status.bound {
                    format!(
                        "手机处于锁屏状态，请解锁手机或点击下方按钮在手机上完成跨端解锁绑定后打开 {label}"
                    )
                } else {
                    format!("手机处于锁屏状态，请先解锁手机后继续打开 {label}")
                };
                if self.pending_app_windows[index]
                    .last_status_notice
                    .as_deref()
                    != Some(notice.as_str())
                {
                    self.pending_app_windows[index].last_status_notice = Some(notice.clone());
                    self.banner = Some(Banner {
                        severity: ui::Severity::Warning,
                        title: Some("等待手机解锁".to_owned()),
                        message: notice.clone(),
                        action: None,
                        expires: None,
                    });
                    self.push_log(LogEntry::info(notice.clone()));
                    self.show_pending_launch_prompt(
                        index,
                        crate::mirror::launch_prompt::LaunchPromptState {
                            kind: if status.authenticating {
                                crate::mirror::launch_prompt::LaunchPromptKind::Authenticating
                            } else {
                                crate::mirror::launch_prompt::LaunchPromptKind::WaitingUnlock
                            },
                            title: format!("正在打开 {label}"),
                            subtitle: peer_name,
                            detail: notice,
                            can_trust_action: hello_enabled
                                && status.locked
                                && !status.authenticating,
                            bound: status.bound,
                        },
                        cx,
                    );
                    changed = true;
                }
            }
            if now.duration_since(self.pending_app_windows[index].started_at)
                >= Duration::from_secs(25)
            {
                let pending = self.pending_app_windows.remove(index);
                let reason = if status.authenticating {
                    "等待 Windows Hello 解锁确认超时，请重试"
                } else if status.locked {
                    "手机仍处于锁屏状态，请先解锁手机；首次使用需先在手机上完成跨端解锁绑定"
                } else {
                    "等待手机投屏就绪超时，请确认手机已允许投屏并保持解锁"
                };
                self.show_launch_failure_prompt(pending, reason, cx);
                changed = true;
                continue;
            }
            index += 1;
        }
        changed
    }

    /// Creates the visible app window after its subscreen request succeeded.
    fn open_app_subscreen_window(
        &mut self,
        pending: PendingAppWindow,
        subscreen: crate::mirror::SubscreenSession,
        cx: &mut Context<Self>,
    ) {
        let PendingAppWindow {
            peer,
            app_label,
            primary,
            scale,
            volume,
            hevc_available,
            ..
        } = pending;
        let title = if app_label.is_empty() {
            format!("应用接力 · {}", peer.name)
        } else {
            format!("{app_label} · {}", peer.name)
        };
        let config = crate::mirror::view::MirrorWindowConfig {
            title: title.clone(),
            peer_name: peer.name.clone(),
            initial_volume: volume,
            wheel_pixels_per_line: Arc::clone(&self.mirror_wheel_pixels_per_line),
            default_volume: Arc::clone(&self.mirror_default_volume),
            inbox_dir: self.settings.inbox_dir(),
            is_app_window: true,
            display_scale: scale,
            windows_hello_enabled: self.settings.windows_hello_unlock,
            hevc_available,
            query_options: None,
            on_scale_changed: Some(Arc::new(|next_scale: AppDisplayScale| {
                let mut s = Settings::load();
                s.app_display_scale = next_scale.as_str().to_owned();
                s.save();
            })),
            on_show_main: None,
        };
        let bounds = gpui::Bounds::new(
            gpui::point(px(160.), px(120.)),
            gpui::size(
                px(crate::mirror::view::APP_WINDOW_WIDTH),
                px(crate::mirror::view::APP_WINDOW_HEIGHT),
            ),
        );
        let did = peer.did.clone();
        self.app_windows_opening += 1;
        let opened = cx.open_window(
            gpui::WindowOptions {
                window_bounds: Some(gpui::WindowBounds::Windowed(bounds)),
                window_min_size: Some(gpui::size(px(360.), px(360.))),
                is_resizable: true,
                show: true,
                kind: gpui::WindowKind::Normal,
                titlebar: Some(gpui::TitlebarOptions {
                    title: Some(title.into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            |_window, cx| {
                cx.new(|cx| {
                    crate::mirror::view::MirrorView::with_subscreen(
                        subscreen,
                        Some(primary),
                        config,
                        cx,
                    )
                })
            },
        );
        cx.spawn(async move |this, cx| match opened.await {
            Ok(handle) => {
                let _ = this.update(cx, |this, cx| {
                    this.app_windows_opening = this.app_windows_opening.saturating_sub(1);
                    this.mirror_windows.push((format!("app:{did}"), handle));
                    this.had_media_window = true;
                    this.push_log(LogEntry::info(format!(
                        "已打开独立应用窗口（{}）",
                        peer.name
                    )));
                    cx.notify();
                });
            }
            Err(error) => {
                let _ = this.update(cx, |this, cx| {
                    this.app_windows_opening = this.app_windows_opening.saturating_sub(1);
                    this.push_log(LogEntry::error(format!("无法创建独立应用窗口：{error}")));
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Handles clicking a synced Windows Toast phone notification by launching
    /// the corresponding phone application in a standalone window.
    fn open_app_from_notification(
        &mut self,
        activation: crate::tray::ToastActivation,
        cx: &mut Context<Self>,
    ) {
        if activation.package_name.is_empty() {
            return;
        }
        let target_peer = self
            .peers
            .iter()
            .find(|p| {
                !activation.peer_did.is_empty() && p.did.eq_ignore_ascii_case(&activation.peer_did)
            })
            .cloned()
            .or_else(|| {
                let addr = activation.peer_addr.parse::<std::net::SocketAddr>().ok()?;
                Some(Peer {
                    did: activation.peer_did.clone(),
                    name: "小米手机".to_owned(),
                    ip: addr.ip().to_string(),
                    port: addr.port(),
                    same_account: true,
                    device_type: None,
                    source: mc_core::peers::PeerSource::Connected,
                })
            })
            .or_else(|| {
                self.peers
                    .iter()
                    .find(|p| p.same_account && !p.is_computer())
                    .cloned()
            });
        if let Some(peer) = target_peer {
            self.start_app_window(peer, activation.package_name, activation.app_name, cx);
        } else {
            self.push_log(LogEntry::warn("点击通知打开应用失败：未找到目标同账号手机"));
        }
    }

    /// Opens the live native phone camera preview window for a same-account peer.
    fn start_camera(&mut self, peer: Peer, cx: &mut Context<Self>) {
        if let Some((_, handle)) = self.camera_windows.iter().find(|(did, _)| *did == peer.did)
            && handle
                .update(cx, |_, window, _| window.activate_window())
                .is_ok()
        {
            return;
        }
        if self.media_session_active() {
            self.banner = Some(Banner::error(
                "请先关闭妙享桌面或当前媒体窗口，再打开手机相机",
            ));
            cx.notify();
            return;
        }
        let Ok(ip) = peer.ip.parse::<std::net::IpAddr>() else {
            self.push_log(LogEntry::warn(format!(
                "无法打开手机相机：{} 地址无效",
                peer.ip
            )));
            return;
        };
        let (identity, Some(bundle)) = self.service.mirror_identity() else {
            self.banner = Some(Banner::error("手机相机需要登录同一小米账号并签发设备证书"));
            cx.notify();
            return;
        };
        let hevc_available = self.check_hevc_and_warn(cx);
        self.pause_mesh_for_media();
        let title = format!("手机相机 · {}", peer.name);
        let session = crate::camera::CameraSession::start(
            identity,
            self.settings.device_name.clone(),
            std::net::SocketAddr::new(ip, peer.port),
            bundle,
            gpui::size(960, 540),
        );
        let bounds = gpui::Bounds::new(
            gpui::point(px(180.), px(140.)),
            gpui::size(px(960.), px(600.)),
        );
        let view_title = title.clone();
        self.app_windows_opening += 1;
        let opened = cx.open_window(
            gpui::WindowOptions {
                window_bounds: Some(gpui::WindowBounds::Windowed(bounds)),
                window_min_size: Some(gpui::size(px(480.), px(360.))),
                is_resizable: true,
                show: true,
                kind: gpui::WindowKind::Normal,
                titlebar: Some(gpui::TitlebarOptions {
                    title: Some(title.into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            move |_window, cx| {
                cx.new(|cx| {
                    crate::camera::view::CameraView::with_session(
                        view_title,
                        session,
                        hevc_available,
                        cx,
                    )
                })
            },
        );
        cx.spawn(async move |this, cx| match opened.await {
            Ok(handle) => {
                let _ = this.update(cx, |this, cx| {
                    this.app_windows_opening = this.app_windows_opening.saturating_sub(1);
                    this.camera_windows.push((peer.did.clone(), handle));
                    this.had_media_window = true;
                    this.push_log(LogEntry::info(format!("正在连接 {} 手机相机…", peer.name)));
                    cx.notify();
                });
            }
            Err(error) => {
                let _ = this.update(cx, |this, cx| {
                    this.app_windows_opening = this.app_windows_opening.saturating_sub(1);
                    this.push_log(LogEntry::error(format!("无法打开手机相机窗口：{error}")));
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Starts the receiver with the current settings, logging the outcome.
    fn start_service(&mut self) {
        if !SERVICE_ENABLED.load(Ordering::SeqCst) {
            self.push_log(LogEntry::warn("接收服务已在测试中停用，未启动"));
            return;
        }
        self.receiver_desired = true;
        match self
            .service
            .start(crate::service::ServiceStartConfig {
                name: &self.settings.device_name,
                inbox: self.settings.inbox_dir(),
                clipboard: self.settings.clipboard,
                port: self.settings.listen_port,
                notification_sync: self.settings.notification_sync,
                use_account: self.settings.use_account,
                discoverable_by_everyone: self.settings.discoverable_by_everyone,
            }) {
            Ok(true) => {
                self.push_log(LogEntry::info("正在启动互传接收服务…"));
                self.clipboard_retry
                    .apply(ClipboardRetryEvent::ServiceStarted, self.now_secs());
                self.clipboard_connecting = false;
                self.clipboard_connect_started = None;
                self.mesh_synced = false;
                self.mesh_peer_did = None;
                if self.settings.windows_hello_unlock {
                    let pub_hex =
                        crate::trust::load_public_key_hex(&crate::trust::default_key_path());
                    let avail = crate::trust::is_windows_hello_available();
                    let _ = self.service.update_trust_capability(pub_hex, avail);
                }
                if self.settings.notification_sync {
                    self.notification_sync.state = "waiting_mesh".to_owned();
                }
                let _ = self
                    .service
                    .set_suppressed_notification_packages(self.local_clients.suppressed_packages());
                let require_approval = self
                    .settings
                    .notification_prefs
                    .transfer
                    .require_transfer_approval;
                let _ = self.service.set_transfer_approval(require_approval);
            }
            Ok(false) => {
                // A live worker already owns the receiver; never claim to have
                // started a second one.
            }
            Err(error) => self.push_log(LogEntry::error(format!("启动失败：{error}"))),
        }
    }

    /// Clears receiver-derived UI state after its worker has exited.
    fn reset_service_runtime(&mut self) {
        self.status = Status::Stopped;
        self.peers.clear();
        self.discovering = false;
        self.discovering_since = None;
        self.strict_peer_refresh = false;
        self.next_mesh_discovery_at = None;
        self.refresh_in_flight = false;
        self.refresh_started_at = None;
        self.refresh_pending_xiaomi = false;
        self.refresh_waits_xiaomi = false;
        self.refresh_xiaomi_count = None;
        self.refresh_waits_localsend = false;
        self.refresh_localsend = None;
        self.refresh_localsend_count = None;
        self.refresh_feedback = None;
        self.clipboard_connecting = false;
        self.clipboard_connect_started = None;
        self.mesh_synced = false;
        self.mesh_peer_did = None;
        self.did.clear();
        self.account_hash.clear();
        self.connected_peers.clear();
        self.notification_sync = NotificationSync::default();
    }

    /// Folds pending worker events into the view; returns whether it changed.
    fn poll(&mut self) -> bool {
        let mut changed = false;
        if self.poll_localsend() {
            changed = true;
        }
        // Close the LocalSend announce window and settle the manual refresh
        // once both protocols have answered (or the watchdog fires).
        if self
            .refresh_localsend
            .as_ref()
            .is_some_and(|(started, _)| started.elapsed() >= REFRESH_LOCALSEND_WINDOW)
        {
            let heard = self
                .refresh_localsend
                .take()
                .map(|(_, keys)| keys.len())
                .unwrap_or(0);
            self.refresh_localsend_count = Some(heard);
            changed = true;
        }
        if self.discovering {
            if self.discovering_since.is_none() {
                self.discovering_since = Some(Instant::now());
            }
        } else {
            self.discovering_since = None;
        }
        if self.refresh_ready() {
            let message = self.complete_refresh(false);
            self.push_log(LogEntry::info(message));
            changed = true;
        }
        if self.discovering
            && self
                .discovering_since
                .is_some_and(|since| since.elapsed() >= DISCOVERY_WATCHDOG)
        {
            self.discovering = false;
            self.discovering_since = None;
            if self.refresh_waits_xiaomi && self.refresh_xiaomi_count.is_none() {
                self.refresh_xiaomi_count = Some(self.peers.len());
            }
            self.push_log(LogEntry::warn(
                "小米设备发现超时，已保留当前设备列表；如仍缺失请检查手机与电脑是否在同一局域网",
            ));
            changed = true;
            if self.refresh_ready() {
                let message = self.complete_refresh(false);
                self.push_log(LogEntry::info(message));
            }
        }
        if self.refresh_in_flight
            && self
                .refresh_started_at
                .is_some_and(|started| started.elapsed() >= REFRESH_TIMEOUT)
        {
            let message = self.complete_refresh(true);
            self.push_log(LogEntry::warn(message));
            changed = true;
        }
        if self.banner.as_ref().is_some_and(Banner::expired) {
            self.banner = None;
            changed = true;
        }
        if PICK_DONE.swap(false, std::sync::atomic::Ordering::SeqCst) {
            let picked = PICK_RESULT.lock().ok().and_then(|mut guard| guard.take());
            match picked {
                Some(Some(dir)) => {
                    self.settings.inbox_dir = Some(dir.clone());
                    self.settings.save();
                    // Push the new inbox directory to the running receiver (and
                    // any active file-transfer channel) without restarting so
                    // the phone keeps its discovered UDP port.
                    if self.service.is_running()
                        && !self.service.set_inbox_dir(std::path::PathBuf::from(&dir))
                    {
                        self.push_log(LogEntry::warn(
                            "接收目录已保存，但未能热更新运行中的接收服务，请重启服务",
                        ));
                    }
                    self.localsend.set_inbox_dir(std::path::PathBuf::from(&dir));
                    self.push_log(LogEntry::success(format!("接收目录已改为 {dir}")));
                    changed = true;
                }
                Some(None) => {
                    self.log.push(LogEntry::warn("已取消选择接收目录"));
                    changed = true;
                }
                None => {}
            }
        }
        if SOUND_PICK_DONE.swap(false, std::sync::atomic::Ordering::SeqCst) {
            let picked = SOUND_PICK_RESULT.lock().ok().and_then(|mut guard| guard.take());
            match picked {
                Some(Some(path)) => {
                    self.settings.notification_prefs.sound =
                        mc_core::notification_center::NotificationSound::CustomFile(path.clone());
                    self.settings.save();
                    self.push_log(LogEntry::success(format!("通知提示音已改为 {path}")));
                    changed = true;
                }
                Some(None) => {
                    self.push_log(LogEntry::info("已取消选择通知提示音"));
                    changed = true;
                }
                None => {}
            }
        }
        if FILES_DONE.swap(false, std::sync::atomic::Ordering::SeqCst) {
            let picked = FILES_RESULT.lock().ok().and_then(|mut guard| guard.take());
            match picked {
                Some(picked) => changed |= self.accept_picked_files(picked),
                None => self.pending_tray_target = None,
            }
        }
        if UPDATE_DONE.swap(false, std::sync::atomic::Ordering::SeqCst) {
            let result = UPDATE_RESULT.lock().ok().and_then(|mut guard| guard.take());
            if let Some(result) = result {
                self.update_state = match result {
                    Ok(release) => {
                        if crate::update::is_newer(&release.tag, env!("CARGO_PKG_VERSION")) {
                            UpdateState::Available {
                                version: release.tag,
                                url: release.html_url,
                            }
                        } else {
                            UpdateState::UpToDate(release.tag)
                        }
                    }
                    Err(error) => UpdateState::Failed(error),
                };
                changed = true;
            }
        }
        for event in self.service.drain() {
            changed = true;
            match event {
                ServiceEvent::Started {
                    port,
                    did,
                    account_hash,
                } => {
                    self.status = Status::Running(port);
                    self.receiver_down = false;
                    self.receiver_restart_at = None;
                    self.receiver_restart_attempts = 0;
                    self.did = did;
                    self.account_hash = account_hash;
                    // The identity is registered by now, so the device list
                    // can fill itself in without waiting for a click.
                    if self.service.discover() {
                        self.discovering = true;
                        self.discovering_since = Some(Instant::now());
                    }
                    self.next_mesh_discovery_at = Some(Instant::now() + Duration::from_secs(8));
                    self.log
                        .push(LogEntry::success(format!("服务已启动，UDP 端口 {port}")));
                }
                ServiceEvent::Stopped => {
                    self.reset_service_runtime();
                    self.push_log(LogEntry::warn("服务已停止"));
                }
                ServiceEvent::WorkerError(error) => self.push_log(LogEntry::error(error)),
                ServiceEvent::FileTransferProgress(progress) => {
                    let finished = progress.percent >= 100
                        || (progress.total_bytes > 0
                            && progress.transferred_bytes >= progress.total_bytes);
                    if self.shelf_task.is_some_and(|request_id| {
                        progress.transfer_id == format!("tx-{request_id}")
                    }) && progress.total_bytes > 0
                    {
                        self.shelf_progress =
                            Some((progress.transferred_bytes, progress.total_bytes));
                    }
                    self.active_transfers
                        .retain(|item| item.transfer_id != progress.transfer_id);
                    if !finished {
                        self.active_transfers.insert(0, progress);
                        self.active_transfers.truncate(8);
                    }
                }
                ServiceEvent::FileTransferApprovalRequested {
                    offer_id,
                    peer_did,
                    sender_name,
                    file_count,
                    total_bytes,
                    summary,
                } => {
                    let sender = if sender_name.trim().is_empty() {
                        peer_did.clone()
                    } else {
                        sender_name.clone()
                    };
                    let title = format!("{sender} 请求发送文件");
                    let body = format!(
                        "{file_count} 个文件 · {} · {summary}",
                        format_bytes(total_bytes)
                    );
                    self.pending_approvals
                        .retain(|item| item.offer_id != offer_id);
                    self.pending_approvals.insert(
                        0,
                        PendingApproval {
                            offer_id,
                            peer_did,
                            sender_name,
                            file_count,
                            total_bytes,
                            summary,
                        },
                    );
                    self.pending_approvals.truncate(8);
                    self.record_local_notification(NotificationRecord {
                        id: format!("file-offer-{offer_id}"),
                        category: NotificationCategory::FileApproval,
                        title,
                        subtitle: Some("传输前确认".to_owned()),
                        body,
                        time_label: now_clock_label(),
                        success: false,
                        unread: true,
                        action: Some(NotificationAction::ApproveTransfer { offer_id }),
                        approval: Some(ApprovalState::Pending),
                    });
                }
                ServiceEvent::FileReceived { path, name, bytes } => {
                    let size = format_bytes(bytes);
                    let path_text = path.to_string_lossy().into_owned();
                    self.active_transfers.retain(|item| {
                        !(item.direction == TransferDirection::Receive && item.filename == name)
                    });
                    self.queue_xiaomi_receive_shelf(&path, name.clone(), bytes);
                    self.transfers.insert(
                        0,
                        Transfer {
                            direction: Direction::Inbound,
                            name: name.clone(),
                            size: size.clone(),
                            peer: None,
                            path: Some(path),
                        },
                    );
                    self.transfers.truncate(50);
                    self.push_log(LogEntry::success(format!("已接收 {name}（{size}）")));
                    self.queue_received_file_notification(path_text, name, bytes);
                }
                ServiceEvent::PeerConnected {
                    did,
                    same_account,
                    addr,
                    device_type: _,
                } => {
                    // The peer accepted a connection at the currently
                    // displayed endpoint for this DID. Remember it as
                    // connected so a later discovery refresh cannot replace
                    // that endpoint solely by DID.
                    if !self.peer_is_connected(&did) {
                        self.connected_peers.push(did.clone());
                    }
                    if let Some(peer) = self
                        .peers
                        .iter_mut()
                        .find(|peer| peer.did.eq_ignore_ascii_case(&did))
                    {
                        peer.source = mc_core::peers::PeerSource::Connected;
                    }
                    if let Ok(socket) = addr.parse::<std::net::SocketAddr>() {
                        let ip = socket.ip().to_string();
                        if let Some(peer) = self
                            .peers
                            .iter()
                            .find(|peer| peer.did.eq_ignore_ascii_case(&did))
                            && peer.ip != ip
                        {
                            self.service.forget_stale_did_ip(&did, &ip);
                        }
                        if same_account {
                            let _ = self.service.allow_peer_ip(socket.ip());
                        }
                    }
                    self.push_log(LogEntry::info(format!(
                        "设备已连接：{did}{}",
                        if same_account { "（同账号）" } else { "" }
                    )));
                    let peer_name = self
                        .peers
                        .iter()
                        .find(|peer| peer.did.eq_ignore_ascii_case(&did))
                        .map(|peer| peer.name.clone())
                        .unwrap_or_else(|| did.clone());
                    self.record_local_notification(NotificationRecord {
                        id: format!("peer-connected-{did}"),
                        category: NotificationCategory::Connection,
                        title: "设备已连接".to_owned(),
                        subtitle: if same_account {
                            Some("同一小米账号".to_owned())
                        } else {
                            None
                        },
                        body: format!("{peer_name} · {addr}"),
                        time_label: now_clock_label(),
                        success: true,
                        unread: true,
                        action: None,
                        approval: None,
                    });
                }
                ServiceEvent::PeerDisconnected { did } => {
                    self.connected_peers
                        .retain(|connected| !connected.eq_ignore_ascii_case(&did));
                    // Discovery can report unrelated devices (including this
                    // host's own stale ids). Only the peer that owns the live
                    // mesh may tear down clipboard/notification connection state.
                    let was_mesh_peer = self
                        .mesh_peer_did
                        .as_deref()
                        .is_some_and(|peer| peer.eq_ignore_ascii_case(&did));
                    if was_mesh_peer {
                        self.mesh_peer_did = None;
                        self.mesh_synced = false;
                        self.clipboard_connecting = false;
                        self.clipboard_connect_started = None;
                        self.clipboard_retry
                            .apply(ClipboardRetryEvent::PeerDisconnected, self.now_secs());
                    }
                    self.push_log(LogEntry::info(format!("设备已断开：{did}")));
                    let peer_name = self
                        .peers
                        .iter()
                        .find(|peer| peer.did.eq_ignore_ascii_case(&did))
                        .map(|peer| peer.name.clone())
                        .unwrap_or_else(|| did.clone());
                    self.record_local_notification(NotificationRecord {
                        id: format!("peer-disconnected-{did}"),
                        category: NotificationCategory::Connection,
                        title: "设备已断开".to_owned(),
                        subtitle: None,
                        body: peer_name,
                        time_label: now_clock_label(),
                        success: false,
                        unread: true,
                        action: None,
                        approval: None,
                    });
                }
                ServiceEvent::MeshSynced { did } => {
                    self.mesh_synced = true;
                    self.mesh_peer_did = Some(did.clone());
                    self.clipboard_connecting = false;
                    self.clipboard_connect_started = None;
                    self.clipboard_retry
                        .apply(ClipboardRetryEvent::ConnectSucceeded, self.now_secs());
                    if self.settings.notification_sync
                        && self.notification_sync.state == "waiting_mesh"
                    {
                        let next = NotificationSync {
                            state: "subscribing".to_owned(),
                            subscribed_count: 0,
                            message: String::new(),
                        };
                        if next != self.notification_sync {
                            self.notification_sync = next;
                            self.push_log(LogEntry::info("通知同步：正在向手机申请通知同步…"));
                        }
                    }
                    self.push_log(LogEntry::success(format!("同账号 Mesh 已同步：{did}")));
                }
                ServiceEvent::ClipboardFailed { error } => {
                    self.clipboard_connecting = false;
                    self.clipboard_connect_started = None;
                    self.mesh_synced = false;
                    self.mesh_peer_did = None;
                    self.clipboard_retry
                        .apply(ClipboardRetryEvent::ConnectFailed, self.now_secs());
                    self.push_log(LogEntry::warn(format!("剪贴板连接失败：{error}")));
                }
                ServiceEvent::PeersDiscovered { peers } => {
                    // Keep manually confirmed / connected endpoints, and never
                    // blank the list when a round comes back empty.
                    let strict = std::mem::take(&mut self.strict_peer_refresh);
                    let peers = mc_core::peers::overlay_verified_peers(peers, &self.peers);
                    let count = peers.len();
                    self.peers = peers;
                    self.sort_peers_with_pin();
                    self.discovering = false;
                    self.discovering_since = None;
                    self.push_log(LogEntry::info(format!("发现 {count} 台附近设备")));
                    self.maybe_auto_connect_clipboard();
                    self.next_mesh_discovery_at = Some(Instant::now() + Duration::from_secs(8));
                    if strict {
                        self.refresh_xiaomi_count = Some(count);
                    }
                    if self.refresh_pending_xiaomi && self.service.is_running() {
                        self.refresh_pending_xiaomi = false;
                        if self.service.discover_strict() {
                            self.strict_peer_refresh = true;
                            self.discovering = true;
                            self.discovering_since = Some(Instant::now());
                        } else if self.refresh_waits_xiaomi && self.refresh_xiaomi_count.is_none()
                        {
                            // Could not start the queued round: settle with
                            // the current list so the UI never hangs on
                            // “正在刷新…”.
                            self.refresh_xiaomi_count = Some(count);
                        }
                    }
                    if self.refresh_ready() {
                        let message = self.complete_refresh(false);
                        self.push_log(LogEntry::info(message));
                    }
                }
                ServiceEvent::ManualPeerProbed { peer, error } => {
                    if let Some(peer) = peer {
                        let addr = format!("{}:{}", peer.ip, peer.port);
                        let label = peer.name.clone();
                        if let Some(existing) = self
                            .peers
                            .iter_mut()
                            .find(|p| p.did.eq_ignore_ascii_case(&peer.did))
                        {
                            *existing = peer.clone();
                        } else {
                            self.peers.push(peer.clone());
                        }
                        self.sort_peers_with_pin();
                        self.banner = Some(Banner::transient(
                            "已连接设备",
                            format!("{label}（{addr}）"),
                        ));
                        self.push_log(LogEntry::success(format!(
                            "手动探测成功：{label}（{addr}）"
                        )));
                        if self.manual_probe_connect_mesh
                            && let Ok(sock) = addr.parse::<std::net::SocketAddr>()
                        {
                            self.clipboard_user_disconnected = false;
                            if self.service.connect_mesh(sock) {
                                self.clipboard_connecting = true;
                                self.clipboard_connect_started = Some(Instant::now());
                            }
                        }
                    } else if let Some(err) = error {
                        self.banner = Some(Banner::error(err.clone()));
                        self.push_log(LogEntry::error(err));
                    }
                    self.manual_probe_connect_mesh = false;
                }
                ServiceEvent::SendFinished {
                    request_id,
                    files,
                    bytes,
                    peer,
                } => {
                    let size = format_bytes(bytes);
                    let label = if files == 1 {
                        self.pending_send_name.clone()
                    } else {
                        format!("{files} 个文件")
                    };
                    let summary = format!("已发送 {label} → {peer} · {size}");
                    self.transfers.insert(
                        0,
                        Transfer {
                            direction: Direction::Outbound,
                            name: label.clone(),
                            size: size.clone(),
                            peer: Some(peer.clone()),
                            path: None,
                        },
                    );
                    self.transfers.truncate(50);
                    if self.shelf_task == Some(request_id) {
                        self.shelf_task = None;
                        self.shelf_message = None;
                        self.shelf_progress = None;
                        self.shelf_paused = false;
                        self.service.set_send_paused(false);
                        self.shelf_outcome = Some(crate::drop_shelf::ShelfOutcome::Done {
                            summary: summary.clone(),
                            open_file: None,
                            sent: true,
                        });
                        self.schedule_shelf_completion_hide();
                    }
                    self.pending_send_name.clear();
                    self.active_transfers.retain(|item| {
                        !(item.direction == TransferDirection::Send
                            && item.transfer_id == format!("tx-{request_id}"))
                    });
                    self.record_local_notification(NotificationRecord {
                        id: notification_uid("file-sent"),
                        category: NotificationCategory::FileSend,
                        title: "已发送".to_owned(),
                        subtitle: None,
                        body: format!("{label} → {peer} · {size}"),
                        time_label: now_clock_label(),
                        success: true,
                        unread: true,
                        action: None,
                        approval: None,
                    });
                    self.push_log(LogEntry::success(format!(
                        "已发送 {label} 到 {peer}（{size}）"
                    )));
                }
                ServiceEvent::SendFailed { request_id, error } => {
                    if self.shelf_task == Some(request_id) {
                        self.shelf_task = None;
                        self.shelf_message = None;
                        self.shelf_progress = None;
                        self.shelf_paused = false;
                        self.service.set_send_paused(false);
                        self.shelf_outcome =
                            Some(crate::drop_shelf::ShelfOutcome::Failed(error.clone()));
                    }
                    self.pending_send_name.clear();
                    self.record_local_notification(NotificationRecord {
                        id: notification_uid("file-send-failed"),
                        category: NotificationCategory::FileSend,
                        title: "发送失败".to_owned(),
                        subtitle: None,
                        body: error.clone(),
                        time_label: now_clock_label(),
                        success: false,
                        unread: true,
                        action: Some(NotificationAction::OpenTab {
                            tab: "transfers".to_owned(),
                        }),
                        approval: None,
                    });
                    self.push_log(LogEntry::error(error));
                }
                ServiceEvent::PhoneNotification {
                    peer_did,
                    peer_addr,
                    package_name,
                    app_name,
                    device_name,
                    title,
                    content,
                    verify_code,
                } => {
                    let copied = verify_code.as_deref().and_then(|code| {
                        // When clipboard sync is enabled, `receive_probe` has
                        // already written `code` via `apply_local_text_without_echo`
                        // (with the local-only marker and echo suppression).
                        // Writing a second time on the UI thread would contend
                        // with the worker for Win32 `OpenClipboard`.
                        if self.settings.clipboard {
                            Some(code)
                        } else {
                            SystemPasteboard::new()
                                .write_text_local_only(code)
                                .ok()
                                .map(|()| code)
                        }
                    });
                    let toast_title = if device_name.is_empty() {
                        app_name.clone()
                    } else {
                        format!("{app_name} · {device_name}")
                    };
                    let mut toast_body = if title.is_empty() {
                        content.clone()
                    } else {
                        format!("{title}\n{content}")
                    };
                    if let Some(code) = copied {
                        self.push_clipboard_log(
                            ClipboardDirection::Incoming,
                            "短信验证码已自动复制",
                            code,
                        );
                        toast_body.push_str(&format!("\n验证码 {code} 已复制到剪贴板"));
                        self.banner = Some(Banner::transient(
                            &app_name,
                            format!("验证码 {code} 已复制到剪贴板"),
                        ));
                    }
                    let activation =
                        (!package_name.is_empty()).then(|| crate::tray::ToastActivation {
                            peer_did: peer_did.clone(),
                            peer_addr: peer_addr.clone(),
                            package_name: package_name.clone(),
                            app_name: app_name.clone(),
                        });
                    let action = activation.as_ref().map(|target| {
                        NotificationAction::OpenPhoneApp {
                            peer_did: target.peer_did.clone(),
                            peer_addr: target.peer_addr.clone(),
                            package_name: target.package_name.clone(),
                            app_name: target.app_name.clone(),
                        }
                    });
                    self.record_local_notification(NotificationRecord {
                        id: notification_uid("phone-message"),
                        category: NotificationCategory::PhoneMessage,
                        title: toast_title,
                        subtitle: Some(if device_name.is_empty() {
                            "手机通知".to_owned()
                        } else {
                            device_name
                        }),
                        body: toast_body,
                        time_label: now_clock_label(),
                        success: true,
                        unread: true,
                        action,
                        approval: None,
                    });
                    self.push_log(LogEntry::info(format!(
                        "手机通知：{app_name} {title}{}",
                        if copied.is_some() {
                            "（验证码已复制）"
                        } else {
                            ""
                        }
                    )));
                }
                ServiceEvent::TrustAuthRequest {
                    request_id,
                    operation,
                    peer_did,
                    payload_hex,
                } => {
                    self.push_log(LogEntry::info(format!(
                        "收到设备 {peer_did} 的跨端解锁请求（{operation}）"
                    )));
                    let require_hello = self.settings.windows_hello_unlock;
                    let outcome = crate::trust::handle_request(
                        &crate::trust::default_key_path(),
                        &operation,
                        &payload_hex,
                        require_hello,
                    );
                    let _ = self.service.submit_trust_response(
                        request_id,
                        outcome.ok,
                        outcome.data_hex,
                        outcome.error_code,
                    );
                }
                ServiceEvent::NotificationSync {
                    state,
                    subscribed_count,
                    message,
                } => {
                    if state == "awaiting_phone_permission" {
                        self.banner = Some(Banner {
                            severity: ui::Severity::Warning,
                            title: Some("等待手机授权".to_owned()),
                            message: message.clone(),
                            action: None,
                            expires: None,
                        });
                    }
                    let next = NotificationSync {
                        state,
                        subscribed_count,
                        message,
                    };
                    if next != self.notification_sync {
                        let summary = next.summary();
                        let error = next.state == "error";
                        self.notification_sync = next;
                        self.push_log(if error {
                            LogEntry::error(format!("通知同步：{summary}"))
                        } else {
                            LogEntry::info(format!("通知同步：{summary}"))
                        });
                    }
                }
                ServiceEvent::ClipboardReceived {
                    source_did,
                    preview,
                    text,
                    char_count,
                } => {
                    let peer_name = self
                        .peers
                        .iter()
                        .find(|peer| peer.did.eq_ignore_ascii_case(&source_did))
                        .map(|peer| peer.name.clone());
                    let mut body: String = preview.chars().take(160).collect();
                    if body.is_empty() {
                        body = format!("收到 {char_count} 个字符");
                    } else if preview.chars().count() > 160 {
                        body.push('…');
                    }
                    self.push_clipboard_log(
                        ClipboardDirection::Incoming,
                        format!("来自 {source_did}（{char_count} 字）"),
                        text.clone(),
                    );
                    if let Some(entry) = self.clipboard_logs.first_mut() {
                        entry.peer_name = peer_name.clone();
                        if entry.detail.is_empty() {
                            entry.detail = preview;
                            entry.complete = false;
                        }
                    }
                    self.push_log(LogEntry::info(format!("收到剪贴板（{char_count} 字符）")));
                    self.record_local_notification(NotificationRecord {
                        id: notification_uid("clipboard-received"),
                        category: NotificationCategory::Clipboard,
                        title: "收到跨设备剪贴板".to_owned(),
                        subtitle: Some(format!(
                            "来自 {}",
                            peer_name.unwrap_or_else(|| source_did.clone())
                        )),
                        body,
                        time_label: now_clock_label(),
                        success: true,
                        unread: true,
                        action: Some(NotificationAction::CopyClipboardText { text }),
                        approval: None,
                    });
                }
                ServiceEvent::ClipboardSent {
                    sequence,
                    channel,
                    preview,
                    text,
                } => {
                    let complete = !text.is_empty();
                    let detail = if complete {
                        text
                    } else if preview.is_empty() {
                        "已推送本地剪贴板更新".to_owned()
                    } else {
                        preview
                    };
                    let notification_body: String = detail.chars().take(160).collect();
                    self.push_clipboard_log(
                        ClipboardDirection::Outgoing,
                        format!("同步至手机（{channel} #{sequence}）"),
                        detail,
                    );
                    if let Some(entry) = self.clipboard_logs.first_mut() {
                        // The outgoing event does not carry a peer DID; the
                        // row shows an explicit fallback instead of guessing.
                        entry.peer_name = None;
                        entry.complete = complete;
                    }
                    self.push_log(LogEntry::info(format!(
                        "剪贴板已同步（{channel} #{sequence}）"
                    )));
                    if self.settings.notification_prefs.events.notify_clipboard {
                        self.notification_history.record(NotificationRecord {
                            id: notification_uid("clipboard-sent"),
                            category: NotificationCategory::Clipboard,
                            title: "剪贴板已同步到手机".to_owned(),
                            subtitle: Some(format!("{channel} #{sequence}")),
                            body: notification_body,
                            time_label: now_clock_label(),
                            success: true,
                            unread: false,
                            action: None,
                            approval: None,
                        });
                    }
                }
                ServiceEvent::Log(line) => self.push_log(LogEntry::info(line)),
            }
        }
        let events = self
            .login_events
            .lock()
            .map(|mut queue| std::mem::take(&mut *queue))
            .unwrap_or_default();
        for (generation, event) in events {
            if generation != self.login_generation {
                continue; // stale poll thread (cancelled / retried)
            }
            changed = true;
            match event {
                LoginEvent::Qr { matrix, tips } => {
                    self.login = LoginView::Waiting { matrix, tips };
                }
                LoginEvent::Enrolling => {
                    self.log
                        .push(LogEntry::info("正在签发小米证书（Cert2/Cert3）…"));
                }
                LoginEvent::Done { user, did } => {
                    self.login_in_flight = false;
                    self.login = LoginView::Done;
                    self.account_name = Some(user.clone());

                    self.log
                        .push(LogEntry::success(format!("登录成功：{user}，设备号 {did}")));
                    self.banner = Some(Banner::transient(
                        "登录成功",
                        format!("{user}，设备号 {did}，正在重启服务…"),
                    ));
                    self.restart_service();
                }
                LoginEvent::IdentityMigrated { user, did } => {
                    self.login_in_flight = false;
                    self.account_name = Some(user.clone());
                    self.log.push(LogEntry::success(format!(
                        "已将旧版 MacBook 设备证书迁移为 Windows 电脑身份：{user}，设备号 {did}"
                    )));
                    self.banner = Some(Banner::transient(
                        "设备身份已更新",
                        format!("{user}，设备号 {did}，正在重启服务…"),
                    ));
                    self.restart_service();
                }
                LoginEvent::MigrationFailed(error) => {
                    self.log.push(LogEntry::warn(format!(
                        "自动更新旧版设备身份失败：{error}；可在登录页重新登录"
                    )));
                }
                LoginEvent::Failed(error) => {
                    self.login = LoginView::Failed;
                    self.login_in_flight = false;
                    self.banner = Some(Banner::error(format!("登录失败：{error}")));
                    self.log.push(LogEntry::error(format!("登录失败：{error}")));
                }
            }
        }
        if self.clipboard_connecting
            && self
                .clipboard_connect_started
                .is_some_and(|started| started.elapsed() >= Duration::from_secs(8))
        {
            // The daemon does not emit ClipboardFailed when the phone simply
            // never answers Hello. Without a host-side deadline, one lost
            // resume left connecting=true and the notification UI on “等待同
            // 账号手机上线” forever. Cancel the stale attempt and schedule the
            // normal automatic retry.
            let _ = self.service.disconnect_mesh();
            self.clipboard_connecting = false;
            self.clipboard_connect_started = None;
            self.mesh_synced = false;
            self.mesh_peer_did = None;
            self.clipboard_retry
                .apply(ClipboardRetryEvent::ConnectFailed, self.now_secs());
            self.push_log(LogEntry::warn(
                "连接同账号手机超时，稍后自动重试（通知同步会在重连后恢复）",
            ));
            changed = true;
        }
        // A worker that exits without being asked to (panic, receiver error,
        // or a final event lost on the way) must not leave the receiver offline
        // until the user notices hours later. Reconcile the UI, then bring the
        // receiver back with a capped backoff. `receiver_desired` is only set
        // by an explicit start/autostart and cleared by an explicit stop, so a
        // user-requested stop never resurrects itself.
        // The header must be reconciled whenever it claims a receiver that is
        // gone, even if this view never asked for one. Automatic restart is
        // additionally gated on `receiver_desired`.
        let worker_gone = !self.demo
            && !self.service.is_running()
            && (self.status != Status::Stopped || self.receiver_desired);
        if worker_gone && !self.receiver_down {
            if self.status != Status::Stopped {
                self.reset_service_runtime();
            }
            self.receiver_restart_attempts = 0;
            self.receiver_restart_at = None;
            if self.receiver_desired {
                self.receiver_down = true;
                self.receiver_restart_at = Some(Instant::now() + receiver_restart_delay(0));
                self.push_log(LogEntry::warn("接收服务线程已退出，1 秒后自动重启"));
            }
            changed = true;
        } else if worker_gone
            && self.receiver_down
            && self
                .receiver_restart_at
                .map_or(true, |at| Instant::now() >= at)
        {
            self.receiver_restart_attempts = self.receiver_restart_attempts.saturating_add(1);
            self.receiver_restart_at = None;
            self.push_log(LogEntry::info(format!(
                "正在自动重启接收服务（第 {} 次）",
                self.receiver_restart_attempts
            )));
            self.start_service();
            changed = true;
            if !self.service.is_running() {
                self.receiver_restart_at =
                    Some(Instant::now() + receiver_restart_delay(self.receiver_restart_attempts));
            }
        }
        if self.service.is_running()
            && (self.settings.clipboard || self.settings.notification_sync)
            && self.mesh_discovery_due(Instant::now())
        {
            // mDNS can go quiet while the phone sleeps. Refresh periodically
            // so a wake-up finds the same-account mesh and starts clipboard sync
            // without requiring a manual "refresh" click.
            if self.service.discover() {
                self.discovering = true;
                self.discovering_since = Some(Instant::now());
                self.next_mesh_discovery_at = Some(Instant::now() + Duration::from_secs(8));
            }
        }
        if self.flush_receive_notifications() {
            changed = true;
        }
        if self.tick_notification_toast() {
            changed = true;
        }
        if self.log.len() > 200 {
            let drop = self.log.len() - 200;
            self.log.drain(0..drop);
        }
        changed
    }

    /// Prepends one clipboard sync row, keeping the newest 30 in the UI.
    fn push_clipboard_log(
        &mut self,
        direction: ClipboardDirection,
        summary: impl Into<String>,
        detail: impl Into<String>,
    ) {
        self.clipboard_logs.insert(
            0,
            ClipboardLog {
                direction,
                summary: summary.into(),
                detail: detail.into(),
                peer_name: None,
                complete: true,
                observed_at: Some(std::time::SystemTime::now()),
            },
        );
        self.clipboard_logs.truncate(CLIPBOARD_LOG_LIMIT);
    }

    /// Starts the QR login worker (ignored while one is already running).
    fn begin_login(&mut self) {
        if self.login_in_flight {
            return;
        }
        if let Ok(mut queue) = self.login_events.lock() {
            queue.clear();
        }
        self.login_generation += 1;
        self.login_in_flight = true;
        self.login = LoginView::Idle;
        login::start(
            Arc::clone(&self.login_events),
            self.login_generation,
            Arc::new(|| {}),
        );
    }

    /// Toggles the receiver.
    fn toggle_service(&mut self) {
        if self.status != Status::Stopped {
            self.service.stop();
            self.status = Status::Stopped;
            self.receiver_desired = false;
            self.receiver_down = false;
            self.receiver_restart_at = None;
            self.receiver_restart_attempts = 0;
            self.log.push(LogEntry::info("正在停止服务…"));
        } else {
            // The button is showing "启动", so it must always create a fresh
            // worker. `restart_service` also tears down a leftover worker in
            // case the UI and service state ever disagreed.
            self.restart_service();
        }
    }

    /// Flips the clipboard switch and restarts the receiver.
    fn toggle_clipboard(&mut self) {
        if self.media_session_active() {
            self.banner = Some(Banner::transient(
                "投屏中",
                "退出投屏/相机后再切换剪贴板同步开关",
            ));
            return;
        }
        self.settings.clipboard = !self.settings.clipboard;
        if self.settings.clipboard {
            // Re-enabling the switch should resume automatic connection even
            // if the user previously clicked manual disconnect.
            self.clipboard_user_disconnected = false;
        }
        self.settings.save();
        self.log.push(LogEntry::info(format!(
            "跨设备剪贴板已{}",
            if self.settings.clipboard {
                "开启"
            } else {
                "关闭"
            }
        )));
        self.restart_service();
    }

    /// Scans running desktop clients every two seconds and withholds the
    /// matching phone packages from notification sync while they are logged in.
    fn poll_local_clients(&mut self, cx: &mut Context<Self>) -> bool {
        if cfg!(test) {
            return false;
        }
        let now = Instant::now();
        if self
            .local_clients_checked_at
            .is_some_and(|checked| now.duration_since(checked) < Duration::from_secs(2))
        {
            return false;
        }
        self.local_clients_checked_at = Some(now);
        let next = crate::local_clients::detect();
        if next == self.local_clients {
            return false;
        }
        let previous = std::mem::replace(&mut self.local_clients, next);
        let packages = next.suppressed_packages();
        if self.service.is_running() && !self.service.set_suppressed_notification_packages(packages)
        {
            self.push_log(LogEntry::warn(
                "本机 QQ/微信状态已变化，但通知同步过滤未能即时生效，请重启服务",
            ));
        }
        let mut changes: Vec<&str> = Vec::new();
        if next.qq != previous.qq {
            changes.push(if next.qq {
                "检测到本机已登录 QQ，已暂停手机 QQ 通知同步"
            } else {
                "本机 QQ 已退出，已恢复手机 QQ 通知同步"
            });
        }
        if next.wechat != previous.wechat {
            changes.push(if next.wechat {
                "检测到本机已登录微信，已暂停手机微信通知同步"
            } else {
                "本机微信已退出，已恢复手机微信通知同步"
            });
        }
        if !changes.is_empty() {
            self.push_log(LogEntry::info(changes.join("；")));
        }
        if self.settings.notification_sync && self.mesh_synced {
            self.notification_sync.state = "subscribing".to_owned();
            self.notification_sync.subscribed_count = 0;
            self.notification_sync.message.clear();
        }
        cx.notify();
        true
    }

    /// Toggles lock-screen notification sync on the running receiver.
    ///
    /// A runtime command rather than a restart: the phone keeps its mesh
    /// link, so turning the feature on or off does not drop a share.
    fn toggle_notification_sync(&mut self) {
        self.settings.notification_sync = !self.settings.notification_sync;
        self.settings.save();
        let enabled = self.settings.notification_sync;
        let media_active = self.media_session_active();
        if media_active {
            // Keep media's TYPE_COMPUTER registration intact until the last
            // media window closes; then reconcile_media_windows applies this.
            self.media_notifications_suspended = enabled;
            self.log.push(LogEntry::info(if enabled {
                "通知同步将在投屏/相机窗口关闭后生效"
            } else {
                "通知同步已关闭"
            }));
        } else if self.service.is_running() && !self.service.set_notification_sync(enabled) {
            self.log
                .push(LogEntry::warn("通知同步设置未能即时生效，请重启服务"));
        } else if !self.service.is_running() {
            self.log
                .push(LogEntry::info("通知同步设置将在服务启动后生效"));
        }
        self.notification_sync = NotificationSync {
            state: if !enabled {
                "disabled"
            } else if self.mesh_synced {
                "subscribing"
            } else {
                "waiting_mesh"
            }
            .to_owned(),
            ..NotificationSync::default()
        };
        self.log.push(LogEntry::info(format!(
            "手机锁屏通知同步已{}",
            if enabled { "开启" } else { "关闭" }
        )));
        if enabled && SERVICE_ENABLED.load(Ordering::SeqCst) {
            self.notif_permission = crate::tray::check_notification_permission();
        }
        if enabled
            && !media_active
            && self.service.is_running()
            && !self.discovering
            && self.service.discover()
        {
            // Discovery may already have completed while sync was off; run
            // another round so the handler opens the same-account mesh.
            self.discovering = true;
        }
    }

    /// Restarts the receiver so fresh settings take effect.
    fn restart_service(&mut self) {
        if self.service.is_running() {
            self.service.stop();
        }
        self.start_service();
    }

    /// Signs out: drops the Passport credentials and the device certificate
    /// bundle, then restarts the receiver in anonymous (no-account) mode.
    fn sign_out(&mut self) {
        let _ = std::fs::remove_file(mc_identity::account::StoredAccount::default_path());
        let _ = std::fs::remove_file(mc_identity::cloud_cert::IdentityCertBundle::default_path());
        self.account_name = None;

        self.restart_service();
        self.log
            .push(LogEntry::info("已退出小米账号，回到无账号广播"));
    }

    /// Opens the inbox folder in Explorer.
    pub(crate) fn open_inbox(&mut self) {
        let dir = self.settings.inbox_dir();
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::process::Command::new("explorer").arg(&dir).spawn();
    }

    /// Starts a GitHub release lookup without blocking the UI thread.
    fn check_for_update(&mut self, cx: &mut Context<Self>) {
        if matches!(self.update_state, UpdateState::Checking)
            || !SERVICE_ENABLED.load(Ordering::SeqCst)
        {
            return;
        }
        self.update_state = UpdateState::Checking;
        UPDATE_DONE.store(false, Ordering::SeqCst);
        if let Ok(mut slot) = UPDATE_RESULT.lock() {
            *slot = None;
        }
        std::thread::spawn(|| {
            let result = crate::update::fetch_latest();
            if let Ok(mut slot) = UPDATE_RESULT.lock() {
                *slot = Some(result);
            }
            UPDATE_DONE.store(true, Ordering::SeqCst);
        });
        cx.notify();
    }

    /// Opens a path or URL with its default handler, without a console window.
    fn open_external(target: &str) {
        let _ = std::process::Command::new("rundll32")
            .args(["url.dll,FileProtocolHandler", target])
            .spawn();
    }

    /// Opens the notification subscription list in the default JSON editor.
    ///
    /// Creates the file with the common-apps template first when it does not
    /// exist yet (the same `ensure_config_file` the receiver uses), so the list
    /// can be edited *before* turning sync on; 「重新加载名单」 then applies it.
    fn open_notification_config(&mut self) {
        let path = mc_daemon::receive_probe::notification_config_path();
        let _ = mc_core::notification::ensure_config_file(&path);
        if !path.exists() {
            self.log.push(LogEntry::warn(
                "无法创建订阅名单文件，请检查 %APPDATA%\\mcl 目录权限",
            ));
            return;
        }
        Self::open_external(&path.to_string_lossy());
    }

    /// Asks the receiver to re-read the subscription list.
    fn reload_notification_config(&mut self) {
        if self.service.reload_notification_config() {
            self.log.push(LogEntry::info("已重新加载通知订阅名单"));
        } else {
            self.log
                .push(LogEntry::warn("服务未运行，重新加载名单未生效"));
        }
    }

    /// Applies the "start with Windows" preference to the HKCU Run key.
    fn set_launch_at_login(&mut self, enabled: bool) {
        self.settings.launch_at_login = enabled;
        self.settings.save();
        match crate::autostart::set_launch_at_login(enabled) {
            Ok(()) => self.log.push(LogEntry::info(if enabled {
                "已设置登录时自动启动"
            } else {
                "已取消登录时自动启动"
            })),
            Err(error) => {
                self.log
                    .push(LogEntry::error(format!("设置自动启动失败：{error}")));
            }
        }
    }

    /// Whether the panel presents itself as online: the receiver is running,
    /// or the screenshot mode staged its demo scene.
    #[cfg(test)]
    fn online(&self) -> bool {
        self.demo || self.service.is_running()
    }

    /// Seeds the representative README scene once for the screenshot pass.
    ///
    /// A running receiver, a same-account Xiaomi phone, one LocalSend peer, a
    /// few transfers and clipboard rows, notification sync active — so the
    /// pictures show the panel as it looks in use without needing a device.
    fn seed_screenshot_demo(&mut self, cx: &mut Context<Self>) {
        if self.demo {
            return;
        }
        self.demo = true;
        self.status = Status::Running(60562);
        self.did = "1A2B3C4D".to_owned();
        self.account_hash = "8888".to_owned();
        self.account_name = Some("138****8888".to_owned());
        self.settings.device_name = "DESKTOP-DEMO".to_owned();
        self.device_name_input
            .update(cx, |input, cx| input.set_text("DESKTOP-DEMO", cx));
        self.peers = vec![Peer {
            did: "28DD5FF0".to_owned(),
            name: "Xiaomi 16".to_owned(),
            ip: "192.168.1.2".to_owned(),
            port: 288,
            same_account: true,
            device_type: None,
            source: mc_core::peers::PeerSource::Discovery,
        }];
        self.connected_peers = vec!["28DD5FF0".to_owned()];
        self.localsend.peers = vec![crate::localsend::Peer {
            device: mc_localsend::protocol::RemoteDevice {
                info: mc_localsend::DeviceInfo {
                    alias: "Galaxy S24".to_owned(),
                    version: "2.2".to_owned(),
                    device_model: Some("SM-S921".to_owned()),
                    device_type: "mobile".to_owned(),
                    fingerprint: "A1B2C3D4E5F6".to_owned(),
                    port: mc_localsend::protocol::DEFAULT_PORT,
                    protocol: "https".to_owned(),
                    download: false,
                },
                ip: "192.168.1.50".to_owned(),
                port: mc_localsend::protocol::DEFAULT_PORT,
                protocol: "https".to_owned(),
            },
            seen_at: Instant::now(),
            last_error: None,
        }];
        self.localsend.port = Some(mc_localsend::protocol::DEFAULT_PORT);
        self.transfers = vec![
            Transfer {
                direction: Direction::Inbound,
                name: "IMG_20241215_083012.jpg".to_owned(),
                size: "3.4 MB".to_owned(),
                peer: None,
                path: None,
            },
            Transfer {
                direction: Direction::Outbound,
                name: "年度总结.pdf".to_owned(),
                size: "1.2 MB".to_owned(),
                peer: Some("Xiaomi 16".to_owned()),
                path: None,
            },
            Transfer {
                direction: Direction::Inbound,
                name: "会议纪要.docx".to_owned(),
                size: "86 KB".to_owned(),
                peer: None,
                path: None,
            },
        ];
        self.clipboard_logs = vec![
            ClipboardLog {
                direction: ClipboardDirection::Incoming,
                summary: "来自 28DD5FF0（18 字）".to_owned(),
                detail: "明天 10 点开会，会议室 A302".to_owned(),
                peer_name: Some("Xiaomi 16".to_owned()),
                complete: true,
                observed_at: None,
            },
            ClipboardLog {
                direction: ClipboardDirection::Outgoing,
                summary: "同步至手机（mesh #7）".to_owned(),
                detail: "https://github.com/ShiShaojie1003/MILocalConnect".to_owned(),
                peer_name: None,
                complete: false,
                observed_at: None,
            },
            ClipboardLog {
                direction: ClipboardDirection::Incoming,
                summary: "来自 28DD5FF0（5 字）".to_owned(),
                detail: "周末愉快！".to_owned(),
                peer_name: Some("Xiaomi 16".to_owned()),
                complete: true,
                observed_at: None,
            },
        ];
        self.settings.inbox_dir = Some(r"C:\Users\you\Downloads".to_owned());
        self.settings.notification_sync = true;
        self.notification_sync = NotificationSync {
            state: "active".to_owned(),
            subscribed_count: 12,
            message: String::new(),
        };
        self.notif_permission = crate::tray::NotificationPermission::Enabled;
        self.reveal();
    }

    /// Stages one page of the README scene for the off-screen screenshot mode.
    pub fn stage_screenshot(&mut self, tab: u8, section: Option<u8>, cx: &mut Context<Self>) {
        self.seed_screenshot_demo(cx);
        let next = Tab::from_index(tab);
        self.tab_previous = self.tab;
        self.tab = next;
        if let Some(index) = section
            && let Some(chosen) = SettingsSection::ALL.get(usize::from(index))
        {
            self.settings_section = *chosen;
        }
        self.tab_epoch = self.tab_epoch.wrapping_add(1);
        cx.notify();
    }

    /// Stages one quick-send shelf state for the off-screen screenshot mode.
    ///
    /// `state`: 1 = staged capsule, 2 = expanded device picker, 3 = LocalSend
    /// sending with real percentage progress.
    pub fn stage_screenshot_shelf(&mut self, state: u8, cx: &mut Context<Self>) {
        self.seed_screenshot_demo(cx);
        self.shelf_clear_state();
        self.shelf_files = vec![
            std::path::PathBuf::from(r"C:\Users\you\Documents\年度总结.pdf"),
            std::path::PathBuf::from(r"C:\Users\you\Pictures\IMG_20241215_083012.jpg"),
        ];
        match state {
            2 => self.shelf_expanded = true,
            3 => {
                self.shelf_local_task = Some("demo-shelf-task".to_owned());
                self.shelf_progress = Some((3_200_000, 8_400_000));
            }
            _ => {}
        }
        self.show_shelf_at_anchor(cx);
        cx.notify();
    }

    /// The shared titlebar strip (from `ui`), fed with live status.
    fn render_titlebar(&self, p: &ui::Palette, cx: &mut Context<Self>) -> gpui::AnyElement {
        let on_close_hover = cx.listener(|this, hovered: &bool, _window, cx| {
            if this.close_hovered != *hovered {
                this.close_hovered = *hovered;
                cx.notify();
            }
        });
        let on_close = cx.listener(|this, _, _window, cx| {
            crate::tray::hide_panel();
            this.revealed = false;
            this.auto_close_at = None;
            cx.notify();
        });
        ui::titlebar(p, self.close_hovered, on_close_hover, on_close)
    }

    /// Renders the QR waiting screen.
    fn render_login(
        &self,
        p: &ui::Palette,
        matrix: &QrMatrix,
        tips: &str,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let cell = px(4.);
        let rows: Vec<_> = (0..matrix.width)
            .map(|y| {
                let row: Vec<_> = (0..matrix.width)
                    .map(|x| {
                        // Pure black on pure white regardless of the theme:
                        // a QR code is read by the phone's camera, not the user.
                        div()
                            .w(cell)
                            .h(cell)
                            .flex_shrink_0()
                            .bg(opaque(if matrix.row(y)[x] {
                                0x00_00_00
                            } else {
                                0xFF_FF_FF
                            }))
                    })
                    .collect();
                div().flex().flex_row().children(row)
            })
            .collect();
        let cancel = cx.listener(|this, _, _window, cx| {
            this.login_generation += 1; // stale poll results are dropped
            this.login_in_flight = false;
            this.login = LoginView::Idle;
            cx.notify();
        });
        let steps = [
            "打开手机「设置 → 小米账号」",
            "点右上角「扫一扫」",
            "扫描本窗口的二维码",
            "手机点「确认登录」",
        ];
        let reveal = self.reveal_state();
        let root = div()
            .debug_selector(|| "login-root".into())
            .size_full()
            .bg(argb(p.bg))
            .text_color(argb(p.text))
            .flex()
            .flex_col()
            .child(self.render_titlebar(p, cx))
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(10.))
                    .pt(px(16.))
                    .px(px(ui::PAGE_PAD))
                    .child(
                        div()
                            .text_size(px(ui::SUBTITLE.size))
                            .line_height(px(ui::SUBTITLE.line))
                            .font_weight(ui::SUBTITLE.weight)
                            .child("扫码登录小米账号"),
                    )
                    .child(
                        // The code sits on a true white card in both themes.
                        div()
                            .debug_selector(|| "qr-card".into())
                            .p(px(8.))
                            .rounded(px(8.))
                            .bg(opaque(0xFF_FF_FF))
                            .border_1()
                            .border_color(argb(p.card_stroke))
                            .flex()
                            .flex_col()
                            .children(rows)
                            .with_animation(
                                ("qr-card", self.login_generation),
                                Animation::new(Duration::from_millis(220))
                                    .with_easing(ease_out_quint()),
                                |el, delta| el.opacity(delta),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(ui::CAPTION.size))
                            .line_height(px(ui::CAPTION.line))
                            .text_color(argb(p.text_secondary))
                            .text_center()
                            .max_w(px(320.))
                            .child(tips.to_owned()),
                    )
                    .child(ui::step_list(&steps, p)),
            )
            .child(
                div()
                    .px(px(ui::PAGE_PAD))
                    .pb(px(ui::PAGE_PAD))
                    .pt(px(8.))
                    .flex()
                    .flex_row()
                    .justify_center()
                    .child(ui::button(
                        "cancel-login",
                        "取消登录",
                        ui::ButtonVariant::Standard,
                        p,
                        cancel,
                    )),
            );
        // The login page replaces the panel, so it fades with the window too.
        Self::animate_reveal(root, reveal)
    }

    /// Page title and context subtitle.
    fn render_header(&self, p: &ui::Palette, _cx: &mut Context<Self>) -> gpui::AnyElement {
        let (title, subtitle) = match self.tab {
            Tab::Overview => ("概览", "你的跨设备工作空间"),
            Tab::Share => ("设备雷达", "发现同一局域网中的设备"),
            Tab::Transfers => ("文件传输", "发送、接收与历史记录"),
            Tab::Clipboard => ("剪贴板", "仅小米互传 · 同步历史"),
            Tab::Notifications => ("通知", "手机通知与应用订阅"),
            Tab::Desktop => ("妙享桌面", "连接手机与独立应用"),
            Tab::Camera => ("手机相机", "按需启动相机预览"),
            Tab::Account => ("账号", "小米账号与可信设备"),
            Tab::Settings => ("设置", ""),
        };
        div()
            .child(ui::page_heading(title, subtitle, p))
            .into_any_element()
    }

    /// All discovered devices from both protocols, Xiaomi first.
    fn all_radar_peers(&self) -> Vec<RadarPeer> {
        self.peers
            .iter()
            .cloned()
            .map(RadarPeer::Xiaomi)
            .chain(
                self.localsend
                    .peers
                    .iter()
                    .cloned()
                    .map(RadarPeer::LocalSend),
            )
            .collect()
    }

    /// Tab: 概览 — nearby radar, connected devices, recent clipboard and
    /// recent transfers, all from live state.
    fn render_overview(&self, p: &ui::Palette, cx: &mut Context<Self>) -> gpui::AnyElement {
        use ui::lab;

        let all_peers = self.all_radar_peers();
        let xiaomi_online = self.peers.len();
        let local_online = all_peers.len().saturating_sub(xiaomi_online);
        let connected = self.connected_xiaomi_peers();

        let view_radar = cx.listener(|this, _, _, cx| this.switch_tab(Tab::Share, cx));
        let send_files = cx.listener(|this, _, _, cx| this.switch_tab(Tab::Transfers, cx));
        // Nearby devices card with the static radar.
        let ids: Vec<String> = all_peers.iter().map(RadarPeer::id).collect();
        let nodes: Vec<ui::RadarNode<'_>> = all_peers
            .iter()
            .enumerate()
            .map(|(index, peer)| ui::RadarNode {
                device: peer.icon(),
                id: &ids[index],
                name: peer.name(),
                selected: self.radar_selected.as_deref() == Some(ids[index].as_str()),
                offline: peer.offline(),
            })
            .collect();
        let on_select = cx.listener(|this, id: &SharedString, _window, cx| {
            this.radar_selected = Some(id.to_string());
            cx.notify();
        });
        let drop_entity = cx.entity();
        let on_drop: ui::lab::RadarDropHandler = std::rc::Rc::new(move |id, paths, _window, cx| {
            let paths = paths.paths().to_vec();
            drop_entity.update(cx, |root, cx| root.radar_drop_peer(&id, &paths, cx));
        });
        let radar = lab::radar(
            &nodes,
            290.,
            p,
            move |id, window, cx| on_select(&id, window, cx),
            Some(on_drop),
        );
        let radar_card = lab::card(
            "overview-radar",
            p,
            [
                lab::card_title(
                    &format!("附近设备 · {} 台", all_peers.len()),
                    vec![
                        lab::pill(
                            &format!("{xiaomi_online} 小米 · {local_online} LocalSend"),
                            p,
                        ),
                        lab::icon_button(
                            SharedString::from("overview-open-radar"),
                            "icons/lab-radar.svg",
                            16.,
                            28.,
                            p.muted(),
                            p,
                            view_radar,
                        ),
                    ],
                    p,
                ),
                radar,
                div()
                    .mt(px(8.))
                    .child(lab::hint(
                        if all_peers.is_empty() {
                            "附近还没有发现设备，点击设备雷达页的「刷新」开始广播查找"
                        } else {
                            "蓝色节点 · 点击设备前往设备雷达 · 拖入文件可直接发送"
                        },
                        p,
                    ))
                    .into_any_element(),
            ],
        );

        // Connected devices: Xiaomi links with their cast action, followed by
        // online LocalSend peers (LocalSend never casts).
        let local_peers: Vec<crate::localsend::Peer> = self
            .localsend
            .peers
            .iter()
            .filter(|peer| !peer.offline())
            .cloned()
            .collect();
        let connected_len = connected.len() + local_peers.len();
        let mut connected_children: Vec<gpui::AnyElement> = vec![lab::card_title(
            "已连接设备",
            vec![lab::icon_button(
                SharedString::from("overview-send-files"),
                "icons/lab-send.svg",
                16.,
                28.,
                p.muted(),
                p,
                send_files,
            )],
            p,
        )];
        if connected_len == 0 {
            connected_children.push(lab::hint(
                "暂无已连接设备；在设备雷达页连接小米设备或发现 LocalSend 设备后会自动显示",
                p,
            ));
        }
        let mut row_index = 0_usize;
        for peer in connected {
            let last = row_index + 1 == connected_len;
            row_index += 1;
            let mirror_peer = peer.clone();
            let is_computer = peer.is_computer();
            let action = if is_computer {
                lab::pill("已连接", p)
            } else {
                ui::button(
                    SharedString::from(format!("overview-cast-{}", peer.did)),
                    "打开投屏",
                    ui::ButtonVariant::Accent,
                    p,
                    cx.listener(move |this, _, _window, cx| {
                        this.start_mirror(mirror_peer.clone(), false, cx);
                    }),
                )
            };
            connected_children.push(lab::row(
                last,
                p,
                vec![
                    lab::device_tile(ui::DeviceIcon::xiaomi(peer.device_type), 42., false, p),
                    lab::text_block(&peer.name, "小米互传 · 已连接", p),
                    action,
                ],
            ));
        }
        for peer in local_peers {
            let last = row_index + 1 == connected_len;
            row_index += 1;
            connected_children.push(lab::row(
                last,
                p,
                vec![
                    lab::device_tile(
                        ui::DeviceIcon::localsend(&peer.device.info.device_type),
                        42.,
                        false,
                        p,
                    ),
                    lab::text_block(peer.name(), peer.protocol_label(), p),
                    lab::pill("在线", p),
                ],
            ));
        }
        let connected_card = lab::card("overview-connected", p, connected_children);

        // Recent clipboard (three rows, single line).
        let view_clipboard = cx.listener(|this, _, _, cx| this.switch_tab(Tab::Clipboard, cx));
        let mut clip_children: Vec<gpui::AnyElement> =
            vec![lab::card_title("最近剪贴板", Vec::new(), p)];
        if self.clipboard_logs.is_empty() {
            clip_children.push(lab::hint("还没有剪贴板同步记录", p));
        }
        let clip_len = self.clipboard_logs.len().min(3);
        for (index, entry) in self.clipboard_logs.iter().take(3).enumerate() {
            let last = index + 1 == clip_len;
            let preview = crate::tray_panel::single_line(&entry.detail);
            clip_children.push(lab::row(
                last,
                p,
                vec![
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(14.))
                        .line_height(px(20.))
                        .text_color(argb(p.text))
                        .child(preview)
                        .into_any_element(),
                    lab::hint(&entry.metadata(), p),
                ],
            ));
        }
        clip_children.push(
            div()
                .pt(px(10.))
                .child(ui::hyperlink_button(
                    SharedString::from("overview-view-clipboard"),
                    None,
                    "查看全部",
                    true,
                    p,
                    view_clipboard,
                ))
                .into_any_element(),
        );
        let clipboard_card = lab::card("overview-clipboard", p, clip_children);

        // Recent transfers (three rows).
        let view_transfers = cx.listener(|this, _, _, cx| this.switch_tab(Tab::Transfers, cx));
        let mut transfer_children: Vec<gpui::AnyElement> =
            vec![lab::card_title("最近传输", Vec::new(), p)];
        if self.transfers.is_empty() {
            transfer_children.push(lab::hint("还没有传输记录", p));
        }
        let transfer_len = self.transfers.len().min(3);
        for (index, transfer) in self.transfers.iter().take(3).enumerate() {
            let last = index + 1 == transfer_len;
            let detail = match (&transfer.peer, transfer.direction) {
                (Some(peer), Direction::Inbound) => {
                    format!("来自 {peer} · 已接收 · {}", transfer.size)
                }
                (Some(peer), Direction::Outbound) => {
                    format!("发送至 {peer} · 已发送 · {}", transfer.size)
                }
                (None, Direction::Inbound) => format!("已接收 · {}", transfer.size),
                (None, Direction::Outbound) => format!("已发送 · {}", transfer.size),
            };
            transfer_children.push(lab::row(
                last,
                p,
                vec![lab::text_block(&transfer.name, &detail, p)],
            ));
        }
        transfer_children.push(
            div()
                .pt(px(10.))
                .child(ui::hyperlink_button(
                    SharedString::from("overview-view-transfers"),
                    None,
                    "查看全部",
                    true,
                    p,
                    view_transfers,
                ))
                .into_any_element(),
        );
        let transfers_card = lab::card("overview-transfers", p, transfer_children);

        self.scroll_page(
            "overview-scroll",
            vec![lab::stack(vec![
                lab::grid(vec![radar_card], vec![connected_card]),
                lab::grid(vec![clipboard_card], vec![transfers_card]),
            ])],
            None,
            p,
            cx,
        )
    }

    /// Shared transfer history list used by the radar and transfers pages.
    fn transfer_history(
        &self,
        empty_detail: &str,
        p: &ui::Palette,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        if self.transfers.is_empty() {
            return ui::empty_state(
                "empty-transfers",
                ui::Icon::History,
                "还没有传输记录",
                empty_detail,
                p,
            );
        }
        let rows: Vec<_> = self
            .transfers
            .iter()
            .enumerate()
            .map(|(index, transfer)| {
                let inbound = transfer.direction == Direction::Inbound;
                let detail = match (&transfer.peer, inbound) {
                    (Some(peer), true) => format!("来自 {peer} · {}", transfer.size),
                    (Some(peer), false) => format!("已发送至 {peer} · {}", transfer.size),
                    (None, true) => format!("已接收 · {}", transfer.size),
                    (None, false) => format!("已发送 · {}", transfer.size),
                };
                // Inbound files live in the inbox; outbound rows reveal the
                // local source item (never a remote path).
                let reveal_target = transfer.path.clone();
                let reveal = match (inbound, reveal_target) {
                    (_, Some(path)) => Some(Box::new(cx.listener(move |this, _, _window, _cx| {
                        let fallback = this.settings.inbox_dir();
                        crate::tray::reveal_in_explorer(&path, &fallback);
                    })) as ui::ClickHandler),
                    (true, None) => Some(Box::new(cx.listener(|this, _, _window, _cx| {
                        this.open_inbox();
                    })) as ui::ClickHandler),
                    (false, None) => None,
                };
                ui::transfer_row(
                    inbound,
                    &transfer.name,
                    &detail,
                    &index.to_string(),
                    reveal,
                    p,
                )
            })
            .collect();
        div()
            .flex()
            .flex_col()
            .gap(px(2.))
            .children(rows)
            .into_any_element()
    }

    /// Tab: 设备雷达 — nearby Xiaomi and LocalSend devices, sending and recent transfers.
    fn render_share(&self, p: &ui::Palette, cx: &mut Context<Self>) -> gpui::AnyElement {
        use ui::lab;

        let refresh = cx.listener(|this, _, _window, cx| {
            let _ = this.refresh_all_protocols(cx);
        });
        let probe_manual = cx.listener(|this, _, _window, cx| {
            let addr = this.manual_addr_input.read(cx).text().to_owned();
            this.probe_manual_addr(addr, false, cx);
        });
        let select = cx.listener(|this, id: &SharedString, _window, cx| {
            this.radar_selected = Some(id.to_string());
            cx.notify();
        });

        let has_files = !self.picked.is_empty();
        let busy = self.service.is_busy();

        let all_peers = self.all_radar_peers();
        let xiaomi_online = self.peers.len();
        let local_online = all_peers.len().saturating_sub(xiaomi_online);
        let visible: Vec<RadarPeer> = all_peers
            .into_iter()
            .filter(|peer| {
                matches!(
                    (self.radar_filter, peer),
                    (RadarFilter::All, _)
                        | (RadarFilter::Xiaomi, RadarPeer::Xiaomi(_))
                        | (RadarFilter::LocalSend, RadarPeer::LocalSend(_))
                )
            })
            .collect();
        let ids: Vec<String> = visible.iter().map(RadarPeer::id).collect();
        let nodes: Vec<ui::RadarNode<'_>> = visible
            .iter()
            .enumerate()
            .map(|(index, peer)| ui::RadarNode {
                device: peer.icon(),
                id: &ids[index],
                name: peer.name(),
                selected: self.radar_selected.as_deref() == Some(ids[index].as_str()),
                offline: peer.offline(),
            })
            .collect();
        let drop_entity = cx.entity();
        let on_drop: ui::lab::RadarDropHandler = std::rc::Rc::new(move |id, paths, _window, cx| {
            let paths = paths.paths().to_vec();
            drop_entity.update(cx, |root, cx| root.radar_drop_peer(&id, &paths, cx));
        });
        let radar = lab::radar(
            &nodes,
            268.,
            p,
            move |id, window, cx| select(&id, window, cx),
            Some(on_drop),
        );

        // Toolbar: protocol filters, LocalSend status and refresh.
        let mut filter_row: Vec<gpui::AnyElement> = Vec::new();
        for filter in [
            RadarFilter::All,
            RadarFilter::Xiaomi,
            RadarFilter::LocalSend,
        ] {
            let active = self.radar_filter == filter;
            filter_row.push(ui::button(
                SharedString::from(format!("radar-filter-{}", filter.key())),
                filter.label(),
                if active {
                    ui::ButtonVariant::Accent
                } else {
                    ui::ButtonVariant::Standard
                },
                p,
                cx.listener(move |this, _, _, cx| {
                    this.radar_filter = filter;
                    cx.notify();
                }),
            ));
        }
        let localsend_status = if self.localsend.is_running() {
            format!(
                "LocalSend 运行中 · HTTPS 端口 {}",
                self.localsend
                    .port
                    .unwrap_or(mc_localsend::protocol::DEFAULT_PORT)
            )
        } else if self.settings.localsend {
            "LocalSend 未启动".to_owned()
        } else {
            "LocalSend 已关闭".to_owned()
        };
        filter_row.push(div().flex_1().into_any_element());
        filter_row.push(
            div()
                .text_size(px(ui::CAPTION.size))
                .line_height(px(ui::CAPTION.line))
                .text_color(argb(p.muted()))
                .child(localsend_status)
                .into_any_element(),
        );
        filter_row.push(ui::button(
            "radar-refresh",
            if self.refresh_in_flight {
                "正在刷新…"
            } else if self.discovering {
                "正在发现…"
            } else {
                "刷新"
            },
            ui::ButtonVariant::Standard,
            p,
            refresh,
        ));
        let toolbar = div()
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.))
            .children(filter_row)
            .into_any_element();
        // Visible result of the latest manual refresh, right under the toolbar
        // so the home page never silently swallows a click or a 0-device pass.
        let refresh_status = self.refresh_feedback.as_ref().map(|text| {
            div()
                .id("radar-refresh-result")
                .debug_selector(|| "radar-refresh-result".into())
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
                        .bg(argb(if self.refresh_in_flight {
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
                        .child(text.clone()),
                )
                .into_any_element()
        });

        // Radar card.
        let empty_radar_hint = if self.radar_filter == RadarFilter::Xiaomi && self.peers.is_empty()
        {
            "当前筛选下没有小米设备，点击「刷新」开始查找"
        } else if self.radar_filter == RadarFilter::LocalSend && !self.localsend.is_running() {
            "LocalSend 协议未启动，可在「发现设置」中开启"
        } else {
            "附近还没有发现设备，点击「刷新」开始广播查找"
        };
        let radar_card = lab::card(
            "radar-card",
            p,
            vec![
                lab::card_title(
                    &format!("附近设备 · {} 台", visible.len()),
                    vec![lab::pill(
                        &format!("{xiaomi_online} 小米 · {local_online} LocalSend"),
                        p,
                    )],
                    p,
                ),
                radar,
                div()
                    .mt(px(8.))
                    .w_full()
                    .child(if visible.is_empty() {
                        div()
                            .debug_selector(|| "radar-empty".into())
                            .w_full()
                            .child(lab::hint(empty_radar_hint, p))
                            .into_any_element()
                    } else {
                        lab::hint("蓝色节点 · 点击设备开始发送 · 拖入文件可直接互传", p)
                    })
                    .into_any_element(),
            ],
        );

        // Device list card: compact rows with a 42px tile and send action.
        let ls_peers: Vec<crate::localsend::Peer> = if self.radar_filter == RadarFilter::Xiaomi {
            Vec::new()
        } else {
            self.localsend
                .peers
                .iter()
                .filter(|peer| !peer.offline() || self.radar_filter == RadarFilter::LocalSend)
                .cloned()
                .collect()
        };
        let xiaomi_rows: Vec<Peer> = if self.radar_filter == RadarFilter::LocalSend {
            Vec::new()
        } else {
            self.peers.clone()
        };
        let total_rows = xiaomi_rows.len() + ls_peers.len();
        let mut row_slot = 0_usize;
        let mut list_rows: Vec<gpui::AnyElement> = Vec::new();
        for peer in xiaomi_rows {
            let slot = row_slot;
            row_slot += 1;
            let last = slot + 1 == total_rows;
            let did = peer.did.clone();
            let target = peer.clone();
            let row_selector = format!("radar-row-{slot}");
            let detail = format!("小米互传 · {}:{}", peer.ip, peer.port);
            list_rows.push(
                div()
                    .w_full()
                    .debug_selector(move || row_selector.clone())
                    .child(lab::row(
                        last,
                        p,
                        vec![
                            lab::device_tile(
                                ui::DeviceIcon::xiaomi(peer.device_type),
                                42.,
                                false,
                                p,
                            ),
                            lab::text_block(&peer.name, &detail, p),
                            ui::button(
                                SharedString::from(format!("share-send-{did}")),
                                "发送",
                                ui::ButtonVariant::Accent,
                                p,
                                cx.listener(move |this, _, _window, cx| {
                                    this.send_to(target.clone(), cx);
                                }),
                            ),
                        ],
                    ))
                    .into_any_element(),
            );
        }
        for (index, peer) in ls_peers.iter().enumerate() {
            let slot = row_slot;
            row_slot += 1;
            let last = slot + 1 == total_rows;
            let id = peer.id();
            let selected = self.radar_selected.as_deref() == Some(id.as_str());
            let send_peer = peer.clone();
            let detail = format!(
                "{} · {}{}",
                peer.protocol_label(),
                peer.detail(),
                if peer.offline() { " · 离线" } else { "" }
            );
            let name = peer.name().to_owned();
            let favorite_id = Self::localsend_favorite_id(peer);
            let is_favorite = self.settings.is_favorite(&favorite_id);
            let favorite_peer = peer.clone();
            let row_selector = format!("radar-row-{slot}");
            let ls_selector = format!("localsend-row-{index}");
            let row_id = id.clone();
            let device_icon = ui::DeviceIcon::localsend(&peer.device.info.device_type);
            list_rows.push(
                div()
                    .w_full()
                    .debug_selector(move || row_selector.clone())
                    .child(
                        div()
                            .w_full()
                            .debug_selector(move || ls_selector.clone())
                            .rounded(px(10.))
                            .bg(argb(if selected {
                                p.bg_tertiary
                            } else {
                                p.card_fill()
                            }))
                            .child(lab::row(
                                last,
                                p,
                                vec![
                                    lab::device_tile(device_icon, 42., false, p),
                                    lab::text_block(&name, &detail, p),
                                    lab::icon_button(
                                        SharedString::from(format!("localsend-fav-{index}")),
                                        if is_favorite {
                                            "icons/lab-star-filled.svg"
                                        } else {
                                            "icons/lab-star.svg"
                                        },
                                        18.0,
                                        30.0,
                                        if is_favorite { 0xFFC83D } else { p.text_secondary },
                                        p,
                                        cx.listener(move |this, _, _window, cx| {
                                            this.toggle_favorite_local(&favorite_peer);
                                            cx.notify();
                                        }),
                                    ),
                                    ui::button(
                                        SharedString::from(format!("localsend-send-{index}")),
                                        "发送",
                                        ui::ButtonVariant::Accent,
                                        p,
                                        cx.listener(move |this, _, _, cx| {
                                            this.radar_selected = Some(row_id.clone());
                                            this.send_to_local(send_peer.clone(), cx);
                                        }),
                                    ),
                                ],
                            )),
                    )
                    .into_any_element(),
            );
        }
        if list_rows.is_empty() {
            list_rows.push(lab::hint(
                if self.settings.localsend || self.radar_filter == RadarFilter::Xiaomi {
                    "附近未发现设备：点击「刷新」广播，或在下方输入 IP:端口 探测"
                } else {
                    "LocalSend 协议已关闭，可在「发现设置」中开启"
                },
                p,
            ));
        }
        let list_card = lab::card(
            "share-device-list",
            p,
            vec![
                lab::card_title(&format!("设备列表 · {} 台", visible.len()), Vec::new(), p),
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .children(list_rows)
                    .into_any_element(),
            ],
        );

        let mut blocks: Vec<gpui::AnyElement> = vec![toolbar];
        if let Some(status) = refresh_status {
            blocks.push(status);
        }
        blocks.push(lab::grid(vec![radar_card], vec![list_card]));

        // Favorited devices (LocalSend + Xiaomi), pinned for quick access.
        let favorites = self.settings.favorites.clone();
        if !favorites.is_empty() {
            let mut fav_rows: Vec<gpui::AnyElement> = Vec::new();
            for (idx, favorite) in favorites.iter().enumerate() {
                let favorite = favorite.clone();
                let is_localsend = favorite.protocol == "localsend";
                let ls_peer = if is_localsend {
                    self.localsend
                        .peers
                        .iter()
                        .find(|peer| {
                            let id = Self::localsend_favorite_id(peer);
                            let peer_key =
                                crate::localsend::ip_match_key(&peer.device.ip, peer.device.port);
                            id == favorite.id
                                || peer_key == favorite.id
                                || (!favorite.ip.is_empty()
                                    && peer_key
                                        == crate::localsend::ip_match_key(
                                            &favorite.ip,
                                            favorite.port,
                                        ))
                        })
                        .cloned()
                } else {
                    None
                };
                let xiaomi_peer = if is_localsend {
                    None
                } else {
                    self.peers
                        .iter()
                        .find(|peer| peer.did == favorite.id)
                        .cloned()
                };
                let online = ls_peer.is_some() || xiaomi_peer.is_some();
                let detail = format!(
                    "{} · {}:{} · {}",
                    if is_localsend { "LocalSend" } else { "小米互传" },
                    favorite.ip,
                    favorite.port,
                    if online { "在线" } else { "离线" }
                );
                let remove_fav = favorite.clone();
                let mut row_children: Vec<gpui::AnyElement> = vec![
                    div()
                        .debug_selector({
                            let id = format!("favorite-star-{idx}");
                            move || id.clone()
                        })
                        .w(px(30.))
                        .h(px(30.))
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(lab::svg_icon("icons/lab-star-filled.svg", 18.0, 0xFFC83D))
                        .into_any_element(),
                    lab::text_block(&favorite.alias, &detail, p),
                ];
                if let Some(peer) = ls_peer {
                    row_children.push(ui::button(
                        SharedString::from(format!("favorite-send-ls-{idx}")),
                        "发送",
                        ui::ButtonVariant::Standard,
                        p,
                        cx.listener(move |this, _, _, cx| {
                            this.send_to_local(peer.clone(), cx);
                        }),
                    ));
                } else if let Some(peer) = xiaomi_peer {
                    row_children.push(ui::button(
                        SharedString::from(format!("favorite-send-xiaomi-{idx}")),
                        "发送",
                        ui::ButtonVariant::Standard,
                        p,
                        cx.listener(move |this, _, _, cx| {
                            this.send_to(peer.clone(), cx);
                        }),
                    ));
                }
                row_children.push(lab::icon_button(
                    SharedString::from(format!("favorite-remove-{idx}")),
                    "icons/dismiss-regular.svg",
                    16.0,
                    30.0,
                    p.text_secondary,
                    p,
                    cx.listener(move |this, _, _window, cx| {
                        this.remove_favorite_device(&remove_fav);
                        cx.notify();
                    }),
                ));
                fav_rows.push(lab::row(idx + 1 == favorites.len(), p, row_children));
            }
            blocks.push(lab::card(
                "share-favorites",
                p,
                vec![
                    lab::card_title(&format!("收藏设备 · {} 台", favorites.len()), Vec::new(), p),
                    div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .children(fav_rows)
                        .into_any_element(),
                ],
            ));
        }

        // Selected LocalSend device: the send action for the staged files.
        if let Some(peer) = self
            .radar_selected
            .as_deref()
            .and_then(|id| self.localsend.peers.iter().find(|peer| peer.id() == id))
        {
            let send_peer = peer.clone();
            let title = format!("已选择 {}", peer.name());
            let detail = format!(
                "{} · {} · 仅支持文件发送（不支持投屏或剪贴板）",
                peer.protocol_label(),
                peer.address()
            );
            blocks.push(
                div()
                    .debug_selector(|| "localsend-selected".into())
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .px(px(18.))
                    .py(px(12.))
                    .rounded(px(14.))
                    .bg(argb(p.card_fill()))
                    .border_1()
                    .border_color(argb(p.accent))
                    .child(lab::text_block(&title, &detail, p))
                    .child(ui::button(
                        "localsend-send-selected",
                        if has_files && self.localsend.is_running() {
                            "发送所选文件"
                        } else if !self.localsend.is_running() {
                            "LocalSend 未启动"
                        } else {
                            "先选择文件"
                        },
                        ui::ButtonVariant::Accent,
                        p,
                        cx.listener(move |this, _, _, cx| {
                            this.send_to_local(send_peer.clone(), cx);
                        }),
                    ))
                    .into_any_element(),
            );
        }

        // Xiaomi capability cards (send, mirror, independent apps, camera, pin).
        if self.radar_filter != RadarFilter::LocalSend {
            blocks.push(
                div()
                    .mt(px(4.))
                    .child(lab::section_label("小米设备", p))
                    .into_any_element(),
            );
            if self.peers.is_empty() {
                if self.discovering {
                    blocks.push(ui::empty_state(
                        "empty-peers",
                        ui::Icon::Phone,
                        "正在查找附近的小米设备…",
                        "请确认手机与本机连接同一个 Wi-Fi，并打开「小米互传」",
                        p,
                    ));
                } else {
                    blocks.push(ui::empty_state(
                        "empty-peers",
                        ui::Icon::Phone,
                        "没有已发现的小米设备",
                        "启动接收服务后点击「刷新」，或输入手机 IP:端口 手动探测",
                        p,
                    ));
                }
            } else {
                let cards: Vec<gpui::AnyElement> = self
                    .peers
                    .iter()
                    .map(|peer| {
                        let target = peer.clone();
                        let send = cx.listener(move |this, _, _window, cx| {
                            this.send_to(target.clone(), cx);
                        });
                        let is_computer = peer.is_computer();
                        let mirror_peer = peer.clone();
                        let on_mirror = (!is_computer).then(|| {
                            Box::new(cx.listener(move |this, _, _window, cx| {
                                this.start_mirror(mirror_peer.clone(), false, cx);
                            })) as ui::ClickHandler
                        });
                        let apps_peer = peer.clone();
                        let on_independent_apps = (peer.same_account && !is_computer).then(|| {
                            Box::new(cx.listener(move |this, _, _window, cx| {
                                this.start_independent_app_picker(apps_peer.clone(), cx);
                            })) as ui::ClickHandler
                        });
                        let relay_peer = peer.clone();
                        let on_app_relay = (peer.same_account && !is_computer).then(|| {
                            Box::new(cx.listener(move |this, _, _window, cx| {
                                this.start_app_window(
                                    relay_peer.clone(),
                                    String::new(),
                                    String::new(),
                                    cx,
                                );
                            })) as ui::ClickHandler
                        });
                        let cam_peer = peer.clone();
                        let on_camera = (peer.same_account && !is_computer).then(|| {
                            Box::new(cx.listener(move |this, _, _window, cx| {
                                this.start_camera(cam_peer.clone(), cx);
                            })) as ui::ClickHandler
                        });
                        let pin_did = peer.did.clone();
                        let on_pin = cx.listener(move |this, _, _window, cx| {
                            this.toggle_pin_peer(pin_did.clone(), cx);
                        });
                        let pinned = self
                            .settings
                            .pinned_did
                            .as_deref()
                            .is_some_and(|p| p.eq_ignore_ascii_case(&peer.did));
                        ui::peer_card(
                            ui::PeerCardInfo {
                                device: ui::DeviceIcon::xiaomi(peer.device_type),
                                did: &peer.did,
                                name: &peer.name,
                                addr: &format!("{}:{}", peer.ip, peer.port),
                                same_account: peer.same_account,
                                is_computer,
                                pinned,
                                enabled: has_files && !busy,
                                on_pin: Some(Box::new(on_pin) as ui::ClickHandler),
                                on_mirror,
                                on_independent_apps,
                                on_app_relay,
                                on_camera,
                            },
                            p,
                            (
                                &self.hover_flag_by(&peer.did),
                                self.on_hover_by(&peer.did, cx),
                            ),
                            send,
                        )
                    })
                    .collect();
                blocks.push(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(8.))
                        .children(cards)
                        .into_any_element(),
                );
            }
        }

        // Discovery settings card: status, LocalSend switch, manual probe, name.
        let manage_protocol = cx.listener(|this, _, _, cx| {
            this.settings_section = SettingsSection::Protocol;
            this.switch_tab(Tab::Settings, cx);
        });
        let toggle_localsend = cx.listener(|this, _, _window, cx| {
            this.toggle_localsend(cx);
        });
        let edit_device_name = cx.listener(|this, _, _, cx| {
            this.settings_section = SettingsSection::Protocol;
            this.switch_tab(Tab::Settings, cx);
        });
        let manual_row = lab::row(
            false,
            p,
            vec![
                div()
                    .w(px(84.))
                    .flex_shrink_0()
                    .text_size(px(ui::BODY.size))
                    .line_height(px(ui::BODY.line))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(argb(p.text))
                    .child("手动地址")
                    .into_any_element(),
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .child(self.manual_addr_input.clone())
                    .into_any_element(),
                ui::button(
                    "share-manual-probe",
                    "探测",
                    ui::ButtonVariant::Standard,
                    p,
                    probe_manual,
                ),
            ],
        );
        let discovery_card = lab::card(
            "share-discovery",
            p,
            vec![
                lab::card_title("发现设置", Vec::new(), p),
                lab::row(
                    false,
                    p,
                    vec![
                        lab::text_block(
                            "小米互传",
                            &format!(
                                "自动发现 · {}",
                                if self.service.is_running() {
                                    "接收服务运行中"
                                } else {
                                    "接收服务未启动"
                                }
                            ),
                            p,
                        ),
                        ui::button(
                            "share-manage-protocol",
                            "管理",
                            ui::ButtonVariant::Standard,
                            p,
                            manage_protocol,
                        ),
                    ],
                ),
                self.switch_row(
                    "share-localsend",
                    ("LocalSend", "局域网发现 · HTTPS 接收"),
                    self.settings.localsend,
                    p,
                    toggle_localsend,
                    cx,
                ),
                manual_row,
                lab::row(
                    true,
                    p,
                    vec![
                        lab::text_block("本机广播名称", &self.settings.device_name, p),
                        ui::button(
                            "share-device-name",
                            "更改",
                            ui::ButtonVariant::Standard,
                            p,
                            edit_device_name,
                        ),
                    ],
                ),
                div()
                    .pt(px(8.))
                    .child(lab::hint(
                        "手动地址支持 192.168.1.50 或 192.168.1.50:53317；探测成功后设备会出现在雷达中",
                        p,
                    ))
                    .into_any_element(),
            ],
        );
        blocks.push(discovery_card);

        self.scroll_page("share-scroll", vec![lab::stack(blocks)], None, p, cx)
    }

    /// Tab: 文件传输 — quick send, receive settings, outgoing LocalSend
    /// tasks, incoming requests and unified history.
    fn render_transfers(&self, p: &ui::Palette, cx: &mut Context<Self>) -> gpui::AnyElement {
        use ui::lab;

        let open_inbox_footer = cx.listener(|this, _, _window, _cx| {
            this.open_inbox();
        });
        let open_inbox_row = cx.listener(|this, _, _window, _cx| {
            this.open_inbox();
        });
        let pick_files = cx.listener(|this, _, _window, cx| {
            this.pick_files();
            let _ = cx;
        });
        let pick_folders = cx.listener(|this, _, _window, _cx| {
            this.pick_folders();
        });
        let clear_picked = cx.listener(|this, _, _window, cx| {
            this.picked.clear();
            cx.notify();
        });
        let pick_inbox = cx.listener(|_this, _, _window, _cx| {
            if !SERVICE_ENABLED.load(Ordering::SeqCst) {
                return; // headless tests must not open a native dialog
            }
            NATIVE_DIALOG_ACTIVE.store(true, Ordering::SeqCst);
            std::thread::spawn(|| {
                let picked = crate::tray::pick_folder("选择文件接收目录")
                    .map(|dir| dir.to_string_lossy().into_owned());
                if let Ok(mut slot) = PICK_RESULT.lock() {
                    *slot = Some(picked);
                }
                NATIVE_DIALOG_ACTIVE.store(false, Ordering::SeqCst);
                PICK_DONE.store(true, Ordering::SeqCst);
            });
        });
        let mut blocks: Vec<gpui::AnyElement> = Vec::new();

        if !self.localsend.is_running() {
            let err = self.localsend.error.clone();
            blocks.push(ui::card(
                "card-localsend-off",
                p,
                [
                    div()
                        .text_size(px(ui::BODY_STRONG.size))
                        .line_height(px(ui::BODY_STRONG.line))
                        .font_weight(ui::BODY_STRONG.weight)
                        .child("LocalSend 协议未启动")
                        .into_any_element(),
                    div()
                        .text_size(px(ui::CAPTION.size))
                        .line_height(px(ui::CAPTION.line))
                        .text_color(argb(p.muted()))
                        .child(err.unwrap_or_else(|| {
                            "在「设置 → 协议」中开启后，可收发局域网 LocalSend v2 文件".to_owned()
                        }))
                        .into_any_element(),
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(8.))
                        .child(ui::button(
                            "transfers-goto-protocol",
                            "前往协议设置",
                            ui::ButtonVariant::Accent,
                            p,
                            cx.listener(|this, _, _, cx| {
                                this.settings_section = SettingsSection::Protocol;
                                this.switch_tab(Tab::Settings, cx);
                            }),
                        ))
                        .into_any_element(),
                ],
            ));
        }

        // Quick send is split into Xiaomi transfer and LocalSend sections,
        // each with its own drop/pick target and nearby device list.
        let mut quick_children: Vec<gpui::AnyElement> = vec![lab::card_title(
            "快速发送",
            vec![ui::hyperlink_button(
                SharedString::from("pick-folders"),
                Some(ui::Icon::FolderOpen),
                "选择文件夹…",
                !self.service.is_busy(),
                p,
                pick_folders,
            )],
            p,
        )];
        if !self.picked.is_empty() {
            let names: Vec<String> = self
                .picked
                .iter()
                .take(4)
                .map(|path| {
                    path.file_name().map_or_else(
                        || path.to_string_lossy().to_string(),
                        |name| name.to_string_lossy().to_string(),
                    )
                })
                .collect();
            let more = self.picked.len().saturating_sub(names.len());
            let summary = if more > 0 {
                format!("{} 等 {} 个文件", names.join(" / "), self.picked.len())
            } else {
                names.join(" / ")
            };
            quick_children.push(
                div()
                    .pb(px(12.))
                    .w_full()
                    .child(lab::row(
                        true,
                        p,
                        vec![
                            lab::text_block(
                                &format!("待发送 · {} 个文件", self.picked.len()),
                                &summary,
                                p,
                            ),
                            ui::button(
                                "transfers-clear-picked",
                                "清除",
                                ui::ButtonVariant::Standard,
                                p,
                                clear_picked,
                            ),
                        ],
                    ))
                    .into_any_element(),
            );
        }

        // Xiaomi transfer drop/click zone.
        let hover_flag = self.hover_flag_by("drop-zone-hover");
        let drag_flag = self.hover_flag_by("drop-zone-drag");
        let drop_zone = lab::drop_zone(
            "drop-zone",
            "drop-zone-hover",
            "drop-zone-drag",
            &hover_flag,
            &drag_flag,
            p,
            vec![
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .w(px(40.))
                    .h(px(40.))
                    .rounded(px(12.))
                    .bg(argb(p.bg_tertiary))
                    .child(lab::named_icon("send", 20., p.accent_text))
                    .into_any_element(),
                div()
                    .mt(px(4.))
                    .text_size(px(17.))
                    .line_height(px(24.))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(argb(p.text))
                    .child("拖拽文件到小米互传")
                    .into_any_element(),
                div()
                    .text_size(px(13.))
                    .line_height(px(18.))
                    .text_color(argb(p.muted()))
                    .child("或点击选择文件")
                    .into_any_element(),
            ],
        );
        let hover_listener = {
            let flag = hover_flag.clone();
            cx.listener(move |_, hovered: &bool, _window, cx| {
                if flag.get() != *hovered {
                    flag.set(*hovered);
                    cx.notify();
                }
            })
        };
        let drag_move = cx.listener(
            |this, event: &gpui::DragMoveEvent<gpui::ExternalPaths>, _window, cx| {
                let over = event.bounds.contains(&event.event.position);
                let flag = this.hover_flag_by("drop-zone-drag");
                if flag.get() != over {
                    flag.set(over);
                    cx.notify();
                }
            },
        );
        let xiaomi_zone = div()
            .id("transfer-drop")
            .debug_selector(|| "transfer-drop".into())
            .w_full()
            .cursor_pointer()
            .on_click(pick_files)
            .on_hover(hover_listener)
            .on_drag_move(drag_move)
            .on_drop(
                cx.listener(|this, paths: &gpui::ExternalPaths, _window, cx| {
                    this.hover_flag_by("drop-zone-drag").set(false);
                    this.handle_drop(paths.paths(), cx);
                }),
            )
            .child(drop_zone);

        // LocalSend drop/click zone (same staged files, separate protocol).
        let ls_hover_flag = self.hover_flag_by("drop-zone-localsend-hover");
        let ls_drag_flag = self.hover_flag_by("drop-zone-localsend-drag");
        let ls_drop_zone = lab::drop_zone(
            "drop-zone-localsend",
            "drop-zone-localsend-hover",
            "drop-zone-localsend-drag",
            &ls_hover_flag,
            &ls_drag_flag,
            p,
            vec![
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .w(px(40.))
                    .h(px(40.))
                    .rounded(px(12.))
                    .bg(argb(p.bg_tertiary))
                    .child(lab::named_icon("send", 20., p.accent_text))
                    .into_any_element(),
                div()
                    .mt(px(4.))
                    .text_size(px(17.))
                    .line_height(px(24.))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(argb(p.text))
                    .child("拖拽文件到 LocalSend")
                    .into_any_element(),
                div()
                    .text_size(px(13.))
                    .line_height(px(18.))
                    .text_color(argb(p.muted()))
                    .child("或点击选择文件")
                    .into_any_element(),
            ],
        );
        let ls_hover_listener = {
            let flag = ls_hover_flag.clone();
            cx.listener(move |_, hovered: &bool, _window, cx| {
                if flag.get() != *hovered {
                    flag.set(*hovered);
                    cx.notify();
                }
            })
        };
        let ls_drag_move = cx.listener(
            |this, event: &gpui::DragMoveEvent<gpui::ExternalPaths>, _window, cx| {
                let over = event.bounds.contains(&event.event.position);
                let flag = this.hover_flag_by("drop-zone-localsend-drag");
                if flag.get() != over {
                    flag.set(over);
                    cx.notify();
                }
            },
        );
        let pick_files_ls = cx.listener(|this, _, _window, cx| {
            this.pick_files();
            let _ = cx;
        });
        let localsend_zone = div()
            .id("transfer-drop-localsend")
            .debug_selector(|| "transfer-drop-localsend".into())
            .w_full()
            .cursor_pointer()
            .on_click(pick_files_ls)
            .on_hover(ls_hover_listener)
            .on_drag_move(ls_drag_move)
            .on_drop(
                cx.listener(|this, paths: &gpui::ExternalPaths, _window, cx| {
                    this.hover_flag_by("drop-zone-localsend-drag")
                        .set(false);
                    this.handle_drop(paths.paths(), cx);
                }),
            )
            .child(ls_drop_zone);

        let xiaomi_peers: Vec<Peer> = self.peers.clone();
        let mut xiaomi_rows: Vec<gpui::AnyElement> = Vec::with_capacity(xiaomi_peers.len());
        let xiaomi_len = xiaomi_peers.len();
        for (index, peer) in xiaomi_peers.into_iter().enumerate() {
            let target = peer.clone();
            xiaomi_rows.push(lab::row(
                index + 1 == xiaomi_len,
                p,
                vec![
                    lab::device_tile(ui::DeviceIcon::xiaomi(peer.device_type), 32., false, p),
                    lab::text_block(&peer.name, &format!("{}:{}", peer.ip, peer.port), p),
                    ui::button(
                        SharedString::from(format!("quick-xiaomi-send-{}", peer.did)),
                        "发送",
                        ui::ButtonVariant::Accent,
                        p,
                        cx.listener(move |this, _, _, cx| {
                            this.send_to(target.clone(), cx);
                        }),
                    ),
                ],
            ));
        }
        let xiaomi_devices: gpui::AnyElement = if xiaomi_rows.is_empty() {
            div()
                .pt(px(6.))
                .child(lab::hint(
                    "未发现小米互传设备，请在设备雷达页刷新查找",
                    p,
                ))
                .into_any_element()
        } else {
            div()
                .w_full()
                .pt(px(6.))
                .flex()
                .flex_col()
                .children(xiaomi_rows)
                .into_any_element()
        };
        let xiaomi_section = div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(lab::section_label("小米互传", p))
            .child(xiaomi_zone)
            .child(xiaomi_devices)
            .into_any_element();

        let ls_peers: Vec<crate::localsend::Peer> = self
            .localsend
            .peers
            .iter()
            .filter(|peer| !peer.offline())
            .cloned()
            .collect();
        let mut ls_rows: Vec<gpui::AnyElement> = Vec::with_capacity(ls_peers.len());
        let ls_len = ls_peers.len();
        for (index, peer) in ls_peers.into_iter().enumerate() {
            let target = peer.clone();
            ls_rows.push(lab::row(
                index + 1 == ls_len,
                p,
                vec![
                    lab::device_tile(
                        ui::DeviceIcon::localsend(&peer.device.info.device_type),
                        32.,
                        false,
                        p,
                    ),
                    lab::text_block(
                        peer.name(),
                        &format!("{} · {}", peer.protocol_label(), peer.address()),
                        p,
                    ),
                    ui::button(
                        SharedString::from(format!("quick-localsend-send-{index}")),
                        "发送",
                        ui::ButtonVariant::Accent,
                        p,
                        cx.listener(move |this, _, _, cx| {
                            this.send_to_local(target.clone(), cx);
                        }),
                    ),
                ],
            ));
        }
        let localsend_devices: gpui::AnyElement = if !self.localsend.is_running() {
            div()
                .pt(px(6.))
                .child(lab::hint(
                    "LocalSend 协议未启动，请在「设置 → 协议」中开启",
                    p,
                ))
                .into_any_element()
        } else if ls_rows.is_empty() {
            div()
                .pt(px(6.))
                .child(lab::hint(
                    "未发现在线的 LocalSend 设备，请在设备雷达页刷新查找",
                    p,
                ))
                .into_any_element()
        } else {
            div()
                .w_full()
                .pt(px(6.))
                .flex()
                .flex_col()
                .children(ls_rows)
                .into_any_element()
        };
        let localsend_section = div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(lab::section_label("LocalSend", p))
            .child(localsend_zone)
            .child(localsend_devices)
            .into_any_element();

        quick_children.push(
            div()
                .pt(px(12.))
                .w_full()
                .child(lab::grid(
                    vec![xiaomi_section],
                    vec![localsend_section],
                ))
                .into_any_element(),
        );
        blocks.push(lab::card("card-quick-send", p, quick_children));

        // Receive settings: inbox directory and receive policy.
        let inbox = self.settings.inbox_dir().to_string_lossy().to_string();
        blocks.push(lab::card(
            "card-receive-settings",
            p,
            vec![
                lab::card_title("接收设置", Vec::new(), p),
                lab::row(
                    false,
                    p,
                    vec![
                        lab::text_block("接收目录", &inbox, p),
                        ui::button(
                            "transfers-inbox-pick",
                            "更改…",
                            ui::ButtonVariant::Standard,
                            p,
                            pick_inbox,
                        ),
                        ui::hyperlink_button(
                            SharedString::from("transfers-open-inbox"),
                            Some(ui::Icon::FolderOpen),
                            "打开",
                            true,
                            p,
                            open_inbox_row,
                        ),
                    ],
                ),
                lab::row(
                    false,
                    p,
                    vec![
                        lab::text_block(
                            "自动接收",
                            "LocalSend 每次接收前确认；小米互传自动接收可信设备",
                            p,
                        ),
                        lab::pill("手动确认", p),
                    ],
                ),
                lab::row(
                    true,
                    p,
                    vec![
                        lab::text_block(
                            "安全校验",
                            "文件名净化 · 防目录穿越 · 临时文件校验后原子提交 · HTTPS 指纹钉扎",
                            p,
                        ),
                        lab::pill("已启用", p),
                    ],
                ),
            ],
        ));

        // Outgoing LocalSend tasks.
        blocks.push(
            div()
                .mt(px(4.))
                .child(lab::section_label("发送队列", p))
                .into_any_element(),
        );
        if self.localsend.tasks.is_empty() {
            blocks.push(
                div()
                    .debug_selector(|| "transfers-no-tasks".into())
                    .w_full()
                    .px(px(18.))
                    .py(px(12.))
                    .rounded(px(14.))
                    .bg(argb(p.card_fill()))
                    .border_1()
                    .border_color(argb(p.design_stroke()))
                    .child(lab::hint("没有正在进行的 LocalSend 发送任务", p))
                    .into_any_element(),
            );
        }
        let tasks: Vec<crate::localsend::Task> = self.localsend.tasks.clone();
        for (index, task) in tasks.iter().enumerate() {
            #[allow(clippy::cast_precision_loss)]
            let fraction = if task.snapshot.total_bytes > 0 {
                task.snapshot.sent_bytes as f32 / task.snapshot.total_bytes as f32
            } else if task.snapshot.phase == "completed" {
                1.0
            } else {
                0.0
            };
            let percent = (fraction.clamp(0.0, 1.0) * 100.0).round();
            let phase = match task.snapshot.phase.as_str() {
                "preparing" => "正在准备".to_owned(),
                "waiting" => "等待对方确认".to_owned(),
                "transferring" => format!("{percent:.0}%"),
                "completed" => "已完成".to_owned(),
                "failed" => "发送失败".to_owned(),
                "cancelled" => "已取消".to_owned(),
                other => other.to_owned(),
            };
            let mut subtitle = format!(
                "LocalSend · {phase} · {} / {}",
                format_bytes(task.snapshot.sent_bytes),
                format_bytes(task.snapshot.total_bytes)
            );
            if let Some(error) = &task.snapshot.error {
                subtitle.push_str(&format!(" · {error}"));
            }
            let task_id = task.id.clone();
            let retry_task = task.clone();
            let mut actions: Vec<gpui::AnyElement> = Vec::new();
            if task.finished {
                if matches!(task.snapshot.phase.as_str(), "failed" | "cancelled") {
                    actions.push(ui::button(
                        SharedString::from(format!("localsend-retry-{index}")),
                        "重试",
                        ui::ButtonVariant::Standard,
                        p,
                        cx.listener(move |this, _, _, cx| {
                            let stamp = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map_or(0, |d| d.as_secs());
                            let started = this.localsend.send(
                                retry_task.target_id.clone(),
                                retry_task.target_name.clone(),
                                retry_task.target.clone(),
                                retry_task.paths.clone(),
                                stamp,
                            );
                            if started.is_some() {
                                this.localsend.dismiss_task(&retry_task.id);
                            }
                            cx.notify();
                        }),
                    ));
                }
                actions.push(ui::button(
                    SharedString::from(format!("localsend-remove-{index}")),
                    "移除",
                    ui::ButtonVariant::Standard,
                    p,
                    cx.listener(move |this, _, _, cx| {
                        this.localsend.dismiss_task(&task_id);
                        cx.notify();
                    }),
                ));
            } else {
                actions.push(ui::button(
                    SharedString::from(format!("localsend-cancel-{index}")),
                    "取消",
                    ui::ButtonVariant::Standard,
                    p,
                    cx.listener(move |this, _, _, cx| {
                        this.localsend.cancel(&task_id);
                        cx.notify();
                    }),
                ));
            }
            blocks.push(ui::card(
                "card-task",
                p,
                [
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(ui::text_row(
                            &format!("发送到 {}", task.target_name),
                            &subtitle,
                            p,
                        ))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .gap(px(6.))
                                .children(actions)
                                .into_any_element(),
                        )
                        .into_any_element(),
                    ui::progress_bar(fraction, p),
                ],
            ));
        }

        // Incoming LocalSend sessions.
        blocks.push(
            div()
                .mt(px(4.))
                .child(lab::section_label("接收请求", p))
                .into_any_element(),
        );
        let sessions: Vec<mc_localsend::server::SessionSnapshot> = self.localsend.sessions.clone();
        if sessions.is_empty() {
            blocks.push(
                div()
                    .debug_selector(|| "transfers-no-incoming".into())
                    .w_full()
                    .px(px(18.))
                    .py(px(12.))
                    .rounded(px(14.))
                    .bg(argb(p.card_fill()))
                    .border_1()
                    .border_color(argb(p.design_stroke()))
                    .child(lab::hint(
                        "没有等待确认的接收请求；LocalSend 设备发来文件时会先在这里确认",
                        p,
                    ))
                    .into_any_element(),
            );
        }
        for (index, session) in sessions.iter().enumerate() {
            let count = session.files.len();
            let state = session.state.clone();
            #[allow(clippy::cast_precision_loss)]
            let fraction = if session.total_size > 0 {
                session.received_bytes as f32 / session.total_size as f32
            } else if state == "done" {
                1.0
            } else {
                0.0
            };
            let percent = (fraction.clamp(0.0, 1.0) * 100.0).round();
            let title = match state.as_str() {
                "pending" => format!("接收请求 · {}", session.sender.alias),
                "active" | "done" => format!("正在接收 · {}", session.sender.alias),
                _ => format!("已拒绝 · {}", session.sender.alias),
            };
            let subtitle = match state.as_str() {
                "pending" => format!(
                    "LocalSend · {count} 个文件 · {}",
                    format_bytes(session.total_size)
                ),
                "active" => format!(
                    "LocalSend · {percent:.0}% · {} / {}",
                    format_bytes(session.received_bytes),
                    format_bytes(session.total_size)
                ),
                "done" => format!(
                    "LocalSend · 已保存 {count} 个文件到接收目录 · {}",
                    format_bytes(session.total_size)
                ),
                _ => format!("LocalSend · {count} 个文件未接收"),
            };
            let session_id = session.session_id.clone();
            let mut actions: Vec<gpui::AnyElement> = Vec::new();
            if state == "pending" {
                let accept_id = session_id.clone();
                let decline_id = session_id.clone();
                actions.push(ui::button(
                    SharedString::from(format!("localsend-accept-{index}")),
                    "接受",
                    ui::ButtonVariant::Accent,
                    p,
                    cx.listener(move |this, _, _, cx| {
                        if this.localsend.accept(&accept_id) {
                            this.push_log(LogEntry::info("已接受 LocalSend 接收请求"));
                        }
                        cx.notify();
                    }),
                ));
                actions.push(ui::button(
                    SharedString::from(format!("localsend-decline-{index}")),
                    "拒绝",
                    ui::ButtonVariant::Standard,
                    p,
                    cx.listener(move |this, _, _, cx| {
                        if this.localsend.decline(&decline_id) {
                            this.push_log(LogEntry::warn("已拒绝 LocalSend 接收请求"));
                        }
                        cx.notify();
                    }),
                ));
            } else if state == "done" {
                let paths: Vec<std::path::PathBuf> = session
                    .files
                    .iter()
                    .filter_map(|file| file.saved_path.clone())
                    .map(std::path::PathBuf::from)
                    .collect();
                if let Some(path) = paths.first().cloned() {
                    actions.push(ui::hyperlink_button(
                        SharedString::from(format!("localsend-open-{index}")),
                        Some(ui::Icon::FolderOpen),
                        "打开所在位置",
                        true,
                        p,
                        cx.listener(move |this, _, _, _cx| {
                            let fallback = this.settings.inbox_dir();
                            crate::tray::reveal_in_explorer(&path, &fallback);
                        }),
                    ));
                }
            }
            blocks.push(ui::card(
                "card-session",
                p,
                [
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(ui::text_row(&title, &subtitle, p))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .gap(px(6.))
                                .children(actions)
                                .into_any_element(),
                        )
                        .into_any_element(),
                    ui::progress_bar(fraction, p),
                ],
            ));
        }

        // History.
        blocks.push(lab::card(
            "card-history",
            p,
            vec![
                lab::card_title(
                    "传输历史",
                    vec![ui::hyperlink_button(
                        SharedString::from("open-inbox"),
                        Some(ui::Icon::FolderOpen),
                        "打开接收目录",
                        true,
                        p,
                        open_inbox_footer,
                    )],
                    p,
                ),
                self.transfer_history("小米互传与 LocalSend 的收发记录都会显示在这里", p, cx),
            ],
        ));

        self.scroll_page("transfers-scroll", vec![lab::stack(blocks)], None, p, cx)
    }

    /// Tab: 通知 — Xiaomi notification sync, subscription list and permission.
    fn render_notifications(&self, p: &ui::Palette, cx: &mut Context<Self>) -> gpui::AnyElement {
        let toggle_notif = cx.listener(|this, _, _window, cx| {
            this.toggle_notification_sync();
            cx.notify();
        });
        let open_config = cx.listener(|this, _, _window, cx| {
            this.open_notification_config();
            cx.notify();
        });
        let reload_config = cx.listener(|this, _, _window, cx| {
            this.reload_notification_config();
            cx.notify();
        });
        let notif_on = self.settings.notification_sync;
        let caption = |text: &str, colour| {
            div()
                .text_size(px(ui::CAPTION.size))
                .line_height(px(ui::CAPTION.line))
                .text_color(argb(colour))
                .child(text.to_owned())
                .into_any_element()
        };
        let mut items: Vec<gpui::AnyElement> = vec![ui::section_header("通知同步", [])];
        let mut notif_sync_children: Vec<gpui::AnyElement> = vec![
            self.switch_row(
                "notif-sync",
                (
                    "同步手机锁屏通知",
                    "仅支持同账号小米设备；手机锁屏时收到的通知以 Windows 通知显示（手机需确认授权）",
                ),
                notif_on,
                p,
                toggle_notif,
                cx,
            ),
            caption(
                &self.notification_sync.summary(),
                if notif_on {
                    p.text_secondary
                } else {
                    p.text_tertiary
                },
            ),
        ];
        if !self.local_clients.is_empty() {
            notif_sync_children.push(caption(
                &format!(
                    "已检测到本机登录：{}；对应手机应用的通知同步已暂停，退出桌面客户端后自动恢复",
                    self.local_clients.labels().join("、")
                ),
                p.muted(),
            ));
        }
        items.push(ui::card("card-notif-sync", p, notif_sync_children));
        items.push(div().h(px(8.)).into_any_element());
        items.push(ui::section_header("应用订阅", []));
        items.push(ui::card(
            "card-notif-apps",
            p,
            [
                caption(
                    "订阅名单保存在本机 JSON 文件里；名单外的应用不会转发，修改后可重新加载生效。",
                    p.muted(),
                ),
                div()
                    .flex()
                    .flex_row()
                    .gap(px(4.))
                    .child(ui::hyperlink_button(
                        SharedString::from("notif-open-config"),
                        Some(ui::Icon::FolderOpen),
                        "打开订阅名单 (JSON)",
                        true,
                        p,
                        open_config,
                    ))
                    .child(ui::hyperlink_button(
                        SharedString::from("notif-reload"),
                        Some(ui::Icon::ArrowClockwise),
                        "重新加载名单",
                        true,
                        p,
                        reload_config,
                    ))
                    .into_any_element(),
            ],
        ));
        items.push(div().h(px(8.)).into_any_element());
        items.push(ui::section_header("通知权限", []));
        let permission: Vec<gpui::AnyElement> = match self.notif_permission.warning() {
            Some(warn) => vec![
                div()
                    .p(px(8.))
                    .rounded(px(6.))
                    .bg(argb(p.caution_bg))
                    .child(caption(warn, p.caution))
                    .into_any_element(),
                ui::hyperlink_button(
                    SharedString::from("open-win-notif-settings"),
                    None,
                    "打开 Windows 通知设置",
                    true,
                    p,
                    cx.listener(|_, _, _, _| {
                        Self::open_external("ms-settings:notifications");
                    }),
                ),
            ],
            None => vec![caption(
                "Windows 通知权限正常，通知可以显示在操作中心。",
                p.muted(),
            )],
        };
        items.push(ui::card("card-notif-permission", p, permission));
        items.push(div().h(px(8.)).into_any_element());
        items.push(ui::section_header("验证码", []));
        items.push(ui::card(
            "card-notif-captcha",
            p,
            [caption(
                "默认不自动提取或复制验证码，避免敏感内容进入普通日志与剪贴板历史。",
                p.muted(),
            )],
        ));
        self.scroll_page("notifications-scroll", items, None, p, cx)
    }

    /// Tab: 妙享桌面 — Xiaomi mirroring entries and decoder diagnostics.
    fn render_desktop(&self, p: &ui::Palette, cx: &mut Context<Self>) -> gpui::AnyElement {
        let mut items: Vec<gpui::AnyElement> = Vec::new();
        items.push(ui::section_header("小米设备", []));
        let phones: Vec<Peer> = self
            .peers
            .iter()
            .filter(|peer| !peer.is_computer())
            .cloned()
            .collect();
        if phones.is_empty() {
            items.push(ui::empty_state(
                "desktop-empty",
                ui::Icon::Phone,
                "未发现可投屏的小米设备",
                "请先启动小米互传服务并刷新设备；LocalSend 设备不支持投屏",
                p,
            ));
        }
        for (index, peer) in phones.iter().enumerate() {
            let mirror_peer = peer.clone();
            let apps_peer = peer.clone();
            let can_apps = peer.same_account;
            let detail = if peer.same_account {
                "已连接同账号 · 可打开主屏投屏或独立应用"
            } else {
                "未登录同一小米账号 · 投屏需手机端确认，独立应用不可用"
            };
            let mut actions: Vec<gpui::AnyElement> = vec![ui::button(
                SharedString::from(format!("desktop-mirror-{index}")),
                "打开主屏",
                ui::ButtonVariant::Accent,
                p,
                cx.listener(move |this, _, _, cx| {
                    this.start_mirror(mirror_peer.clone(), false, cx);
                }),
            )];
            if can_apps {
                actions.push(ui::button(
                    SharedString::from(format!("desktop-apps-{index}")),
                    "独立应用",
                    ui::ButtonVariant::Standard,
                    p,
                    cx.listener(move |this, _, _, cx| {
                        this.start_independent_app_picker(apps_peer.clone(), cx);
                    }),
                ));
            }
            items.push(ui::card(
                "card-desktop-peer",
                p,
                [div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(ui::text_row(
                        &peer.name,
                        &format!("{}:{} · {detail}", peer.ip, peer.port),
                        p,
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(px(6.))
                            .children(actions)
                            .into_any_element(),
                    )
                    .into_any_element()],
            ));
        }
        items.push(div().h(px(8.)).into_any_element());
        items.push(ui::section_header("连接与解码", []));
        items.push(ui::card(
            "card-desktop-hevc",
            p,
            [div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(ui::text_row(
                    "HEVC 解码器",
                    "投屏与相机使用系统 HEVC 扩展解码，缺失时会给出安装提示",
                    p,
                ))
                .child(ui::button(
                    "desktop-hevc-check",
                    "检测 HEVC",
                    ui::ButtonVariant::Standard,
                    p,
                    cx.listener(|this, _, _, cx| {
                        let available = this.check_hevc_and_warn(cx);
                        this.push_log(if available {
                            LogEntry::success("HEVC 解码器可用")
                        } else {
                            LogEntry::warn("未检测到 HEVC 解码器")
                        });
                    }),
                ))
                .into_any_element()],
        ));
        self.scroll_page("desktop-scroll", items, None, p, cx)
    }

    /// Tab: 手机相机 — Xiaomi camera preview entries.
    fn render_camera(&self, p: &ui::Palette, cx: &mut Context<Self>) -> gpui::AnyElement {
        let mut items: Vec<gpui::AnyElement> = Vec::new();
        items.push(ui::section_header("选择设备", []));
        let phones: Vec<Peer> = self
            .peers
            .iter()
            .filter(|peer| peer.same_account && !peer.is_computer())
            .cloned()
            .collect();
        if phones.is_empty() {
            items.push(ui::empty_state(
                "camera-empty",
                ui::Icon::Phone,
                "没有可用的同账号手机",
                "相机预览需要同账号的小米手机；LocalSend 设备不支持相机",
                p,
            ));
        }
        for (index, peer) in phones.iter().enumerate() {
            let cam_peer = peer.clone();
            items.push(ui::card(
                "card-camera-peer",
                p,
                [div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(ui::text_row(
                        &peer.name,
                        &format!("同账号 · {}:{} · 按需启动相机预览", peer.ip, peer.port),
                        p,
                    ))
                    .child(ui::button(
                        SharedString::from(format!("camera-start-{index}")),
                        "启动相机",
                        ui::ButtonVariant::Accent,
                        p,
                        cx.listener(move |this, _, _, cx| {
                            this.start_camera(cam_peer.clone(), cx);
                        }),
                    ))
                    .into_any_element()],
            ));
        }
        items.push(div().h(px(8.)).into_any_element());
        items.push(ui::card(
            "card-camera-note",
            p,
            [div()
                .text_size(px(ui::CAPTION.size))
                .line_height(px(ui::CAPTION.line))
                .text_color(argb(p.muted()))
                .child("预览窗口按需创建，关闭后释放解码与视频资源；LocalSend 协议不提供相机能力。")
                .into_any_element()],
        ));
        self.scroll_page("camera-scroll", items, None, p, cx)
    }

    /// Opens the native multi-file picker; the poll loop either sends the
    /// result to a pending tray target or stages it in `picked`.
    fn pick_files(&mut self) -> bool {
        if self.service.is_busy()
            || !SERVICE_ENABLED.load(Ordering::SeqCst)
            || NATIVE_DIALOG_ACTIVE.swap(true, Ordering::SeqCst)
        {
            return false;
        }
        std::thread::spawn(|| {
            let picked = crate::tray::pick_files("选择要发送的文件").unwrap_or_default();
            if let Ok(mut slot) = FILES_RESULT.lock() {
                *slot = Some(picked);
            }
            NATIVE_DIALOG_ACTIVE.store(false, Ordering::SeqCst);
            FILES_DONE.store(true, Ordering::SeqCst);
        });
        true
    }

    /// Consumes a native picker result. A tray target takes the selection
    /// straight to that peer (including LocalSend's pinned target); otherwise
    /// the selection is staged as before. Returns whether visible state changed.
    fn accept_picked_files(&mut self, picked: Vec<std::path::PathBuf>) -> bool {
        if let Some(target) = self.pending_tray_target.take() {
            if picked.is_empty() {
                return false;
            }
            self.radar_drop_peer_detached(&target, &picked);
            return true;
        }
        if picked.is_empty() {
            return false;
        }
        self.picked = picked;
        self.log.push(LogEntry::info(format!(
            "已选择 {} 个文件，点击附近设备发送",
            self.picked.len()
        )));
        if self.shelf_visible && !self.shelf_sending() {
            let picked_for_shelf = self.picked.clone();
            let _ = self.shelf_stage_paths_raw(&picked_for_shelf);
        }
        true
    }

    /// Opens the native multi-folder picker and recursively expands chosen folders.
    fn pick_folders(&mut self) {
        if self.service.is_busy() || !SERVICE_ENABLED.load(Ordering::SeqCst) {
            return;
        }
        NATIVE_DIALOG_ACTIVE.store(true, Ordering::SeqCst);
        std::thread::spawn(|| {
            let folders = crate::tray::pick_folders("选择要发送的文件夹").unwrap_or_default();
            let expanded = mc_daemon::native_send::expand_send_paths(&folders);
            if let Ok(mut slot) = FILES_RESULT.lock() {
                *slot = Some(expanded);
            }
            NATIVE_DIALOG_ACTIVE.store(false, Ordering::SeqCst);
            FILES_DONE.store(true, Ordering::SeqCst);
        });
    }

    /// Returns the hover flag for `key`, creating it on first use.
    ///
    /// `RefCell` so render methods, which only get `&self`, can register new
    /// flags lazily instead of pre-declaring every key.
    fn hover_flag_by(&self, key: &str) -> ui::HoverFlag {
        self.hovered
            .borrow_mut()
            .entry(key.to_owned())
            .or_insert_with(ui::hover_flag)
            .clone()
    }

    /// A listener that mirrors the pointer state into `key`'s hover flag.
    fn on_hover_by(
        &self,
        key: &str,
        cx: &mut Context<Self>,
    ) -> impl Fn(&bool, &mut Window, &mut gpui::App) + 'static {
        let flag = self.hover_flag_by(key);
        cx.listener(move |_, state: &bool, _window, cx| {
            if flag.get() != *state {
                flag.set(*state);
                cx.notify();
            }
        })
    }

    /// Starts an outbound transfer right away.
    ///
    /// Used by drag-and-drop: Explorer hands us paths and a target in one
    /// gesture, so there is no intermediate "picked" state to show.
    fn send_files_now(&mut self, peer: Peer, files: Vec<std::path::PathBuf>) {
        self.pending_send_name = files
            .first()
            .and_then(|path| path.file_name())
            .map_or_else(|| "文件".to_owned(), |n| n.to_string_lossy().to_string());
        if self.service.send(&peer, files).is_none() {
            self.log
                .push(LogEntry::warn("已有任务正在进行，请稍候再试"));
        } else {
            self.log
                .push(LogEntry::info(format!("正在发送到 {}…", peer.name)));
        }
    }

    /// Files or folders dropped on either quick-send zone: recursively expand
    /// folders and stage them so the user picks a Xiaomi or LocalSend target.
    fn handle_drop(&mut self, paths: &[std::path::PathBuf], cx: &mut Context<Self>) {
        let files = mc_daemon::native_send::expand_send_paths(paths);
        if files.is_empty() {
            self.push_log(LogEntry::warn("拖入路径中未找到可发送的常规文件"));
            cx.notify();
            return;
        }
        let count = files.len();
        self.picked = files;
        self.push_log(LogEntry::info(format!(
            "已拖入 {count} 个文件，请选择小米互传或 LocalSend 设备发送"
        )));
        cx.notify();
    }

    /// Sends the picked files to `peer`.
    ///
    /// The picked list is handed to the worker and cleared here so the send
    /// box empties immediately; a failure is reported through the log.
    fn send_to(&mut self, peer: Peer, cx: &mut Context<Self>) {
        if self.picked.is_empty() {
            self.log.push(LogEntry::warn("请先选择要发送的文件"));
            cx.notify();
            return;
        }
        let files = std::mem::take(&mut self.picked);
        self.pending_send_name = files
            .first()
            .and_then(|path| path.file_name())
            .map_or_else(|| "文件".to_owned(), |n| n.to_string_lossy().to_string());
        if self.service.send(&peer, files).is_none() {
            self.log
                .push(LogEntry::warn("已有任务正在进行，请稍候再试"));
        } else {
            self.log
                .push(LogEntry::info(format!("正在发送到 {}…", peer.name)));
        }
        cx.notify();
    }

    /// Tab: 剪贴板 — the cross-device clipboard switch, manual connection controls, and sync log.
    fn render_clipboard(&self, p: &ui::Palette, cx: &mut Context<Self>) -> gpui::AnyElement {
        let on_toggle = cx.listener(|this, _, _window, cx| {
            this.toggle_clipboard();
            cx.notify();
        });
        let on_connect = cx.listener(|this, _, _window, cx| {
            this.manual_connect_clipboard(cx);
        });
        let on_disconnect = cx.listener(|this, _, _window, cx| {
            this.manual_disconnect_clipboard(cx);
        });
        let detail_entry = self.clipboard_detail.as_ref();
        let detail_view = detail_entry.map(|entry| {
            let text = entry.detail.clone();
            let copy_text = entry.detail.clone();
            let dismiss = cx.listener(|this, _, _, cx| {
                this.clipboard_detail = None;
                cx.notify();
            });
            let copy_detail = cx.listener(move |this, _, _, cx| {
                this.banner = Some(
                    match SystemPasteboard::new().write_text_local_only(&copy_text) {
                        Ok(()) => Banner::transient("剪贴板已复制", "仅复制到本机，不触发设备同步"),
                        Err(_) => Banner::transient("复制失败", "无法写入本机剪贴板"),
                    },
                );
                cx.notify();
            });
            div()
                .id("clipboard-detail-page")
                .debug_selector(|| "clipboard-detail-page".into())
                .flex_1()
                .min_h(px(0.))
                .bg(argb(p.bg))
                .p(px(24.))
                .flex()
                .flex_col()
                .gap(px(12.))
                .child(ui::section_header("剪贴板详情", []))
                .child(entry.metadata())
                .children((!entry.complete).then(|| div().child("仅预览，内容不完整，无法复制")))
                .child(ui::card(
                    "clipboard-detail",
                    p,
                    [div().flex_1().min_h(px(0.)).child(text).into_any_element()],
                ))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(8.))
                        .child(if entry.complete {
                            ui::button(
                                "clipboard-detail-copy",
                                "复制原文",
                                ui::ButtonVariant::Accent,
                                p,
                                copy_detail,
                            )
                        } else {
                            div()
                                .h(px(32.))
                                .px(px(11.))
                                .flex()
                                .items_center()
                                .rounded(px(4.))
                                .bg(argb(p.control_disabled))
                                .text_size(px(ui::BODY.size))
                                .text_color(argb(p.text_disabled))
                                .child("复制不可用")
                                .into_any_element()
                        })
                        .child(ui::button(
                            "clipboard-detail-close",
                            "关闭",
                            ui::ButtonVariant::Standard,
                            p,
                            dismiss,
                        ))
                        .into_any_element(),
                )
                .into_any_element()
        });
        let conn_status = if self.media_session_active() {
            "投屏期间由投屏通道自动同步剪贴板"
        } else if self.mesh_synced {
            "已连接同账号手机（00150323 Mesh）"
        } else if self.clipboard_connecting {
            "正在连接同账号手机…"
        } else if self.clipboard_user_disconnected {
            "已手动断开（点击「连接」恢复）"
        } else {
            "等待同账号手机自动连接（退避重试中）"
        };
        let conn_controls = div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .text_size(px(ui::CAPTION.size))
                            .line_height(px(ui::CAPTION.line))
                            .text_color(argb(if self.mesh_synced {
                                p.success
                            } else {
                                p.text_secondary
                            }))
                            .child(conn_status),
                    )
                    .child(if self.media_session_active() {
                        div()
                            .h(px(32.))
                            .px(px(11.))
                            .flex()
                            .items_center()
                            .rounded(px(4.))
                            .bg(argb(p.control_disabled))
                            .text_size(px(ui::BODY.size))
                            .text_color(argb(p.text_disabled))
                            .child("投屏中自动同步")
                            .into_any_element()
                    } else if self.mesh_synced || self.clipboard_connecting {
                        ui::button(
                            "clip-disconnect",
                            "断开",
                            ui::ButtonVariant::Standard,
                            p,
                            on_disconnect,
                        )
                    } else {
                        ui::button(
                            "clip-connect",
                            "连接",
                            ui::ButtonVariant::Accent,
                            p,
                            on_connect,
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .child(self.manual_addr_input.clone()),
                    )
                    .child(if self.media_session_active() {
                        div()
                            .h(px(32.))
                            .px(px(11.))
                            .min_w(px(48.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(4.))
                            .bg(argb(p.control_disabled))
                            .text_size(px(ui::BODY.size))
                            .text_color(argb(p.text_disabled))
                            .child("直连已暂停")
                            .into_any_element()
                    } else {
                        ui::button(
                            "clip-manual-connect",
                            "直连",
                            ui::ButtonVariant::Standard,
                            p,
                            cx.listener(|this, _, _window, cx| {
                                this.manual_connect_clipboard(cx);
                            }),
                        )
                    }),
            )
            .into_any_element();
        let note = div()
            .text_size(px(ui::BODY.size))
            .line_height(px(ui::BODY.line))
            .text_color(argb(p.text_secondary))
            .child("密码管理器与标记为敏感的内容不会被同步；手机锁屏通知里的短信验证码只复制到本机，不会回传手机。")
            .into_any_element();
        let divider = || {
            div()
                .h(px(1.))
                .w_full()
                .bg(argb(p.divider))
                .into_any_element()
        };
        let logs: gpui::AnyElement = if self.clipboard_logs.is_empty() {
            ui::empty_state(
                "empty-clipboard-logs",
                ui::Icon::History,
                "暂未收到或发出剪贴板更新",
                "手机与本机同步的文本会显示在这里，最近保留 30 条",
                p,
            )
        } else {
            let rows: Vec<_> = self
                .clipboard_logs
                .iter()
                .enumerate()
                .map(|(index, entry)| {
                    let copy_text = entry.detail.clone();
                    let copy = cx.listener(move |this, _, _, cx| {
                        this.banner = Some(
                            match SystemPasteboard::new().write_text_local_only(&copy_text) {
                                Ok(()) => Banner::transient(
                                    "剪贴板已复制",
                                    "仅复制到本机，不触发设备同步",
                                ),
                                Err(_) => Banner::transient("复制失败", "无法写入本机剪贴板"),
                            },
                        );
                        cx.notify();
                    });
                    let detail_entry = entry.clone();
                    let show_detail = cx.listener(move |this, _, _, cx| {
                        this.clipboard_detail = Some(detail_entry.clone());
                        cx.notify();
                    });
                    ui::clipboard_log_row(
                        ui::ClipboardLogRow {
                            inbound: entry.direction == ClipboardDirection::Incoming,
                            summary: &format!(
                                "{}{}",
                                entry.summary,
                                if entry.complete {
                                    ""
                                } else {
                                    " · 仅预览，内容不完整"
                                }
                            ),
                            detail: &entry.detail,
                            row_key: &index.to_string(),
                            metadata: &entry.metadata(),
                            copyable: entry.complete,
                        },
                        p,
                        copy,
                        show_detail,
                    )
                })
                .collect();
            div()
                .flex()
                .flex_col()
                .flex_shrink_0()
                .gap(px(2.))
                .children(rows)
                .into_any_element()
        };
        if let Some(detail_view) = detail_view {
            return detail_view;
        }
        self.scroll_page(
            "clipboard-scroll",
            vec![
                ui::section_header("跨设备剪贴板", []),
                ui::card(
                    "card-clipboard",
                    p,
                    [
                        self.switch_row(
                            "clip-row",
                            (
                                "与同账号设备双向同步剪贴板",
                                "复制的内容会同步到已登录同一小米账号的手机，手机复制的内容也会回到本机",
                            ),
                            self.settings.clipboard,
                            p,
                            on_toggle,
                            cx,
                        ),
                        divider(),
                        conn_controls,
                        divider(),
                        note,
                    ],
                ),
                div().h(px(8.)).into_any_element(),
                ui::section_header("剪贴板同步日志", []),
                logs,
            ],
            None,
            p,
            cx,
        )
    }

    /// Tab: 账号 — signed in: identity + sign out; signed out: start login.
    fn render_account(&self, p: &ui::Palette, cx: &mut Context<Self>) -> gpui::AnyElement {
        let sign_out = cx.listener(|this, _, _window, cx| {
            this.sign_out();
            cx.notify();
        });
        let login = cx.listener(|this, _, _window, cx| {
            this.begin_login();
            cx.notify();
        });
        let footer = div()
            .flex()
            .flex_row()
            .justify_end()
            .child(match &self.account_name {
                Some(_) => ui::button(
                    "sign-out",
                    "退出登录",
                    ui::ButtonVariant::Critical,
                    p,
                    sign_out,
                ),
                None => ui::button("login", "扫码登录", ui::ButtonVariant::Accent, p, login),
            });
        let body: gpui::AnyElement = match &self.account_name {
            Some(name) => {
                let initial = name
                    .chars()
                    .find(|c| c.is_alphanumeric())
                    .map_or_else(|| "?".to_owned(), |c| c.to_string());
                ui::card(
                    "card-account",
                    p,
                    [div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(14.))
                        .child(
                            // A PersonPicture-style avatar with the initial.
                            div()
                                .w(px(56.))
                                .h(px(56.))
                                .flex_shrink_0()
                                .rounded_full()
                                .bg(argb(p.accent))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(24.))
                                .line_height(px(28.))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(argb(p.on_accent))
                                .child(initial),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .child(
                                    div()
                                        .text_size(px(ui::SUBTITLE.size))
                                        .line_height(px(ui::SUBTITLE.line))
                                        .font_weight(ui::SUBTITLE.weight)
                                        .text_ellipsis()
                                        .child(name.clone()),
                                )
                                .child(
                                    div()
                                        .text_size(px(ui::CAPTION.size))
                                        .line_height(px(ui::CAPTION.line))
                                        .text_color(argb(p.text_secondary))
                                        .child("已登录 · 凭据与设备证书保存在本机"),
                                ),
                        )
                        .into_any_element()],
                )
            }
            None => ui::card(
                "card-account",
                p,
                [
                    div()
                        .text_size(px(ui::BODY.size))
                        .line_height(px(ui::BODY.line))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child("未登录小米账号")
                        .into_any_element(),
                    div()
                        .text_size(px(ui::CAPTION.size))
                        .line_height(px(ui::CAPTION.line))
                        .text_color(argb(p.text_secondary))
                        .child("登录后可与同账号手机免确认互传，并同步跨设备剪贴板与锁屏通知。")
                        .into_any_element(),
                ],
            ),
        };
        // The sign-out / login button stays pinned under the scrolling part.
        self.scroll_page(
            "account-scroll",
            vec![ui::section_header("小米账号", []), body],
            Some(footer.into_any_element()),
            p,
            cx,
        )
    }

    /// Tab: 设置 — sub-pages (常规 / 协议 / 通知与隐私 / 账号 / 诊断 / 接收与悬浮岛 / 关于)
    /// switched inside the same window.
    fn render_settings(&self, p: &ui::Palette, cx: &mut Context<Self>) -> gpui::AnyElement {
        let tabs: Vec<gpui::AnyElement> = SettingsSection::ALL
            .iter()
            .map(|section| {
                let section = *section;
                let active = self.settings_section == section;
                div()
                    .id(SharedString::from(format!(
                        "settings-tab-{}",
                        section.key()
                    )))
                    .debug_selector(move || format!("settings-tab-{}", section.key()))
                    .h(px(36.))
                    .px(px(12.))
                    .flex()
                    .items_center()
                    .rounded(px(6.))
                    .bg(argb(if active { p.bg_tertiary } else { 0x0000_0000 }))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.settings_section = section;
                        cx.notify();
                    }))
                    .child(
                        div()
                            .text_size(px(ui::BODY.size))
                            .line_height(px(ui::BODY.line))
                            .font_weight(if active {
                                gpui::FontWeight::SEMIBOLD
                            } else {
                                gpui::FontWeight::NORMAL
                            })
                            .text_color(argb(if active {
                                p.accent_text
                            } else {
                                p.text_secondary
                            }))
                            .child(section.label().to_owned()),
                    )
                    .into_any_element()
            })
            .collect();
        let tabs_row = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.))
            .px(px(24.))
            .pb(px(6.))
            .children(tabs)
            .into_any_element();

        if self.settings_section == SettingsSection::Account {
            return div()
                .flex()
                .flex_col()
                .flex_1()
                .min_h(px(0.))
                .child(tabs_row)
                .child(self.render_account(p, cx))
                .into_any_element();
        }

        let items = match self.settings_section {
            SettingsSection::Account => unreachable!(),
            SettingsSection::General => self.settings_general(p, cx),
            SettingsSection::Protocol => self.settings_protocol(p, cx),
            SettingsSection::Privacy => self.settings_privacy(p, cx),
            SettingsSection::Diagnostics => self.settings_diagnostics(p, cx),
            SettingsSection::Receive => self.settings_receive(p, cx),
            SettingsSection::About => self.settings_about(p, cx),
        };
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h(px(0.))
            .child(tabs_row)
            .child(self.scroll_page("settings-scroll", items, None, p, cx))
            .into_any_element()
    }

    /// Shared caption helper for settings cards.
    fn settings_caption(text: &str, colour: u32) -> gpui::AnyElement {
        div()
            .text_size(px(ui::CAPTION.size))
            .line_height(px(ui::CAPTION.line))
            .text_color(argb(colour))
            .child(text.to_owned())
            .into_any_element()
    }

    /// Shared heading helper for settings cards.
    fn settings_heading(text: &str) -> gpui::AnyElement {
        div()
            .text_size(px(ui::BODY.size))
            .line_height(px(ui::BODY.line))
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .child(text.to_owned())
            .into_any_element()
    }

    /// Shared divider helper for settings cards.
    fn settings_divider(p: &ui::Palette) -> gpui::AnyElement {
        div()
            .h(px(1.))
            .w_full()
            .bg(argb(p.divider))
            .into_any_element()
    }

    /// Settings → 常规: device name, startup, panel behaviour and mirror prefs.
    fn settings_general(&self, p: &ui::Palette, cx: &mut Context<Self>) -> Vec<gpui::AnyElement> {
        let toggle_launch = cx.listener(|this, _, _window, cx| {
            this.set_launch_at_login(!this.settings.launch_at_login);
            cx.notify();
        });
        let reset_trust = cx.listener(|this, _, _window, cx| {
            crate::trust::reset_key(&crate::trust::default_key_path());
            let _ = this.service.update_trust_capability(None, false);
            this.push_log(LogEntry::info("已重置跨端解锁密钥绑定"));
            cx.notify();
        });
        let toggle_service = cx.listener(|this, _, _window, cx| {
            this.toggle_service();
            cx.notify();
        });
        let xiaomi_status = match self.status {
            Status::Running(port) => format!("运行中 · UDP 端口 {port} · mDNS (_lyra-mdns._udp)"),
            Status::Stopped => "未运行".to_owned(),
        };
        let mut items: Vec<gpui::AnyElement> = vec![
            ui::section_header("常规", []),
            ui::card(
                "card-name",
                p,
                [
                    Self::settings_heading("本机广播名称"),
                    Self::settings_caption(
                        "用于局域网广播与投屏虚拟屏标题（修改后立即重启服务生效）。",
                        p.text_secondary,
                    ),
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .child(div().flex_1().min_w(px(0.)).child(self.device_name_input.clone()))
                        .child(ui::button(
                            "save-device-name",
                            "保存",
                            ui::ButtonVariant::Standard,
                            p,
                            cx.listener(|this, _, _window, cx| {
                                let val = this.device_name_input.read(cx).text().to_owned();
                                this.apply_device_name(val, cx);
                            }),
                        ))
                        .into_any_element(),
                ],
            ),
            div().h(px(8.)).into_any_element(),
            ui::section_header("小米互传服务", []),
            ui::card(
                "card-xiaomi-service",
                p,
                [div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(ui::text_row("小米互传接收服务", &xiaomi_status, p))
                    .child(ui::button(
                        "settings-toggle-service",
                        if self.status == Status::Stopped {
                            "启动"
                        } else {
                            "停止"
                        },
                        if self.status == Status::Stopped {
                            ui::ButtonVariant::Accent
                        } else {
                            ui::ButtonVariant::Critical
                        },
                        p,
                        toggle_service,
                    ))
                    .into_any_element()],
            ),
            div().h(px(8.)).into_any_element(),
            ui::section_header("启动与窗口", []),
            ui::card(
                "card-behavior",
                p,
                [
                    self.switch_row(
                        "launch-at-login",
                        (
                            "登录时自动启动",
                            "登录 Windows 时在后台启动 MILocalConnect（写入当前用户的启动项）",
                        ),
                        self.settings.launch_at_login,
                        p,
                        toggle_launch,
                        cx,
                    ),
                    Self::settings_divider(p),
                    self.switch_row(
                        "autostart",
                        (
                            "启动时自动开启接收服务",
                            "MILocalConnect 启动后立即广播并接收，不必再点「启动」",
                        ),
                        self.settings.autostart_service,
                        p,
                        cx.listener(|this, _, _window, cx| {
                            this.settings.autostart_service = !this.settings.autostart_service;
                            this.settings.save();
                            cx.notify();
                        }),
                        cx,
                    ),
                    Self::settings_divider(p),
                    self.switch_row(
                        "windows-hello-unlock",
                        (
                            "跨端 Windows Hello 解锁",
                            "手机锁屏开启投屏时，使用本机 Windows Hello 与独立 RSA-2048 密钥远程解锁",
                        ),
                        self.settings.windows_hello_unlock,
                        p,
                        cx.listener(|this, _, _window, cx| {
                            this.settings.windows_hello_unlock =
                                !this.settings.windows_hello_unlock;
                            this.settings.save();
                            let pub_hex = this.settings.windows_hello_unlock.then(|| {
                                crate::trust::load_public_key_hex(
                                    &crate::trust::default_key_path(),
                                )
                            }).flatten();
                            let avail = this.settings.windows_hello_unlock
                                && crate::trust::is_windows_hello_available();
                            let _ = this.service.update_trust_capability(pub_hex, avail);
                            cx.notify();
                        }),
                        cx,
                    ),
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(Self::settings_caption(
                            if crate::trust::load_public_key_hex(
                                &crate::trust::default_key_path(),
                            )
                            .is_some()
                            {
                                "本机已生成跨端解锁密钥"
                            } else {
                                "尚未绑定，首次锁屏投屏时将自动生成"
                            },
                            p.text_secondary,
                        ))
                        .child(ui::hyperlink_button(
                            SharedString::from("reset-trust-key"),
                            None,
                            "重置绑定",
                            true,
                            p,
                            reset_trust,
                        ))
                        .into_any_element(),
                ],
            ),
            div().h(px(8.)).into_any_element(),
            ui::section_header("妙享桌面", []),
            ui::card(
                "card-mirror-prefs",
                p,
                [
                    Self::settings_heading("妙享桌面滚轮速度"),
                    Self::settings_caption(
                        "每个鼠标滚轮刻度在手机画面中移动的像素数（1–1024，默认 96；触控板不受影响）",
                        p.text_secondary,
                    ),
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .child(self.mirror_wheel_input.clone()),
                        )
                        .child(ui::button(
                            "save-mirror-wheel",
                            "保存",
                            ui::ButtonVariant::Standard,
                            p,
                            cx.listener(|this, _, _window, cx| {
                                let raw = this.mirror_wheel_input.read(cx).text().to_owned();
                                this.apply_mirror_wheel_input(raw, cx);
                            }),
                        ))
                        .into_any_element(),
                    Self::settings_divider(p),
                    Self::settings_heading("妙享桌面默认音量"),
                    Self::settings_caption(
                        &format!(
                            "本机播放音量百分比，仅控制本机音量，不改变手机媒体音量（0–100，默认 {}）",
                            mirror_volume_percent(crate::settings::DEFAULT_MIRROR_VOLUME)
                        ),
                        p.text_secondary,
                    ),
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .child(self.mirror_volume_input.clone()),
                        )
                        .child(ui::button(
                            "save-mirror-volume",
                            "保存",
                            ui::ButtonVariant::Standard,
                            p,
                            cx.listener(|this, _, _window, cx| {
                                let raw = this.mirror_volume_input.read(cx).text().to_owned();
                                this.apply_mirror_volume_input(raw, cx);
                            }),
                        ))
                        .into_any_element(),
                    Self::settings_divider(p),
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .child(Self::settings_heading("独立应用显示密度"))
                                .child(Self::settings_caption(
                                    "打开手机独立应用窗口时的默认虚拟分辨率档位",
                                    p.text_secondary,
                                )),
                        )
                        .child(ui::button(
                            "mirror-default-scale",
                            match self.current_app_display_scale() {
                                AppDisplayScale::Native => "省电 2×",
                                AppDisplayScale::Tablet => "均衡 3×",
                                AppDisplayScale::Compact => "高清 3.6×",
                                AppDisplayScale::HighRes => "超紧凑 4×",
                            },
                            ui::ButtonVariant::Standard,
                            p,
                            cx.listener(|this, _, _window, cx| {
                                let next = match this.current_app_display_scale() {
                                    AppDisplayScale::Native => AppDisplayScale::Tablet,
                                    AppDisplayScale::Tablet => AppDisplayScale::Compact,
                                    AppDisplayScale::Compact => AppDisplayScale::HighRes,
                                    AppDisplayScale::HighRes => AppDisplayScale::Native,
                                };
                                this.settings.app_display_scale = next.as_str().to_owned();
                                this.settings.save();
                                cx.notify();
                            }),
                        ))
                        .into_any_element(),
                ],
            ),
        ];
        items.shrink_to_fit();
        items
    }

    /// Settings → 协议: Xiaomi service, LocalSend protocol and device name.
    fn settings_protocol(&self, p: &ui::Palette, cx: &mut Context<Self>) -> Vec<gpui::AnyElement> {
        let toggle_localsend = cx.listener(|this, _, _window, cx| {
            this.toggle_localsend(cx);
        });
        let localsend_status = if self.localsend.is_running() {
            format!(
                "运行中 · {} 端口 {} · 指纹 {} · {}",
                if self.settings.localsend_encrypt { "HTTPS" } else { "HTTP" },
                self.localsend
                    .port
                    .unwrap_or(mc_localsend::protocol::DEFAULT_PORT),
                &self.localsend.fingerprint[..self.localsend.fingerprint.len().min(12)],
                if !self.settings.localsend_auto_save {
                    "每次接收前确认"
                } else if self.settings.localsend_auto_save_favorites_only {
                    "自动接收收藏设备"
                } else {
                    "自动接收全部设备"
                }
            )
        } else if let Some(error) = &self.localsend.error {
            format!("启动失败：{error}")
        } else {
            "未运行 · 开启后在 UDP/TCP 53317 上提供 LocalSend v2 接收与发现".to_owned()
        };
        vec![
            ui::section_header("协议与网络", []),
            ui::card(
                "card-protocol",
                p,
                [
                    self.switch_row(
                        "localsend-discovery",
                        (
                            "LocalSend 协议",
                            "HTTPS 接收服务与局域网组播发现（224.0.0.167:53317）；证书指纹校验，不静默降级",
                        ),
                        self.settings.localsend,
                        p,
                        toggle_localsend,
                        cx,
                    ),
                    Self::settings_caption(
                        &localsend_status,
                        if self.localsend.is_running() {
                            p.text_secondary
                        } else if self.localsend.error.is_some() {
                            p.critical
                        } else {
                            p.text_tertiary
                        },
                    ),
                    Self::settings_divider(p),
                    self.switch_row(
                        "use-account",
                        (
                            "使用小米账号证书",
                            "关闭后降级为无账号广播（手机端需手动确认接收文件）",
                        ),
                        self.settings.use_account,
                        p,
                        cx.listener(|this, _, _window, cx| {
                            this.settings.use_account = !this.settings.use_account;
                            this.settings.save();
                            this.restart_service();
                            cx.notify();
                        }),
                        cx,
                    ),
                ],
            ),
            div().h(px(8.)).into_any_element(),
            ui::section_header("LocalSend 设置", []),
            ui::card(
                "card-localsend-settings",
                p,
                vec![
                    self.settings_input_row(
                        "save-localsend-alias",
                        "LocalSend 设备名称",
                        self.localsend_alias_input.clone(),
                        "保存",
                        p,
                        |this, raw, cx| this.apply_localsend_alias(raw, cx),
                        cx,
                    ),
                    Self::settings_caption(
                        "留空时跟随本机广播名称；修改后自动重启 LocalSend 协议。",
                        p.text_secondary,
                    ),
                    Self::settings_divider(p),
                    self.settings_input_row(
                        "save-localsend-port",
                        "监听端口（UDP/TCP）",
                        self.localsend_port_input.clone(),
                        "保存",
                        p,
                        |this, raw, cx| this.apply_localsend_port(raw, cx),
                        cx,
                    ),
                    Self::settings_divider(p),
                    self.switch_row(
                        "localsend-encrypt",
                        (
                            "启用 HTTPS 加密",
                            "关闭后使用明文 HTTP（兼容旧版 LocalSend）；证书指纹校验始终开启",
                        ),
                        self.settings.localsend_encrypt,
                        p,
                        cx.listener(|this, _, _window, cx| {
                            this.settings.localsend_encrypt = !this.settings.localsend_encrypt;
                            this.settings.save();
                            this.restart_localsend();
                            cx.notify();
                        }),
                        cx,
                    ),
                    Self::settings_divider(p),
                    self.switch_row(
                        "localsend-auto-save",
                        (
                            "自动接收文件",
                            "收到传输请求时直接接收并保存到接收目录，不再逐个确认",
                        ),
                        self.settings.localsend_auto_save,
                        p,
                        cx.listener(|this, _, _window, cx| {
                            this.settings.localsend_auto_save = !this.settings.localsend_auto_save;
                            this.settings.save();
                            this.sync_localsend_policy();
                            cx.notify();
                        }),
                        cx,
                    ),
                    Self::settings_divider(p),
                    self.switch_row(
                        "localsend-auto-save-favorites",
                        (
                            "仅自动接收收藏设备",
                            "开启自动接收后，只对收藏（星标）的 LocalSend 设备免确认；其他设备仍需手动接受",
                        ),
                        self.settings.localsend_auto_save_favorites_only,
                        p,
                        cx.listener(|this, _, _window, cx| {
                            this.settings.localsend_auto_save_favorites_only =
                                !this.settings.localsend_auto_save_favorites_only;
                            this.settings.save();
                            this.sync_localsend_policy();
                            cx.notify();
                        }),
                        cx,
                    ),
                    Self::settings_divider(p),
                    self.switch_row(
                        "localsend-pin-enabled",
                        (
                            "启用 PIN 保护",
                            "接收文件前要求发送方输入 4–8 位数字 PIN（需先在下方设置 PIN）",
                        ),
                        self.settings.localsend_pin_enabled,
                        p,
                        cx.listener(|this, _, _window, cx| {
                            if !this.settings.localsend_pin_enabled && this.settings.localsend_pin().is_none() {
                                this.banner = Some(Banner::error("请先设置 4–8 位数字 PIN，再启用 PIN 保护"));
                            } else {
                                this.settings.localsend_pin_enabled = !this.settings.localsend_pin_enabled;
                                this.settings.save();
                                this.sync_localsend_policy();
                            }
                            cx.notify();
                        }),
                        cx,
                    ),
                    self.settings_input_row(
                        "save-localsend-pin",
                        "PIN 码",
                        self.localsend_pin_input.clone(),
                        "保存",
                        p,
                        |this, raw, cx| this.apply_localsend_pin(raw, cx),
                        cx,
                    ),
                    Self::settings_divider(p),
                    self.switch_row(
                        "localsend-auto-finish",
                        (
                            "结束时自动关闭提示",
                            "传输完成后立即收起悬浮岛并关闭完成提示，不显示「已接收/发送完成」",
                        ),
                        self.settings.localsend_auto_finish,
                        p,
                        cx.listener(|this, _, _window, cx| {
                            this.settings.localsend_auto_finish = !this.settings.localsend_auto_finish;
                            this.settings.save();
                            cx.notify();
                        }),
                        cx,
                    ),
                    Self::settings_divider(p),
                    self.switch_row(
                        "localsend-verify-checksums",
                        (
                            "接收时验证文件校验和",
                            "接收完成后核对 SHA-256，校验不一致会标记失败",
                        ),
                        self.settings.localsend_verify_checksums,
                        p,
                        cx.listener(|this, _, _window, cx| {
                            this.settings.localsend_verify_checksums = !this.settings.localsend_verify_checksums;
                            this.settings.save();
                            this.sync_localsend_policy();
                            cx.notify();
                        }),
                        cx,
                    ),
                    Self::settings_divider(p),
                    self.switch_row(
                        "localsend-create-checksums",
                        (
                            "发送时生成文件校验和",
                            "发送文件前计算 SHA-256 供接收方验证，大文件会略微增加准备时间",
                        ),
                        self.settings.localsend_create_checksums,
                        p,
                        cx.listener(|this, _, _window, cx| {
                            this.settings.localsend_create_checksums = !this.settings.localsend_create_checksums;
                            this.settings.save();
                            this.sync_localsend_policy();
                            cx.notify();
                        }),
                        cx,
                    ),
                    Self::settings_divider(p),
                    self.switch_row(
                        "localsend-save-history",
                        (
                            "保存传输历史",
                            "在传输页保留最近的 LocalSend 发送/接收记录（最多 80 条）",
                        ),
                        self.settings.localsend_save_history,
                        p,
                        cx.listener(|this, _, _window, cx| {
                            this.settings.localsend_save_history = !this.settings.localsend_save_history;
                            this.settings.save();
                            cx.notify();
                        }),
                        cx,
                    ),
                ],
            ),
            Self::settings_caption(
                "LocalSend 与小米互传使用独立的协议栈与端口；同一台设备可能同时出现在两个协议里，雷达会按协议分别标注，不会合并。小米互传服务的启动/停止位于「常规」。在「设备雷达」中点击设备行右侧的星标可收藏/取消收藏 LocalSend 设备。",
                p.muted(),
            ),
        ]
    }

    /// Settings → 诊断: service health, logs and decoder checks.
    fn settings_diagnostics(
        &self,
        p: &ui::Palette,
        cx: &mut Context<Self>,
    ) -> Vec<gpui::AnyElement> {
        let refresh_all = cx.listener(|this, _, _window, cx| {
            let _ = this.refresh_all_protocols(cx);
        });
        let log_path = if self.demo {
            std::path::PathBuf::from(
                r"C:\Users\you\AppData\Local\MILocalConnect\milocalconnect.log",
            )
        } else {
            crate::logger::log_path()
        };
        let local_detail = if self.localsend.is_running() {
            format!(
                "HTTPS 端口 {} · 指纹 {}",
                self.localsend
                    .port
                    .unwrap_or(mc_localsend::protocol::DEFAULT_PORT),
                self.localsend.fingerprint
            )
        } else {
            "未运行".to_owned()
        };
        let xiaomi_detail = match self.status {
            Status::Running(port) => format!(
                "UDP 端口 {port} · DID {}",
                if self.did.is_empty() {
                    "—"
                } else {
                    &self.did
                }
            ),
            Status::Stopped => "未运行".to_owned(),
        };
        vec![
            ui::section_header("网络诊断", []),
            ui::card(
                "card-diagnostics-net",
                p,
                [
                    ui::text_row("小米互传", &xiaomi_detail, p),
                    Self::settings_divider(p),
                    ui::text_row("LocalSend", &local_detail, p),
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(8.))
                        .child(ui::button(
                            "settings-xiaomi-refresh",
                            "刷新附近设备（小米互传 + LocalSend）",
                            ui::ButtonVariant::Standard,
                            p,
                            refresh_all,
                        ))
                        .into_any_element(),
                    Self::settings_caption(
                        self.refresh_feedback.as_deref().unwrap_or(
                            "点击上方按钮同时查找小米互传与 LocalSend 设备，刷新结果会显示在这里。",
                        ),
                        p.muted(),
                    ),
                    Self::settings_caption(
                        "若局域网无法发现设备：确认 Windows 防火墙已放行专用网络，并检查路由器是否开启组播；也可在设备雷达页输入 IP:端口 手动探测。",
                        p.muted(),
                    ),
                ],
            ),
            div().h(px(8.)).into_any_element(),
            ui::section_header("日志与解码", []),
            ui::card(
                "card-diagnostics-logs",
                p,
                [
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(Self::settings_caption(
                            &log_path.to_string_lossy(),
                            p.text_secondary,
                        ))
                        .child(ui::hyperlink_button(
                            SharedString::from("settings-open-log"),
                            Some(ui::Icon::DocumentText),
                            "打开日志文件",
                            true,
                            p,
                            cx.listener(|_, _, _, _| {
                                let path = crate::logger::ensure_exists();
                                let parent = path
                                    .parent()
                                    .map_or_else(std::env::temp_dir, std::path::Path::to_path_buf);
                                crate::tray::reveal_in_explorer(&path, &parent);
                            }),
                        ))
                        .into_any_element(),
                    Self::settings_divider(p),
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(ui::text_row(
                            "HEVC 解码器",
                            "投屏与相机使用系统 HEVC 扩展解码",
                            p,
                        ))
                        .child(ui::button(
                            "settings-hevc-check",
                            "检测 HEVC",
                            ui::ButtonVariant::Standard,
                            p,
                            cx.listener(|this, _, _, cx| {
                                let ok = this.check_hevc_and_warn(cx);
                                this.push_log(if ok {
                                    LogEntry::success("HEVC 解码器可用")
                                } else {
                                    LogEntry::warn("未检测到 HEVC 解码器")
                                });
                            }),
                        ))
                        .into_any_element(),
                ],
            ),
        ]
    }

    /// Settings → 通知与隐私: notification presentation, sound, event toggles,
    /// transfer approval and the Xiaomi device identity advertised to phones.
    fn settings_privacy(&self, p: &ui::Palette, cx: &mut Context<Self>) -> Vec<gpui::AnyElement> {
        let prefs = &self.settings.notification_prefs;

        // Presentation style.
        let mut style_chips: Vec<gpui::AnyElement> = Vec::new();
        for (style, key, label) in [
            (
                NotificationStyle::Custom,
                "custom",
                "Fluent 本机提示",
            ),
            (NotificationStyle::System, "system", "系统通知"),
            (NotificationStyle::Off, "off", "关闭弹窗"),
        ] {
            let active = prefs.style == style;
            style_chips.push(
                div()
                    .id(SharedString::from(format!("notification-style-{key}")))
                    .h(px(30.))
                    .px(px(12.))
                    .rounded(px(6.))
                    .flex()
                    .items_center()
                    .cursor_pointer()
                    .bg(argb(if active { p.accent } else { p.control }))
                    .text_size(px(ui::BODY.size))
                    .line_height(px(ui::BODY.line))
                    .font_weight(if active {
                        gpui::FontWeight::SEMIBOLD
                    } else {
                        gpui::FontWeight::NORMAL
                    })
                    .text_color(argb(if active {
                        p.on_accent
                    } else {
                        p.text_secondary
                    }))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.update_notification_preferences(|prefs| prefs.style = style);
                        cx.notify();
                    }))
                    .child(label)
                    .into_any_element(),
            );
        }

        // Auto-dismiss duration for the local Fluent banner.
        let mut duration_chips: Vec<gpui::AnyElement> = Vec::new();
        for seconds in [4_u16, 6, 8, 12] {
            let active = prefs.effective_duration_secs() == seconds;
            duration_chips.push(
                div()
                    .id(SharedString::from(format!("notification-duration-{seconds}")))
                    .h(px(28.))
                    .px(px(10.))
                    .rounded(px(6.))
                    .flex()
                    .items_center()
                    .cursor_pointer()
                    .bg(argb(if active { p.accent } else { p.control }))
                    .text_size(px(ui::CAPTION.size))
                    .line_height(px(ui::CAPTION.line))
                    .text_color(argb(if active {
                        p.on_accent
                    } else {
                        p.text_secondary
                    }))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.update_notification_preferences(|prefs| {
                            prefs.duration_secs = seconds;
                        });
                        cx.notify();
                    }))
                    .child(format!("{seconds} 秒"))
                    .into_any_element(),
            );
        }

        // System sound presets.
        let mut sound_chips: Vec<gpui::AnyElement> = Vec::new();
        for (preset, key, label) in [
            (
                mc_core::notification_center::SystemSoundPreset::Default,
                "default",
                "默认",
            ),
            (
                mc_core::notification_center::SystemSoundPreset::Mail,
                "mail",
                "邮件",
            ),
            (
                mc_core::notification_center::SystemSoundPreset::Reminder,
                "reminder",
                "提醒",
            ),
            (
                mc_core::notification_center::SystemSoundPreset::Im,
                "im",
                "即时通讯",
            ),
            (
                mc_core::notification_center::SystemSoundPreset::Chime,
                "chime",
                "提示音",
            ),
        ] {
            let active = matches!(
                &prefs.sound,
                mc_core::notification_center::NotificationSound::System(selected)
                    if *selected == preset
            );
            sound_chips.push(
                div()
                    .id(SharedString::from(format!("notification-sound-preset-{key}")))
                    .h(px(28.))
                    .px(px(10.))
                    .rounded(px(6.))
                    .flex()
                    .items_center()
                    .cursor_pointer()
                    .bg(argb(if active { p.accent } else { p.control }))
                    .text_size(px(ui::CAPTION.size))
                    .line_height(px(ui::CAPTION.line))
                    .text_color(argb(if active {
                        p.on_accent
                    } else {
                        p.text_secondary
                    }))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.update_notification_preferences(|prefs| {
                            prefs.sound =
                                mc_core::notification_center::NotificationSound::System(preset);
                        });
                        cx.notify();
                    }))
                    .child(label)
                    .into_any_element(),
            );
        }
        let custom_sound_label = match &prefs.sound {
            mc_core::notification_center::NotificationSound::CustomFile(path) => path.clone(),
            mc_core::notification_center::NotificationSound::System(_) => {
                "当前使用系统预设".to_owned()
            }
        };
        let pick_sound = cx.listener(|_this, _, _window, _cx| {
            if !SERVICE_ENABLED.load(Ordering::SeqCst) {
                return; // headless tests must not open a native dialog
            }
            NATIVE_DIALOG_ACTIVE.store(true, Ordering::SeqCst);
            std::thread::spawn(|| {
                let picked = crate::tray::pick_sound_file("选择通知提示音")
                    .map(|path| path.to_string_lossy().into_owned());
                if let Ok(mut slot) = SOUND_PICK_RESULT.lock() {
                    *slot = Some(picked);
                }
                NATIVE_DIALOG_ACTIVE.store(false, Ordering::SeqCst);
                SOUND_PICK_DONE.store(true, Ordering::SeqCst);
            });
        });

        // Xiaomi device identity advertised to phones.
        let current_device_type = self.settings.effective_device_type();
        let mut device_chips: Vec<gpui::AnyElement> = Vec::new();
        for option in mc_proto::platform::COMPUTER_DEVICE_IDENTITIES {
            let active = current_device_type == option.device_type;
            let label = option.label;
            device_chips.push(
                div()
                    .id(SharedString::from(format!(
                        "privacy-device-type-{}",
                        option.slug
                    )))
                    .h(px(30.))
                    .px(px(12.))
                    .rounded(px(6.))
                    .flex()
                    .items_center()
                    .cursor_pointer()
                    .bg(argb(if active { p.accent } else { p.control }))
                    .text_size(px(ui::CAPTION.size))
                    .line_height(px(ui::CAPTION.line))
                    .font_weight(if active {
                        gpui::FontWeight::SEMIBOLD
                    } else {
                        gpui::FontWeight::NORMAL
                    })
                    .text_color(argb(if active {
                        p.on_accent
                    } else {
                        p.text_secondary
                    }))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let effective =
                            mc_proto::platform::set_lyra_device_type(option.device_type);
                        if this.settings.device_type == effective {
                            return;
                        }
                        this.settings.device_type = effective;
                        this.settings.save();
                        let running = this.service.is_running() || this.status != Status::Stopped;
                        if running {
                            this.push_log(LogEntry::info(format!(
                                "设备身份已切换为 {label}，正在重启接收服务…"
                            )));
                            this.restart_service();
                        } else {
                            this.push_log(LogEntry::info(format!(
                                "设备身份已切换为 {label}，将在启动接收服务后生效"
                            )));
                        }
                        cx.notify();
                    }))
                    .child(label)
                    .into_any_element(),
            );
        }
        let device_preview = mc_proto::platform::device_identity_option(current_device_type)
            .map(|option| {
                format!(
                    "手机端预览：{} · 上报型号 {} · lyraDeviceType {}",
                    option.phone_card_preview,
                    mc_proto::platform::model_name_for_device_type(option.device_type),
                    option.device_type
                )
            })
            .unwrap_or_default();

        vec![
            ui::section_header("通知与隐私", []),
            ui::card(
                "card-notification-prefs",
                p,
                [
                    Self::settings_heading("通知样式"),
                    Self::settings_caption(
                        "「本机提示」在应用内显示可自动收起的 Fluent 提示条；「系统通知」交给 Windows 通知中心；「关闭弹窗」不打扰你。手机锁屏通知同步仍由「通知」页的开关单独控制。",
                        p.text_secondary,
                    ),
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(6.))
                        .children(style_chips)
                        .into_any_element(),
                    Self::settings_divider(p),
                    Self::settings_heading("本机提示停留时长"),
                    Self::settings_caption(
                        "仅影响 Fluent 本机提示条；系统通知的停留时间由操作系统决定。",
                        p.text_secondary,
                    ),
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(6.))
                        .children(duration_chips)
                        .into_any_element(),
                ],
            ),
            div().h(px(8.)).into_any_element(),
            ui::card(
                "card-notification-events",
                p,
                [
                    Self::settings_heading("事件与传输授权"),
                    self.switch_row(
                        "notify-file-receive",
                        (
                            "文件接收通知",
                            "手机或电脑发来的文件接收完成时提醒",
                        ),
                        prefs.transfer.notify_file_receive,
                        p,
                        cx.listener(|this, _, _window, cx| {
                            this.update_notification_preferences(|prefs| {
                                prefs.transfer.notify_file_receive =
                                    !prefs.transfer.notify_file_receive;
                            });
                            cx.notify();
                        }),
                        cx,
                    ),
                    Self::settings_divider(p),
                    self.switch_row(
                        "notify-file-send",
                        ("文件发送通知", "向手机或电脑发送文件完成时提醒"),
                        prefs.transfer.notify_file_send,
                        p,
                        cx.listener(|this, _, _window, cx| {
                            this.update_notification_preferences(|prefs| {
                                prefs.transfer.notify_file_send =
                                    !prefs.transfer.notify_file_send;
                            });
                            cx.notify();
                        }),
                        cx,
                    ),
                    Self::settings_divider(p),
                    self.switch_row(
                        "notify-require-approval",
                        (
                            "接收文件前询问",
                            "不自动接收来件，接收前需确认；更改后立即作用于运行中的接收服务",
                        ),
                        prefs.transfer.require_transfer_approval,
                        p,
                        cx.listener(|this, _, _window, cx| {
                            this.update_notification_preferences(|prefs| {
                                prefs.transfer.require_transfer_approval =
                                    !prefs.transfer.require_transfer_approval;
                            });
                            let require =
                                this.settings.notification_prefs.transfer.require_transfer_approval;
                            if this.service.is_running()
                                && !this.service.set_transfer_approval(require)
                            {
                                this.push_log(LogEntry::warn(
                                    "传输授权设置已保存，但未能即时更新运行中的接收服务，请重启服务",
                                ));
                            }
                            cx.notify();
                        }),
                        cx,
                    ),
                    Self::settings_divider(p),
                    self.switch_row(
                        "notify-connection",
                        ("连接状态通知", "设备连接或断开时提醒"),
                        prefs.events.notify_connection,
                        p,
                        cx.listener(|this, _, _window, cx| {
                            this.update_notification_preferences(|prefs| {
                                prefs.events.notify_connection =
                                    !prefs.events.notify_connection;
                            });
                            cx.notify();
                        }),
                        cx,
                    ),
                    Self::settings_divider(p),
                    self.switch_row(
                        "notify-clipboard",
                        ("剪贴板同步通知", "收到跨设备剪贴板时提醒；在手机端复制的内容可能包含敏感文本"),
                        prefs.events.notify_clipboard,
                        p,
                        cx.listener(|this, _, _window, cx| {
                            this.update_notification_preferences(|prefs| {
                                prefs.events.notify_clipboard =
                                    !prefs.events.notify_clipboard;
                            });
                            cx.notify();
                        }),
                        cx,
                    ),
                    Self::settings_divider(p),
                    self.switch_row(
                        "notify-phone-messages",
                        ("手机通知镜像提醒", "同步的手机锁屏通知到达时提醒；需在「通知」页开启通知同步"),
                        prefs.events.notify_phone_messages,
                        p,
                        cx.listener(|this, _, _window, cx| {
                            this.update_notification_preferences(|prefs| {
                                prefs.events.notify_phone_messages =
                                    !prefs.events.notify_phone_messages;
                            });
                            cx.notify();
                        }),
                        cx,
                    ),
                ],
            ),
            div().h(px(8.)).into_any_element(),
            ui::card(
                "card-notification-sound",
                p,
                [
                    Self::settings_heading("提示音"),
                    self.switch_row(
                        "notification-sound-enabled",
                        ("播放提示音", "按下方事件开关与声音类别播放本机提示音"),
                        prefs.sound_enabled,
                        p,
                        cx.listener(|this, _, _window, cx| {
                            this.update_notification_preferences(|prefs| {
                                prefs.sound_enabled = !prefs.sound_enabled;
                            });
                            cx.notify();
                        }),
                        cx,
                    ),
                    Self::settings_divider(p),
                    Self::settings_caption("系统预设", p.text_secondary),
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(6.))
                        .children(sound_chips)
                        .into_any_element(),
                    Self::settings_caption("自定义 WAV 文件", p.text_secondary),
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .text_size(px(ui::CAPTION.size))
                                .line_height(px(ui::CAPTION.line))
                                .text_color(argb(p.text_secondary))
                                .child(custom_sound_label),
                        )
                        .child(ui::button(
                            "notification-sound-pick",
                            "选择 WAV 文件…",
                            ui::ButtonVariant::Standard,
                            p,
                            pick_sound,
                        ))
                        .into_any_element(),
                    Self::settings_caption(
                        "自定义提示音仅支持 WAV；播放失败时静默忽略，不影响通知历史。",
                        p.muted(),
                    ),
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .child(ui::button(
                            "notification-sound-preview",
                            "试听",
                            ui::ButtonVariant::Standard,
                            p,
                            cx.listener(|this, _, _, cx| {
                                let prefs = this.settings.notification_prefs.clone();
                                play_notification_sound(&prefs);
                                cx.notify();
                            }),
                        ))
                        .into_any_element(),
                ],
            ),
            div().h(px(8.)).into_any_element(),
            ui::card(
                "card-privacy-device",
                p,
                [
                    Self::settings_heading("小米互传设备身份"),
                    Self::settings_caption(
                        "选择本机在小米账号设备列表和手机互传卡片里呈现的设备类型。更改会立即保存；若接收服务正在运行，会自动重启服务以新的身份重新广播。",
                        p.text_secondary,
                    ),
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(6.))
                        .children(device_chips)
                        .into_any_element(),
                    Self::settings_caption(&device_preview, p.accent_text),
                    Self::settings_divider(p),
                    Self::settings_heading("本地数据"),
                    Self::settings_caption(
                        "通知历史只保存在本机内存中（最多 80 条），不写入云端，也不会上传到手机；关闭应用后清空。通知正文、剪贴板预览和手机通知内容不会发送到任何第三方服务。",
                        p.text_secondary,
                    ),
                ],
            ),
        ]
    }

    /// Settings → 接收与悬浮岛.
    fn settings_receive(&self, p: &ui::Palette, cx: &mut Context<Self>) -> Vec<gpui::AnyElement> {
        let pick_inbox = cx.listener(|_this, _, _window, _cx| {
            if !SERVICE_ENABLED.load(Ordering::SeqCst) {
                return; // headless tests must not open a native dialog
            }
            NATIVE_DIALOG_ACTIVE.store(true, Ordering::SeqCst);
            std::thread::spawn(|| {
                let picked = crate::tray::pick_folder("选择文件接收目录")
                    .map(|dir| dir.to_string_lossy().into_owned());
                if let Ok(mut slot) = PICK_RESULT.lock() {
                    *slot = Some(picked);
                }
                NATIVE_DIALOG_ACTIVE.store(false, Ordering::SeqCst);
                PICK_DONE.store(true, Ordering::SeqCst);
            });
        });
        let open_inbox = cx.listener(|this, _, _window, cx| {
            this.open_inbox();
            cx.notify();
        });
        let placement_editing = self.shelf_placement_editing;
        let placement_controls: Vec<gpui::AnyElement> = if placement_editing {
            vec![
                ui::button(
                    "shelf-placement-cancel",
                    "取消",
                    ui::ButtonVariant::Standard,
                    p,
                    cx.listener(|this, _, _, cx| this.cancel_shelf_placement_edit(cx)),
                ),
                ui::button(
                    "shelf-placement-save",
                    "保存",
                    ui::ButtonVariant::Accent,
                    p,
                    cx.listener(|this, _, _, cx| this.save_shelf_placement_edit(cx)),
                ),
            ]
        } else {
            vec![ui::button(
                "shelf-placement-edit",
                "设置",
                ui::ButtonVariant::Standard,
                p,
                cx.listener(|this, _, _, cx| this.begin_shelf_placement_editing(cx)),
            )]
        };
        vec![
            ui::section_header("接收与悬浮岛", []),
            ui::card(
                "card-inbox",
                p,
                [
                    Self::settings_heading("接收目录"),
                    Self::settings_caption(
                        "小米互传与 LocalSend 接收的文件都会保存到这里。",
                        p.text_secondary,
                    ),
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .child(div().flex_1().min_w(px(0.)).child(ui::text_field(
                            &self.settings.inbox_dir().to_string_lossy(),
                            p,
                        )))
                        .child(ui::button(
                            "inbox-pick",
                            "更改…",
                            ui::ButtonVariant::Standard,
                            p,
                            pick_inbox,
                        ))
                        .into_any_element(),
                    div()
                        .flex()
                        .flex_row()
                        .justify_end()
                        .child(ui::hyperlink_button(
                            SharedString::from("settings-open-inbox"),
                            Some(ui::Icon::FolderOpen),
                            "打开接收目录",
                            true,
                            p,
                            open_inbox,
                        ))
                        .into_any_element(),
                ],
            ),
            div().h(px(8.)).into_any_element(),
            ui::card(
                "card-receive-policy",
                p,
                [
                    Self::settings_heading("接收策略"),
                    Self::settings_caption(
                        "LocalSend：每次接收前在「文件传输」页确认；文件名净化并防目录穿越；同名文件自动重命名；临时文件校验完成后原子提交；HTTPS 证书指纹不匹配时中止，不会静默降级。",
                        p.text_secondary,
                    ),
                    Self::settings_divider(p),
                    Self::settings_heading("悬浮岛位置"),
                    Self::settings_caption(
                        if placement_editing {
                            "拖动悬浮岛调整位置，完成后点击「保存」；点击「取消」放弃本次调整。"
                        } else {
                            "点击右侧「设置」可移动悬浮岛。将文件拖到保存的位置时自动展开，离开自动隐藏。"
                        },
                        p.text_secondary,
                    ),
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_end()
                        .gap(px(12.))
                        .children(placement_controls)
                        .into_any_element(),
                    Self::settings_divider(p),
                    Self::settings_caption(
                        "只有把文件拖到保存的位置时悬浮岛才会展开；真正放下文件后保持显示，供你选择设备或发送，发送结束自动收起。未拖到该位置时悬浮岛保持隐藏。",
                        p.muted(),
                    ),
                ],
            ),
        ]
    }

    /// Settings → 关于: version, update check and links.
    fn settings_about(&self, p: &ui::Palette, cx: &mut Context<Self>) -> Vec<gpui::AnyElement> {
        let open_repo = cx.listener(|_this, _, _window, _cx| {
            Self::open_external(REPO_URL);
        });
        let toggle_log = cx.listener(|this, _, _, cx| {
            this.log_open = !this.log_open;
            this.log_epoch = this.log_epoch.wrapping_add(1);
            cx.notify();
        });
        let check_update = cx.listener(|this, _, _window, cx| {
            this.check_for_update(cx);
            cx.notify();
        });
        let release_url = match &self.update_state {
            UpdateState::Available { url, .. } => Some(url.clone()),
            _ => None,
        };
        let open_release = cx.listener(move |_this, _, _window, _cx| {
            if let Some(url) = &release_url {
                Self::open_external(url);
            }
        });
        let (update_text, update_colour) = match &self.update_state {
            UpdateState::Idle => ("自动检查 GitHub 最新 Release".to_owned(), p.text_secondary),
            UpdateState::Checking => ("正在检查更新…".to_owned(), p.text_secondary),
            UpdateState::UpToDate(tag) => (format!("已是最新版本（{tag}）"), p.text_secondary),
            UpdateState::Available { version, .. } => {
                (format!("发现新版本 {version}"), p.accent_text)
            }
            UpdateState::Failed(error) => (format!("检查更新失败：{error}"), p.critical),
        };
        let mut about: Vec<gpui::AnyElement> = vec![
            ui::button(
                "about-log",
                "运行日志",
                ui::ButtonVariant::Standard,
                p,
                toggle_log,
            ),
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(12.))
                .child(ui::brand_logo("about-logo", 40.0))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(Self::settings_heading("MILocalConnect"))
                        .child(Self::settings_caption(
                            &format!(
                                "版本 {} · 非官方的跨平台互操作客户端",
                                env!("CARGO_PKG_VERSION")
                            ),
                            p.text_secondary,
                        )),
                )
                .child(ui::hyperlink_button(
                    SharedString::from("about-repo"),
                    None,
                    "GitHub",
                    true,
                    p,
                    open_repo,
                ))
                .into_any_element(),
            Self::settings_divider(p),
        ];
        let mut actions = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.))
            .child(ui::button(
                "check-updates",
                if matches!(self.update_state, UpdateState::Checking) {
                    "检查中…"
                } else {
                    "检查更新"
                },
                ui::ButtonVariant::Standard,
                p,
                check_update,
            ));
        if matches!(self.update_state, UpdateState::Available { .. }) {
            actions = actions.child(ui::hyperlink_button(
                SharedString::from("open-update"),
                Some(ui::Icon::ArrowDownload),
                "打开下载页",
                true,
                p,
                open_release,
            ));
        }
        about.push(actions.into_any_element());
        about.push(Self::settings_caption(&update_text, update_colour));
        vec![
            ui::section_header("关于", []),
            ui::card("card-about", p, about),
            div().h(px(8.)).into_any_element(),
            ui::card(
                "card-licenses",
                p,
                [
                    Self::settings_heading("协议与致谢"),
                    Self::settings_caption(
                        "LocalSend 兼容层按公开的 LocalSend Protocol v2.2 独立实现，设备间默认使用 HTTPS 与证书指纹钉扎；不包含任何厂商二进制或私有资源。",
                        p.text_secondary,
                    ),
                ],
            ),
        ]
    }

    /// The persistent scroll handle for a page.
    fn scroll_handle(&self, key: &'static str) -> gpui::ScrollHandle {
        self.scroll_handles
            .borrow_mut()
            .entry(key)
            .or_default()
            .clone()
    }

    /// Builds a scrolling page with its Win11 overlay scrollbar.
    ///
    /// The scrollbar's interactions live here because they need the view's
    /// state and a repaint: paging, thumb dragging (offset follows the
    /// pointer), and the hover flag that widens the thumb.
    fn scroll_page(
        &self,
        key: &'static str,
        children: Vec<gpui::AnyElement>,
        footer: Option<gpui::AnyElement>,
        p: &ui::Palette,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let handle = self.scroll_handle(key);
        let show = self.hover_flag_by(&format!("scrollbar-show-{key}"));
        let expanded = self.hover_flag_by(&format!("scrollbar-expand-{key}"));

        // Win11 auto-hide: hovering the column shows the bar immediately,
        // expands the thumb after 400ms, and schedules the collapse/fade.
        let hover = cx.listener(move |this, hovered: &bool, _window, cx| {
            this.scrollbar_hover(key, *hovered, cx);
        });
        let track_press = {
            let handle = handle.clone();
            cx.listener(move |this, event: &gpui::MouseDownEvent, _window, cx| {
                // Page up when the click is above the thumb, down below it.
                let Some(metrics) = ui::scrollbar_metrics(&handle) else {
                    return;
                };
                let local_y = f32::from(event.position.y) - f32::from(handle.bounds().origin.y);
                let offset = f32::from(handle.offset().y);
                let step = (metrics.viewport_h * 0.9).min(metrics.max);
                let target = if local_y < metrics.thumb_top {
                    offset + step
                } else if local_y > metrics.thumb_top + metrics.thumb_h {
                    offset - step
                } else {
                    return;
                };
                let target = target.clamp(-metrics.max, 0.0);
                if (target - offset).abs() > 0.5 {
                    handle.set_offset(gpui::point(px(0.), px(target)));
                    this.scroll_drag = None;
                    cx.notify();
                }
            })
        };
        let thumb_press = {
            let handle = handle.clone();
            cx.listener(move |this, event: &gpui::MouseDownEvent, _window, cx| {
                // Do not also page: the press belongs to the thumb.
                cx.stop_propagation();
                this.scroll_drag = Some(ScrollDrag {
                    key,
                    pointer_y: f32::from(event.position.y),
                    offset_y: f32::from(handle.offset().y),
                });
            })
        };
        let drag_move = {
            let handle = handle.clone();
            cx.listener(move |this, event: &gpui::MouseMoveEvent, _window, cx| {
                let Some(drag) = this.scroll_drag.filter(|drag| drag.key == key) else {
                    return;
                };
                let Some(metrics) = ui::scrollbar_metrics(&handle) else {
                    return;
                };
                // The thumb follows the pointer one-to-one: a pointer delta of
                // dy moves the thumb by dy, which is a scroll delta of
                // dy * max / travel.
                let travel = (metrics.viewport_h - metrics.thumb_h).max(1.0);
                let dy = f32::from(event.position.y) - drag.pointer_y;
                let target = (drag.offset_y - dy * metrics.max / travel).clamp(-metrics.max, 0.0);
                handle.set_offset(gpui::point(px(0.), px(target)));
                cx.notify();
            })
        };
        let drag_end = cx.listener(|this, _event: &gpui::MouseUpEvent, _window, _cx| {
            this.scroll_drag = None;
        });
        let drag_end_out = cx.listener(|this, _event: &gpui::MouseUpEvent, _window, _cx| {
            this.scroll_drag = None;
        });

        ui::scroll_page(ui::ScrollPage {
            key,
            handle,
            show,
            expanded,
            handlers: ui::ScrollbarHandlers {
                hover: Box::new(hover),
                track_press: Box::new(track_press),
                thumb_press: Box::new(thumb_press),
                drag_move: Box::new(drag_move),
                drag_end: Box::new(drag_end),
                drag_end_out: Box::new(drag_end_out),
            },
            children,
            footer,
            p,
        })
    }

    /// The pointer entered or left a page's scrollbar column.
    ///
    /// Win11 keeps the bar visible while the column is hovered, widens the
    /// thumb after 400ms of hover, shrinks it 500ms after the pointer leaves,
    /// and fades the bar out 2s after the last activity. The delays are
    /// executor timers (not wall-clock deadlines) so the test clock can drive
    /// them; every timer checks the generation it was scheduled under, so a
    /// newer hover or scroll supersedes an older timer.
    fn scrollbar_hover(&mut self, key: &'static str, hovered: bool, cx: &mut Context<Self>) {
        let (hover_gen, activity_gen) = {
            let mut bars = self.scrollbars.borrow_mut();
            let state = bars.entry(key).or_default();
            state.hovered = hovered;
            state.hover_gen += 1;
            state.activity_gen += 1;
            (state.hover_gen, state.activity_gen)
        };
        let show = self.hover_flag_by(&format!("scrollbar-show-{key}"));
        if hovered {
            // Entering the column shows the bar at once (opacity change is a
            // quick 83ms fade) and arms the 400ms widen.
            show.set(true);
            cx.notify();
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(ui::SCROLLBAR_EXPAND_DELAY_MS))
                    .await;
                let _ = this.update(cx, |view, cx| {
                    let still = view
                        .scrollbars
                        .borrow()
                        .get(key)
                        .is_some_and(|state| state.hovered && state.hover_gen == hover_gen);
                    if still {
                        let expand = view.hover_flag_by(&format!("scrollbar-expand-{key}"));
                        if !expand.get() {
                            expand.set(true);
                            cx.notify();
                        }
                    }
                });
            })
            .detach();
        } else {
            // Leaving: shrink after 500ms, fade out after 2s unless the page
            // scrolls again first (tick_scrollbars restarts both).
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(ui::SCROLLBAR_COLLAPSE_DELAY_MS))
                    .await;
                let _ = this.update(cx, |view, cx| {
                    let still = view
                        .scrollbars
                        .borrow()
                        .get(key)
                        .is_some_and(|state| !state.hovered && state.hover_gen == hover_gen);
                    if still {
                        let expand = view.hover_flag_by(&format!("scrollbar-expand-{key}"));
                        if expand.get() {
                            expand.set(false);
                            cx.notify();
                        }
                    }
                });
            })
            .detach();
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(ui::SCROLLBAR_HIDE_DELAY_MS))
                    .await;
                let _ = this.update(cx, |view, cx| {
                    let idle =
                        view.scrollbars.borrow().get(key).is_some_and(|state| {
                            !state.hovered && state.activity_gen == activity_gen
                        });
                    if idle {
                        let show = view.hover_flag_by(&format!("scrollbar-show-{key}"));
                        if show.get() {
                            show.set(false);
                            cx.notify();
                        }
                    }
                });
            })
            .detach();
        }
    }

    /// Notices wheel / drag / page scrolling on every page and keeps the
    /// Win11 scrollbar auto-hide honest: scrolling shows the bar and restarts
    /// its 2s fade-out timer. Returns whether a flag changed.
    fn tick_scrollbars(&mut self, cx: &mut Context<Self>) -> bool {
        let keys: Vec<&'static str> = self.scroll_handles.borrow().keys().copied().collect();
        let mut changed = false;
        for key in keys {
            let offset = f32::from(self.scroll_handle(key).offset().y);
            let moved = {
                let mut last = self.scroll_last_offset.borrow_mut();
                // The first look at a page only records its offset; treating
                // it as movement lit the scrollbar for 2s on every fresh page.
                let moved = last.get(key).is_some_and(|prev| *prev != offset);
                last.insert(key, offset);
                moved
            };
            if !moved {
                continue;
            }
            let (activity_gen, hovered) = {
                let mut bars = self.scrollbars.borrow_mut();
                let state = bars.entry(key).or_default();
                state.activity_gen += 1;
                (state.activity_gen, state.hovered)
            };
            let show = self.hover_flag_by(&format!("scrollbar-show-{key}"));
            if !show.get() {
                show.set(true);
                changed = true;
            }
            if !hovered {
                // Restart the 2s fade-out; a hover or another scroll bumps
                // activity_gen and supersedes this timer.
                cx.spawn(async move |this, cx| {
                    cx.background_executor()
                        .timer(Duration::from_millis(ui::SCROLLBAR_HIDE_DELAY_MS))
                        .await;
                    let _ = this.update(cx, |view, cx| {
                        let idle = view.scrollbars.borrow().get(key).is_some_and(|state| {
                            !state.hovered && state.activity_gen == activity_gen
                        });
                        if idle {
                            let show = view.hover_flag_by(&format!("scrollbar-show-{key}"));
                            if show.get() {
                                show.set(false);
                                cx.notify();
                            }
                        }
                    });
                })
                .detach();
            }
        }
        changed
    }

    /// A labeled settings text field with a save button. The closure receives
    /// the raw input text when the button is clicked.
    fn settings_input_row(
        &self,
        id: &'static str,
        label: &'static str,
        input: Entity<TextInput>,
        button_label: &'static str,
        p: &ui::Palette,
        on_save: impl Fn(&mut Self, String, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let input_for_click = input.clone();
        div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(Self::settings_heading(label))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .child(div().flex_1().min_w(px(0.)).child(input))
                    .child(ui::button(
                        id,
                        button_label,
                        ui::ButtonVariant::Standard,
                        p,
                        cx.listener(move |this, _, _window, cx| {
                            let raw = input_for_click.read(cx).text().to_owned();
                            on_save(this, raw, cx);
                        }),
                    )),
            )
            .into_any_element()
    }

    /// A Win11 toggle row whose knob, fill and transitions follow the
    /// `ToggleSwitch` storyboards; the previous frame's state is remembered so
    /// a first frame paints statically and every change animates from it.
    fn switch_row(
        &self,
        id: &'static str,
        (title, subtitle): (&str, &str),
        on: bool,
        p: &ui::Palette,
        on_toggle: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let hover = self.hover_flag_by(&format!("switch-hover-{id}"));
        let pressed = self.hover_flag_by(&format!("switch-pressed-{id}"));
        let visual = ui::SwitchVisual {
            on,
            hovered: hover.get(),
            pressed: pressed.get(),
        };
        let transition = {
            let mut paints = self.switch_paints.borrow_mut();
            if let Some(paint) = paints.get_mut(id) {
                if paint.last != visual {
                    paint.from = paint.last;
                    paint.last = visual;
                    paint.epoch += 1;
                }
                Some(ui::SwitchTransition {
                    epoch: paint.epoch,
                    from: paint.from,
                })
            } else {
                paints.insert(
                    id,
                    SwitchPaint {
                        last: visual,
                        from: visual,
                        epoch: 0,
                    },
                );
                None
            }
        };
        let hover_listener = {
            let hover = hover.clone();
            cx.listener(move |_, hovered: &bool, _window, cx| {
                if hover.get() != *hovered {
                    hover.set(*hovered);
                    cx.notify();
                }
            })
        };
        let press = {
            let pressed = pressed.clone();
            cx.listener(move |_, _event: &gpui::MouseDownEvent, _window, cx| {
                if !pressed.get() {
                    pressed.set(true);
                    cx.notify();
                }
            })
        };
        let release = {
            let pressed = pressed.clone();
            cx.listener(move |_, _event: &gpui::MouseUpEvent, _window, cx| {
                if pressed.get() {
                    pressed.set(false);
                    cx.notify();
                }
            })
        };
        let release_out = {
            let pressed = pressed.clone();
            cx.listener(move |_, _event: &gpui::MouseUpEvent, _window, cx| {
                if pressed.get() {
                    pressed.set(false);
                    cx.notify();
                }
            })
        };
        ui::switch_row(
            id,
            title,
            subtitle,
            visual,
            transition,
            p,
            ui::SwitchHandlers {
                click: Box::new(on_toggle),
                hover: Box::new(hover_listener),
                press: Box::new(press),
                release: Box::new(release),
                release_out: Box::new(release_out),
            },
        )
    }

    /// The log as a Win11 flyout: a centered floating card above the page
    /// bottom, with a two-layer shadow. It floats over the page instead of
    /// shrinking it; clicking outside dismisses it while clicks inside do nothing.
    fn render_log_tooltip(&self, p: &ui::Palette, cx: &mut Context<Self>) -> gpui::AnyElement {
        let rows: Vec<_> = self
            .log
            .iter()
            .rev()
            .take(LOG_ROWS)
            .map(|entry| ui::log_row(entry.level, &entry.message, p))
            .collect();
        // Win11 flyout elevation: a soft ambient shadow under a tight key
        // shadow; deepens in dark theme where the surface needs the lift.
        let dark = matches!(
            self.appearance,
            gpui::WindowAppearance::Dark | gpui::WindowAppearance::VibrantDark
        );
        let (ambient, key) = if dark { (0.48, 0.30) } else { (0.14, 0.10) };
        let shadow = |alpha: f32, blur: f32, y: f32| gpui::BoxShadow {
            color: gpui::hsla(0., 0., 0., alpha),
            offset: gpui::point(px(0.), px(y)),
            blur_radius: px(blur),
            spread_radius: px(0.),
            inset: false,
        };
        div()
            .id("log-tooltip")
            .debug_selector(|| "log-tooltip".into())
            .absolute()
            .left(px(LOG_MARGIN))
            .right(px(LOG_MARGIN))
            .bottom(px(LOG_BOTTOM_INSET + LOG_GAP))
            .max_h(px(LOG_MAX_H))
            .rounded(px(8.))
            .bg(argb(p.bg_tertiary))
            .border_1()
            .border_color(argb(p.card_stroke))
            .shadow(vec![shadow(ambient, 16., 8.), shadow(key, 2., 0.)])
            .overflow_hidden()
            .px(px(12.))
            .py(px(8.))
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .pb(px(4.))
                    .border_b_1()
                    .border_color(argb(p.divider))
                    .child(
                        div()
                            .text_size(px(ui::CAPTION.size))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(argb(p.text_secondary))
                            .child("运行日志"),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.))
                            .child(ui::hyperlink_button(
                                SharedString::from("log-flyout-open-file"),
                                Some(ui::Icon::FolderOpen),
                                "定位日志文件",
                                true,
                                p,
                                cx.listener(|_, _, _, _| {
                                    let path = crate::logger::ensure_exists();
                                    let parent = path.parent().map_or_else(
                                        std::env::temp_dir,
                                        std::path::Path::to_path_buf,
                                    );
                                    crate::tray::reveal_in_explorer(&path, &parent);
                                }),
                            ))
                            .child(ui::button(
                                "log-close",
                                "收起",
                                ui::ButtonVariant::Standard,
                                p,
                                cx.listener(|this, _, _, cx| {
                                    this.log_open = false;
                                    cx.notify();
                                }),
                            )),
                    ),
            )
            .children(rows)
            .with_animation(
                ("log-tooltip", self.log_epoch),
                Animation::new(Duration::from_millis(160)).with_easing(ease_out_quint()),
                |el, delta| {
                    el.opacity(delta)
                        .bottom(px(LOG_BOTTOM_INSET + LOG_GAP + 6. * (1. - delta)))
                },
            )
            .into_any_element()
    }
}

impl Render for RootView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = ui::palette_for_window(self.appearance);

        // Keep the native caption bar the same colour as the workspace so it
        // does not read as a separate black strip. Only re-applied when the
        // system appearance changes (or on the first frame).
        if self.caption_appearance != Some(self.appearance)
            && !p.high_contrast
            && let Ok(handle) = raw_window_handle::HasWindowHandle::window_handle(_window)
            && let raw_window_handle::RawWindowHandle::Win32(raw) = handle.as_raw()
        {
            let hwnd = windows::Win32::Foundation::HWND(raw.hwnd.get() as *mut core::ffi::c_void);
            if crate::appearance::set_titlebar_colors(hwnd, p.bg, p.text_secondary) {
                self.caption_appearance = Some(self.appearance);
            }
        }

        if let LoginView::Waiting { matrix, tips } = &self.login {
            let matrix = matrix.clone();
            let tips = tips.clone();
            return self.render_login(&p, &matrix, &tips, cx);
        }

        let transition = self
            .sidebar_transition
            .filter(|_| crate::tray::animations_enabled());
        let labels_collapsed = self.settings.sidebar_collapsed && transition.is_none();
        let on_select = cx.listener(|this, index: &u8, _window, cx| {
            this.switch_tab(Tab::from_index(*index), cx);
        });
        let nav = ui::sidebar_navigation(
            self.tab.index(),
            self.tab_previous.index(),
            &p,
            labels_collapsed,
            move |index, window, cx| on_select(&index, window, cx),
        );
        let dismiss_banner = cx.listener(|this, _, _window, cx| {
            this.banner = None;
            cx.notify();
        });
        let nav_drag = cx.listener(|this, event: &gpui::MouseDownEvent, _window, cx| {
            this.sidebar_transition = None;
            if this.settings.sidebar_collapsed {
                // Dragging the handle of the icon rail expands it again.
                this.settings.sidebar_collapsed = false;
                this.settings.sidebar_width = 64;
                cx.notify();
            }
            this.nav_drag_x = Some(f32::from(event.position.x));
        });
        let nav_move = cx.listener(|this, event: &gpui::MouseMoveEvent, _window, cx| {
            let Some(start) = this.nav_drag_x else {
                return;
            };
            let current = f32::from(event.position.x);
            this.nav_drag_x = Some(current);
            if this.settings.sidebar_collapsed {
                return;
            }
            let raw = f32::from(this.settings.sidebar_width) + (current - start);
            if raw <= 64.0 {
                // Dragging to the rail width folds the sidebar to icons while
                // remembering the last expanded width.
                this.settings.sidebar_collapsed = true;
            } else {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let width = raw.clamp(64.0, 320.0).round() as u16;
                this.settings.sidebar_width = width;
            }
            cx.notify();
        });
        let nav_end = cx.listener(|this, _event: &gpui::MouseUpEvent, _window, _cx| {
            if this.nav_drag_x.take().is_some() {
                this.settings.save();
            }
        });

        // A short fade on tab change: Fluent pages cross-fade rather than
        // snapping. The epoch in the animation id restarts it per switch.
        let page = div()
            .debug_selector({
                let tab = self.tab;
                // Keyed by tab so a test can tell "this page was drawn" from a
                // selector left over from an earlier frame.
                move || format!("page-{tab:?}")
            })
            .flex_1()
            .min_h(px(0.))
            .flex()
            .flex_col()
            .child(match self.tab {
                Tab::Overview => self.render_overview(&p, cx),
                Tab::Share => self.render_share(&p, cx),
                Tab::Transfers => self.render_transfers(&p, cx),
                Tab::Clipboard => self.render_clipboard(&p, cx),
                Tab::Notifications => self.render_notifications(&p, cx),
                Tab::Desktop => self.render_desktop(&p, cx),
                Tab::Camera => self.render_camera(&p, cx),
                Tab::Account => self.render_account(&p, cx),
                Tab::Settings => self.render_settings(&p, cx),
            });
        // The page cross-fades on a tab switch. The very first frame of the
        // process is the window's own flyout motion, though; a page fade on
        // top of it made the content appear to fly in separately from the
        // frame, so epoch 0 paints the page statically.
        let content: gpui::AnyElement = if self.tab_epoch == 0 {
            page.into_any_element()
        } else {
            page.with_animation(
                ("page", self.tab_epoch),
                Animation::new(Duration::from_millis(180)).with_easing(ease_out_quint()),
                |el, delta| el.opacity(delta),
            )
            .into_any_element()
        };

        let banner = self.banner.as_ref().map(|banner| {
            let action = banner.action.as_ref().map(|(label, target)| {
                let target = target.clone();
                let handler = Box::new(cx.listener(move |_, _, _, _| {
                    if target == crate::mirror::decoder::HEVC_EXTENSION_STORE_URL {
                        crate::mirror::decoder::open_hevc_extension_store();
                    } else {
                        Self::open_external(&target);
                    }
                })) as ui::ClickHandler;
                (label.as_str(), handler)
            });
            div().px(px(24.)).pt(px(8.)).child(ui::info_bar(
                banner.severity,
                banner.title.as_deref(),
                &banner.message,
                action,
                &p,
                dismiss_banner,
            ))
        });

        // The log tooltip floats over the panel as a Win11 flyout: an absolute
        // card above the status bar, so the page keeps its height instead of
        // being pushed up by a drawer.
        let log_overlay: Vec<gpui::AnyElement> = if self.log_open {
            vec![self.render_log_tooltip(&p, cx)]
        } else {
            Vec::new()
        };

        let expanded_width = f32::from(self.settings.effective_sidebar_width());
        let target_width = if self.settings.sidebar_collapsed {
            64.0
        } else {
            expanded_width
        };
        let content_width = if labels_collapsed {
            64.0
        } else {
            expanded_width
        };
        let collapse_click = cx.listener(|this, _, _window, cx| this.toggle_sidebar(cx));
        // Bottom sidebar footer: same padding and icon column as the nav
        // rows above, so the collapse glyph lines up with their icons in both
        // the expanded and the 64px collapsed state.
        let collapse = div()
            .id("nav-collapse")
            .debug_selector(|| "nav-collapse".into())
            .w_full()
            .h(px(ui::NAV_ITEM_H))
            .flex()
            .items_center()
            .gap(px(12.0))
            .px(px(12.0))
            .rounded(px(8.0))
            .cursor_pointer()
            .hover(move |style| style.bg(argb(p.subtle_hover)))
            .active(move |style| style.bg(argb(p.subtle_pressed)))
            .on_click(collapse_click)
            .child(
                div()
                    .debug_selector(|| "nav-collapse-icon".into())
                    .w(px(18.0))
                    .h(px(18.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(ui::lab::named_icon("menu", 18.0, p.text_secondary)),
            )
            .children((!labels_collapsed).then(|| {
                div()
                    .text_size(px(ui::BODY.size))
                    .line_height(px(ui::BODY.line))
                    .text_color(argb(p.text))
                    .child("折叠侧栏")
                    .into_any_element()
            }));

        let reveal = self.reveal_state();
        let titlebar = self.render_titlebar(&p, cx);
        let root = div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(argb(p.bg))
            .text_color(argb(p.text))
            .on_mouse_move(nav_move)
            .on_mouse_up(gpui::MouseButton::Left, nav_end)
            .child(titlebar)
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.))
                    .flex()
                    .flex_row()
                    .child({
                        let sidebar_inner = div()
                            .w(px(content_width))
                            .h_full()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(if labels_collapsed { 0.0 } else { 8.0 }))
                                    .pl(px(16.0))
                                    .pr(px(if labels_collapsed { 0.0 } else { 10.0 }))
                                    .pt(px(8.0))
                                    .pb(px(12.0))
                                    .child(ui::brand_logo("nav-brand", 28.0))
                                    .children((!labels_collapsed).then(|| {
                                        div()
                                            .flex_1()
                                            .min_w(px(0.))
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .text_ellipsis()
                                            .text_size(px(14.0))
                                            .line_height(px(20.0))
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .child("MILocalConnect")
                                            .into_any_element()
                                    })),
                            )
                            .child(div().px(px(10.0)).flex_1().min_h(px(0.)).child(nav))
                            .child(
                                div()
                                    .px(px(10.0))
                                    .pb(px(8.0))
                                    .flex_shrink_0()
                                    .child(collapse),
                            );
                        let sidebar = div()
                            .debug_selector(|| "sidebar-pane".into())
                            .h_full()
                            .flex()
                            .flex_col()
                            .flex_shrink_0()
                            .overflow_hidden()
                            .child(sidebar_inner);
                        if let Some(transition) = transition {
                            sidebar
                                .with_animation(
                                    ("sidebar-width", transition.epoch),
                                    Animation::new(SIDEBAR_ANIMATION)
                                        .with_easing(gpui::ease_in_out),
                                    move |el, delta| {
                                        el.w(px(transition.from
                                            + (transition.to - transition.from) * delta))
                                    },
                                )
                                .into_any_element()
                        } else {
                            sidebar.w(px(target_width)).into_any_element()
                        }
                    })
                    .child(
                        div()
                            .id("nav-resize")
                            .debug_selector(|| "nav-resize".into())
                            .w(px(4.))
                            .h_full()
                            .cursor_col_resize()
                            .on_mouse_down(gpui::MouseButton::Left, nav_drag),
                    )
                    .child(
                        div().flex_1().min_w(px(0.)).h_full().p(px(8.0)).child(
                            div()
                                .size_full()
                                .flex()
                                .flex_col()
                                .rounded(px(12.0))
                                .border_1()
                                .border_color(argb(p.design_stroke()))
                                .bg(argb(p.surface()))
                                .overflow_hidden()
                                .child(
                                    div()
                                        .px(px(24.0))
                                        .pt(px(16.0))
                                        .child(self.render_header(&p, cx)),
                                )
                                .children(banner)
                                .child(content),
                        ),
                    ),
            )
            .children(log_overlay);
        Self::animate_reveal(root, reveal)
    }
}

impl RootView {
    /// The panel's open/close state as the render saw it.
    fn reveal_state(&self) -> RevealState {
        RevealState {
            revealed: self.revealed,
            closing: self.closing,
            reveal_epoch: self.reveal_epoch,
            close_epoch: self.close_epoch,
        }
    }

    /// Wraps the panel's root in the Win11 flyout motion.
    ///
    /// Hidden: fully transparent, so the frame Windows presents on the next
    /// `SW_SHOW` is blank rather than stale content. Opening: fades in while
    /// rising `OPEN_SLIDE`px from the tray over `OPEN_ANIMATION`. Closing:
    /// fades out while sinking over `CLOSE_ANIMATION`, after which
    /// `request_close` hides the window. Steady state is the finished open
    /// animation — progress 1 means no offset and full opacity.
    ///
    /// The fade is real: the DirectX swap chain is composed with premultiplied
    /// alpha, so an unpainted or transparent root shows the desktop through.
    fn animate_reveal(root: gpui::Div, reveal: RevealState) -> gpui::AnyElement {
        let root = root.relative();
        if !reveal.revealed {
            return root.opacity(0.0).into_any_element();
        }
        if reveal.closing {
            return root
                .with_animation(
                    ("panel-close", reveal.close_epoch),
                    Animation::new(CLOSE_ANIMATION).with_easing(gpui::ease_in_out),
                    move |el, delta| el.opacity(1.0 - delta).top(px(delta * CLOSE_SLIDE)),
                )
                .into_any_element();
        }
        root.with_animation(
            ("panel-open", reveal.reveal_epoch),
            Animation::new(OPEN_ANIMATION).with_easing(ease_out_quint()),
            move |el, delta| el.opacity(delta).top(px((1.0 - delta) * OPEN_SLIDE)),
        )
        .into_any_element()
    }
}

/// Serialises every headless test in the binary: gpui's test platform, the
/// tray request flags and the environment are process-wide, so two panels at
/// once once had one test's show request consumed by another's poller.
#[cfg(all(test, feature = "headless-tests"))]
pub(crate) fn headless_serial() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Headless layout tests: the real `RootView`, drawn through gpui's test
/// platform with no window ever shown.
///
/// These exist because "it compiles" has twice shipped an invisible panel
/// (transparent text, a blank logo). The test text system approximates glyph
/// widths, so the assertions are about the fixed geometry WinUI prescribes —
/// bar heights, paddings, where each control lands — and about hit-testing: a
/// simulated click on a tab header must select that tab.
#[cfg(all(test, feature = "headless-tests"))]
mod headless {
    use super::*;
    use gpui::{Bounds, Entity, Modifiers, Pixels, VisualTestContext, size};

    /// The drawn panel with a handle on its view.
    struct Panel {
        view: Entity<RootView>,
        cx: &'static mut VisualTestContext,
        /// Held for the panel's life: the tray request flags, the service
        /// seam and the environment are process-wide, so panels must not
        /// overlap (one test's show request was once consumed by another
        /// test's poller, which then played the open animation mid-assertion).
        _serial: std::sync::MutexGuard<'static, ()>,
    }

    fn serial() -> std::sync::MutexGuard<'static, ()> {
        super::headless_serial()
    }

    impl Panel {
        /// Opens the panel at its design size in the given theme, receiver off.
        fn new(appearance: gpui::WindowAppearance) -> Self {
            Self::with_settings(appearance, Settings::default())
        }

        fn with_settings(appearance: gpui::WindowAppearance, settings: Settings) -> Self {
            let _serial = serial();
            SERVICE_ENABLED.store(false, Ordering::SeqCst);
            // Toggles persist their state; keep that away from the user's real
            // settings.json for the whole test process.
            static ISOLATE_APPDATA: std::sync::Once = std::sync::Once::new();
            ISOLATE_APPDATA.call_once(|| {
                let dir = std::env::temp_dir()
                    .join("mcl-headless-tests")
                    .join("Roaming");
                let log_dir = std::env::temp_dir().join("mcl-headless-tests").join("Logs");
                let _ = std::fs::create_dir_all(&dir);
                let _ = std::fs::create_dir_all(&log_dir);
                // Every read of the environment in this process happens after
                // this point, on threads spawned later, so no reader races.
                unsafe {
                    std::env::set_var("APPDATA", dir);
                    std::env::set_var("MCL_LOG_DIR", log_dir);
                }
            });
            let mut cx = gpui::TestAppContext::single();
            let (view, _) =
                cx.add_window_view(|window, cx| RootView::build(appearance, settings, window, cx));
            let handle = cx.update(|app| {
                app.windows()
                    .into_iter()
                    .next()
                    .expect("the panel window is open")
            });
            let mut panel = Self {
                view,
                cx: VisualTestContext::from_window(handle, &cx).into_mut(),
                _serial,
            };
            // The test window opens at the test display's size; shrink it to the
            // panel's design size so the frame is laid out like the real one.
            panel
                .cx
                .simulate_resize(size(px(ui::PANEL_W), px(ui::PANEL_H)));
            panel.draw();
            panel
        }

        fn draw(&mut self) {
            // Two frame hand-offs. The first populates the ScrollHandle state
            // during layout; the scrollbar reads it back while rendering the
            // next frame. gpui's test platform does not run its animation-frame
            // callbacks on its own, so deliver them explicitly before drawing.
            for _ in 0..2 {
                self.cx.update(|window, cx| {
                    window.simulate_next_frame(cx);
                    window.refresh();
                    let _clear = window.draw(cx);
                });
                self.cx.run_until_parked();
            }
        }

        /// Mutates the view, then redraws.
        fn with(&mut self, f: impl FnOnce(&mut RootView, &mut Context<RootView>)) {
            let view = self.view.clone();
            self.cx.update(|_, app| {
                view.update(app, |view, cx| {
                    f(view, cx);
                    cx.notify();
                })
            });
            self.draw();
        }

        fn read<R>(&mut self, f: impl FnOnce(&RootView) -> R) -> R {
            let view = self.view.clone();
            self.cx.read(|app| f(view.read(app)))
        }

        /// Bounds of the element carrying the debug selector, or `None`.
        fn find(&mut self, selector: &'static str) -> Option<Bounds<Pixels>> {
            self.cx.debug_bounds(selector)
        }

        fn bounds(&mut self, selector: &'static str) -> Bounds<Pixels> {
            self.find(selector)
                .unwrap_or_else(|| panic!("no element with selector {selector}"))
        }

        /// Clicks the centre of the element with the given selector.
        fn click(&mut self, selector: &'static str) {
            let centre = self.bounds(selector).center();
            self.cx.simulate_mouse_move(centre, None, Modifiers::none());
            self.cx.simulate_click(centre, Modifiers::none());
            self.draw();
        }

        /// Scrolls the element under `selector` by `lines` (negative = down).
        fn scroll(&mut self, selector: &'static str, lines: f32) {
            let centre = self.bounds(selector).center();
            self.cx.simulate_event(gpui::ScrollEvent {
                position: centre,
                delta: gpui::ScrollDelta::Lines(gpui::point(0.0, lines)),
                modifiers: Modifiers::none(),
                touch_phase: gpui::TouchPhase::Moved,
                source: gpui::ScrollSource::Pointer,
            });
            self.draw();
        }

        /// Scrolls the named page so that the element with `selector` sits
        /// comfortably inside the viewport (the share page is taller than the
        /// panel, and simulated pointer/drop events only reach visible layout).
        fn scroll_into_view(&mut self, scroll_id: &'static str, selector: &'static str) {
            self.draw();
            let tab = self.read(|view| view.tab);
            let page = self.bounds(page_selector(tab));
            let target = self.bounds(selector);
            let delta = (top(target) - top(page) - 32.0).max(0.0);
            let view = self.view.clone();
            self.cx.update(|_, app| {
                view.update(app, |view, cx| {
                    let handle = view.scroll_handle(scroll_id);
                    handle.set_offset(gpui::point(px(0.), -px(delta)));
                    cx.notify();
                });
            });
            self.draw();
        }

        /// Switches to a tab by clicking its navigation item, as a user would.
        ///
        /// `Tab::Account` has no navigation item of its own: it is the
        /// 「账号」sub-page of Settings.
        fn open_tab(&mut self, tab: Tab) {
            if tab == Tab::Account {
                self.open_tab(Tab::Settings);
                self.click(settings_tab_selector(SettingsSection::Account));
                assert!(self.find(page_selector(Tab::Settings)).is_some());
                return;
            }
            let selector: &'static str = Box::leak(format!("seg-{}", tab.index()).into_boxed_str());
            self.click(selector);
            assert_eq!(self.read(RootView::current_tab), tab);
            // Positive check only: the selector map is never pruned between
            // frames, so an absent element can only be inferred from geometry.
            assert!(
                self.find(page_selector(tab)).is_some(),
                "the {tab:?} page was not drawn"
            );
        }
    }

    /// Selector of the content area while `tab` is showing.
    fn page_selector(tab: Tab) -> &'static str {
        Box::leak(format!("page-{tab:?}").into_boxed_str())
    }

    /// Selector of one Settings sub-page tab.
    fn settings_tab_selector(section: SettingsSection) -> &'static str {
        Box::leak(format!("settings-tab-{}", section.key()).into_boxed_str())
    }

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 0.6
    }

    fn height(b: Bounds<Pixels>) -> f32 {
        f32::from(b.size.height)
    }

    fn width(b: Bounds<Pixels>) -> f32 {
        f32::from(b.size.width)
    }

    fn top(b: Bounds<Pixels>) -> f32 {
        f32::from(b.origin.y)
    }

    fn left(b: Bounds<Pixels>) -> f32 {
        f32::from(b.origin.x)
    }

    fn bottom(b: Bounds<Pixels>) -> f32 {
        top(b) + height(b)
    }

    fn right(b: Bounds<Pixels>) -> f32 {
        left(b) + width(b)
    }

    /// Design spacing around the main content column.
    const CARD_MARGIN: f32 = 8.0;
    const CONTENT_PAD: f32 = 24.0;

    fn nav_width(panel: &Panel) -> f32 {
        panel.cx.read(|app| {
            let settings = &panel.view.read(app).settings;
            if settings.sidebar_collapsed {
                64.0
            } else {
                f32::from(settings.effective_sidebar_width())
            }
        })
    }
    fn content_left(panel: &Panel) -> f32 {
        nav_width(panel) + 4.0 + CARD_MARGIN + 1.0 + CONTENT_PAD
    }
    fn content_width(panel: &Panel) -> f32 {
        ui::PANEL_W - nav_width(panel) - 4.0 - 2.0 * CARD_MARGIN - 2.0 - 2.0 * CONTENT_PAD
    }

    /// Everything that must hold on every page in every state.
    fn assert_fixed_frame(panel: &mut Panel) {
        let nav_width = nav_width(panel);
        let content_left = nav_width + 4.0 + CARD_MARGIN + 1.0 + CONTENT_PAD;
        let content_width =
            ui::PANEL_W - nav_width - 4.0 - 2.0 * CARD_MARGIN - 2.0 - 2.0 * CONTENT_PAD;
        let logo = panel.bounds("nav-brand");
        assert!(
            close(width(logo), 28.0) && close(height(logo), 28.0),
            "{logo:?}"
        );
        assert!(
            close(left(logo), 16.0) && close(top(logo), 8.0),
            "logo {logo:?}"
        );

        let heading = panel.bounds("page-heading");
        assert!(
            close(left(heading), content_left) && close(top(heading), CARD_MARGIN + 1.0 + 16.0),
            "page heading {heading:?}"
        );

        assert!(close(width(heading), content_width), "{heading:?}");

        for index in 0_u8..8 {
            let tab = panel.bounds(tab_selector(index));
            assert!(
                close(width(tab), nav_width - 20.0) && close(height(tab), ui::NAV_ITEM_H),
                "{tab:?}"
            );
            assert!(
                close(left(tab), 10.0) && close(top(tab), 48.0 + 44.0 * f32::from(index)),
                "seg-{index} {tab:?}"
            );
        }
    }

    /// The page body fills the content card below its heading (and below the
    /// banner when one is showing).
    fn assert_page_fills_card(panel: &mut Panel, tab: Tab) {
        let nav_width = nav_width(panel);
        let page = panel.bounds(page_selector(tab));
        assert!(
            close(left(page), nav_width + 4.0 + CARD_MARGIN + 1.0)
                && close(right(page), ui::PANEL_W - CARD_MARGIN - 1.0)
                && close(bottom(page), ui::PANEL_H - CARD_MARGIN - 1.0),
            "page {page:?}"
        );
        let has_banner = panel.read(|view| view.banner.is_some());
        let expected_top = if has_banner {
            bottom(panel.bounds("info-bar"))
        } else {
            bottom(panel.bounds("page-heading"))
        };
        assert!(
            close(top(page), expected_top),
            "page {page:?} top vs {expected_top}"
        );
    }

    fn tab_selector(index: u8) -> &'static str {
        Box::leak(format!("seg-{index}").into_boxed_str())
    }

    /// The 3x28 accented selection bar sits at the left edge of the selected
    /// sidebar item.
    fn assert_indicator_on(panel: &mut Panel, index: u8) {
        let tab = panel.bounds(tab_selector(index));
        let indicator = panel.bounds("seg-indicator");
        assert!(
            close(width(indicator), 3.0)
                && close(height(indicator), 28.0)
                && close(left(indicator), left(tab))
                && close(top(indicator), top(tab) + 6.0),
            "{indicator:?} in {tab:?}"
        );
    }

    #[test]
    fn user_resized_panel_keeps_its_window_size_on_redraw() {
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        let resized = size(px(980.), px(640.));
        panel.cx.simulate_resize(resized);
        panel.draw();
        let actual = panel.cx.update(|window, _| window.bounds().size);
        assert_eq!(actual, resized);
    }

    #[test]
    fn share_page_has_the_fluent_frame() {
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        assert_fixed_frame(&mut panel);
        assert_indicator_on(&mut panel, 1);
        assert_page_fills_card(&mut panel, Tab::Share);

        // The radar and the device list share the first grid row at half width.
        let radar_card = panel.bounds("radar-card");
        let list_card = panel.bounds("share-device-list");
        assert!(
            close(left(radar_card), content_left(&panel))
                && close(
                    width(radar_card) + width(list_card),
                    content_width(&panel) - 16.0
                )
                && close(left(list_card), right(radar_card) + 16.0),
            "radar {radar_card:?} list {list_card:?}"
        );
        assert!(
            close(top(radar_card), top(list_card)),
            "{radar_card:?} {list_card:?}"
        );
        let radar = panel.bounds("radar-panel");
        assert!(
            left(radar) >= left(radar_card) + 18.0
                && right(radar) <= right(radar_card) - 18.0
                && height(radar) >= 240.0,
            "radar {radar:?} in {radar_card:?}"
        );
        assert!(
            panel.find("radar-empty").is_some(),
            "empty radar explains how to discover devices"
        );
        let empty = panel.bounds("empty-peers");
        assert!(
            close(left(empty), content_left(&panel)) && close(width(empty), content_width(&panel)),
            "{empty:?}"
        );
        assert!(
            top(empty) > bottom(radar_card),
            "{empty:?} below {radar_card:?}"
        );

        // Discovery settings follow the device cards; the radar page no longer
        // renders the separate send-file and recent-transfers cards.
        let discovery = panel.bounds("share-discovery");
        assert!(
            close(left(discovery), content_left(&panel))
                && close(width(discovery), content_width(&panel))
                && top(discovery) > bottom(empty),
            "discovery {discovery:?} below {empty:?}"
        );
        assert!(
            panel.find("share-send").is_none() && panel.find("share-history").is_none(),
            "the radar page should not show send-file or recent-transfer cards"
        );
    }

    #[test]
    fn clicking_a_tab_header_selects_that_tab() {
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        panel.open_tab(Tab::Settings);
        assert!(panel.find("save-device-name").is_some());
        assert_indicator_on(&mut panel, 7);
        panel.open_tab(Tab::Clipboard);
        let card = panel.bounds("card-clipboard");
        assert!(
            close(left(card), content_left(&panel)) && close(width(card), content_width(&panel)),
            "clipboard card {card:?}"
        );
        panel.open_tab(Tab::Account);
        let card = panel.bounds("card-account");
        assert!(
            close(left(card), content_left(&panel)) && close(width(card), content_width(&panel)),
            "account card {card:?}"
        );
        // The login button is pinned under the scrolling part, above the
        // card's bottom edge, not floating after the card.
        let login = panel.bounds("login");
        let account_page = panel.bounds(page_selector(Tab::Settings));
        assert!(
            close(bottom(login), bottom(account_page) - ui::PAGE_PAD) && close(height(login), 32.0),
            "{login:?}"
        );
        panel.open_tab(Tab::Share);
        assert!(panel.find("radar-card").is_some());
        assert!(panel.find("send-box").is_none());
        assert_indicator_on(&mut panel, 1);
        for tab in [
            Tab::Overview,
            Tab::Transfers,
            Tab::Notifications,
            Tab::Desktop,
            Tab::Camera,
        ] {
            panel.open_tab(tab);
            assert_page_fills_card(&mut panel, tab);
        }
    }

    fn assert_same_box(a: Bounds<Pixels>, b: Bounds<Pixels>, what: &str) {
        // Within the 1px border: the fade layer fills the padding box.
        assert!(
            (left(a) - left(b)).abs() <= 1.1
                && (top(a) - top(b)).abs() <= 1.1
                && (right(a) - right(b)).abs() <= 1.1
                && (bottom(a) - bottom(b)).abs() <= 1.1,
            "{what}: {a:?} vs {b:?}"
        );
    }

    /// The hover tint must sit exactly on its card. Taffy places an absolute
    /// child at the content-box origin, so while the card carried its own
    /// padding the tint came out shifted by the padding and hanging over the
    /// edge — the "crooked shadow" in the user's screenshot.
    #[test]
    fn hover_tints_align_with_their_surfaces() {
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        panel.open_tab(Tab::Transfers);
        let drop = panel.bounds("drop-zone");
        for layer in ["fade-drop-zone-hover", "fade-drop-zone-drag"] {
            let box_ = panel.bounds(layer);
            assert!(
                close(left(box_), left(drop))
                    && close(right(box_), right(drop))
                    && close(top(box_), top(drop))
                    && close(bottom(box_), bottom(drop)),
                "{layer} {box_:?} must coincide with the drop zone {drop:?}"
            );
        }
        panel.open_tab(Tab::Share);
        panel.with(|view, _| {
            view.peers = vec![peer("28DD5FF0", "Xiaomi 16", "192.168.1.2", true)];
            view.picked = vec![std::path::PathBuf::from("C:/tmp/a.jpg")];
        });
        let card = panel.bounds("peer-28DD5FF0");
        assert_same_box(panel.bounds("fade-peer-28DD5FF0"), card, "device card");
    }

    /// The log opens as a centered flyout over the page and dismisses outside.
    #[test]
    fn log_tooltip_floats_over_the_page() {
        let mut panel = Panel::new(gpui::WindowAppearance::Dark);
        // Closed at rest: the page fills the card, no log overlay.
        assert_page_fills_card(&mut panel, Tab::Share);
        assert!(panel.find("log-tooltip").is_none());

        panel.with(|view, _| view.log_open = true);
        panel.draw();
        assert!(
            panel.read(|view| view.log_open),
            "opening the log action opens the card"
        );
        settle(&mut panel);
        let tip = panel.bounds("log-tooltip");
        assert!(
            close(width(tip), ui::PANEL_W - 2.0 * LOG_MARGIN)
                && close(left(tip), LOG_MARGIN)
                && close(right(tip), ui::PANEL_W - LOG_MARGIN),
            "the card is centred and a little narrower than the panel: {tip:?}"
        );
        assert!(height(tip) > 20.0 && height(tip) <= LOG_MAX_H, "{tip:?}");
        // It floats over the page: nothing gets pushed up.
        assert_page_fills_card(&mut panel, Tab::Share);
        assert_fixed_frame(&mut panel);
        // Clicking inside the card leaves it open.
        panel.click("log-tooltip");
        assert!(panel.read(|view| view.log_open));
        // The explicit collapse action closes it without racing the page click.
        panel.click("log-close");
        assert!(!panel.read(|view| view.log_open));
        assert_page_fills_card(&mut panel, Tab::Share);
        panel.draw();
        assert!(panel.find("log-tooltip").is_none());

        // About's 运行日志 button toggles open and then closed on a second
        // click; there is no outside mouse-down handler fighting the toggle.
        panel.open_tab(Tab::Settings);
        panel.click("settings-tab-about");
        panel.click("about-log");
        assert!(panel.read(|view| view.log_open));
        panel.draw();
        assert!(panel.find("log-tooltip").is_some());
        panel.click("about-log");
        assert!(
            !panel.read(|view| view.log_open),
            "a second click on 运行日志 closes the overlay"
        );
        panel.draw();
        assert!(panel.find("log-tooltip").is_none());
    }

    #[test]
    fn sidebar_width_clamps_and_collapse_is_persisted() {
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        assert!(
            panel.find("nav-collapse").is_some(),
            "the sidebar has a one-click collapse button"
        );
        assert!(panel.find("settings-nav").is_none());
        assert!(panel.find("sidebar-quit").is_none());
        panel.with(|view, _| {
            view.adjust_sidebar_width(-10_000.);
            assert_eq!(view.settings.sidebar_width, 64);
            view.adjust_sidebar_width(10_000.);
            assert_eq!(view.settings.sidebar_width, 320);
            view.settings.sidebar_width = 275;
            view.settings.sidebar_collapsed = false;
        });
        panel.draw();
        assert_eq!(nav_width(&panel), 275.0);
        // The collapse button sits at the bottom of the sidebar with its icon
        // in the same column as the nav icons above (10px inset + 12px row
        // padding).
        let collapse_icon = panel.bounds("nav-collapse-icon");
        let last_tab = panel.bounds(tab_selector(7));
        assert!(
            close(left(collapse_icon), 22.0) && top(collapse_icon) > bottom(last_tab),
            "collapse icon {collapse_icon:?} below {last_tab:?}"
        );
        assert_fixed_frame(&mut panel);

        // One click on the hamburger button folds the sidebar to the 64px
        // icon rail, and a second click restores the expanded width.
        panel.click("nav-collapse");
        assert!(panel.read(|view| view.settings.sidebar_collapsed));
        settle(&mut panel);
        assert_eq!(nav_width(&panel), 64.0);
        let collapsed_icon = panel.bounds("nav-collapse-icon");
        assert!(
            close(left(collapsed_icon), 22.0),
            "collapsed collapse icon {collapsed_icon:?}"
        );
        assert_fixed_frame(&mut panel);
        panel.click("nav-collapse");
        assert!(!panel.read(|view| view.settings.sidebar_collapsed));
        settle(&mut panel);
        assert_eq!(nav_width(&panel), 275.0);
        assert_fixed_frame(&mut panel);

        // Dragging the sidebar handle left past the rail width folds it to
        // icons while remembering the expanded width.
        let handle = panel.bounds("nav-resize").center();
        panel
            .cx
            .simulate_mouse_down(handle, gpui::MouseButton::Left, Modifiers::none());
        let collapsed_at = gpui::Point {
            x: handle.x - px(250.0),
            y: handle.y,
        };
        panel.cx.simulate_mouse_move(
            collapsed_at,
            Some(gpui::MouseButton::Left),
            Modifiers::none(),
        );
        panel.draw();
        assert!(panel.read(|view| view.settings.sidebar_collapsed));
        assert_eq!(panel.read(|view| view.settings.sidebar_width), 275);
        assert_eq!(nav_width(&panel), 64.0);
        panel
            .cx
            .simulate_mouse_up(collapsed_at, gpui::MouseButton::Left, Modifiers::none());
        panel.draw();
        assert_eq!(panel.read(|view| view.settings.sidebar_width), 275);
        assert_fixed_frame(&mut panel);
        let persisted = Settings::load();
        assert!(persisted.sidebar_collapsed);
        assert_eq!(persisted.sidebar_width, 275);
        drop(panel);

        // A fresh panel restores the rail; dragging the handle right expands
        // it again and persists the resulting width.
        let mut panel = Panel::with_settings(gpui::WindowAppearance::Light, persisted);
        assert!(panel.read(|view| view.settings.sidebar_collapsed));
        assert_eq!(nav_width(&panel), 64.0);
        panel.draw();
        let handle = panel.bounds("nav-resize").center();
        panel
            .cx
            .simulate_mouse_down(handle, gpui::MouseButton::Left, Modifiers::none());
        let expanded_at = gpui::Point {
            x: handle.x + px(196.0),
            y: handle.y,
        };
        panel.cx.simulate_mouse_move(
            expanded_at,
            Some(gpui::MouseButton::Left),
            Modifiers::none(),
        );
        panel.draw();
        assert!(!panel.read(|view| view.settings.sidebar_collapsed));
        let width = panel.read(|view| view.settings.sidebar_width);
        assert!(width > 64, "dragging right expands the rail: {width}");
        panel
            .cx
            .simulate_mouse_up(expanded_at, gpui::MouseButton::Left, Modifiers::none());
        panel.draw();
        let persisted = Settings::load();
        assert!(!persisted.sidebar_collapsed);
        assert_eq!(persisted.sidebar_width, width);
        assert_fixed_frame(&mut panel);

        // The collapse button also persists its choice.
        panel.click("nav-collapse");
        assert!(Settings::load().sidebar_collapsed);
        assert_eq!(Settings::load().sidebar_width, width);
        settle(&mut panel);
        panel.click("nav-collapse");
        assert!(!Settings::load().sidebar_collapsed);
        settle(&mut panel);
        assert_fixed_frame(&mut panel);
    }

    #[test]
    fn banner_pushes_the_page_down_by_its_own_height() {
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        assert_page_fills_card(&mut panel, Tab::Share);
        panel.with(|view, _| {
            view.banner = Some(Banner::transient(
                "已接收文件",
                "hqline.mp4 · 254.2 MB，已保存到接收目录",
            ));
        });
        let bar = panel.bounds("info-bar");
        assert!(
            height(bar) >= 48.0 && close(left(bar), content_left(&panel)),
            "{bar:?}"
        );
        let close_button = panel.bounds("info-bar-close");
        assert!(close(height(close_button), 38.0), "{close_button:?}");
        // The page starts right under the banner's container bottom padding.
        assert_page_fills_card(&mut panel, Tab::Share);
        panel.click("info-bar-close");
        assert!(panel.read(|view| view.banner.is_none()));
        assert_page_fills_card(&mut panel, Tab::Share);
    }

    /// The transfers page drop zone is the single pick and drop target; the
    /// device-radar page no longer renders the old send-file box.
    #[test]
    fn send_box_is_the_single_pick_and_drop_target() {
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        assert!(
            panel.find("pick-files").is_none(),
            "the header must not carry a second pick button"
        );
        assert!(panel.find("send-box").is_none());
        panel.open_tab(Tab::Transfers);
        assert!(panel.find("send-box").is_none());
        panel.scroll_into_view("transfers-scroll", "transfer-drop");
        let page = panel.bounds(page_selector(Tab::Transfers));
        let send = panel.bounds("transfer-drop");
        assert!(
            top(send) >= top(page) && bottom(send) <= bottom(page),
            "send box {send:?} inside {page:?}"
        );
        // Hovering the zone drives the fade to the accent dashed frame.
        panel
            .cx
            .simulate_mouse_move(send.center(), None, Modifiers::none());
        panel.draw();
        assert!(
            panel.read(|view| view.hover_flag_by("drop-zone-hover").get()),
            "hovering the zone lights the accent dashed frame"
        );
        assert!(
            !panel.read(|view| view.hover_flag_by("drop-zone-drag").get()),
            "a plain pointer pass is not a drag-over"
        );
        assert!(!panel.cx.read(|app| app.has_active_drag()));
        let away = panel.bounds("nav-resize").center();
        panel.cx.simulate_mouse_move(away, None, Modifiers::none());
        panel.draw();
        assert!(
            !panel.read(|view| view.hover_flag_by("drop-zone-hover").get()),
            "leaving the zone fades the accent back out"
        );
        panel
            .cx
            .simulate_mouse_move(send.center(), None, Modifiers::none());
        panel.draw();
        assert!(panel.read(|view| view.hover_flag_by("drop-zone-hover").get()));

        // What the platform sends for an Explorer drag: enter, then positions.
        panel.cx.simulate_event(gpui::FileDropEvent::Entered {
            position: send.center(),
            paths: gpui::ExternalPaths::default(),
        });
        panel.cx.simulate_event(gpui::FileDropEvent::Pending {
            position: send.center(),
        });
        panel.draw();
        assert!(
            panel.read(|view| view.hover_flag_by("drop-zone-drag").get()),
            "the drag is over the zone"
        );
        // Moving the drag off the zone clears it again.
        let elsewhere = panel.bounds("seg-1").center();
        panel.cx.simulate_event(gpui::FileDropEvent::Pending {
            position: elsewhere,
        });
        panel.draw();
        assert!(!panel.read(|view| view.hover_flag_by("drop-zone-drag").get()));
        panel.cx.simulate_event(gpui::FileDropEvent::Pending {
            position: send.center(),
        });
        panel.draw();
        assert!(panel.read(|view| view.hover_flag_by("drop-zone-drag").get()));

        panel.cx.simulate_event(gpui::FileDropEvent::Submit {
            position: send.center(),
        });
        panel.draw();
        assert!(
            !panel.cx.read(|app| app.has_active_drag()),
            "the drop ends the drag"
        );
        assert!(!panel.read(|view| view.hover_flag_by("drop-zone-drag").get()));
        // The drop reached the handler (the test double carries no paths, so
        // it is reported as "nothing droppable").
        let last = panel.read(|view| view.log.last().map(|entry| entry.message.clone()));
        assert!(
            last.as_deref()
                .is_some_and(|m| m.contains("未找到可发送的常规文件")),
            "{last:?}"
        );

        // Clicking the zone is the picker (disabled under the test seam, so it
        // must simply be a no-op that leaves the frame intact).
        panel.click("transfer-drop");
        assert_fixed_frame(&mut panel);
    }
    /// histories.
    #[test]
    fn long_lists_scroll_instead_of_squashing() {
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        panel.with(|view, _| {
            view.picked = (0..6)
                .map(|n| std::path::PathBuf::from(format!("C:/tmp/photo-{n}.jpg")))
                .collect();
            view.transfers = (0..8)
                .map(|n| Transfer {
                    direction: Direction::Inbound,
                    name: format!("clip-{n}.mp4"),
                    size: "1.0 MB".to_owned(),
                    peer: None,
                    path: None,
                })
                .collect();
        });
        panel.open_tab(Tab::Transfers);
        assert!(
            panel.find("transfer-open-7").is_some(),
            "transfer history renders on the transfers page"
        );
        let page = panel.bounds(page_selector(Tab::Transfers));
        let send = panel.bounds("transfer-drop");
        assert!(
            height(send) > 84.0,
            "staged list keeps its height: {send:?}"
        );
        // The last row's reveal button is laid out at full size below the fold.
        let last = panel.bounds("transfer-open-7");
        assert!(close(height(last), 28.0), "{last:?}");
        assert!(top(last) > bottom(page), "{last:?} starts below {page:?}");
        panel.scroll_into_view("transfers-scroll", "transfer-open-7");
        let page = panel.bounds(page_selector(Tab::Transfers));
        let last = panel.bounds("transfer-open-7");
        assert!(
            top(last) >= top(page) && bottom(last) <= bottom(page),
            "{last:?} scrolled into {page:?}"
        );
        assert!(close(height(last), 28.0), "{last:?}");
    }

    /// The open/close motion is time-based and painted, so the harness can
    /// only pin its state machine: a tray show request reveals the panel on
    /// the next poll tick, a close request plays the close animation and
    /// hides when it ends, and a reveal that lands mid-close wins.
    #[test]
    fn tray_show_and_hide_requests_drive_the_reveal_state() {
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        assert!(panel.read(|view| !view.revealed && !view.closing));
        // The login page and the panel both render blank while hidden.
        assert_fixed_frame(&mut panel);

        // Let the poller reach its first sleep before moving the test clock.
        panel.cx.run_until_parked();
        crate::tray::show_panel();
        panel.cx.executor().advance_clock(POLL_INTERVAL);
        panel.cx.run_until_parked();
        panel.draw();
        assert!(
            panel.read(|view| view.revealed && !view.closing && view.reveal_epoch == 1),
            "a tray show request reveals the panel on the next poll tick"
        );

        if !crate::tray::animations_enabled() {
            return; // the user turned Windows animations off: no close state
        }
        panel.with(|view, cx| view.request_close(cx));
        assert!(panel.read(|view| view.closing && view.revealed));

        // A tray click during the fade re-opens instead of hiding.
        crate::tray::show_panel();
        panel.cx.executor().advance_clock(POLL_INTERVAL);
        panel.cx.run_until_parked();
        panel.draw();
        assert!(panel.read(|view| view.revealed && !view.closing && view.reveal_epoch == 2));
        panel
            .cx
            .executor()
            .advance_clock(CLOSE_ANIMATION + Duration::from_millis(50));
        panel.cx.run_until_parked();
        panel.draw();
        assert!(
            panel.read(|view| view.revealed && !view.closing),
            "the pending hide from the cancelled close must not fire"
        );

        panel.with(|view, cx| view.request_close(cx));
        assert!(panel.read(|view| view.closing));
        panel
            .cx
            .executor()
            .advance_clock(CLOSE_ANIMATION + Duration::from_millis(50));
        panel.cx.run_until_parked();
        panel.draw();
        assert!(panel.read(|view| !view.revealed && !view.closing));
        assert_fixed_frame(&mut panel);
    }

    /// Lets an animation (switch knob, log flyout) finish: draw so the
    /// animation starts, advance the executor clock past its duration (gpui
    /// drives animations from the executor clock, which the test scheduler
    /// controls) and draw again.
    fn settle(panel: &mut Panel) {
        panel.draw();
        panel
            .cx
            .executor()
            .advance_clock(Duration::from_millis(220));
        panel.cx.run_until_parked();
        panel.draw();
    }

    /// Advances the test clock in one step and lets the poller and any
    /// executor timers (scrollbar expand / collapse / hide) run.
    fn advance(panel: &mut Panel, ms: u64) {
        panel.cx.run_until_parked();
        panel.cx.executor().advance_clock(Duration::from_millis(ms));
        panel.cx.run_until_parked();
        panel.draw();
    }

    /// The caption ✕ must dismiss the panel. Its client-click path goes
    /// straight to `request_close` (the OS `WM_CLOSE` path is deferred in
    /// main.rs, because inside that callback the window is still on the update
    /// stack and re-entering it through `WindowHandle::update` fails — which is
    /// how the close button ended up dead), plays the close animation and
    /// ends hidden.
    #[test]
    fn window_close_request_dismisses_the_panel() {
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        // Open the way the tray does: a show request picked up by the poller.
        panel.cx.run_until_parked();
        crate::tray::show_panel();
        panel.cx.executor().advance_clock(POLL_INTERVAL);
        panel.cx.run_until_parked();
        panel.draw();
        assert!(panel.read(|view| view.revealed && !view.closing));
        settle(&mut panel);

        panel.with(|view, cx| view.request_close(cx));
        assert!(
            panel.read(|view| view.closing || !view.revealed),
            "the click starts the close (animation, or an immediate hide)"
        );
        advance(&mut panel, CLOSE_ANIMATION.as_millis() as u64 + 50);
        assert!(
            panel.read(|view| !view.revealed && !view.closing),
            "the panel ends hidden"
        );
        assert_fixed_frame(&mut panel);
    }

    /// The status bar's power button must really ask GPUI to exit. Setting
    /// `tray::QUIT_REQUESTED` alone only opens the close interceptor; nothing
    /// generated the close message, so the app stayed resident in the tray.
    /// The sidebar no longer carries its own power/settings buttons; quitting
    /// goes through the tray flyout. This pins the quit handler the flyout
    /// calls: it arms the close interceptor, dispatches app quit and logs it.
    #[test]
    fn quit_request_arms_interceptor_and_dispatches_app_quit() {
        struct ResetQuitFlags;
        impl Drop for ResetQuitFlags {
            fn drop(&mut self) {
                crate::QUITTING.store(false, Ordering::SeqCst);
                crate::tray::QUIT_REQUESTED.store(false, Ordering::SeqCst);
            }
        }

        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        assert!(panel.find("sidebar-quit").is_none());
        crate::QUITTING.store(false, Ordering::SeqCst);
        crate::tray::QUIT_REQUESTED.store(false, Ordering::SeqCst);
        let _reset = ResetQuitFlags;

        panel.with(|_, cx| crate::request_quit(cx));

        assert!(
            crate::tray::quit_requested(),
            "quitting must arm the close interceptor"
        );
        assert!(
            crate::QUITTING.load(Ordering::SeqCst),
            "quitting must dispatch app quit, not flip the close guard alone"
        );
    }

    /// Win11 overlay scrollbar geometry: a 12px column at the right edge of
    /// the viewport; an 8px thumb inset `ScrollBarThumbOffset` (2px) from the
    /// edge, 30px minimum, parked at the top at offset zero and flush with
    /// the viewport bottom at the end; only on pages whose content overflows.
    #[test]
    fn scrollbar_matches_the_win11_geometry() {
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        let page_right = ui::PANEL_W - CARD_MARGIN - 1.0;
        // The share page at rest is taller than the panel, so it scrolls.
        let share = panel.bounds("scrollbar-share-scroll");
        assert!(
            close(right(share), page_right) && close(width(share), ui::SCROLLBAR_W),
            "{share:?}"
        );
        // The clipboard page fits: no scrollbar.
        panel.open_tab(Tab::Clipboard);
        assert!(panel.find("scrollbar-clipboard-scroll").is_none());
        panel.open_tab(Tab::Settings);
        let bar = panel.bounds("scrollbar-settings-scroll");
        let scroll = panel.bounds("settings-scroll");
        let page = panel.bounds(page_selector(Tab::Settings));
        assert!(
            close(width(bar), ui::SCROLLBAR_W)
                && close(right(bar), page_right)
                && close(top(bar), top(scroll))
                && close(bottom(bar), bottom(scroll))
                && close(bottom(scroll), bottom(page)),
            "scrollbar {bar:?} on scroll {scroll:?} page {page:?}"
        );
        let thumb = panel.bounds("scroll-thumb-settings-scroll");
        // Rest: 8px wide and 2px in from the edge — not flush with it.
        assert!(
            close(width(thumb), ui::SCROLLBAR_THUMB_W)
                && close(right(thumb), page_right - ui::SCROLLBAR_THUMB_INSET)
                && height(thumb) >= ui::SCROLLBAR_THUMB_MIN
                && close(top(thumb), top(scroll)),
            "thumb {thumb:?}"
        );
        // Scrolled to the end, the thumb sits flush with the viewport bottom.
        panel.with(|view, _| {
            let handle = view.scroll_handle("settings-scroll");
            handle.set_offset(gpui::point(px(0.), -handle.max_offset().y));
        });
        let page = panel.bounds(page_selector(Tab::Settings));
        let thumb = panel.bounds("scroll-thumb-settings-scroll");
        assert!(close(bottom(thumb), bottom(page)), "{thumb:?} in {page:?}");
    }

    /// Win11 scrollbar auto-hide: hidden at rest, shown at once by hovering the
    /// column (the thumb widens only after `ScrollBarExpandBeginTime` = 400ms,
    /// shrinks back 500ms after the pointer leaves) and by scrolling, and
    /// faded out 2s after the last activity (`ScrollBarContractDelay`).
    #[test]
    fn scrollbar_auto_hides_after_idle() {
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        panel.open_tab(Tab::Settings);
        let page = panel.bounds(page_selector(Tab::Settings));
        let bar = panel.bounds("scrollbar-settings-scroll");
        let show = |panel: &mut Panel| {
            panel.read(|view| view.hover_flag_by("scrollbar-show-settings-scroll").get())
        };
        let expand = |panel: &mut Panel| {
            panel.read(|view| view.hover_flag_by("scrollbar-expand-settings-scroll").get())
        };
        assert!(!show(&mut panel) && !expand(&mut panel), "hidden at rest");

        // Hovering the column shows the bar at once; the thumb waits 400ms.
        panel
            .cx
            .simulate_mouse_move(bar.center(), None, Modifiers::none());
        panel.draw();
        assert!(show(&mut panel), "hover shows the bar");
        advance(&mut panel, 350);
        assert!(!expand(&mut panel), "the thumb waits for the expand delay");
        advance(&mut panel, 100);
        assert!(expand(&mut panel), "400ms of hover widens the thumb");

        // Leaving: still shown, thumb shrinks after 500ms, the bar fades out
        // after 2s.
        panel
            .cx
            .simulate_mouse_move(page.center(), None, Modifiers::none());
        panel.draw();
        advance(&mut panel, 550);
        assert!(
            !expand(&mut panel),
            "the thumb shrinks after the contract delay"
        );
        assert!(show(&mut panel), "the bar stays for the contract delay");
        advance(&mut panel, 1300);
        assert!(show(&mut panel), "still shown before the 2s idle timeout");
        advance(&mut panel, 200);
        assert!(!show(&mut panel), "2s after leaving the bar fades out");

        // Scrolling shows it again; the idle timer restarts on every scroll.
        panel.scroll(page_selector(Tab::Settings), -3.0);
        advance(&mut panel, 80);
        assert!(show(&mut panel), "scrolling shows the bar");
        advance(&mut panel, 1100);
        assert!(show(&mut panel), "still shown 1.1s after the scroll");
        advance(&mut panel, 1100);
        assert!(!show(&mut panel), "2s after the last scroll the bar hides");
    }

    /// The wheel, a thumb drag (one-to-one with the pointer) and a track press
    /// all move the scroll offset; the thumb follows the offset and stays the
    /// same length; releasing the thumb ends the drag.
    #[test]
    fn scrollbar_thumb_follows_scroll_paging_and_dragging() {
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        panel.open_tab(Tab::Settings);
        let thumb0 = panel.bounds("scroll-thumb-settings-scroll");
        let bar = panel.bounds("scrollbar-settings-scroll");

        // The wheel scrolls, and the thumb follows while staying the same size.
        panel.scroll(page_selector(Tab::Settings), -3.0);
        let thumb1 = panel.bounds("scroll-thumb-settings-scroll");
        assert!(top(thumb1) > top(thumb0), "{thumb0:?} -> {thumb1:?}");
        assert!(close(height(thumb1), height(thumb0)));
        let offset1 = panel.read(|view| view.scroll_handle("settings-scroll").offset().y);
        assert!(offset1 < px(0.));

        // Dragging the thumb down scrolls, one-to-one with the pointer;
        // releasing ends the drag.
        let start = thumb1.center();
        panel.cx.simulate_mouse_move(start, None, Modifiers::none());
        panel
            .cx
            .simulate_mouse_down(start, gpui::MouseButton::Left, Modifiers::none());
        let dragged = gpui::Point {
            x: start.x,
            y: start.y + px(40.),
        };
        panel
            .cx
            .simulate_mouse_move(dragged, Some(gpui::MouseButton::Left), Modifiers::none());
        panel.draw();
        let offset2 = panel.read(|view| view.scroll_handle("settings-scroll").offset().y);
        assert!(
            offset2 < offset1,
            "dragging down scrolls: {offset1:?} -> {offset2:?}"
        );
        assert!(panel.read(|view| view.scroll_drag.is_some()));
        let thumb2 = panel.bounds("scroll-thumb-settings-scroll");
        assert!(
            close(top(thumb2) - top(thumb1), 40.0),
            "the thumb follows the pointer: {thumb1:?} -> {thumb2:?}"
        );
        panel
            .cx
            .simulate_mouse_up(dragged, gpui::MouseButton::Left, Modifiers::none());
        panel.draw();
        assert!(panel.read(|view| view.scroll_drag.is_none()));
        // Moving after release no longer scrolls.
        panel.cx.simulate_mouse_move(
            gpui::Point {
                x: start.x,
                y: start.y + px(90.),
            },
            None,
            Modifiers::none(),
        );
        panel.draw();
        assert_eq!(
            panel.read(|view| view.scroll_handle("settings-scroll").offset().y),
            offset2
        );

        // Pressing the track below the thumb pages down.
        let below = gpui::Point {
            x: bar.center().x,
            y: px(bottom(thumb2) + 12.0),
        };
        panel.cx.simulate_mouse_move(below, None, Modifiers::none());
        panel.cx.simulate_click(below, Modifiers::none());
        panel.draw();
        let offset3 = panel.read(|view| view.scroll_handle("settings-scroll").offset().y);
        assert!(
            offset3 < offset2,
            "paging down scrolls: {offset2:?} -> {offset3:?}"
        );
        let thumb3 = panel.bounds("scroll-thumb-settings-scroll");
        assert!(top(thumb3) > top(thumb2));
    }

    /// WinUI `ToggleSwitch` geometry: 40x20 track, a 12px knob 3px in from its
    /// active edge at rest (the on knob is 3px from the right edge, not 2px),
    /// 14px on hover and 17x14 while pressed; and the first frame already sits
    /// at the target position — no slide-in from the off end.
    #[test]
    fn switch_knob_matches_the_win11_geometry() {
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        panel.with(|view, _| view.settings.clipboard = true);
        panel.open_tab(Tab::Clipboard);
        let track = panel.bounds("clip-row-track");
        assert!(
            close(width(track), 40.0) && close(height(track), 20.0),
            "{track:?}"
        );
        let knob = panel.bounds("clip-row-knob");
        assert!(
            close(width(knob), 12.0)
                && close(height(knob), 12.0)
                && close(top(knob), top(track) + 4.0)
                && close(right(knob), right(track) - 3.0),
            "on knob {knob:?} in track {track:?}"
        );

        // Hover: 14x14, still 3px in from the right edge.
        panel
            .cx
            .simulate_mouse_move(track.center(), None, Modifiers::none());
        settle(&mut panel);
        let knob = panel.bounds("clip-row-knob");
        assert!(
            close(width(knob), 14.0)
                && close(height(knob), 14.0)
                && close(top(knob), top(track) + 3.0)
                && close(right(knob), right(track) - 3.0),
            "hover knob {knob:?} in track {track:?}"
        );

        // Pressed: 17x14, anchored 3px from the right edge.
        panel
            .cx
            .simulate_mouse_down(track.center(), gpui::MouseButton::Left, Modifiers::none());
        settle(&mut panel);
        let knob = panel.bounds("clip-row-knob");
        assert!(
            close(width(knob), 17.0)
                && close(height(knob), 14.0)
                && close(right(knob), right(track) - 3.0),
            "pressed knob {knob:?} in track {track:?}"
        );

        // Release over the switch toggles it off; while still hovered the off
        // knob sits 3px from the left edge and is 14px wide.
        panel
            .cx
            .simulate_mouse_up(track.center(), gpui::MouseButton::Left, Modifiers::none());
        settle(&mut panel);
        assert!(!panel.read(|view| view.settings.clipboard));
        let knob = panel.bounds("clip-row-knob");
        assert!(
            close(width(knob), 14.0)
                && close(height(knob), 14.0)
                && close(left(knob), left(track) + 3.0),
            "off hovered knob {knob:?} in track {track:?}"
        );

        // Away from the row: back to 12x12, 3px from the left edge.
        let page = panel.bounds(page_selector(Tab::Clipboard));
        panel
            .cx
            .simulate_mouse_move(page.center(), None, Modifiers::none());
        settle(&mut panel);
        let knob = panel.bounds("clip-row-knob");
        assert!(
            close(width(knob), 12.0)
                && close(height(knob), 12.0)
                && close(left(knob), left(track) + 3.0)
                && close(top(knob), top(track) + 4.0),
            "off knob {knob:?} in track {track:?}"
        );
    }

    #[test]
    fn clipboard_page_lists_each_sync_with_its_content() {
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        panel.open_tab(Tab::Clipboard);
        assert!(panel.find("empty-clipboard-logs").is_some());
        assert!(panel.find("clip-log-0").is_none());

        panel.with(|view, _| {
            view.service
                .push_event_for_test(ServiceEvent::ClipboardReceived {
                    source_did: "28DD5FF0".to_owned(),
                    preview: "手机复制的文本".to_owned(),
                    text: "手机复制的文本".to_owned(),
                    char_count: 7,
                });
            assert!(view.poll());
        });
        let logs = panel.read(|view| view.clipboard_logs.clone());
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].direction, ClipboardDirection::Incoming);
        assert_eq!(logs[0].summary, "来自 28DD5FF0（7 字）");
        assert_eq!(logs[0].detail, "手机复制的文本");
        assert!(logs[0].complete);
        assert!(logs[0].observed_at.is_some());
        assert!(logs[0].metadata().contains("设备名称不可用"));
        assert!(logs[0].metadata().contains("UTC Unix 秒"));
        let first = panel.bounds("clip-log-0");
        assert!(
            close(width(first), content_width(&panel)) && close(left(first), content_left(&panel)),
            "clipboard row {first:?}"
        );
        assert_eq!(
            logs[0].peer_name, None,
            "offline peers use an explicit fallback in the row"
        );
        panel.click("clip-detail-0");
        assert_eq!(
            panel.read(|view| view.clipboard_detail.as_ref().unwrap().detail.clone()),
            "手机复制的文本"
        );
        assert!(panel.find("clipboard-detail-page").is_some());
        assert!(panel.find("clipboard-detail-close").is_some());
        panel.click("clipboard-detail-close");
        assert!(panel.find("clipboard-detail-page").is_none());

        panel.with(|view, _| {
            view.service
                .push_event_for_test(ServiceEvent::ClipboardSent {
                    sequence: 7,
                    channel: "mesh".to_owned(),
                    preview: "本机复制的文本…".to_owned(),
                    text: "本机复制的文本".to_owned(),
                });
            view.poll();
        });
        let logs = panel.read(|view| view.clipboard_logs.clone());
        assert_eq!(logs.len(), 2);
        assert_eq!(logs[0].direction, ClipboardDirection::Outgoing);
        assert_eq!(logs[0].summary, "同步至手机（mesh #7）");
        assert_eq!(logs[0].detail, "本机复制的文本");
        assert!(
            logs[0].complete,
            "outgoing events now carry the full text that was sent"
        );
        assert_eq!(logs[1].detail, "手机复制的文本");
        let tray = panel.read(|view| view.tray_snapshot());
        assert!(tray.clipboard[0].copyable);
        assert!(tray.clipboard[1].copyable);
        panel.draw();
        assert!(panel.find("clip-copy-0").is_some());
        panel.click("clip-detail-0");
        assert!(panel.read(|view| view.clipboard_detail.as_ref().unwrap().complete));
        assert!(panel.find("clipboard-detail-copy").is_some());
        panel.click("clipboard-detail-close");
        let newest = panel.bounds("clip-log-0");
        let older = panel.bounds("clip-log-1");
        assert!(
            bottom(newest) <= top(older) + 0.6,
            "newest row comes first: {newest:?} {older:?}"
        );

        // A send without a decodable preview still gets a row with a fallback.
        panel.with(|view, _| {
            view.service
                .push_event_for_test(ServiceEvent::ClipboardSent {
                    sequence: 8,
                    channel: "channel".to_owned(),
                    preview: String::new(),
                    text: String::new(),
                });
            view.poll();
        });
        let logs = panel.read(|view| view.clipboard_logs.clone());
        assert_eq!(logs[0].summary, "同步至手机（channel #8）");
        assert_eq!(logs[0].detail, "已推送本地剪贴板更新");
        assert!(!logs[0].complete);
        assert_fixed_frame(&mut panel);
    }

    #[test]
    fn clipboard_detail_keeps_snapshot_after_new_rows_and_eviction() {
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        panel.open_tab(Tab::Clipboard);
        panel.with(|view, _| {
            view.push_clipboard_log(ClipboardDirection::Incoming, "original", "original text");
        });
        panel.draw();
        panel.click("clip-detail-0");
        panel.with(|view, _| {
            for n in 0..CLIPBOARD_LOG_LIMIT {
                view.push_clipboard_log(
                    ClipboardDirection::Incoming,
                    format!("new {n}"),
                    format!("new text {n}"),
                );
            }
        });
        panel.draw();
        assert!(panel.find("clipboard-detail-page").is_some());
        panel.read(|view| {
            assert_eq!(view.clipboard_logs.len(), CLIPBOARD_LOG_LIMIT);
            assert!(
                view.clipboard_logs
                    .iter()
                    .all(|entry| entry.detail != "original text")
            );
            let selected = view.clipboard_detail.as_ref().unwrap();
            assert_eq!(selected.summary, "original");
            assert_eq!(selected.detail, "original text");
        });
        panel.click("clipboard-detail-close");
        assert!(panel.read(|view| view.clipboard_detail.is_none()));
        panel.click("clip-detail-0");
        assert_eq!(
            panel.read(|view| view.clipboard_detail.as_ref().unwrap().detail.clone()),
            format!("new text {}", CLIPBOARD_LOG_LIMIT - 1)
        );
    }

    #[test]
    fn clipboard_log_keeps_thirty_rows_and_clamps_long_text() {
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        panel.open_tab(Tab::Clipboard);
        panel.with(|view, _| {
            for n in 1..=35_u64 {
                view.service
                    .push_event_for_test(ServiceEvent::ClipboardReceived {
                        source_did: "28DD5FF0".to_owned(),
                        preview: format!("第 {n} 条同步内容"),
                        text: format!("第 {n} 条同步内容"),
                        char_count: n as usize,
                    });
            }
            view.poll();
        });
        let logs = panel.read(|view| view.clipboard_logs.clone());
        assert_eq!(logs.len(), CLIPBOARD_LOG_LIMIT);
        assert_eq!(logs[0].summary, "来自 28DD5FF0（35 字）");
        assert_eq!(logs[0].detail, "第 35 条同步内容");
        assert_eq!(
            logs[CLIPBOARD_LOG_LIMIT - 1].summary,
            "来自 28DD5FF0（6 字）"
        );
        // Thirty rows overflow the fixed panel, so the page scrolls.
        assert!(panel.find("scrollbar-clipboard-scroll").is_some());

        // A long preview is clamped to three caption lines: 16px row padding,
        // a 20px summary, a 2px gap and 3 x 16px lines = 86px.
        panel.with(|view, _| {
            view.clipboard_logs.clear();
            view.push_clipboard_log(
                ClipboardDirection::Incoming,
                "来自 28DD5FF0（800 字）",
                "长文本".repeat(160),
            );
        });
        let row = panel.bounds("clip-log-0");
        assert!(
            height(row) > 54.0 && height(row) <= 86.6,
            "long clipboard row should clamp to three lines: {row:?}"
        );
        assert_fixed_frame(&mut panel);
    }

    #[test]
    fn poll_reconciles_a_running_header_after_its_worker_exits() {
        let mut panel = Panel::new(gpui::WindowAppearance::Dark);
        panel.with(|view, _| {
            view.status = Status::Running(60562);
            view.did = "28DD5FF0".to_owned();
            view.account_hash = "1651".to_owned();
            view.peers = vec![peer("28DD5FF0", "Xiaomi 16", "192.168.1.2", true)];
            view.notification_sync = NotificationSync {
                state: "active".to_owned(),
                subscribed_count: 2,
                message: String::new(),
            };
            // No worker thread was started in this test: it has exited.
            assert!(view.poll());
        });
        let reconciled = panel.read(|view| {
            (
                view.status.clone(),
                view.peers.is_empty(),
                view.did.is_empty(),
                view.account_hash.is_empty(),
                view.notification_sync.state.clone(),
                view.online(),
            )
        });
        assert_eq!(reconciled.0, Status::Stopped);
        assert!(reconciled.1 && reconciled.2 && reconciled.3);
        assert!(reconciled.4.is_empty());
        assert!(!reconciled.5, "a dead worker must no longer show as online");
        assert_fixed_frame(&mut panel);
    }

    #[test]
    fn vanished_worker_restarts_with_capped_backoff_until_it_comes_back() {
        let mut panel = Panel::new(gpui::WindowAppearance::Dark);
        panel.with(|view, _| {
            view.status = Status::Running(60562);
            view.receiver_desired = true;
            assert!(view.poll());
            assert_eq!(view.status, Status::Stopped);
            assert!(view.receiver_down);
            assert_eq!(view.receiver_restart_attempts, 0);
            assert!(view.receiver_restart_at.is_some());
            assert!(view
                .log
                .iter()
                .any(|entry| entry.message.contains("接收服务线程已退出，1 秒后自动重启")));

            // Attempt 1 becomes due.
            view.receiver_restart_at = Some(Instant::now() - Duration::from_millis(10));
            assert!(view.poll());
            assert_eq!(view.receiver_restart_attempts, 1);
            assert!(view.receiver_down);
            assert!(view.receiver_restart_at.is_some());
            assert!(view
                .log
                .iter()
                .any(|entry| entry.message.contains("正在自动重启接收服务（第 1 次）")));

            // Attempt 2 is still pending until its backoff elapses.
            let due_later = view.receiver_restart_at;
            assert!(!view.poll());
            assert_eq!(view.receiver_restart_attempts, 1);
            assert_eq!(view.receiver_restart_at, due_later);

            view.receiver_restart_at = Some(Instant::now() - Duration::from_millis(10));
            assert!(view.poll());
            assert_eq!(view.receiver_restart_attempts, 2);
            let later = view
                .receiver_restart_at
                .expect("backoff schedules the next attempt while the worker is still down");
            assert!(
                later.saturating_duration_since(Instant::now()) > Duration::from_millis(900),
                "backoff should grow past the first 1s step"
            );
        });
    }

    #[test]
    fn explicit_stop_does_not_schedule_an_automatic_restart() {
        let mut panel = Panel::new(gpui::WindowAppearance::Dark);
        panel.with(|view, _| {
            view.status = Status::Stopped;
            view.receiver_desired = false;
            view.receiver_down = false;
            view.receiver_restart_at = None;
            assert!(!view.poll());
            assert!(view.receiver_restart_at.is_none());
            assert!(!view.receiver_down);
        });
    }

    #[test]
    fn unrelated_peer_disconnects_leave_phone_mesh_and_notification_state_intact() {
        let mut panel = Panel::new(gpui::WindowAppearance::Dark);
        panel.with(|view, _| {
            view.settings.notification_sync = true;
            view.notification_sync = NotificationSync {
                state: "waiting_mesh".to_owned(),
                ..NotificationSync::default()
            };

            view.service.push_event_for_test(ServiceEvent::MeshSynced {
                did: "9160C327".to_owned(),
            });
            assert!(view.poll());
            assert!(view.mesh_synced);
            assert_eq!(view.mesh_peer_did.as_deref(), Some("9160C327"));
            assert_eq!(view.notification_sync.state, "subscribing");
            assert_eq!(view.notification_sync.summary(), "正在向手机申请通知同步…");

            view.service
                .push_event_for_test(ServiceEvent::NotificationSync {
                    state: "active".to_owned(),
                    subscribed_count: 39,
                    message: String::new(),
                });
            assert!(view.poll());
            assert_eq!(view.notification_sync.state, "active");
            assert_eq!(view.notification_sync.subscribed_count, 39);

            // A stale/self peer disconnecting must not mark the real phone's
            // mesh as gone or make notifications look offline.
            view.service
                .push_event_for_test(ServiceEvent::PeerDisconnected {
                    did: "EEB3364B".to_owned(),
                });
            assert!(view.poll());
            assert!(view.mesh_synced);
            assert_eq!(view.mesh_peer_did.as_deref(), Some("9160C327"));
            assert_eq!(view.notification_sync.state, "active");
            assert!(
                view.log
                    .iter()
                    .any(|entry| entry.message == "设备已断开：EEB3364B")
            );

            view.service
                .push_event_for_test(ServiceEvent::PeerDisconnected {
                    did: "9160c327".to_owned(),
                });
            assert!(view.poll());
            assert!(!view.mesh_synced);
            assert!(view.mesh_peer_did.is_none());
        });
    }

    #[test]
    fn periodic_mesh_discovery_skips_synced_and_media_states() {
        let mut panel = Panel::new(gpui::WindowAppearance::Dark);
        panel.with(|view, _| {
            let now = Instant::now();
            view.next_mesh_discovery_at = Some(now);
            assert!(view.mesh_discovery_due(now));

            view.mesh_synced = true;
            assert!(
                !view.mesh_discovery_due(now),
                "sync must stop discovery from probing the live mesh"
            );
            view.mesh_synced = false;

            view.clipboard_connecting = true;
            assert!(
                !view.mesh_discovery_due(now),
                "an in-flight mesh handshake must stop discovery probes"
            );
            view.clipboard_connecting = false;

            view.app_windows_opening = 1;
            assert!(
                !view.mesh_discovery_due(now),
                "a pending media window must stop discovery"
            );
            view.app_windows_opening = 0;

            view.discovering = true;
            assert!(!view.mesh_discovery_due(now));
        });
    }

    #[test]
    fn re_enabling_clipboard_switch_clears_manual_disconnect() {
        let mut panel = Panel::new(gpui::WindowAppearance::Dark);
        panel.with(|view, _| {
            view.settings.clipboard = false;
            view.clipboard_user_disconnected = true;
            view.toggle_clipboard();
            assert!(view.settings.clipboard);
            assert!(
                !view.clipboard_user_disconnected,
                "turning clipboard back on must allow automatic reconnect"
            );
        });
    }

    #[test]
    fn media_open_pauses_mesh_and_last_media_close_schedules_resume() {
        let mut panel = Panel::new(gpui::WindowAppearance::Dark);
        panel.with(|view, _| {
            view.settings.notification_sync = true;
            view.mesh_synced = true;
            view.clipboard_connecting = true;
            view.mesh_peer_did = Some("9160C327".to_owned());
            view.had_media_window = true;
            view.pause_mesh_for_media();
            assert!(!view.mesh_synced);
            assert!(!view.clipboard_connecting);
            assert!(view.mesh_peer_did.is_none());
            assert!(
                view.log
                    .iter()
                    .any(|entry| { entry.message.contains("暂停接收端同步连接") })
            );
        });
        panel.with(|view, cx| {
            // The mirror/camera window is still being created asynchronously:
            // polling during this gap must not auto-reconnect and race the
            // media primary's type-14 registration.
            view.app_windows_opening = 1;
            assert!(!view.reconcile_media_windows(cx));
            assert!(view.had_media_window);
        });
        panel.with(|view, cx| {
            // No mirror/camera/pending app windows remain: closing the last
            // media window must schedule the same automatic Mesh resume that
            // macOS performs after its mirror helper exits.
            view.app_windows_opening = 0;
            assert!(view.reconcile_media_windows(cx));
            assert!(!view.had_media_window);
            assert!(
                view.log
                    .iter()
                    .any(|entry| entry.message.contains("恢复同账号同步连接与通知订阅"))
            );
        });
    }

    #[test]
    fn media_pauses_the_type_computer_receiver_mesh_when_notifications_are_off() {
        let mut panel = Panel::new(gpui::WindowAppearance::Dark);
        panel.with(|view, _| {
            view.settings.notification_sync = false;
            view.settings.clipboard = true;
            view.mesh_synced = true;
            view.mesh_peer_did = Some("9160C327".to_owned());
            view.pause_mesh_for_media();
            assert!(
                !view.mesh_synced,
                "receiver Mesh must stay paused while mirror owns the session"
            );
            assert!(view.media_mesh_paused);
            assert!(view.mesh_peer_did.is_none());
        });
    }

    fn peer(did: &str, name: &str, ip: &str, same_account: bool) -> Peer {
        peer_with_source(
            did,
            name,
            ip,
            same_account,
            mc_core::peers::PeerSource::Discovery,
        )
    }

    fn peer_with_source(
        did: &str,
        name: &str,
        ip: &str,
        same_account: bool,
        source: mc_core::peers::PeerSource,
    ) -> Peer {
        Peer {
            did: did.to_owned(),
            name: name.to_owned(),
            ip: ip.to_owned(),
            port: 288,
            same_account,
            device_type: None,
            source,
        }
    }

    #[test]
    fn peers_and_duplicate_transfer_names_render() {
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        panel.with(|view, _| {
            view.peers = vec![
                peer("28DD5FF0", "Xiaomi 16", "192.168.1.2", true),
                peer("11AA22BB", "Xiaomi 15", "192.168.1.3", false),
            ];
            view.picked = (0..6)
                .map(|n| std::path::PathBuf::from(format!("C:/tmp/photo-{n}.jpg")))
                .collect();
            // The same name twice is the macOS screenshot's exact history.
            view.transfers = vec![
                Transfer {
                    direction: Direction::Inbound,
                    name: "hqline.mp4".to_owned(),
                    size: "254.2 MB".to_owned(),
                    peer: None,
                    path: None,
                },
                Transfer {
                    direction: Direction::Inbound,
                    name: "hqline.mp4".to_owned(),
                    size: "1.1 MB".to_owned(),
                    peer: None,
                    path: None,
                },
                Transfer {
                    direction: Direction::Outbound,
                    name: "a.jpg".to_owned(),
                    size: "3.4 MB".to_owned(),
                    peer: Some("Xiaomi 16".to_owned()),
                    path: Some(std::path::PathBuf::from("C:/tmp/a.jpg")),
                },
            ];
            view.status = Status::Running(60562);
            view.did = "4CFD1EE7".to_owned();
            view.account_hash = "1651".to_owned();
        });
        let first = panel.bounds("peer-28DD5FF0");
        let second = panel.bounds("peer-11AA22BB");
        // Every card offers 投屏 inside its right half (never clicked here:
        // that would open a real session to the phone's address).
        for did in ["28DD5FF0", "11AA22BB"] {
            let link = panel.bounds(Box::leak(format!("mirror-{did}").into_boxed_str()));
            let card = panel.bounds(Box::leak(format!("peer-{did}").into_boxed_str()));
            assert!(
                top(link) >= top(card)
                    && bottom(link) <= bottom(card)
                    && close(height(link), 28.0)
                    && left(link) > left(card) + content_width(&panel) / 2.0
                    && right(link) <= right(card) - 12.0,
                "{link:?} in {card:?}"
            );
        }
        // Same-account devices expose「独立应用」directly in the action row,
        // before 接力, exactly where the other secondary actions live.
        let independent = panel.bounds("independent-28DD5FF0");
        let relay = panel.bounds("relay-28DD5FF0");
        let first_card = panel.bounds("peer-28DD5FF0");
        assert!(
            left(independent) < left(relay)
                && top(independent) >= top(first_card)
                && bottom(independent) <= bottom(first_card)
                && close(height(independent), 28.0),
            "independent app link {independent:?} should sit before relay {relay:?} in {first_card:?}"
        );
        for card in [first, second] {
            assert!(
                close(width(card), content_width(&panel)) && height(card) >= 56.0,
                "{card:?}"
            );
        }
        assert!(
            top(second) > bottom(first),
            "cards stack: {first:?} {second:?}"
        );
        assert_fixed_frame(&mut panel);
        // The radar page no longer renders the send-file card; the transfers
        // page keeps the drop target and staged-file summary.
        assert!(panel.find("send-box").is_none());
        panel.open_tab(Tab::Transfers);
        assert!(panel.find("transfer-drop").is_some());
        assert!(panel.find("transfers-clear-picked").is_some());
        panel.scroll_into_view("transfers-scroll", "transfer-open-2");
        assert!(panel.find("transfer-open-0").is_some());
        assert!(panel.find("transfer-open-1").is_some());
        assert!(panel.find("transfer-open-2").is_some());
    }

    #[test]
    fn independent_app_card_opens_only_the_compact_picker_window() {
        let mut panel = Panel::new(gpui::WindowAppearance::Dark);
        panel.with(|view, _| {
            view.peers = vec![peer("28DD5FF0", "Xiaomi 16", "192.168.1.2", true)];
            view.status = Status::Running(60562);
        });
        assert!(panel.find("mirror-28DD5FF0").is_some());
        // The Xiaomi device card sits below the radar grid.
        panel.scroll_into_view("share-scroll", "independent-28DD5FF0");
        panel.click("independent-28DD5FF0");
        panel.cx.run_until_parked();
        let (mirror_windows, pending, pickers) = panel.read(|view| {
            (
                view.mirror_windows.len(),
                view.pending_app_windows.len(),
                view.app_picker_windows.len(),
            )
        });
        assert_eq!(mirror_windows, 0, "the mirror window must not be opened");
        assert_eq!(
            pending, 0,
            "no app launch happens before the user picks one"
        );
        assert_eq!(pickers, 1, "the compact recent-apps picker is showing");
        panel.with(|view, cx| view.close_app_pickers(cx));
        panel.cx.run_until_parked();
    }

    #[test]
    fn settings_cards_hold_switches_at_their_right_edge() {
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        // Short texts on purpose: a card that only *shrinks to* its content
        // looks full width when the default strings happen to be long enough.
        panel.with(|view, _| {
            view.settings.device_name = "X".to_owned();
            view.settings.inbox_dir = Some("C:\\a".to_owned());
        });
        panel.open_tab(Tab::Settings);

        let card_bounds = |panel: &mut Panel, key: &'static str| {
            let card = panel.bounds(key);
            assert!(
                close(left(card), content_left(panel)) && close(width(card), content_width(panel)),
                "{key} {card:?}"
            );
        };
        let track_right_edge = |panel: &mut Panel, track: &'static str, card_key: &'static str| {
            let card = panel.bounds(card_key);
            let track = panel.bounds(track);
            assert!(
                close(width(track), 40.0) && close(height(track), 20.0),
                "{track:?}"
            );
            assert!(
                // 16px padding inside the card's 1px border.
                close(right(track), right(card) - 17.0),
                "{track:?} in {card:?}"
            );
        };

        // 常规: service control plus startup/window and mirror preferences.
        for key in [
            "card-name",
            "card-xiaomi-service",
            "card-behavior",
            "card-mirror-prefs",
        ] {
            card_bounds(&mut panel, key);
        }
        assert!(panel.find("settings-toggle-service").is_some());
        for track in [
            "launch-at-login-track",
            "autostart-track",
            "windows-hello-unlock-track",
        ] {
            track_right_edge(&mut panel, track, "card-behavior");
        }
        assert!(
            panel.find("hide-panel-on-blur-track").is_none(),
            "the old no-op switch must not be shown"
        );
        let page = panel.bounds(page_selector(Tab::Settings));
        assert!(
            close(bottom(page), ui::PANEL_H - CARD_MARGIN - 1.0),
            "{page:?}"
        );
        assert!(top(panel.bounds("autostart-track")) <= bottom(page));
        panel.click("autostart-track");
        assert!(panel.read(|view| !view.settings.autostart_service));

        // 通知: the sync switch and its state.
        panel.open_tab(Tab::Notifications);
        track_right_edge(&mut panel, "notif-sync-track", "card-notif-sync");
        panel.click("notif-sync-track");
        let (enabled, log_tail) = panel.read(|view| {
            (
                view.settings.notification_sync,
                view.log
                    .iter()
                    .rev()
                    .take(2)
                    .map(|e| e.message.clone())
                    .collect::<Vec<_>>(),
            )
        });
        assert!(
            enabled,
            "clicking the switch must turn sync on; log: {log_tail:?}"
        );
        panel.click("notif-sync-track");
        assert!(panel.read(|view| !view.settings.notification_sync));
        assert!(
            panel.read(|view| view.notification_sync.state == "disabled"),
            "the sync state follows the switch"
        );

        // 协议: LocalSend + account certificate; Xiaomi service moved to 常规.
        panel.open_tab(Tab::Settings);
        panel.click("settings-tab-protocol");
        card_bounds(&mut panel, "card-protocol");
        assert!(
            panel.find("card-xiaomi-service").is_none(),
            "service control belongs to 常规"
        );
        assert!(panel.find("settings-toggle-service").is_none());
        for track in ["localsend-discovery-track", "use-account-track"] {
            track_right_edge(&mut panel, track, "card-protocol");
        }

        // 接收与悬浮岛: position editing replaces the old manual controls.
        panel.click("settings-tab-receive");
        for key in ["card-inbox", "card-receive-policy"] {
            card_bounds(&mut panel, key);
        }
        assert!(panel.find("shelf-placement-edit").is_some());
        assert!(panel.find("shelf-pos-top-left").is_none());
        assert!(panel.find("shelf-offset-inc").is_none());
        assert!(panel.find("drop-shelf-track").is_none());

        // 关于 and 账号.
        panel.click("settings-tab-about");
        for key in ["card-about", "card-licenses"] {
            card_bounds(&mut panel, key);
        }
        panel.open_tab(Tab::Account);
        card_bounds(&mut panel, "card-account");
    }

    #[test]
    fn mirror_volume_accepts_custom_percent_in_settings() {
        let mut panel = Panel::new(gpui::WindowAppearance::Dark);
        panel.open_tab(Tab::Settings);
        panel.scroll(page_selector(Tab::Settings), -100.0);

        // Defaults: 100% local volume and 96 phone pixels per wheel line.
        assert_eq!(
            panel.read(|view| view.settings.mirror_default_volume.to_bits()),
            1.0_f32.to_bits()
        );
        assert_eq!(
            panel.read(|view| view.settings.mirror_wheel_pixels_per_line),
            96
        );
        assert_eq!(
            panel.read(|view| view.mirror_wheel_pixels_per_line.load(Ordering::Relaxed)),
            96
        );
        assert!(panel.find("settings-mirror-wheel-input").is_some());
        assert!(panel.find("save-mirror-wheel").is_some());

        // The volume input and Save button are inside the scrolled viewport.
        let page = panel.bounds(page_selector(Tab::Settings));
        for id in [
            "settings-mirror-wheel-input",
            "save-mirror-wheel",
            "settings-mirror-volume-input",
            "save-mirror-volume",
        ] {
            let bounds = panel.bounds(id);
            assert!(
                top(bounds) >= top(page) && bottom(bounds) <= bottom(page),
                "setting {id} is outside the page: {bounds:?} vs {page:?}"
            );
        }

        // Volumes are typed as a percentage and stored as 0.0..=1.0.
        panel.with(|view, cx| {
            view.mirror_volume_input.update(cx, |input, cx| {
                input.set_text("55", cx);
            });
        });
        panel.click("save-mirror-volume");
        assert_eq!(
            panel.read(|view| view.settings.mirror_default_volume.to_bits()),
            0.55_f32.to_bits()
        );
        assert_eq!(
            panel.read(|view| view.mirror_default_volume.load(Ordering::Relaxed)),
            0.55_f32.to_bits()
        );
        let saved = Settings::load();
        assert_eq!(saved.mirror_default_volume.to_bits(), 0.55_f32.to_bits());
        assert_eq!(saved.settings_revision, crate::settings::SETTINGS_REVISION);

        // Out-of-range numbers clamp to the documented bounds and are shown
        // back in canonical form.
        panel.with(|view, cx| {
            view.mirror_volume_input.update(cx, |input, cx| {
                input.set_text("250%", cx);
            });
        });
        panel.click("save-mirror-volume");
        assert_eq!(
            panel.read(|view| view.settings.mirror_default_volume.to_bits()),
            1.0_f32.to_bits()
        );
        // Non-numeric text is rejected, reverts the field and leaves the
        // active setting untouched.
        panel.with(|view, cx| {
            view.mirror_volume_input.update(cx, |input, cx| {
                input.set_text("loud", cx);
            });
        });
        panel.click("save-mirror-volume");
        assert_eq!(
            panel.read(|view| view.settings.mirror_default_volume.to_bits()),
            1.0_f32.to_bits()
        );
        let volume_text = panel.cx.read(|app| {
            panel
                .view
                .read(app)
                .mirror_volume_input
                .read(app)
                .text()
                .to_owned()
        });
        assert_eq!(volume_text, "100");

        // Restore defaults so the isolated file does not leak into other tests.
        panel.with(|view, cx| {
            view.mirror_volume_input.update(cx, |input, cx| {
                input.set_text("100", cx);
            });
        });
        panel.click("save-mirror-volume");
        assert_eq!(
            Settings::load().mirror_default_volume.to_bits(),
            1.0_f32.to_bits()
        );

        // Real pointer + keyboard input, not just programmatic set_text: the
        // numeric field must focus on click and accept typed digits.
        let volume_input = panel.read(|view| view.mirror_volume_input.clone());
        let point = panel.bounds("settings-mirror-volume-input").center();
        panel.cx.simulate_mouse_move(point, None, Modifiers::none());
        panel.cx.simulate_click(point, Modifiers::none());
        panel.draw();
        panel
            .cx
            .simulate_keystrokes("backspace backspace backspace 5 5");
        assert_eq!(
            panel
                .cx
                .read(|app| volume_input.read(app).text().to_owned()),
            "55",
            "clicking the volume input and typing must edit its text"
        );
        panel.click("save-mirror-volume");
        assert_eq!(
            panel.read(|view| view.settings.mirror_default_volume.to_bits()),
            0.55_f32.to_bits()
        );
        panel.with(|view, cx| {
            view.mirror_volume_input.update(cx, |input, cx| {
                input.set_text("100", cx);
            });
        });
        panel.click("save-mirror-volume");
        assert_fixed_frame(&mut panel);
    }

    #[test]
    fn login_page_centres_the_qr_code() {
        let mut panel = Panel::new(gpui::WindowAppearance::Dark);
        let matrix =
            QrMatrix::encode("https://account.xiaomi.com/longPolling/login?qr=abc").expect("qr");
        let modules = matrix.width as f32;
        panel.with(|view, _| {
            view.login = LoginView::Waiting {
                matrix,
                tips: "打开手机小米账号扫一扫".to_owned(),
            };
        });
        assert!(
            panel.find("login-root").is_some(),
            "the login page is showing"
        );
        let qr = panel.bounds("qr-card");
        assert!(
            // 8px padding and a 1px border on each side of the 4px modules.
            close(width(qr), modules * 4.0 + 18.0) && close(height(qr), modules * 4.0 + 18.0),
            "{qr:?}"
        );
        assert!(close(left(qr), (ui::PANEL_W - width(qr)) / 2.0), "{qr:?}");
        let cancel = panel.bounds("cancel-login");
        assert!(
            bottom(cancel) <= ui::PANEL_H + 0.6 && close(height(cancel), 32.0),
            "{cancel:?}"
        );
        panel.click("cancel-login");
        assert!(panel.read(|view| matches!(view.login, LoginView::Idle)));
        assert_fixed_frame(&mut panel);
    }

    #[test]
    fn update_card_shows_status_and_download_link() {
        let mut panel = Panel::new(gpui::WindowAppearance::Dark);
        panel.with(|view, _| {
            view.update_state = UpdateState::Available {
                version: "v9.9.9".to_owned(),
                url: "https://github.com/ShiShaojie1003/MILocalConnect/releases/tag/v9.9.9"
                    .to_owned(),
            };
        });
        panel.open_tab(Tab::Settings);
        panel.click("settings-tab-about");
        panel.scroll(page_selector(Tab::Settings), -100.0);
        let page = panel.bounds(page_selector(Tab::Settings));
        let card = panel.bounds("card-about");
        let check = panel.bounds("check-updates");
        let link = panel.bounds("open-update");
        assert!(top(check) >= top(card) && bottom(check) <= bottom(card));
        assert!(top(link) >= top(card) && bottom(link) <= bottom(card));
        assert!(
            top(check) >= top(page) && bottom(link) <= bottom(page),
            "update controls should scroll into the page: check={check:?} link={link:?} page={page:?}"
        );

        panel.with(|view, _| view.update_state = UpdateState::UpToDate("v0.2.0".to_owned()));
        assert!(panel.find("check-updates").is_some());
        assert!(
            panel.find("open-update").is_none(),
            "the download link is only shown when an update is available"
        );
        assert_fixed_frame(&mut panel);
    }

    #[test]
    fn every_page_renders_in_both_themes() {
        for appearance in [gpui::WindowAppearance::Light, gpui::WindowAppearance::Dark] {
            let mut panel = Panel::new(appearance);
            for tab in [
                Tab::Share,
                Tab::Clipboard,
                Tab::Account,
                Tab::Settings,
                Tab::Overview,
                Tab::Transfers,
                Tab::Notifications,
                Tab::Desktop,
                Tab::Camera,
            ] {
                panel.open_tab(tab);
                assert_fixed_frame(&mut panel);
            }
            panel.with(|view, _| {
                view.banner = Some(Banner::error("发送到 Xiaomi 16 失败：连接超时"));
                view.notification_sync = NotificationSync {
                    state: "active".to_owned(),
                    subscribed_count: 12,
                    message: String::new(),
                };
            });
            assert!(panel.find("info-bar").is_some());
            panel.open_tab(Tab::Share);
            panel.with(|view, _| view.discovering = true);
            assert_fixed_frame(&mut panel);
        }
    }

    fn local_send_peer() -> crate::localsend::Peer {
        crate::localsend::Peer {
            device: mc_localsend::protocol::RemoteDevice {
                info: mc_localsend::DeviceInfo {
                    alias: "Galaxy S24".to_owned(),
                    version: "2.2".to_owned(),
                    device_model: Some("SM-S921".to_owned()),
                    device_type: "mobile".to_owned(),
                    fingerprint: "A1B2C3D4E5F6".to_owned(),
                    port: mc_localsend::protocol::DEFAULT_PORT,
                    protocol: "https".to_owned(),
                    download: false,
                },
                ip: "192.168.1.50".to_owned(),
                port: mc_localsend::protocol::DEFAULT_PORT,
                protocol: "https".to_owned(),
            },
            seen_at: Instant::now(),
            last_error: None,
        }
    }

    fn local_send_session(session_id: &str) -> mc_localsend::server::SessionSnapshot {
        mc_localsend::server::SessionSnapshot {
            session_id: session_id.to_owned(),
            state: "done".to_owned(),
            sender: mc_localsend::server::SenderSnapshot {
                alias: "Galaxy S24".to_owned(),
                version: "2.2".to_owned(),
                device_model: Some("SM-S921".to_owned()),
                device_type: "mobile".to_owned(),
                fingerprint: "A1B2C3D4E5F6".to_owned(),
                port: mc_localsend::protocol::DEFAULT_PORT,
                protocol: "https".to_owned(),
                download: false,
                ip: "192.168.1.50".to_owned(),
            },
            files: vec![mc_localsend::server::FileSnapshot {
                id: "f-1".to_owned(),
                file_name: "photo.jpg".to_owned(),
                size: 2048,
                file_type: "image/jpeg".to_owned(),
                state: "done".to_owned(),
                received: 2048,
                saved_path: Some("C:/tmp/photo.jpg".to_owned()),
                saved_name: Some("photo.jpg".to_owned()),
                error: None,
            }],
            total_size: 2048,
            received_bytes: 2048,
            created_at: 0,
        }
    }

    fn local_send_completed() -> mc_localsend::sender::SendSnapshot {
        mc_localsend::sender::SendSnapshot {
            phase: "completed".to_owned(),
            files: Vec::new(),
            total_bytes: 2048,
            sent_bytes: 2048,
            error: None,
            note: None,
            pin_retry: false,
        }
    }

    #[test]
    fn localsend_file_notifications_follow_preferences_and_keep_history() {
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        panel.with(|view, cx| {
            view.settings.localsend_auto_finish = true;
            view.handle_localsend_event(LocalSendEvent::ReceiveDone(local_send_session("s-1")));
            assert!(view.banner.is_none(), "Fluent toast replaces the in-panel banner");
            let toast = view
                .notification_toast_record()
                .expect("custom receive notification");
            assert_eq!(toast.category, NotificationCategory::FileReceive);
            assert_eq!(toast.title, "已接收文件");
            assert!(matches!(
                toast.action,
                Some(NotificationAction::RevealFiles { .. })
            ));
            assert!(
                view.notification_history
                    .items()
                    .iter()
                    .any(|item| item.id == "localsend-received-s-1"),
                "receive completion is recorded in notification history"
            );
            assert!(
                view.notification_toast.is_some(),
                "localsend_auto_finish must not clear the receive toast"
            );
            view.dismiss_notification_toast(cx);

            view.handle_localsend_event(LocalSendEvent::SendFinished {
                task_id: "ls-1".to_owned(),
                snapshot: local_send_completed(),
                local_paths: vec![std::path::PathBuf::from("C:/tmp/photo.jpg")],
            });
            let sent = view
                .notification_toast_record()
                .expect("custom send notification");
            assert_eq!(sent.category, NotificationCategory::FileSend);
            assert_eq!(sent.title, "发送完成");
            assert!(
                view.notification_history
                    .items()
                    .iter()
                    .any(|item| item.id == "localsend-sent-ls-1")
            );
            assert!(view.banner.is_none());
            view.dismiss_notification_toast(cx);

            // Off mode records history only, never opens a toast.
            view.settings.notification_prefs.style = NotificationStyle::Off;
            view.handle_localsend_event(LocalSendEvent::ReceiveDone(local_send_session("s-2")));
            assert!(view.notification_toast.is_none());
            assert!(view.banner.is_none());
            assert!(
                view.notification_history
                    .items()
                    .iter()
                    .any(|item| item.id == "localsend-received-s-2")
            );
        });
    }

    #[test]
    fn xiaomi_receive_notifications_coalesce_bursts_and_update_in_place() {
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        panel.with(|view, _| {
            view.clock_origin = Instant::now() - Duration::from_secs(10);
            for (name, bytes) in [("a.jpg", 1024_u64), ("b.jpg", 2048_u64)] {
                view.service.push_event_for_test(ServiceEvent::FileReceived {
                    path: std::path::PathBuf::from(format!("C:/tmp/{name}")),
                    name: name.to_owned(),
                    bytes,
                });
            }
            assert!(view.poll());
            assert!(view.receive_notification_batch.has_pending());
            assert!(
                view.notification_history.items().is_empty(),
                "files wait for the quiet window before surfacing"
            );

            view.clock_origin = Instant::now() - Duration::from_millis(11500);
            assert!(view.poll());
            let records: Vec<_> = view
                .notification_history
                .items()
                .iter()
                .filter(|item| item.category == NotificationCategory::FileReceive)
                .collect();
            assert_eq!(records.len(), 1);
            assert_eq!(records[0].id, "mcl-rx-1");
            assert!(records[0].title.contains('2'), "{}", records[0].title);
            assert_eq!(
                view.notification_toast_record().map(|record| record.id),
                Some("mcl-rx-1".to_owned())
            );

            // A later file inside the merge window replaces the same record.
            view.clock_origin = Instant::now() - Duration::from_secs(14);
            view.service.push_event_for_test(ServiceEvent::FileReceived {
                path: std::path::PathBuf::from("C:/tmp/c.jpg"),
                name: "c.jpg".to_owned(),
                bytes: 3072,
            });
            assert!(view.poll());
            view.clock_origin = Instant::now() - Duration::from_millis(15500);
            assert!(view.poll());
            let records: Vec<_> = view
                .notification_history
                .items()
                .iter()
                .filter(|item| item.category == NotificationCategory::FileReceive)
                .collect();
            assert_eq!(records.len(), 1, "batch updates replace in place");
            assert_eq!(records[0].id, "mcl-rx-1");
            assert!(records[0].title.contains('3'), "{}", records[0].title);
            assert_eq!(
                view.notification_toast_record().map(|record| record.title),
                Some(records[0].title.clone())
            );
        });
    }

    #[test]
    fn radar_shows_discovered_localsend_devices_and_filters_by_protocol() {
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        let peer = local_send_peer();
        let peer_id = peer.id();
        panel.with(|view, _| {
            view.localsend.peers.push(peer);
            view.radar_selected = Some(peer_id);
        });
        assert!(panel.find("radar-panel").is_some());
        assert!(panel.find("radar-node-0").is_some());
        assert!(panel.find("radar-row-0").is_some());
        assert!(panel.find("localsend-row-0").is_some());
        assert!(panel.find("localsend-send-0").is_some());
        assert!(
            panel.find("localsend-selected").is_some(),
            "selecting a LocalSend device exposes the send action"
        );
        assert!(panel.find("localsend-send-selected").is_some());
        assert_fixed_frame(&mut panel);
        drop(panel);

        // Filtering to Xiaomi devices hides the LocalSend list and leaves the
        // radar empty until a Xiaomi peer shows up.
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        panel.with(|view, _| view.localsend.peers.push(local_send_peer()));
        panel.click("radar-filter-xiaomi");
        assert!(panel.find("radar-empty").is_some());
        assert!(panel.find("empty-peers").is_some());
        assert_eq!(panel.read(|view| view.radar_filter), RadarFilter::Xiaomi);
        panel.click("radar-filter-localsend");
        assert_eq!(panel.read(|view| view.radar_filter), RadarFilter::LocalSend);
        assert!(panel.find("localsend-row-0").is_some());
        assert!(panel.find("empty-peers").is_none());
    }

    #[test]
    fn external_drop_on_radar_node_sends_to_that_device() {
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        panel.with(|view, _| {
            view.peers = vec![peer("28DD5FF0", "Xiaomi 16", "192.168.1.2", true)];
            view.localsend.peers.push(local_send_peer());
        });
        panel.open_tab(Tab::Share);
        let dir = std::env::temp_dir()
            .join("mcl-headless-tests")
            .join("radar-drop");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("radar-drop.txt");
        std::fs::write(&file, b"hello").unwrap();
        let drop_paths = gpui::ExternalPaths(vec![file.clone()].into());

        // Xiaomi node (first): dropping a file starts a direct send to it.
        let node = panel.bounds("radar-node-0").center();
        panel.cx.simulate_event(gpui::FileDropEvent::Entered {
            position: node,
            paths: drop_paths.clone(),
        });
        panel
            .cx
            .simulate_event(gpui::FileDropEvent::Pending { position: node });
        panel
            .cx
            .simulate_event(gpui::FileDropEvent::Submit { position: node });
        panel.draw();
        let pending = panel.read(|view| view.pending_send_name.clone());
        assert_eq!(pending, "radar-drop.txt");
        let banner = panel.read(|view| view.banner.as_ref().map(|b| b.message.clone()));
        assert!(
            banner
                .as_deref()
                .is_some_and(|message| message.contains("Xiaomi 16") && message.contains('1')),
            "{banner:?}"
        );

        // LocalSend node (second): the drop reaches the LocalSend path and
        // reports the protocol as not running instead of ignoring the drop.
        panel.with(|view, _| view.banner = None);
        panel.scroll_into_view("share-scroll", "radar-node-1");
        let node = panel.bounds("radar-node-1").center();
        panel.cx.simulate_event(gpui::FileDropEvent::Entered {
            position: node,
            paths: drop_paths,
        });
        panel
            .cx
            .simulate_event(gpui::FileDropEvent::Pending { position: node });
        panel
            .cx
            .simulate_event(gpui::FileDropEvent::Submit { position: node });
        panel.draw();
        let banner = panel.read(|view| view.banner.as_ref().map(|b| b.message.clone()));
        assert!(
            banner
                .as_deref()
                .is_some_and(|message| message.contains("LocalSend 协议未启用")),
            "{banner:?}"
        );

        // Dropping on a node whose device vanished warns instead of sending.
        panel.with(|view, cx| {
            view.banner = None;
            view.radar_drop_peer("mi:gone", std::slice::from_ref(&file), cx);
            let last = view.log.last().map(|entry| entry.message.clone());
            assert!(
                last.as_deref()
                    .is_some_and(|message| message.contains("目标设备已离线")),
                "{last:?}"
            );
        });
    }

    #[test]
    fn tray_file_pick_sends_directly_and_cancel_clears_the_target() {
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        let dir = std::env::temp_dir()
            .join("mcl-headless-tests")
            .join("tray-target");
        std::fs::create_dir_all(&dir).unwrap();
        let picked_file = dir.join("tray-send.txt");
        std::fs::write(&picked_file, b"hello").unwrap();
        let already_staged = dir.join("staged.txt");
        let local = local_send_peer();
        let local_id = local.id();
        panel.with(|view, _| {
            view.peers = vec![peer("28DD5FF0", "Xiaomi 16", "192.168.1.2", true)];
            view.localsend.peers.push(local);
            view.picked = vec![already_staged.clone()];
            view.pending_tray_target = Some("mi:28DD5FF0".into());
        });

        // Accepting sends straight to the device picked on the tray radar and
        // leaves whatever the main window had already staged untouched.
        panel.with(|view, _| {
            assert!(view.accept_picked_files(vec![picked_file.clone()]));
            assert_eq!(view.pending_send_name, "tray-send.txt");
            assert_eq!(view.picked, vec![already_staged]);
            assert!(view.pending_tray_target.is_none());
            let banner = view.banner.as_ref().map(|b| b.message.clone());
            assert!(
                banner
                    .as_deref()
                    .is_some_and(|m| m.contains("Xiaomi 16") && m.contains('1')),
                "{banner:?}"
            );
        });

        // Cancelling must forget the tray target; the next, normally staged
        // selection may not be sent to the old device.
        panel.with(|view, _| {
            view.banner = None;
            view.pending_send_name.clear();
            view.pending_tray_target = Some("mi:28DD5FF0".into());
        });
        panel.with(|view, _| {
            assert!(!view.accept_picked_files(Vec::new()));
            assert!(view.pending_tray_target.is_none());
            assert!(view.accept_picked_files(vec![picked_file.clone()]));
            assert_eq!(view.picked, vec![picked_file.clone()]);
            assert!(view.pending_send_name.is_empty());
            assert!(view.banner.is_none());
        });

        // A LocalSend peer keeps its pinned target on the same code path.
        panel.with(|view, _| {
            view.picked.clear();
            view.pending_tray_target = Some(local_id);
            assert!(view.accept_picked_files(vec![picked_file.clone()]));
            let banner = view.banner.as_ref().map(|b| b.message.clone());
            assert!(
                banner
                    .as_deref()
                    .is_some_and(|m| m.contains("LocalSend 协议未启用")),
                "{banner:?}"
            );
            assert!(view.picked.is_empty());
        });

        // A stale device id is rejected before any picker could open.
        panel.with(|view, cx| {
            view.banner = None;
            view.pending_tray_target = None;
            view.tray_send_files_to("mi:gone".into(), cx);
            assert!(view.pending_tray_target.is_none());
            let banner = view.banner.as_ref().map(|b| b.message.clone());
            assert!(
                banner
                    .as_deref()
                    .is_some_and(|m| m.contains("目标设备已离线")),
                "{banner:?}"
            );
        });
    }

    #[test]
    fn every_refresh_entry_broadcasts_both_protocols() {
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        let hint = "请先启动小米接收服务或 LocalSend 协议";
        // Radar page refresh uses the combined broadcast helper.
        panel.open_tab(Tab::Share);
        panel.click("radar-refresh");
        let banner = panel.read(|view| view.banner.as_ref().map(|b| b.message.clone()));
        assert!(
            banner.as_deref().is_some_and(|m| m.contains(hint)),
            "{banner:?}"
        );

        // Settings → Diagnostics has one combined refresh button.
        panel.with(|view, _| view.banner = None);
        panel.open_tab(Tab::Settings);
        panel.click(settings_tab_selector(SettingsSection::Diagnostics));
        assert!(panel.find("settings-localsend-refresh").is_none());
        panel.click("settings-xiaomi-refresh");
        let banner = panel.read(|view| view.banner.as_ref().map(|b| b.message.clone()));
        assert!(
            banner.as_deref().is_some_and(|m| m.contains(hint)),
            "{banner:?}"
        );

        // The tray flyout refresh calls the same helper.
        panel.with(|view, cx| {
            view.banner = None;
            view.tray_refresh(cx);
            assert!(
                view.banner
                    .as_ref()
                    .is_some_and(|b| b.message.contains(hint))
            );
        });
    }

    #[test]
    fn transfers_page_lists_localsend_tasks_and_incoming_requests() {
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        let peer = local_send_peer();
        let target_id = peer.id();
        let target = mc_localsend::sender::SendTarget::from_device(&peer.device);
        panel.with(|view, _| {
            view.localsend.tasks.push(crate::localsend::Task {
                id: "ls-1".to_owned(),
                target_id,
                target_name: "Galaxy S24".to_owned(),
                target,
                paths: Vec::new(),
                snapshot: mc_localsend::sender::SendSnapshot {
                    phase: "transferring".to_owned(),
                    files: Vec::new(),
                    total_bytes: 4096,
                    sent_bytes: 2048,
                    error: None,
                    note: None,
                    pin_retry: false,
                },
                finished: false,
            });
            view.localsend
                .sessions
                .push(mc_localsend::server::SessionSnapshot {
                    session_id: "s-1".to_owned(),
                    state: "pending".to_owned(),
                    sender: mc_localsend::server::SenderSnapshot {
                        alias: "Galaxy S24".to_owned(),
                        version: "2.2".to_owned(),
                        device_model: None,
                        device_type: "mobile".to_owned(),
                        fingerprint: "A1B2C3D4E5F6".to_owned(),
                        port: mc_localsend::protocol::DEFAULT_PORT,
                        protocol: "https".to_owned(),
                        download: false,
                        ip: "192.168.1.50".to_owned(),
                    },
                    files: vec![mc_localsend::server::FileSnapshot {
                        id: "f-1".to_owned(),
                        file_name: "photo.jpg".to_owned(),
                        size: 2048,
                        file_type: "image/jpeg".to_owned(),
                        state: "pending".to_owned(),
                        received: 0,
                        saved_path: None,
                        saved_name: None,
                        error: None,
                    }],
                    total_size: 2048,
                    received_bytes: 0,
                    created_at: 1,
                });
        });
        panel.open_tab(Tab::Transfers);
        // LocalSend is not running in the test harness, so the off notice is
        // shown, but queued tasks and incoming requests still render.
        assert!(panel.find("card-localsend-off").is_some());
        let task = panel.bounds("card-task");
        assert!(
            close(left(task), content_left(&panel)) && close(width(task), content_width(&panel))
        );
        assert!(panel.find("localsend-cancel-0").is_some());
        assert!(panel.find("card-session").is_some());
        assert!(panel.find("localsend-accept-0").is_some());
        assert!(panel.find("localsend-decline-0").is_some());
        assert!(panel.find("progress-bar").is_some());
        assert_fixed_frame(&mut panel);
    }

    #[test]
    fn tray_snapshot_mirrors_main_radar_offline_and_castable_state() {
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        let mut stale = local_send_peer();
        stale.device.info.alias = "Old Phone".to_owned();
        stale.device.ip = "192.168.1.51".to_owned();
        stale.device.info.fingerprint = "DEADBEEF0001".to_owned();
        stale.seen_at = Instant::now() - crate::localsend::PEER_STALE_AFTER
            - Duration::from_secs(5);
        let stale_id = stale.id();
        let mut computer = peer("COMP0001", "Windows PC", "192.168.1.4", true);
        computer.device_type = Some(14);
        panel.with(|view, _| {
            view.peers = vec![
                peer("PHONE001", "Xiaomi 16", "192.168.1.2", true),
                computer,
            ];
            view.localsend.peers.push(local_send_peer());
            view.localsend.peers.push(stale);
            for did in ["PHONE001", "COMP0001"] {
                view.service
                    .push_event_for_test(ServiceEvent::PeerConnected {
                        did: did.to_owned(),
                        same_account: true,
                        addr: "192.168.1.2:60565".to_owned(),
                        device_type: Some(13),
                    });
            }
            assert!(view.poll());
            let snapshot = view.tray_snapshot();
            let main_ids: Vec<String> = view
                .all_radar_peers()
                .iter()
                .map(RadarPeer::id)
                .collect();
            let tray_ids: Vec<String> = snapshot
                .devices
                .iter()
                .map(|device| device.id.clone())
                .collect();
            assert_eq!(tray_ids, main_ids);
            let stale_device = snapshot
                .devices
                .iter()
                .find(|device| device.id == stale_id)
                .expect("stale LocalSend peer remains in the snapshot");
            assert!(stale_device.offline);
            let phone = snapshot
                .connected
                .iter()
                .find(|device| device.id == "mi:PHONE001")
                .expect("connected phone row");
            assert!(phone.castable);
            let pc = snapshot
                .connected
                .iter()
                .find(|device| device.id == "mi:COMP0001")
                .expect("connected computer row");
            assert!(!pc.castable, "computers show the connected pill, not cast");
        });
        panel.with(|view, cx| {
            view.tray_send_files_to(stale_id.clone(), cx);
            assert!(view.pending_tray_target.is_none());
            assert!(
                view.refresh_feedback
                    .as_deref()
                    .is_some_and(|message| message.contains("离线"))
            );
        });
    }

    #[test]
    fn tray_connected_section_tracks_live_peers_and_never_localsend() {
        let mut panel = Panel::new(gpui::WindowAppearance::Dark);
        panel.with(|view, _| {
            view.peers = vec![
                peer("28DD5FF0", "Xiaomi 16", "192.168.1.2", true),
                peer("AA11BB22", "Xiaomi Pad", "192.168.1.3", false),
            ];
            view.localsend.peers.push(local_send_peer());
            let before = view.tray_snapshot();
            assert_eq!(before.devices.len(), 3);
            assert!(
                before.connected.is_empty(),
                "discovery alone is not a live link"
            );

            view.service
                .push_event_for_test(ServiceEvent::PeerConnected {
                    did: "28DD5FF0".to_owned(),
                    same_account: true,
                    addr: "192.168.1.2:60565".to_owned(),
                    device_type: Some(14),
                });
            view.service
                .push_event_for_test(ServiceEvent::PeerConnected {
                    did: "28dd5ff0".to_owned(),
                    same_account: true,
                    addr: "192.168.1.2:60565".to_owned(),
                    device_type: Some(14),
                });
            view.service
                .push_event_for_test(ServiceEvent::PeerConnected {
                    did: "AA11BB22".to_owned(),
                    same_account: false,
                    addr: "192.168.1.3:60565".to_owned(),
                    device_type: Some(14),
                });
            assert!(view.poll());
            let live = view.tray_snapshot();
            assert_eq!(live.connected.len(), 2);
            assert!(live.connected.iter().all(|device| device.xiaomi));
            assert!(
                live.connected
                    .iter()
                    .all(|device| !device.id.starts_with("ls:"))
            );
            assert_eq!(
                view.connected_peers.len(),
                2,
                "duplicate events must not duplicate rows"
            );

            view.service
                .push_event_for_test(ServiceEvent::PeerDisconnected {
                    did: "28DD5FF0".to_owned(),
                });
            assert!(view.poll());
            let after = view.tray_snapshot();
            assert_eq!(after.connected.len(), 1);
            assert_eq!(after.connected[0].id, "mi:AA11BB22");
            assert_eq!(
                after.devices.len(),
                3,
                "radar still lists every visible device"
            );
        });
    }

    #[test]
    fn shelf_localsend_progress_and_outcomes_correlate_with_the_shelf_task() {
        let mut panel = Panel::new(gpui::WindowAppearance::Dark);
        panel.with(|view, cx| {
            view.shelf_files = vec![std::path::PathBuf::from("C:/tmp/a.jpg")];
            view.shelf_local_task = Some("ls-9".to_owned());
            assert!(!view.shelf_local_progress("other", 1, 2));
            assert_eq!(view.shelf_progress(), None);
            assert_eq!(view.shelf_phase(), crate::drop_shelf::ShelfPhase::Sending);
            assert!(view.shelf_local_progress("ls-9", 2048, 4096));
            assert_eq!(view.shelf_progress(), Some((2048, 4096)));

            assert!(!view.shelf_local_finished("other", "completed", None, "Galaxy S24"));
            assert_eq!(view.shelf_phase(), crate::drop_shelf::ShelfPhase::Sending);
            assert!(view.shelf_local_finished("ls-9", "completed", None, "Galaxy S24"));
            assert_eq!(
                view.shelf_outcome(),
                Some(crate::drop_shelf::ShelfOutcome::Done {
                    summary: "已发送到 Galaxy S24".to_owned(),
                    open_file: None,
                    sent: true,
                })
            );
            assert!(view.shelf_hide_at.is_some());
            assert_eq!(view.shelf_phase(), crate::drop_shelf::ShelfPhase::Done);
            assert_eq!(view.shelf_progress(), None);

            view.reset_shelf_state(cx);
            view.shelf_local_task = Some("ls-10".to_owned());
            assert!(view.shelf_local_finished("ls-10", "failed", Some("连接重置"), "Galaxy S24"));
            assert_eq!(
                view.shelf_outcome(),
                Some(crate::drop_shelf::ShelfOutcome::Failed(
                    "连接重置".to_owned()
                ))
            );
            assert!(view.shelf_hide_at.is_none());
            assert_eq!(view.shelf_phase(), crate::drop_shelf::ShelfPhase::Failed);

            view.reset_shelf_state(cx);
            view.shelf_local_task = Some("ls-11".to_owned());
            assert!(view.shelf_local_finished("ls-11", "cancelled", None, "Galaxy S24"));
            assert!(view.shelf_outcome().is_none());
            assert!(!view.shelf_sending());
            assert!(view.shelf_files.is_empty());
            assert_eq!(view.shelf_phase(), crate::drop_shelf::ShelfPhase::Idle);
        });
    }

    #[test]
    fn shelf_completion_pauses_hide_while_hovered_and_restarts_five_seconds() {
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        panel.with(|view, cx| {
            view.shelf_local_task = Some("ls-hover-1".to_owned());
            assert!(view.shelf_local_finished("ls-hover-1", "completed", None, "Galaxy S24"));
            let remaining = view
                .shelf_hide_at
                .expect("completion schedules auto-hide")
                .saturating_duration_since(Instant::now());
            assert!(
                remaining > Duration::from_millis(4800) && remaining <= Duration::from_secs(5),
                "completion auto-hide should be five seconds, got {remaining:?}"
            );

            view.set_shelf_hovered(true, cx);
            assert!(view.shelf_hide_at.is_none(), "hover pauses the countdown");
            view.set_shelf_hovered(false, cx);
            let remaining = view
                .shelf_hide_at
                .expect("leaving hover restarts the countdown")
                .saturating_duration_since(Instant::now());
            assert!(
                remaining > Duration::from_millis(4800) && remaining <= Duration::from_secs(5),
                "leaving hover should wait five seconds, got {remaining:?}"
            );

            view.set_shelf_hovered(true, cx);
            view.shelf_local_task = Some("ls-hover-2".to_owned());
            assert!(view.shelf_local_finished("ls-hover-2", "completed", None, "Galaxy S24"));
            assert!(
                view.shelf_hide_at.is_none(),
                "completion while hovered must not schedule a hidden timer"
            );
            view.set_shelf_hovered(false, cx);
            assert!(view.shelf_hide_at.is_some());
        });
    }

    #[test]
    fn notifications_page_starts_with_sync_and_omits_local_center() {
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        panel.with(|view, _| {
            view.settings.notification_prefs.style = NotificationStyle::Off;
            view.record_local_notification(NotificationRecord {
                id: "test-local-record".to_owned(),
                category: NotificationCategory::System,
                title: "测试通知".to_owned(),
                subtitle: None,
                body: "不应显示在本机通知列表".to_owned(),
                time_label: "12:00".to_owned(),
                success: true,
                unread: true,
                action: None,
                approval: None,
            });
        });
        panel.open_tab(Tab::Notifications);
        assert!(panel.find("card-notif-sync").is_some());
        assert!(
            panel.find("notifications-mark-read").is_none(),
            "local notification center controls are removed"
        );
        assert!(panel.find("card-notif-apps").is_some());
    }

    #[test]
    fn favorite_remove_button_deletes_the_saved_device() {
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        panel.with(|view, _| {
            view.settings.favorites.push(crate::settings::FavoriteDevice {
                id: "AA11BB22".to_owned(),
                protocol: "xiaomi".to_owned(),
                alias: "Xiaomi 16".to_owned(),
                ip: "192.168.1.9".to_owned(),
                port: 60565,
                added_ms: 1,
            });
        });
        panel.open_tab(Tab::Share);
        assert!(panel.find("favorite-star-0").is_some());
        assert!(panel.find("favorite-remove-0").is_some());
        panel.click("favorite-remove-0");
        assert!(panel.read(|view| view.settings.favorites.is_empty()));
    }

    #[test]
    fn shelf_receive_completion_offers_single_file_default_open() {
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        let mut single = local_send_session("s-recv-1");
        single.files[0].saved_path = Some("C:/tmp/photo.jpg".to_owned());
        let mut multiple = single.clone();
        multiple.session_id = "s-recv-2".to_owned();
        multiple
            .files
            .push(single.files[0].clone());
        panel.with(|view, _| {
            view.shelf_visible = true;
            view.finish_localsend_receive_island(&single);
            match view.shelf_outcome() {
                Some(crate::drop_shelf::ShelfOutcome::Done { open_file, .. }) => {
                    assert_eq!(
                        open_file,
                        Some(std::path::PathBuf::from("C:/tmp/photo.jpg"))
                    );
                }
                other => panic!("expected Done outcome, got {other:?}"),
            }
            view.finish_localsend_receive_island(&multiple);
            match view.shelf_outcome() {
                Some(crate::drop_shelf::ShelfOutcome::Done { open_file, .. }) => {
                    assert!(open_file.is_none(), "multi-file receive keeps folder action");
                }
                other => panic!("expected Done outcome, got {other:?}"),
            }
        });
    }

    #[test]
    fn shelf_toggle_pause_tracks_active_xiaomi_send() {
        let mut panel = Panel::new(gpui::WindowAppearance::Light);
        panel.with(|view, cx| {
            view.shelf_task = Some(42);
            view.shelf_paused = false;
            view.shelf_toggle_pause(cx);
            assert!(view.shelf_paused);
            view.shelf_toggle_pause(cx);
            assert!(!view.shelf_paused);
        });
    }

    #[test]
    fn xiaomi_receive_surfaces_the_shelf_and_aggregates_a_burst() {
        let mut panel = Panel::new(gpui::WindowAppearance::Dark);
        panel.with(|view, cx| {
            view.service.push_event_for_test(ServiceEvent::FileReceived {
                path: std::path::PathBuf::from("C:/tmp/received-a.jpg"),
                name: "received-a.jpg".to_owned(),
                bytes: 1024,
            });
            assert!(view.poll());
            assert!(view.shelf_xiaomi_receive_pending);
            assert_eq!(view.shelf_phase(), crate::drop_shelf::ShelfPhase::Done);
            match view.shelf_outcome() {
                Some(crate::drop_shelf::ShelfOutcome::Done {
                    summary,
                    open_file,
                    sent,
                }) => {
                    assert!(summary.contains("received-a.jpg"));
                    assert_eq!(
                        open_file,
                        Some(std::path::PathBuf::from("C:/tmp/received-a.jpg"))
                    );
                    assert!(!sent, "a received file is not an outbound send");
                }
                other => panic!("expected receive Done outcome, got {other:?}"),
            }
            assert!(view.tick_shelf(cx));
            assert!(view.shelf_visible);
            assert!(!view.shelf_xiaomi_receive_pending);

            view.service.push_event_for_test(ServiceEvent::FileReceived {
                path: std::path::PathBuf::from("C:/tmp/received-b.jpg"),
                name: "received-b.jpg".to_owned(),
                bytes: 2048,
            });
            assert!(view.poll());
            match view.shelf_outcome() {
                Some(crate::drop_shelf::ShelfOutcome::Done {
                    summary,
                    open_file,
                    sent,
                }) => {
                    assert!(summary.contains("2 个文件"));
                    assert!(open_file.is_none(), "multi-file receive keeps folder action");
                    assert!(!sent);
                }
                other => panic!("expected aggregated receive outcome, got {other:?}"),
            }
        });
    }

    #[test]
    fn shelf_drop_paths_stage_real_files_and_reject_missing_ones() {
        let mut panel = Panel::new(gpui::WindowAppearance::Dark);
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let path =
            std::env::temp_dir().join(format!("mcl-shelf-drop-{}-{stamp}.txt", std::process::id()));
        std::fs::write(&path, b"shelf drop test").expect("write temp file");
        panel.with(|view, cx| {
            view.shelf_receive_drop_paths(vec![path.clone()], cx);
            assert_eq!(view.shelf_files_len(), 1);
            assert_eq!(view.shelf_phase(), crate::drop_shelf::ShelfPhase::Staged);
            assert!(view.shelf_visible);

            view.shelf_receive_drop_paths(
                vec![std::path::PathBuf::from("C:/tmp/does-not-exist-mcl.bin")],
                cx,
            );
            assert_eq!(
                view.shelf_files_len(),
                1,
                "a rejected drop must not replace staged files"
            );
            assert!(
                view.shelf_message()
                    .is_some_and(|message| message.contains("未找到可发送的常规文件")),
                "rejected drop explains itself"
            );

            view.shelf_toggle_choose(cx);
            assert!(view.shelf_expanded());
            view.shelf_toggle_choose(cx);
            assert!(view.shelf_expanded(), "choose stays an expand action");
            view.shelf_collapse(cx);
            assert_eq!(view.shelf_files_len(), 0);
            assert_eq!(view.shelf_phase(), crate::drop_shelf::ShelfPhase::Idle);
        });
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn shelf_hot_zone_wakes_the_capsule_and_stages_dropped_files() {
        struct ResetHot;
        impl Drop for ResetHot {
            fn drop(&mut self) {
                crate::drag_hotzone::clear_for_test();
            }
        }
        let _reset = ResetHot;
        let mut panel = Panel::new(gpui::WindowAppearance::Dark);
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let path =
            std::env::temp_dir().join(format!("mcl-shelf-hot-{}-{stamp}.txt", std::process::id()));
        std::fs::write(&path, b"hot zone drop").expect("write temp file");

        panel.with(|view, cx| {
            crate::drag_hotzone::clear_for_test();
            crate::drag_hotzone::set_active_for_test(true);
            assert!(view.tick_shelf(cx));
            assert!(view.shelf_visible);
            assert_eq!(view.shelf_phase(), crate::drop_shelf::ShelfPhase::Dragging);

            // Dropping on the hot zone stages the files and switches to Staged.
            crate::drag_hotzone::clear_for_test();
            crate::drag_hotzone::push_drop_for_test(vec![path.clone()]);
            assert!(view.tick_shelf(cx));
            assert_eq!(view.shelf_files_len(), 1);
            assert_eq!(view.shelf_phase(), crate::drop_shelf::ShelfPhase::Staged);
        });
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn empty_shelf_preview_is_transient_only_after_the_drag_leaves() {
        let mut panel = Panel::new(gpui::WindowAppearance::Dark);
        panel.with(|view, _cx| {
            view.shelf_visible = true;
            assert!(
                !view.shelf_hover_is_transient(true),
                "the preview stays visible while the drag is over it"
            );
            assert!(
                view.shelf_hover_is_transient(false),
                "an empty preview hides once the drag has left"
            );

            view.shelf_drag_over = true;
            assert!(!view.shelf_hover_is_transient(false));
            view.shelf_drag_over = false;

            view.shelf_files
                .push(std::path::PathBuf::from("C:/tmp/staged.txt"));
            assert!(!view.shelf_hover_is_transient(false));
            view.shelf_files.clear();

            view.shelf_local_task = Some("ls-shelf-test".to_owned());
            assert!(!view.shelf_hover_is_transient(false));
            view.shelf_local_task = None;

            view.shelf_outcome = Some(crate::drop_shelf::ShelfOutcome::Failed(
                "连接超时".to_owned(),
            ));
            assert!(!view.shelf_hover_is_transient(false));
        });
    }

    #[test]
    fn shelf_send_events_only_correlate_with_the_shelf_request() {
        let mut panel = Panel::new(gpui::WindowAppearance::Dark);
        panel.with(|view, cx| {
            view.shelf_task = Some(42);
            view.service.push_event_for_test(ServiceEvent::SendFailed {
                request_id: 41,
                error: "其他任务".to_owned(),
            });
            assert!(view.poll());
            assert!(view.shelf_sending());
            assert!(view.shelf_outcome().is_none());

            view.service.push_event_for_test(ServiceEvent::SendFailed {
                request_id: 42,
                error: "连接超时".to_owned(),
            });
            assert!(view.poll());
            assert!(!view.shelf_sending());
            assert_eq!(
                view.shelf_outcome(),
                Some(crate::drop_shelf::ShelfOutcome::Failed(
                    "连接超时".to_owned()
                ))
            );

            view.reset_shelf_state(cx);
            assert!(view.shelf_outcome().is_none());

            view.shelf_task = Some(43);
            view.service
                .push_event_for_test(ServiceEvent::SendFinished {
                    request_id: 43,
                    files: 1,
                    bytes: 2048,
                    peer: "Xiaomi 16".to_owned(),
                });
            assert!(view.poll());
            assert!(!view.shelf_sending());
            match view.shelf_outcome() {
                Some(crate::drop_shelf::ShelfOutcome::Done { summary, .. }) => {
                    assert!(summary.contains("已发送"));
                    assert!(summary.contains("Xiaomi 16"));
                }
                other => panic!("expected Done outcome, got {other:?}"),
            }
            assert!(
                view.shelf_hide_at.is_some(),
                "done state auto-hides briefly"
            );
        });
    }
}
