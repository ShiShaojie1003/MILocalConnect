//! End-to-end `LocalSend` tests over real loopback TLS sockets.

use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

use mc_localsend::http::{BodySource, CancelToken, ClientRequest};
use mc_localsend::identity::load_or_create;
use mc_localsend::protocol::{self, build_info_ex};
use mc_localsend::sender::{SendParams, SendTarget, send_files};
use mc_localsend::{LocalSendConfig, LocalSendEvent, LocalSendService, PROTOCOL_VERSION, http};
use serde_json::json;

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "mc-localsend-it-{name}-{}",
        protocol::random_token(5)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn sender_upload_is_accepted_and_saved_over_pinned_tls() {
    let root = temp_dir("accept");
    let inbox = root.join("inbox");
    let data = root.join("data");
    let (event_tx, event_rx) = mpsc::channel::<LocalSendEvent>();
    let service = LocalSendService::start(
        &LocalSendConfig {
            device_name: "Test Receiver".to_owned(),
            inbox_dir: inbox.clone(),
            data_dir: data,
            port: 0,
            discovery: false,
        },
        event_tx,
    )
    .expect("receiver starts");

    let source = root.join("hello.txt");
    std::fs::write(&source, b"hello localsend").unwrap();
    let target = SendTarget {
        ip: "127.0.0.1".to_owned(),
        port: service.port(),
        protocol: "https".to_owned(),
        fingerprint: Some(service.fingerprint().to_owned()),
    };
    let sender_data = root.join("sender-data");
    let sender_identity = load_or_create(&sender_data.join("identity")).unwrap();
    let info = build_info_ex(
        "Test Sender",
        &sender_identity.fingerprint,
        service.port(),
        false,
        "Windows",
        "desktop",
        "https",
    );
    let (send_tx, _send_rx) = mpsc::channel();
    let send_root = root.clone();
    let handle = std::thread::spawn(move || {
        send_files(SendParams {
            target,
            paths: vec![source],
            info,
            identity: Some(sender_identity),
            cancel: CancelToken::new(),
            on_state: Box::new(move |snapshot| {
                let _ = send_tx.send(snapshot);
            }),
            concurrency: 2,
            tmp_root: Some(send_root.join("send-tmp")),
            prepare_timeout: Duration::from_secs(10),
            create_checksums: true,
        })
    });

    let mut accepted = false;
    let mut done = false;
    for _ in 0..200 {
        match event_rx.recv_timeout(Duration::from_millis(100)) {
            Ok(LocalSendEvent::Incoming(session)) => {
                assert_eq!(session.sender.alias, "Test Sender");
                assert_eq!(session.files.len(), 1);
                assert_eq!(session.files[0].file_name, "hello.txt");
                assert!(service.accept(&session.session_id));
                accepted = true;
            }
            Ok(LocalSendEvent::ReceiveDone(session)) => {
                assert_eq!(session.files[0].file_name, "hello.txt");
                done = true;
            }
            Ok(_) => {}
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if accepted && done {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        if accepted && done {
            break;
        }
    }
    let final_snapshot = handle.join().expect("sender thread");
    assert!(accepted, "receiver must emit an incoming request");
    assert!(done, "receiver must complete the session");
    assert_eq!(final_snapshot.phase, "completed");
    assert_eq!(final_snapshot.sent_bytes, 15);
    let saved = inbox.join("hello.txt");
    assert_eq!(std::fs::read(&saved).unwrap(), b"hello localsend");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn declined_request_is_rejected_and_leaves_no_file() {
    let root = temp_dir("decline");
    let inbox = root.join("inbox");
    let (event_tx, event_rx) = mpsc::channel::<LocalSendEvent>();
    let service = LocalSendService::start(
        &LocalSendConfig {
            device_name: "Declining Receiver".to_owned(),
            inbox_dir: inbox.clone(),
            data_dir: root.join("data"),
            port: 0,
            discovery: false,
        },
        event_tx,
    )
    .expect("receiver starts");
    let client_identity = load_or_create(&root.join("client")).unwrap();
    let info = build_info_ex(
        "Rejected Sender",
        &client_identity.fingerprint,
        1,
        false,
        "Windows",
        "desktop",
        "https",
    );
    let body = serde_json::to_vec(&json!({
        "info": info,
        "files": {
            "f1": {"id": "f1", "fileName": "secret.txt", "size": 3, "fileType": "text/plain"}
        }
    }))
    .unwrap();
    let sender_info = info.clone();
    let port = service.port();
    let fingerprint = service.fingerprint().to_owned();
    let responder = std::thread::spawn(move || {
        for _ in 0..100 {
            if let Ok(LocalSendEvent::Incoming(session)) =
                event_rx.recv_timeout(Duration::from_millis(100))
            {
                assert!(service.decline(&session.session_id));
                return session;
            }
        }
        panic!("no incoming session observed");
    });
    let headers = [("Content-Type", "application/json")];
    let request = ClientRequest {
        protocol: "https",
        ip: "127.0.0.1",
        port,
        method: "POST",
        path_and_query: "/api/localsend/v2/prepare-upload",
        headers: &headers,
        body: BodySource::Bytes(&body),
        timeout: Duration::from_secs(5),
        identity: Some(&client_identity),
        expected_fingerprint: Some(&fingerprint),
        captured_fingerprint: None,
        cancel: None,
        max_response: 1024 * 1024,
        on_progress: None,
    };
    let response = http::request(&request).expect("request reaches receiver");
    let session = responder.join().expect("responder");
    assert_eq!(response.status, 403);
    assert_eq!(session.files[0].file_name, "secret.txt");
    assert!(!inbox.join("secret.txt").exists());
    let _ = sender_info;
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn wrong_pinned_fingerprint_aborts_tls_handshake() {
    let root = temp_dir("pin");
    let (event_tx, event_rx) = mpsc::channel::<LocalSendEvent>();
    let service = LocalSendService::start(
        &LocalSendConfig {
            device_name: "Receiver".to_owned(),
            inbox_dir: root.join("inbox"),
            data_dir: root.join("data"),
            port: 0,
            discovery: false,
        },
        event_tx,
    )
    .expect("receiver starts");
    let client_identity = load_or_create(&root.join("client")).unwrap();
    let headers: [(&str, &str); 0] = [];
    let request = ClientRequest {
        protocol: "https",
        ip: "127.0.0.1",
        port: service.port(),
        method: "GET",
        path_and_query: "/api/localsend/v2/info",
        headers: &headers,
        body: BodySource::Empty,
        timeout: Duration::from_secs(2),
        identity: Some(&client_identity),
        expected_fingerprint: Some(
            "0000000000000000000000000000000000000000000000000000000000000000",
        ),
        captured_fingerprint: None,
        cancel: None,
        max_response: 1024 * 1024,
        on_progress: None,
    };
    let result = http::request(&request);
    assert!(result.is_err(), "mismatched pin must reject the handshake");
    drop(service);
    drop(event_rx);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn info_endpoint_describes_the_receiver() {
    let root = temp_dir("info");
    let (event_tx, _event_rx) = mpsc::channel::<LocalSendEvent>();
    let service = LocalSendService::start(
        &LocalSendConfig {
            device_name: "Info Device".to_owned(),
            inbox_dir: root.join("inbox"),
            data_dir: root.join("data"),
            port: 0,
            discovery: false,
        },
        event_tx,
    )
    .expect("receiver starts");
    let info = service.device_info();
    assert_eq!(info["alias"], "Info Device");
    assert_eq!(info["version"], PROTOCOL_VERSION);
    assert_eq!(info["port"], service.port());
    let client_identity = load_or_create(&root.join("client")).unwrap();
    let headers: [(&str, &str); 0] = [];
    let request = ClientRequest {
        protocol: "https",
        ip: "127.0.0.1",
        port: service.port(),
        method: "GET",
        path_and_query: "/api/localsend/v2/info",
        headers: &headers,
        body: BodySource::Empty,
        timeout: Duration::from_secs(2),
        identity: Some(&client_identity),
        expected_fingerprint: Some(service.fingerprint()),
        captured_fingerprint: None,
        cancel: None,
        max_response: 1024 * 1024,
        on_progress: None,
    };
    let response = http::request(&request).expect("info reachable");
    assert_eq!(response.status, 200);
    let json = response.json().expect("json body");
    assert_eq!(json["alias"], "Info Device");
    assert_eq!(json["fingerprint"], service.fingerprint());
    drop(service);
    let _ = std::fs::remove_dir_all(&root);
}
