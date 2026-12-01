use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};

use nacho_contracts::file_store::AttachmentRef;
use nacho_contracts::protocol::{RpcRequest, RpcResponse};
use nacho_contracts::ui::{UiActionReq, UiActionRes, UiSnapshot};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

pub const DEFAULT_LOCAL_RPC_URL: &str = "http://127.0.0.1:7420/rpc";
pub const DEFAULT_REMOTE_SESSION_ID: &str = "default";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EndpointKind {
    Local(String),
    RemoteHttp { base_url: String, session_id: String },
}

impl EndpointKind {
    pub fn default_local() -> Self {
        Self::Local(DEFAULT_LOCAL_RPC_URL.to_owned())
    }

    pub fn from_input(raw: &str) -> Self {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Self::default_local();
        }
        let lower = trimmed.to_ascii_lowercase();
        let is_loopback = lower.contains("127.0.0.1") || lower.contains("localhost");
        if !is_loopback && !lower.ends_with("/rpc") && !lower.ends_with("/ws") {
            return Self::RemoteHttp {
                base_url: trimmed.to_owned(),
                session_id: DEFAULT_REMOTE_SESSION_ID.to_owned(),
            };
        }
        Self::Local(trimmed.to_owned())
    }

    pub fn display_url(&self) -> &str {
        match self {
            Self::Local(url) => url,
            Self::RemoteHttp { base_url, .. } => base_url,
        }
    }

    pub fn ws_url(&self) -> Option<String> {
        match self {
            Self::Local(url) => ws_url_for_local(url),
            Self::RemoteHttp { .. } => None,
        }
    }
}

pub fn ws_url_for_local(rpc_url: &str) -> Option<String> {
    let trimmed = rpc_url.trim();
    let (scheme, rest) = if let Some(rest) = trimmed.strip_prefix("http://") {
        ("ws://", rest)
    } else if let Some(rest) = trimmed.strip_prefix("https://") {
        ("wss://", rest)
    } else if let Some(rest) = trimmed.strip_prefix("ws://") {
        ("ws://", rest)
    } else {
        let rest = trimmed.strip_prefix("wss://")?;
        ("wss://", rest)
    };
    let base = rest.trim_end_matches('/');
    let base = base.strip_suffix("/rpc").unwrap_or(base);
    let base = base.strip_suffix("/ws").unwrap_or(base);
    if base.is_empty() {
        return None;
    }
    Some(format!("{scheme}{base}/ws"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientError {
    Network(String),
    HttpStatus { status: u16, body: String },
    Decode(String),
    Rpc { code: i32, message: String },
    Kernel(String),
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Network(msg) => write!(f, "network error: {msg}"),
            Self::HttpStatus { status, body } => write!(f, "http {status}: {body}"),
            Self::Decode(msg) => write!(f, "decode error: {msg}"),
            Self::Rpc { code, message } => write!(f, "rpc error ({code}): {message}"),
            Self::Kernel(msg) => write!(f, "kernel error: {msg}"),
        }
    }
}

impl std::error::Error for ClientError {}

pub struct NachoClient {
    http: reqwest::Client,
    next_id: AtomicU64,
}

impl Default for NachoClient {
    fn default() -> Self {
        Self::new()
    }
}

pub struct FileUpload<'a> {
    pub scope_id: &'a str,
    pub name: &'a str,
    pub mime_type: &'a str,
    pub bytes: Vec<u8>,
}

impl NachoClient {
    pub fn new() -> Self {
        Self {
            http: reqwest::Client::new(),
            next_id: AtomicU64::new(1),
        }
    }

    fn alloc_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    pub async fn get_ui_snapshot(&self, endpoint: &EndpointKind) -> Result<UiSnapshot, ClientError> {
        match endpoint {
            EndpointKind::Local(url) => self.rpc_call(url, "nacho/ui/snapshot", json!({})).await,
            EndpointKind::RemoteHttp {
                base_url,
                session_id,
            } => {
                let url = remote_url(base_url, session_id, "ui");
                self.get_json(&url).await
            }
        }
    }

    pub async fn dispatch_ui_action(
        &self,
        endpoint: &EndpointKind,
        req: &UiActionReq,
    ) -> Result<UiActionRes, ClientError> {
        match endpoint {
            EndpointKind::Local(url) => self.rpc_call(url, "nacho/ui/action", req).await,
            EndpointKind::RemoteHttp {
                base_url,
                session_id,
            } => {
                let url = remote_url(base_url, session_id, "ui/action");
                self.post_json(&url, req).await
            }
        }
    }

    pub async fn fetch_file_bytes(
        &self,
        endpoint: &EndpointKind,
        path: &str,
        max_bytes: Option<usize>,
    ) -> Result<Vec<u8>, ClientError> {
        let url = resolve_file_url(endpoint, path)?;
        let mut req = self.http.get(url);
        if let Some(limit) = max_bytes.filter(|n| *n > 0) {
            req = req.header("Range", format!("bytes=0-{}", limit - 1));
        }
        let response = req
            .send()
            .await
            .map_err(|e| ClientError::Network(e.to_string()))?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(ClientError::HttpStatus {
                status: status.as_u16(),
                body,
            });
        }
        let bytes = response
            .bytes()
            .await
            .map_err(|e| ClientError::Network(e.to_string()))?;
        Ok(bytes.to_vec())
    }

    pub async fn upload_file(
        &self,
        endpoint: &EndpointKind,
        file: FileUpload<'_>,
    ) -> Result<AttachmentRef, ClientError> {
        let url = files_upload_url(endpoint)?;
        let encoded_name = percent_encode_header(file.name);
        let content_type = if file.mime_type.trim().is_empty() {
            "application/octet-stream"
        } else {
            file.mime_type
        };
        let response = self
            .http
            .post(url)
            .header("X-File-Name", encoded_name)
            .header("X-Scope-Id", file.scope_id)
            .header("Content-Type", content_type)
            .body(file.bytes)
            .send()
            .await
            .map_err(|e| ClientError::Network(e.to_string()))?;
        decode_http_json(response).await
    }

    async fn rpc_call<P: Serialize, R: DeserializeOwned>(
        &self,
        url: &str,
        method: &str,
        params: P,
    ) -> Result<R, ClientError> {
        let params_val =
            serde_json::to_value(params).map_err(|e| ClientError::Decode(e.to_string()))?;
        let req = build_rpc_request(self.alloc_id(), method, params_val);
        let resp: RpcResponse = self.post_json(url, &req).await?;
        parse_rpc_response(resp)
    }

    async fn get_json<R: DeserializeOwned>(&self, url: &str) -> Result<R, ClientError> {
        let response = self
            .http
            .get(url)
            .send()
            .await
            .map_err(|e| ClientError::Network(e.to_string()))?;
        decode_http_json(response).await
    }

    async fn post_json<B: Serialize, R: DeserializeOwned>(
        &self,
        url: &str,
        body: &B,
    ) -> Result<R, ClientError> {
        let response = self
            .http
            .post(url)
            .json(body)
            .send()
            .await
            .map_err(|e| ClientError::Network(e.to_string()))?;
        decode_http_json(response).await
    }
}

async fn decode_http_json<R: DeserializeOwned>(
    response: reqwest::Response,
) -> Result<R, ClientError> {
    let status = response.status();
    let text = response
        .text()
        .await
        .map_err(|e| ClientError::Network(e.to_string()))?;
    if !status.is_success() {
        return Err(ClientError::HttpStatus {
            status: status.as_u16(),
            body: text,
        });
    }
    serde_json::from_str(&text).map_err(|e| ClientError::Decode(e.to_string()))
}

pub fn build_rpc_request(id: u64, method: &str, params: Value) -> RpcRequest {
    RpcRequest {
        jsonrpc: "2.0".to_owned(),
        id: Some(Value::from(id)),
        method: method.to_owned(),
        params,
    }
}

pub fn parse_rpc_response<T: DeserializeOwned>(resp: RpcResponse) -> Result<T, ClientError> {
    if let Some(err) = resp.error {
        return Err(ClientError::Rpc {
            code: err.code,
            message: err.message,
        });
    }
    let result = resp.result.unwrap_or(Value::Null);
    serde_json::from_value(result).map_err(|e| ClientError::Decode(e.to_string()))
}

pub fn remote_url(base_url: &str, session_id: &str, suffix: &str) -> String {
    let trimmed = base_url.trim_end_matches('/');
    let tail = suffix.trim_start_matches('/');
    format!("{trimmed}/sessions/{session_id}/{tail}")
}

pub fn resolve_file_url(endpoint: &EndpointKind, path: &str) -> Result<String, ClientError> {
    let trimmed = path.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("//")
        || trimmed.contains('\\')
        || trimmed.contains("://")
    {
        return Err(ClientError::Network("invalid file URL".to_owned()));
    }
    let files_base = files_upload_url(endpoint)?;
    let root = files_base.strip_suffix("/files").unwrap_or(&files_base);
    let rel = trimmed.trim_start_matches('/');
    if rel.is_empty() {
        return Err(ClientError::Network("invalid file URL".to_owned()));
    }
    Ok(format!("{root}/{rel}"))
}

pub fn files_upload_url(endpoint: &EndpointKind) -> Result<String, ClientError> {
    match endpoint {
        EndpointKind::Local(url) => {
            let trimmed = url.trim().trim_end_matches('/');
            let base = trimmed.strip_suffix("/rpc").unwrap_or(trimmed);
            let base = base.strip_suffix("/ws").unwrap_or(base);
            if base.is_empty() {
                return Err(ClientError::Network("invalid local endpoint".to_owned()));
            }
            Ok(format!("{base}/files"))
        }
        EndpointKind::RemoteHttp { base_url, .. } => {
            let trimmed = base_url.trim().trim_end_matches('/');
            if trimmed.is_empty() {
                return Err(ClientError::Network("invalid remote endpoint".to_owned()));
            }
            Ok(format!("{trimmed}/files"))
        }
    }
}

fn percent_encode_header(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        let unreserved = byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~');
        if unreserved {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use nacho_contracts::protocol::InitializeRes;

    #[test]
    fn derives_ws_url_for_local_endpoints() {
        assert_eq!(
            ws_url_for_local("http://127.0.0.1:7420/rpc").as_deref(),
            Some("ws://127.0.0.1:7420/ws")
        );
        assert_eq!(
            ws_url_for_local("https://nacho.local:8443/rpc").as_deref(),
            Some("wss://nacho.local:8443/ws")
        );
        assert_eq!(
            ws_url_for_local("http://127.0.0.1:7420/").as_deref(),
            Some("ws://127.0.0.1:7420/ws")
        );
        assert_eq!(ws_url_for_local("invalid-url"), None);
    }

    #[test]
    fn derives_files_upload_url_and_encodes_headers() {
        assert_eq!(
            files_upload_url(&EndpointKind::Local("http://127.0.0.1:7420/rpc".to_owned())).ok(),
            Some("http://127.0.0.1:7420/files".to_owned())
        );
        assert_eq!(
            files_upload_url(&EndpointKind::RemoteHttp {
                base_url: "https://nacho.example/".to_owned(),
                session_id: "s1".to_owned(),
            })
            .ok(),
            Some("https://nacho.example/files".to_owned())
        );
        assert_eq!(percent_encode_header("hello world.md"), "hello%20world.md");
    }

    #[test]
    fn parses_rpc_errors_and_builds_ui_requests() {
        let snap_req = build_rpc_request(10, "nacho/ui/snapshot", json!({}));
        assert_eq!(snap_req.method, "nacho/ui/snapshot");
        assert_eq!(snap_req.params, json!({}));

        let raw_err = json!({
            "jsonrpc": "2.0",
            "id": 8,
            "error": { "code": -32000, "message": "plugin missing" }
        });
        if let Ok(resp) = serde_json::from_value::<RpcResponse>(raw_err) {
            let parsed: Result<InitializeRes, _> = parse_rpc_response(resp);
            assert_eq!(
                parsed.err(),
                Some(ClientError::Rpc {
                    code: -32000,
                    message: "plugin missing".to_owned(),
                })
            );
        }
    }

    #[tokio::test]
    async fn executes_ui_snapshot_and_action_against_mock_endpoints() {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;

        let Ok(listener) = TcpListener::bind("127.0.0.1:0") else {
            return;
        };
        let Ok(addr) = listener.local_addr() else {
            return;
        };
        let handle = std::thread::spawn(move || {
            for _ in 0..4 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req_text = String::from_utf8_lossy(&buf[..n]).into_owned();
                let body = if req_text.starts_with("GET /sessions/s1/ui ") {
                    r##"{"surfaces":[],"theme":{"accent":"#112233"},"layout":{"use_system_titlebar":true}}"##
                } else if req_text.starts_with("POST /sessions/s1/ui/action ") {
                    r#"{"ok":true,"message":"cf-ok","data":{"n":1}}"#
                } else if req_text.contains("nacho/ui/snapshot") {
                    r#"{"jsonrpc":"2.0","id":1,"result":{"surfaces":[],"theme":{"mode":"light"},"layout":{}}}"#
                } else {
                    r#"{"jsonrpc":"2.0","id":2,"result":{"ok":true,"message":"rpc-ok","data":{}}}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let client = NachoClient::new();
        let local = EndpointKind::Local(format!("http://{addr}/rpc"));
        let remote = EndpointKind::RemoteHttp {
            base_url: format!("http://{addr}"),
            session_id: "s1".to_owned(),
        };

        let local_snap = client.get_ui_snapshot(&local).await;
        assert!(matches!(local_snap, Ok(ref s) if s.theme.mode.as_deref() == Some("light")));

        let req = UiActionReq {
            surface_id: "s".to_owned(),
            plugin_id: "p".to_owned(),
            service: "svc".to_owned(),
            action_id: "act".to_owned(),
            payload: json!({}),
        };
        let local_act = client.dispatch_ui_action(&local, &req).await;
        assert!(matches!(local_act, Ok(ref r) if r.ok && r.message.as_deref() == Some("rpc-ok")));

        let remote_snap = client.get_ui_snapshot(&remote).await;
        assert!(matches!(remote_snap, Ok(ref s) if s.layout.use_system_titlebar == Some(true)));

        let remote_act = client.dispatch_ui_action(&remote, &req).await;
        assert!(matches!(remote_act, Ok(ref r) if r.ok && r.message.as_deref() == Some("cf-ok")));

        let _ = handle.join();
    }

    #[test]
    fn resolve_file_url_rejects_external_and_unsafe_paths() {
        let endpoint = EndpointKind::Local("http://127.0.0.1:7420/rpc".to_owned());
        assert_eq!(
            resolve_file_url(&endpoint, "/files/att_123").ok().as_deref(),
            Some("http://127.0.0.1:7420/files/att_123")
        );
        for bad in [
            "",
            "/",
            "//evil.example/files/a",
            "https://evil.example/files/a",
            "http://evil.example/files/a",
            "file:///etc/passwd",
            "/files\\a",
        ] {
            assert!(
                resolve_file_url(&endpoint, bad).is_err(),
                "expected error for {bad:?}"
            );
        }
    }
}
