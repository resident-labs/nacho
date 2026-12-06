use std::collections::BTreeMap;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpListener;
use tokio_tungstenite::accept_hdr_async;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{Request as WsReq, Response as WsResp};

use super::*;
use crate::stream_exec::{
    ExportFileReq, SandboxStreamEvent, StreamExecError, StreamExecOpenReq, StreamExecStart,
    StreamOptions, StreamTerminal, build_tls_connector, export_file_via_host, open_stream_direct,
    open_stream_with_options, session_identity_via_host, ws_exec_url,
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
fn wss_connector_and_default_rustls_builder_work_with_aws_lc_rs() {
    let connector = build_tls_connector().expect("explicit aws-lc-rs rustls connector");
    assert!(matches!(
        connector,
        tokio_tungstenite::Connector::Rustls(_)
    ));
    let _default_builder = rustls::ClientConfig::builder();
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
        let mut stream = open_stream_with_options(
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
            StreamOptions {
                event_cap: 2,
                write_timeout: Duration::from_millis(200),
                cancel_grace: Duration::from_millis(200),
            },
        )
        .await
        .expect("open stream");

        let drain_res = tokio::time::timeout(Duration::from_secs(2), async {
            while stream.next_event().await.is_some() {}
        })
        .await;
        assert!(drain_res.is_ok(), "overflow drain must terminate promptly");
        assert!(matches!(
            stream.terminal(),
            Some(StreamTerminal::Disconnected(_))
        ));
        let err = stream.disconnect_error().expect("overflow disconnect recorded");
        assert_eq!(err.code, "event_queue_overflow");
        let _ = server.await;
    });
}

async fn spawn_stalled_ws_server() -> (
    std::net::SocketAddr,
    tokio::sync::oneshot::Sender<()>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let (hold_tx, hold_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
        let ws = accept_hdr_async(tcp, |req: &WsReq, mut resp: WsResp| {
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
        let _ = hold_rx.await;
        drop(ws);
    });
    (addr, hold_tx, server)
}

#[test]
fn stalled_peer_cannot_block_independent_cancel_or_event_drain() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    rt.block_on(async {
        let (addr, hold_tx, server) = spawn_stalled_ws_server().await;
        let url = format!("ws://{addr}/compute/sessions/s-1/exec/ws");
        let mut stream = open_stream_with_options(
            &url,
            Some("loopback-token"),
            StreamExecOpenReq {
                session_id: "s-1".to_owned(),
                run_id: "r-stalled".to_owned(),
                start: StreamExecStart {
                    command: "sleep 30".to_owned(),
                    cwd: ".".to_owned(),
                    env: BTreeMap::new(),
                    timeout_ms: None,
                },
                expected_generation: "boot-stalled".to_owned(),
            },
            StreamOptions {
                event_cap: 4,
                write_timeout: Duration::from_millis(150),
                cancel_grace: Duration::from_millis(200),
            },
        )
        .await
        .expect("open stream");

        let cancel_res = tokio::time::timeout(Duration::from_millis(200), stream.cancel())
            .await
            .expect("cancel must return promptly");
        cancel_res.expect("cancel signal accepted");

        let mut saw_exit = false;
        let drain_res = tokio::time::timeout(Duration::from_secs(2), async {
            while let Some(ev) = stream.next_event().await {
                if matches!(ev, SandboxStreamEvent::Exit { .. }) {
                    saw_exit = true;
                }
            }
        })
        .await;
        assert!(
            drain_res.is_ok(),
            "event drain must terminate within cancel grace while peer stays open"
        );
        assert!(!saw_exit, "stalled peer must not produce synthetic Exit");
        assert!(matches!(
            stream.terminal(),
            Some(StreamTerminal::Disconnected(_))
        ));
        let err = stream.disconnect_error().expect("disconnect error recorded");
        assert_eq!(err.code, "cancelled");
        let _ = hold_tx.send(());
        let _ = server.await;
    });
}

async fn spawn_scripted_ws_server(
    frames_after_start: Vec<Value>,
    wait_cancel_then: Vec<Value>,
) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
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
        for f in frames_after_start {
            let _ = ws.send(Message::Text(f.to_string().into())).await;
        }
        if !wait_cancel_then.is_empty() {
            while let Some(Ok(Message::Text(t))) = ws.next().await {
                if t.contains("\"cancel\"") {
                    break;
                }
            }
            for f in wait_cancel_then {
                let _ = ws.send(Message::Text(f.to_string().into())).await;
            }
        }
        let _ = ws.close(None).await;
    });
    (addr, server)
}

async fn open_scripted_stream(
    addr: std::net::SocketAddr,
    run_id: &str,
    opts: StreamOptions,
) -> crate::stream_exec::SandboxExecStream {
    open_stream_with_options(
        &format!("ws://{addr}/compute/sessions/s-1/exec/ws"),
        Some("loopback-token"),
        StreamExecOpenReq {
            session_id: "s-1".to_owned(),
            run_id: run_id.to_owned(),
            start: StreamExecStart {
                command: "run".to_owned(),
                cwd: ".".to_owned(),
                env: BTreeMap::new(),
                timeout_ms: None,
            },
            expected_generation: format!("boot-{run_id}"),
        },
        opts,
    )
    .await
    .expect("open stream")
}

#[test]
fn cancel_ack_succeeds_with_backlogged_output_and_skips_revoked_callbacks() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    rt.block_on(async {
        let (addr, server) = spawn_scripted_ws_server(
            vec![
                json!({ "type": "stdout", "chunk": "a\n" }),
                json!({ "type": "tool_req", "id": "late-1", "method": "echo", "params": {} }),
            ],
            vec![
                json!({ "type": "stdout", "chunk": "b\n" }),
                json!({ "type": "tool_req", "id": "late-2", "method": "echo", "params": {} }),
                json!({ "type": "cancelled" }),
            ],
        )
        .await;
        let opts = StreamOptions {
            event_cap: 2,
            write_timeout: Duration::from_millis(200),
            cancel_grace: Duration::from_secs(1),
        };
        let mut stream = open_scripted_stream(addr, "r-ack", opts).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        stream.cancel().await.expect("cancel");
        for _ in 0..40 {
            if stream.terminal() == Some(StreamTerminal::Cancelled) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(stream.terminal(), Some(StreamTerminal::Cancelled));
        let mut saw_tool_req = false;
        let mut stdout_chunks = Vec::new();
        while let Some(ev) = stream.next_event().await {
            match ev {
                SandboxStreamEvent::ToolReq { .. } => saw_tool_req = true,
                SandboxStreamEvent::Stdout { chunk } => stdout_chunks.push(chunk),
                _ => {}
            }
        }
        assert!(!saw_tool_req, "revoked callbacks must not be delivered after cancel");
        assert_eq!(stdout_chunks, vec!["a\n".to_owned()]);
        let _ = server.await;
    });
}

#[test]
fn remote_terminal_skips_queued_tool_req_without_local_cancel() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    rt.block_on(async {
        let (addr, server) = spawn_scripted_ws_server(
            vec![
                json!({ "type": "tool_req", "id": "stale-cb", "method": "echo", "params": {} }),
                json!({ "type": "exit", "code": 0 }),
            ],
            vec![],
        )
        .await;
        let mut stream = open_scripted_stream(addr, "r-stale-cb", StreamOptions::default()).await;
        let expected_term = StreamTerminal::Exit {
            code: 0,
            output_truncated: false,
        };
        for _ in 0..40 {
            if stream.terminal() == Some(expected_term.clone()) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(stream.terminal(), Some(expected_term));
        assert_eq!(
            stream.next_event().await,
            Some(SandboxStreamEvent::Exit {
                code: 0,
                output_truncated: false,
            })
        );
        assert_eq!(stream.next_event().await, None);
        let _ = server.await;
    });
}

#[test]
fn wire_exit_130_and_failed_map_to_distinct_terminals() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    rt.block_on(async {
        let (addr1, s1) = spawn_scripted_ws_server(
            vec![json!({ "type": "exit", "code": 130, "output_truncated": true })],
            vec![],
        )
        .await;
        let mut st1 = open_scripted_stream(addr1, "r-130", StreamOptions::default()).await;
        assert_eq!(
            st1.next_event().await,
            Some(SandboxStreamEvent::Exit {
                code: 130,
                output_truncated: true,
            })
        );
        assert_eq!(
            st1.terminal(),
            Some(StreamTerminal::Exit {
                code: 130,
                output_truncated: true,
            })
        );
        let _ = s1.await;

        let (addr2, s2) = spawn_scripted_ws_server(
            vec![json!({ "type": "failed", "code": "ipc_read_failed", "message": "boom" })],
            vec![],
        )
        .await;
        let mut st2 = open_scripted_stream(addr2, "r-fail", StreamOptions::default()).await;
        assert_eq!(st2.next_event().await, None);
        assert_eq!(
            st2.terminal(),
            Some(StreamTerminal::Failed(StreamExecError::new(
                "ipc_read_failed",
                "boom"
            )))
        );
        let _ = s2.await;
    });
}
