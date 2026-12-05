use nacho_contracts::http::{HttpRequest, HttpResponse};
use nacho_contracts::runtime::{
    ComputeStatus, METHOD_SANDBOX_CAPACITY, METHOD_SANDBOX_ENSURE, METHOD_SANDBOX_INVOKE_TOOL,
    METHOD_SANDBOX_LIST_TOOLS, SandboxCapacityRes, SandboxEnsureReq, SandboxEnsureRes,
    SandboxInvokeToolReq, SandboxListToolsReq,
};
use nacho_contracts::services;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::api::{self, CloudflareConfig, auth_headers, http_status_error, post_json, worker_endpoint};
use crate::host::{Host, HostError, call_json, decode, encode};
use crate::manifest::RUNTIME_ID;
use crate::sync;

const METHOD_SANDBOX_READ_FILE: &str = "sandbox_read_file";
const MAX_REL_PATH_BYTES: usize = 4096;

#[derive(Debug, Clone, Deserialize)]
struct SandboxReadFileReq {
    session_id: String,
    path: String,
    max_bytes: usize,
    #[serde(default)]
    expected_generation: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SandboxReadFileRes {
    bytes_base64: String,
    size_bytes: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    generation: Option<String>,
}

const SANDBOX_WORKSPACE_TOOLS: [&str; 7] = [
    "read_file",
    "write_file",
    "edit_file",
    "list_files",
    "search_files",
    "run_command",
    "code_exec",
];

fn is_sandbox_workspace_tool(name: &str) -> bool {
    SANDBOX_WORKSPACE_TOOLS.contains(&name)
}

pub(crate) async fn dispatch<H: Host>(
    host: &H,
    method: &str,
    input: Value,
) -> Option<Result<Value, HostError>> {
    match method {
        METHOD_SANDBOX_ENSURE => Some(match decode(input) {
            Ok(req) => ensure(host, req).await,
            Err(err) => Err(err),
        }),
        METHOD_SANDBOX_LIST_TOOLS => Some(match decode(input) {
            Ok(req) => list_tools(host, req).await,
            Err(err) => Err(err),
        }),
        METHOD_SANDBOX_INVOKE_TOOL => Some(invoke_tool(host, input).await),
        METHOD_SANDBOX_CAPACITY => Some(capacity(host).await),
        METHOD_SANDBOX_READ_FILE => Some(match decode(input) {
            Ok(req) => read_file(host, req).await,
            Err(err) => Err(err),
        }),
        _ => None,
    }
}

async fn capacity<H: Host>(host: &H) -> Result<Value, HostError> {
    let healthy = api::load_config(host).await.is_ok();
    encode(&SandboxCapacityRes {
        available_slots: None,
        active_sessions: 0,
        healthy,
    })
}

async fn ensure<H: Host>(host: &H, req: SandboxEnsureReq) -> Result<Value, HostError> {
    validate_session_id(&req.session_id)?;
    let config = api::load_config(host).await?;
    let status = fetch_compute_status(host, &config, &req.session_id).await?;
    sync::sync_project_workspace(host, &config, &req.session_id).await;
    encode(&SandboxEnsureRes {
        session_id: req.session_id,
        runtime_id: RUNTIME_ID.to_owned(),
        ready: true,
        instance_id: None,
        detail: Some(ensure_detail(&config, &status)),
    })
}

async fn list_tools<H: Host>(host: &H, req: SandboxListToolsReq) -> Result<Value, HostError> {
    validate_session_id(&req.session_id)?;
    let config = api::load_config(host).await?;
    let path = format!("service/{}/list_defs", services::TOOLS);
    let url = worker_endpoint(&config, &req.session_id, &path);
    let mut listed: Value = post_json(host, &config, &url, &Value::Null).await?;
    if let Some(tools) = listed.get_mut("tools").and_then(Value::as_array_mut) {
        tools.retain(|tool| {
            tool.get("name")
                .and_then(Value::as_str)
                .is_some_and(is_sandbox_workspace_tool)
        });
    }
    Ok(listed)
}

async fn invoke_tool<H: Host>(host: &H, input: Value) -> Result<Value, HostError> {
    let req: SandboxInvokeToolReq = decode(input.clone())?;
    validate_session_id(&req.session_id)?;
    if !is_sandbox_workspace_tool(&req.tool_name) {
        return Err(HostError::new(
            "tool_not_allowed",
            format!("sandbox tool '{}' is not a workspace tool", req.tool_name),
        ));
    }
    let config = api::load_config(host).await?;
    sync::sync_project_workspace(host, &config, &req.session_id).await;
    let path = format!("service/{}/invoke", services::TOOLS);
    let url = worker_endpoint(&config, &req.session_id, &path);
    post_json(host, &config, &url, &input).await
}

async fn fetch_compute_status<H: Host>(
    host: &H,
    config: &CloudflareConfig,
    session_id: &str,
) -> Result<ComputeStatus, HostError> {
    let url = worker_endpoint(config, session_id, "compute/status");
    let http_req = HttpRequest {
        method: "GET".to_owned(),
        url: url.clone(),
        headers: auth_headers(config),
        body: None,
    };
    let response: HttpResponse = call_json(host, services::HTTP, "request", &http_req).await?;
    if response.status >= 400 {
        return Err(http_status_error(&url, response.status, &response.body));
    }
    serde_json::from_str(&response.body)
        .map_err(|error| HostError::new("cloudflare_decode", error.to_string()))
}

fn ensure_detail(config: &CloudflareConfig, status: &ComputeStatus) -> String {
    if let Some(detail) = status.detail.as_deref().filter(|s| !s.trim().is_empty()) {
        return detail.to_owned();
    }
    match (status.tier.as_deref(), status.instance_size.as_deref()) {
        (Some(tier), Some(size)) => format!("{} ({tier}, {size})", config.account),
        (Some(tier), None) => format!("{} ({tier})", config.account),
        _ => config.account.clone(),
    }
}

async fn read_file<H: Host>(host: &H, req: SandboxReadFileReq) -> Result<Value, HostError> {
    validate_session_id(&req.session_id)?;
    validate_rel_path(&req.path)?;
    let config = api::load_config(host).await?;
    let url = worker_endpoint(&config, &req.session_id, "sandbox/files/export");
    let body = json!({
        "path": req.path,
        "max_bytes": req.max_bytes,
        "expected_generation": req.expected_generation,
    });
    let mut headers = auth_headers(&config);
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
    let parsed: SandboxReadFileRes = serde_json::from_str(&resp.body)
        .map_err(|error| HostError::new("cloudflare_decode", error.to_string()))?;
    encode(&parsed)
}

fn parse_export_http_error(url: &str, status: u16, body: &str) -> HostError {
    if let Ok(val) = serde_json::from_str::<Value>(body)
        && let Some(code) = val.get("error").and_then(Value::as_str)
    {
        let msg = val
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or(code);
        return HostError::new(code, msg);
    }
    if status == 413 {
        return HostError::new("payload_too_large", "file exceeds max_bytes limit");
    }
    http_status_error(url, status, body)
}

fn validate_rel_path(path: &str) -> Result<(), HostError> {
    if path.is_empty()
        || path.len() > MAX_REL_PATH_BYTES
        || path.starts_with('/')
        || path.starts_with('\\')
        || path.contains('\\')
        || path.chars().any(char::is_control)
        || path.split('/').any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return Err(HostError::new(
            "invalid_path",
            "path must be a clean workspace-relative path",
        ));
    }
    Ok(())
}

fn validate_session_id(session_id: &str) -> Result<(), HostError> {
    if session_id.is_empty()
        || matches!(session_id, "." | "..")
        || session_id
            .chars()
            .any(|ch| matches!(ch, '/' | '?' | '#') || ch.is_whitespace() || ch.is_control())
    {
        return Err(HostError::new(
            "invalid_input",
            "session_id must be non-empty without '/', '?', '#', whitespace, or control characters",
        ));
    }
    Ok(())
}
