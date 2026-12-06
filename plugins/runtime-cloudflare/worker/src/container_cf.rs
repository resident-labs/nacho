use std::collections::BTreeMap;

use futures_util::StreamExt;
use js_sys::{Array, Function, Promise, Reflect};
use nacho_contracts::compute::{ComputeState, ComputeStatus};
use nacho_contracts::exec::{ExecResult, RepoHydration};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use worker::{Env, Headers, Method, Request, RequestInit, Response, Stub};

use crate::stream_cf::StreamHub;

pub const CONTAINER_BINDING: &str = "SANDBOX_CONTAINER";
pub const CONTAINER_BACKEND: &str = "cf-container";

const CONTAINER_BASE_URL: &str = "https://sandbox.internal";

#[derive(Serialize)]
struct HydrateBody<'a> {
    session_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    remote_url: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    branch: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    commit: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bundle_base64: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    patch: Option<&'a str>,
    files: &'a BTreeMap<String, String>,
    deleted_files: &'a [String],
}

#[derive(Serialize)]
struct SyncBody<'a> {
    files: &'a BTreeMap<String, String>,
    deleted_files: &'a [String],
}

#[derive(Serialize)]
struct ContainerExecBody<'a> {
    session_id: &'a str,
    command: &'a str,
    cwd: &'a str,
    timeout_ms: u64,
    env: &'a BTreeMap<String, String>,
}

#[derive(Deserialize, Default)]
struct SandboxStatusPayload {
    #[serde(default)]
    state: String,
    #[serde(default)]
    instance_size: Option<String>,
    #[serde(default)]
    hydrated: bool,
    #[serde(default)]
    generation: Option<String>,
    #[serde(default)]
    can_sleep: bool,
    #[serde(default)]
    detail: Option<String>,
}

#[derive(Deserialize, Default)]
struct HealthPayload {
    #[serde(default)]
    generation: Option<String>,
    #[serde(default)]
    hydrated: bool,
}

pub struct SandboxStatusInfo {
    pub status: ComputeStatus,
    pub generation: Option<String>,
    pub hydrated: bool,
    pub can_sleep: bool,
}

pub struct ContainerExecParams<'a> {
    pub session_id: &'a str,
    pub command: &'a str,
    pub cwd: &'a str,
    pub timeout_ms: u64,
    pub env_vars: &'a BTreeMap<String, String>,
}

pub fn has_container_binding(env: &Env) -> bool {
    env.durable_object(CONTAINER_BINDING).is_ok()
}

pub fn lookup_binding(env: &JsValue, name: &str) -> Result<JsValue, String> {
    let value = Reflect::get(env, &JsValue::from_str(name)).map_err(|e| js_message(&e))?;
    if value.is_undefined() || value.is_null() {
        return Err(format!("missing binding: {name}"));
    }
    Ok(value)
}

pub fn js_message(value: &JsValue) -> String {
    if let Some(message) = value.as_string() {
        return message;
    }
    if let Ok(msg) = Reflect::get(value, &JsValue::from_str("message"))
        && let Some(text) = msg.as_string()
        && !text.trim().is_empty()
    {
        return text;
    }
    if let Ok(stack) = Reflect::get(value, &JsValue::from_str("stack"))
        && let Some(text) = stack.as_string()
        && !text.trim().is_empty()
    {
        return text;
    }
    "javascript interop error".to_owned()
}

pub async fn await_js(value: JsValue) -> Result<JsValue, String> {
    match value.dyn_into::<Promise>() {
        Ok(promise) => JsFuture::from(promise).await.map_err(|e| js_message(&e)),
        Err(value) => Ok(value),
    }
}

pub fn call_js(target: &JsValue, name: &str, args: &Array) -> Result<JsValue, String> {
    let func = Reflect::get(target, &JsValue::from_str(name))
        .map_err(|e| js_message(&e))?
        .dyn_into::<Function>()
        .map_err(|_| format!("missing function: {name}"))?;
    func.apply(target, args).map_err(|e| js_message(&e))
}

fn container_stub(env: &Env, session_id: &str) -> Result<Stub, String> {
    let ns = env
        .durable_object(CONTAINER_BINDING)
        .map_err(|e| e.to_string())?;
    let id = ns.id_from_name(session_id).map_err(|e| e.to_string())?;
    id.get_stub().map_err(|e| e.to_string())
}

fn build_request(
    session_id: &str,
    method: Method,
    path: &str,
    body: Option<String>,
) -> Result<Request, String> {
    let url = format!("{CONTAINER_BASE_URL}{path}");
    let headers = Headers::new();
    let _ = headers.set("content-type", "application/json");
    let _ = headers.set("x-nacho-session-id", session_id);
    let mut init = RequestInit::new();
    init.with_method(method);
    init.with_headers(headers);
    if let Some(body) = body {
        init.with_body(Some(JsValue::from_str(&body)));
    }
    Request::new_with_init(&url, &init).map_err(|e| e.to_string())
}

async fn stub_fetch(stub: &Stub, req: Request) -> Result<Response, String> {
    stub.fetch_with_request(req)
        .await
        .map_err(|e| e.to_string())
}

pub async fn status_info(env: &Env, session_id: &str) -> Result<SandboxStatusInfo, String> {
    let Ok(stub) = container_stub(env, session_id) else {
        return Ok(SandboxStatusInfo {
            status: isolate_only_status(session_id),
            generation: None,
            hydrated: false,
            can_sleep: false,
        });
    };
    let req = build_request(session_id, Method::Get, "/__sandbox/status", None)?;
    let mut resp = stub_fetch(&stub, req).await?;
    if resp.status_code() >= 400 {
        let text = resp.text().await.unwrap_or_default();
        return Err(format!(
            "container status failed ({}): {text}",
            resp.status_code()
        ));
    }
    let text = resp.text().await.map_err(|e| e.to_string())?;
    let parsed: SandboxStatusPayload = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    Ok(build_status_info(session_id, parsed))
}

fn build_status_info(session_id: &str, parsed: SandboxStatusPayload) -> SandboxStatusInfo {
    let state = match parsed.state.as_str() {
        "awake" => ComputeState::Awake,
        "waking" => ComputeState::Waking,
        "isolate_only" => ComputeState::IsolateOnly,
        _ => ComputeState::Sleeping,
    };
    let awake = matches!(state, ComputeState::Awake | ComputeState::Waking);
    let generation = parsed
        .generation
        .filter(|value| !value.trim().is_empty());
    let status = ComputeStatus {
        session_id: session_id.to_owned(),
        runtime_id: CONTAINER_BACKEND.to_owned(),
        state,
        tier: Some(if awake { "container" } else { "isolate" }.to_owned()),
        instance_size: parsed.instance_size,
        detail: parsed.detail.or_else(|| {
            Some(if parsed.hydrated {
                "Workspace hydrated".to_owned()
            } else {
                "Scales to zero when idle".to_owned()
            })
        }),
        can_sleep: awake && parsed.can_sleep,
        can_pull_changes: true,
    };
    SandboxStatusInfo {
        status,
        generation,
        hydrated: parsed.hydrated,
        can_sleep: parsed.can_sleep,
    }
}

pub async fn status(env: &Env, session_id: &str) -> ComputeStatus {
    status_info(env, session_id)
        .await
        .map(|info| info.status)
        .unwrap_or_else(|_| sleeping_status(session_id, None))
}

pub async fn is_available(env: &Env, session_id: &str) -> bool {
    if !has_container_binding(env) {
        return false;
    }
    status_info(env, session_id)
        .await
        .is_ok_and(|info| info.status.state != ComputeState::IsolateOnly)
}

fn isolate_only_status(session_id: &str) -> ComputeStatus {
    ComputeStatus {
        session_id: session_id.to_owned(),
        runtime_id: CONTAINER_BACKEND.to_owned(),
        state: ComputeState::IsolateOnly,
        tier: Some("isolate".to_owned()),
        instance_size: None,
        detail: Some("Zero-container isolate (container binding not enabled)".to_owned()),
        can_sleep: false,
        can_pull_changes: true,
    }
}

fn sleeping_status(session_id: &str, size: Option<String>) -> ComputeStatus {
    ComputeStatus {
        session_id: session_id.to_owned(),
        runtime_id: CONTAINER_BACKEND.to_owned(),
        state: ComputeState::Sleeping,
        tier: Some("isolate".to_owned()),
        instance_size: size,
        detail: Some("Container sleeping (wakes on build commands)".to_owned()),
        can_sleep: false,
        can_pull_changes: true,
    }
}

pub async fn sleep(env: &Env, session_id: &str) -> Result<ComputeStatus, String> {
    let stub = container_stub(env, session_id)?;
    let req = build_request(
        session_id,
        Method::Post,
        "/__sandbox/sleep",
        Some("{}".to_owned()),
    )?;
    let mut resp = stub_fetch(&stub, req).await?;
    if resp.status_code() >= 400 {
        let text = resp.text().await.unwrap_or_default();
        return Err(format!(
            "container sleep failed ({}): {text}",
            resp.status_code()
        ));
    }
    Ok(status(env, session_id).await)
}

pub async fn fetch_changes(env: &Env, session_id: &str) -> Result<Option<Value>, String> {
    let current = status_info(env, session_id).await?;
    if current.status.state != ComputeState::Awake {
        return Ok(None);
    }
    let stub = container_stub(env, session_id)?;
    let req = build_request(session_id, Method::Get, "/changes", None)?;
    let mut resp = stub_fetch(&stub, req).await?;
    if resp.status_code() >= 400 {
        let text = resp.text().await.unwrap_or_default();
        return Err(format!(
            "container changes failed ({}): {text}",
            resp.status_code()
        ));
    }
    let text = resp.text().await.map_err(|e| e.to_string())?;
    let val: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    Ok(Some(val))
}

pub async fn ensure_ready(env: &Env, session_id: &str) -> Result<SandboxStatusInfo, String> {
    let stub = container_stub(env, session_id)?;
    let req = build_request(session_id, Method::Get, "/health", None)?;
    let mut resp = stub_fetch(&stub, req).await?;
    if resp.status_code() >= 400 {
        let text = resp.text().await.unwrap_or_default();
        return Err(format!(
            "container health failed ({}): {text}",
            resp.status_code()
        ));
    }
    let text = resp.text().await.unwrap_or_default();
    let health: HealthPayload = serde_json::from_str(&text).unwrap_or_default();
    let mut info = status_info(env, session_id).await?;
    if info.generation.is_none() {
        info.generation = health.generation.filter(|value| !value.trim().is_empty());
    }
    if health.hydrated {
        info.hydrated = true;
    }
    Ok(info)
}

pub async fn reset(env: &Env, session_id: &str) -> Result<(), String> {
    let stub = container_stub(env, session_id)?;
    let reset_req = build_request(session_id, Method::Post, "/reset", Some("{}".to_owned()))?;
    let mut reset_resp = stub_fetch(&stub, reset_req).await?;
    if reset_resp.status_code() >= 400 {
        let text = reset_resp.text().await.unwrap_or_default();
        return Err(format!(
            "container reset failed ({}): {text}",
            reset_resp.status_code()
        ));
    }
    let destroy_req = build_request(
        session_id,
        Method::Post,
        "/__sandbox/destroy",
        Some("{}".to_owned()),
    )?;
    let mut destroy_resp = stub_fetch(&stub, destroy_req).await?;
    if destroy_resp.status_code() >= 400 {
        let text = destroy_resp.text().await.unwrap_or_default();
        return Err(format!(
            "container destroy failed ({}): {text}",
            destroy_resp.status_code()
        ));
    }
    Ok(())
}

pub async fn hydrate(
    env: &Env,
    session_id: &str,
    hydration: Option<&RepoHydration>,
    files: &BTreeMap<String, String>,
    deleted_files: &[String],
) -> Result<(), String> {
    let info = status_info(env, session_id).await?;
    if hydration.is_none() && info.status.state == ComputeState::Awake && info.hydrated {
        return sync_files(env, session_id, files, deleted_files).await;
    }
    let mut merged_files = hydration
        .map(|h| h.untracked_files.clone())
        .unwrap_or_default();
    for (path, content) in files {
        merged_files.insert(path.clone(), content.clone());
    }
    let stub = container_stub(env, session_id)?;
    let body = HydrateBody {
        session_id,
        remote_url: hydration.and_then(|h| h.remote_url.as_deref()),
        branch: hydration.and_then(|h| h.branch.as_deref()),
        commit: hydration.and_then(|h| h.commit.as_deref()),
        bundle_base64: hydration.and_then(|h| h.bundle_base64.as_deref()),
        patch: hydration.and_then(|h| h.patch.as_deref()),
        files: &merged_files,
        deleted_files,
    };
    let payload = serde_json::to_string(&body).map_err(|e| e.to_string())?;
    let http_req = build_request(session_id, Method::Post, "/hydrate", Some(payload))?;
    let mut resp = stub_fetch(&stub, http_req).await?;
    if resp.status_code() >= 400 {
        let text = resp.text().await.unwrap_or_default();
        return Err(format!(
            "container hydrate failed ({}): {text}",
            resp.status_code()
        ));
    }
    Ok(())
}

pub async fn sync_files(
    env: &Env,
    session_id: &str,
    files: &BTreeMap<String, String>,
    deleted_files: &[String],
) -> Result<(), String> {
    if files.is_empty() && deleted_files.is_empty() {
        return Ok(());
    }
    let stub = container_stub(env, session_id)?;
    let sync = SyncBody {
        files,
        deleted_files,
    };
    let payload = serde_json::to_string(&sync).map_err(|e| e.to_string())?;
    let http_req = build_request(session_id, Method::Post, "/sync", Some(payload))?;
    let mut resp = stub_fetch(&stub, http_req).await?;
    if resp.status_code() >= 400 {
        let text = resp.text().await.unwrap_or_default();
        return Err(format!("container sync failed ({}): {text}", resp.status_code()));
    }
    Ok(())
}

pub async fn exec_sync(
    env: &Env,
    params: &ContainerExecParams<'_>,
) -> Result<ExecResult, String> {
    let stub = container_stub(env, params.session_id)?;
    let body = ContainerExecBody {
        session_id: params.session_id,
        command: params.command,
        cwd: params.cwd,
        timeout_ms: params.timeout_ms,
        env: params.env_vars,
    };
    let payload = serde_json::to_string(&body).map_err(|e| e.to_string())?;
    let http_req = build_request(params.session_id, Method::Post, "/exec", Some(payload))?;
    let mut resp = stub_fetch(&stub, http_req).await?;
    if resp.status_code() >= 400 {
        let text = resp.text().await.unwrap_or_default();
        return Err(format!("container exec failed ({}): {text}", resp.status_code()));
    }
    let text = resp.text().await.map_err(|e| e.to_string())?;
    let mut parsed: ExecResult = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    parsed.backend_used = CONTAINER_BACKEND.to_owned();
    Ok(parsed)
}

pub async fn exec_command_streaming(
    env: &Env,
    hub: &StreamHub,
    params: &ContainerExecParams<'_>,
) -> Result<ExecResult, String> {
    let stub = container_stub(env, params.session_id)?;
    let body = ContainerExecBody {
        session_id: params.session_id,
        command: params.command,
        cwd: params.cwd,
        timeout_ms: params.timeout_ms,
        env: params.env_vars,
    };
    let payload = serde_json::to_string(&body).map_err(|e| e.to_string())?;
    let http_req = build_request(
        params.session_id,
        Method::Post,
        "/exec/stream",
        Some(payload),
    )?;
    let mut resp = stub_fetch(&stub, http_req).await?;
    if resp.status_code() >= 400 {
        let text = resp.text().await.unwrap_or_default();
        return Err(format!("container exec failed ({}): {text}", resp.status_code()));
    }
    stream_sse_response(params.session_id, &mut resp, hub).await
}

async fn stream_sse_response(
    session_id: &str,
    resp: &mut Response,
    hub: &StreamHub,
) -> Result<ExecResult, String> {
    let Ok(mut stream) = resp.stream() else {
        let raw = resp.text().await.map_err(|e| e.to_string())?;
        return parse_fallback_response(session_id, &raw, hub);
    };
    let mut raw_body = String::new();
    let mut line_buf = String::new();
    let mut final_result: Option<ExecResult> = None;
    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|e| e.to_string())?;
        let text = String::from_utf8_lossy(&bytes);
        raw_body.push_str(&text);
        line_buf.push_str(&text);
        while let Some(pos) = line_buf.find('\n') {
            let line = line_buf[..pos].trim_end_matches('\r').to_owned();
            line_buf.drain(..=pos);
            if let Some(done) = handle_sse_line(session_id, &line, hub) {
                final_result = Some(done);
            }
        }
    }
    if !line_buf.trim().is_empty()
        && let Some(done) = handle_sse_line(session_id, line_buf.trim(), hub)
    {
        final_result = Some(done);
    }
    if let Some(res) = final_result {
        return Ok(res);
    }
    if raw_body.trim().is_empty() {
        return Err("container command stream closed before completion".to_owned());
    }
    let mut parsed: ExecResult = serde_json::from_str(&raw_body)
        .map_err(|_| "container command stream interrupted before completion".to_owned())?;
    parsed.backend_used = CONTAINER_BACKEND.to_owned();
    Ok(parsed)
}

fn parse_fallback_response(
    session_id: &str,
    raw: &str,
    hub: &StreamHub,
) -> Result<ExecResult, String> {
    let mut final_result = None;
    for line in raw.lines() {
        if let Some(done) = handle_sse_line(session_id, line, hub) {
            final_result = Some(done);
        }
    }
    if let Some(res) = final_result {
        return Ok(res);
    }
    let mut parsed: ExecResult = serde_json::from_str(raw).map_err(|e| e.to_string())?;
    parsed.backend_used = CONTAINER_BACKEND.to_owned();
    Ok(parsed)
}

fn handle_sse_line(session_id: &str, line: &str, hub: &StreamHub) -> Option<ExecResult> {
    let data = line.trim().strip_prefix("data:")?;
    let value: Value = serde_json::from_str(data.trim()).ok()?;
    match value.get("type").and_then(Value::as_str) {
        Some("chunk") => {
            if let Some(chunk) = value.get("chunk").and_then(Value::as_str) {
                hub.broadcast_all(&json!({
                    "type": "exec_output",
                    "session_id": session_id,
                    "stream": value.get("stream").and_then(Value::as_str).unwrap_or("stdout"),
                    "chunk": chunk,
                    "backend": CONTAINER_BACKEND,
                }));
            }
            None
        }
        Some("done") => {
            let res_val = value.get("result")?;
            let mut parsed: ExecResult = serde_json::from_value(res_val.clone()).ok()?;
            parsed.backend_used = CONTAINER_BACKEND.to_owned();
            Some(parsed)
        }
        _ => None,
    }
}
