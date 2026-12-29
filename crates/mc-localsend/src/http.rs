//! Minimal blocking HTTP/1.1 server and client for `LocalSend` v2.
//!
//! The server sniffs TLS on the accepted socket (first byte `0x16`), supports
//! fixed-length and chunked request bodies, and closes each connection after
//! one response. The client supports plain HTTP and HTTPS with certificate
//! fingerprint pinning, streamed file uploads, cooperative cancellation and
//! progress callbacks.

use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, SocketAddrV4, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use crate::identity::Identity;
use crate::tls::CapturedFingerprint;

/// Maximum accepted HTTP header block, in bytes.
pub const MAX_HEADER_BYTES: usize = 64 * 1024;

#[derive(Debug, Default)]
struct CancelInner {
    cancelled: AtomicBool,
    paused: Mutex<bool>,
    resume: Condvar,
    streams: Mutex<Vec<TcpStream>>,
}

/// Cooperative cancellation token that also shuts down registered sockets.
#[derive(Clone, Debug, Default)]
pub struct CancelToken {
    inner: Arc<CancelInner>,
}

/// Removes a socket registration when dropped.
pub struct CancelRegistration {
    inner: Arc<CancelInner>,
    local: Option<SocketAddr>,
}

impl Drop for CancelRegistration {
    fn drop(&mut self) {
        if let Some(local) = self.local
            && let Ok(mut list) = self.inner.streams.lock()
        {
            list.retain(|stream| stream.local_addr().ok() != Some(local));
        }
    }
}

impl CancelToken {
    /// Creates a fresh, uncancelled token.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns whether cancellation was requested.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::SeqCst)
    }

    /// Flags the token and shuts down every registered socket to wake I/O.
    pub fn cancel(&self) {
        self.inner.cancelled.store(true, Ordering::SeqCst);
        if let Ok(mut paused) = self.inner.paused.lock() {
            *paused = false;
            self.inner.resume.notify_all();
        }
        if let Ok(list) = self.inner.streams.lock() {
            for stream in list.iter() {
                let _ = stream.shutdown(Shutdown::Both);
            }
        }
    }

    /// Pauses progress between upload chunks without dropping the socket.
    pub fn pause(&self) {
        if let Ok(mut paused) = self.inner.paused.lock() {
            *paused = true;
        }
    }

    /// Resumes a paused transfer.
    pub fn resume(&self) {
        if let Ok(mut paused) = self.inner.paused.lock() {
            *paused = false;
            self.inner.resume.notify_all();
        }
    }

    /// Whether the transfer is currently paused.
    #[must_use]
    pub fn is_paused(&self) -> bool {
        self.inner
            .paused
            .lock()
            .map_or(false, |paused| *paused)
    }

    /// Blocks while paused. Returns `false` when cancellation was requested.
    #[must_use]
    pub fn wait_if_paused(&self) -> bool {
        if self.is_cancelled() {
            return false;
        }
        let mut paused = match self.inner.paused.lock() {
            Ok(paused) => paused,
            Err(poisoned) => poisoned.into_inner(),
        };
        while *paused && !self.is_cancelled() {
            paused = match self.inner.resume.wait(paused) {
                Ok(paused) => paused,
                Err(poisoned) => poisoned.into_inner(),
            };
        }
        !self.is_cancelled()
    }

    /// Registers a socket so [`Self::cancel`] can interrupt blocking reads.
    #[must_use]
    pub fn register(&self, stream: &TcpStream) -> CancelRegistration {
        let cloned = stream.try_clone().ok();
        let local = cloned.as_ref().and_then(|socket| socket.local_addr().ok());
        if let Some(socket) = &cloned {
            if let Ok(duplicate) = socket.try_clone()
                && let Ok(mut list) = self.inner.streams.lock()
            {
                list.push(duplicate);
            }
            if self.is_cancelled() {
                let _ = socket.shutdown(Shutdown::Both);
            }
        }
        CancelRegistration {
            inner: Arc::clone(&self.inner),
            local,
        }
    }
}

fn status_text(code: u16) -> &'static str {
    match code {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Payload Too Large",
        422 => "Unprocessable Entity",
        429 => "Too Many Requests",
        _ => "Internal Server Error",
    }
}

fn read_http_line<R: BufRead>(reader: &mut R, max: usize) -> std::io::Result<Option<Vec<u8>>> {
    let mut out: Vec<u8> = Vec::new();
    loop {
        let buffer = match reader.fill_buf() {
            Ok(buffer) => buffer,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if buffer.is_empty() {
            if out.is_empty() {
                return Ok(None);
            }
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "line truncated",
            ));
        }
        if let Some(position) = buffer.iter().position(|&byte| byte == b'\n') {
            out.extend_from_slice(&buffer[..position]);
            reader.consume(position + 1);
            if out.last() == Some(&b'\r') {
                out.pop();
            }
            if out.len() > max {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "line too long",
                ));
            }
            return Ok(Some(out));
        }
        let len = buffer.len();
        if out.len() + len > max {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "line too long",
            ));
        }
        out.extend_from_slice(buffer);
        reader.consume(len);
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0_usize;
    while index < bytes.len() {
        match bytes[index] {
            b'%' if index + 2 < bytes.len() => {
                let hi = (bytes[index + 1] as char).to_digit(16);
                let lo = (bytes[index + 2] as char).to_digit(16);
                if let (Some(high), Some(low)) = (hi, lo) {
                    out.push(u8::try_from(high * 16 + low).unwrap_or(0));
                    index += 3;
                } else {
                    out.push(b'%');
                    index += 1;
                }
            }
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_query(query: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        out.push((percent_decode(key), percent_decode(value)));
    }
    out
}

/// Server-side connection that is either plain TCP or TLS over TCP.
pub enum ServerStream {
    /// Unencrypted stream.
    Plain(TcpStream),
    /// TLS stream.
    Tls(Box<rustls::StreamOwned<rustls::ServerConnection, TcpStream>>),
}

impl Read for ServerStream {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(stream) => stream.read(buffer),
            Self::Tls(stream) => stream.read(buffer),
        }
    }
}

impl Write for ServerStream {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(stream) => stream.write(buffer),
            Self::Tls(stream) => stream.write(buffer),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Plain(stream) => stream.flush(),
            Self::Tls(stream) => stream.flush(),
        }
    }
}

impl ServerStream {
    /// Underlying TCP stream.
    #[must_use]
    pub fn tcp(&self) -> &TcpStream {
        match self {
            Self::Plain(stream) => stream,
            Self::Tls(stream) => &stream.sock,
        }
    }

    /// Whether the stream uses TLS.
    #[must_use]
    pub fn is_tls(&self) -> bool {
        matches!(self, Self::Tls(_))
    }

    /// Peer IPv4 address, or `0.0.0.0` when unavailable.
    #[must_use]
    pub fn peer_ip(&self) -> Ipv4Addr {
        match self.tcp().peer_addr() {
            Ok(SocketAddr::V4(address)) => *address.ip(),
            _ => Ipv4Addr::UNSPECIFIED,
        }
    }

    /// Sets or clears the read timeout.
    pub fn set_read_timeout(&self, timeout: Option<Duration>) {
        let _ = self.tcp().set_read_timeout(timeout);
    }
}

/// Performs the server-side TLS handshake on an accepted TCP stream.
pub fn accept_tls(
    tcp: TcpStream,
    config: Arc<rustls::ServerConfig>,
) -> Result<ServerStream, String> {
    let _ = tcp.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = tcp.set_write_timeout(Some(Duration::from_secs(10)));
    let mut connection = rustls::ServerConnection::new(config)
        .map_err(|error| format!("TLS 初始化失败：{error}"))?;
    let mut socket = tcp;
    while connection.is_handshaking() {
        connection
            .complete_io(&mut socket)
            .map_err(|error| format!("TLS 握手失败：{error}"))?;
    }
    let _ = socket.set_read_timeout(Some(Duration::from_secs(60)));
    let _ = socket.set_write_timeout(Some(Duration::from_secs(60)));
    Ok(ServerStream::Tls(Box::new(rustls::StreamOwned::new(
        connection, socket,
    ))))
}

/// A parsed incoming HTTP request with a streaming body reader.
#[allow(clippy::struct_excessive_bools)]
pub struct RequestCtx<'a> {
    /// Uppercase HTTP method.
    pub method: String,
    /// Request target.
    pub target: String,
    /// Lowercased path without query string.
    pub path: String,
    /// Decoded query pairs.
    pub query: Vec<(String, String)>,
    /// Lowercased header names and values.
    pub headers: Vec<(String, String)>,
    /// Declared `Content-Length` (0 for chunked bodies).
    pub body_length: u64,
    /// Peer IPv4 address.
    pub peer_ip: Ipv4Addr,
    /// Whether the connection uses TLS.
    pub is_tls: bool,
    /// Whether the client requested keep-alive (connections still close).
    pub keep_alive: bool,
    reader: &'a mut BufReader<ServerStream>,
    body_read: u64,
    /// Whether `Expect: 100-continue` was requested.
    pub expect_continue: bool,
    chunked: bool,
    chunk_rem: u64,
    chunk_crlf: bool,
    chunk_finished: bool,
}

impl RequestCtx<'_> {
    /// First query value matching `key`.
    #[must_use]
    pub fn query_get(&self, key: &str) -> Option<&str> {
        self.query
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    }

    /// First header value matching `name` (case-insensitive).
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn body_remaining(&self) -> u64 {
        if self.chunked {
            if self.chunk_finished { 0 } else { u64::MAX }
        } else {
            self.body_length.saturating_sub(self.body_read)
        }
    }

    /// Reads up to `buffer.len()` body bytes; returns 0 once the body ends.
    pub fn read_body_chunk(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if self.chunked {
            return self.read_chunked_body(buffer);
        }
        let remaining = self.body_remaining();
        if remaining == 0 {
            return Ok(0);
        }
        let max = usize::try_from(remaining)
            .unwrap_or(usize::MAX)
            .min(buffer.len());
        let read = self.reader.read(&mut buffer[..max])?;
        if read == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "请求体提前结束",
            ));
        }
        self.body_read += read as u64;
        Ok(read)
    }

    fn read_chunked_body(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        match self.read_chunked_inner(buffer) {
            Ok(read) => Ok(read),
            Err(error) => {
                self.chunk_finished = true;
                self.chunk_rem = 0;
                self.chunk_crlf = false;
                Err(error)
            }
        }
    }

    #[allow(clippy::never_loop)]
    fn read_chunked_inner(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        loop {
            if self.chunk_finished {
                return Ok(0);
            }
            if self.chunk_crlf {
                let mut crlf = [0_u8; 2];
                self.reader.read_exact(&mut crlf)?;
                if &crlf != b"\r\n" {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "chunked 数据块缺少 CRLF",
                    ));
                }
                self.chunk_crlf = false;
            }
            if self.chunk_rem == 0 {
                let line = read_http_line(&mut *self.reader, 8 * 1024)?.ok_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "缺少 chunk 长度行")
                })?;
                let text = String::from_utf8_lossy(&line);
                let hex = text.split(';').next().unwrap_or("").trim();
                let size = u64::from_str_radix(hex, 16).map_err(|_| {
                    std::io::Error::new(std::io::ErrorKind::InvalidData, "chunk 长度无效")
                })?;
                if size == 0 {
                    loop {
                        match read_http_line(&mut *self.reader, 8 * 1024)? {
                            Some(line) if !line.is_empty() => {}
                            _ => break,
                        }
                    }
                    self.chunk_finished = true;
                    return Ok(0);
                }
                self.chunk_rem = size;
            }
            let max = usize::try_from(self.chunk_rem)
                .unwrap_or(usize::MAX)
                .min(buffer.len());
            let read = self.reader.read(&mut buffer[..max])?;
            if read == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "chunked 请求体提前结束",
                ));
            }
            self.chunk_rem -= read as u64;
            self.body_read += read as u64;
            if self.chunk_rem == 0 {
                self.chunk_crlf = true;
            }
            return Ok(read);
        }
    }

    /// Discards unread body bytes (best effort).
    pub fn drain_body(&mut self) {
        let mut buffer = [0_u8; 16 * 1024];
        while self.body_remaining() > 0 {
            match self.read_body_chunk(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
    }

    /// Reads the whole body bounded by `limit`, returning 413 or 400 on error.
    pub fn read_full_body(&mut self, limit: usize) -> Result<Vec<u8>, u16> {
        if !self.chunked && self.body_length > limit as u64 {
            self.drain_body();
            return Err(413);
        }
        let mut out = if self.chunked {
            Vec::new()
        } else {
            Vec::with_capacity(usize::try_from(self.body_length).unwrap_or(usize::MAX))
        };
        let mut buffer = vec![0_u8; 32 * 1024];
        loop {
            match self.read_body_chunk(&mut buffer) {
                Ok(0) => break,
                Ok(read) => {
                    if out.len() + read > limit {
                        self.drain_body();
                        return Err(413);
                    }
                    out.extend_from_slice(&buffer[..read]);
                }
                Err(_) => return Err(400),
            }
        }
        Ok(out)
    }

    fn send_continue_if_needed(&mut self) {
        if self.expect_continue && (self.chunked || self.body_length > 0) {
            self.expect_continue = false;
            let _ = self
                .reader
                .get_mut()
                .write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
            let _ = self.reader.get_mut().flush();
        }
    }
}

/// An HTTP response generated by the `LocalSend` server.
pub struct Response {
    /// HTTP status code.
    pub status: u16,
    /// Optional `Content-Type`.
    pub content_type: Option<&'static str>,
    /// Response body.
    pub body: Vec<u8>,
    /// Additional response headers.
    pub extra_headers: Vec<(String, String)>,
}

impl Response {
    /// JSON response.
    #[must_use]
    pub fn json(status: u16, value: &serde_json::Value) -> Self {
        Self {
            status,
            content_type: Some("application/json; charset=utf-8"),
            body: serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec()),
            extra_headers: Vec::new(),
        }
    }

    /// Plain text response.
    #[must_use]
    pub fn text(status: u16, text: &str) -> Self {
        Self {
            status,
            content_type: Some("text/plain; charset=utf-8"),
            body: text.as_bytes().to_vec(),
            extra_headers: Vec::new(),
        }
    }

    /// Empty response with the given status.
    #[must_use]
    pub fn empty(status: u16) -> Self {
        Self {
            status,
            content_type: None,
            body: Vec::new(),
            extra_headers: Vec::new(),
        }
    }

    /// `204 No Content` response.
    #[must_use]
    pub fn no_content() -> Self {
        Self::empty(204)
    }
}

/// Writes an HTTP/1.1 response.
pub fn write_response<W: Write>(writer: &mut W, response: &Response) -> std::io::Result<()> {
    use std::fmt::Write as _;
    let mut head = format!(
        "HTTP/1.1 {} {}\r\n",
        response.status,
        status_text(response.status)
    );
    head.push_str("Access-Control-Allow-Origin: *\r\n");
    head.push_str("Access-Control-Allow-Headers: Content-Type\r\n");
    head.push_str("Access-Control-Allow-Methods: GET, POST, OPTIONS\r\n");
    if let Some(content_type) = response.content_type {
        let _ = write!(head, "Content-Type: {content_type}\r\n");
    }
    if response.status != 204 {
        let _ = write!(head, "Content-Length: {}\r\n", response.body.len());
    }
    for (key, value) in &response.extra_headers {
        let _ = write!(head, "{key}: {value}\r\n");
    }
    head.push_str("Connection: close\r\n\r\n");
    writer.write_all(head.as_bytes())?;
    if !response.body.is_empty() && response.status != 204 {
        writer.write_all(&response.body)?;
    }
    writer.flush()
}

/// Serves one HTTP request on `stream`, then closes the connection.
pub fn serve_http<F>(stream: ServerStream, handler: &F)
where
    F: Fn(&mut RequestCtx) -> Response,
{
    let _ = stream.tcp().set_nodelay(true);
    let peer_ip = stream.peer_ip();
    let is_tls = stream.is_tls();
    let mut reader = BufReader::with_capacity(16 * 1024, stream);

    let request_line = match read_http_line(&mut reader, 16 * 1024) {
        Ok(Some(line)) if !line.is_empty() => line,
        _ => {
            let _ = write_response(reader.get_mut(), &Response::text(400, "Bad Request"));
            return;
        }
    };
    let request_line = String::from_utf8_lossy(&request_line).into_owned();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_uppercase();
    let target = parts.next().unwrap_or("").to_owned();
    let version = parts.next().unwrap_or("HTTP/1.1").to_owned();
    if method.is_empty() || target.is_empty() {
        let _ = write_response(reader.get_mut(), &Response::text(400, "Bad Request"));
        return;
    }
    let (raw_path, raw_query) = match target.split_once('?') {
        Some((path, query)) => (path.to_owned(), query.to_owned()),
        None => (target.clone(), String::new()),
    };
    let mut headers: Vec<(String, String)> = Vec::new();
    let mut total_header_bytes = request_line.len();
    loop {
        if let Ok(Some(line)) = read_http_line(&mut reader, 16 * 1024) {
            if line.is_empty() {
                break;
            }
            total_header_bytes += line.len();
            if total_header_bytes > MAX_HEADER_BYTES {
                let _ = write_response(reader.get_mut(), &Response::text(400, "Headers too large"));
                return;
            }
            let text = String::from_utf8_lossy(&line).into_owned();
            if let Some((name, value)) = text.split_once(':') {
                headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
            }
        } else {
            let _ = write_response(reader.get_mut(), &Response::text(400, "Bad Request"));
            return;
        }
    }

    let get_header = |name: &str| -> Option<String> {
        headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
    };
    let chunked = get_header("transfer-encoding").is_some_and(|value| {
        value
            .split(',')
            .any(|part| part.trim().eq_ignore_ascii_case("chunked"))
    });
    let body_length: u64 = if chunked {
        0
    } else {
        get_header("content-length")
            .and_then(|value| value.trim().parse::<u64>().ok())
            .unwrap_or(0)
    };
    if !chunked && body_length > 1024 * 1024 * 1024 {
        let _ = write_response(reader.get_mut(), &Response::text(413, "Payload too large"));
        return;
    }
    let expect_continue =
        get_header("expect").is_some_and(|value| value.eq_ignore_ascii_case("100-continue"));
    let keep_alive = version == "HTTP/1.1"
        && !get_header("connection")
            .is_some_and(|value| value.to_ascii_lowercase().contains("close"));

    let mut ctx = RequestCtx {
        method,
        target,
        path: raw_path.to_ascii_lowercase(),
        query: parse_query(&raw_query),
        headers,
        body_length,
        peer_ip,
        is_tls,
        keep_alive,
        reader: &mut reader,
        body_read: 0,
        expect_continue,
        chunked,
        chunk_rem: 0,
        chunk_crlf: false,
        chunk_finished: false,
    };

    if ctx.expect_continue {
        ctx.send_continue_if_needed();
    }

    let response = handler(&mut ctx);
    ctx.drain_body();
    let _ = write_response(ctx.reader.get_mut(), &response);
    let _ = ctx.reader.get_mut().flush();
}

/// Client-side request errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HttpError {
    /// Cancelled through the request's cancel token.
    Cancelled,
    /// Timed out or peer never answered.
    Timeout,
    /// Network / TCP / TLS transport failure.
    Network(String),
    /// Malformed request or response.
    Protocol(String),
}

impl std::fmt::Display for HttpError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => write!(formatter, "已取消"),
            Self::Timeout => write!(formatter, "请求超时"),
            Self::Network(message) | Self::Protocol(message) => write!(formatter, "{message}"),
        }
    }
}

impl std::error::Error for HttpError {}

/// Parsed HTTP response returned by [`request`].
pub struct HttpResponse {
    /// HTTP status code.
    pub status: u16,
    /// Lowercased response headers.
    pub headers: Vec<(String, String)>,
    /// Raw response body.
    pub body: Vec<u8>,
    /// Response body decoded as UTF-8 lossily.
    pub text: String,
}

impl HttpResponse {
    /// Parses the response body as JSON.
    #[must_use]
    pub fn json(&self) -> Option<serde_json::Value> {
        if self.text.is_empty() {
            None
        } else {
            serde_json::from_str(&self.text).ok()
        }
    }
}

/// Request body source for [`ClientRequest`].
pub enum BodySource<'a> {
    /// No body.
    Empty,
    /// In-memory bytes.
    Bytes(&'a [u8]),
    /// File streamed from disk.
    File {
        /// Path to the file.
        path: &'a Path,
        /// Expected file size.
        size: u64,
    },
}

/// Parameters of one outgoing `LocalSend` HTTP(S) request.
pub struct ClientRequest<'a> {
    /// `http` or `https`.
    pub protocol: &'a str,
    /// Peer IPv4 address.
    pub ip: &'a str,
    /// Peer port.
    pub port: u16,
    /// HTTP method.
    pub method: &'a str,
    /// Path and optional query string.
    pub path_and_query: &'a str,
    /// Extra request headers.
    pub headers: &'a [(&'a str, &'a str)],
    /// Request body.
    pub body: BodySource<'a>,
    /// Response timeout; `Duration::ZERO` means no timeout.
    pub timeout: Duration,
    /// Local device identity for mutual TLS.
    pub identity: Option<&'a Identity>,
    /// Expected peer certificate fingerprint (pins the TLS peer).
    pub expected_fingerprint: Option<&'a str>,
    /// Receives the observed peer certificate fingerprint.
    pub captured_fingerprint: Option<CapturedFingerprint>,
    /// Cooperative cancellation token.
    pub cancel: Option<&'a CancelToken>,
    /// Maximum response body size.
    pub max_response: usize,
    /// Upload progress callback receiving bytes sent.
    pub on_progress: Option<&'a dyn Fn(u64)>,
}

enum ClientStream {
    Plain(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
}

impl Read for ClientStream {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(stream) => stream.read(buffer),
            Self::Tls(stream) => stream.read(buffer),
        }
    }
}

impl Write for ClientStream {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(stream) => stream.write(buffer),
            Self::Tls(stream) => stream.write(buffer),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Plain(stream) => stream.flush(),
            Self::Tls(stream) => stream.flush(),
        }
    }
}

fn is_cancelled(cancel: Option<&CancelToken>) -> bool {
    cancel.is_some_and(CancelToken::is_cancelled)
}

fn io_error(cancel: Option<&CancelToken>, error: &std::io::Error) -> HttpError {
    if is_cancelled(cancel) {
        return HttpError::Cancelled;
    }
    match error.kind() {
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => HttpError::Timeout,
        std::io::ErrorKind::UnexpectedEof => HttpError::Network("连接被对端关闭".to_owned()),
        _ => HttpError::Network(error.to_string()),
    }
}

fn write_all_checked(
    stream: &mut ClientStream,
    data: &[u8],
    cancel: Option<&CancelToken>,
) -> Result<(), HttpError> {
    let mut offset = 0_usize;
    while offset < data.len() {
        if is_cancelled(cancel) {
            return Err(HttpError::Cancelled);
        }
        match stream.write(&data[offset..]) {
            Ok(0) => return Err(HttpError::Network("写入失败：连接已关闭".to_owned())),
            Ok(written) => offset += written,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(io_error(cancel, &error)),
        }
    }
    Ok(())
}

fn build_client_stream(
    protocol: &str,
    ip: Ipv4Addr,
    port: u16,
    identity: Option<&Identity>,
    expected_fingerprint: Option<&str>,
    captured: Option<CapturedFingerprint>,
    connect_timeout: Duration,
) -> Result<ClientStream, HttpError> {
    let address = SocketAddr::V4(SocketAddrV4::new(ip, port));
    let tcp = TcpStream::connect_timeout(&address, connect_timeout)
        .map_err(|error| HttpError::Network(format!("无法连接到接收设备：{error}")))?;
    let _ = tcp.set_nodelay(true);
    if protocol == "https" {
        let identity =
            identity.ok_or_else(|| HttpError::Protocol("缺少本地设备证书".to_owned()))?;
        let captured = captured.unwrap_or_else(|| Arc::new(Mutex::new(None)));
        let config = crate::tls::client_config(identity, expected_fingerprint, captured)
            .map_err(HttpError::Protocol)?;
        let _ = tcp.set_read_timeout(Some(connect_timeout));
        let _ = tcp.set_write_timeout(Some(connect_timeout));
        let mut socket = tcp;
        let mut connection = rustls::ClientConnection::new(
            Arc::new(config),
            rustls_pki_types::ServerName::try_from("localhost")
                .map_err(|error| HttpError::Protocol(error.to_string()))?,
        )
        .map_err(|error| HttpError::Protocol(format!("TLS 初始化失败：{error}")))?;
        while connection.is_handshaking() {
            connection
                .complete_io(&mut socket)
                .map_err(|error| HttpError::Network(format!("TLS 握手失败：{error}")))?;
        }
        Ok(ClientStream::Tls(Box::new(rustls::StreamOwned::new(
            connection, socket,
        ))))
    } else {
        Ok(ClientStream::Plain(tcp))
    }
}

/// Performs an HTTP(S) request and reads the full response.
pub fn request(req: &ClientRequest) -> Result<HttpResponse, HttpError> {
    if is_cancelled(req.cancel) {
        return Err(HttpError::Cancelled);
    }
    let ip: Ipv4Addr = req
        .ip
        .parse()
        .map_err(|_| HttpError::Protocol(format!("无效的 IP 地址：{}", req.ip)))?;
    let connect_timeout = if req.timeout.is_zero() {
        Duration::from_secs(10)
    } else {
        req.timeout.min(Duration::from_secs(10))
    };
    let mut stream = build_client_stream(
        req.protocol,
        ip,
        req.port,
        req.identity,
        req.expected_fingerprint,
        req.captured_fingerprint.clone(),
        connect_timeout,
    )?;
    let tcp_ctl = match &stream {
        ClientStream::Plain(stream) => stream
            .try_clone()
            .map_err(|error| io_error(req.cancel, &error))?,
        ClientStream::Tls(stream) => stream
            .sock
            .try_clone()
            .map_err(|error| io_error(req.cancel, &error))?,
    };
    let registration = req.cancel.map(|cancel| cancel.register(&tcp_ctl));
    let read_timeout = if req.timeout.is_zero() {
        None
    } else {
        Some(req.timeout)
    };
    match &stream {
        ClientStream::Plain(stream) => {
            let _ = stream.set_read_timeout(read_timeout);
            let _ = stream.set_write_timeout(None);
        }
        ClientStream::Tls(stream) => {
            let _ = stream.sock.set_read_timeout(read_timeout);
            let _ = stream.sock.set_write_timeout(None);
        }
    }

    let body_len: Option<u64> = match &req.body {
        BodySource::Empty => None,
        BodySource::Bytes(bytes) => Some(bytes.len() as u64),
        BodySource::File { path, .. } => Some(std::fs::metadata(path).map_or(0, |meta| meta.len())),
    };

    let mut head = format!(
        "{} {} HTTP/1.1\r\nHost: {}:{}\r\nAccept: application/json, text/plain, */*\r\nUser-Agent: MILocalConnect/{}\r\nConnection: close\r\n",
        req.method,
        req.path_and_query,
        req.ip,
        req.port,
        crate::protocol::PROTOCOL_VERSION
    );
    for (key, value) in req.headers {
        head.push_str(key);
        head.push_str(": ");
        head.push_str(value);
        head.push_str("\r\n");
    }
    if let Some(length) = body_len {
        let _ = write!(head, "Content-Length: {length}\r\n");
    }
    head.push_str("\r\n");
    write_all_checked(&mut stream, head.as_bytes(), req.cancel)?;

    match &req.body {
        BodySource::Empty => {}
        BodySource::Bytes(bytes) => write_all_checked(&mut stream, bytes, req.cancel)?,
        BodySource::File { path, size } => {
            let mut file = std::fs::File::open(path)
                .map_err(|error| HttpError::Network(format!("无法读取文件：{error}")))?;
            let mut buffer = vec![0_u8; 256 * 1024];
            let mut sent = 0_u64;
            let mut last_report = 0_u64;
            loop {
                if req.cancel.is_some_and(|cancel| !cancel.wait_if_paused()) {
                    let _ = tcp_ctl.shutdown(Shutdown::Both);
                    return Err(HttpError::Cancelled);
                }
                let read = match file.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(read) => read,
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(HttpError::Network(format!("读取文件失败：{error}"))),
                };
                write_all_checked(&mut stream, &buffer[..read], req.cancel)?;
                sent += read as u64;
                if let Some(callback) = req.on_progress
                    && (sent - last_report >= 64 * 1024 || sent >= *size)
                {
                    last_report = sent;
                    callback(sent.min(*size));
                }
            }
        }
    }
    stream
        .flush()
        .map_err(|error| io_error(req.cancel, &error))?;

    let mut reader = BufReader::with_capacity(16 * 1024, stream);
    let result = read_response(&mut reader, req.max_response, req.cancel);
    drop(reader);
    drop(registration);
    result
}

#[allow(clippy::too_many_lines)]
fn read_response<R: BufRead>(
    reader: &mut R,
    max_body: usize,
    cancel: Option<&CancelToken>,
) -> Result<HttpResponse, HttpError> {
    let status_line = match read_http_line(reader, 16 * 1024) {
        Ok(Some(line)) => String::from_utf8_lossy(&line).into_owned(),
        Ok(None) => return Err(HttpError::Network("连接被对端关闭".to_owned())),
        Err(error) => return Err(io_error(cancel, &error)),
    };
    let mut parts = status_line.split_whitespace();
    let _version = parts.next().unwrap_or("");
    let status: u16 = parts
        .next()
        .and_then(|part| part.parse().ok())
        .ok_or_else(|| HttpError::Protocol(format!("响应格式错误：{status_line}")))?;
    let mut headers: Vec<(String, String)> = Vec::new();
    loop {
        match read_http_line(reader, 16 * 1024) {
            Ok(Some(line)) => {
                if line.is_empty() {
                    break;
                }
                let text = String::from_utf8_lossy(&line).into_owned();
                if let Some((key, value)) = text.split_once(':') {
                    headers.push((key.trim().to_ascii_lowercase(), value.trim().to_owned()));
                }
            }
            Ok(None) => break,
            Err(error) => return Err(io_error(cancel, &error)),
        }
    }
    let get_header = |name: &str| -> Option<String> {
        headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
    };
    let chunked = get_header("transfer-encoding")
        .is_some_and(|value| value.to_ascii_lowercase().contains("chunked"));
    let content_length: Option<usize> =
        get_header("content-length").and_then(|value| value.trim().parse().ok());

    let mut body: Vec<u8> = Vec::new();
    let no_body = status == 204 || status == 304 || (100..=199).contains(&status);
    if !no_body {
        if chunked {
            loop {
                let size_line = match read_http_line(reader, 8 * 1024) {
                    Ok(Some(line)) => String::from_utf8_lossy(&line).into_owned(),
                    Ok(None) => break,
                    Err(error) => return Err(io_error(cancel, &error)),
                };
                let hex_part = size_line.split(';').next().unwrap_or("").trim();
                let size = usize::from_str_radix(hex_part, 16)
                    .map_err(|_| HttpError::Protocol("chunked 响应格式错误".to_owned()))?;
                if size == 0 {
                    loop {
                        match read_http_line(reader, 8 * 1024) {
                            Ok(Some(line)) if !line.is_empty() => {}
                            _ => break,
                        }
                    }
                    break;
                }
                let take = size.min(max_body.saturating_sub(body.len()));
                if take > 0 {
                    let mut chunk = vec![0_u8; take];
                    reader
                        .read_exact(&mut chunk)
                        .map_err(|error| io_error(cancel, &error))?;
                    body.extend_from_slice(&chunk);
                }
                let mut skip = size - take;
                let mut scratch = [0_u8; 8192];
                while skip > 0 {
                    let step = skip.min(scratch.len());
                    reader
                        .read_exact(&mut scratch[..step])
                        .map_err(|error| io_error(cancel, &error))?;
                    skip -= step;
                }
                let mut crlf = [0_u8; 2];
                reader
                    .read_exact(&mut crlf)
                    .map_err(|error| io_error(cancel, &error))?;
                if body.len() >= max_body {
                    break;
                }
            }
        } else if let Some(length) = content_length {
            let take = length.min(max_body);
            let mut chunk = vec![0_u8; take];
            if take > 0 {
                reader
                    .read_exact(&mut chunk)
                    .map_err(|error| io_error(cancel, &error))?;
                body.extend_from_slice(&chunk);
            }
        } else {
            let mut limited = reader.take(max_body as u64);
            limited
                .read_to_end(&mut body)
                .map_err(|error| io_error(cancel, &error))?;
        }
    }
    let text = String::from_utf8_lossy(&body).into_owned();
    Ok(HttpResponse {
        status,
        headers,
        body,
        text,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_decode_handles_utf8_and_plus() {
        assert_eq!(percent_decode("a%20b+c"), "a b c");
        assert_eq!(percent_decode("%E4%BD%A0%E5%A5%BD"), "你好");
        assert_eq!(percent_decode("100%"), "100%");
    }

    #[test]
    fn parse_query_pairs() {
        let query = parse_query("sessionId=abc&pin=12%2034");
        assert_eq!(query[0], ("sessionId".to_owned(), "abc".to_owned()));
        assert_eq!(query[1], ("pin".to_owned(), "12 34".to_owned()));
    }

    #[test]
    fn status_texts() {
        assert_eq!(status_text(200), "OK");
        assert_eq!(status_text(403), "Forbidden");
    }

    #[test]
    fn pause_token_blocks_until_resumed_or_cancelled() {
        let token = CancelToken::new();
        token.pause();
        let waiter = token.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(waiter.wait_if_paused());
        });
        assert!(
            rx.recv_timeout(Duration::from_millis(60)).is_err(),
            "paused transfer must wait"
        );
        token.resume();
        assert!(rx.recv_timeout(Duration::from_secs(2)).expect("resume wakes"));
        handle.join().expect("joiner");

        let token = CancelToken::new();
        token.pause();
        let waiter = token.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(waiter.wait_if_paused());
        });
        token.cancel();
        assert!(
            !rx.recv_timeout(Duration::from_secs(2))
                .expect("cancel wakes paused transfer"),
            "cancelled transfer must not resume"
        );
        handle.join().expect("joiner");
    }
}
