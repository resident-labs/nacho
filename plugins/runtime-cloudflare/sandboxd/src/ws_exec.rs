use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, mpsc};

use crate::state::AppState;

const DEFAULT_TIMEOUT_MS: u64 = 120_000;
const MAX_TIMEOUT_MS: u64 = 600_000;
const START_FRAME_TIMEOUT: Duration = Duration::from_secs(10);
const KILL_GRACE_MS: u64 = 500;
const MAX_WS_FRAME_BYTES: usize = 1024 * 1024;
const MAX_TOOL_LINE_BYTES: usize = 1024 * 1024;
const MAX_TOOL_PENDING: usize = 64;
const EVENT_CHANNEL_CAP: usize = 128;
const STREAM_READ_BUF: usize = 4096;
const TOOL_IPC_FD: i32 = 3;

#[derive(Debug, Deserialize)]
struct WsStartMsg {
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
enum WsHostMsg {
    ToolRes {
        id: String,
        #[serde(default)]
        result: Option<Value>,
        #[serde(default)]
        error: Option<Value>,
    },
    Cancel,
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WsOutMsg {
    Stdout {
        chunk: String,
    },
    Stderr {
        chunk: String,
    },
    ToolReq {
        id: String,
        method: String,
        params: Value,
    },
    Exit {
        code: i32,
    },
}

#[derive(Debug, Deserialize)]
struct IpcToolReq {
    id: String,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Debug, Serialize)]
struct IpcToolRes {
    id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<Value>,
}

type PendingMap = Arc<Mutex<HashMap<String, mpsc::Sender<IpcToolRes>>>>;

pub async fn exec_ws(
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    State(state): State<AppState>,
) -> Response {
    let expected = headers
        .get("x-nacho-expected-generation")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let Some(expected) = expected else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": "invalid_input",
                "message": "x-nacho-expected-generation header is required"
            })),
        )
            .into_response();
    };
    if state.generation != expected {
        return (
            StatusCode::CONFLICT,
            Json(json!({
                "error": "sandbox_generation_changed",
                "message": "Sandbox container generation does not match expected generation",
                "generation": state.generation,
            })),
        )
            .into_response();
    }
    let gen_header = HeaderValue::from_str(&state.generation).ok();
    let mut resp = ws
        .max_frame_size(MAX_WS_FRAME_BYTES)
        .max_message_size(MAX_WS_FRAME_BYTES)
        .on_upgrade(move |socket| handle_ws_connection(socket, state));
    if let Some(val) = gen_header {
        resp.headers_mut().insert("x-nacho-sandbox-generation", val);
    }
    resp
}

async fn handle_ws_connection(socket: WebSocket, state: AppState) {
    let (mut ws_tx, mut ws_rx) = socket.split();
    let Some(start) = read_start_frame(&mut ws_rx).await else {
        let _ = ws_tx.close().await;
        return;
    };
    let (out_tx, mut out_rx) = mpsc::channel::<WsOutMsg>(EVENT_CHANNEL_CAP);
    let writer_task = tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            let Ok(text) = serde_json::to_string(&msg) else {
                continue;
            };
            if text.len() > MAX_WS_FRAME_BYTES {
                let _ = ws_tx.close().await;
                break;
            }
            if ws_tx.send(Message::Text(text.into())).await.is_err() {
                break;
            }
        }
        let _ = ws_tx.close().await;
    });
    run_ws_command(&state, start, ws_rx, out_tx).await;
    let _ = writer_task.await;
}

async fn read_start_frame(
    ws_rx: &mut futures_util::stream::SplitStream<WebSocket>,
) -> Option<WsStartMsg> {
    let deadline = tokio::time::Instant::now() + START_FRAME_TIMEOUT;
    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return None;
        }
        let frame = tokio::time::timeout(deadline - now, ws_rx.next())
            .await
            .ok()??;
        match frame {
            Ok(Message::Text(text)) => {
                if text.len() > MAX_WS_FRAME_BYTES {
                    return None;
                }
                return serde_json::from_str::<WsStartMsg>(text.as_str()).ok();
            }
            Ok(Message::Ping(_) | Message::Pong(_)) => {}
            Ok(Message::Close(_) | Message::Binary(_)) | Err(_) => return None,
        }
    }
}

async fn run_ws_command(
    state: &AppState,
    start: WsStartMsg,
    ws_rx: futures_util::stream::SplitStream<WebSocket>,
    out_tx: mpsc::Sender<WsOutMsg>,
) {
    let cwd = resolve_cwd(&state.workspace_dir, &start.cwd);
    let _ = std::fs::create_dir_all(&cwd);
    let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
    let (child, ipc_task) = match spawn_command(state, &start, &cwd, &pending, &out_tx) {
        Ok(pair) => pair,
        Err(err) => {
            let _ = out_tx.send(WsOutMsg::Stderr { chunk: err }).await;
            let _ = out_tx.send(WsOutMsg::Exit { code: 127 }).await;
            return;
        }
    };
    let outcome = drive_child(child, start.timeout_ms, ws_rx, &pending, &out_tx).await;
    ipc_task.abort();
    pending.lock().await.clear();
    if let Some(code) = outcome {
        let _ = out_tx.send(WsOutMsg::Exit { code }).await;
    }
}

fn spawn_command(
    state: &AppState,
    start: &WsStartMsg,
    cwd: &Path,
    pending: &PendingMap,
    out_tx: &mpsc::Sender<WsOutMsg>,
) -> Result<(Child, tokio::task::JoinHandle<()>), String> {
    #[cfg(unix)]
    {
        let (host_std, child_std) = std::os::unix::net::UnixStream::pair()
            .map_err(|e| format!("failed to create tool ipc pair: {e}"))?;
        host_std
            .set_nonblocking(true)
            .map_err(|e| format!("failed to configure tool ipc socket: {e}"))?;
        let host_stream = tokio::net::UnixStream::from_std(host_std)
            .map_err(|e| format!("failed to register tool ipc socket: {e}"))?;
        let mut cmd = build_ws_command(state, start, cwd);
        cmd.env("NACHO_TOOL_FD", TOOL_IPC_FD.to_string());
        attach_unix_ipc(&mut cmd, &child_std);
        let child = cmd
            .spawn()
            .map_err(|e| format!("failed to spawn command: {e}"))?;
        drop(child_std);
        let ipc_task = tokio::spawn(serve_ipc_stream(
            host_stream,
            Arc::clone(pending),
            out_tx.clone(),
        ));
        Ok((child, ipc_task))
    }
    #[cfg(not(unix))]
    {
        let _ = (pending, out_tx);
        let mut cmd = build_ws_command(state, start, cwd);
        let child = cmd
            .spawn()
            .map_err(|e| format!("failed to spawn command: {e}"))?;
        Ok((child, tokio::spawn(async {})))
    }
}

fn build_ws_command(state: &AppState, start: &WsStartMsg, cwd: &Path) -> Command {
    let mut cmd = Command::new("bash");
    cmd.arg("-lc")
        .arg(&start.command)
        .current_dir(cwd)
        .env("CARGO_HOME", &state.cargo_home)
        .env("NACHO_PERSIST_DIR", &state.persist_dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (k, v) in &start.env {
        if !k.is_empty() && !k.eq_ignore_ascii_case("NACHO_TOOL_FD") {
            cmd.env(k, v);
        }
    }
    cmd
}

#[cfg(unix)]
fn attach_unix_ipc(cmd: &mut Command, child_std: &std::os::unix::net::UnixStream) {
    use std::os::fd::AsRawFd;
    let child_fd = child_std.as_raw_fd();
    unsafe {
        cmd.pre_exec(move || {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            if child_fd != TOOL_IPC_FD {
                if libc::dup2(child_fd, TOOL_IPC_FD) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                let _ = libc::close(child_fd);
            } else {
                let flags = libc::fcntl(TOOL_IPC_FD, libc::F_GETFD);
                if flags == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::fcntl(TOOL_IPC_FD, libc::F_SETFD, flags & !libc::FD_CLOEXEC) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
}

async fn drive_child(
    mut child: Child,
    timeout_ms: Option<u64>,
    ws_rx: futures_util::stream::SplitStream<WebSocket>,
    pending: &PendingMap,
    out_tx: &mpsc::Sender<WsOutMsg>,
) -> Option<i32> {
    let stdout_task = child
        .stdout
        .take()
        .map(|s| tokio::spawn(pump_output(s, false, out_tx.clone())));
    let stderr_task = child
        .stderr
        .take()
        .map(|s| tokio::spawn(pump_output(s, true, out_tx.clone())));
    let limit = Duration::from_millis(
        timeout_ms
            .unwrap_or(DEFAULT_TIMEOUT_MS)
            .clamp(1_000, MAX_TIMEOUT_MS),
    );
    let exit_code = wait_child_loop(&mut child, limit, ws_rx, pending, out_tx).await;
    if let Some(task) = stdout_task {
        let _ = task.await;
    }
    if let Some(task) = stderr_task {
        let _ = task.await;
    }
    exit_code
}

async fn wait_child_loop(
    child: &mut Child,
    limit: Duration,
    mut ws_rx: futures_util::stream::SplitStream<WebSocket>,
    pending: &PendingMap,
    out_tx: &mpsc::Sender<WsOutMsg>,
) -> Option<i32> {
    let sleep = tokio::time::sleep(limit);
    tokio::pin!(sleep);
    loop {
        tokio::select! {
            status = child.wait() => {
                return Some(status.ok().and_then(|s| s.code()).unwrap_or(1));
            }
            () = &mut sleep => {
                terminate_process_group(child).await;
                let _ = out_tx.send(WsOutMsg::Stderr {
                    chunk: format!("command timed out after {}ms\n", limit.as_millis()),
                }).await;
                return Some(124);
            }
            frame = ws_rx.next() => {
                match handle_incoming_frame(frame, pending).await {
                    FrameAction::Continue => {}
                    FrameAction::Cancel => {
                        terminate_process_group(child).await;
                        return Some(130);
                    }
                    FrameAction::Disconnected => {
                        terminate_process_group(child).await;
                        return None;
                    }
                }
            }
        }
    }
}

enum FrameAction {
    Continue,
    Cancel,
    Disconnected,
}

async fn handle_incoming_frame(
    frame: Option<Result<Message, axum::Error>>,
    pending: &PendingMap,
) -> FrameAction {
    match frame {
        Some(Ok(Message::Text(text))) => {
            if text.len() > MAX_WS_FRAME_BYTES {
                return FrameAction::Disconnected;
            }
            match serde_json::from_str::<WsHostMsg>(text.as_str()) {
                Ok(WsHostMsg::Cancel) => FrameAction::Cancel,
                Ok(WsHostMsg::ToolRes { id, result, error }) => {
                    if let Some(tx) = pending.lock().await.remove(&id) {
                        let _ = tx.send(IpcToolRes { id, result, error }).await;
                    }
                    FrameAction::Continue
                }
                Err(_) => FrameAction::Continue,
            }
        }
        Some(Ok(Message::Ping(_) | Message::Pong(_))) => FrameAction::Continue,
        Some(Ok(Message::Close(_) | Message::Binary(_))) | Some(Err(_)) | None => {
            FrameAction::Disconnected
        }
    }
}

async fn pump_output<R: AsyncRead + Unpin>(
    mut reader: R,
    is_stderr: bool,
    out_tx: mpsc::Sender<WsOutMsg>,
) {
    let mut buf = [0_u8; STREAM_READ_BUF];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let chunk = String::from_utf8_lossy(&buf[..n]).into_owned();
                let msg = if is_stderr {
                    WsOutMsg::Stderr { chunk }
                } else {
                    WsOutMsg::Stdout { chunk }
                };
                if out_tx.send(msg).await.is_err() {
                    break;
                }
            }
        }
    }
}

#[cfg(unix)]
async fn serve_ipc_stream(
    stream: tokio::net::UnixStream,
    pending: PendingMap,
    out_tx: mpsc::Sender<WsOutMsg>,
) {
    let (read_half, write_half) = stream.into_split();
    let writer = Arc::new(Mutex::new(write_half));
    let mut reader = BufReader::new(read_half);
    let mut line_buf = Vec::new();
    loop {
        line_buf.clear();
        let Ok(n) = read_bounded_line(&mut reader, &mut line_buf, MAX_TOOL_LINE_BYTES).await else {
            break;
        };
        if n == 0 {
            break;
        }
        let Ok(line) = std::str::from_utf8(&line_buf) else {
            break;
        };
        let Ok(req) = serde_json::from_str::<IpcToolReq>(line.trim()) else {
            continue;
        };
        if !dispatch_ipc_req(req, &pending, &out_tx, &writer).await {
            break;
        }
    }
}

#[cfg(unix)]
async fn dispatch_ipc_req(
    req: IpcToolReq,
    pending: &PendingMap,
    out_tx: &mpsc::Sender<WsOutMsg>,
    writer: &Arc<Mutex<tokio::net::unix::OwnedWriteHalf>>,
) -> bool {
    let (res_tx, mut res_rx) = mpsc::channel::<IpcToolRes>(1);
    {
        let mut map = pending.lock().await;
        if map.len() >= MAX_TOOL_PENDING || map.contains_key(&req.id) {
            let err_res = IpcToolRes {
                id: req.id,
                result: None,
                error: Some(json!({ "code": "tool_req_rejected", "message": "duplicate or saturated tool request" })),
            };
            let _ = write_ipc_res(writer, &err_res).await;
            return true;
        }
        map.insert(req.id.clone(), res_tx);
    }
    let out_msg = WsOutMsg::ToolReq {
        id: req.id.clone(),
        method: req.method,
        params: req.params,
    };
    if out_tx.send(out_msg).await.is_err() {
        pending.lock().await.remove(&req.id);
        return false;
    }
    let writer = Arc::clone(writer);
    tokio::spawn(async move {
        if let Some(reply) = res_rx.recv().await {
            let _ = write_ipc_res(&writer, &reply).await;
        }
    });
    true
}

#[cfg(unix)]
async fn write_ipc_res(
    writer: &Arc<Mutex<tokio::net::unix::OwnedWriteHalf>>,
    reply: &IpcToolRes,
) -> std::io::Result<()> {
    let mut line = serde_json::to_string(reply)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    line.push('\n');
    let mut guard = writer.lock().await;
    guard.write_all(line.as_bytes()).await?;
    guard.flush().await
}

#[cfg(unix)]
async fn read_bounded_line<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    out: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<usize> {
    let mut total = 0_usize;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(total);
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if total.saturating_add(take) > max_bytes {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "ipc line exceeds max bytes",
                ));
            }
            out.extend_from_slice(&available[..take]);
            reader.consume(take);
            return Ok(total + take);
        }
        let len = available.len();
        if total.saturating_add(len) > max_bytes {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "ipc line exceeds max bytes",
            ));
        }
        out.extend_from_slice(available);
        reader.consume(len);
        total += len;
    }
}

async fn terminate_process_group(child: &mut Child) {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        let pgid = -(pid as i32);
        unsafe {
            libc::kill(pgid, libc::SIGTERM);
        }
        if tokio::time::timeout(Duration::from_millis(KILL_GRACE_MS), child.wait())
            .await
            .is_ok()
        {
            unsafe {
                libc::kill(pgid, libc::SIGKILL);
            }
            return;
        }
        unsafe {
            libc::kill(pgid, libc::SIGKILL);
        }
    }
    let _ = child.kill().await;
    let _ = child.wait().await;
}

fn resolve_cwd(workspace_dir: &Path, raw: &str) -> PathBuf {
    let trimmed = raw.trim().trim_start_matches("./");
    if trimmed.is_empty() || trimmed == "." {
        return workspace_dir.to_path_buf();
    }
    if trimmed.starts_with('/') || trimmed.starts_with('\\') {
        return workspace_dir.to_path_buf();
    }
    let mut out = workspace_dir.to_path_buf();
    for seg in trimmed.split(['/', '\\']) {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return workspace_dir.to_path_buf();
        }
        out.push(seg);
    }
    out
}
