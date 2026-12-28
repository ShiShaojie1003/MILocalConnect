//! `LocalSend` v2 wire constants, device descriptors and file-name helpers.
//!
//! The payload shapes follow the public `LocalSend` Protocol v2 documentation
//! (announcement / `/register` / `/info` share the same device descriptor).

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

/// Protocol version advertised in device descriptors.
pub const PROTOCOL_VERSION: &str = "2.2";
/// Default TCP/UDP port used by `LocalSend` v2.2.
pub const DEFAULT_PORT: u16 = 53317;
/// IPv4 multicast group `LocalSend` devices announce on.
pub const MULTICAST_ADDRESS: &str = "224.0.0.167";
/// Common prefix of every `LocalSend` v2 HTTP endpoint.
pub const API_BASE: &str = "/api/localsend/v2";

/// Descriptor of one `LocalSend` device (announcement, `/info` and `/register`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceInfo {
    /// Human readable device name.
    pub alias: String,
    /// Protocol version string (`2.x`).
    pub version: String,
    /// Optional hardware model.
    pub device_model: Option<String>,
    /// Device class: `mobile`, `desktop`, `web`, `headless` or `server`.
    pub device_type: String,
    /// SHA-256 of the device certificate (uppercase hex).
    pub fingerprint: String,
    /// `LocalSend` service port.
    pub port: u16,
    /// Transport scheme: `http` or `https`.
    pub protocol: String,
    /// Whether the device accepts downloads without an explicit request.
    pub download: bool,
}

impl Default for DeviceInfo {
    fn default() -> Self {
        Self {
            alias: "Unknown".to_owned(),
            version: "2.0".to_owned(),
            device_model: None,
            device_type: "desktop".to_owned(),
            fingerprint: String::new(),
            port: DEFAULT_PORT,
            protocol: "https".to_owned(),
            download: false,
        }
    }
}

/// A `LocalSend` endpoint observed on the network.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteDevice {
    /// Device descriptor reported by the peer.
    pub info: DeviceInfo,
    /// Peer IPv4 address (normalised, no IPv4-mapped prefix).
    pub ip: String,
    /// Service port used to reach the peer.
    pub port: u16,
    /// Transport scheme used to reach the peer (`http` or `https`).
    pub protocol: String,
}

impl RemoteDevice {
    /// Stable identity key: fingerprint when present, otherwise `ip:port`.
    #[must_use]
    pub fn key(&self) -> String {
        if self.info.fingerprint.is_empty() {
            format!("ip:{}:{}", self.ip, self.port)
        } else {
            format!("fp:{}", self.info.fingerprint.to_ascii_uppercase())
        }
    }
}

/// Builds this device's descriptor for announcements and `/register`.
#[must_use]
pub fn build_info(
    alias: &str,
    fingerprint: &str,
    port: u16,
    download: bool,
    device_model: &str,
) -> Value {
    build_info_ex(
        alias,
        fingerprint,
        port,
        download,
        device_model,
        "desktop",
        "https",
    )
}

/// Like [`build_info`] with an explicit device type and transport scheme.
#[must_use]
pub fn build_info_ex(
    alias: &str,
    fingerprint: &str,
    port: u16,
    download: bool,
    device_model: &str,
    device_type: &str,
    protocol: &str,
) -> Value {
    let device_type = if is_valid_device_type(device_type) {
        device_type
    } else {
        "desktop"
    };
    let protocol = if protocol == "http" { "http" } else { "https" };
    json!({
        "alias": alias,
        "version": PROTOCOL_VERSION,
        "deviceModel": device_model,
        "deviceType": device_type,
        "fingerprint": fingerprint,
        "port": port,
        "protocol": protocol,
        "download": download,
    })
}

/// Returns whether `value` is a device type understood by the protocol.
pub fn is_valid_device_type(value: &str) -> bool {
    matches!(value, "mobile" | "desktop" | "web" | "headless" | "server")
}

/// Extracts a device descriptor from an arbitrary JSON object, tolerating
/// missing optional fields the way the reference implementations do.
#[must_use]
pub fn pick_info(body: &Value) -> Option<DeviceInfo> {
    let obj = body.as_object()?;
    let alias = match obj.get("alias") {
        Some(Value::String(s)) if !s.trim().is_empty() => {
            s.trim().chars().take(64).collect::<String>()
        }
        _ => "Unknown".to_owned(),
    };
    let version = match obj.get("version") {
        Some(Value::String(s)) => s.clone(),
        _ => "2.0".to_owned(),
    };
    let device_model = match obj.get("deviceModel") {
        Some(Value::String(s)) => Some(s.clone()),
        _ => None,
    };
    let device_type = match obj.get("deviceType").and_then(Value::as_str) {
        Some(s) if is_valid_device_type(s) => s.to_owned(),
        _ => "desktop".to_owned(),
    };
    let fingerprint = match obj.get("fingerprint") {
        Some(Value::String(s)) => s.clone(),
        _ => String::new(),
    };
    let port = obj
        .get("port")
        .and_then(Value::as_i64)
        .and_then(|p| u16::try_from(p).ok())
        .filter(|p| *p != 0)
        .unwrap_or(DEFAULT_PORT);
    let protocol = match obj.get("protocol").and_then(Value::as_str) {
        Some("http") => "http".to_owned(),
        _ => "https".to_owned(),
    };
    let download = match obj.get("download") {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        _ => false,
    };
    Some(DeviceInfo {
        alias,
        version,
        device_model,
        device_type,
        fingerprint,
        port,
        protocol,
        download,
    })
}

/// Removes an IPv4-mapped IPv6 prefix (`::ffff:192.168.1.5` -> `192.168.1.5`).
#[must_use]
pub fn normalize_ip(ip: &str) -> String {
    let trimmed = ip.trim();
    trimmed
        .strip_prefix("::ffff:")
        .map_or_else(|| trimmed.to_owned(), str::to_owned)
}

/// Turns an untrusted file name into a plain, safe file name inside the
/// download directory (no traversal, illegal Windows characters, reserved
/// DOS device names, or excessive length).
#[must_use]
pub fn sanitize_file_name(input: &str) -> String {
    let replaced = input.replace('\\', "/");
    let mut name = replaced
        .split('/')
        .rfind(|part| !part.is_empty())
        .unwrap_or("")
        .to_owned();
    name = name
        .chars()
        .map(|c| {
            let code = u32::from(c);
            if code <= 0x1f || code == 0x7f || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*')
            {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed_tail = name.trim_end_matches(['.', ' ']).trim().to_owned();
    name = trimmed_tail;
    if name.is_empty() || name == "." || name == ".." {
        "未命名文件".clone_into(&mut name);
    }
    let base_upper = name.split('.').next().unwrap_or("").to_ascii_uppercase();
    let reserved = matches!(
        base_upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    );
    if reserved {
        name = format!("_{name}");
    }
    if name.chars().count() > 200 {
        let ext = extension_with_dot(&name);
        let ext: String = ext.chars().take(20).collect();
        let keep = 200_usize.saturating_sub(ext.chars().count());
        let head: String = name.chars().take(keep).collect();
        name = format!("{head}{ext}");
    }
    name
}

/// Extension including its leading dot, or empty when there is none.
fn extension_with_dot(name: &str) -> String {
    name.rfind('.')
        .filter(|&idx| idx > 0)
        .map_or_else(String::new, |idx| name[idx..].to_owned())
}

/// Splits a file name into `(stem, extension_with_dot)`.
#[must_use]
pub fn split_ext(file_name: &str) -> (String, String) {
    let ext = extension_with_dot(file_name);
    let stem_len = file_name.len().saturating_sub(ext.len());
    let stem = if stem_len == 0 {
        file_name.to_owned()
    } else {
        file_name[..stem_len].to_owned()
    };
    (stem, ext)
}

/// Picks a non-colliding destination in `dir` (`a.png`, `a (1).png`, ...).
#[must_use]
pub fn unique_destination<S: std::hash::BuildHasher>(
    dir: &Path,
    file_name: &str,
    reserved: &HashSet<String, S>,
) -> PathBuf {
    let (stem, ext) = split_ext(file_name);
    let taken = |candidate: &Path| {
        candidate.exists() || reserved.contains(&candidate.to_string_lossy().to_lowercase())
    };
    let mut candidate = dir.join(file_name);
    let mut index = 1_u32;
    while taken(&candidate) {
        candidate = dir.join(format!("{stem} ({index}){ext}"));
        index += 1;
        if index > 9999 {
            candidate = dir.join(format!("{stem}-{}{ext}", random_token(3)));
            break;
        }
    }
    candidate
}

/// Minimal MIME lookup covering common extensions.
#[must_use]
pub fn guess_mime(file_name: &str) -> &'static str {
    let ext = extension_with_dot(file_name).to_lowercase();
    let ext = ext.trim_start_matches('.');
    match ext {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        "heic" => "image/heic",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "mov" => "video/quicktime",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "flac" => "audio/flac",
        "ogg" => "audio/ogg",
        "txt" | "log" => "text/plain",
        "md" | "markdown" => "text/markdown",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "js" | "mjs" => "text/javascript",
        "json" => "application/json",
        "xml" => "application/xml",
        "csv" => "text/csv",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "rar" => "application/vnd.rar",
        "7z" => "application/x-7z-compressed",
        "tar" => "application/x-tar",
        "gz" => "application/gzip",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "exe" => "application/x-msdownload",
        "apk" => "application/vnd.android.package-archive",
        _ => "application/octet-stream",
    }
}

/// Random lowercase hex token of `bytes` bytes.
#[must_use]
pub fn random_token(bytes: usize) -> String {
    let mut buffer = vec![0_u8; bytes];
    let rng = SystemRandom::new();
    let _ = rng.fill(&mut buffer);
    hex_encode(&buffer)
}

/// Lowercase hexadecimal encoding.
#[must_use]
pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Random UUID v4 string.
#[must_use]
pub fn uuid_v4() -> String {
    let mut bytes = [0_u8; 16];
    let rng = SystemRandom::new();
    let _ = rng.fill(&mut bytes);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15]
    )
}

/// Human readable byte count (`12.3 MB`).
#[must_use]
#[allow(clippy::cast_precision_loss)]
pub fn format_bytes(bytes: u64) -> String {
    let value = bytes as f64;
    if value < 1024.0 {
        return format!("{bytes} B");
    }
    let units = ["KB", "MB", "GB", "TB"];
    let mut scaled = value;
    let mut index = 0_usize;
    loop {
        scaled /= 1024.0;
        if !(scaled >= 1024.0 && index < 3) {
            break;
        }
        index += 1;
    }
    let unit = units[index];
    if scaled >= 100.0 {
        format!("{scaled:.0} {unit}")
    } else if scaled >= 10.0 {
        format!("{scaled:.1} {unit}")
    } else {
        format!("{scaled:.2} {unit}")
    }
}

/// Builds a JSON object from key/value pairs.
#[must_use]
pub fn obj(entries: Vec<(&str, Value)>) -> Map<String, Value> {
    let mut map = Map::new();
    for (key, value) in entries {
        map.insert(key.to_owned(), value);
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_ip_strips_prefix() {
        assert_eq!(normalize_ip("::ffff:192.168.1.5"), "192.168.1.5");
        assert_eq!(normalize_ip("192.168.1.5"), "192.168.1.5");
        assert_eq!(normalize_ip(""), "");
    }

    #[test]
    fn build_info_fields() {
        let info = build_info("My PC", "abc", 53317, false, "Windows");
        assert_eq!(info["alias"], "My PC");
        assert_eq!(info["version"], PROTOCOL_VERSION);
        assert_eq!(info["deviceModel"], "Windows");
        assert_eq!(info["deviceType"], "desktop");
        assert_eq!(info["fingerprint"], "abc");
        assert_eq!(info["port"], 53317);
        assert_eq!(info["protocol"], "https");
        assert_eq!(info["download"], false);
    }

    #[test]
    fn pick_info_defaults_unknown_fields() {
        let info = pick_info(&json!({"alias":"  Phone  ","version":"2.0","deviceType":"weird","protocol":"ftp","port":-1})).unwrap();
        assert_eq!(info.alias, "Phone");
        assert_eq!(info.device_type, "desktop");
        assert_eq!(info.protocol, "https");
        assert_eq!(info.port, 53317);
        assert_eq!(
            pick_info(&json!({"version":"2.0"})).unwrap().alias,
            "Unknown"
        );
        assert!(pick_info(&Value::Null).is_none());
        let http = pick_info(
            &json!({"alias":"Old","protocol":"http","port":1234,"deviceType":"mobile","download":true}),
        )
        .unwrap();
        assert_eq!(http.protocol, "http");
        assert_eq!(http.port, 1234);
        assert_eq!(http.device_type, "mobile");
        assert!(http.download);
    }

    #[test]
    fn sanitize_blocks_traversal_and_illegal_chars() {
        assert_eq!(sanitize_file_name("..\\..\\evil.txt"), "evil.txt");
        assert_eq!(sanitize_file_name("sub/dir/photo.png"), "photo.png");
        assert_eq!(sanitize_file_name("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_file_name("CON.txt"), "_CON.txt");
        assert_eq!(sanitize_file_name("aux"), "_aux");
        assert_eq!(sanitize_file_name("com1.log"), "_com1.log");
        assert_eq!(sanitize_file_name("weird<>:\"|?*.txt"), "weird_______.txt");
        assert_eq!(sanitize_file_name("trailing...   "), "trailing");
        assert_eq!(sanitize_file_name(""), "未命名文件");
        assert_eq!(sanitize_file_name(".."), "未命名文件");
        assert_eq!(sanitize_file_name("..."), "未命名文件");
        let long = sanitize_file_name(&format!("{}.png", "x".repeat(300)));
        assert!(long.chars().count() <= 200);
        assert!(
            std::path::Path::new(&long)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("png"))
        );
    }

    #[test]
    fn unique_destination_avoids_collisions() {
        let dir = std::env::temp_dir().join(format!("mc-localsend-name-{}", random_token(4)));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.png"), "1").unwrap();
        let mut reserved = HashSet::new();
        let first = unique_destination(&dir, "a.png", &reserved);
        assert_eq!(first.file_name().unwrap().to_string_lossy(), "a (1).png");
        reserved.insert(first.to_string_lossy().to_lowercase());
        std::fs::write(&first, "2").unwrap();
        let second = unique_destination(&dir, "a.png", &reserved);
        assert_eq!(second.file_name().unwrap().to_string_lossy(), "a (2).png");
        let plain = unique_destination(&dir, "fresh.txt", &HashSet::new());
        assert_eq!(plain.file_name().unwrap().to_string_lossy(), "fresh.txt");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mime_mapping() {
        assert_eq!(guess_mime("a.jpg"), "image/jpeg");
        assert_eq!(guess_mime("a.png"), "image/png");
        assert_eq!(guess_mime("a.mp4"), "video/mp4");
        assert_eq!(guess_mime("a.txt"), "text/plain");
        assert_eq!(guess_mime("a.unknown"), "application/octet-stream");
    }

    #[test]
    fn uuid_and_token_shapes() {
        let id = uuid_v4();
        assert_eq!(id.len(), 36);
        assert_eq!(&id[14..15], "4");
        assert_eq!(random_token(8).len(), 16);
        assert_eq!(format_bytes(2048), "2.00 KB");
    }
}
