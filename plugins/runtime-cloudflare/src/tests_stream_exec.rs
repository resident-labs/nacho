use std::collections::BTreeMap;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpListener;
use tokio_tungstenite::accept_hdr_async;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{Request as WsReq, Response as WsResp};

use super::*;
use crate::stream_exec::{
    ExportFileReq, StreamExecOpenReq, StreamExecStart, export_file_via_host, open_stream_direct,
    open_stream_with_capacity, session_identity_via_host, ws_exec_url,
};

fn export_ok_response(size_bytes: usize, workspace_id: &str) -> Value {
    json!({
        "status": 200,
        "headers": {},
        "body": json!({
            "bytes_base64": "aGVsbG8=",
            "size_bytes": size_bytes,
            "generation": "boot-1",
            "workspace_id": workspace_id
        }).to_string()
    })
}

#[test]
fn export_file_rejects_bad_inputs_before_http() {
    let host = with_config();
    let cfg = config();
    let bad_path = block_on(export_file_via_host(
        &host,
        &cfg,
        &ExportFileReq {
            session_id: "s1".to_owned(),
            path: "../secret".to_owned(),
            max_bytes: 1024,
            expected_generation: "boot-1".to_owned(),
            expected_workspace_id: "ws-1".to_owned(),
        },
    ))
    .expect_err("traversal");
    assert_eq!(bad_path.code, "invalid_path");

    let empty_ws = block_on(export_file_via_host(
        &host,
        &cfg,
        &ExportFileReq {
            session_id: "s1".to_owned(),
            path: "out/img.png".to_owned(),
            max_bytes: 1024,
            expected_generation: "boot-1".to_owned(),
            expected_workspace_id: " ".to_owned(),
        },
    ))
    .expect_err("empty ws");
    assert_eq!(empty_ws.code, "invalid_input");
    assert!(host.http_requests().is_empty());
}

#[test]
fn export_file_validates_generation_workspace_and_decoded_length() {
    let host = with_config();
    let cfg = config();
    {
        let mut http = host.http_responses.lock().unwrap();
        http.push_back(export_ok_response(5, "ws-other"));
        http.push_back(export_ok_response(99, "ws-1"));
        http.push_back(export_ok_response(5, "ws-1"));
        http.push_back(export_ok_response(5, "ws-1"));
    }

    let req = ExportFileReq {
        session_id: "s1".to_owned(),
        path: "out/img.png".to_owned(),
        max_bytes: 1024,
        expected_generation: "boot-1".to_owned(),
        expected_workspace_id: "ws-1".to_owned(),
    };
    assert_eq!(
        block_on(export_file_via_host(&host, &cfg, &req))
            .expect_err("ws mismatch")
            .code,
        "workspace_mismatch"
    );
    assert_eq!(
        block_on(export_file_via_host(&host, &cfg, &req))
            .expect_err("size mismatch")
            .code,
        "cloudflare_decode"
    );
    let capped = ExportFileReq {
        max_bytes: 3,
        ..req.clone()
    };
    assert_eq!(
        block_on(export_file_via_host(&host, &cfg, &capped))
            .expect_err("too large")
            .code,
        "payload_too_large"
    );

    let ok = block_on(export_file_via_host(&host, &cfg, &req)).expect("valid export");
    assert_eq!(ok.bytes_base64, "aGVsbG8=");
    assert_eq!(ok.size_bytes, 5);
    assert_eq!(ok.generation, "boot-1");
    assert_eq!(ok.workspace_id, "ws-1");
    let expected_url = format!("{}/compute/sessions/s1/export", worker_url());
    assert_eq!(
        host.http_requests()[0]["url"].as_str(),
        Some(expected_url.as_str())
    );
}

#[test]
fn session_identity_reads_generation_and_workspace_id_from_compute_status() {
    let host = with_http(json!({
        "session_id": "s1",
        "runtime_id": "cloudflare",
        "state": "awake",
        "generation": "boot-42",
        "workspace_id": "ws-99"
    }));
    let cfg = config();
    let id = block_on(session_identity_via_host(&host, &cfg, "s1")).expect("identity");
    assert_eq!(id.generation.as_deref(), Some("boot-42"));
    assert_eq!(id.workspace_id.as_deref(), Some("ws-99"));
    let expected_url = format!("{}/compute/sessions/s1/status", worker_url());
    assert_eq!(
        host.http_requests()[0]["url"].as_str(),
        Some(expected_url.as_str())
    );
}

#[test]
fn ws_exec_url_and_open_stream_enforce_generation_and_tls_for_remote_bearer() {
    assert_eq!(
        ws_exec_url("https://nacho.acct.workers.dev/", "s-1").unwrap(),
        "wss://nacho.acct.workers.dev/compute/sessions/s-1/exec/ws"
    );
    assert_eq!(
        ws_exec_url("http://127.0.0.1:8787", "s-2").unwrap(),
        "ws://127.0.0.1:8787/compute/sessions/s-2/exec/ws"
    );

    let start = StreamExecStart {
        command: "echo hi".to_owned(),
        cwd: ".".to_owned(),
        env: BTreeMap::new(),
        timeout_ms: None,
    };

    let empty_gen = block_on(open_stream_direct(
        "wss://nacho.acct.workers.dev/compute/sessions/s-1/exec/ws",
        Some("secret-token"),
        StreamExecOpenReq {
            session_id: "s-1".to_owned(),
            run_id: "r-1".to_owned(),
            start: start.clone(),
            expected_generation: " ".to_owned(),
        },
    ))
    .err()
    .expect("empty generation");
    assert_eq!(empty_gen.code, "invalid_input");

    let plaintext = block_on(open_stream_direct(
        "ws://nacho.acct.workers.dev/compute/sessions/s-1/exec/ws",
        Some("secret-token"),
        StreamExecOpenReq {
            session_id: "s-1".to_owned(),
            run_id: "r-1".to_owned(),
            start,
            expected_generation: "boot-1".to_owned(),
        },
    ))
    .err()
    .expect("insecure transport");
    assert_eq!(plaintext.code, "insecure_transport");
}

async fn spawn_noisy_ws_server() -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
        let mut ws = accept_hdr_async(tcp, |req: &WsReq, mut resp: WsResp| {
            let expected = req
                .headers()
                .get("x-nacho-expected-generation")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_owned();
            resp.headers_mut().insert(
                "x-nacho-sandbox-generation",
                expected.parse().expect("header"),
            );
            Ok(resp)
        })
        .await
        .expect("ws accept");
        let _ = ws.next().await;
        for i in 0..32 {
            let frame = json!({ "type": "stdout", "chunk": format!("line-{i}\n") }).to_string();
            if ws.send(Message::Text(frame.into())).await.is_err() {
                break;
            }
        }
        while let Some(Ok(msg)) = ws.next().await {
            if matches!(msg, Message::Close(_)) {
                break;
            }
        }
    });
    (addr, server)
}

#[test]
fn noisy_stream_with_slow_consumer_does_not_stall_and_reports_overflow() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    rt.block_on(async {
        let (addr, server) = spawn_noisy_ws_server().await;
        let url = format!("ws://{addr}/compute/sessions/s-1/exec/ws");
        let mut stream = open_stream_with_capacity(
            &url,
            Some("loopback-token"),
            StreamExecOpenReq {
                session_id: "s-1".to_owned(),
                run_id: "r-noisy".to_owned(),
                start: StreamExecStart {
                    command: "yes".to_owned(),
                    cwd: ".".to_owned(),
                    env: BTreeMap::new(),
                    timeout_ms: None,
                },
                expected_generation: "boot-noisy".to_owned(),
            },
            2,
        )
        .await
        .expect("open stream");

        tokio::time::sleep(Duration::from_millis(100)).await;
        let cancel_outcome = tokio::time::timeout(Duration::from_secs(2), stream.cancel()).await;
        assert!(cancel_outcome.is_ok(), "cancel must not stall on full event queue");

        while stream.next_event().await.is_some() {}
        let err = stream.disconnect_error().expect("overflow disconnect recorded");
        assert_eq!(err.code, "event_queue_overflow");
        let _ = server.await;
    });
}
