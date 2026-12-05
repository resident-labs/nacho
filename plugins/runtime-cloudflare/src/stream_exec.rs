use std::collections::BTreeMap;

use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

use crate::host::HostError;

const CHANNEL_CAP: usize = 256;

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

    pub async fn send_tool_result(&self, id: String, result: Value) -> Result<(), HostError> {
        self.send_command(HostStreamCommand::ToolRes {
            id,
            result: Some(result),
            error: None,
        })
        .await
    }

    pub async fn send_tool_error(&self, id: String, error: Value) -> Result<(), HostError> {
        self.send_command(HostStreamCommand::ToolRes {
            id,
            result: None,
            error: Some(error),
        })
        .await
    }

    pub async fn cancel(&self) -> Result<(), HostError> {
        self.send_command(HostStreamCommand::Cancel).await
    }

    pub fn close(self) {
        self.pump.abort();
    }

    async fn send_command(&self, command: HostStreamCommand) -> Result<(), HostError> {
        self.cmd_tx
            .send(command)
            .await
            .map_err(|_| HostError::new("sandbox_stream_closed", "sandbox exec stream closed"))
    }
}

impl Drop for SandboxExecStream {
    fn drop(&mut self) {
        self.pump.abort();
    }
}

pub fn ws_exec_url(worker_url: &str, session_id: &str) -> Result<String, HostError> {
    if session_id.is_empty()
        || matches!(session_id, "." | "..")
        || session_id
            .chars()
            .any(|ch| matches!(ch, '/' | '?' | '#') || ch.is_whitespace() || ch.is_control())
    {
        return Err(HostError::new("invalid_input", "invalid session_id"));
    }
    let trimmed = worker_url.trim().trim_end_matches('/');
    let ws_base = if let Some(rest) = trimmed.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        format!("ws://{rest}")
    } else if trimmed.starts_with("wss://") || trimmed.starts_with("ws://") {
        trimmed.to_owned()
    } else {
        return Err(HostError::new(
            "invalid_config",
            "worker_url must start with http://, https://, ws://, or wss://",
        ));
    };
    Ok(format!("{ws_base}/sessions/{session_id}/sandbox/exec/ws"))
}

pub async fn open_stream_direct(
    ws_url: &str,
    api_token: Option<&str>,
    req: StreamExecOpenReq,
) -> Result<SandboxExecStream, HostError> {
    if req.run_id.trim().is_empty() {
        return Err(HostError::new("invalid_input", "run_id must not be empty"));
    }
    let mut ws_req = ws_url
        .into_client_request()
        .map_err(|err| HostError::new("invalid_url", err.to_string()))?;
    if let Some(token) = api_token.filter(|val| !val.trim().is_empty()) {
        let header = format!("Bearer {token}")
            .parse()
            .map_err(|_| HostError::new("invalid_header", "invalid authorization header"))?;
        ws_req.headers_mut().insert("authorization", header);
    }
    if let Some(expected) = req
        .expected_generation
        .as_deref()
        .filter(|val| !val.trim().is_empty())
    {
        let header = expected
            .parse()
            .map_err(|_| HostError::new("invalid_header", "invalid expected_generation header"))?;
        ws_req
            .headers_mut()
            .insert("x-nacho-expected-generation", header);
    }
    let (mut socket, response) = connect_async(ws_req)
        .await
        .map_err(|err| HostError::new("sandbox_ws_connect", err.to_string()))?;
    let generation = response
        .headers()
        .get("x-nacho-sandbox-generation")
        .and_then(|val| val.to_str().ok())
        .map(str::to_owned);
    let start_json = serde_json::to_string(&req.start)
        .map_err(|err| HostError::new("serialize", err.to_string()))?;
    socket
        .send(Message::Text(start_json.into()))
        .await
        .map_err(|err| HostError::new("sandbox_ws_send", err.to_string()))?;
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
