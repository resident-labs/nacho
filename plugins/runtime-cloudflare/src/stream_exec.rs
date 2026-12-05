use std::collections::BTreeMap;
use std::fmt;

use futures_util::{SinkExt, StreamExt};
use nacho_contracts::http::{HttpRequest, HttpResponse};
use nacho_contracts::services;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

use crate::api::{CloudflareConfig, auth_headers, http_status_error, worker_endpoint};
use crate::host::{Host, HostError, call_json};

const CHANNEL_CAP: usize = 256;
const MAX_REL_PATH_BYTES: usize = 4096;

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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportFileReq {
    pub session_id: String,
    pub path: String,
    pub max_bytes: usize,
    pub expected_generation: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportFileRes {
    pub bytes_base64: String,
    pub size_bytes: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<String>,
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
    pub expected_generation: Option<String>,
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

pub struct SandboxExecStream {
    session_id: String,
    run_id: String,
    generation: Option<String>,
    cmd_tx: mpsc::Sender<HostStreamCommand>,
    evt_rx: mpsc::Receiver<SandboxStreamEvent>,
    pump: tokio::task::JoinHandle<()>,
}

impl SandboxExecStream {
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn run_id(&self) -> &str {
        &self.run_id
    }

    pub fn generation(&self) -> Option<&str> {
        self.generation.as_deref()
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
        self.send_command(HostStreamCommand::Cancel).await
    }

    pub fn close(self) {
        self.pump.abort();
    }

    async fn send_command(&self, command: HostStreamCommand) -> Result<(), StreamExecError> {
        self.cmd_tx
            .send(command)
            .await
            .map_err(|_| StreamExecError::new("sandbox_stream_closed", "sandbox exec stream closed"))
    }
}

impl Drop for SandboxExecStream {
    fn drop(&mut self) {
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
    Ok(format!("{ws_base}/sessions/{session_id}/sandbox/exec/ws"))
}

pub(crate) async fn export_file_via_host<H: Host>(
    host: &H,
    config: &CloudflareConfig,
    req: &ExportFileReq,
) -> Result<ExportFileRes, StreamExecError> {
    validate_session_id(&req.session_id)?;
    validate_rel_path(&req.path)?;
    let expected = req.expected_generation.trim();
    if expected.is_empty() {
        return Err(StreamExecError::new(
            "invalid_input",
            "expected_generation is required",
        ));
    }
    let url = worker_endpoint(config, &req.session_id, "sandbox/files/export");
    let body = json!({
        "path": req.path,
        "max_bytes": req.max_bytes,
        "expected_generation": expected,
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
    if parsed.generation.as_deref() != Some(expected) {
        return Err(StreamExecError::new(
            "sandbox_generation_changed",
            "exported file generation does not match expected generation",
        ));
    }
    Ok(parsed)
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

fn verify_ws_generation(
    expected: Option<&str>,
    actual: Option<&str>,
) -> Result<(), StreamExecError> {
    let Some(expected) = expected.map(str::trim).filter(|val| !val.is_empty()) else {
        return Ok(());
    };
    if actual != Some(expected) {
        return Err(StreamExecError::new(
            "sandbox_generation_changed",
            "sandbox generation header did not match expected_generation",
        ));
    }
    Ok(())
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
    if req.run_id.trim().is_empty() {
        return Err(StreamExecError::new(
            "invalid_input",
            "run_id must not be empty",
        ));
    }
    let mut ws_req = ws_url
        .into_client_request()
        .map_err(|err| StreamExecError::new("invalid_url", err.to_string()))?;
    if let Some(token) = api_token.filter(|val| !val.trim().is_empty()) {
        insert_header(ws_req.headers_mut(), "authorization", &format!("Bearer {token}"))?;
    }
    if let Some(expected) = req
        .expected_generation
        .as_deref()
        .filter(|val| !val.trim().is_empty())
    {
        insert_header(ws_req.headers_mut(), "x-nacho-expected-generation", expected)?;
    }
    let (mut socket, response) = connect_async(ws_req)
        .await
        .map_err(|err| StreamExecError::new("sandbox_ws_connect", err.to_string()))?;
    let generation = response
        .headers()
        .get("x-nacho-sandbox-generation")
        .and_then(|val| val.to_str().ok())
        .map(str::to_owned);
    if let Err(err) = verify_ws_generation(req.expected_generation.as_deref(), generation.as_deref())
    {
        let _ = socket.close(None).await;
        return Err(err);
    }
    let start_json = serde_json::to_string(&req.start)
        .map_err(|err| StreamExecError::new("serialize", err.to_string()))?;
    socket
        .send(Message::Text(start_json.into()))
        .await
        .map_err(|err| StreamExecError::new("sandbox_ws_send", err.to_string()))?;
    let (cmd_tx, cmd_rx) = mpsc::channel(CHANNEL_CAP);
    let (evt_tx, evt_rx) = mpsc::channel(CHANNEL_CAP);
    let pump = tokio::spawn(pump_socket(socket, cmd_rx, evt_tx));
    Ok(SandboxExecStream {
        session_id: req.session_id,
        run_id: req.run_id,
        generation,
        cmd_tx,
        evt_rx,
        pump,
    })
}

async fn pump_socket(
    socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
    mut cmd_rx: mpsc::Receiver<HostStreamCommand>,
    evt_tx: mpsc::Sender<SandboxStreamEvent>,
) {
    let (mut ws_tx, mut ws_rx) = socket.split();
    loop {
        tokio::select! {
            cmd = cmd_rx.recv() => {
                let Some(cmd) = cmd else {
                    let _ = ws_tx.close().await;
                    break;
                };
                let Ok(text) = serde_json::to_string(&cmd) else {
                    continue;
                };
                if ws_tx.send(Message::Text(text.into())).await.is_err() {
                    break;
                }
            }
            frame = ws_rx.next() => {
                match frame {
                    Some(Ok(Message::Text(text))) => {
                        if let Ok(event) = serde_json::from_str::<SandboxStreamEvent>(text.as_str())
                            && evt_tx.send(event).await.is_err()
                        {
                            let _ = ws_tx.close().await;
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    Some(Ok(_)) => {}
                }
            }
        }
    }
}
