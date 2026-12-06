use std::collections::BTreeMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use nacho_contracts::http::{HttpRequest, HttpResponse};
use nacho_contracts::services;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{Notify, mpsc};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, WebSocketConfig};
use tokio_tungstenite::{Connector, MaybeTlsStream, WebSocketStream, connect_async_tls_with_config};

use crate::api::{CloudflareConfig, auth_headers, http_status_error};
use crate::compute_proxy;
use crate::host::{Host, HostError, call_json};

const DEFAULT_EVENT_CHANNEL_CAP: usize = 256;
const CMD_CHANNEL_CAP: usize = 64;
const MAX_REL_PATH_BYTES: usize = 4096;
const MAX_WS_FRAME_BYTES: usize = 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const START_SEND_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const CANCEL_SEND_TIMEOUT: Duration = Duration::from_millis(250);
const CLOSE_SEND_TIMEOUT: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamExecError {
    pub code: String,
    pub message: String,
}

impl StreamExecError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for StreamExecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for StreamExecError {}

impl From<HostError> for StreamExecError {
    fn from(err: HostError) -> Self {
        Self::new(err.code, err.message)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxIdentity {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportFileReq {
    pub session_id: String,
    pub path: String,
    pub max_bytes: usize,
    pub expected_generation: String,
    pub expected_workspace_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportFileRes {
    pub bytes_base64: String,
    pub size_bytes: usize,
    pub generation: String,
    pub workspace_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamExecStart {
    pub command: String,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct StreamExecOpenReq {
    pub session_id: String,
    pub run_id: String,
    pub start: StreamExecStart,
    pub expected_generation: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SandboxStreamEvent {
    Stdout {
        chunk: String,
    },
    Stderr {
        chunk: String,
    },
    ToolReq {
        id: String,
        method: String,
        #[serde(default)]
        params: Value,
    },
    Exit {
        code: i32,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HostStreamCommand {
    ToolRes {
        id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        result: Option<Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<Value>,
    },
    Cancel,
}

#[derive(Clone, Copy)]
pub(crate) struct StreamOptions {
    pub event_cap: usize,
    pub write_timeout: Duration,
}

impl Default for StreamOptions {
    fn default() -> Self {
        Self {
            event_cap: DEFAULT_EVENT_CHANNEL_CAP,
            write_timeout: DEFAULT_WRITE_TIMEOUT,
        }
    }
}

pub struct SandboxExecStream {
    session_id: String,
    run_id: String,
    generation: String,
    cmd_tx: mpsc::Sender<String>,
    evt_rx: mpsc::Receiver<SandboxStreamEvent>,
    cancelled: Arc<AtomicBool>,
    cancel_notify: Arc<Notify>,
    disconnect_error: Arc<Mutex<Option<StreamExecError>>>,
    pump: tokio::task::JoinHandle<()>,
}

impl SandboxExecStream {
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn run_id(&self) -> &str {
        &self.run_id
    }

    pub fn generation(&self) -> &str {
        &self.generation
    }

    pub fn disconnect_error(&self) -> Option<StreamExecError> {
        self.disconnect_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub async fn next_event(&mut self) -> Option<SandboxStreamEvent> {
        self.evt_rx.recv().await
    }

    pub async fn send_tool_result(&self, id: String, result: Value) -> Result<(), StreamExecError> {
        self.send_command(HostStreamCommand::ToolRes {
            id,
            result: Some(result),
            error: None,
        })
        .await
    }

    pub async fn send_tool_error(&self, id: String, error: Value) -> Result<(), StreamExecError> {
        self.send_command(HostStreamCommand::ToolRes {
            id,
            result: None,
            error: Some(error),
        })
        .await
    }

    pub async fn cancel(&self) -> Result<(), StreamExecError> {
        self.cancelled.store(true, Ordering::Release);
        self.cancel_notify.notify_waiters();
        if self.pump.is_finished() {
            return Err(StreamExecError::new(
                "sandbox_stream_closed",
                "sandbox exec stream closed",
            ));
        }
        Ok(())
    }

    pub fn close(self) {
        self.cancelled.store(true, Ordering::Release);
        self.cancel_notify.notify_waiters();
        self.pump.abort();
    }

    async fn send_command(&self, command: HostStreamCommand) -> Result<(), StreamExecError> {
        let encoded = serde_json::to_string(&command)
            .map_err(|err| StreamExecError::new("serialize", err.to_string()))?;
        if encoded.len() > MAX_WS_FRAME_BYTES {
            return Err(StreamExecError::new(
                "frame_too_large",
                "outgoing control frame exceeds max_frame_bytes",
            ));
        }
        self.cmd_tx
            .try_send(encoded)
            .map_err(|err| match err {
                TrySendError::Full(_) => {
                    self.cancelled.store(true, Ordering::Release);
                    self.cancel_notify.notify_waiters();
                    StreamExecError::new(
                        "command_queue_full",
                        "control command queue saturated; closing transport",
                    )
                }
                TrySendError::Closed(_) => {
                    StreamExecError::new("sandbox_stream_closed", "sandbox exec stream closed")
                }
            })
    }
}

impl Drop for SandboxExecStream {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        self.cancel_notify.notify_waiters();
        self.pump.abort();
    }
}

pub fn ws_exec_url(worker_url: &str, session_id: &str) -> Result<String, StreamExecError> {
    validate_session_id(session_id)?;
    let trimmed = worker_url.trim().trim_end_matches('/');
    let ws_base = if let Some(rest) = trimmed.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        format!("ws://{rest}")
    } else if trimmed.starts_with("wss://") || trimmed.starts_with("ws://") {
        trimmed.to_owned()
    } else {
        return Err(StreamExecError::new(
            "invalid_config",
            "worker_url must start with http://, https://, ws://, or wss://",
        ));
    };
    Ok(format!("{ws_base}/compute/sessions/{session_id}/exec/ws"))
}

pub(crate) fn build_tls_connector() -> Result<Connector, StreamExecError> {
    let mut roots = rustls::RootCertStore::empty();
    let loaded = rustls_native_certs::load_native_certs();
    for cert in loaded.certs {
        let _ = roots.add(cert);
    }
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|err| StreamExecError::new("tls_config", err.to_string()))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Connector::Rustls(Arc::new(config)))
}

pub(crate) async fn session_identity_via_host<H: Host>(
    host: &H,
    config: &CloudflareConfig,
    session_id: &str,
) -> Result<SandboxIdentity, StreamExecError> {
    validate_session_id(session_id)?;
    let url = compute_proxy::compute_endpoint(config, session_id, "status");
    let mut headers = auth_headers(config);
    headers.insert("content-type".to_owned(), "application/json".to_owned());
    let http_req = HttpRequest {
        method: "POST".to_owned(),
        url: url.clone(),
        headers,
        body: Some(json!({ "session_id": session_id }).to_string()),
    };
    let resp: HttpResponse = call_json(host, services::HTTP, "request", &http_req).await?;
    if resp.status >= 400 {
        return Err(parse_export_http_error(&url, resp.status, &resp.body));
    }
    let val: Value = serde_json::from_str(&resp.body)
        .map_err(|error| StreamExecError::new("cloudflare_decode", error.to_string()))?;
    Ok(SandboxIdentity {
        generation: val
            .get("generation")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        workspace_id: val
            .get("workspace_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
    })
}

pub(crate) async fn export_file_via_host<H: Host>(
    host: &H,
    config: &CloudflareConfig,
    req: &ExportFileReq,
) -> Result<ExportFileRes, StreamExecError> {
    validate_session_id(&req.session_id)?;
    validate_rel_path(&req.path)?;
    let expected_gen = req.expected_generation.trim();
    let expected_ws = req.expected_workspace_id.trim();
    if expected_gen.is_empty() || expected_ws.is_empty() {
        return Err(StreamExecError::new(
            "invalid_input",
            "expected_generation and expected_workspace_id are required",
        ));
    }
    let url = compute_proxy::compute_endpoint(config, &req.session_id, "export");
    let body = json!({
        "path": req.path,
        "max_bytes": req.max_bytes,
        "expected_generation": expected_gen,
        "expected_workspace_id": expected_ws,
    });
    let mut headers = auth_headers(config);
    headers.insert("content-type".to_owned(), "application/json".to_owned());
    let http_req = HttpRequest {
        method: "POST".to_owned(),
        url: url.clone(),
        headers,
        body: Some(body.to_string()),
    };
    let resp: HttpResponse = call_json(host, services::HTTP, "request", &http_req).await?;
    if resp.status >= 400 {
        return Err(parse_export_http_error(&url, resp.status, &resp.body));
    }
    let parsed: ExportFileRes = serde_json::from_str(&resp.body)
        .map_err(|error| StreamExecError::new("cloudflare_decode", error.to_string()))?;
    validate_export_response(&parsed, req.max_bytes, expected_gen, expected_ws)?;
    Ok(parsed)
}

fn validate_export_response(
    parsed: &ExportFileRes,
    max_bytes: usize,
    expected_gen: &str,
    expected_ws: &str,
) -> Result<(), StreamExecError> {
    if parsed.generation.trim() != expected_gen {
        return Err(StreamExecError::new(
            "sandbox_generation_changed",
            "exported file generation does not match expected generation",
        ));
    }
    if parsed.workspace_id.trim() != expected_ws {
        return Err(StreamExecError::new(
            "workspace_mismatch",
            "exported file workspace_id does not match expected workspace_id",
        ));
    }
    let max_b64_len = max_bytes.div_ceil(3).saturating_mul(4);
    if parsed.bytes_base64.len() > max_b64_len {
        return Err(StreamExecError::new(
            "payload_too_large",
            "encoded file exceeds max_bytes limit",
        ));
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(&parsed.bytes_base64)
        .map_err(|err| StreamExecError::new("cloudflare_decode", err.to_string()))?;
    if decoded.len() > max_bytes {
        return Err(StreamExecError::new(
            "payload_too_large",
            "decoded file exceeds max_bytes limit",
        ));
    }
    if parsed.size_bytes != decoded.len() {
        return Err(StreamExecError::new(
            "cloudflare_decode",
            "reported size_bytes does not match decoded byte length",
        ));
    }
    Ok(())
}

fn parse_export_http_error(url: &str, status: u16, body: &str) -> StreamExecError {
    if let Ok(val) = serde_json::from_str::<Value>(body)
        && let Some(code) = val.get("error").and_then(Value::as_str)
    {
        let msg = val.get("message").and_then(Value::as_str).unwrap_or(code);
        return StreamExecError::new(code, msg);
    }
    if status == 413 {
        return StreamExecError::new("payload_too_large", "file exceeds max_bytes limit");
    }
    http_status_error(url, status, body).into()
}

fn validate_session_id(session_id: &str) -> Result<(), StreamExecError> {
    if session_id.is_empty()
        || matches!(session_id, "." | "..")
        || session_id
            .chars()
            .any(|ch| matches!(ch, '/' | '?' | '#') || ch.is_whitespace() || ch.is_control())
    {
        return Err(StreamExecError::new("invalid_input", "invalid session_id"));
    }
    Ok(())
}

fn validate_rel_path(path: &str) -> Result<(), StreamExecError> {
    if path.is_empty()
        || path.len() > MAX_REL_PATH_BYTES
        || path.starts_with('/')
        || path.starts_with('\\')
        || path.contains('\\')
        || path.chars().any(char::is_control)
        || path
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return Err(StreamExecError::new(
            "invalid_path",
            "path must be a clean workspace-relative path",
        ));
    }
    Ok(())
}

fn is_loopback_ws_url(ws_url: &str) -> bool {
    let Some(rest) = ws_url.strip_prefix("ws://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host_port = authority.rsplit('@').next().unwrap_or_default();
    let host = if let Some(bracketed) = host_port.strip_prefix('[') {
        bracketed.split(']').next().unwrap_or_default()
    } else {
        host_port.split(':').next().unwrap_or_default()
    };
    matches!(host, "localhost" | "127.0.0.1" | "::1")
}

fn insert_header(
    headers: &mut tokio_tungstenite::tungstenite::http::HeaderMap,
    name: &'static str,
    value: &str,
) -> Result<(), StreamExecError> {
    let parsed = value
        .parse()
        .map_err(|_| StreamExecError::new("invalid_header", format!("invalid {name} header")))?;
    headers.insert(name, parsed);
    Ok(())
}

pub async fn open_stream_direct(
    ws_url: &str,
    api_token: Option<&str>,
    req: StreamExecOpenReq,
) -> Result<SandboxExecStream, StreamExecError> {
    open_stream_with_options(ws_url, api_token, req, StreamOptions::default()).await
}

fn build_ws_open_request(
    ws_url: &str,
    api_token: Option<&str>,
    expected_gen: &str,
) -> Result<tokio_tungstenite::tungstenite::http::Request<()>, StreamExecError> {
    let token = api_token.filter(|val| !val.trim().is_empty());
    if token.is_some() && ws_url.starts_with("ws://") && !is_loopback_ws_url(ws_url) {
        return Err(StreamExecError::new(
            "insecure_transport",
            "refusing to send bearer token over plaintext ws:// to non-loopback host",
        ));
    }
    let mut ws_req = ws_url
        .into_client_request()
        .map_err(|err| StreamExecError::new("invalid_url", err.to_string()))?;
    if let Some(token) = token {
        insert_header(
            ws_req.headers_mut(),
            "authorization",
            &format!("Bearer {token}"),
        )?;
    }
    insert_header(
        ws_req.headers_mut(),
        "x-nacho-expected-generation",
        expected_gen,
    )?;
    Ok(ws_req)
}

async fn connect_and_verify_ws(
    ws_url: &str,
    ws_req: tokio_tungstenite::tungstenite::http::Request<()>,
    expected_gen: &str,
) -> Result<WebSocketStream<MaybeTlsStream<TcpStream>>, StreamExecError> {
    let mut ws_config = WebSocketConfig::default();
    ws_config.max_frame_size = Some(MAX_WS_FRAME_BYTES);
    ws_config.max_message_size = Some(MAX_WS_FRAME_BYTES);
    let connector = if ws_url.starts_with("wss://") {
        Some(build_tls_connector()?)
    } else {
        None
    };
    let (mut socket, response) = tokio::time::timeout(
        CONNECT_TIMEOUT,
        connect_async_tls_with_config(ws_req, Some(ws_config), false, connector),
    )
    .await
    .map_err(|_| {
        StreamExecError::new(
            "sandbox_ws_timeout",
            "timed out connecting to sandbox exec stream",
        )
    })?
    .map_err(|err| StreamExecError::new("sandbox_ws_connect", err.to_string()))?;
    let actual_gen = response
        .headers()
        .get("x-nacho-sandbox-generation")
        .and_then(|val| val.to_str().ok())
        .map(str::trim)
        .filter(|val| !val.is_empty());
    if actual_gen != Some(expected_gen) {
        let _ = tokio::time::timeout(CLOSE_SEND_TIMEOUT, socket.close(None)).await;
        return Err(StreamExecError::new(
            "sandbox_generation_changed",
            "sandbox generation header did not match expected_generation",
        ));
    }
    Ok(socket)
}

pub(crate) async fn open_stream_with_options(
    ws_url: &str,
    api_token: Option<&str>,
    req: StreamExecOpenReq,
    opts: StreamOptions,
) -> Result<SandboxExecStream, StreamExecError> {
    if req.run_id.trim().is_empty() {
        return Err(StreamExecError::new(
            "invalid_input",
            "run_id must not be empty",
        ));
    }
    let expected_gen = req.expected_generation.trim();
    if expected_gen.is_empty() {
        return Err(StreamExecError::new(
            "invalid_input",
            "expected_generation is required",
        ));
    }
    let start_json = serde_json::to_string(&req.start)
        .map_err(|err| StreamExecError::new("serialize", err.to_string()))?;
    if start_json.len() > MAX_WS_FRAME_BYTES {
        return Err(StreamExecError::new(
            "frame_too_large",
            "start frame exceeds max_frame_bytes",
        ));
    }
    let ws_req = build_ws_open_request(ws_url, api_token, expected_gen)?;
    let mut socket = connect_and_verify_ws(ws_url, ws_req, expected_gen).await?;
    tokio::time::timeout(START_SEND_TIMEOUT, socket.send(Message::Text(start_json.into())))
        .await
        .map_err(|_| StreamExecError::new("sandbox_ws_timeout", "timed out sending start frame"))?
        .map_err(|err| StreamExecError::new("sandbox_ws_send", err.to_string()))?;
    let (cmd_tx, cmd_rx) = mpsc::channel(CMD_CHANNEL_CAP);
    let (evt_tx, evt_rx) = mpsc::channel(opts.event_cap.max(1));
    let cancelled = Arc::new(AtomicBool::new(false));
    let cancel_notify = Arc::new(Notify::new());
    let disconnect_error = Arc::new(Mutex::new(None));
    let pump = tokio::spawn(pump_socket(
        socket,
        cmd_rx,
        evt_tx,
        PumpControl {
            cancelled: Arc::clone(&cancelled),
            cancel_notify: Arc::clone(&cancel_notify),
            disconnect_error: Arc::clone(&disconnect_error),
            write_timeout: opts.write_timeout,
        },
    ));
    Ok(SandboxExecStream {
        session_id: req.session_id,
        run_id: req.run_id,
        generation: expected_gen.to_owned(),
        cmd_tx,
        evt_rx,
        cancelled,
        cancel_notify,
        disconnect_error,
        pump,
    })
}

struct PumpControl {
    cancelled: Arc<AtomicBool>,
    cancel_notify: Arc<Notify>,
    disconnect_error: Arc<Mutex<Option<StreamExecError>>>,
    write_timeout: Duration,
}

fn record_disconnect(slot: &Arc<Mutex<Option<StreamExecError>>>, code: &str, message: &str) {
    let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        *guard = Some(StreamExecError::new(code, message));
    }
}

async fn send_cancel_or_drop(
    ws_tx: &mut futures_util::stream::SplitSink<WebSocketStream<MaybeTlsStream<TcpStream>>, Message>,
    ctrl: &PumpControl,
) -> bool {
    let cancel_json = serde_json::to_string(&HostStreamCommand::Cancel)
        .unwrap_or_else(|_| "{\"type\":\"cancel\"}".to_owned());
    let sent = tokio::time::timeout(
        CANCEL_SEND_TIMEOUT,
        ws_tx.send(Message::Text(cancel_json.into())),
    )
    .await;
    if !matches!(sent, Ok(Ok(()))) {
        record_disconnect(
            &ctrl.disconnect_error,
            "cancelled",
            "cancel interrupted stalled transport",
        );
        return false;
    }
    true
}

async fn send_command_bounded(
    ws_tx: &mut futures_util::stream::SplitSink<WebSocketStream<MaybeTlsStream<TcpStream>>, Message>,
    encoded: String,
    ctrl: &PumpControl,
) -> bool {
    let send_fut = tokio::time::timeout(
        ctrl.write_timeout,
        ws_tx.send(Message::Text(encoded.into())),
    );
    tokio::select! {
        biased;
        () = ctrl.cancel_notify.notified() => {
            record_disconnect(
                &ctrl.disconnect_error,
                "cancelled",
                "cancel interrupted pending write",
            );
            false
        }
        res = send_fut => {
            match res {
                Ok(Ok(())) => true,
                Ok(Err(_)) => {
                    record_disconnect(&ctrl.disconnect_error, "transport_closed", "failed to send control frame");
                    false
                }
                Err(_) => {
                    record_disconnect(&ctrl.disconnect_error, "write_timeout", "timed out writing control frame");
                    false
                }
            }
        }
    }
}

async fn deliver_ws_frame(
    frame: Option<Result<Message, tokio_tungstenite::tungstenite::Error>>,
    ws_tx: &mut futures_util::stream::SplitSink<WebSocketStream<MaybeTlsStream<TcpStream>>, Message>,
    evt_tx: &mpsc::Sender<SandboxStreamEvent>,
    ctrl: &PumpControl,
    saw_exit: &mut bool,
) -> bool {
    match frame {
        Some(Ok(Message::Text(text))) => {
            let Ok(event) = serde_json::from_str::<SandboxStreamEvent>(text.as_str()) else {
                return true;
            };
            if matches!(event, SandboxStreamEvent::Exit { .. }) {
                *saw_exit = true;
            }
            match evt_tx.try_send(event) {
                Ok(()) => true,
                Err(TrySendError::Full(_)) => {
                    record_disconnect(
                        &ctrl.disconnect_error,
                        "event_queue_overflow",
                        "sandbox event queue overflowed; closing transport",
                    );
                    let _ = tokio::time::timeout(
                        CLOSE_SEND_TIMEOUT,
                        ws_tx.send(Message::Close(Some(CloseFrame {
                            code: CloseCode::Policy,
                            reason: "event_queue_overflow".into(),
                        }))),
                    )
                    .await;
                    let _ = tokio::time::timeout(CLOSE_SEND_TIMEOUT, ws_tx.close()).await;
                    false
                }
                Err(TrySendError::Closed(_)) => {
                    let _ = tokio::time::timeout(CLOSE_SEND_TIMEOUT, ws_tx.close()).await;
                    false
                }
            }
        }
        Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
            if !*saw_exit {
                record_disconnect(
                    &ctrl.disconnect_error,
                    "transport_closed",
                    "sandbox exec stream disconnected before exit",
                );
            }
            false
        }
        Some(Ok(_)) => true,
    }
}

async fn wait_cancel(ctrl: &PumpControl, cancel_sent: bool) {
    if cancel_sent {
        std::future::pending::<()>().await;
    } else if !ctrl.cancelled.load(Ordering::Acquire) {
        ctrl.cancel_notify.notified().await;
    }
}

async fn pump_socket(
    socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
    mut cmd_rx: mpsc::Receiver<String>,
    evt_tx: mpsc::Sender<SandboxStreamEvent>,
    ctrl: PumpControl,
) {
    let (mut ws_tx, mut ws_rx) = socket.split();
    let mut saw_exit = false;
    let mut cancel_sent = false;
    loop {
        tokio::select! {
            biased;
            () = wait_cancel(&ctrl, cancel_sent) => {
                cancel_sent = true;
                if !send_cancel_or_drop(&mut ws_tx, &ctrl).await {
                    break;
                }
            }
            cmd = cmd_rx.recv() => {
                let Some(encoded) = cmd else {
                    let _ = tokio::time::timeout(CLOSE_SEND_TIMEOUT, ws_tx.close()).await;
                    break;
                };
                if !send_command_bounded(&mut ws_tx, encoded, &ctrl).await {
                    break;
                }
            }
            frame = ws_rx.next() => {
                if !deliver_ws_frame(frame, &mut ws_tx, &evt_tx, &ctrl, &mut saw_exit).await {
                    break;
                }
            }
        }
    }
}
