use std::net::SocketAddr;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

use crate::router;
use crate::state::AppState;

async fn spawn_test_server_with_init(
    hydrated: bool,
) -> (tempfile::TempDir, SocketAddr, String, tokio::task::JoinHandle<()>) {
    let dir = tempfile::tempdir().unwrap_or_else(|_| unreachable!());
    let ws = dir.path().join("workspace");
    let cargo = dir.path().join("cargo");
    let persist = dir.path().join("persist");
    std::fs::create_dir_all(&ws).unwrap_or_else(|_| unreachable!());
    std::fs::create_dir_all(&cargo).unwrap_or_else(|_| unreachable!());
    std::fs::create_dir_all(&persist).unwrap_or_else(|_| unreachable!());
    let state = AppState::new(ws, cargo, persist);
    if hydrated {
        let _ = state.mark_hydrated().await;
    }
    let generation = state.generation.clone();
    let app = router(state);
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap_or_else(|_| unreachable!());
    let addr = listener.local_addr().unwrap_or_else(|_| unreachable!());
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (dir, addr, generation, handle)
}

async fn spawn_test_server() -> (tempfile::TempDir, SocketAddr, String, tokio::task::JoinHandle<()>) {
    spawn_test_server_with_init(true).await
}

fn ws_request(addr: SocketAddr, expected_generation: Option<&str>) -> tokio_tungstenite::tungstenite::http::Request<()> {
    let mut req = format!("ws://{addr}/exec/ws")
        .into_client_request()
        .unwrap_or_else(|_| unreachable!());
    if let Some(gen_id) = expected_generation {
        req.headers_mut().insert(
            "x-nacho-expected-generation",
            gen_id.parse().unwrap_or_else(|_| unreachable!()),
        );
    }
    req
}

#[tokio::test]
async fn ws_exec_rejects_missing_or_stale_generation_without_starting_process() {
    let (dir, addr, _gen_id, server) = spawn_test_server().await;
    let marker = dir.path().join("workspace").join("should-not-exist");

    let missing = connect_async(ws_request(addr, None)).await;
    assert!(missing.is_err());

    let stale = connect_async(ws_request(addr, Some("boot-wrong"))).await;
    assert!(stale.is_err());
    assert!(!marker.exists());

    server.abort();
}

#[tokio::test]
async fn ws_exec_rejects_uninitialized_checkout_with_409() {
    let (_dir, addr, gen_id, server) = spawn_test_server_with_init(false).await;
    let Err(err) = connect_async(ws_request(addr, Some(&gen_id))).await else {
        unreachable!("expected uninitialized WS exec to be rejected");
    };
    match err {
        tokio_tungstenite::tungstenite::Error::Http(resp) => {
            assert_eq!(resp.status().as_u16(), 409);
            let body = resp
                .body()
                .as_deref()
                .map(|b| String::from_utf8_lossy(b).into_owned())
                .unwrap_or_default();
            assert!(
                body.contains("checkout_uninitialized"),
                "unexpected body: {body}"
            );
        }
        other => unreachable!("expected HTTP 409 response, got {other:?}"),
    }
    server.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn ws_exec_streams_stdout_and_roundtrips_tool_req_res_over_inherited_fd() {
    let (_dir, addr, gen_id, server) = spawn_test_server().await;
    let (mut ws, resp) = connect_async(ws_request(addr, Some(&gen_id)))
        .await
        .unwrap_or_else(|_| unreachable!());
    assert_eq!(
        resp.headers()
            .get("x-nacho-sandbox-generation")
            .and_then(|v| v.to_str().ok()),
        Some(gen_id.as_str())
    );

    let script = concat!(
        "python3 -c 'import os, socket, json; ",
        "s = socket.fromfd(int(os.environ[\"NACHO_TOOL_FD\"]), socket.AF_UNIX, socket.SOCK_STREAM); ",
        "s.sendall((json.dumps({\"id\":\"t1\",\"method\":\"echo\",\"params\":{\"x\":1}}) + \"\\n\").encode()); ",
        "data = s.recv(4096).decode().strip(); ",
        "print(\"REPLY:\" + data, flush=True)'"
    );
    ws.send(Message::Text(
        json!({ "command": script, "cwd": "." }).to_string().into(),
    ))
    .await
    .unwrap_or_else(|_| unreachable!());

    let mut stdout = String::new();
    let mut exit_code = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline {
        let Some(Ok(Message::Text(text))) = ws.next().await else {
            break;
        };
        let val: Value = serde_json::from_str(text.as_str()).unwrap_or(Value::Null);
        match val["type"].as_str() {
            Some("stdout") => stdout.push_str(val["chunk"].as_str().unwrap_or_default()),
            Some("tool_req") => {
                assert_eq!(val["id"], json!("t1"));
                assert_eq!(val["method"], json!("echo"));
                ws.send(Message::Text(
                    json!({
                        "type": "tool_res",
                        "id": "t1",
                        "result": { "ok": true, "n": 42 }
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap_or_else(|_| unreachable!());
            }
            Some("exit") => {
                exit_code = val["code"].as_i64();
                break;
            }
            _ => {}
        }
    }
    assert_eq!(exit_code, Some(0));
    assert!(stdout.contains("\"n\":42"), "stdout was: {stdout}");
    server.abort();
}

#[cfg(unix)]
async fn wait_for_tool_req(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    expected_id: &str,
) {
    loop {
        let Some(Ok(Message::Text(text))) = ws.next().await else {
            unreachable!();
        };
        let val: Value = serde_json::from_str(text.as_str()).unwrap_or(Value::Null);
        if val["type"] == "tool_req" {
            assert_eq!(val["id"], json!(expected_id));
            break;
        }
    }
}

#[cfg(unix)]
async fn collect_stdout_until_exit(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) -> String {
    let mut out = String::new();
    while let Some(Ok(Message::Text(text))) = ws.next().await {
        let val: Value = serde_json::from_str(text.as_str()).unwrap_or(Value::Null);
        match val["type"].as_str() {
            Some("stdout") => out.push_str(val["chunk"].as_str().unwrap_or_default()),
            Some("exit") => break,
            _ => {}
        }
    }
    out
}

#[cfg(unix)]
#[tokio::test]
async fn ws_exec_isolates_concurrent_runs_with_overlapping_request_ids() {
    let (_dir, addr, gen_id, server) = spawn_test_server().await;
    let (mut ws_a, _) = connect_async(ws_request(addr, Some(&gen_id)))
        .await
        .unwrap_or_else(|_| unreachable!());
    let (mut ws_b, _) = connect_async(ws_request(addr, Some(&gen_id)))
        .await
        .unwrap_or_else(|_| unreachable!());

    let script = concat!(
        "python3 -c 'import os, socket, json; ",
        "s = socket.fromfd(int(os.environ[\"NACHO_TOOL_FD\"]), socket.AF_UNIX, socket.SOCK_STREAM); ",
        "s.sendall((json.dumps({\"id\":\"req-1\",\"method\":\"policy_check\",\"params\":{}}) + \"\\n\").encode()); ",
        "data = s.recv(4096).decode().strip(); ",
        "print(data, flush=True)'"
    );
    ws_a.send(Message::Text(json!({ "command": script }).to_string().into()))
        .await
        .unwrap_or_else(|_| unreachable!());
    ws_b.send(Message::Text(json!({ "command": script }).to_string().into()))
        .await
        .unwrap_or_else(|_| unreachable!());

    tokio::time::timeout(Duration::from_secs(5), wait_for_tool_req(&mut ws_a, "req-1"))
        .await
        .unwrap_or_else(|_| unreachable!());
    tokio::time::timeout(Duration::from_secs(5), wait_for_tool_req(&mut ws_b, "req-1"))
        .await
        .unwrap_or_else(|_| unreachable!());

    ws_a.send(Message::Text(
        json!({ "type": "tool_res", "id": "req-1", "result": { "owner": "run-A" } })
            .to_string()
            .into(),
    ))
    .await
    .unwrap_or_else(|_| unreachable!());
    ws_b.send(Message::Text(
        json!({ "type": "tool_res", "id": "req-1", "result": { "owner": "run-B" } })
            .to_string()
            .into(),
    ))
    .await
    .unwrap_or_else(|_| unreachable!());

    let out_a = tokio::time::timeout(Duration::from_secs(5), collect_stdout_until_exit(&mut ws_a))
        .await
        .unwrap_or_else(|_| unreachable!());
    let out_b = tokio::time::timeout(Duration::from_secs(5), collect_stdout_until_exit(&mut ws_b))
        .await
        .unwrap_or_else(|_| unreachable!());

    assert!(out_a.contains("run-A") && !out_a.contains("run-B"), "out_a={out_a}");
    assert!(out_b.contains("run-B") && !out_b.contains("run-A"), "out_b={out_b}");
    server.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn ws_exec_cancel_terminates_process_group() {
    let (dir, addr, gen_id, server) = spawn_test_server().await;
    let pid_file = dir.path().join("workspace").join("child.pid");
    let (mut ws, _) = connect_async(ws_request(addr, Some(&gen_id)))
        .await
        .unwrap_or_else(|_| unreachable!());

    let cmd = format!(
        "sleep 30 & echo $! > {}; echo READY; wait",
        pid_file.display()
    );
    ws.send(Message::Text(json!({ "command": cmd }).to_string().into()))
        .await
        .unwrap_or_else(|_| unreachable!());

    let mut ready = false;
    while let Some(Ok(Message::Text(text))) = ws.next().await {
        let val: Value = serde_json::from_str(text.as_str()).unwrap_or(Value::Null);
        if val["type"] == "stdout"
            && val["chunk"].as_str().is_some_and(|c| c.contains("READY"))
        {
            ready = true;
            break;
        }
    }
    assert!(ready);

    ws.send(Message::Text(json!({ "type": "cancel" }).to_string().into()))
        .await
        .unwrap_or_else(|_| unreachable!());

    let mut saw_cancelled = false;
    let mut saw_exit = false;
    let wait_term = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let val: Value = serde_json::from_str(text.as_str()).unwrap_or(Value::Null);
            match val["type"].as_str() {
                Some("cancelled") => {
                    saw_cancelled = true;
                    break;
                }
                Some("exit") => {
                    saw_exit = true;
                    break;
                }
                _ => {}
            }
        }
    })
    .await;
    assert!(wait_term.is_ok());
    assert!(saw_cancelled, "cancel must emit typed cancelled frame");
    assert!(!saw_exit, "cancel must not be mapped to Exit");

    let pid_str = std::fs::read_to_string(&pid_file).unwrap_or_default();
    let child_pid: i32 = pid_str.trim().parse().unwrap_or(0);
    assert!(child_pid > 0);
    tokio::time::sleep(Duration::from_millis(150)).await;
    let alive = unsafe { libc::kill(child_pid, 0) } == 0;
    assert!(!alive, "grandchild sleep process {child_pid} should be terminated");
    server.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn ws_exec_eof_tears_down_child_process() {
    let (dir, addr, gen_id, server) = spawn_test_server().await;
    let pid_file = dir.path().join("workspace").join("eof.pid");
    let (mut ws, _) = connect_async(ws_request(addr, Some(&gen_id)))
        .await
        .unwrap_or_else(|_| unreachable!());

    let cmd = format!(
        "sleep 30 & echo $! > {}; echo READY; wait",
        pid_file.display()
    );
    ws.send(Message::Text(json!({ "command": cmd }).to_string().into()))
        .await
        .unwrap_or_else(|_| unreachable!());

    while let Some(Ok(Message::Text(text))) = ws.next().await {
        let val: Value = serde_json::from_str(text.as_str()).unwrap_or(Value::Null);
        if val["type"] == "stdout"
            && val["chunk"].as_str().is_some_and(|c| c.contains("READY"))
        {
            break;
        }
    }
    drop(ws);

    let pid_str = std::fs::read_to_string(&pid_file).unwrap_or_default();
    let child_pid: i32 = pid_str.trim().parse().unwrap_or(0);
    assert!(child_pid > 0);
    let mut terminated = false;
    for _ in 0..30 {
        if unsafe { libc::kill(child_pid, 0) } != 0 {
            terminated = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(terminated, "child {child_pid} should terminate after ws EOF");
    server.abort();
}

#[cfg(unix)]
async fn assert_pid_terminated(pid_file: &std::path::Path) {
    let pid_str = std::fs::read_to_string(pid_file).unwrap_or_default();
    let child_pid: i32 = pid_str.trim().parse().unwrap_or(0);
    assert!(child_pid > 0, "expected pid in {}", pid_file.display());
    for _ in 0..40 {
        if unsafe { libc::kill(child_pid, 0) } != 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    unreachable!("descendant {child_pid} still alive after teardown");
}

#[cfg(unix)]
#[tokio::test]
async fn ws_exec_leader_exit_still_supervises_and_kills_descendants() {
    let (dir, addr, gen_id, server) = spawn_test_server().await;

    let pid_pipe = dir.path().join("workspace").join("desc_pipe.pid");
    let (mut ws1, _) = connect_async(ws_request(addr, Some(&gen_id)))
        .await
        .unwrap_or_else(|_| unreachable!());
    let cmd_pipe = format!(
        "sh -c 'trap \"\" TERM; echo $$ > {}; echo READY; exec sleep 30' &",
        pid_pipe.display()
    );
    ws1.send(Message::Text(
        json!({ "command": cmd_pipe, "timeout_ms": 1000 })
            .to_string()
            .into(),
    ))
    .await
    .unwrap_or_else(|_| unreachable!());
    let mut exit1 = None;
    let res1 = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = ws1.next().await {
            let val: Value = serde_json::from_str(text.as_str()).unwrap_or(Value::Null);
            if val["type"] == "exit" {
                exit1 = val["code"].as_i64();
                break;
            }
        }
    })
    .await;
    assert!(res1.is_ok(), "deadline must bound descendant holding stdout");
    assert_eq!(exit1, Some(124));
    assert_pid_terminated(&pid_pipe).await;

    let pid_detached = dir.path().join("workspace").join("desc_detached.pid");
    let (mut ws2, _) = connect_async(ws_request(addr, Some(&gen_id)))
        .await
        .unwrap_or_else(|_| unreachable!());
    let cmd_detached = format!(
        "sh -c 'trap \"\" TERM; echo $$ > {p}; exec sleep 30' >/dev/null 2>&1 & while [ ! -s {p} ]; do sleep 0.01; done; echo DONE",
        p = pid_detached.display()
    );
    ws2.send(Message::Text(json!({ "command": cmd_detached }).to_string().into()))
        .await
        .unwrap_or_else(|_| unreachable!());
    let mut exit2 = None;
    let res2 = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = ws2.next().await {
            let val: Value = serde_json::from_str(text.as_str()).unwrap_or(Value::Null);
            if val["type"] == "exit" {
                exit2 = val["code"].as_i64();
                break;
            }
        }
    })
    .await;
    assert!(res2.is_ok());
    assert_eq!(exit2, Some(0));
    assert_pid_terminated(&pid_detached).await;
    server.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn ws_exec_short_output_before_exit_is_complete_and_not_truncated() {
    let (_dir, addr, gen_id, server) = spawn_test_server().await;
    let (mut ws, _) = connect_async(ws_request(addr, Some(&gen_id)))
        .await
        .unwrap_or_else(|_| unreachable!());
    ws.send(Message::Text(
        json!({ "command": "printf 'line-1\\nline-2\\n'" })
            .to_string()
            .into(),
    ))
    .await
    .unwrap_or_else(|_| unreachable!());

    let mut stdout = String::new();
    let mut exit_val = None;
    let drained = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let val: Value = serde_json::from_str(text.as_str()).unwrap_or(Value::Null);
            match val["type"].as_str() {
                Some("stdout") => stdout.push_str(val["chunk"].as_str().unwrap_or_default()),
                Some("exit") => {
                    exit_val = Some(val);
                    break;
                }
                _ => {}
            }
        }
    })
    .await;
    assert!(drained.is_ok());
    assert_eq!(stdout, "line-1\nline-2\n");
    let exit_frame = exit_val.unwrap_or_else(|| unreachable!());
    assert_eq!(exit_frame["code"], json!(0));
    assert!(!exit_frame["output_truncated"].as_bool().unwrap_or(false));
    server.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn ws_exec_ordinary_exit_130_is_distinct_from_cancelled() {
    let (_dir, addr, gen_id, server) = spawn_test_server().await;
    let (mut ws, _) = connect_async(ws_request(addr, Some(&gen_id)))
        .await
        .unwrap_or_else(|_| unreachable!());
    ws.send(Message::Text(json!({ "command": "exit 130" }).to_string().into()))
        .await
        .unwrap_or_else(|_| unreachable!());

    let mut terminal = None;
    let res = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let val: Value = serde_json::from_str(text.as_str()).unwrap_or(Value::Null);
            if matches!(val["type"].as_str(), Some("exit" | "cancelled" | "failed")) {
                terminal = Some(val);
                break;
            }
        }
    })
    .await;
    assert!(res.is_ok());
    let term = terminal.unwrap_or_else(|| unreachable!());
    assert_eq!(term["type"], json!("exit"));
    assert_eq!(term["code"], json!(130));
    server.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn ws_exec_oversized_ipc_failure_terminates_immediately() {
    let (_dir, addr, gen_id, server) = spawn_test_server().await;
    let (mut ws, _) = connect_async(ws_request(addr, Some(&gen_id)))
        .await
        .unwrap_or_else(|_| unreachable!());
    let script = concat!(
        "python3 -c 'import os, socket, time; ",
        "s = socket.fromfd(int(os.environ[\"NACHO_TOOL_FD\"]), socket.AF_UNIX, socket.SOCK_STREAM); ",
        "s.sendall((b\"x\" * (1024 * 1024 + 64)) + b\"\\n\"); ",
        "time.sleep(30)'"
    );
    ws.send(Message::Text(
        json!({ "command": script, "timeout_ms": 30000 })
            .to_string()
            .into(),
    ))
    .await
    .unwrap_or_else(|_| unreachable!());

    let mut failed_code: Option<String> = None;
    let mut saw_exit = false;
    let closed = tokio::time::timeout(Duration::from_secs(3), async {
        while let Some(Ok(msg)) = ws.next().await {
            if let Message::Text(text) = msg {
                let val: Value = serde_json::from_str(text.as_str()).unwrap_or(Value::Null);
                match val["type"].as_str() {
                    Some("failed") => {
                        failed_code = val["code"].as_str().map(str::to_owned);
                        break;
                    }
                    Some("exit") => saw_exit = true,
                    _ => {}
                }
            } else if matches!(msg, Message::Close(_)) {
                break;
            }
        }
    })
    .await;
    assert!(closed.is_ok(), "retained IPC failure must terminate run immediately");
    assert_eq!(failed_code.as_deref(), Some("ipc_read_failed"));
    assert!(!saw_exit, "IPC failure must not emit synthetic Exit");
    server.abort();
}

struct RecordingSink {
    sent: std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
    stall_first: bool,
    stalled_once: bool,
    delay: Option<std::pin::Pin<Box<tokio::time::Sleep>>>,
}

impl RecordingSink {
    fn new(stall_first: bool) -> (Self, std::sync::Arc<std::sync::Mutex<Vec<Value>>>) {
        let sent = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        (
            Self {
                sent: std::sync::Arc::clone(&sent),
                stall_first,
                stalled_once: false,
                delay: None,
            },
            sent,
        )
    }
}

impl futures_util::Sink<axum::extract::ws::Message> for RecordingSink {
    type Error = ();

    fn poll_ready(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn start_send(
        mut self: std::pin::Pin<&mut Self>,
        item: axum::extract::ws::Message,
    ) -> Result<(), Self::Error> {
        if self.stall_first && !self.stalled_once {
            self.stalled_once = true;
            self.delay = Some(Box::pin(tokio::time::sleep(Duration::from_millis(200))));
            return Ok(());
        }
        if let axum::extract::ws::Message::Text(text) = item
            && let Ok(val) = serde_json::from_str::<Value>(text.as_str())
        {
            self.sent
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(val);
        }
        Ok(())
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        if let Some(delay) = self.delay.as_mut() {
            if delay.as_mut().poll(cx).is_pending() {
                return std::task::Poll::Pending;
            }
            self.delay = None;
        }
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_close(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::task::Poll::Ready(Ok(()))
    }
}

#[tokio::test]
async fn ws_writer_empty_and_prefilled_queues_set_output_truncated_accurately() {
    use crate::ws_exec::{RunTerminal, WriterBudgets, WriterQueues, WsOutMsg, run_ws_writer};
    use tokio::sync::{mpsc, watch};

    let (sink1, sent1) = RecordingSink::new(false);
    let (_out_tx1, out_rx1) = mpsc::channel::<WsOutMsg>(8);
    let (_ctrl_tx1, ctrl_rx1) = mpsc::channel::<WsOutMsg>(8);
    let (_stop_tx1, stop_rx1) = watch::channel(true);
    let (term_tx1, term_rx1) = watch::channel(Some(RunTerminal::Exit(0)));
    run_ws_writer(
        sink1,
        WriterQueues {
            out_rx: out_rx1,
            ctrl_rx: ctrl_rx1,
            ctrl_stop_rx: stop_rx1,
        },
        term_rx1,
        term_tx1,
        WriterBudgets {
            write_timeout: Duration::from_secs(1),
            exit_flush: Duration::ZERO,
        },
    )
    .await;
    let frames1 = sent1.lock().unwrap_or_else(|e| e.into_inner()).clone();
    assert_eq!(frames1, vec![json!({ "type": "exit", "code": 0 })]);

    let (sink2, sent2) = RecordingSink::new(false);
    let (out_tx2, out_rx2) = mpsc::channel::<WsOutMsg>(8);
    out_tx2
        .try_send(WsOutMsg::Stdout {
            chunk: "dropped-bytes".to_owned(),
        })
        .unwrap_or_else(|_| unreachable!());
    let (_ctrl_tx2, ctrl_rx2) = mpsc::channel::<WsOutMsg>(8);
    let (_stop_tx2, stop_rx2) = watch::channel(true);
    let (term_tx2, term_rx2) = watch::channel(Some(RunTerminal::Exit(0)));
    run_ws_writer(
        sink2,
        WriterQueues {
            out_rx: out_rx2,
            ctrl_rx: ctrl_rx2,
            ctrl_stop_rx: stop_rx2,
        },
        term_rx2,
        term_tx2,
        WriterBudgets {
            write_timeout: Duration::from_secs(1),
            exit_flush: Duration::ZERO,
        },
    )
    .await;
    let frames2 = sent2.lock().unwrap_or_else(|e| e.into_inner()).clone();
    assert_eq!(
        frames2,
        vec![json!({ "type": "exit", "code": 0, "output_truncated": true })]
    );
}

#[tokio::test]
async fn ws_writer_pre_terminal_write_timeout_still_emits_retained_exit() {
    use crate::ws_exec::{RunTerminal, WriterBudgets, WriterQueues, WsOutMsg, run_ws_writer};
    use tokio::sync::{mpsc, watch};

    let (sink, sent) = RecordingSink::new(true);
    let (out_tx, out_rx) = mpsc::channel::<WsOutMsg>(8);
    let (_ctrl_tx, ctrl_rx) = mpsc::channel::<WsOutMsg>(8);
    let (_stop_tx, stop_rx) = watch::channel(false);
    let (term_tx, term_rx) = watch::channel(None);
    out_tx
        .try_send(WsOutMsg::Stdout {
            chunk: "slow-pre-terminal".to_owned(),
        })
        .unwrap_or_else(|_| unreachable!());

    let writer = tokio::spawn(run_ws_writer(
        sink,
        WriterQueues {
            out_rx,
            ctrl_rx,
            ctrl_stop_rx: stop_rx,
        },
        term_rx,
        term_tx.clone(),
        WriterBudgets {
            write_timeout: Duration::from_millis(60),
            exit_flush: Duration::from_millis(100),
        },
    ));
    tokio::time::sleep(Duration::from_millis(15)).await;
    let _ = term_tx.send(Some(RunTerminal::Exit(0)));
    drop(out_tx);
    tokio::time::timeout(Duration::from_secs(2), writer)
        .await
        .unwrap_or_else(|_| unreachable!())
        .unwrap_or_else(|_| unreachable!());

    let frames = sent.lock().unwrap_or_else(|e| e.into_inner()).clone();
    assert_eq!(
        frames,
        vec![json!({ "type": "exit", "code": 0, "output_truncated": true })]
    );
}

#[cfg(unix)]
#[tokio::test]
async fn ws_exec_stalled_guest_ipc_reader_terminates_cleanly() {
    let (_dir, addr, gen_id, server) = spawn_test_server().await;
    let (mut ws, _) = connect_async(ws_request(addr, Some(&gen_id)))
        .await
        .unwrap_or_else(|_| unreachable!());
    let script = concat!(
        "python3 -c 'import os, socket, json, time; ",
        "s = socket.fromfd(int(os.environ[\"NACHO_TOOL_FD\"]), socket.AF_UNIX, socket.SOCK_STREAM); ",
        "req = (json.dumps({\"id\":\"dup\",\"method\":\"noop\",\"params\":{}}) + \"\\n\").encode(); ",
        "[s.sendall(req) for _ in range(256)]; ",
        "time.sleep(10)'"
    );
    ws.send(Message::Text(json!({ "command": script }).to_string().into()))
        .await
        .unwrap_or_else(|_| unreachable!());

    let closed = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(msg)) = ws.next().await {
            if matches!(msg, Message::Close(_)) {
                break;
            }
        }
    })
    .await;
    assert!(closed.is_ok(), "stalled guest IPC reader must terminate stream cleanly");
    server.abort();
}

#[cfg(unix)]
async fn run_ws_command_case(
    addr: SocketAddr,
    gen_id: &str,
    command: &str,
    cwd: &str,
) -> (String, Option<Value>) {
    let (mut ws, _) = connect_async(ws_request(addr, Some(gen_id)))
        .await
        .unwrap_or_else(|_| unreachable!());
    ws.send(Message::Text(
        json!({ "command": command, "cwd": cwd }).to_string().into(),
    ))
    .await
    .unwrap_or_else(|_| unreachable!());
    let mut stdout = String::new();
    let mut terminal = None;
    while let Some(Ok(Message::Text(text))) = ws.next().await {
        let msg: Value = serde_json::from_str(&text).unwrap_or_else(|_| unreachable!());
        match msg.get("type").and_then(Value::as_str) {
            Some("stdout") => stdout.push_str(msg["chunk"].as_str().unwrap_or_default()),
            Some("exit" | "failed" | "cancelled") => {
                terminal = Some(msg);
                break;
            }
            _ => {}
        }
    }
    (stdout, terminal)
}

#[cfg(unix)]
async fn run_ws_cwd_case(addr: SocketAddr, gen_id: &str, cwd: &str) -> (String, Option<Value>) {
    run_ws_command_case(addr, gen_id, "pwd", cwd).await
}

#[cfg(unix)]
#[tokio::test]
async fn ws_exec_honors_workspace_subdirectory_cwd_and_rejects_missing_or_escaping() {
    let (dir, addr, gen_id, server) = spawn_test_server().await;
    let ws = dir.path().join("workspace");
    let sub = ws.join("packages/app");
    std::fs::create_dir_all(&sub).unwrap_or_else(|_| unreachable!());
    let expected = std::fs::canonicalize(&sub)
        .unwrap_or_else(|_| unreachable!())
        .to_string_lossy()
        .into_owned();

    let (out_rel, term_rel) = run_ws_cwd_case(addr, &gen_id, "packages/app").await;
    assert_eq!(out_rel.trim(), expected);
    assert_eq!(term_rel.as_ref().and_then(|v| v["code"].as_i64()), Some(0));

    let abs_sub = format!("{}/packages/app", ws.display());
    let (out_abs, term_abs) = run_ws_cwd_case(addr, &gen_id, &abs_sub).await;
    assert_eq!(out_abs.trim(), expected);
    assert_eq!(term_abs.as_ref().and_then(|v| v["code"].as_i64()), Some(0));

    let (_, term_missing) = run_ws_cwd_case(addr, &gen_id, "missing/sub").await;
    assert_eq!(
        term_missing.as_ref().and_then(|v| v["type"].as_str()),
        Some("failed")
    );
    assert_eq!(
        term_missing.as_ref().and_then(|v| v["code"].as_str()),
        Some("invalid_cwd")
    );
    assert!(!ws.join("missing").exists());

    let (_, term_escape) = run_ws_cwd_case(addr, &gen_id, "../outside").await;
    assert_eq!(
        term_escape.as_ref().and_then(|v| v["type"].as_str()),
        Some("failed")
    );
    assert_eq!(
        term_escape.as_ref().and_then(|v| v["code"].as_str()),
        Some("invalid_cwd")
    );
    server.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn ws_exec_preserves_cargo_paths_without_login_shell_reset() {
    use std::os::unix::fs::PermissionsExt;

    let (dir, addr, gen_id, server) = spawn_test_server().await;
    let cargo_bin = dir.path().join("cargo").join("bin");
    std::fs::create_dir_all(&cargo_bin).unwrap_or_else(|_| unreachable!());
    let fake_cargo = cargo_bin.join("fake-cargo");
    std::fs::write(&fake_cargo, "#!/bin/sh\necho fake-cargo-ok\n")
        .unwrap_or_else(|_| unreachable!());
    std::fs::set_permissions(&fake_cargo, std::fs::Permissions::from_mode(0o755))
        .unwrap_or_else(|_| unreachable!());

    let (path_out, path_term) =
        run_ws_command_case(addr, &gen_id, "printf '%s' \"$PATH\"", ".").await;
    assert_eq!(path_term.as_ref().and_then(|v| v["code"].as_i64()), Some(0));
    let expected_prefix = format!("{}:/usr/local/cargo/bin:", cargo_bin.display());
    assert!(
        path_out.starts_with(&expected_prefix),
        "expected PATH to start with {expected_prefix}, got {path_out}"
    );

    let (bin_out, bin_term) = run_ws_command_case(addr, &gen_id, "fake-cargo", ".").await;
    assert_eq!(bin_term.as_ref().and_then(|v| v["code"].as_i64()), Some(0));
    assert_eq!(bin_out.trim(), "fake-cargo-ok");

    server.abort();
}
