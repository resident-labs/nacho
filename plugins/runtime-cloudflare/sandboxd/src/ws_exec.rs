use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Json;
use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::response::IntoResponse;
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::hydrate::unique_temp_path;
use crate::state::{AppState, safe_rel_path};

const DEFAULT_TIMEOUT_MS: u64 = 300_000;
const MAX_TIMEOUT_MS: u64 = 7_200_000;
const KILL_GRACE_MS: u64 = 250;
const KILL_POLL_MS: u64 = 25;
const FRAME_CHANNEL_CAP: usize = 256;
const MAX_TOOL_LINE_BYTES: usize = 1024 * 1024;

#[derive(Debug, Deserialize)]
struct WsStartFrame {
    command: String,
    #[serde(default)]
    cwd: String,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum HostFrame {
    ToolRes {
        id: String,
        #[serde(default)]
        result: Option<Value>,
        #[serde(default)]
        error: Option<Value>,
    },
    Cancel,
}

type PendingMap = Arc<Mutex<BTreeMap<String, oneshot::Sender<Value>>>>;
type ClientTaskList = Arc<Mutex<Vec<JoinHandle<()>>>>;

struct SocketGuard(PathBuf);

impl Drop for SocketGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

struct WsRunCtx {
    sock_path: PathBuf,
    out_tx: mpsc::Sender<String>,
    pending: PendingMap,
}

struct PipeTasks {
    out: JoinHandle<()>,
    err: JoinHandle<()>,
}

impl PipeTasks {
    fn abort_all(&self) {
        self.out.abort();
        self.err.abort();
    }
}

pub async fn exec_ws(State(state): State<AppState>, ws: WebSocketUpgrade) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_ws(state, socket))
}

pub async fn exec_drain(State(state): State<AppState>) -> Json<Value> {
    let drained = state.wait_for_runs_drained(Duration::from_secs(5)).await;
    Json(json!({
        "ok": drained,
        "active_runs": state.active_runs(),
    }))
}

async fn handle_ws(state: AppState, socket: WebSocket) {
    let _run_guard = state.begin_run();
    let (mut ws_tx, mut ws_rx) = socket.split();
    let Some(start) = recv_start_frame(&mut ws_rx).await else {
        let _ = ws_tx.close().await;
        return;
    };
    let sock_path = unique_temp_path("nacho-tool", "sock");
    let _sock_guard = SocketGuard(sock_path.clone());
    let (out_tx, mut out_rx) = mpsc::channel::<String>(FRAME_CHANNEL_CAP);
    let pending: PendingMap = Arc::new(Mutex::new(BTreeMap::new()));
    let clients: ClientTaskList = Arc::new(Mutex::new(Vec::new()));
    let Some(sock_task) = spawn_tool_socket(
        &sock_path,
        out_tx.clone(),
        Arc::clone(&pending),
        Arc::clone(&clients),
    ) else {
        let _ = send_exit(&mut ws_tx, 1).await;
        return;
    };
    let writer_task = tokio::spawn(async move {
        while let Some(frame) = out_rx.recv().await {
            if ws_tx.send(Message::Text(frame.into())).await.is_err() {
                break;
            }
        }
        let _ = ws_tx.close().await;
    });
    let ctx = WsRunCtx {
        sock_path,
        out_tx,
        pending,
    };
    run_ws_process(&state, &start, ctx, &mut ws_rx).await;
    abort_socket_tasks(sock_task, &clients);
    let _ = writer_task.await;
}

fn abort_socket_tasks(sock_task: JoinHandle<()>, clients: &ClientTaskList) {
    sock_task.abort();
    let handles: Vec<JoinHandle<()>> = {
        let mut guard = clients.lock().unwrap_or_else(|err| err.into_inner());
        std::mem::take(&mut *guard)
    };
    for handle in handles {
        handle.abort();
    }
}

async fn recv_start_frame<S>(ws_rx: &mut S) -> Option<WsStartFrame>
where
    S: futures_util::Stream<Item = Result<Message, axum::Error>> + Unpin,
{
    while let Some(Ok(msg)) = ws_rx.next().await {
        match msg {
            Message::Text(text) => return serde_json::from_str(text.as_str()).ok(),
            Message::Close(_) => return None,
            _ => {}
        }
    }
    None
}

async fn send_exit<S>(ws_tx: &mut S, code: i32) -> Result<(), axum::Error>
where
    S: futures_util::Sink<Message, Error = axum::Error> + Unpin,
{
    let frame = json!({ "type": "exit", "code": code }).to_string();
    ws_tx.send(Message::Text(frame.into())).await?;
    ws_tx.close().await
}

async fn run_ws_process<S>(
    state: &AppState,
    start: &WsStartFrame,
    ctx: WsRunCtx,
    ws_rx: &mut S,
) where
    S: futures_util::Stream<Item = Result<Message, axum::Error>> + Unpin,
{
    let timeout = Duration::from_millis(
        start
            .timeout_ms
            .unwrap_or(DEFAULT_TIMEOUT_MS)
            .clamp(1_000, MAX_TIMEOUT_MS),
    );
    let mut cmd = build_ws_command(state, start, &ctx.sock_path);
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            send_frame(
                &ctx.out_tx,
                json!({ "type": "stderr", "chunk": format!("failed to spawn: {err}") }),
            )
            .await;
            send_frame(&ctx.out_tx, json!({ "type": "exit", "code": 1 })).await;
            return;
        }
    };
    let pgid = child.id();
    let pipes = PipeTasks {
        out: tokio::spawn(pump_stdio(child.stdout.take(), "stdout", ctx.out_tx.clone())),
        err: tokio::spawn(pump_stdio(child.stderr.take(), "stderr", ctx.out_tx.clone())),
    };
    let exit_code = supervise_run(&mut child, pgid, timeout, pipes, (&ctx.pending, ws_rx)).await;
    fail_all_pending(&ctx.pending);
    send_frame(&ctx.out_tx, json!({ "type": "exit", "code": exit_code })).await;
}

async fn supervise_run<S>(
    child: &mut Child,
    pgid: Option<u32>,
    timeout: Duration,
    mut pipes: PipeTasks,
    ws_io: (&PendingMap, &mut S),
) -> i32
where
    S: futures_util::Stream<Item = Result<Message, axum::Error>> + Unpin,
{
    let (pending, ws_rx) = ws_io;
    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);
    let mut leader_exit: Option<i32> = None;
    let mut out_done = false;
    let mut err_done = false;
    loop {
        if let Some(code) = leader_exit
            && out_done
            && err_done
        {
            terminate_process_group(child, pgid).await;
            return code;
        }
        tokio::select! {
            status = child.wait(), if leader_exit.is_none() => {
                leader_exit = Some(exit_code_from_status(status));
            }
            _ = &mut pipes.out, if !out_done => {
                out_done = true;
            }
            _ = &mut pipes.err, if !err_done => {
                err_done = true;
            }
            () = &mut deadline => {
                fail_all_pending(pending);
                terminate_process_group(child, pgid).await;
                pipes.abort_all();
                return 124;
            }
            incoming = ws_rx.next() => {
                if handle_host_message(incoming, pending) {
                    fail_all_pending(pending);
                    terminate_process_group(child, pgid).await;
                    pipes.abort_all();
                    return 130;
                }
            }
        }
    }
}

fn handle_host_message(
    incoming: Option<Result<Message, axum::Error>>,
    pending: &PendingMap,
) -> bool {
    match incoming {
        Some(Ok(Message::Text(text))) => match serde_json::from_str::<HostFrame>(text.as_str()) {
            Ok(HostFrame::ToolRes { id, result, error }) => {
                resolve_pending(pending, &id, result, error);
                false
            }
            Ok(HostFrame::Cancel) => true,
            Err(_) => false,
        },
        Some(Ok(Message::Close(_))) | Some(Err(_)) | None => true,
        Some(Ok(_)) => false,
    }
}

fn resolve_pending(
    pending: &PendingMap,
    id: &str,
    result: Option<Value>,
    error: Option<Value>,
) {
    let tx = pending
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .remove(id);
    if let Some(tx) = tx {
        let payload = if let Some(err) = error {
            json!({ "id": id, "error": err })
        } else {
            json!({ "id": id, "result": result.unwrap_or(Value::Null) })
        };
        let _ = tx.send(payload);
    }
}

fn fail_all_pending(pending: &PendingMap) {
    let drained: Vec<(String, oneshot::Sender<Value>)> = {
        let mut guard = pending.lock().unwrap_or_else(|err| err.into_inner());
        std::mem::take(&mut *guard).into_iter().collect()
    };
    for (id, tx) in drained {
        let _ = tx.send(json!({
            "id": id,
            "error": {
                "code": "sandbox_stream_closed",
                "message": "sandbox stream closed"
            }
        }));
    }
}

#[cfg(unix)]
fn spawn_tool_socket(
    sock_path: &Path,
    out_tx: mpsc::Sender<String>,
    pending: PendingMap,
    clients: ClientTaskList,
) -> Option<JoinHandle<()>> {
    use std::os::unix::fs::PermissionsExt;
    let listener = tokio::net::UnixListener::bind(sock_path).ok()?;
    let _ = std::fs::set_permissions(sock_path, std::fs::Permissions::from_mode(0o600));
    Some(tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let tx = out_tx.clone();
            let map = Arc::clone(&pending);
            let handle = tokio::spawn(handle_tool_client(stream, tx, map));
            let mut guard = clients.lock().unwrap_or_else(|err| err.into_inner());
            guard.retain(|h| !h.is_finished());
            guard.push(handle);
        }
    }))
}

#[cfg(not(unix))]
fn spawn_tool_socket(
    _sock_path: &Path,
    _out_tx: mpsc::Sender<String>,
    _pending: PendingMap,
    _clients: ClientTaskList,
) -> Option<JoinHandle<()>> {
    Some(tokio::spawn(async {}))
}

#[cfg(unix)]
async fn read_bounded_line(
    reader: &mut BufReader<tokio::net::unix::OwnedReadHalf>,
    limit: usize,
) -> std::io::Result<Option<String>> {
    let mut buf = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            return String::from_utf8(buf)
                .map(Some)
                .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid utf8"));
        }
        let newline_pos = available.iter().position(|&b| b == b'\n');
        let take = newline_pos.map_or(available.len(), |pos| pos + 1);
        if buf.len().saturating_add(take) > limit {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "tool line exceeds max size",
            ));
        }
        buf.extend_from_slice(&available[..take]);
        reader.consume(take);
        if newline_pos.is_some() {
            return String::from_utf8(buf)
                .map(Some)
                .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid utf8"));
        }
    }
}

#[cfg(unix)]
async fn handle_tool_client(
    stream: tokio::net::UnixStream,
    out_tx: mpsc::Sender<String>,
    pending: PendingMap,
) {
    let (reader, mut writer) = stream.into_split();
    let mut buf_reader = BufReader::new(reader);
    while let Ok(Some(line)) = read_bounded_line(&mut buf_reader, MAX_TOOL_LINE_BYTES).await {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let reply = dispatch_tool_line(trimmed, &out_tx, &pending).await;
        let encoded = format!("{reply}\n");
        if writer.write_all(encoded.as_bytes()).await.is_err() {
            break;
        }
    }
}

#[cfg(unix)]
async fn dispatch_tool_line(
    line: &str,
    out_tx: &mpsc::Sender<String>,
    pending: &PendingMap,
) -> Value {
    let Ok(val) = serde_json::from_str::<Value>(line) else {
        return json!({ "error": { "code": "invalid_json", "message": "invalid tool request" } });
    };
    let Some(id) = val.get("id").and_then(Value::as_str).map(str::to_owned) else {
        return json!({ "error": { "code": "invalid_request", "message": "missing id" } });
    };
    let Some(method) = val.get("method").and_then(Value::as_str).map(str::to_owned) else {
        return json!({ "id": id, "error": { "code": "invalid_request", "message": "missing method" } });
    };
    let params = val.get("params").cloned().unwrap_or(Value::Null);
    let (res_tx, res_rx) = oneshot::channel();
    pending
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .insert(id.clone(), res_tx);
    let frame = json!({
        "type": "tool_req",
        "id": id,
        "method": method,
        "params": params,
    });
    if out_tx.send(frame.to_string()).await.is_err() {
        let _ = pending
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .remove(&id);
        return closed_tool_error(&id);
    }
    res_rx.await.unwrap_or_else(|_| closed_tool_error(&id))
}

#[cfg(unix)]
fn closed_tool_error(id: &str) -> Value {
    json!({
        "id": id,
        "error": {
            "code": "sandbox_stream_closed",
            "message": "sandbox stream closed"
        }
    })
}

fn build_ws_command(state: &AppState, start: &WsStartFrame, sock_path: &Path) -> Command {
    let work_dir = resolve_work_dir(&state.workspace_dir, &start.cwd);
    let path_env = build_path_env(&state.cargo_home);
    let mut cmd = Command::new("/bin/bash");
    cmd.arg("-c")
        .arg(&start.command)
        .current_dir(&work_dir)
        .env("CARGO_HOME", &state.cargo_home)
        .env("PATH", path_env)
        .env("TERM", "dumb")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in &start.env {
        cmd.env(k, v);
    }
    cmd.env("NACHO_TOOL_SOCK", sock_path);
    #[cfg(unix)]
    cmd.process_group(0);
    cmd
}

async fn pump_stdio<R: AsyncRead + Unpin>(
    pipe: Option<R>,
    kind: &'static str,
    out_tx: mpsc::Sender<String>,
) {
    let Some(mut reader) = pipe else {
        return;
    };
    let mut buf = [0_u8; 4096];
    while let Ok(n) = reader.read(&mut buf).await {
        if n == 0 {
            break;
        }
        let chunk = String::from_utf8_lossy(&buf[..n]).into_owned();
        let frame = json!({ "type": kind, "chunk": chunk }).to_string();
        if out_tx.send(frame).await.is_err() {
            break;
        }
    }
}

async fn send_frame(out_tx: &mpsc::Sender<String>, payload: Value) {
    let _ = out_tx.send(payload.to_string()).await;
}

#[cfg(unix)]
fn pgroup_exists(pgid: libc::pid_t) -> bool {
    let rc = unsafe { libc::kill(-pgid, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

#[cfg(unix)]
async fn terminate_process_group(child: &mut Child, pgid: Option<u32>) {
    if let Some(raw_pid) = pgid.or_else(|| child.id()) {
        let pgrp = raw_pid as libc::pid_t;
        unsafe {
            libc::kill(-pgrp, libc::SIGTERM);
        }
        let deadline = tokio::time::Instant::now() + Duration::from_millis(KILL_GRACE_MS);
        while tokio::time::Instant::now() < deadline {
            let _ = child.try_wait();
            if !pgroup_exists(pgrp) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(KILL_POLL_MS)).await;
        }
        unsafe {
            libc::kill(-pgrp, libc::SIGKILL);
        }
    }
    let _ = child.kill().await;
    let _ = tokio::time::timeout(Duration::from_millis(KILL_GRACE_MS), child.wait()).await;
}

#[cfg(not(unix))]
async fn terminate_process_group(child: &mut Child, _pgid: Option<u32>) {
    let _ = child.kill().await;
    let _ = child.wait().await;
}

fn exit_code_from_status(status: std::io::Result<std::process::ExitStatus>) -> i32 {
    match status {
        Ok(exit) => exit.code().unwrap_or(1),
        Err(_) => 1,
    }
}

fn build_path_env(cargo_home: &Path) -> String {
    let base = std::env::var("PATH").unwrap_or_else(|_| {
        "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_owned()
    });
    let cargo_bin = cargo_home.join("bin");
    format!(
        "{}:/usr/local/cargo/bin:{base}",
        cargo_bin.to_string_lossy()
    )
}

fn resolve_work_dir(base: &Path, cwd: &str) -> PathBuf {
    let Some(rel) = safe_rel_path(cwd) else {
        return base.to_path_buf();
    };
    let candidate = base.join(rel);
    if candidate.is_dir() {
        candidate
    } else {
        base.to_path_buf()
    }
}
