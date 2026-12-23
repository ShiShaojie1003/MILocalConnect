//! `LocalSend` v2 discovery over UDP multicast (`224.0.0.167:53317`) with
//! reciprocal HTTP(S) `/register` replies and manual address probing.

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use crate::http::{self, BodySource, CancelToken, ClientRequest};
use crate::identity::Identity;
use crate::netinfo::local_ipv4_interfaces;
use crate::protocol::{API_BASE, DEFAULT_PORT, MULTICAST_ADDRESS, RemoteDevice, pick_info};

const ANNOUNCE_INTERVAL: Duration = Duration::from_secs(30);
const ANNOUNCE_BURST_COUNT: usize = 3;
const ANNOUNCE_BURST_GAP: Duration = Duration::from_millis(180);
const REPLY_THROTTLE: Duration = Duration::from_millis(1200);

/// Events emitted by the discovery worker.
#[derive(Clone, Debug)]
pub enum DiscoveryEvent {
    /// A peer was found through multicast, `/register` or a manual probe.
    Device(RemoteDevice),
}

struct DiscoveryShared {
    identity: Identity,
    socket: Arc<UdpSocket>,
    events: Sender<DiscoveryEvent>,
    info: Value,
    stop: AtomicBool,
    announcing: AtomicBool,
    announce_lock: Mutex<()>,
    reply_gate: Mutex<HashMap<String, Instant>>,
}

/// Handle to a running discovery worker.
pub struct Discovery {
    shared: Arc<DiscoveryShared>,
    recv_thread: Option<JoinHandle<()>>,
    announce_thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for Discovery {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Discovery")
            .field("info", &self.shared.info)
            .finish_non_exhaustive()
    }
}

impl Discovery {
    /// Binds the discovery socket, joins the multicast group and starts the
    /// receive / announce workers.
    pub fn start(
        identity: Identity,
        info: Value,
        port: u16,
        events: Sender<DiscoveryEvent>,
    ) -> Result<Self, String> {
        let (socket, _bound) = bind_udp(port)?;
        let shared = Arc::new(DiscoveryShared {
            identity,
            socket: Arc::new(socket),
            events,
            info,
            stop: AtomicBool::new(false),
            announcing: AtomicBool::new(false),
            announce_lock: Mutex::new(()),
            reply_gate: Mutex::new(HashMap::new()),
        });

        let recv_shared = Arc::clone(&shared);
        let recv_thread = thread::Builder::new()
            .name("mcl-localsend-recv".to_owned())
            .spawn(move || recv_loop(&recv_shared))
            .map_err(|error| error.to_string())?;
        let announce_shared = Arc::clone(&shared);
        let announce_thread = thread::Builder::new()
            .name("mcl-localsend-ann".to_owned())
            .spawn(move || announce_loop(&announce_shared))
            .map_err(|error| error.to_string())?;

        Ok(Self {
            shared,
            recv_thread: Some(recv_thread),
            announce_thread: Some(announce_thread),
        })
    }

    /// Sends a short multicast announcement burst (non-blocking).
    pub fn announce(&self) {
        if self.shared.announcing.swap(true, Ordering::SeqCst) {
            return;
        }
        let shared = Arc::clone(&self.shared);
        let spawned = thread::Builder::new()
            .name("mcl-localsend-burst".to_owned())
            .spawn(move || {
                announce_burst(&shared);
                shared.announcing.store(false, Ordering::SeqCst);
            });
        if spawned.is_err() {
            self.shared.announcing.store(false, Ordering::SeqCst);
            announce_once(&self.shared);
        }
    }

    /// Returns a cloneable handle for blocking manual probes.
    #[must_use]
    pub fn probe_handle(&self) -> ProbeHandle {
        ProbeHandle {
            shared: Arc::clone(&self.shared),
        }
    }

    /// Stops the background threads.
    pub fn stop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.recv_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.announce_thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for Discovery {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Cloneable handle for probing a manual `ip:port` address.
#[derive(Clone)]
pub struct ProbeHandle {
    shared: Arc<DiscoveryShared>,
}

impl ProbeHandle {
    /// Probes `ip:port` with HTTPS first, then plain HTTP. Emits a
    /// [`DiscoveryEvent::Device`] on success and returns whether it worked.
    #[must_use]
    pub fn probe(&self, ip: &str, port: u16) -> bool {
        let port = if port == 0 { DEFAULT_PORT } else { port };
        post_register(&self.shared, ip, port, "https", Duration::from_secs(3))
            || post_register(&self.shared, ip, port, "http", Duration::from_secs(3))
    }
}

fn bind_udp(preferred: u16) -> Result<(UdpSocket, u16), String> {
    let try_bind = |port: u16| -> Result<(UdpSocket, u16), String> {
        let socket = socket2::Socket::new(
            socket2::Domain::IPV4,
            socket2::Type::DGRAM,
            Some(socket2::Protocol::UDP),
        )
        .map_err(|error| format!("创建 UDP 套接字失败：{error}"))?;
        let _ = socket.set_reuse_address(true);
        let address: SocketAddr = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port).into();
        socket
            .bind(&socket2::SockAddr::from(address))
            .map_err(|error| format!("绑定 UDP 端口 {port} 失败：{error}"))?;
        let _ = socket.set_multicast_ttl_v4(2);
        let _ = socket.set_multicast_loop_v4(true);
        let _ = socket.set_broadcast(true);
        let multicast = MULTICAST_ADDRESS
            .parse::<Ipv4Addr>()
            .unwrap_or(Ipv4Addr::new(224, 0, 0, 167));
        let _ = socket.join_multicast_v4(&multicast, &Ipv4Addr::UNSPECIFIED);
        for ip in local_ipv4_interfaces() {
            if let Ok(interface) = ip.parse::<Ipv4Addr>() {
                let _ = socket.join_multicast_v4(&multicast, &interface);
            }
        }
        let std_socket: UdpSocket = socket.into();
        let _ = std_socket.set_read_timeout(Some(Duration::from_millis(200)));
        let bound = std_socket
            .local_addr()
            .map_or(port, |address| address.port());
        Ok((std_socket, bound))
    };
    try_bind(preferred).or_else(|_| try_bind(0))
}

fn announce_payload(shared: &DiscoveryShared, announce: bool) -> Option<Vec<u8>> {
    let mut message = match &shared.info {
        Value::Object(map) => map.clone(),
        _ => Map::new(),
    };
    message.insert("announce".to_owned(), json!(announce));
    serde_json::to_vec(&Value::Object(message)).ok()
}

fn send_announce(shared: &DiscoveryShared, payload: &[u8]) {
    let _guard = shared
        .announce_lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let multicast = MULTICAST_ADDRESS
        .parse::<Ipv4Addr>()
        .unwrap_or(Ipv4Addr::new(224, 0, 0, 167));
    let target = SocketAddrV4::new(multicast, DEFAULT_PORT);
    let socket = socket2::SockRef::from(shared.socket.as_ref());
    let _ = socket.set_multicast_ttl_v4(2);
    let _ = socket.set_multicast_loop_v4(true);
    let _ = socket.set_broadcast(true);
    let mut sent = 0_usize;
    for ip in local_ipv4_interfaces() {
        let Ok(local) = ip.parse::<Ipv4Addr>() else {
            continue;
        };
        if socket.set_multicast_if_v4(&local).is_ok()
            && shared.socket.send_to(payload, target).is_ok()
        {
            sent += 1;
        }
    }
    if sent == 0 {
        let _ = shared.socket.send_to(payload, target);
    }
    let broadcast = SocketAddrV4::new(Ipv4Addr::BROADCAST, DEFAULT_PORT);
    let _ = shared.socket.send_to(payload, broadcast);
}

fn announce_once(shared: &DiscoveryShared) {
    if let Some(payload) = announce_payload(shared, true) {
        send_announce(shared, &payload);
    }
}

fn announce_burst(shared: &DiscoveryShared) {
    for index in 0..ANNOUNCE_BURST_COUNT {
        if shared.stop.load(Ordering::SeqCst) {
            break;
        }
        announce_once(shared);
        if index + 1 < ANNOUNCE_BURST_COUNT {
            thread::sleep(ANNOUNCE_BURST_GAP);
        }
    }
}

fn announce_loop(shared: &Arc<DiscoveryShared>) {
    let mut elapsed = ANNOUNCE_INTERVAL;
    while !shared.stop.load(Ordering::SeqCst) {
        if elapsed >= ANNOUNCE_INTERVAL {
            announce_once(shared);
            elapsed = Duration::ZERO;
        }
        thread::sleep(Duration::from_millis(100));
        elapsed += Duration::from_millis(100);
    }
}

fn recv_loop(shared: &Arc<DiscoveryShared>) {
    let mut buffer = vec![0_u8; 64 * 1024];
    while !shared.stop.load(Ordering::SeqCst) {
        match shared.socket.recv_from(&mut buffer) {
            Ok((length, source)) => handle_packet(shared, &buffer[..length], source),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) => {}
            Err(_) => thread::sleep(Duration::from_millis(20)),
        }
    }
}

/// Parses and validates a discovery datagram: returns the descriptor and the
/// `announce` flag, or `None` when the payload is not a `LocalSend` message.
#[must_use]
pub fn parse_message(text: &str) -> Option<(crate::protocol::DeviceInfo, bool)> {
    let message: Value = serde_json::from_str(text).ok()?;
    if !message.is_object() {
        return None;
    }
    let alias_ok = message.get("alias").is_some_and(Value::is_string);
    let version_ok = message.get("version").is_some_and(Value::is_string);
    if !alias_ok || !version_ok {
        return None;
    }
    let info = pick_info(&message)?;
    let announce = message
        .get("announce")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Some((info, announce))
}

fn handle_packet(shared: &Arc<DiscoveryShared>, data: &[u8], source: SocketAddr) {
    let text = String::from_utf8_lossy(data);
    let Some((info, announce)) = parse_message(&text) else {
        return;
    };
    let my_fingerprint = shared
        .info
        .get("fingerprint")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !info.fingerprint.is_empty() && info.fingerprint.eq_ignore_ascii_case(my_fingerprint) {
        return;
    }
    let port = if info.port == 0 {
        DEFAULT_PORT
    } else {
        info.port
    };
    let ip = source.ip().to_string();
    let _ = shared.events.send(DiscoveryEvent::Device(RemoteDevice {
        protocol: info.protocol.clone(),
        info: info.clone(),
        ip: ip.clone(),
        port,
    }));
    if announce && should_reply(shared, &ip, port, &info.protocol) {
        if let Some(payload) = announce_payload(shared, false) {
            let _ = shared.socket.send_to(&payload, source);
        }
        let reply_shared = Arc::clone(shared);
        let _ = thread::Builder::new()
            .name("mcl-localsend-reply".to_owned())
            .spawn(move || {
                let _ = post_register(
                    &reply_shared,
                    &ip,
                    port,
                    &info.protocol,
                    Duration::from_secs(3),
                );
            });
    }
}

fn should_reply(shared: &DiscoveryShared, ip: &str, port: u16, protocol: &str) -> bool {
    let key = format!("{ip}:{port}:{protocol}");
    let now = Instant::now();
    let mut gate = shared
        .reply_gate
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(previous) = gate.get(&key)
        && now.duration_since(*previous) < REPLY_THROTTLE
    {
        return false;
    }
    if gate.len() >= 64 {
        gate.retain(|_, stamp| now.duration_since(*stamp) < Duration::from_secs(30));
    }
    gate.insert(key, now);
    true
}

/// POSTs this device's descriptor to the peer's `/register` endpoint. The
/// peer's TLS certificate is verified against the identity it returns.
fn post_register(
    shared: &Arc<DiscoveryShared>,
    ip: &str,
    port: u16,
    protocol: &str,
    timeout: Duration,
) -> bool {
    let mut body = match &shared.info {
        Value::Object(map) => map.clone(),
        _ => Map::new(),
    };
    if let Some(my_port) = shared.info.get("port").and_then(Value::as_u64) {
        body.insert("port".to_owned(), json!(my_port));
    }
    let Ok(payload) = serde_json::to_vec(&Value::Object(body)) else {
        return false;
    };
    let path = format!("{API_BASE}/register");
    let headers = [("Content-Type", "application/json")];
    let captured = Arc::new(Mutex::new(None));
    let request = ClientRequest {
        protocol,
        ip,
        port,
        method: "POST",
        path_and_query: &path,
        headers: &headers,
        body: BodySource::Bytes(&payload),
        timeout,
        identity: Some(&shared.identity),
        expected_fingerprint: None,
        captured_fingerprint: Some(Arc::clone(&captured)),
        cancel: None,
        max_response: 1024 * 1024,
        on_progress: None,
    };
    let Ok(response) = http::request(&request) else {
        return false;
    };
    if response.status != 200 {
        return false;
    }
    let Some(json) = response.json() else {
        return false;
    };
    let alias_ok = json.get("alias").is_some_and(Value::is_string);
    if !alias_ok {
        return false;
    }
    let Some(peer) = pick_info(&json) else {
        return false;
    };
    // First contact: compare the peer's claimed fingerprint with the
    // certificate it presented during this TLS handshake.
    let observed = captured.lock().ok().and_then(|slot| slot.clone());
    if let Some(observed) = observed
        && !peer.fingerprint.is_empty()
        && !peer.fingerprint.eq_ignore_ascii_case(&observed)
    {
        return false;
    }
    let _ = shared.events.send(DiscoveryEvent::Device(RemoteDevice {
        info: peer,
        ip: ip.to_owned(),
        port,
        protocol: protocol.to_owned(),
    }));
    true
}

#[allow(dead_code)]
fn _keep_cancel(_: &CancelToken) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_message_validates_announcements() {
        let ok = parse_message(
            r#"{"alias":"Mi 15","version":"2.2","fingerprint":"f","port":53317,"protocol":"https","announce":true,"deviceType":"mobile"}"#,
        )
        .unwrap();
        assert_eq!(ok.0.alias, "Mi 15");
        assert_eq!(ok.0.device_type, "mobile");
        assert!(ok.1);
        assert!(parse_message("not json").is_none());
        assert!(parse_message(r#"{"version":"2.1"}"#).is_none());
        assert!(parse_message(r#"{"alias":"x"}"#).is_none());
        let non_announce = parse_message(r#"{"alias":"x","version":"2.0"}"#).unwrap();
        assert!(!non_announce.1);
    }
}
