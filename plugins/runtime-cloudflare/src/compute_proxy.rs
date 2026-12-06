use nacho_contracts::compute::{
    ComputeCapability, ComputeCapacityRes, ComputeProvider, ComputeSessionReq, ComputeTier,
    ProviderAdmission, RegisterComputeProviderReq, UnregisterComputeProviderReq,
};
use nacho_contracts::http::{HttpRequest, HttpResponse};
use nacho_contracts::services;
use serde_json::{Value, json};

use crate::api::{self, CloudflareConfig, auth_headers};
use crate::host::{Host, HostError, call_json, call_void, decode, encode};
use crate::manifest::{
    CONTAINER_PROVIDER_ID, CONTAINER_SERVICE, ID, ISOLATE_PROVIDER_ID, ISOLATE_SERVICE,
};
use crate::sync;

const POOL_SESSION: &str = "_pool";

pub(crate) async fn register_providers<H: Host>(
    host: &H,
    config: &CloudflareConfig,
) -> Result<(), HostError> {
    let isolate_req = RegisterComputeProviderReq {
        provider: isolate_provider(config),
    };
    call_void(host, services::COMPUTE, "register", &isolate_req).await?;
    let container_req = RegisterComputeProviderReq {
        provider: container_provider(config),
    };
    call_void(host, services::COMPUTE, "register", &container_req).await
}

pub(crate) async fn unregister_providers<H: Host>(host: &H) {
    for id in [ISOLATE_PROVIDER_ID, CONTAINER_PROVIDER_ID] {
        let req = UnregisterComputeProviderReq { id: id.to_owned() };
        let _ = call_void(host, services::COMPUTE, "unregister", &req).await;
    }
}

pub(crate) fn compute_endpoint(
    config: &CloudflareConfig,
    session_id: &str,
    kind: &str,
    method: &str,
) -> String {
    format!(
        "{}/compute/sessions/{session_id}/{kind}/{method}",
        config.worker_url.trim_end_matches('/')
    )
}

pub(crate) async fn dispatch<H: Host>(
    host: &H,
    service: &str,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    let kind = match service {
        ISOLATE_SERVICE => "isolate",
        CONTAINER_SERVICE => "container",
        _ => return Err(unknown(service, method)),
    };
    if !method_allowed(kind, method) {
        return Err(unknown(service, method));
    }
    if method == "capacity" {
        return forward_capacity(host, kind).await;
    }
    let config = api::load_config(host).await?;
    if method == "pull_changes" {
        let req: ComputeSessionReq = decode(input)?;
        let url = compute_endpoint(&config, &req.session_id, kind, "changes");
        let res = sync::pull_changes_from_url(host, &config, &req.session_id, &url).await?;
        return encode(&res);
    }
    let session_id = extract_session_id(&input)?;
    if matches!(method, "ensure" | "invoke_tool") {
        sync::sync_bound_session_project(host, &config, &session_id, kind).await;
    }
    let url = compute_endpoint(&config, &session_id, kind, method);
    post_compute_json(host, &config, &url, &input).await
}

fn method_allowed(kind: &str, method: &str) -> bool {
    match kind {
        "isolate" => matches!(
            method,
            "ensure"
                | "invoke_tool"
                | "capacity"
                | "status"
                | "clear"
                | "export_workspace"
                | "pull_changes"
                | "git_status"
                | "git_diff"
        ),
        "container" => matches!(
            method,
            "ensure"
                | "invoke_tool"
                | "capacity"
                | "status"
                | "sleep"
                | "clear"
                | "import_workspace"
                | "pull_changes"
                | "git_status"
                | "git_diff"
        ),
        _ => false,
    }
}

async fn forward_capacity<H: Host>(host: &H, kind: &str) -> Result<Value, HostError> {
    let Ok(config) = api::load_config(host).await else {
        return encode(&ComputeCapacityRes {
            admission: ProviderAdmission::Unavailable,
            available_slots: None,
            active_sessions: 0,
        });
    };
    let url = compute_endpoint(&config, POOL_SESSION, kind, "capacity");
    post_compute_json(host, &config, &url, &json!({})).await
}

fn extract_session_id(input: &Value) -> Result<String, HostError> {
    input
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|sid| !sid.trim().is_empty())
        .map(str::to_owned)
        .ok_or_else(|| HostError::new("invalid_request", "missing session_id"))
}

async fn post_compute_json<H: Host>(
    host: &H,
    config: &CloudflareConfig,
    url: &str,
    input: &Value,
) -> Result<Value, HostError> {
    let body = serde_json::to_string(input)
        .map_err(|error| HostError::new("serialize", error.to_string()))?;
    let mut headers = auth_headers(config);
    headers.insert("content-type".to_owned(), "application/json".to_owned());
    let http_req = HttpRequest {
        method: "POST".to_owned(),
        url: url.to_owned(),
        headers,
        body: Some(body),
    };
    let response: HttpResponse = call_json(host, services::HTTP, "request", &http_req).await?;
    if response.status >= 400 {
        return Err(parse_compute_error(url, response.status, &response.body));
    }
    if response.body.trim().is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_str(&response.body)
        .map_err(|error| HostError::new("cloudflare_decode", error.to_string()))
}

fn parse_compute_error(url: &str, status: u16, body: &str) -> HostError {
    if let Ok(parsed) = serde_json::from_str::<Value>(body)
        && let Some(code) = parsed.get("code").and_then(Value::as_str)
    {
        let message = parsed
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("Cloudflare compute request failed");
        return HostError::new(code, message);
    }
    let snippet: String = body.trim().chars().take(240).collect();
    let msg = if snippet.is_empty() {
        format!("POST {url} returned status {status}")
    } else {
        format!("POST {url} returned status {status}: {snippet}")
    };
    HostError::new("cloudflare_http", msg)
}

fn isolate_provider(config: &CloudflareConfig) -> ComputeProvider {
    ComputeProvider {
        id: ISOLATE_PROVIDER_ID.to_owned(),
        plugin_id: ID.to_owned(),
        service: ISOLATE_SERVICE.to_owned(),
        label: "Cloudflare Isolate".to_owned(),
        description: "Fast V8 isolate with workspace VFS, POSIX shell, and JavaScript execution"
            .to_owned(),
        tier: ComputeTier::Isolate,
        priority: 60,
        admission: ProviderAdmission::Open,
        capabilities: vec![
            ComputeCapability::WorkspaceFiles,
            ComputeCapability::Shell,
            ComputeCapability::CodeExec,
            ComputeCapability::Changes,
        ],
        compatible_targets: vec![CONTAINER_PROVIDER_ID.to_owned()],
        status_detail: Some(format!("Cloudflare Workers ({})", config.account)),
    }
}

fn container_provider(config: &CloudflareConfig) -> ComputeProvider {
    ComputeProvider {
        id: CONTAINER_PROVIDER_ID.to_owned(),
        plugin_id: ID.to_owned(),
        service: CONTAINER_SERVICE.to_owned(),
        label: "Cloudflare Container".to_owned(),
        description: "Full Linux container on Cloudflare SandboxContainer".to_owned(),
        tier: ComputeTier::Container,
        priority: 50,
        admission: ProviderAdmission::Open,
        capabilities: vec![
            ComputeCapability::WorkspaceFiles,
            ComputeCapability::Shell,
            ComputeCapability::CodeExec,
            ComputeCapability::Hydrate,
            ComputeCapability::Changes,
            ComputeCapability::Sleep,
        ],
        compatible_targets: Vec::new(),
        status_detail: Some(format!("Cloudflare SandboxContainer ({})", config.account)),
    }
}

fn unknown(service: &str, method: &str) -> HostError {
    HostError::new(
        "unknown_method",
        format!("unsupported call {service}.{method}"),
    )
}
