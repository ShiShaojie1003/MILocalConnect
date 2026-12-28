//! End-to-end `LocalSend` tests over real loopback TLS sockets.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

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
            ..LocalSendConfig::default()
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
            ..LocalSendConfig::default()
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
            ..LocalSendConfig::default()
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
            ..LocalSendConfig::default()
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

#[test]
fn auto_accept_policy_saves_without_manual_confirmation() {
    let root = temp_dir("autoaccept");
    let inbox = root.join("inbox");
    let (event_tx, event_rx) = mpsc::channel::<LocalSendEvent>();
    let service = LocalSendService::start(
        &LocalSendConfig {
            device_name: "Auto Receiver".to_owned(),
            inbox_dir: inbox.clone(),
            data_dir: root.join("data"),
            port: 0,
            discovery: false,
            auto_accept: Some(Arc::new(|sender| sender.alias == "Auto Sender")),
            ..LocalSendConfig::default()
        },
        event_tx,
    )
    .expect("receiver starts");

    let source = root.join("auto.txt");
    std::fs::write(&source, b"auto accepted body").unwrap();
    let target = SendTarget {
        ip: "127.0.0.1".to_owned(),
        port: service.port(),
        protocol: "https".to_owned(),
        fingerprint: Some(service.fingerprint().to_owned()),
    };
    let sender_data = root.join("sender-data");
    let sender_identity = load_or_create(&sender_data.join("identity")).unwrap();
    let info = build_info_ex(
        "Auto Sender",
        &sender_identity.fingerprint,
        service.port(),
        false,
        "Windows",
        "desktop",
        "https",
    );
    let send_root = root.clone();
    let handle = std::thread::spawn(move || {
        send_files(SendParams {
            target,
            paths: vec![source],
            info,
            identity: Some(sender_identity),
            cancel: CancelToken::new(),
            on_state: Box::new(|_| {}),
            concurrency: 1,
            tmp_root: Some(send_root.join("send-tmp")),
            prepare_timeout: Duration::from_secs(10),
            create_checksums: true,
        })
    });

    let mut done = false;
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        match event_rx.recv_timeout(Duration::from_millis(200)) {
            Ok(LocalSendEvent::ReceiveDone(session)) => {
                assert_eq!(session.files[0].file_name, "auto.txt");
                done = true;
                break;
            }
            Ok(_) => {}
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    let final_snapshot = handle.join().expect("sender thread");
    assert!(done, "auto-accepted session must complete without manual accept");
    assert_eq!(final_snapshot.phase, "completed");
    assert_eq!(
        std::fs::read(inbox.join("auto.txt")).unwrap(),
        b"auto accepted body"
    );
    drop(service);
    let _ = std::fs::remove_dir_all(&root);
}

fn prepare_request(
    port: u16,
    fingerprint: &str,
    identity: &mc_localsend::identity::Identity,
    body: &[u8],
) -> u16 {
    let headers = [("Content-Type", "application/json")];
    let request = ClientRequest {
        protocol: "https",
        ip: "127.0.0.1",
        port,
        method: "POST",
        path_and_query: "/api/localsend/v2/prepare-upload",
        headers: &headers,
        body: BodySource::Bytes(body),
        timeout: Duration::from_secs(10),
        identity: Some(identity),
        expected_fingerprint: Some(fingerprint),
        captured_fingerprint: None,
        cancel: None,
        max_response: 1024 * 1024,
        on_progress: None,
    };
    http::request(&request)
        .expect("prepare request reaches receiver")
        .status
}

#[test]
fn newer_pending_request_supersedes_stale_one() {
    let root = temp_dir("supersede");
    let inbox = root.join("inbox");
    let (event_tx, event_rx) = mpsc::channel::<LocalSendEvent>();
    let service = LocalSendService::start(
        &LocalSendConfig {
            device_name: "Retry Receiver".to_owned(),
            inbox_dir: inbox.clone(),
            data_dir: root.join("data"),
            port: 0,
            discovery: false,
            ..LocalSendConfig::default()
        },
        event_tx,
    )
    .expect("receiver starts");
    let client_identity = load_or_create(&root.join("client")).unwrap();
    let info = build_info_ex(
        "Retry Sender",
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
            "f1": {"id": "f1", "fileName": "retry.txt", "size": 3, "fileType": "text/plain"}
        }
    }))
    .unwrap();
    let port = service.port();
    let fingerprint = service.fingerprint().to_owned();

    let first_identity = client_identity.clone();
    let first_fp = fingerprint.clone();
    let first_body = body.clone();
    let first = std::thread::spawn(move || {
        prepare_request(port, &first_fp, &first_identity, &first_body)
    });

    // Wait until the first prepare-upload is parked on the user decision.
    let first_session = loop {
        match event_rx.recv_timeout(Duration::from_secs(10)) {
            Ok(LocalSendEvent::Incoming(session)) => break session,
            Ok(_) => {}
            Err(_) => panic!("first prepare-upload never became incoming"),
        }
    };

    // The phone retries with a fresh prepare-upload from the same sender while
    // the first request is still waiting; the stale one must be superseded
    // instead of making the retry fail with 409.
    let second_identity = client_identity.clone();
    let second_fp = fingerprint.clone();
    let second_body = body.clone();
    let second = std::thread::spawn(move || {
        prepare_request(port, &second_fp, &second_identity, &second_body)
    });

    let mut second_session = None;
    let mut first_removed = false;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && !(second_session.is_some() && first_removed) {
        match event_rx.recv_timeout(Duration::from_millis(200)) {
            Ok(LocalSendEvent::Incoming(session))
                if session.session_id != first_session.session_id =>
            {
                second_session = Some(session);
            }
            Ok(LocalSendEvent::ReceiveRemoved(session))
                if session.session_id == first_session.session_id =>
            {
                first_removed = true;
            }
            Ok(_) => {}
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    let second_session = second_session.expect("retry must become the new incoming session");
    assert!(first_removed, "superseded pending session must be removed");
    assert!(service.decline(&second_session.session_id));

    let first_response = first.join().expect("first request thread");
    let second_response = second.join().expect("second request thread");
    // The stale request must be rejected without a session token; the retry is
    // the only request the receiver waits on.
    assert_eq!(first_response, 403);
    assert_eq!(second_response, 403);
    assert!(!inbox.join("retry.txt").exists());
    drop(service);
    let _ = std::fs::remove_dir_all(&root);
}
