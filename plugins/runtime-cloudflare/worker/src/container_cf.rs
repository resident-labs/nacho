use std::collections::BTreeMap;

use futures_util::StreamExt;
use js_sys::{Array, Function, Promise, Reflect};
use nacho_contracts::compute::{ComputeState, ComputeStatus};
use nacho_contracts::exec::ExecResult;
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
    detail: Option<String>,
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

pub async fn status(env: &Env, session_id: &str) -> ComputeStatus {
    let Ok(stub) = container_stub(env, session_id) else {
        return isolate_only_status(session_id);
    };
    let Ok(req) = build_request(session_id, Method::Get, "/__sandbox/status", None) else {
        return sleeping_status(session_id, None);
    };
    let Ok(mut resp) = stub_fetch(&stub, req).await else {
        return sleeping_status(session_id, None);
    };
    let Ok(text) = resp.text().await else {
        return sleeping_status(session_id, None);
    };
    let parsed: SandboxStatusPayload = serde_json::from_str(&text).unwrap_or_default();
    let state = match parsed.state.as_str() {
        "awake" => ComputeState::Awake,
        "waking" => ComputeState::Waking,
        "isolate_only" => ComputeState::IsolateOnly,
        _ => ComputeState::Sleeping,
    };
    let awake = matches!(state, ComputeState::Awake | ComputeState::Waking);
    ComputeStatus {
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
        can_sleep: awake,
        can_pull_changes: true,
    }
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
    let _ = stub_fetch(&stub, req).await?;
    Ok(status(env, session_id).await)
}

pub async fn fetch_changes(env: &Env, session_id: &str) -> Result<Option<Value>, String> {
    let current = status(env, session_id).await;
    if current.state != ComputeState::Awake {
        return Ok(None);
    }
    let stub = container_stub(env, session_id)?;
    let req = build_request(session_id, Method::Get, "/changes", None)?;
    let mut resp = stub_fetch(&stub, req).await?;
    let text = resp.text().await.map_err(|e| e.to_string())?;
    let val: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    Ok(Some(val))
}

pub async fn ensure_ready(env: &Env, session_id: &str) -> Result<ComputeStatus, String> {
    let stub = container_stub(env, session_id)?;
    let req = build_request(session_id, Method::Get, "/health", None)?;
    let mut resp = stub_fetch(&stub, req).await?;
    if resp.status_code() >= 400 {
        let text = resp.text().await.unwrap_or_default();
        return Err(format!("container health failed ({}): {text}", resp.status_code()));
    }
    Ok(status(env, session_id).await)
}

pub async fn reset(env: &Env, session_id: &str) -> Result<(), String> {
    if !has_container_binding(env) {
        return Ok(());
    }
    let current = status(env, session_id).await;
    if current.state == ComputeState::Awake {
        let stub = container_stub(env, session_id)?;
        let req = build_request(session_id, Method::Post, "/reset", Some("{}".to_owned()))?;
        let _ = stub_fetch(&stub, req).await?;
    }
    let _ = sleep(env, session_id).await?;
    Ok(())
}

pub async fn import_workspace(
    env: &Env,
    session_id: &str,
    files: &BTreeMap<String, String>,
    deleted_files: &[String],
) -> Result<(), String> {
    let current = status(env, session_id).await;
    let already_hydrated = current.state == ComputeState::Awake
        && current
            .detail
            .as_deref()
            .is_some_and(|d| d.contains("hydrated") || d.contains("Hydrated"));
    if already_hydrated {
        return sync_files(env, session_id, files, deleted_files).await;
    }
    let stub = container_stub(env, session_id)?;
    let body = HydrateBody {
        session_id,
        remote_url: None,
        branch: None,
        commit: None,
        bundle_base64: None,
        patch: None,
        files,
        deleted_files,
    };
    let payload = serde_json::to_string(&body).map_err(|e| e.to_string())?;
    let http_req = build_request(session_id, Method::Post, "/hydrate", Some(payload))?;
    let mut resp = stub_fetch(&stub, http_req).await?;
    if resp.status_code() >= 400 {
        let text = resp.text().await.unwrap_or_default();
        return Err(format!("container hydrate failed ({}): {text}", resp.status_code()));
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
