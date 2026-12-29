//! `LocalSend` v2 compatibility layer for `MILocalConnect`.
//!
//! The crate is platform-neutral: discovery, HTTP/HTTPS transport, the
//! receiver server and the sender all run on background threads and report
//! through [`LocalSendEvent`]. Desktop shells only paint state and call
//! [`LocalSendService`] methods.
//!
//! ```no_run
//! use std::path::{Path, PathBuf};
//! use std::sync::mpsc;
//! use mc_localsend::{LocalSendConfig, LocalSendEvent, LocalSendService};
//!
//! let (events_tx, events_rx) = mpsc::channel::<LocalSendEvent>();
//! let service = LocalSendService::start(
//!     &LocalSendConfig {
//!         device_name: "My PC".to_owned(),
//!         inbox_dir: PathBuf::from("Downloads"),
//!         data_dir: PathBuf::from("localsend-data"),
//!         port: 53317,
//!         discovery: true,
//!         ..LocalSendConfig::default()
//!     },
//!     events_tx,
//! );
//! # let _ = (service, events_rx);
//! ```

pub mod discovery;
pub mod http;
pub mod identity;
pub mod netinfo;
pub mod protocol;
pub mod sender;
pub mod server;
pub mod tls;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::Value;

use crate::discovery::{Discovery, DiscoveryEvent, ProbeHandle};
use crate::http::CancelToken;
use crate::identity::Identity;
use crate::protocol::{DEFAULT_PORT, RemoteDevice, build_info_ex};
use crate::sender::{SendParams, SendSnapshot, SendTarget, send_files};
use crate::server::{Server, ServerControl, ServerEvent, ServerSettings, SessionSnapshot};

pub use crate::protocol::{DeviceInfo, PROTOCOL_VERSION};
pub use crate::sender::SendFileState;
/// Callback deciding whether an incoming sender is accepted without asking.
pub use crate::server::AutoAcceptFn;

/// Crate name, used by `mcl crates` to describe the crate inventory.
pub const CRATE: &str = "mc-localsend";
/// One-line description of the crate's responsibility.
pub const ROLE: &str = "LocalSend v2 discovery, HTTPS/HTTP receiver, sender and transfer model.";

/// Configuration for [`LocalSendService`].
#[derive(Clone)]
pub struct LocalSendConfig {
    /// Device name advertised to peers.
    pub device_name: String,
    /// Device model advertised to peers (e.g. `Windows`, `MacBook Pro`).
    pub device_model: String,
    /// Device type advertised to peers: `mobile`, `desktop`, `web` or `headless`.
    pub device_type: String,
    /// Directory received files are saved to.
    pub inbox_dir: PathBuf,
    /// Directory holding the device identity and temporary uploads.
    pub data_dir: PathBuf,
    /// Preferred TCP port (`0` selects an ephemeral port).
    pub port: u16,
    /// Whether UDP multicast discovery/announcements are enabled.
    pub discovery: bool,
    /// Advertise HTTPS (`true`) or plain HTTP (`false`) to peers.
    pub encrypt: bool,
    /// Optional PIN required by `/prepare-upload`.
    pub pin: Option<String>,
    /// Verify SHA-256 checksums when the sender provides one.
    pub verify_checksums: bool,
    /// Send SHA-256 checksums for outgoing files.
    pub create_checksums: bool,
    /// Accepts matching senders without asking. `None` asks the user.
    pub auto_accept: Option<AutoAcceptFn>,
}

impl Default for LocalSendConfig {
    fn default() -> Self {
        Self {
            device_name: "LocalSend".to_owned(),
            device_model: "Windows".to_owned(),
            device_type: "desktop".to_owned(),
            inbox_dir: PathBuf::from("Downloads"),
            data_dir: PathBuf::from("localsend-data"),
            port: DEFAULT_PORT,
            discovery: true,
            encrypt: true,
            pin: None,
            verify_checksums: true,
            create_checksums: false,
            auto_accept: None,
        }
    }
}

impl std::fmt::Debug for LocalSendConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LocalSendConfig")
            .field("device_name", &self.device_name)
            .field("device_model", &self.device_model)
            .field("device_type", &self.device_type)
            .field("inbox_dir", &self.inbox_dir)
            .field("data_dir", &self.data_dir)
            .field("port", &self.port)
            .field("discovery", &self.discovery)
            .field("encrypt", &self.encrypt)
            .field("pin", &self.pin.as_ref().map(|_| "***"))
            .field("verify_checksums", &self.verify_checksums)
            .field("create_checksums", &self.create_checksums)
            .field("auto_accept", &self.auto_accept.is_some())
            .finish()
    }
}

/// Mutable receiver policy shared with the running server closure.
#[derive(Clone)]
struct ReceiveRuntime {
    download_dir: PathBuf,
    pin: Option<String>,
    verify_checksums: bool,
    auto_accept: Option<AutoAcceptFn>,
}

impl ReceiveRuntime {
    fn settings(&self) -> ServerSettings {
        ServerSettings {
            download_dir: self.download_dir.clone(),
            pin: self.pin.clone(),
            verify_checksums: self.verify_checksums,
            auto_accept: self.auto_accept.clone(),
        }
    }
}

/// Events emitted by the `LocalSend` service.
#[derive(Clone, Debug)]
pub enum LocalSendEvent {
    /// A `LocalSend` device was discovered or refreshed.
    Discovered(RemoteDevice),
    /// A peer requests to send files; accept or decline through the service.
    Incoming(SessionSnapshot),
    /// Receiver session state or progress changed.
    ReceiveUpdate(SessionSnapshot),
    /// All files of a receiver session were saved.
    ReceiveDone(SessionSnapshot),
    /// A pending/finished receiver session ended and was removed.
    ReceiveRemoved(SessionSnapshot),
    /// Progress of an outgoing transfer.
    SendUpdate {
        /// Caller-chosen task id.
        task_id: String,
        /// Current progress snapshot.
        snapshot: SendSnapshot,
    },
    /// An outgoing transfer reached a terminal state.
    SendFinished {
        /// Caller-chosen task id.
        task_id: String,
        /// Final snapshot.
        snapshot: SendSnapshot,
        /// Local paths that were sent (for history display).
        local_paths: Vec<PathBuf>,
    },
    /// Human readable diagnostic message.
    Log {
        /// `info`, `warn` or `error`.
        level: &'static str,
        /// Message text.
        message: String,
    },
}

/// Running `LocalSend` stack: identity, receiver server, discovery and senders.
pub struct LocalSendService {
    identity: Identity,
    info: Arc<Mutex<Value>>,
    port: u16,
    receive: Arc<Mutex<ReceiveRuntime>>,
    create_checksums: Arc<AtomicBool>,
    server: Mutex<Option<Server>>,
    control: ServerControl,
    discovery: Mutex<Option<Discovery>>,
    probe: Option<ProbeHandle>,
    events: Sender<LocalSendEvent>,
    send_tokens: Arc<Mutex<HashMap<String, CancelToken>>>,
    forwarders: Mutex<Vec<JoinHandle<()>>>,
    temp_root: PathBuf,
    stopped: Arc<AtomicBool>,
}

impl std::fmt::Debug for LocalSendService {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LocalSendService")
            .field("port", &self.port)
            .field("fingerprint", &self.identity.fingerprint)
            .finish_non_exhaustive()
    }
}

impl LocalSendService {
    /// Starts the receiver server and, when enabled, multicast discovery.
    #[allow(clippy::too_many_lines)]
    pub fn start(config: &LocalSendConfig, events: Sender<LocalSendEvent>) -> Result<Self, String> {
        let identity = crate::identity::load_or_create(&config.data_dir.join("identity"))?;
        let temp_root = config.data_dir.join("tmp");
        let _ = std::fs::create_dir_all(&temp_root);
        let receive = Arc::new(Mutex::new(ReceiveRuntime {
            download_dir: config.inbox_dir.clone(),
            pin: config.pin.clone().filter(|pin| !pin.is_empty()),
            verify_checksums: config.verify_checksums,
            auto_accept: config.auto_accept.clone(),
        }));
        let create_checksums = Arc::new(AtomicBool::new(config.create_checksums));
        let device_type = if crate::protocol::is_valid_device_type(&config.device_type) {
            config.device_type.as_str()
        } else {
            "desktop"
        };
        let protocol = if config.encrypt { "https" } else { "http" };

        let info = Arc::new(Mutex::new(build_info_ex(
            &config.device_name,
            &identity.fingerprint,
            0,
            false,
            &config.device_model,
            device_type,
            protocol,
        )));

        let (server_tx, server_rx) = mpsc::channel::<ServerEvent>();
        let settings_receive = Arc::clone(&receive);
        let settings_info = Arc::clone(&info);
        let preferred = if config.port == 0 { 0 } else { config.port };
        let (server, bound_port) = start_server_with_fallback(
            &identity,
            &server_tx,
            move || {
                settings_receive
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .settings()
            },
            move || {
                settings_info
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone()
            },
            &temp_root,
            preferred,
        )?;
        let port = if bound_port == 0 {
            preferred
        } else {
            bound_port
        };
        {
            let mut slot = info
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(object) = slot.as_object_mut() {
                object.insert("port".to_owned(), serde_json::json!(port));
            }
        }

        let stopped = Arc::new(AtomicBool::new(false));
        let mut forwarders: Vec<JoinHandle<()>> = Vec::new();

        let forwarder_events = events.clone();
        let srv_forwarder = thread::Builder::new()
            .name("mcl-localsend-srv-events".to_owned())
            .spawn(move || {
                while let Ok(event) = server_rx.recv() {
                    let mapped = match event {
                        ServerEvent::Device(device) => LocalSendEvent::Discovered(device),
                        ServerEvent::Incoming(snapshot) => LocalSendEvent::Incoming(snapshot),
                        ServerEvent::SessionUpdate(snapshot) => {
                            LocalSendEvent::ReceiveUpdate(snapshot)
                        }
                        ServerEvent::SessionDone(snapshot) => LocalSendEvent::ReceiveDone(snapshot),
                        ServerEvent::SessionRemoved(snapshot) => {
                            LocalSendEvent::ReceiveRemoved(snapshot)
                        }
                        ServerEvent::Log { level, message } => {
                            LocalSendEvent::Log { level, message }
                        }
                    };
                    if forwarder_events.send(mapped).is_err() {
                        break;
                    }
                }
            })
            .map_err(|error| error.to_string())?;
        forwarders.push(srv_forwarder);

        let control = server.control();
        let mut discovery_worker = None;
        let mut probe = None;
        if config.discovery {
            let (discovery_tx, discovery_rx) = mpsc::channel::<DiscoveryEvent>();
            let info_snapshot = info
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            match Discovery::start(identity.clone(), info_snapshot, DEFAULT_PORT, discovery_tx) {
                Ok(worker) => {
                    probe = Some(worker.probe_handle());
                    discovery_worker = Some(worker);
                    let forward_events = events.clone();
                    if let Ok(handle) = thread::Builder::new()
                        .name("mcl-localsend-disc-events".to_owned())
                        .spawn(move || {
                            while let Ok(DiscoveryEvent::Device(device)) = discovery_rx.recv() {
                                if forward_events
                                    .send(LocalSendEvent::Discovered(device))
                                    .is_err()
                                {
                                    break;
                                }
                            }
                        })
                    {
                        forwarders.push(handle);
                    }
                }
                Err(error) => {
                    let _ = events.send(LocalSendEvent::Log {
                        level: "warn",
                        message: format!("LocalSend 组播发现启动失败：{error}"),
                    });
                }
            }
        }

        Ok(Self {
            identity,
            info,
            port,
            receive,
            create_checksums,
            server: Mutex::new(Some(server)),
            control,
            discovery: Mutex::new(discovery_worker),
            probe,
            events,
            send_tokens: Arc::new(Mutex::new(HashMap::new())),
            forwarders: Mutex::new(forwarders),
            temp_root,
            stopped,
        })
    }

    /// Bound `LocalSend` HTTP(S) port.
    #[must_use]
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Device certificate fingerprint.
    #[must_use]
    pub fn fingerprint(&self) -> &str {
        &self.identity.fingerprint
    }

    /// Current advertised device descriptor.
    #[must_use]
    pub fn device_info(&self) -> Value {
        self.info
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Updates the receive directory used by future uploads.
    pub fn set_inbox_dir(&self, path: PathBuf) {
        self.receive
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .download_dir = path;
    }

    /// Updates the PIN required by `/prepare-upload` (`None` disables it).
    pub fn set_pin(&self, pin: Option<String>) {
        self.receive
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pin = pin.filter(|pin| !pin.is_empty());
    }

    /// Enables or disables SHA-256 verification of incoming files.
    pub fn set_verify_checksums(&self, verify: bool) {
        self.receive
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .verify_checksums = verify;
    }

    /// Installs or removes the Quick Save auto-accept policy.
    pub fn set_auto_accept(&self, policy: Option<AutoAcceptFn>) {
        self.receive
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .auto_accept = policy;
    }

    /// Enables or disables SHA-256 checksums for outgoing files.
    pub fn set_create_checksums(&self, create: bool) {
        self.create_checksums.store(create, Ordering::SeqCst);
    }

    /// Sends a multicast announcement burst asking peers to identify.
    pub fn refresh(&self) {
        if let Some(discovery) = self
            .discovery
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            discovery.announce();
        }
    }

    /// Probes a manual `ip:port` address on a background thread.
    pub fn probe(&self, ip: String, port: u16) -> bool {
        let Some(handle) = self.probe.clone() else {
            return false;
        };
        thread::Builder::new()
            .name("mcl-localsend-probe".to_owned())
            .spawn(move || {
                let _ = handle.probe(&ip, port);
            })
            .is_ok()
    }

    /// Accepts a pending incoming session.
    pub fn accept(&self, session_id: &str) -> bool {
        self.control.decide(session_id, true)
    }

    /// Declines a pending incoming session.
    pub fn decline(&self, session_id: &str) -> bool {
        self.control.decide(session_id, false)
    }

    /// Starts sending `paths` to `target` under `task_id`.
    pub fn send(&self, task_id: String, target: SendTarget, paths: Vec<PathBuf>) -> bool {
        let mut tokens = self
            .send_tokens
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if tokens.contains_key(&task_id) {
            return false;
        }
        let cancel = CancelToken::new();
        tokens.insert(task_id.clone(), cancel.clone());
        drop(tokens);

        let identity = self.identity.clone();
        let info = self.device_info();
        let events = self.events.clone();
        let tokens = Arc::clone(&self.send_tokens);
        let temp_root = self.temp_root.clone();
        let local_paths = paths.clone();
        let create_checksums = self.create_checksums.load(Ordering::SeqCst);
        let spawn = thread::Builder::new()
            .name("mcl-localsend-send".to_owned())
            .spawn(move || {
                let state_events = events.clone();
                let state_task = task_id.clone();
                let params = SendParams {
                    target,
                    paths,
                    info,
                    identity: Some(identity),
                    cancel,
                    on_state: Box::new(move |snapshot| {
                        let _ = state_events.send(LocalSendEvent::SendUpdate {
                            task_id: state_task.clone(),
                            snapshot,
                        });
                    }),
                    concurrency: 4,
                    tmp_root: Some(temp_root),
                    prepare_timeout: Duration::from_secs(300),
                    create_checksums,
                };
                let snapshot = send_files(params);
                tokens
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&task_id);
                let _ = events.send(LocalSendEvent::SendFinished {
                    task_id,
                    snapshot,
                    local_paths,
                });
            });
        spawn.is_ok()
    }

    /// Requests cancellation of an outgoing transfer.
    pub fn cancel_send(&self, task_id: &str) -> bool {
        let tokens = self
            .send_tokens
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cancel) = tokens.get(task_id) {
            cancel.cancel();
            return true;
        }
        false
    }

    /// Pauses or resumes an outgoing transfer between upload chunks.
    pub fn set_send_paused(&self, task_id: &str, paused: bool) -> bool {
        let tokens = self
            .send_tokens
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cancel) = tokens.get(task_id) {
            if paused {
                cancel.pause();
            } else {
                cancel.resume();
            }
            return true;
        }
        false
    }

    /// Pauses or resumes the active incoming transfer body.
    pub fn set_receive_paused(&self, paused: bool) {
        self.control.set_paused(paused);
    }

    /// Stops the receiver and discovery workers.
    pub fn stop(&mut self) {
        if self.stopped.swap(true, Ordering::SeqCst) {
            return;
        }
        if let Some(mut workspace) = self
            .discovery
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            workspace.stop();
        }
        if let Some(mut server) = self
            .server
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            server.stop();
        }
        // Event forwarder threads exit once the server/discovery channels
        // close (when the service and its control handles are dropped), so
        // they are detached instead of joined here.
        self.forwarders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }
}

impl Drop for LocalSendService {
    fn drop(&mut self) {
        self.stop();
    }
}

#[allow(clippy::too_many_arguments)]
fn start_server_with_fallback(
    identity: &Identity,
    events: &Sender<ServerEvent>,
    get_settings: impl Fn() -> ServerSettings + Send + Sync + 'static,
    get_info: impl Fn() -> Value + Send + Sync + 'static,
    temp_root: &Path,
    preferred: u16,
) -> Result<(Server, u16), String> {
    let get_settings = Arc::new(get_settings);
    let get_info = Arc::new(get_info);
    let attempt = |port: u16| {
        let settings = Arc::clone(&get_settings);
        let info = Arc::clone(&get_info);
        Server::start(
            identity,
            events.clone(),
            Box::new(move || settings()),
            Box::new(move || info()),
            temp_root.to_path_buf(),
            port,
            "0.0.0.0",
        )
    };
    match attempt(preferred) {
        Ok(result) => Ok(result),
        Err(error) if preferred != 0 => attempt(0).map_err(|fallback| {
            format!("LocalSend 端口 {preferred} 无法绑定（{error}），回退端口也失败：{fallback}")
        }),
        Err(error) => Err(error),
    }
}

/// Convenience helper returning the `LocalSend` default port when `port` is zero.
#[must_use]
pub const fn effective_port(port: u16) -> u16 {
    if port == 0 { DEFAULT_PORT } else { port }
}

/// Convenience helper converting a remote device into a send target.
#[must_use]
pub fn target_for(device: &RemoteDevice) -> SendTarget {
    SendTarget::from_device(device)
}
