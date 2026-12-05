use std::collections::BTreeMap;

use futures_util::StreamExt;
use js_sys::{Array, Function, Promise, Reflect};
use nacho_contracts::exec::{ExecRequest, ExecResult};
use nacho_contracts::runtime::{ComputeState, ComputeStatus};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use worker::{Env, Headers, Method, Request, RequestInit, Response, Stub};

use crate::stream_cf::StreamHub;
pub use crate::vfs_sync::{
    SYNC_CHUNK_MAX_BYTES, SYNC_CHUNK_MAX_FILES, chunk_workspace_files, content_hash,
    dirty_workspace_delta,
};

pub const CONTAINER_BINDING: &str = "SANDBOX_CONTAINER";
pub const CONTAINER_BACKEND: &str = "cf-container";

const CONTAINER_BASE_URL: &str = "https://sandbox.internal";

#[derive(Serialize)]
struct HydrateBody<'a> {
    session_id: &'a str,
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

pub struct ExecContext<'a> {
    pub cwd: &'a str,
    pub env_vars: &'a BTreeMap<String, String>,
    pub pending_deletes: &'a [String],
    pub synced_hashes: &'a BTreeMap<String, u64>,
}

pub async fn is_available(env: &Env, session_id: &str) -> bool {
    if !has_container_binding(env) {
        return false;
    }
    status(env, session_id).await.state != ComputeState::IsolateOnly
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
        runtime_id: "cloudflare".to_owned(),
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
        runtime_id: "cloudflare".to_owned(),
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
        runtime_id: "cloudflare".to_owned(),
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

const WS_UPGRADE_HEADERS: [&str; 6] = [
    "upgrade",
    "connection",
    "sec-websocket-key",
    "sec-websocket-version",
    "sec-websocket-protocol",
    "sec-websocket-extensions",
];

pub async fn hydrate_direct(
    env: &Env,
    session_id: &str,
    payload: &Value,
) -> Result<Option<Response>, String> {
    if !has_container_binding(env) {
        return Ok(None);
    }
    let stub = container_stub(env, session_id)?;
    let mut sanitized = payload.clone();
    if let Some(obj) = sanitized.as_object_mut() {
        obj.remove("remote_url");
    }
    let body = serde_json::to_string(&sanitized).map_err(|e| e.to_string())?;
    let req = build_request(session_id, Method::Post, "/hydrate", Some(body))?;
    let resp = stub_fetch(&stub, req).await?;
    Ok(Some(resp))
}

pub async fn hydrate_fetch_if_awake(
    env: &Env,
    session_id: &str,
    payload: &Value,
) -> Result<Option<Response>, String> {
    if !has_container_binding(env) {
        return Ok(None);
    }
    let stub = container_stub(env, session_id)?;
    let mut sanitized = payload.clone();
    if let Some(obj) = sanitized.as_object_mut() {
        obj.remove("remote_url");
    }
    let body = serde_json::to_string(&sanitized).map_err(|e| e.to_string())?;
    let req = build_request(session_id, Method::Post, "/__sandbox/fetch", Some(body))?;
    let resp = stub_fetch(&stub, req).await?;
    Ok(Some(resp))
}

pub async fn reset(env: &Env, session_id: &str) -> Result<Option<Response>, String> {
    if !has_container_binding(env) {
        return Ok(None);
    }
    let stub = container_stub(env, session_id)?;
    let req = build_request(session_id, Method::Post, "/reset", Some("{}".to_owned()))?;
    let resp = stub_fetch(&stub, req).await?;
    Ok(Some(resp))
}

pub async fn export_file(
    env: &Env,
    session_id: &str,
    body: String,
    expected_generation: Option<&str>,
) -> Result<Response, String> {
    let stub = container_stub(env, session_id)?;
    let url = format!("{CONTAINER_BASE_URL}/__sandbox/files/export");
    let headers = Headers::new();
    let _ = headers.set("content-type", "application/json");
    let _ = headers.set("x-nacho-session-id", session_id);
    if let Some(gen_id) = expected_generation.filter(|value| !value.trim().is_empty()) {
        let _ = headers.set("x-nacho-expected-generation", gen_id);
    }
    let mut init = RequestInit::new();
    init.with_method(Method::Post);
    init.with_headers(headers);
    init.with_body(Some(JsValue::from_str(&body)));
    let req = Request::new_with_init(&url, &init).map_err(|e| e.to_string())?;
    stub_fetch(&stub, req).await
}

pub async fn proxy_exec_ws(
    env: &Env,
    session_id: &str,
    incoming: &Request,
) -> Result<Response, String> {
    let stub = container_stub(env, session_id)?;
    let url = format!("{CONTAINER_BASE_URL}/exec/ws");
    let headers = Headers::new();
    let _ = headers.set("x-nacho-session-id", session_id);
    for name in WS_UPGRADE_HEADERS {
        if let Ok(Some(value)) = incoming.headers().get(name) {
            let _ = headers.set(name, &value);
        }
    }
    if let Ok(Some(expected)) = incoming.headers().get("x-nacho-expected-generation")
        && !expected.trim().is_empty()
    {
        let _ = headers.set("x-nacho-expected-generation", &expected);
    }
    let mut init = RequestInit::new();
    init.with_method(Method::Get);
    init.with_headers(headers);
    let req = Request::new_with_init(&url, &init).map_err(|e| e.to_string())?;
    stub_fetch(&stub, req).await
}

pub async fn sync_if_awake(
    env: &Env,
    session_id: &str,
    delta: &BTreeMap<String, String>,
    deleted_files: &[String],
) -> Result<bool, String> {
    let current = status(env, session_id).await;
    if current.state != ComputeState::Awake {
        return Ok(false);
    }
    if delta.is_empty() && deleted_files.is_empty() {
        return Ok(true);
    }
    let stub = container_stub(env, session_id)?;
    post_sync(&stub, session_id, delta, deleted_files).await?;
    Ok(true)
}

async fn post_sync_chunk(
    stub: &Stub,
    session_id: &str,
    files: &BTreeMap<String, String>,
    deleted_files: &[String],
) -> Result<(), String> {
    let sync = SyncBody {
        files,
        deleted_files,
    };
    let payload = serde_json::to_string(&sync).map_err(|e| e.to_string())?;
    let http_req = build_request(session_id, Method::Post, "/sync", Some(payload))?;
    let mut resp = stub_fetch(stub, http_req).await?;
    if resp.status_code() >= 400 {
        let text = resp.text().await.unwrap_or_default();
        return Err(format!("container sync failed ({}): {text}", resp.status_code()));
    }
    Ok(())
}

async fn post_sync(
    stub: &Stub,
    session_id: &str,
    delta: &BTreeMap<String, String>,
    deleted_files: &[String],
) -> Result<(), String> {
    let chunks = chunk_workspace_files(delta, SYNC_CHUNK_MAX_FILES, SYNC_CHUNK_MAX_BYTES);
    if chunks.is_empty() {
        if deleted_files.is_empty() {
            return Ok(());
        }
        return post_sync_chunk(stub, session_id, &BTreeMap::new(), deleted_files).await;
    }
    for (idx, chunk) in chunks.iter().enumerate() {
        let deletes = if idx == 0 { deleted_files } else { &[] };
        post_sync_chunk(stub, session_id, chunk, deletes).await?;
    }
    Ok(())
}

async fn ensure_hydrated(
    env: &Env,
    req: &ExecRequest,
    ctx: &ExecContext<'_>,
) -> Result<(), String> {
    let stub = container_stub(env, &req.session_id)?;
    let current = status(env, &req.session_id).await;
    let already_hydrated = current.state == ComputeState::Awake
        && current
            .detail
            .as_deref()
            .is_some_and(|d| d.contains("hydrated") || d.contains("Hydrated"));
    if !already_hydrated {
        return post_full_hydrate(&stub, req, ctx.pending_deletes).await;
    }
    let delta = dirty_workspace_delta(&req.workspace_files, ctx.synced_hashes);
    if delta.is_empty() && ctx.pending_deletes.is_empty() {
        return Ok(());
    }
    post_sync(&stub, &req.session_id, &delta, ctx.pending_deletes).await
}

async fn post_hydrate_body(
    stub: &Stub,
    session_id: &str,
    body: &HydrateBody<'_>,
) -> Result<Response, String> {
    let payload = serde_json::to_string(body).map_err(|e| e.to_string())?;
    let http_req = build_request(session_id, Method::Post, "/hydrate", Some(payload))?;
    stub_fetch(stub, http_req).await
}

async fn post_full_hydrate(
    stub: &Stub,
    req: &ExecRequest,
    deleted_files: &[String],
) -> Result<(), String> {
    let mut merged = req.workspace_files.clone();
    if let Some(h) = req.hydration.as_ref() {
        for (k, v) in &h.untracked_files {
            merged.entry(k.clone()).or_insert_with(|| v.clone());
        }
    }
    let empty_files = BTreeMap::new();
    let body = HydrateBody {
        session_id: &req.session_id,
        branch: req.hydration.as_ref().and_then(|h| h.branch.as_deref()),
        commit: req.hydration.as_ref().and_then(|h| h.commit.as_deref()),
        bundle_base64: req.hydration.as_ref().and_then(|h| h.bundle_base64.as_deref()),
        patch: req.hydration.as_ref().and_then(|h| h.patch.as_deref()),
        files: &empty_files,
        deleted_files,
    };
    let mut resp = post_hydrate_body(stub, &req.session_id, &body).await?;
    if resp.status_code() == 422 && !merged.is_empty() {
        let fallback = HydrateBody {
            session_id: &req.session_id,
            branch: body.branch,
            commit: None,
            bundle_base64: None,
            patch: None,
            files: &empty_files,
            deleted_files,
        };
        resp = post_hydrate_body(stub, &req.session_id, &fallback).await?;
    }
    if resp.status_code() >= 400 {
        let text = resp.text().await.unwrap_or_default();
        return Err(format!("container hydrate failed ({}): {text}", resp.status_code()));
    }
    if !merged.is_empty() {
        post_sync(stub, &req.session_id, &merged, &[]).await?;
    }
    Ok(())
}

pub async fn exec_streaming(
    env: &Env,
    hub: &StreamHub,
    req: &ExecRequest,
    ctx: &ExecContext<'_>,
) -> Result<ExecResult, String> {
    ensure_hydrated(env, req, ctx).await?;
    let stub = container_stub(env, &req.session_id)?;
    let body = ContainerExecBody {
        session_id: &req.session_id,
        command: &req.code,
        cwd: ctx.cwd,
        timeout_ms: req.timeout_ms,
        env: ctx.env_vars,
    };
    let payload = serde_json::to_string(&body).map_err(|e| e.to_string())?;
    let http_req = build_request(&req.session_id, Method::Post, "/exec/stream", Some(payload))?;
    let mut resp = stub_fetch(&stub, http_req).await?;
    if resp.status_code() >= 400 {
        let text = resp.text().await.unwrap_or_default();
        return Err(format!("container exec failed ({}): {text}", resp.status_code()));
    }
    stream_sse_response(&req.session_id, &mut resp, hub).await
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
