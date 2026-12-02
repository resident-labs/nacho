use nacho_contracts::http::{HttpRequest, HttpResponse};
use nacho_contracts::runtime::{ComputeSessionReq, ComputeStatus};
use nacho_contracts::services;
use nacho_contracts::tools::InvokeToolReq;
use serde::Serialize;
use serde_json::Value;

use crate::api::{self, CloudflareConfig, auth_headers, http_status_error, post_json, worker_endpoint};
use crate::host::{Host, HostError, call_json, decode, encode};
use crate::manifest::RUNTIME_ID;
use crate::sync;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct SandboxEnsureRes {
    session_id: String,
    runtime_id: String,
    ready: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
}

pub(crate) async fn dispatch<H: Host>(
    host: &H,
    method: &str,
    input: Value,
) -> Option<Result<Value, HostError>> {
    match method {
        "sandbox_ensure" => Some(match decode(input) {
            Ok(req) => ensure(host, req).await,
            Err(err) => Err(err),
        }),
        "sandbox_list_tools" => Some(match decode(input) {
            Ok(req) => list_tools(host, req).await,
            Err(err) => Err(err),
        }),
        "sandbox_invoke_tool" => Some(invoke_tool(host, input).await),
        _ => None,
    }
}

async fn ensure<H: Host>(host: &H, req: ComputeSessionReq) -> Result<Value, HostError> {
    validate_session_id(&req.session_id)?;
    let config = api::load_config(host).await?;
    let status = fetch_compute_status(host, &config, &req.session_id).await?;
    sync::sync_project_workspace(host, &config, &req.session_id).await;
    encode(&SandboxEnsureRes {
        session_id: req.session_id,
        runtime_id: RUNTIME_ID.to_owned(),
        ready: true,
        detail: Some(ensure_detail(&config, &status)),
    })
}

async fn list_tools<H: Host>(host: &H, req: ComputeSessionReq) -> Result<Value, HostError> {
    validate_session_id(&req.session_id)?;
    let config = api::load_config(host).await?;
    let path = format!("service/{}/list_defs", services::TOOLS);
    let url = worker_endpoint(&config, &req.session_id, &path);
    post_json(host, &config, &url, &Value::Null).await
}

async fn invoke_tool<H: Host>(host: &H, input: Value) -> Result<Value, HostError> {
    let req: InvokeToolReq = decode(input.clone())?;
    validate_session_id(&req.session_id)?;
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
