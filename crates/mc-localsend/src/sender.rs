//! `LocalSend` sender: directory zipping, `prepare-upload`, concurrent
//! `upload` with throttled progress and `/cancel` on failure.

use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender as ChannelSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Digest as _;

use crate::http::{self, BodySource, CancelToken, ClientRequest, HttpError};
use crate::identity::Identity;
use crate::protocol::{API_BASE, DeviceInfo, guess_mime, random_token, split_ext, uuid_v4};

/// Default timeout for `/prepare-upload` (the receiver may wait for the user).
pub const PREPARE_TIMEOUT: Duration = Duration::from_mins(5);
const MAX_UPLOAD_WORKERS: usize = 4;

/// Target endpoint for an outgoing `LocalSend` transfer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SendTarget {
    /// Peer IPv4 address.
    pub ip: String,
    /// Peer service port.
    pub port: u16,
    /// `http` or `https`.
    pub protocol: String,
    /// Peer certificate fingerprint when known, used to pin TLS.
    pub fingerprint: Option<String>,
}

impl SendTarget {
    /// Builds a target from a discovered `LocalSend` device.
    #[must_use]
    pub fn from_device(device: &crate::protocol::RemoteDevice) -> Self {
        Self {
            ip: device.ip.clone(),
            port: device.port,
            protocol: device.protocol.clone(),
            fingerprint: (!device.info.fingerprint.is_empty())
                .then(|| device.info.fingerprint.clone()),
        }
    }
}

/// One file described to the receiver.
#[derive(Clone, Debug)]
pub struct SendFileMeta {
    /// Unique id used in upload URLs.
    pub id: String,
    /// Name shown to the receiver.
    pub file_name: String,
    /// File size in bytes.
    pub size: u64,
    /// MIME type.
    pub file_type: String,
    /// Local path read during upload (a temporary zip for directories).
    pub source_path: PathBuf,
}

/// Per-file progress in a [`SendSnapshot`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SendFileState {
    /// File id.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Total size.
    pub size: u64,
    /// Bytes sent.
    pub sent: u64,
    /// `pending`, `uploading`, `done`, `failed` or `skipped`.
    pub state: String,
    /// Error description for failed files.
    pub error: Option<String>,
}

/// Snapshot of one outgoing `LocalSend` transfer.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SendSnapshot {
    /// `preparing`, `waiting`, `transferring`, `completed`, `failed` or `cancelled`.
    pub phase: String,
    /// Per-file state.
    pub files: Vec<SendFileState>,
    /// Total bytes to upload.
    pub total_bytes: u64,
    /// Bytes uploaded so far.
    pub sent_bytes: u64,
    /// Transfer-level error description.
    pub error: Option<String>,
    /// Informational note (for example an empty-file response).
    pub note: Option<String>,
    /// Whether a PIN retry would be needed (PIN input is not implemented).
    pub pin_retry: bool,
}

impl SendSnapshot {
    fn initial() -> Self {
        Self {
            phase: "preparing".to_owned(),
            files: Vec::new(),
            total_bytes: 0,
            sent_bytes: 0,
            error: None,
            note: None,
            pin_retry: false,
        }
    }
}

/// Progress callback invoked at most every 80 ms (and on every state change).
pub type StateCallback = Box<dyn FnMut(SendSnapshot) + Send>;

/// Inputs to [`send_files`].
pub struct SendParams {
    /// Target device endpoint.
    pub target: SendTarget,
    /// Local files and directories to send.
    pub paths: Vec<PathBuf>,
    /// This device's `LocalSend` descriptor.
    pub info: Value,
    /// Local identity for mutual TLS.
    pub identity: Option<Identity>,
    /// Cancellation token.
    pub cancel: CancelToken,
    /// Progress callback.
    pub on_state: StateCallback,
    /// Upper bound on concurrent uploads.
    pub concurrency: usize,
    /// Working directory for temporary zips.
    pub tmp_root: Option<PathBuf>,
    /// Timeout for `/prepare-upload`.
    pub prepare_timeout: Duration,
    /// Compute and advertise SHA-256 checksums.
    pub create_checksums: bool,
}

fn status_message(status: u16) -> &'static str {
    match status {
        400 => "请求无效",
        401 => "需要 PIN 码",
        403 => "没有权限或被拒绝",
        404 => "接口不存在",
        409 => "对方正忙",
        422 => "文件校验失败",
        429 => "请求过于频繁",
        500 => "接收端内部错误",
        _ => "",
    }
}

fn encode_query_value(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            out.push('%');
            out.push(char::from(HEX[usize::from(byte >> 4)]));
            out.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
    out
}

struct Tracker {
    state: SendSnapshot,
    last_emit: Option<Instant>,
    on_state: StateCallback,
}

impl Tracker {
    fn new(on_state: StateCallback) -> Self {
        Self {
            state: SendSnapshot::initial(),
            last_emit: None,
            on_state,
        }
    }

    fn emit(&mut self, force: bool, update: impl FnOnce(&mut SendSnapshot)) {
        update(&mut self.state);
        self.state.sent_bytes = self
            .state
            .files
            .iter()
            .map(|file| {
                if file.state == "done" {
                    file.size
                } else {
                    file.sent
                }
            })
            .sum();
        let now = Instant::now();
        let due = self
            .last_emit
            .is_none_or(|last| now.duration_since(last) >= Duration::from_millis(80));
        if force || due {
            self.last_emit = Some(now);
            (self.on_state)(self.state.clone());
        }
    }
}

fn add_dir_recursive(
    zip: &mut zip::ZipWriter<File>,
    root: &Path,
    current: &Path,
    relative: &str,
    options: zip::write::SimpleFileOptions,
) {
    let Ok(entries) = std::fs::read_dir(current) else {
        return;
    };
    let mut items: Vec<_> = entries.filter_map(Result::ok).collect();
    items.sort_by_key(std::fs::DirEntry::file_name);
    for entry in items {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let child = if relative.is_empty() {
            name
        } else {
            format!("{relative}/{name}")
        };
        let zip_name = format!(
            "{}/{}",
            root.file_name().map_or_else(
                || "folder".to_owned(),
                |value| value.to_string_lossy().into_owned()
            ),
            child
        );
        let Ok(metadata) = std::fs::metadata(&path) else {
            continue;
        };
        if metadata.is_dir() {
            let _ = zip.add_directory(format!("{zip_name}/"), options);
            add_dir_recursive(zip, root, &path, &child, options);
        } else if metadata.is_file() {
            if zip.start_file(zip_name, options).is_err() {
                continue;
            }
            if let Ok(mut file) = File::open(&path) {
                let mut buffer = vec![0_u8; 64 * 1024];
                loop {
                    match file.read(&mut buffer) {
                        Ok(0) | Err(_) => break,
                        Ok(read) => {
                            if zip.write_all(&buffer[..read]).is_err() {
                                break;
                            }
                        }
                    }
                }
            }
        }
    }
}

fn zip_directory(dir: &Path, output_path: &Path) -> Result<(), String> {
    let file = File::create(output_path).map_err(|error| format!("无法创建压缩包：{error}"))?;
    let mut zip = zip::ZipWriter::new(file);
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .compression_level(Some(1))
        .unix_permissions(0o644);
    add_dir_recursive(&mut zip, dir, dir, "", options);
    zip.finish()
        .map_err(|error| format!("打包文件夹失败：{error}"))?;
    Ok(())
}

/// Turns user-selected paths into `LocalSend` file metadata. Directories are
/// zipped into temporary `<folder>.zip` files and duplicate names are made
/// unique.
pub fn build_file_metas(
    paths: &[PathBuf],
    work_dir: &Path,
) -> Result<(Vec<SendFileMeta>, Vec<PathBuf>), String> {
    let mut metas: Vec<SendFileMeta> = Vec::new();
    let mut temp_files: Vec<PathBuf> = Vec::new();
    let mut seen: HashMap<String, u32> = HashMap::new();

    for path in paths {
        let metadata = std::fs::metadata(path)
            .map_err(|_| format!("文件不存在或无法读取：{}", path.display()))?;
        let mut meta = if metadata.is_dir() {
            std::fs::create_dir_all(work_dir)
                .map_err(|error| format!("无法创建临时目录：{error}"))?;
            let folder = path.file_name().map_or_else(
                || "folder".to_owned(),
                |name| name.to_string_lossy().into_owned(),
            );
            let zip_name = format!("{folder}.zip");
            let zip_path = work_dir.join(format!("{}.zip", random_token(6)));
            zip_directory(path, &zip_path)?;
            let size = std::fs::metadata(&zip_path)
                .map_err(|error| format!("无法读取压缩包：{error}"))?
                .len();
            temp_files.push(zip_path.clone());
            SendFileMeta {
                id: uuid_v4(),
                file_name: zip_name,
                size,
                file_type: "application/zip".to_owned(),
                source_path: zip_path,
            }
        } else if metadata.is_file() {
            let name = path.file_name().map_or_else(
                || path.to_string_lossy().into_owned(),
                |value| value.to_string_lossy().into_owned(),
            );
            let file_type = guess_mime(&name).to_owned();
            SendFileMeta {
                id: uuid_v4(),
                file_name: name,
                size: metadata.len(),
                file_type,
                source_path: path.clone(),
            }
        } else {
            return Err(format!("不支持的文件类型：{}", path.display()));
        };

        let lower = meta.file_name.to_lowercase();
        let count = *seen.get(&lower).unwrap_or(&0);
        if count > 0 {
            let (stem, ext) = split_ext(&meta.file_name);
            meta.file_name = format!("{stem} ({count}){ext}");
        }
        seen.insert(lower, count + 1);
        metas.push(meta);
    }
    Ok((metas, temp_files))
}

#[allow(clippy::too_many_arguments)]
fn prepare_upload(
    target: &SendTarget,
    info: &Value,
    metas: &[SendFileMeta],
    hashes: &[Option<String>],
    pin: Option<&str>,
    identity: Option<&Identity>,
    cancel: &CancelToken,
    timeout: Duration,
) -> Result<(u16, Option<Value>), HttpError> {
    let mut files = serde_json::Map::new();
    for (index, meta) in metas.iter().enumerate() {
        let sha = hashes
            .get(index)
            .and_then(Clone::clone)
            .map_or(Value::Null, Value::String);
        files.insert(
            meta.id.clone(),
            json!({
                "id": meta.id,
                "fileName": meta.file_name,
                "size": meta.size,
                "fileType": meta.file_type,
                "sha256": sha,
                "preview": Value::Null,
                "metadata": Value::Null,
            }),
        );
    }
    let body = json!({ "info": info, "files": Value::Object(files) });
    let payload = serde_json::to_vec(&body).unwrap_or_else(|_| b"{}".to_vec());
    let query = pin
        .filter(|pin| !pin.is_empty())
        .map_or_else(String::new, |pin| {
            format!("?pin={}", encode_query_value(pin))
        });
    let path = format!("{API_BASE}/prepare-upload{query}");
    let headers = [("Content-Type", "application/json")];
    let request = ClientRequest {
        protocol: &target.protocol,
        ip: &target.ip,
        port: target.port,
        method: "POST",
        path_and_query: &path,
        headers: &headers,
        body: BodySource::Bytes(&payload),
        timeout,
        identity,
        expected_fingerprint: target.fingerprint.as_deref(),
        captured_fingerprint: None,
        cancel: Some(cancel),
        max_response: 8 * 1024 * 1024,
        on_progress: None,
    };
    let response = http::request(&request)?;
    Ok((response.status, response.json()))
}

fn upload_one(
    target: &SendTarget,
    identity: Option<&Identity>,
    session_id: &str,
    meta: &SendFileMeta,
    token: &str,
    cancel: &CancelToken,
    on_progress: &dyn Fn(u64),
) -> Result<u16, HttpError> {
    let query = format!(
        "sessionId={}&fileId={}&token={}",
        encode_query_value(session_id),
        encode_query_value(&meta.id),
        encode_query_value(token)
    );
    let path = format!("{API_BASE}/upload?{query}");
    let headers = [("Content-Type", "application/octet-stream")];
    let request = ClientRequest {
        protocol: &target.protocol,
        ip: &target.ip,
        port: target.port,
        method: "POST",
        path_and_query: &path,
        headers: &headers,
        body: BodySource::File {
            path: &meta.source_path,
            size: meta.size,
        },
        timeout: Duration::ZERO,
        identity,
        expected_fingerprint: target.fingerprint.as_deref(),
        captured_fingerprint: None,
        cancel: Some(cancel),
        max_response: 4096,
        on_progress: Some(on_progress),
    };
    Ok(http::request(&request)?.status)
}

/// Asks the receiver to cancel the session (best effort).
pub fn cancel_remote(target: &SendTarget, session_id: &str, identity: Option<&Identity>) {
    let path = format!(
        "{API_BASE}/cancel?sessionId={}",
        encode_query_value(session_id)
    );
    let headers: [(&str, &str); 0] = [];
    let request = ClientRequest {
        protocol: &target.protocol,
        ip: &target.ip,
        port: target.port,
        method: "POST",
        path_and_query: &path,
        headers: &headers,
        body: BodySource::Empty,
        timeout: Duration::from_secs(5),
        identity,
        expected_fingerprint: target.fingerprint.as_deref(),
        captured_fingerprint: None,
        cancel: None,
        max_response: 1024,
        on_progress: None,
    };
    let _ = http::request(&request);
}

enum WorkerMsg {
    Started(usize),
    Progress(usize, u64),
    Done {
        index: usize,
        ok: bool,
        cancelled: bool,
        error: Option<String>,
    },
}

/// Sends `paths` to `target` and returns the final snapshot. Temporary zip
/// files and the working directory are cleaned up before returning.
#[must_use]
pub fn send_files(params: SendParams) -> SendSnapshot {
    let SendParams {
        target,
        paths,
        info,
        identity,
        cancel,
        on_state,
        concurrency,
        tmp_root,
        prepare_timeout,
        create_checksums,
    } = params;
    let work_dir = tmp_root.unwrap_or_else(|| {
        std::env::temp_dir()
            .join("mcl-localsend-send")
            .join(random_token(6))
    });
    let mut tracker = Tracker::new(on_state);
    let raw_result = send_inner(
        &target,
        &paths,
        &info,
        identity.as_ref(),
        &cancel,
        &mut tracker,
        &work_dir,
        concurrency.clamp(1, MAX_UPLOAD_WORKERS),
        prepare_timeout,
        create_checksums,
    );
    if !work_dir.exists() || raw_result.0.is_empty() {
        let _ = std::fs::remove_dir_all(&work_dir);
    }
    for temp in raw_result.0 {
        let _ = std::fs::remove_file(temp);
    }
    let _ = std::fs::remove_dir_all(&work_dir);
    raw_result.1
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
#[allow(clippy::never_loop)]
fn send_inner(
    target: &SendTarget,
    paths: &[PathBuf],
    info: &Value,
    identity: Option<&Identity>,
    cancel: &CancelToken,
    tracker: &mut Tracker,
    work_dir: &Path,
    concurrency: usize,
    prepare_timeout: Duration,
    create_checksums: bool,
) -> (Vec<PathBuf>, SendSnapshot) {
    tracker.emit(true, |state| {
        "preparing".clone_into(&mut state.phase);
        state.error = None;
    });

    let (metas, temp_files) = match build_file_metas(paths, work_dir) {
        Ok(value) => value,
        Err(message) => {
            tracker.emit(true, |state| {
                "failed".clone_into(&mut state.phase);
                state.error = Some(message);
            });
            return (Vec::new(), tracker.state.clone());
        }
    };
    if metas.is_empty() {
        tracker.emit(true, |state| {
            "failed".clone_into(&mut state.phase);
            state.error = Some("没有可发送的文件".to_owned());
        });
        return (temp_files, tracker.state.clone());
    }

    let total_bytes: u64 = metas.iter().map(|meta| meta.size).sum();
    let mut hashes: Vec<Option<String>> = vec![None; metas.len()];
    if create_checksums {
        for (index, meta) in metas.iter().enumerate() {
            if !cancel.wait_if_paused() {
                tracker.emit(true, |state| "cancelled".clone_into(&mut state.phase));
                return (temp_files, tracker.state.clone());
            }
            if let Ok(mut file) = File::open(&meta.source_path) {
                let mut hash = sha2::Sha256::new();
                let mut buffer = vec![0_u8; 64 * 1024];
                let mut ok = true;
                loop {
                    match file.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(read) => hash.update(&buffer[..read]),
                        Err(_) => {
                            ok = false;
                            break;
                        }
                    }
                }
                if ok {
                    hashes[index] = Some(crate::protocol::hex_encode(&hash.finalize()));
                }
            }
        }
    }
    tracker.emit(true, |state| {
        state.files = metas
            .iter()
            .map(|meta| SendFileState {
                id: meta.id.clone(),
                name: meta.file_name.clone(),
                size: meta.size,
                sent: 0,
                state: "pending".to_owned(),
                error: None,
            })
            .collect();
        state.total_bytes = total_bytes;
        "waiting".clone_into(&mut state.phase);
    });

    let session: Value;
    loop {
        if !cancel.wait_if_paused() {
            tracker.emit(true, |state| "cancelled".clone_into(&mut state.phase));
            return (temp_files, tracker.state.clone());
        }
        let result = prepare_upload(
            target,
            info,
            &metas,
            &hashes,
            None,
            identity,
            cancel,
            prepare_timeout,
        );
        let (status, body) = match result {
            Ok(value) => value,
            Err(HttpError::Cancelled) => {
                tracker.emit(true, |state| "cancelled".clone_into(&mut state.phase));
                return (temp_files, tracker.state.clone());
            }
            Err(error) => {
                tracker.emit(true, |state| {
                    "failed".clone_into(&mut state.phase);
                    state.error = Some(format!("无法连接到接收设备：{error}"));
                });
                return (temp_files, tracker.state.clone());
            }
        };
        if status == 200 {
            let valid = body.as_ref().is_some_and(|value| {
                value.get("sessionId").is_some_and(Value::is_string)
                    && value.get("files").is_some_and(Value::is_object)
            });
            if !valid {
                tracker.emit(true, |state| {
                    "failed".clone_into(&mut state.phase);
                    state.error = Some("接收端响应格式错误".to_owned());
                });
                return (temp_files, tracker.state.clone());
            }
            session = body.unwrap_or_else(|| json!({}));
            break;
        }
        if status == 204 {
            tracker.emit(true, |state| {
                "completed".clone_into(&mut state.phase);
                state.note = Some("接收端无需传输文件".to_owned());
            });
            return (temp_files, tracker.state.clone());
        }
        let message = match status {
            401 => "对方需要 PIN 码才能接收".to_owned(),
            403 => "对方拒绝了本次传输".to_owned(),
            409 => "对方正在接收其他传输，请稍后再试".to_owned(),
            429 => "请求过于频繁，请稍后再试".to_owned(),
            other => {
                let detail = status_message(other);
                if detail.is_empty() {
                    format!("对方返回错误（{other}）")
                } else {
                    format!("对方返回错误（{other} {detail}）")
                }
            }
        };
        tracker.emit(true, |state| {
            "failed".clone_into(&mut state.phase);
            state.error = Some(message);
        });
        return (temp_files, tracker.state.clone());
    }

    let session_id = session
        .get("sessionId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let token_map = session
        .get("files")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if session_id.is_empty() {
        tracker.emit(true, |state| {
            "failed".clone_into(&mut state.phase);
            state.error = Some("接收端响应格式错误".to_owned());
        });
        return (temp_files, tracker.state.clone());
    }

    let mut upload_queue: VecDeque<(usize, SendFileMeta, String)> = VecDeque::new();
    let mut skipped_indices: Vec<usize> = Vec::new();
    for (index, meta) in metas.iter().enumerate() {
        match token_map.get(&meta.id).and_then(Value::as_str) {
            Some(token) if !token.is_empty() => {
                upload_queue.push_back((index, meta.clone(), token.to_owned()));
            }
            _ => skipped_indices.push(index),
        }
    }
    tracker.emit(true, |state| {
        for index in skipped_indices {
            if let Some(file) = state.files.get_mut(index) {
                "skipped".clone_into(&mut file.state);
                file.error = Some("对方未接受该文件".to_owned());
            }
        }
        "transferring".clone_into(&mut state.phase);
    });

    let queue = Arc::new(Mutex::new(upload_queue));
    let failure: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let (tx, rx) = mpsc::channel::<WorkerMsg>();
    let total_items = queue
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .len();
    let worker_count = concurrency.min(total_items.max(1));
    let mut handles = Vec::new();
    for _ in 0..worker_count {
        let queue = Arc::clone(&queue);
        let failure = Arc::clone(&failure);
        let tx: ChannelSender<WorkerMsg> = tx.clone();
        let target = target.clone();
        let identity = identity.cloned();
        let cancel = cancel.clone();
        let session_id = session_id.clone();
        let handle = thread::Builder::new()
            .name("mcl-localsend-upload".to_owned())
            .stack_size(512 * 1024)
            .spawn(move || {
                loop {
                    if !cancel.wait_if_paused()
                        || failure
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .is_some()
                    {
                        break;
                    }
                    let next = queue
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .pop_front();
                    let Some((index, meta, token)) = next else {
                        break;
                    };
                    let _ = tx.send(WorkerMsg::Started(index));
                    let progress_tx = tx.clone();
                    let on_progress = move |sent: u64| {
                        let _ = progress_tx.send(WorkerMsg::Progress(index, sent));
                    };
                    match upload_one(
                        &target,
                        identity.as_ref(),
                        &session_id,
                        &meta,
                        &token,
                        &cancel,
                        &on_progress,
                    ) {
                        Ok(200) => {
                            let _ = tx.send(WorkerMsg::Done {
                                index,
                                ok: true,
                                cancelled: false,
                                error: None,
                            });
                        }
                        Ok(status) => {
                            let message = if status_message(status).is_empty() {
                                format!("错误 {status}")
                            } else {
                                status_message(status).to_owned()
                            };
                            record_failure(&failure, &meta, &message);
                            let _ = tx.send(WorkerMsg::Done {
                                index,
                                ok: false,
                                cancelled: false,
                                error: Some(message),
                            });
                        }
                        Err(HttpError::Cancelled) => {
                            let _ = tx.send(WorkerMsg::Done {
                                index,
                                ok: false,
                                cancelled: true,
                                error: Some("已取消".to_owned()),
                            });
                        }
                        Err(error) => {
                            let message = error.to_string();
                            record_failure(&failure, &meta, &message);
                            let _ = tx.send(WorkerMsg::Done {
                                index,
                                ok: false,
                                cancelled: false,
                                error: Some(message),
                            });
                        }
                    }
                }
            });
        if let Ok(handle) = handle {
            handles.push(handle);
        }
    }
    drop(tx);

    while let Ok(message) = rx.recv() {
        match message {
            WorkerMsg::Started(index) => {
                tracker.emit(true, |state| {
                    if let Some(file) = state.files.get_mut(index) {
                        "uploading".clone_into(&mut file.state);
                    }
                });
            }
            WorkerMsg::Progress(index, sent) => {
                let size = tracker.state.files.get(index).map_or(0, |file| file.size);
                tracker.emit(false, |state| {
                    if let Some(file) = state.files.get_mut(index) {
                        file.sent = sent.min(size);
                    }
                });
            }
            WorkerMsg::Done {
                index,
                ok,
                cancelled,
                error,
            } => {
                tracker.emit(true, |state| {
                    if let Some(file) = state.files.get_mut(index) {
                        if ok {
                            "done".clone_into(&mut file.state);
                            file.sent = file.size;
                        } else {
                            "failed".clone_into(&mut file.state);
                            file.error = Some(if cancelled {
                                "已取消".to_owned()
                            } else {
                                error.unwrap_or_default()
                            });
                        }
                    }
                });
            }
        }
    }
    for handle in handles {
        let _ = handle.join();
    }

    if cancel.is_cancelled() {
        cancel_remote(target, &session_id, identity);
        tracker.emit(true, |state| "cancelled".clone_into(&mut state.phase));
        return (temp_files, tracker.state.clone());
    }
    let failed = failure
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    if let Some(message) = failed {
        cancel_remote(target, &session_id, identity);
        tracker.emit(true, |state| {
            "failed".clone_into(&mut state.phase);
            state.error = Some(message);
        });
        return (temp_files, tracker.state.clone());
    }
    tracker.emit(true, |state| "completed".clone_into(&mut state.phase));
    (temp_files, tracker.state.clone())
}

fn record_failure(failure: &Arc<Mutex<Option<String>>>, meta: &SendFileMeta, message: &str) {
    let mut slot = failure
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if slot.is_none() {
        *slot = Some(format!("发送“{}”失败：{message}", meta.file_name));
    }
}

#[allow(dead_code)]
fn _device_info_type_check(_: DeviceInfo) {}
