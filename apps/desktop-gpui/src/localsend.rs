//! LocalSend v2 host runtime for the Windows GPUI shell.
//!
//! Wraps `mc_localsend::LocalSendService` with shell-friendly state: merged
//! peer list, pending/active receive sessions, outgoing tasks and the
//! collected event queue drained by `RootView::poll`.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use mc_localsend::protocol::{DEFAULT_PORT, RemoteDevice};
use mc_localsend::sender::{SendSnapshot, SendTarget};
use mc_localsend::server::{SenderSnapshot, SessionSnapshot};
use mc_localsend::{LocalSendConfig, LocalSendEvent, LocalSendService};

/// How long a discovered LocalSend peer stays "online" without an announcement.
pub const PEER_STALE_AFTER: Duration = Duration::from_secs(180);
/// Maximum number of LocalSend peers kept in the radar.
pub const MAX_PEERS: usize = 64;

/// Quick Save policy shared with the receiver server: the server checks it
/// inside `/prepare-upload`, so auto-accept does not depend on the UI polling.
#[derive(Debug, Clone, Default)]
pub struct AutoAcceptPolicy {
    /// Quick Save master switch.
    pub auto_save: bool,
    /// With Quick Save on, only auto-accept favorited senders.
    pub favorites_only: bool,
    /// Match keys: uppercase fingerprints and `ip:<ip>:<port>` pairs.
    pub favorites: HashSet<String>,
}

impl AutoAcceptPolicy {
    /// Whether an incoming request from `sender` is accepted without asking.
    #[must_use]
    pub fn accepts(&self, sender: &SenderSnapshot) -> bool {
        if !self.auto_save {
            return false;
        }
        if !self.favorites_only {
            return true;
        }
        self.is_favorite(sender)
    }

    /// Whether `sender` matches a favorited entry.
    #[must_use]
    pub fn is_favorite(&self, sender: &SenderSnapshot) -> bool {
        let fingerprint = sender.fingerprint.trim().to_ascii_uppercase();
        if !fingerprint.is_empty() && self.favorites.contains(&fingerprint) {
            return true;
        }
        self.favorites.contains(&ip_match_key(&sender.ip, sender.port))
    }
}

/// Normalized `ip:<ip>:<port>` fallback match key for a sender.
#[must_use]
pub fn ip_match_key(ip: &str, port: u16) -> String {
    let ip = normalize_ip(ip);
    let port = if port == 0 { DEFAULT_PORT } else { port };
    format!("ip:{ip}:{port}")
}

/// Strips IPv6-mapped IPv4 prefixes and whitespace from a sender address.
#[must_use]
pub fn normalize_ip(ip: &str) -> String {
    let trimmed = ip.trim();
    trimmed
        .strip_prefix("::ffff:")
        .or_else(|| trimmed.strip_prefix("::FFFF:"))
        .unwrap_or(trimmed)
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_owned()
}

/// A LocalSend device known to the shell.
#[derive(Debug, Clone)]
pub struct Peer {
    /// Protocol descriptor plus reachable endpoint.
    pub device: RemoteDevice,
    /// Last time an announcement, register reply or probe refreshed the peer.
    pub seen_at: Instant,
    /// Last connection error reported by a send to this device.
    pub last_error: Option<String>,
}

impl Peer {
    /// Radar/list identity key, independent of the display name.
    #[must_use]
    pub fn id(&self) -> String {
        format!("ls:{}", self.device.key())
    }

    /// Display name advertised by the peer.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.device.info.alias
    }

    /// `LocalSend · HTTPS` or `LocalSend · HTTP`.
    #[must_use]
    pub fn protocol_label(&self) -> &'static str {
        if self.is_https() {
            "LocalSend · HTTPS"
        } else {
            "LocalSend · HTTP"
        }
    }

    /// Whether the peer's service speaks TLS.
    #[must_use]
    pub fn is_https(&self) -> bool {
        self.device.protocol.eq_ignore_ascii_case("https")
    }

    /// `ip:port` endpoint.
    #[must_use]
    pub fn address(&self) -> String {
        format!("{}:{}", self.device.ip, self.device.port)
    }

    /// Whether the peer has not been refreshed recently.
    #[must_use]
    pub fn offline(&self) -> bool {
        self.seen_at.elapsed() > PEER_STALE_AFTER
    }

    /// Device model or device type caption.
    #[must_use]
    pub fn detail(&self) -> String {
        let model = self
            .device
            .info
            .device_model
            .as_deref()
            .filter(|model| !model.trim().is_empty());
        match model {
            Some(model) => format!("{model} · {}", self.address()),
            None => format!("{} · {}", self.device.info.device_type, self.address()),
        }
    }
}

/// State of one outgoing LocalSend task.
#[derive(Debug, Clone)]
pub struct Task {
    /// Task id passed to [`mc_localsend::LocalSendService::send`].
    pub id: String,
    /// Radar id of the target device.
    pub target_id: String,
    /// Display name of the target device.
    pub target_name: String,
    /// Connection details used for the transfer.
    pub target: SendTarget,
    /// Files (and folders) the user asked to send.
    pub paths: Vec<PathBuf>,
    /// Latest progress snapshot.
    pub snapshot: SendSnapshot,
    /// Whether a terminal event arrived.
    pub finished: bool,
}

impl Task {
    fn new(
        id: String,
        target_id: String,
        target_name: String,
        target: SendTarget,
        paths: Vec<PathBuf>,
    ) -> Self {
        Self {
            id,
            target_id,
            target_name,
            target,
            paths,
            snapshot: SendSnapshot {
                phase: "preparing".to_owned(),
                files: Vec::new(),
                total_bytes: 0,
                sent_bytes: 0,
                error: None,
                note: None,
                pin_retry: false,
            },
            finished: false,
        }
    }
}

/// Shell-side LocalSend state.
#[derive(Default)]
pub struct Runtime {
    service: Option<LocalSendService>,
    receiver: Option<Receiver<LocalSendEvent>>,
    policy: Arc<RwLock<AutoAcceptPolicy>>,
    /// Known LocalSend devices, newest first.
    pub peers: Vec<Peer>,
    /// Incoming sessions (pending, active, recently done).
    pub sessions: Vec<SessionSnapshot>,
    /// Outgoing tasks, newest first.
    pub tasks: Vec<Task>,
    /// Bound HTTP(S) port while running.
    pub port: Option<u16>,
    /// Certificate fingerprint of this device while running.
    pub fingerprint: String,
    /// Last start failure, cleared on a successful start.
    pub error: Option<String>,
    sequence: u64,
}

impl std::fmt::Debug for Runtime {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("localsend::Runtime")
            .field("running", &self.service.is_some())
            .field("port", &self.port)
            .field("peers", &self.peers.len())
            .field("sessions", &self.sessions.len())
            .field("tasks", &self.tasks.len())
            .finish_non_exhaustive()
    }
}

impl Runtime {
    /// Whether the LocalSend service is running.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.service.is_some()
    }

    /// Starts the receiver server and multicast discovery.
    pub fn start(
        &mut self,
        config: &LocalSendConfig,
    ) -> Result<u16, String> {
        self.stop();
        let policy = Arc::clone(&self.policy);
        let mut config = config.clone();
        config.auto_accept = Some(Arc::new(move |sender: &SenderSnapshot| {
            policy
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .accepts(sender)
        }));
        let (sender, receiver) = channel();
        let service = LocalSendService::start(&config, sender)?;
        let port = service.port();
        self.port = Some(port);
        self.fingerprint = service.fingerprint().to_owned();
        self.error = None;
        self.receiver = Some(receiver);
        self.service = Some(service);
        Ok(port)
    }

    /// Stops the receiver and discovery workers and clears runtime-only state.
    pub fn stop(&mut self) {
        self.receiver = None;
        if let Some(mut service) = self.service.take() {
            service.stop();
        }
        self.port = None;
        self.fingerprint.clear();
        self.peers.clear();
        self.sessions.clear();
    }

    /// Replaces the receive directory used by future uploads.
    pub fn set_inbox_dir(&mut self, dir: PathBuf) {
        if let Some(service) = &self.service {
            service.set_inbox_dir(dir);
        }
    }

    /// Replaces the Quick Save policy checked by the receiver server.
    pub fn set_policy(&mut self, policy: AutoAcceptPolicy) {
        *self
            .policy
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = policy;
    }

    /// Current Quick Save policy.
    #[must_use]
    pub fn policy(&self) -> AutoAcceptPolicy {
        self.policy
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Updates the receive PIN required by `/prepare-upload`.
    pub fn set_pin(&mut self, pin: Option<String>) {
        if let Some(service) = &self.service {
            service.set_pin(pin);
        }
    }

    /// Enables or disables SHA-256 verification of incoming files.
    pub fn set_verify_checksums(&mut self, verify: bool) {
        if let Some(service) = &self.service {
            service.set_verify_checksums(verify);
        }
    }

    /// Enables or disables SHA-256 checksums for outgoing files.
    pub fn set_create_checksums(&mut self, create: bool) {
        if let Some(service) = &self.service {
            service.set_create_checksums(create);
        }
    }

    /// Asks LocalSend peers to identify (multicast announcement burst).
    pub fn refresh(&self) -> bool {
        let Some(service) = &self.service else {
            return false;
        };
        service.refresh();
        true
    }

    /// Probes a manual `ip[:port]` address; accepts HTTPS/HTTP LocalSend peers.
    pub fn probe(&self, address: &str) -> bool {
        let Some(service) = &self.service else {
            return false;
        };
        let (ip, port) = parse_address(address);
        service.probe(ip, port)
    }

    /// Accepts a pending incoming session.
    pub fn accept(&self, session_id: &str) -> bool {
        self.service
            .as_ref()
            .is_some_and(|service| service.accept(session_id))
    }

    /// Declines a pending incoming session.
    pub fn decline(&self, session_id: &str) -> bool {
        self.service
            .as_ref()
            .is_some_and(|service| service.decline(session_id))
    }

    /// Cancels an in-flight outgoing task.
    pub fn cancel(&self, task_id: &str) -> bool {
        self.service
            .as_ref()
            .is_some_and(|service| service.cancel_send(task_id))
    }

    /// Pauses or resumes an in-flight outgoing task.
    pub fn set_paused(&self, task_id: &str, paused: bool) -> bool {
        self.service
            .as_ref()
            .is_some_and(|service| service.set_send_paused(task_id, paused))
    }

    /// Pauses or resumes the active incoming transfer.
    pub fn set_receive_paused(&self, paused: bool) {
        if let Some(service) = &self.service {
            service.set_receive_paused(paused);
        }
    }

    /// Starts an outgoing transfer and records the task.
    pub fn send(
        &mut self,
        target_id: String,
        target_name: String,
        target: SendTarget,
        paths: Vec<PathBuf>,
        started_unix: u64,
    ) -> Option<String> {
        let service = self.service.as_ref()?;
        self.sequence = self.sequence.wrapping_add(1);
        let id = format!("ls-{started_unix}-{}", self.sequence);
        let _ = started_unix;
        let task = Task::new(
            id.clone(),
            target_id,
            target_name,
            target.clone(),
            paths.clone(),
        );
        self.tasks.insert(0, task);
        if service.send(id.clone(), target, paths) {
            Some(id)
        } else {
            self.tasks.retain(|task| task.id != id);
            None
        }
    }

    /// Removes a finished/failed task from the queue (history keeps the row).
    pub fn dismiss_task(&mut self, task_id: &str) {
        self.tasks.retain(|task| task.id != task_id);
    }

    /// Takes every queued event without blocking.
    pub fn drain(&mut self) -> Vec<LocalSendEvent> {
        self.receiver
            .as_ref()
            .map(|receiver| receiver.try_iter().collect())
            .unwrap_or_default()
    }

    /// Folds one event into peers, sessions and tasks.
    pub fn apply(&mut self, event: &LocalSendEvent) {
        match event {
            LocalSendEvent::Discovered(device) => self.upsert_peer(device),
            LocalSendEvent::Incoming(session)
            | LocalSendEvent::ReceiveUpdate(session)
            | LocalSendEvent::ReceiveDone(session) => self.upsert_session(session.clone()),
            LocalSendEvent::ReceiveRemoved(session) => {
                self.sessions
                    .retain(|existing| existing.session_id != session.session_id);
            }
            LocalSendEvent::SendUpdate { task_id, snapshot } => {
                if let Some(task) = self.tasks.iter_mut().find(|task| &task.id == task_id) {
                    task.snapshot = snapshot.clone();
                }
            }
            LocalSendEvent::SendFinished {
                task_id, snapshot, ..
            } => {
                if let Some(task) = self.tasks.iter_mut().find(|task| &task.id == task_id) {
                    task.snapshot = snapshot.clone();
                    task.finished = true;
                }
            }
            LocalSendEvent::Log { .. } => {}
        }
    }

    fn upsert_peer(&mut self, device: &RemoteDevice) {
        let key = device.key();
        if let Some(existing) = self.peers.iter_mut().find(|peer| {
            peer.device.key() == key
                || peer.device.ip == device.ip && peer.device.port == device.port
        }) {
            existing.device = device.clone();
            existing.seen_at = Instant::now();
            existing.last_error = None;
            return;
        }
        self.peers.insert(
            0,
            Peer {
                device: device.clone(),
                seen_at: Instant::now(),
                last_error: None,
            },
        );
        self.peers.truncate(MAX_PEERS);
    }

    fn upsert_session(&mut self, session: SessionSnapshot) {
        if let Some(existing) = self
            .sessions
            .iter_mut()
            .find(|existing| existing.session_id == session.session_id)
        {
            *existing = session;
        } else {
            self.sessions.insert(0, session);
        }
    }

    /// Marks a peer's last send error so the radar can show it.
    pub fn note_peer_error(&mut self, target_id: &str, message: String) {
        if let Some(peer) = self.peers.iter_mut().find(|peer| peer.id() == target_id) {
            peer.last_error = Some(message);
        }
    }
}

/// Parses `ip`, `ip:port` or `host:port` (port defaults to 53317).
#[must_use]
pub fn parse_address(raw: &str) -> (String, u16) {
    let trimmed = raw.trim();
    if let Some((host, port)) = trimmed.rsplit_once(':')
        && let Ok(port) = port.parse::<u16>()
        && port != 0
    {
        return (host.trim().to_owned(), port);
    }
    (trimmed.to_owned(), DEFAULT_PORT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mc_localsend::DeviceInfo;
    use mc_localsend::server::{FileSnapshot, SenderSnapshot};

    fn device(alias: &str, fingerprint: &str, ip: &str) -> RemoteDevice {
        RemoteDevice {
            info: DeviceInfo {
                alias: alias.to_owned(),
                version: "2.2".to_owned(),
                device_model: Some("Pixel 9".to_owned()),
                device_type: "mobile".to_owned(),
                fingerprint: fingerprint.to_owned(),
                port: DEFAULT_PORT,
                protocol: "https".to_owned(),
                download: false,
            },
            ip: ip.to_owned(),
            port: DEFAULT_PORT,
            protocol: "https".to_owned(),
        }
    }

    fn session(id: &str, state: &str) -> SessionSnapshot {
        SessionSnapshot {
            session_id: id.to_owned(),
            state: state.to_owned(),
            sender: SenderSnapshot {
                alias: "Pixel 9".to_owned(),
                version: "2.2".to_owned(),
                device_model: None,
                device_type: "mobile".to_owned(),
                fingerprint: "AABB".to_owned(),
                port: DEFAULT_PORT,
                protocol: "https".to_owned(),
                download: false,
                ip: "192.168.1.50".to_owned(),
            },
            files: vec![FileSnapshot {
                id: "f-1".to_owned(),
                file_name: "photo.jpg".to_owned(),
                size: 4,
                file_type: "image/jpeg".to_owned(),
                state: "pending".to_owned(),
                received: 0,
                saved_path: None,
                saved_name: None,
                error: None,
            }],
            total_size: 4,
            received_bytes: 0,
            created_at: 1,
        }
    }

    #[test]
    fn parse_address_defaults_to_the_standard_port() {
        assert_eq!(
            parse_address(" 192.168.1.9 "),
            ("192.168.1.9".to_owned(), DEFAULT_PORT)
        );
        assert_eq!(
            parse_address("192.168.1.9:1234"),
            ("192.168.1.9".to_owned(), 1234)
        );
        assert_eq!(
            parse_address("host.local"),
            ("host.local".to_owned(), DEFAULT_PORT)
        );
        assert_eq!(
            parse_address("192.168.1.9:0"),
            ("192.168.1.9:0".to_owned(), DEFAULT_PORT)
        );
        assert_eq!(
            parse_address("192.168.1.9:bad"),
            ("192.168.1.9:bad".to_owned(), DEFAULT_PORT)
        );
    }

    #[test]
    fn runtime_folds_peer_session_and_task_events() {
        let mut runtime = Runtime::default();
        let first = device("Pixel 9", "AABBCC", "192.168.1.50");
        runtime.apply(&LocalSendEvent::Discovered(first.clone()));
        assert_eq!(runtime.peers.len(), 1);
        assert_eq!(runtime.peers[0].protocol_label(), "LocalSend · HTTPS");

        let updated = device("Pixel 9 Pro", "AABBCC", "192.168.1.51");
        runtime.apply(&LocalSendEvent::Discovered(updated));
        assert_eq!(runtime.peers.len(), 1, "same fingerprint updates in place");
        assert_eq!(runtime.peers[0].name(), "Pixel 9 Pro");
        assert_eq!(runtime.peers[0].address(), "192.168.1.51:53317");

        runtime.apply(&LocalSendEvent::Incoming(session("s-1", "pending")));
        assert_eq!(runtime.sessions.len(), 1);
        runtime.apply(&LocalSendEvent::ReceiveUpdate(session("s-1", "active")));
        assert_eq!(runtime.sessions.len(), 1);
        assert_eq!(runtime.sessions[0].state, "active");
        runtime.apply(&LocalSendEvent::ReceiveRemoved(session("s-1", "cancelled")));
        assert!(runtime.sessions.is_empty());

        let task_id = "ls-1".to_owned();
        runtime.tasks.push(Task {
            id: task_id.clone(),
            target_id: runtime.peers[0].id(),
            target_name: "Pixel 9 Pro".to_owned(),
            target: SendTarget::from_device(&first),
            paths: Vec::new(),
            snapshot: SendSnapshot {
                phase: "preparing".to_owned(),
                files: Vec::new(),
                total_bytes: 10,
                sent_bytes: 0,
                error: None,
                note: None,
                pin_retry: false,
            },
            finished: false,
        });
        runtime.apply(&LocalSendEvent::SendUpdate {
            task_id: task_id.clone(),
            snapshot: SendSnapshot {
                phase: "transferring".to_owned(),
                files: Vec::new(),
                total_bytes: 10,
                sent_bytes: 5,
                error: None,
                note: None,
                pin_retry: false,
            },
        });
        assert_eq!(runtime.tasks[0].snapshot.sent_bytes, 5);
        runtime.apply(&LocalSendEvent::SendFinished {
            task_id,
            snapshot: SendSnapshot {
                phase: "completed".to_owned(),
                files: Vec::new(),
                total_bytes: 10,
                sent_bytes: 10,
                error: None,
                note: None,
                pin_retry: false,
            },
            local_paths: Vec::new(),
        });
        assert!(runtime.tasks[0].finished);
        assert_eq!(runtime.tasks[0].snapshot.phase, "completed");
    }
}
