//! `LocalSend` v2 receiver server.
//!
//! Accepts HTTPS and plain HTTP on the same TCP port (TLS is sniffed from the
//! first record byte `0x16`) and implements `/register`, `/info`,
//! `/prepare-upload`, `/upload` and `/cancel`. Incoming sessions wait for an
//! explicit user decision; uploads stream into temporary files, verify size
//! and optional SHA-256, and are published atomically under a sanitized,
//! collision-free name.

use std::collections::HashSet;
use std::io::Write;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::http::{self, RequestCtx, Response, ServerStream};
use crate::identity::Identity;
use crate::protocol::{
    API_BASE, DEFAULT_PORT, DeviceInfo, RemoteDevice, hex_encode, normalize_ip, pick_info,
    random_token, sanitize_file_name, unique_destination,
};

/// Default time the receiver waits for the user to accept a session.
pub const DECISION_TIMEOUT: Duration = Duration::from_secs(120);
/// Default idle timeout while an accepted session is active.
pub const ACTIVE_IDLE_TIMEOUT: Duration = Duration::from_secs(600);
/// How long completed sessions stay in memory for UI polling.
pub const DONE_RETENTION: Duration = Duration::from_secs(30);
const MAX_JSON_BODY: usize = 8 * 1024 * 1024;
const MAX_FILES_PER_SESSION: usize = 5000;
const MAX_CONNECTIONS: usize = 64;

/// Callback deciding whether an incoming sender is accepted without asking
/// the user (Quick Save / "自动保存").
pub type AutoAcceptFn = Arc<dyn Fn(&SenderSnapshot) -> bool + Send + Sync>;

/// Runtime receiver settings supplied by the host application.
#[derive(Clone)]
pub struct ServerSettings {
    /// Directory received files are published to.
    pub download_dir: PathBuf,
    /// Optional PIN required by `/prepare-upload`.
    pub pin: Option<String>,
    /// Verify SHA-256 checksums when the sender provides one.
    pub verify_checksums: bool,
    /// Accepts matching senders without asking. `None` asks the user.
    pub auto_accept: Option<AutoAcceptFn>,
}

impl std::fmt::Debug for ServerSettings {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ServerSettings")
            .field("download_dir", &self.download_dir)
            .field("pin", &self.pin)
            .field("verify_checksums", &self.verify_checksums)
            .field("auto_accept", &self.auto_accept.is_some())
            .finish()
    }
}

/// Events emitted by the receiver server.
#[derive(Clone, Debug)]
pub enum ServerEvent {
    /// A peer registered or was learned from `/register`.
    Device(RemoteDevice),
    /// A new incoming session is waiting for [`ServerControl::decide`].
    Incoming(SessionSnapshot),
    /// Progress or state changed for a session.
    SessionUpdate(SessionSnapshot),
    /// Every file in a session finished uploading.
    SessionDone(SessionSnapshot),
    /// A pending session was declined/timed out or a finished one expired.
    SessionRemoved(SessionSnapshot),
    /// Human readable diagnostic message for the host application log.
    Log {
        /// `info`, `warn` or `error`.
        level: &'static str,
        /// Message text.
        message: String,
    },
}

/// One file inside an incoming `LocalSend` session.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileSnapshot {
    /// Sender-assigned file id.
    pub id: String,
    /// Sanitized file name.
    pub file_name: String,
    /// Declared size in bytes.
    pub size: u64,
    /// MIME type declared by the sender.
    pub file_type: String,
    /// `pending`, `uploading` or `done`.
    pub state: String,
    /// Bytes received so far.
    pub received: u64,
    /// Final absolute path once saved.
    pub saved_path: Option<String>,
    /// Final file name once saved.
    pub saved_name: Option<String>,
    /// Last failure description.
    pub error: Option<String>,
}

/// Sender descriptor included in a session snapshot.
#[derive(Clone, Debug, Serialize)]
pub struct SenderSnapshot {
    /// Display name.
    pub alias: String,
    /// Protocol version.
    pub version: String,
    /// Optional device model.
    pub device_model: Option<String>,
    /// Device class.
    pub device_type: String,
    /// Certificate fingerprint.
    pub fingerprint: String,
    /// Service port.
    pub port: u16,
    /// Transport scheme.
    pub protocol: String,
    /// Download mode flag.
    pub download: bool,
    /// Source IP address.
    pub ip: String,
}

/// Snapshot of an incoming transfer session.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSnapshot {
    /// Session id returned to the sender.
    pub session_id: String,
    /// `pending`, `active`, `done`, `cancelled` or `declined`.
    pub state: String,
    /// Sender descriptor.
    pub sender: SenderSnapshot,
    /// Files in the session.
    pub files: Vec<FileSnapshot>,
    /// Total declared size.
    pub total_size: u64,
    /// Bytes received so far.
    pub received_bytes: u64,
    /// Creation time in Unix milliseconds.
    pub created_at: i64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum FileState {
    Pending,
    Uploading,
    Done,
}

impl FileState {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Uploading => "uploading",
            Self::Done => "done",
        }
    }
}

#[derive(Clone, Debug)]
struct FileEntry {
    id: String,
    file_name: String,
    raw_file_name: String,
    size: u64,
    file_type: String,
    sha256: Option<String>,
    token: String,
    state: FileState,
    received: u64,
    saved_path: Option<String>,
    saved_name: Option<String>,
    error: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SessionState {
    Pending,
    Active,
    Done,
    Cancelled,
    Declined,
}

impl SessionState {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Active => "active",
            Self::Done => "done",
            Self::Cancelled => "cancelled",
            Self::Declined => "declined",
        }
    }
}

struct Session {
    id: String,
    state: SessionState,
    files: Vec<FileEntry>,
    sender: DeviceInfo,
    sender_ip: String,
    created_at_ms: i64,
    total_size: u64,
    temp_dir: PathBuf,
    decision: Option<bool>,
    decision_deadline: Instant,
    idle_deadline: Instant,
    remove_deadline: Option<Instant>,
    last_progress_emit: Instant,
}

#[derive(Default)]
struct ServerState {
    session: Option<Session>,
    reserved_paths: HashSet<String>,
}

struct ServerShared {
    tls_config: Arc<rustls::ServerConfig>,
    state: Mutex<ServerState>,
    decision_cv: Condvar,
    events: Sender<ServerEvent>,
    get_settings: Box<dyn Fn() -> ServerSettings + Send + Sync>,
    get_info: Box<dyn Fn() -> Value + Send + Sync>,
    temp_root: PathBuf,
    decision_timeout: Duration,
    idle_timeout: Duration,
    retention: Duration,
    stop: AtomicBool,
    paused: AtomicBool,
    port: u16,
    active_connections: Arc<AtomicUsize>,
}

/// Tunable receiver timeouts (defaults match the `LocalSend` reference apps).
#[derive(Clone, Copy, Debug)]
pub struct ServerOptions {
    /// How long an incoming request waits for the user's decision.
    pub decision_timeout: Duration,
    /// Idle timeout for an accepted session.
    pub idle_timeout: Duration,
    /// How long a completed session remains queryable.
    pub retention: Duration,
}

impl Default for ServerOptions {
    fn default() -> Self {
        Self {
            decision_timeout: DECISION_TIMEOUT,
            idle_timeout: ACTIVE_IDLE_TIMEOUT,
            retention: DONE_RETENTION,
        }
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
        })
}

fn snapshot(session: &Session) -> SessionSnapshot {
    let files: Vec<FileSnapshot> = session
        .files
        .iter()
        .map(|file| FileSnapshot {
            id: file.id.clone(),
            file_name: file.file_name.clone(),
            size: file.size,
            file_type: file.file_type.clone(),
            state: file.state.as_str().to_owned(),
            received: if file.state == FileState::Done {
                file.size
            } else {
                file.received
            },
            saved_path: file.saved_path.clone(),
            saved_name: file.saved_name.clone(),
            error: file.error.clone(),
        })
        .collect();
    let received_bytes = files.iter().map(|file| file.received).sum();
    SessionSnapshot {
        session_id: session.id.clone(),
        state: session.state.as_str().to_owned(),
        sender: SenderSnapshot {
            alias: session.sender.alias.clone(),
            version: session.sender.version.clone(),
            device_model: session.sender.device_model.clone(),
            device_type: session.sender.device_type.clone(),
            fingerprint: session.sender.fingerprint.clone(),
            port: session.sender.port,
            protocol: session.sender.protocol.clone(),
            download: session.sender.download,
            ip: session.sender_ip.clone(),
        },
        files,
        total_size: session.total_size,
        received_bytes,
        created_at: session.created_at_ms,
    }
}

impl ServerShared {
    fn settings(&self) -> ServerSettings {
        (self.get_settings)()
    }

    fn info(&self) -> Value {
        (self.get_info)()
    }

    fn emit(&self, event: ServerEvent) {
        let _ = self.events.send(event);
    }

    fn log(&self, level: &'static str, message: impl Into<String>) {
        self.emit(ServerEvent::Log {
            level,
            message: message.into(),
        });
    }

    fn maybe_emit_progress(&self, session: &mut Session, force: bool) {
        let now = Instant::now();
        if force || now.duration_since(session.last_progress_emit) >= Duration::from_millis(120) {
            session.last_progress_emit = now;
            self.emit(ServerEvent::SessionUpdate(snapshot(session)));
        }
    }
}

/// Running `LocalSend` receiver server.
pub struct Server {
    shared: Arc<ServerShared>,
    accept_thread: Option<JoinHandle<()>>,
    watchdog_thread: Option<JoinHandle<()>>,
}

/// Cloneable control handle for a running server.
#[derive(Clone)]
pub struct ServerControl {
    shared: Arc<ServerShared>,
}

impl Server {
    /// Binds `host:port` (`port = 0` picks an ephemeral port) and starts the
    /// accept and watchdog workers.
    pub fn start(
        identity: &Identity,
        events: Sender<ServerEvent>,
        get_settings: Box<dyn Fn() -> ServerSettings + Send + Sync>,
        get_info: Box<dyn Fn() -> Value + Send + Sync>,
        temp_root: PathBuf,
        port: u16,
        host: &str,
    ) -> Result<(Self, u16), String> {
        Self::start_with_options(
            identity,
            events,
            get_settings,
            get_info,
            temp_root,
            port,
            host,
            ServerOptions::default(),
        )
    }

    /// Like [`Server::start`] with explicit timeouts.
    #[allow(clippy::too_many_arguments)]
    pub fn start_with_options(
        identity: &Identity,
        events: Sender<ServerEvent>,
        get_settings: Box<dyn Fn() -> ServerSettings + Send + Sync>,
        get_info: Box<dyn Fn() -> Value + Send + Sync>,
        temp_root: PathBuf,
        port: u16,
        host: &str,
        options: ServerOptions,
    ) -> Result<(Self, u16), String> {
        let tls_config = Arc::new(crate::tls::server_config(identity)?);
        let listener = TcpListener::bind((host, port)).map_err(|error| error.to_string())?;
        let actual_port = listener
            .local_addr()
            .map_err(|error| error.to_string())?
            .port();
        let shared = Arc::new(ServerShared {
            tls_config,
            state: Mutex::new(ServerState::default()),
            decision_cv: Condvar::new(),
            events,
            get_settings,
            get_info,
            temp_root,
            decision_timeout: options.decision_timeout,
            idle_timeout: options.idle_timeout,
            retention: options.retention,
            stop: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            port: actual_port,
            active_connections: Arc::new(AtomicUsize::new(0)),
        });

        let accept_shared = Arc::clone(&shared);
        let accept_thread = thread::Builder::new()
            .name("mcl-localsend-accept".to_owned())
            .spawn(move || accept_loop(&accept_shared, &listener))
            .map_err(|error| error.to_string())?;
        let watchdog_shared = Arc::clone(&shared);
        let watchdog_thread = thread::Builder::new()
            .name("mcl-localsend-watchdog".to_owned())
            .spawn(move || watchdog_loop(&watchdog_shared))
            .map_err(|error| error.to_string())?;

        Ok((
            Self {
                shared,
                accept_thread: Some(accept_thread),
                watchdog_thread: Some(watchdog_thread),
            },
            actual_port,
        ))
    }

    /// Returns a cloneable control handle.
    #[must_use]
    pub fn control(&self) -> ServerControl {
        ServerControl {
            shared: Arc::clone(&self.shared),
        }
    }

    /// The bound TCP port.
    #[must_use]
    pub fn port(&self) -> u16 {
        self.shared.port
    }

    /// Stops accepting connections, cancels the active session and removes
    /// temporary files.
    pub fn stop(&mut self) {
        let shared = &self.shared;
        shared.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(("127.0.0.1", shared.port));
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
        {
            let mut state = shared
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(session) = state.session.as_mut() {
                if session.state == SessionState::Pending {
                    session.decision = Some(false);
                } else if session.state == SessionState::Active {
                    session.state = SessionState::Cancelled;
                }
                let _ = std::fs::remove_dir_all(&session.temp_dir);
            }
            state.session = None;
            shared.decision_cv.notify_all();
        }
        if let Some(handle) = self.watchdog_thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if self.accept_thread.is_some() || self.watchdog_thread.is_some() {
            self.stop();
        }
    }
}

impl ServerControl {
    /// Pauses or resumes body reads for the active incoming transfer.
    pub fn set_paused(&self, paused: bool) {
        self.shared.paused.store(paused, Ordering::SeqCst);
    }

    /// Delivers the user's decision for a pending session.
    #[must_use]
    pub fn decide(&self, session_id: &str, accept: bool) -> bool {
        let mut state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(session) = state.session.as_mut()
            && session.id == session_id
            && session.state == SessionState::Pending
            && session.decision.is_none()
        {
            session.decision = Some(accept);
            self.shared.decision_cv.notify_all();
            return true;
        }
        false
    }

    /// Returns the current snapshot for `session_id`.
    #[must_use]
    pub fn session_snapshot(&self, session_id: &str) -> Option<SessionSnapshot> {
        let state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state
            .session
            .as_ref()
            .filter(|session| session.id == session_id)
            .map(snapshot)
    }
}

fn accept_loop(shared: &Arc<ServerShared>, listener: &TcpListener) {
    for incoming in listener.incoming() {
        if shared.stop.load(Ordering::SeqCst) {
            break;
        }
        let Ok(tcp) = incoming else {
            continue;
        };
        let active = Arc::clone(&shared.active_connections);
        let previous = active.fetch_add(1, Ordering::SeqCst);
        if previous >= MAX_CONNECTIONS {
            active.fetch_sub(1, Ordering::SeqCst);
            drop(tcp);
            continue;
        }
        let connection_shared = Arc::clone(shared);
        let spawned = thread::Builder::new()
            .name("mcl-localsend-conn".to_owned())
            .stack_size(512 * 1024)
            .spawn(move || {
                let _guard = ConnGuard(active);
                handle_connection(&connection_shared, tcp);
            });
        if spawned.is_err() {
            // The connection guard is dropped with the closure; the counter
            // was already incremented, so compensate here.
            shared.active_connections.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

struct ConnGuard(Arc<AtomicUsize>);

impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn watchdog_loop(shared: &Arc<ServerShared>) {
    while !shared.stop.load(Ordering::SeqCst) {
        thread::sleep(Duration::from_millis(50));
        let now = Instant::now();
        let mut state = shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut remove_after = false;
        let mut events: Vec<ServerEvent> = Vec::new();
        if let Some(session) = state.session.as_mut() {
            match session.state {
                SessionState::Pending => {
                    if session.decision.is_none() && now >= session.decision_deadline {
                        session.decision = Some(false);
                        shared.decision_cv.notify_all();
                    }
                }
                SessionState::Active => {
                    if now >= session.idle_deadline {
                        session.state = SessionState::Cancelled;
                        let _ = std::fs::remove_dir_all(&session.temp_dir);
                        let snap = snapshot(session);
                        events.push(ServerEvent::SessionUpdate(snap.clone()));
                        events.push(ServerEvent::SessionRemoved(snap));
                        remove_after = true;
                    }
                }
                SessionState::Done
                    if session
                        .remove_deadline
                        .is_some_and(|deadline| now >= deadline) =>
                {
                    let snap = snapshot(session);
                    let _ = std::fs::remove_dir_all(&session.temp_dir);
                    events.push(ServerEvent::SessionRemoved(snap));
                    remove_after = true;
                }
                _ => {}
            }
        }
        if remove_after {
            state.session = None;
        }
        drop(state);
        for event in events {
            shared.emit(event);
        }
    }
}

fn handle_connection(shared: &Arc<ServerShared>, tcp: TcpStream) {
    let peer = tcp
        .peer_addr()
        .map(|addr| addr.ip().to_string())
        .unwrap_or_else(|_| "unknown".to_owned());
    shared.log(
        "info",
        format!(
            "LocalSend 收到来自 {peer} 的连接（端口 {}）",
            shared.port
        ),
    );
    let _ = tcp.set_nodelay(true);
    let _ = tcp.set_read_timeout(Some(Duration::from_millis(200)));
    let mut first = [0_u8; 1];
    let sniff_deadline = Instant::now() + Duration::from_secs(10);
    let is_tls = loop {
        match tcp.peek(&mut first) {
            Ok(0) => return,
            Ok(_) => break first[0] == 0x16,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) =>
            {
                if Instant::now() >= sniff_deadline || shared.stop.load(Ordering::SeqCst) {
                    return;
                }
            }
            Err(error) => {
                shared.log(
                    "warn",
                    format!("LocalSend 连接 {peer} 读取首字节失败：{error}"),
                );
                return;
            }
        }
    };
    let _ = tcp.set_read_timeout(Some(Duration::from_secs(10)));
    let stream = if is_tls {
        match http::accept_tls(tcp, Arc::clone(&shared.tls_config)) {
            Ok(stream) => stream,
            Err(error) => {
                shared.log(
                    "warn",
                    format!(
                        "LocalSend TLS 握手失败（来自 {peer}）：{error}。请确认手机与电脑时间/网络正常，且中间没有代理拦截。"
                    ),
                );
                return;
            }
        }
    } else {
        ServerStream::Plain(tcp)
    };
    stream.set_read_timeout(Some(Duration::from_secs(60)));
    http::serve_http(stream, &|ctx| handle_request(shared, ctx));
}

fn route_path(raw: &str) -> String {
    let trimmed = raw.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_owned()
    } else {
        trimmed.to_ascii_lowercase()
    }
}

fn handle_request(shared: &Arc<ServerShared>, ctx: &mut RequestCtx) -> Response {
    let path = route_path(&ctx.path);
    let base = API_BASE.to_ascii_lowercase();
    let method = ctx.method.clone();
    let response = route_request(shared, ctx, &path, &base, &method);
    let is_interesting = path == format!("{base}/prepare-upload")
        || path == format!("{base}/register")
        || path == format!("{base}/upload");
    if is_interesting || (path.starts_with(&base) && response.status >= 400) {
        let level = if response.status >= 400 { "warn" } else { "info" };
        shared.log(
            level,
            format!(
                "LocalSend API {method} {} 来自 {} → HTTP {}",
                ctx.path, ctx.peer_ip, response.status
            ),
        );
    }
    response
}

fn route_request(
    shared: &Arc<ServerShared>,
    ctx: &mut RequestCtx,
    path: &str,
    base: &str,
    method: &str,
) -> Response {
    if method == "OPTIONS" {
        return Response::no_content();
    }
    if path == "/" && method == "GET" {
        return Response::text(200, "MILocalConnect · LocalSend v2 compatible");
    }
    if path == format!("{base}/register") && method == "POST" {
        return handle_register(shared, ctx);
    }
    if path == format!("{base}/info") && method == "GET" {
        return Response::json(200, &shared.info());
    }
    if path == format!("{base}/prepare-upload") && method == "POST" {
        return handle_prepare(shared, ctx);
    }
    if path == format!("{base}/upload") && method == "POST" {
        return handle_upload(shared, ctx);
    }
    if path == format!("{base}/cancel") && method == "POST" {
        return handle_cancel(shared, ctx);
    }
    Response::text(404, "Not found")
}

fn handle_register(shared: &Arc<ServerShared>, ctx: &mut RequestCtx) -> Response {
    let body = match ctx.read_full_body(256 * 1024) {
        Ok(body) => body,
        Err(status) => {
            return Response::text(
                status,
                if status == 413 {
                    "Payload too large"
                } else {
                    "Invalid JSON body"
                },
            );
        }
    };
    let parsed: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(_) => return Response::text(400, "Invalid JSON body"),
    };
    let alias_ok = parsed.get("alias").is_some_and(Value::is_string);
    if !parsed.is_object() || !alias_ok {
        return Response::text(400, "Invalid body");
    }
    if let Some(info) = pick_info(&parsed) {
        let ip = normalize_ip(&ctx.peer_ip.to_string());
        let port = if info.port == 0 {
            DEFAULT_PORT
        } else {
            info.port
        };
        shared.emit(ServerEvent::Device(RemoteDevice {
            info: info.clone(),
            ip,
            port,
            protocol: info.protocol.clone(),
        }));
    }
    Response::json(200, &shared.info())
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn parse_size(meta: &Value) -> Option<u64> {
    let value = meta.get("size")?;
    if let Some(number) = value.as_u64() {
        return Some(number);
    }
    if let Some(number) = value.as_f64()
        && number.is_finite()
        && number >= 0.0
        && number.fract() == 0.0
        && number <= 9_007_199_254_740_991.0
    {
        return Some(number as u64);
    }
    None
}

#[allow(clippy::too_many_lines)]
fn handle_prepare(shared: &Arc<ServerShared>, ctx: &mut RequestCtx) -> Response {
    let settings = shared.settings();
    if let Some(pin) = settings.pin.as_deref().filter(|pin| !pin.is_empty()) {
        let supplied = ctx.query_get("pin").unwrap_or("");
        if supplied != pin {
            shared.log(
                "warn",
                format!(
                    "LocalSend 传输请求被拒绝（来自 {}）：PIN 校验失败",
                    ctx.peer_ip
                ),
            );
            return Response::text(401, "PIN required / Invalid PIN");
        }
    }
    let body = match ctx.read_full_body(MAX_JSON_BODY) {
        Ok(body) => body,
        Err(status) => {
            shared.log(
                "warn",
                format!(
                    "LocalSend 传输请求读取失败（来自 {}）：HTTP {status}",
                    ctx.peer_ip
                ),
            );
            return Response::text(
                status,
                if status == 413 {
                    "Payload too large"
                } else {
                    "Invalid JSON body"
                },
            );
        }
    };
    let parsed: Value = if body.is_empty() {
        Value::Null
    } else {
        match serde_json::from_slice(&body) {
            Ok(value) => value,
            Err(error) => {
                shared.log(
                    "warn",
                    format!(
                        "LocalSend 传输请求 JSON 无法解析（来自 {}）：{error}",
                        ctx.peer_ip
                    ),
                );
                return Response::text(400, "Invalid JSON body");
            }
        }
    };
    let info_object = parsed.get("info").filter(|value| value.is_object());
    let files_object = parsed.get("files").and_then(Value::as_object);
    let (Some(_info), Some(files_object)) = (info_object, files_object) else {
        shared.log(
            "warn",
            format!(
                "LocalSend 传输请求格式无效（来自 {}）：缺少 info 或 files 字段",
                ctx.peer_ip
            ),
        );
        return Response::text(400, "Invalid body");
    };
    let entries: Vec<(String, Value)> = files_object
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    if entries.len() > MAX_FILES_PER_SESSION {
        shared.log(
            "warn",
            format!(
                "LocalSend 传输请求被拒绝（来自 {}）：文件数 {} 超过上限",
                ctx.peer_ip,
                entries.len()
            ),
        );
        return Response::text(400, "Too many files");
    }
    if entries.is_empty() {
        shared.log(
            "info",
            format!(
                "LocalSend 预请求来自 {} 但未声明任何文件，已忽略",
                ctx.peer_ip
            ),
        );
        return Response::no_content();
    }

    let mut files: Vec<FileEntry> = Vec::with_capacity(entries.len());
    for (key, meta) in entries {
        if !meta.is_object() {
            return Response::text(400, "Invalid body");
        }
        let id = match meta.get("id").and_then(Value::as_str) {
            Some(id) if !id.is_empty() => id.to_owned(),
            _ => key,
        };
        let Some(raw_file_name) = meta.get("fileName").and_then(Value::as_str) else {
            return Response::text(400, "Invalid body");
        };
        if raw_file_name.is_empty() {
            return Response::text(400, "Invalid body");
        }
        let Some(size) = parse_size(&meta) else {
            return Response::text(400, "Invalid body");
        };
        let file_type = meta
            .get("fileType")
            .and_then(Value::as_str)
            .unwrap_or("application/octet-stream")
            .to_owned();
        let sha256 = meta
            .get("sha256")
            .and_then(Value::as_str)
            .map(str::to_lowercase);
        files.push(FileEntry {
            id,
            file_name: sanitize_file_name(raw_file_name),
            raw_file_name: raw_file_name.to_owned(),
            size,
            file_type,
            sha256,
            token: random_token(16),
            state: FileState::Pending,
            received: 0,
            saved_path: None,
            saved_name: None,
            error: None,
        });
    }

    let sender = pick_info(parsed.get("info").unwrap_or(&Value::Null)).unwrap_or_default();
    let sender_ip = normalize_ip(&ctx.peer_ip.to_string());
    let total_size: u64 = files.iter().map(|file| file.size).sum();

    let session_id;
    let snap_before_wait;
    let deadline;
    let auto_accepted;
    let mut superseded: Option<SessionSnapshot> = None;
    {
        let mut state = shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(existing) = state.session.as_ref() {
            match existing.state {
                SessionState::Active => {
                    shared.log(
                        "warn",
                        format!(
                            "LocalSend 传输请求被拒绝（来自 {}）：已有正在接收的会话（{} 个文件）",
                            ctx.peer_ip,
                            existing.files.len()
                        ),
                    );
                    return Response::text(409, "Blocked by another session");
                }
                SessionState::Pending => {
                    // Phone senders retry by issuing a brand-new prepare-upload
                    // (new session) after a cancel/timeout. Keeping the old
                    // pending request would answer 409 to the very retry the
                    // phone is waiting on. An expired pending request, or one
                    // from the same sender endpoint, is therefore superseded
                    // instead of blocking the new request.
                    let expired = Instant::now() >= existing.decision_deadline;
                    let same_fingerprint = !existing.sender.fingerprint.is_empty()
                        && existing.sender.fingerprint == sender.fingerprint;
                    let same_endpoint = existing.sender_ip == sender_ip
                        && existing.sender.port == sender.port
                        && sender.port != 0;
                    if !expired && !same_fingerprint && !same_endpoint {
                        shared.log(
                            "warn",
                            format!(
                                "LocalSend 传输请求被拒绝（来自 {}）：上一个来自 {} 的请求仍在等待确认",
                                ctx.peer_ip, existing.sender_ip
                            ),
                        );
                        return Response::text(409, "Blocked by another session");
                    }
                    if let Some(mut old) = state.session.take() {
                        old.state = SessionState::Declined;
                        old.decision = Some(false);
                        superseded = Some(snapshot(&old));
                    }
                }
                _ => {}
            }
        }
        session_id = random_token(12);
        deadline = Instant::now() + shared.decision_timeout;
        let mut session = Session {
            id: session_id.clone(),
            state: SessionState::Pending,
            files,
            sender,
            sender_ip,
            created_at_ms: now_ms(),
            total_size,
            temp_dir: shared.temp_root.join(random_token(6)),
            decision: None,
            decision_deadline: deadline,
            idle_deadline: Instant::now(),
            remove_deadline: None,
            last_progress_emit: Instant::now().checked_sub(Duration::from_secs(1)).unwrap(),
        };
        // Quick Save: an auto-accept policy answers the decision immediately,
        // so the sender does not have to wait for the UI poll loop.
        auto_accepted = settings
            .auto_accept
            .as_ref()
            .is_some_and(|decide| decide(&snapshot(&session).sender));
        if auto_accepted {
            session.decision = Some(true);
        }
        snap_before_wait = snapshot(&session);
        state.session = Some(session);
    }
    if let Some(old) = superseded {
        shared.log(
            "info",
            format!(
                "LocalSend 上一个未确认的传输请求来自 {}，已被同一发送方的新请求取代",
                old.sender.ip
            ),
        );
        shared.emit(ServerEvent::SessionRemoved(old));
    }
    if auto_accepted {
        shared.decision_cv.notify_all();
    }
    shared.emit(ServerEvent::Incoming(snap_before_wait));

    let accepted = wait_for_decision(shared, &session_id, deadline);

    if accepted {
        let snap = {
            let mut state = shared
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match state.session.as_mut() {
                Some(session)
                    if session.id == session_id
                        && session.state == SessionState::Pending
                        && session.decision == Some(true) =>
                {
                    session.state = SessionState::Active;
                    session.idle_deadline = Instant::now() + shared.idle_timeout;
                    session.last_progress_emit =
                        Instant::now().checked_sub(Duration::from_secs(1)).unwrap();
                    Some(snapshot(session))
                }
                _ => None,
            }
        };
        if let Some(snap) = snap {
            shared.emit(ServerEvent::SessionUpdate(snap));
            let mut files_response = serde_json::Map::new();
            for (id, token) in file_tokens(shared, &session_id) {
                files_response.insert(id, Value::String(token));
            }
            return Response::json(
                200,
                &json!({ "sessionId": session_id, "files": Value::Object(files_response) }),
            );
        }
        return Response::text(403, "Rejected");
    }

    let removed_snap = {
        let mut state = shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let is_pending = matches!(
            state.session.as_ref(),
            Some(session) if session.id == session_id && session.state == SessionState::Pending
        );
        if is_pending {
            let snap = state.session.as_mut().map(|session| {
                session.state = SessionState::Declined;
                snapshot(session)
            });
            state.session = None;
            snap
        } else {
            None
        }
    };
    if let Some(snap) = removed_snap {
        shared.emit(ServerEvent::SessionRemoved(snap));
    }
    Response::text(403, "Rejected")
}

fn wait_for_decision(shared: &Arc<ServerShared>, session_id: &str, deadline: Instant) -> bool {
    loop {
        let mut state = shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let ready = match state.session.as_ref() {
            Some(session) if session.id == session_id => session.decision,
            _ => Some(false),
        };
        if let Some(decision) = ready {
            return decision;
        }
        if Instant::now() >= deadline || shared.stop.load(Ordering::SeqCst) {
            if let Some(session) = state.session.as_mut()
                && session.id == session_id
                && session.decision.is_none()
            {
                session.decision = Some(false);
            }
            return false;
        }
        let (guard, _timeout) = shared
            .decision_cv
            .wait_timeout(state, Duration::from_millis(100))
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        drop(guard);
    }
}

fn file_tokens(shared: &Arc<ServerShared>, session_id: &str) -> Vec<(String, String)> {
    let state = shared
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match state.session.as_ref() {
        Some(session) if session.id == session_id => session
            .files
            .iter()
            .map(|file| (file.id.clone(), file.token.clone()))
            .collect(),
        _ => Vec::new(),
    }
}

#[allow(clippy::too_many_lines)]
fn handle_upload(shared: &Arc<ServerShared>, ctx: &mut RequestCtx) -> Response {
    let session_id = ctx.query_get("sessionId").unwrap_or("").to_owned();
    let file_id = ctx.query_get("fileId").unwrap_or("").to_owned();
    let token = ctx.query_get("token").unwrap_or("").to_owned();
    if session_id.is_empty() || file_id.is_empty() || token.is_empty() {
        return Response::text(400, "Missing parameters");
    }
    let ip = normalize_ip(&ctx.peer_ip.to_string());

    let download_dir: PathBuf;
    let temp_dir: PathBuf;
    {
        let mut state = shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(session) = state.session.as_mut() else {
            return Response::text(403, "Invalid token or IP address");
        };
        if session.id != session_id {
            return Response::text(403, "Invalid token or IP address");
        }
        if session.state == SessionState::Pending {
            return Response::text(409, "Blocked by another session");
        }
        if session.state != SessionState::Active || session.sender_ip != ip {
            return Response::text(403, "Invalid token or IP address");
        }
        let Some(position) = session.files.iter().position(|file| {
            file.id == file_id && file.token == token && file.state == FileState::Pending
        }) else {
            return Response::text(403, "Invalid token or IP address");
        };
        session.idle_deadline = Instant::now() + shared.idle_timeout;
        download_dir = shared.settings().download_dir;
        if download_dir.as_os_str().is_empty() {
            return Response::text(500, "Unknown error by receiver");
        }
        temp_dir = session.temp_dir.clone();
        let file = &mut session.files[position];
        file.state = FileState::Uploading;
        file.received = 0;
        file.error = None;
        shared.maybe_emit_progress(session, true);
    }

    if std::fs::create_dir_all(&temp_dir).is_err() {
        finish_upload_failure(shared, &session_id, &file_id, "Unknown error by receiver");
        return Response::text(500, "Unknown error by receiver");
    }
    let temp_path = temp_dir.join(format!("{}.part", random_token(8)));
    let mut hash = Sha256::new();
    let mut received = 0_u64;
    let io_result: std::io::Result<()> = (|| {
        let mut out = std::fs::File::create(&temp_path)?;
        let mut buffer = vec![0_u8; 64 * 1024];
        loop {
            while shared.paused.load(Ordering::SeqCst) {
                if shared.stop.load(Ordering::SeqCst) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "receiver stopped",
                    ));
                }
                let active = {
                    let mut state = shared
                        .state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    state.session.as_mut().is_some_and(|session| {
                        if session.id == session_id && session.state == SessionState::Active {
                            session.idle_deadline = Instant::now() + shared.idle_timeout;
                            true
                        } else {
                            false
                        }
                    })
                };
                if !active {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "session ended",
                    ));
                }
                thread::sleep(Duration::from_millis(20));
            }
            let read = ctx.read_body_chunk(&mut buffer)?;
            if read == 0 {
                break;
            }
            out.write_all(&buffer[..read])?;
            hash.update(&buffer[..read]);
            received += read as u64;
            let mut state = shared
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(session) = state.session.as_mut()
                && session.id == session_id
                && let Some(file) = session.files.iter_mut().find(|file| file.id == file_id)
            {
                file.received = received.min(file.size);
                shared.maybe_emit_progress(session, false);
            }
        }
        out.flush()
    })();
    if io_result.is_err() {
        let _ = std::fs::remove_file(&temp_path);
        finish_upload_failure(shared, &session_id, &file_id, "aborted");
        return Response::text(500, "Unknown error by receiver");
    }

    let digest = hex_encode(&hash.finalize());
    let (expected_size, expected_sha) = {
        let state = shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(file) = state
            .session
            .as_ref()
            .filter(|session| session.id == session_id)
            .and_then(|session| session.files.iter().find(|file| file.id == file_id))
        {
            (file.size, file.sha256.clone())
        } else {
            let _ = std::fs::remove_file(&temp_path);
            return Response::text(403, "Invalid token or IP address");
        }
    };
    if received != expected_size {
        let _ = std::fs::remove_file(&temp_path);
        finish_upload_failure(shared, &session_id, &file_id, "Size mismatch");
        return Response::text(422, "Size mismatch");
    }
    if shared.settings().verify_checksums
        && let Some(sha) = expected_sha
        && digest != sha
    {
        let _ = std::fs::remove_file(&temp_path);
        finish_upload_failure(shared, &session_id, &file_id, "Checksum mismatch (sha256)");
        return Response::text(422, "Checksum mismatch (sha256)");
    }

    let destination: PathBuf;
    {
        let mut state = shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(raw_name) = state
            .session
            .as_ref()
            .filter(|session| session.id == session_id)
            .and_then(|session| session.files.iter().find(|file| file.id == file_id))
            .map(|file| file.raw_file_name.clone())
        else {
            let _ = std::fs::remove_file(&temp_path);
            return Response::text(403, "Invalid token or IP address");
        };
        if std::fs::create_dir_all(&download_dir).is_err() {
            drop(state);
            let _ = std::fs::remove_file(&temp_path);
            finish_upload_failure(shared, &session_id, &file_id, "Unknown error by receiver");
            return Response::text(500, "Unknown error by receiver");
        }
        let sanitized = sanitize_file_name(&raw_name);
        let candidate = unique_destination(&download_dir, &sanitized, &state.reserved_paths);
        state
            .reserved_paths
            .insert(candidate.to_string_lossy().to_lowercase());
        destination = candidate;
    }
    if move_file(&temp_path, &destination).is_err() {
        let _ = std::fs::remove_file(&temp_path);
        finish_upload_failure(shared, &session_id, &file_id, "Unknown error by receiver");
        return Response::text(500, "Unknown error by receiver");
    }

    let saved_name = destination
        .file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
    let mut done_snapshot: Option<SessionSnapshot> = None;
    {
        let mut state = shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(session) = state.session.as_mut()
            && session.id == session_id
        {
            if let Some(file) = session.files.iter_mut().find(|file| file.id == file_id) {
                file.saved_path = Some(destination.to_string_lossy().into_owned());
                file.saved_name = Some(saved_name);
                file.state = FileState::Done;
                file.received = file.size;
                file.error = None;
            }
            session.idle_deadline = Instant::now() + shared.idle_timeout;
            if session
                .files
                .iter()
                .all(|file| file.state == FileState::Done)
            {
                session.state = SessionState::Done;
                session.remove_deadline = Some(Instant::now() + shared.retention);
                let _ = std::fs::remove_dir_all(&session.temp_dir);
                done_snapshot = Some(snapshot(session));
            }
            shared.maybe_emit_progress(session, true);
        }
    }
    if let Some(snap) = done_snapshot {
        shared.emit(ServerEvent::SessionDone(snap.clone()));
        shared.emit(ServerEvent::SessionUpdate(snap));
    }
    Response::text(200, "")
}

fn finish_upload_failure(
    shared: &Arc<ServerShared>,
    session_id: &str,
    file_id: &str,
    message: &str,
) {
    let mut state = shared
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(session) = state.session.as_mut()
        && session.id == session_id
    {
        if let Some(file) = session.files.iter_mut().find(|file| file.id == file_id)
            && file.state != FileState::Done
        {
            file.state = FileState::Pending;
            file.received = 0;
            file.error = Some(message.to_owned());
        }
        shared.maybe_emit_progress(session, true);
    }
}

fn move_file(source: &Path, destination: &Path) -> std::io::Result<()> {
    if let Ok(()) = std::fs::rename(source, destination) {
        Ok(())
    } else {
        std::fs::copy(source, destination)?;
        let _ = std::fs::remove_file(source);
        Ok(())
    }
}

fn handle_cancel(shared: &Arc<ServerShared>, ctx: &mut RequestCtx) -> Response {
    let session_id = ctx.query_get("sessionId").map(str::to_owned);
    let mut events: Vec<ServerEvent> = Vec::new();
    {
        let mut state = shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let matches = match (&session_id, state.session.as_ref()) {
            (Some(id), Some(session)) => &session.id == id,
            _ => false,
        };
        if matches {
            let pending = state
                .session
                .as_ref()
                .is_some_and(|session| session.state == SessionState::Pending);
            if pending {
                if let Some(session) = state.session.as_mut()
                    && session.decision.is_none()
                {
                    session.decision = Some(false);
                }
                shared.decision_cv.notify_all();
            } else {
                let active = state
                    .session
                    .as_ref()
                    .is_some_and(|session| session.state == SessionState::Active);
                if active && let Some(session) = state.session.as_mut() {
                    session.state = SessionState::Cancelled;
                    let _ = std::fs::remove_dir_all(&session.temp_dir);
                    let snap = snapshot(session);
                    events.push(ServerEvent::SessionUpdate(snap.clone()));
                    events.push(ServerEvent::SessionRemoved(snap));
                    state.session = None;
                }
            }
        }
    }
    for event in events {
        shared.emit(event);
    }
    Response::empty(200)
}

/// Returns `port` unless it is zero, in which case the default port is used.
#[must_use]
pub const fn default_port_if_zero(port: u16) -> u16 {
    if port == 0 { DEFAULT_PORT } else { port }
}

#[allow(dead_code)]
fn _unused_addr(_address: SocketAddr) {}
