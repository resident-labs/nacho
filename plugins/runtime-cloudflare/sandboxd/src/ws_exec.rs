use std::collections::{BTreeMap, HashSet};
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
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{Mutex, mpsc, oneshot, watch};

use crate::state::AppState;

const DEFAULT_TIMEOUT_MS: u64 = 120_000;
const MAX_TIMEOUT_MS: u64 = 600_000;
const START_FRAME_TIMEOUT: Duration = Duration::from_secs(10);
const WS_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const IPC_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const KILL_GRACE_MS: u64 = 500;
const PGID_POLL_MS: u64 = 25;
const MAX_WS_FRAME_BYTES: usize = 1024 * 1024;
const MAX_TOOL_LINE_BYTES: usize = 1024 * 1024;
const MAX_TOOL_PENDING: usize = 64;
const OUTPUT_CHANNEL_CAP: usize = 128;
const CONTROL_CHANNEL_CAP: usize = 64;
const STREAM_READ_BUF: usize = 4096;
const TOOL_IPC_FD: i32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunTerminal {
    Exit(i32),
    Cancelled,
    Failed,
    Disconnected,
}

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

type PendingSet = Arc<Mutex<HashSet<String>>>;

struct SpawnedRun {
    child: Child,
    pgid: Option<i32>,
    ipc_res_tx: mpsc::Sender<IpcToolRes>,
    ipc_tasks: Vec<tokio::task::JoinHandle<()>>,
}

struct ChildPipes {
    stdout_done: Option<tokio::task::JoinHandle<()>>,
    stderr_done: Option<tokio::task::JoinHandle<()>>,
    stdout_rx: Option<oneshot::Receiver<()>>,
    stderr_rx: Option<oneshot::Receiver<()>>,
}

struct RunIo {
    pending: PendingSet,
    out_tx: mpsc::Sender<WsOutMsg>,
    ctrl_tx: mpsc::Sender<WsOutMsg>,
    terminal_tx: watch::Sender<Option<RunTerminal>>,
    terminal_rx: watch::Receiver<Option<RunTerminal>>,
}

fn set_terminal_once(tx: &watch::Sender<Option<RunTerminal>>, terminal: RunTerminal) {
    let _ = tx.send_if_modified(|slot| {
        if slot.is_some() {
            false
        } else {
            *slot = Some(terminal);
            true
        }
    });
}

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

async fn write_ws_msg(
    ws_tx: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    msg: &WsOutMsg,
) -> bool {
    let Ok(text) = serde_json::to_string(msg) else {
        return true;
    };
    if text.len() > MAX_WS_FRAME_BYTES {
        return false;
    }
    matches!(
        tokio::time::timeout(WS_WRITE_TIMEOUT, ws_tx.send(Message::Text(text.into()))).await,
        Ok(Ok(()))
    )
}

async fn run_ws_writer(
    mut ws_tx: futures_util::stream::SplitSink<WebSocket, Message>,
    mut out_rx: mpsc::Receiver<WsOutMsg>,
    mut ctrl_rx: mpsc::Receiver<WsOutMsg>,
    exit_rx: oneshot::Receiver<i32>,
    terminal_tx: watch::Sender<Option<RunTerminal>>,
) {
    let mut out_open = true;
    let mut ctrl_open = true;
    let mut failed = false;
    while out_open || ctrl_open {
        let next_msg = tokio::select! {
            biased;
            msg = ctrl_rx.recv(), if ctrl_open => {
                if msg.is_none() { ctrl_open = false; }
                msg
            }
            msg = out_rx.recv(), if out_open => {
                if msg.is_none() { out_open = false; }
                msg
            }
        };
        if let Some(msg) = next_msg
            && !write_ws_msg(&mut ws_tx, &msg).await
        {
            set_terminal_once(&terminal_tx, RunTerminal::Disconnected);
            failed = true;
            break;
        }
    }
    if !failed
        && let Ok(code) = exit_rx.await
    {
        let _ = write_ws_msg(&mut ws_tx, &WsOutMsg::Exit { code }).await;
    }
    let _ = tokio::time::timeout(WS_WRITE_TIMEOUT, ws_tx.close()).await;
}

async fn handle_ws_connection(socket: WebSocket, state: AppState) {
    let (mut ws_tx, mut ws_rx) = socket.split();
    let Some(start) = read_start_frame(&mut ws_rx).await else {
        let _ = tokio::time::timeout(WS_WRITE_TIMEOUT, ws_tx.close()).await;
        return;
    };
    let (out_tx, out_rx) = mpsc::channel::<WsOutMsg>(OUTPUT_CHANNEL_CAP);
    let (ctrl_tx, ctrl_rx) = mpsc::channel::<WsOutMsg>(CONTROL_CHANNEL_CAP);
    let (exit_tx, exit_rx) = oneshot::channel::<i32>();
    let (terminal_tx, terminal_rx) = watch::channel::<Option<RunTerminal>>(None);
    let writer_task = tokio::spawn(run_ws_writer(
        ws_tx,
        out_rx,
        ctrl_rx,
        exit_rx,
        terminal_tx.clone(),
    ));
    let io = RunIo {
        pending: Arc::new(Mutex::new(HashSet::new())),
        out_tx,
        ctrl_tx,
        terminal_tx,
        terminal_rx,
    };
    let terminal = run_ws_command(&state, start, ws_rx, io).await;
    match terminal {
        RunTerminal::Exit(code) => {
            let _ = exit_tx.send(code);
        }
        RunTerminal::Cancelled => {
            let _ = exit_tx.send(130);
        }
        RunTerminal::Failed | RunTerminal::Disconnected => {
            drop(exit_tx);
        }
    }
    let _ = tokio::time::timeout(WS_WRITE_TIMEOUT, writer_task).await;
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
    mut io: RunIo,
) -> RunTerminal {
    let cwd = resolve_cwd(&state.workspace_dir, &start.cwd);
    let _ = std::fs::create_dir_all(&cwd);
    let spawned = match spawn_command(state, &start, &cwd, &io) {
        Ok(run) => run,
        Err(err) => {
            let _ = io.out_tx.try_send(WsOutMsg::Stderr { chunk: err });
            return RunTerminal::Exit(127);
        }
    };
    let terminal = drive_child(spawned, start.timeout_ms, ws_rx, &mut io).await;
    io.pending.lock().await.clear();
    terminal
}

fn spawn_command(
    state: &AppState,
    start: &WsStartMsg,
    cwd: &Path,
    io: &RunIo,
) -> Result<SpawnedRun, String> {
    let (ipc_res_tx, ipc_res_rx) = mpsc::channel::<IpcToolRes>(MAX_TOOL_PENDING);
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
        let pgid = child.id().map(|pid| -(pid as i32));
        let (read_half, write_half) = host_stream.into_split();
        let reader_task = tokio::spawn(serve_ipc_reader(
            read_half,
            Arc::clone(&io.pending),
            io.ctrl_tx.clone(),
            ipc_res_tx.clone(),
            io.terminal_tx.clone(),
        ));
        let writer_task = tokio::spawn(serve_ipc_writer(
            write_half,
            ipc_res_rx,
            io.terminal_tx.clone(),
        ));
        Ok(SpawnedRun {
            child,
            pgid,
            ipc_res_tx,
            ipc_tasks: vec![reader_task, writer_task],
        })
    }
    #[cfg(not(unix))]
    {
        let _ = (io, ipc_res_rx);
        let mut cmd = build_ws_command(state, start, cwd);
        let child = cmd
            .spawn()
            .map_err(|e| format!("failed to spawn command: {e}"))?;
        Ok(SpawnedRun {
            child,
            pgid: None,
            ipc_res_tx,
            ipc_tasks: Vec::new(),
        })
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

fn spawn_child_pipes(child: &mut Child, out_tx: &mpsc::Sender<WsOutMsg>) -> ChildPipes {
    let (stdout_done, stdout_rx) = match child.stdout.take() {
        Some(stream) => {
            let (tx, rx) = oneshot::channel();
            let handle = tokio::spawn(pump_output(stream, false, out_tx.clone(), tx));
            (Some(handle), Some(rx))
        }
        None => (None, None),
    };
    let (stderr_done, stderr_rx) = match child.stderr.take() {
        Some(stream) => {
            let (tx, rx) = oneshot::channel();
            let handle = tokio::spawn(pump_output(stream, true, out_tx.clone(), tx));
            (Some(handle), Some(rx))
        }
        None => (None, None),
    };
    ChildPipes {
        stdout_done,
        stderr_done,
        stdout_rx,
        stderr_rx,
    }
}

async fn drive_child(
    mut run: SpawnedRun,
    timeout_ms: Option<u64>,
    ws_rx: futures_util::stream::SplitStream<WebSocket>,
    io: &mut RunIo,
) -> RunTerminal {
    let mut pipes = spawn_child_pipes(&mut run.child, &io.out_tx);
    let limit = Duration::from_millis(
        timeout_ms
            .unwrap_or(DEFAULT_TIMEOUT_MS)
            .clamp(1_000, MAX_TIMEOUT_MS),
    );
    let terminal = supervise_run(&mut run, &mut pipes, limit, ws_rx, io).await;
    for task in &run.ipc_tasks {
        task.abort();
    }
    if let Some(task) = pipes.stdout_done.take() {
        task.abort();
    }
    if let Some(task) = pipes.stderr_done.take() {
        task.abort();
    }
    terminate_process_group(&mut run.child, run.pgid).await;
    terminal
}

async fn await_optional_rx(rx: &mut Option<oneshot::Receiver<()>>) {
    match rx {
        Some(receiver) => {
            let _ = receiver.await;
            *rx = None;
        }
        None => std::future::pending::<()>().await,
    }
}

async fn wait_leader(child: &mut Child, done: bool) -> Option<i32> {
    if done {
        std::future::pending::<Option<i32>>().await
    } else {
        Some(child.wait().await.ok().and_then(|s| s.code()).unwrap_or(1))
    }
}

async fn supervise_run(
    run: &mut SpawnedRun,
    pipes: &mut ChildPipes,
    limit: Duration,
    mut ws_rx: futures_util::stream::SplitStream<WebSocket>,
    io: &mut RunIo,
) -> RunTerminal {
    let sleep = tokio::time::sleep(limit);
    tokio::pin!(sleep);
    let mut leader_exit: Option<i32> = None;
    loop {
        if let Some(code) = leader_exit
            && pipes.stdout_rx.is_none()
            && pipes.stderr_rx.is_none()
        {
            set_terminal_once(&io.terminal_tx, RunTerminal::Exit(code));
            return io.terminal_rx.borrow().unwrap_or(RunTerminal::Exit(code));
        }
        tokio::select! {
            biased;
            Ok(Some(term)) = async {
                io.terminal_rx.wait_for(Option::is_some).await.map(|v| *v)
            } => {
                return term;
            }
            code = wait_leader(&mut run.child, leader_exit.is_some()) => {
                leader_exit = code;
            }
            () = await_optional_rx(&mut pipes.stdout_rx) => {}
            () = await_optional_rx(&mut pipes.stderr_rx) => {}
            () = &mut sleep => {
                let _ = io.out_tx.try_send(WsOutMsg::Stderr {
                    chunk: format!("command timed out after {}ms\n", limit.as_millis()),
                });
                set_terminal_once(&io.terminal_tx, RunTerminal::Exit(124));
                return io.terminal_rx.borrow().unwrap_or(RunTerminal::Exit(124));
            }
            frame = ws_rx.next() => {
                match handle_incoming_frame(frame, &io.pending, &run.ipc_res_tx).await {
                    FrameAction::Continue => {}
                    FrameAction::Cancel => {
                        set_terminal_once(&io.terminal_tx, RunTerminal::Cancelled);
                        return io.terminal_rx.borrow().unwrap_or(RunTerminal::Cancelled);
                    }
                    FrameAction::Disconnected => {
                        set_terminal_once(&io.terminal_tx, RunTerminal::Disconnected);
                        return io.terminal_rx.borrow().unwrap_or(RunTerminal::Disconnected);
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
    pending: &PendingSet,
    ipc_res_tx: &mpsc::Sender<IpcToolRes>,
) -> FrameAction {
    match frame {
        Some(Ok(Message::Text(text))) => {
            if text.len() > MAX_WS_FRAME_BYTES {
                return FrameAction::Disconnected;
            }
            match serde_json::from_str::<WsHostMsg>(text.as_str()) {
                Ok(WsHostMsg::Cancel) => FrameAction::Cancel,
                Ok(WsHostMsg::ToolRes { id, result, error }) => {
                    let known = pending.lock().await.remove(&id);
                    if known
                        && ipc_res_tx
                            .try_send(IpcToolRes { id, result, error })
                            .is_err()
                    {
                        return FrameAction::Disconnected;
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
    done: oneshot::Sender<()>,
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
    let _ = done.send(());
}

#[cfg(unix)]
async fn serve_ipc_reader(
    read_half: tokio::net::unix::OwnedReadHalf,
    pending: PendingSet,
    ctrl_tx: mpsc::Sender<WsOutMsg>,
    ipc_res_tx: mpsc::Sender<IpcToolRes>,
    terminal_tx: watch::Sender<Option<RunTerminal>>,
) {
    let mut reader = BufReader::new(read_half);
    let mut line_buf = Vec::new();
    loop {
        line_buf.clear();
        let Ok(n) = read_bounded_line(&mut reader, &mut line_buf, MAX_TOOL_LINE_BYTES).await else {
            set_terminal_once(&terminal_tx, RunTerminal::Failed);
            break;
        };
        if n == 0 {
            break;
        }
        let Ok(line) = std::str::from_utf8(&line_buf) else {
            set_terminal_once(&terminal_tx, RunTerminal::Failed);
            break;
        };
        let Ok(req) = serde_json::from_str::<IpcToolReq>(line.trim()) else {
            continue;
        };
        if !dispatch_ipc_req(req, &pending, &ctrl_tx, &ipc_res_tx).await {
            set_terminal_once(&terminal_tx, RunTerminal::Failed);
            break;
        }
    }
}

#[cfg(unix)]
async fn dispatch_ipc_req(
    req: IpcToolReq,
    pending: &PendingSet,
    ctrl_tx: &mpsc::Sender<WsOutMsg>,
    ipc_res_tx: &mpsc::Sender<IpcToolRes>,
) -> bool {
    let admitted = {
        let mut set = pending.lock().await;
        if set.len() >= MAX_TOOL_PENDING || set.contains(&req.id) {
            false
        } else {
            set.insert(req.id.clone());
            true
        }
    };
    if !admitted {
        let err_res = IpcToolRes {
            id: req.id,
            result: None,
            error: Some(json!({
                "code": "tool_req_rejected",
                "message": "duplicate or saturated tool request"
            })),
        };
        return match ipc_res_tx.try_send(err_res) {
            Ok(()) => true,
            Err(TrySendError::Full(_) | TrySendError::Closed(_)) => false,
        };
    }
    let out_msg = WsOutMsg::ToolReq {
        id: req.id.clone(),
        method: req.method,
        params: req.params,
    };
    if ctrl_tx.try_send(out_msg).is_err() {
        pending.lock().await.remove(&req.id);
        return false;
    }
    true
}

#[cfg(unix)]
async fn serve_ipc_writer(
    mut write_half: tokio::net::unix::OwnedWriteHalf,
    mut ipc_res_rx: mpsc::Receiver<IpcToolRes>,
    terminal_tx: watch::Sender<Option<RunTerminal>>,
) {
    while let Some(reply) = ipc_res_rx.recv().await {
        let Ok(mut line) = serde_json::to_string(&reply) else {
            continue;
        };
        line.push('\n');
        let wrote = tokio::time::timeout(IPC_WRITE_TIMEOUT, async {
            write_half.write_all(line.as_bytes()).await?;
            write_half.flush().await
        })
        .await;
        if !matches!(wrote, Ok(Ok(()))) {
            set_terminal_once(&terminal_tx, RunTerminal::Failed);
            break;
        }
    }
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

async fn terminate_process_group(child: &mut Child, pgid: Option<i32>) {
    #[cfg(unix)]
    if let Some(pgid) = pgid {
        unsafe {
            libc::kill(pgid, libc::SIGTERM);
        }
        let deadline = tokio::time::Instant::now() + Duration::from_millis(KILL_GRACE_MS);
        loop {
            let _ = child.try_wait();
            let alive = unsafe { libc::kill(pgid, 0) } == 0;
            if !alive || tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(PGID_POLL_MS)).await;
        }
        if unsafe { libc::kill(pgid, 0) } == 0 {
            unsafe {
                libc::kill(pgid, libc::SIGKILL);
            }
        }
    }
    #[cfg(not(unix))]
    let _ = pgid;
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
