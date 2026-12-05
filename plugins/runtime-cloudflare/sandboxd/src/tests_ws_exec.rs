use std::net::SocketAddr;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;

use super::new_test_app;

async fn spawn_test_server(app: axum::Router) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap_or_else(|_| unreachable!());
    let addr = listener.local_addr().unwrap_or_else(|_| unreachable!());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    addr
}

async fn next_json<S>(ws: &mut S) -> Option<Value>
where
    S: futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    let frame = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .ok()??;
    match frame.ok()? {
        Message::Text(text) => serde_json::from_str(text.as_str()).ok(),
        _ => None,
    }
}

#[cfg(unix)]
#[tokio::test]
async fn ws_exec_streams_stdout_and_roundtrips_tool_req_res() {
    let (_dir, app) = new_test_app();
    let addr = spawn_test_server(app).await;
    let (mut ws, _) = connect_async(format!("ws://{addr}/exec/ws"))
        .await
        .unwrap_or_else(|_| unreachable!());
    let py = concat!(
        "import os, socket\n",
        "s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)\n",
        "s.connect(os.environ['NACHO_TOOL_SOCK'])\n",
        "s.sendall(b'{\"id\":\"req1\",\"method\":\"tools/call\",\"params\":{\"x\":7}}\\n')\n",
        "print('RES:' + s.recv(4096).decode().strip(), flush=True)\n",
    );
    let start = json!({
        "command": "python3 -c \"$PY_SCRIPT\"",
        "env": { "PY_SCRIPT": py },
        "timeout_ms": 10000
    });
    ws.send(Message::Text(start.to_string().into()))
        .await
        .unwrap_or_else(|_| unreachable!());

    let mut stdout = String::new();
    let mut exit_code = None;
    while let Some(msg) = next_json(&mut ws).await {
        match msg["type"].as_str() {
            Some("tool_req") => {
                assert_eq!(msg["id"], json!("req1"));
                assert_eq!(msg["method"], json!("tools/call"));
                assert_eq!(msg["params"]["x"], json!(7));
                let reply = json!({ "type": "tool_res", "id": "req1", "result": { "ok": true } });
                ws.send(Message::Text(reply.to_string().into()))
                    .await
                    .unwrap_or_else(|_| unreachable!());
            }
            Some("stdout") => stdout.push_str(msg["chunk"].as_str().unwrap_or_default()),
            Some("exit") => {
                exit_code = msg["code"].as_i64();
                break;
            }
            _ => {}
        }
    }
    assert_eq!(exit_code, Some(0));
    assert!(stdout.contains("RES:"), "stdout={stdout}");
    assert!(stdout.contains("\"ok\":true"), "stdout={stdout}");
}

#[cfg(unix)]
#[tokio::test]
async fn ws_exec_cancel_terminates_process_group() {
    let (_dir, app) = new_test_app();
    let addr = spawn_test_server(app).await;
    let (mut ws, _) = connect_async(format!("ws://{addr}/exec/ws"))
        .await
        .unwrap_or_else(|_| unreachable!());
    let start = json!({
        "command": "echo ready; sleep 30",
        "timeout_ms": 30000
    });
    ws.send(Message::Text(start.to_string().into()))
        .await
        .unwrap_or_else(|_| unreachable!());

    let first = next_json(&mut ws).await.unwrap_or_else(|| unreachable!());
    assert_eq!(first["type"], json!("stdout"));
    ws.send(Message::Text(json!({ "type": "cancel" }).to_string().into()))
        .await
        .unwrap_or_else(|_| unreachable!());

    let mut exit_code = None;
    while let Some(msg) = next_json(&mut ws).await {
        if msg["type"] == json!("exit") {
            exit_code = msg["code"].as_i64();
            break;
        }
    }
    assert_eq!(exit_code, Some(130));
}

#[cfg(unix)]
#[tokio::test]
async fn ws_exec_eof_tears_down_child_process() {
    let (dir, app) = new_test_app();
    let addr = spawn_test_server(app).await;
    let (mut ws, _) = connect_async(format!("ws://{addr}/exec/ws"))
        .await
        .unwrap_or_else(|_| unreachable!());
    let pid_file = dir.path().join("workspace").join("child.pid");
    let start = json!({
        "command": "echo $$ > child.pid; echo started; exec sleep 30",
        "timeout_ms": 30000
    });
    ws.send(Message::Text(start.to_string().into()))
        .await
        .unwrap_or_else(|_| unreachable!());

    let first = next_json(&mut ws).await.unwrap_or_else(|| unreachable!());
    assert_eq!(first["type"], json!("stdout"));
    let pid: i32 = std::fs::read_to_string(&pid_file)
        .unwrap_or_default()
        .trim()
        .parse()
        .unwrap_or_else(|_| unreachable!());
    drop(ws);

    let mut dead = false;
    for _ in 0..30 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        if unsafe { libc::kill(pid, 0) } != 0 {
            dead = true;
            break;
        }
    }
    assert!(dead, "child pid {pid} should exit after ws EOF");
}

#[cfg(unix)]
#[tokio::test]
async fn ws_exec_cancel_kills_term_ignoring_descendant_after_leader_exits() {
    let (dir, app) = new_test_app();
    let addr = spawn_test_server(app).await;
    let (mut ws, _) = connect_async(format!("ws://{addr}/exec/ws"))
        .await
        .unwrap_or_else(|_| unreachable!());
    let pid_file = dir.path().join("workspace").join("desc.pid");
    let start = json!({
        "command": "(trap '' TERM; echo $BASHPID > desc.pid; echo desc-ready; exec sleep 30) &",
        "timeout_ms": 30000
    });
    ws.send(Message::Text(start.to_string().into()))
        .await
        .unwrap_or_else(|_| unreachable!());

    let first = next_json(&mut ws).await.unwrap_or_else(|| unreachable!());
    assert_eq!(first["type"], json!("stdout"));
    let pid: i32 = std::fs::read_to_string(&pid_file)
        .unwrap_or_default()
        .trim()
        .parse()
        .unwrap_or_else(|_| unreachable!());

    ws.send(Message::Text(json!({ "type": "cancel" }).to_string().into()))
        .await
        .unwrap_or_else(|_| unreachable!());

    let mut exit_code = None;
    while let Some(msg) = next_json(&mut ws).await {
        if msg["type"] == json!("exit") {
            exit_code = msg["code"].as_i64();
            break;
        }
    }
    assert_eq!(exit_code, Some(130));
    let mut dead = false;
    for _ in 0..30 {
        if unsafe { libc::kill(pid, 0) } != 0 {
            dead = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(dead, "TERM-ignoring descendant {pid} should be SIGKILLed");
}
