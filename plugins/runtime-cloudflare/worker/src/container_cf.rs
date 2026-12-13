use std::collections::BTreeMap;

use futures_util::StreamExt;
use js_sys::{Array, Function, Promise, Reflect};
use nacho_contracts::compute::{ComputeState, ComputeStatus};
use nacho_contracts::exec::{ExecBackendHint, ExecRequest, ExecResult, RepoHydration};
use nacho_kernel::KernelError;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use worker::{Env, Headers, Method, Request, RequestInit, Response, Stub};

use crate::compute_ops;
use crate::daemon_files;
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
    hydrated_generation: Option<String>,
    #[serde(default)]
    generation: Option<String>,
    #[serde(default)]
    workspace_id: Option<String>,
    #[serde(default)]
    detail: Option<String>,
    #[serde(default)]
    inactivity_timeout_supported: Option<bool>,
    #[serde(default)]
    inactivity_timeout_error: Option<String>,
    #[serde(default)]
    last_exit: Option<Value>,
    #[serde(default)]
    in_flight: Option<u64>,
}

pub struct SandboxStatusInfo {
    pub status: ComputeStatus,
    pub deployment: Option<&'static str>,
    pub generation: Option<String>,
    pub hydrated_generation: Option<String>,
    pub workspace_id: Option<String>,
    pub hydrated: bool,
    pub inactivity_timeout_supported: Option<bool>,
    pub inactivity_timeout_error: Option<String>,
    pub last_exit: Option<Value>,
    pub in_flight: Option<u64>,
}

pub struct DoHttpError {
    pub status: u16,
    pub code: String,
    pub message: String,
}

pub struct ExecContext<'a> {
    pub cwd: &'a str,
    pub env_vars: &'a BTreeMap<String, String>,
}

pub async fn is_available(env: &Env, session_id: &str) -> bool {
    if !has_container_binding(env) {
        return false;
    }
    status(env, session_id).await.state != ComputeState::IsolateOnly
}

pub fn has_container_binding(env: &Env) -> bool {
    let explicit_isolate = env
        .var("SANDBOX_DEPLOYMENT")
        .ok()
        .is_some_and(|val| val.to_string() == "isolate_only");
    !explicit_isolate && env.durable_object(CONTAINER_BINDING).is_ok()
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
    status_info_http(env, session_id)
        .await
        .map_err(|err| err.message)
}

async fn status_info_http(env: &Env, session_id: &str) -> Result<SandboxStatusInfo, DoHttpError> {
    let Ok(stub) = container_stub(env, session_id) else {
        return Ok(SandboxStatusInfo {
            status: isolate_only_status(session_id),
            deployment: Some("isolate_only"),
            generation: None,
            hydrated_generation: None,
            workspace_id: None,
            hydrated: false,
            inactivity_timeout_supported: None,
            inactivity_timeout_error: None,
            last_exit: None,
            in_flight: Some(0),
        });
    };
    let req = build_request(session_id, Method::Get, "/__sandbox/status", None)
        .map_err(|e| do_internal_error("status_failed", e))?;
    let mut resp = stub_fetch(&stub, req)
        .await
        .map_err(|e| do_internal_error("status_failed", e))?;
    if resp.status_code() >= 400 {
        let text = resp.text().await.unwrap_or_default();
        let (status, code, message) =
            compute_ops::parse_do_error(resp.status_code(), &text, "status_failed");
        return Err(DoHttpError {
            status,
            code,
            message,
        });
    }
    let text = resp
        .text()
        .await
        .map_err(|e| do_internal_error("status_failed", e.to_string()))?;
    Ok(parse_status_info(session_id, &text))
}

fn parse_status_info(session_id: &str, text: &str) -> SandboxStatusInfo {
    let deployment = crate::compute_ops::parse_deployment_kind(text);
    let parsed: SandboxStatusPayload = serde_json::from_str(text).unwrap_or_default();
    let state = match parsed.state.as_str() {
        "awake" => ComputeState::Awake,
        "waking" => ComputeState::Waking,
        "isolate_only" => ComputeState::IsolateOnly,
        _ => ComputeState::Sleeping,
    };
    let awake = matches!(state, ComputeState::Awake | ComputeState::Waking);
    let generation = parsed.generation.filter(|value| !value.trim().is_empty());
    let hydrated_generation = parsed
        .hydrated_generation
        .filter(|value| !value.trim().is_empty());
    let workspace_id = parsed.workspace_id.filter(|value| !value.trim().is_empty());
    let status = ComputeStatus {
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
    };
    SandboxStatusInfo {
        status,
        deployment,
        generation,
        hydrated_generation,
        workspace_id,
        hydrated: parsed.hydrated,
        inactivity_timeout_supported: parsed.inactivity_timeout_supported,
        inactivity_timeout_error: parsed
            .inactivity_timeout_error
            .filter(|value| !value.trim().is_empty()),
        last_exit: parsed.last_exit.filter(|value| !value.is_null()),
        in_flight: parsed.in_flight,
    }
}

pub async fn status(env: &Env, session_id: &str) -> ComputeStatus {
    status_info(env, session_id)
        .await
        .map(|info| info.status)
        .unwrap_or_else(|_| sleeping_status(session_id, None))
}

pub async fn needs_ensure_hydration(env: &Env, session_id: &str) -> Result<bool, DoHttpError> {
    let _ = container_stub(env, session_id).map_err(|message| DoHttpError {
        status: 503,
        code: "compute_unavailable".to_owned(),
        message,
    })?;
    let info = status_info_http(env, session_id).await?;
    Ok(compute_ops::should_hydrate_on_ensure(
        info.status.state,
        info.hydrated,
        info.generation.as_deref(),
        info.hydrated_generation.as_deref(),
    ))
}

pub async fn hydrate_for_ensure(
    env: &Env,
    session_id: &str,
    files: BTreeMap<String, String>,
    hydration: Option<RepoHydration>,
    reset_gen: u64,
) -> Result<(), DoHttpError> {
    let stub = container_stub(env, session_id).map_err(|message| DoHttpError {
        status: 503,
        code: "compute_unavailable".to_owned(),
        message,
    })?;
    let req = ExecRequest {
        session_id: session_id.to_owned(),
        code: String::new(),
        language: "bash".to_owned(),
        workspace_files: files,
        backend: ExecBackendHint::Container,
        timeout_ms: 0,
        cwd: None,
        hydration,
    };
    post_full_hydrate_http(&stub, &req, &[], reset_gen).await?;
    Ok(())
}

pub async fn fetch_health_raw(env: &Env, session_id: &str) -> Result<String, DoHttpError> {
    let stub = container_stub(env, session_id).map_err(|message| DoHttpError {
        status: 503,
        code: "compute_unavailable".to_owned(),
        message,
    })?;
    let req = build_request(session_id, Method::Get, "/health", None)
        .map_err(|e| do_internal_error("ensure_failed", e))?;
    let mut resp = stub_fetch(&stub, req)
        .await
        .map_err(|e| do_internal_error("ensure_failed", e))?;
    let text = resp.text().await.unwrap_or_default();
    if resp.status_code() >= 400 {
        let (status, code, message) =
            crate::compute_ops::parse_do_error(resp.status_code(), &text, "ensure_failed");
        return Err(DoHttpError {
            status,
            code,
            message,
        });
    }
    Ok(text)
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

fn do_internal_error(code: &str, message: String) -> DoHttpError {
    DoHttpError {
        status: 500,
        code: code.to_owned(),
        message,
    }
}

pub async fn sleep(env: &Env, session_id: &str) -> Result<ComputeStatus, DoHttpError> {
    let stub = container_stub(env, session_id).map_err(|e| do_internal_error("sleep_failed", e))?;
    let req = build_request(
        session_id,
        Method::Post,
        "/__sandbox/sleep",
        Some("{}".to_owned()),
    )
    .map_err(|e| do_internal_error("sleep_failed", e))?;
    let mut resp = stub_fetch(&stub, req)
        .await
        .map_err(|e| do_internal_error("sleep_failed", e))?;
    if resp.status_code() >= 400 {
        let text = resp.text().await.unwrap_or_default();
        let (status, code, message) =
            compute_ops::parse_do_error(resp.status_code(), &text, "sleep_failed");
        return Err(DoHttpError {
            status,
            code,
            message,
        });
    }
    Ok(status(env, session_id).await)
}

pub async fn clear(env: &Env, session_id: &str, reset_gen: u64) -> Result<(), DoHttpError> {
    let stub = container_stub(env, session_id).map_err(|e| do_internal_error("clear_failed", e))?;
    let req = build_request(
        session_id,
        Method::Post,
        "/__sandbox/clear",
        Some("{}".to_owned()),
    )
    .map_err(|e| do_internal_error("clear_failed", e))?;
    let _ = req
        .headers()
        .set("x-nacho-reset-gen", &reset_gen.to_string());
    let mut resp = stub_fetch(&stub, req)
        .await
        .map_err(|e| do_internal_error("clear_failed", e))?;
    if resp.status_code() >= 400 {
        let text = resp.text().await.unwrap_or_default();
        let (status, code, message) =
            compute_ops::parse_do_error(resp.status_code(), &text, "clear_failed");
        return Err(DoHttpError {
            status,
            code,
            message,
        });
    }
    Ok(())
}

pub async fn fetch_changes(env: &Env, session_id: &str) -> Result<Option<Value>, String> {
    let current = status(env, session_id).await;
    if current.state != ComputeState::Awake {
        return Ok(None);
    }
    fetch_changes_waking(env, session_id)
        .await
        .map(Some)
        .map_err(|err| err.to_string())
}

pub async fn fetch_changes_waking(env: &Env, session_id: &str) -> Result<Value, KernelError> {
    let stub = container_stub(env, session_id)
        .map_err(|msg| KernelError::plugin("compute_unavailable", msg))?;
    let req = build_request(session_id, Method::Get, "/changes", None)
        .map_err(|e| KernelError::plugin("changes_failed", e))?;
    let mut resp = stub_fetch(&stub, req)
        .await
        .map_err(|e| KernelError::plugin("changes_failed", e))?;
    let status = resp.status_code();
    let cap = daemon_files::response_cap_for_status(status, daemon_files::MAX_DAEMON_SNAPSHOT_BYTES);
    let text = read_bounded_response(&mut resp, cap, "/changes").await?;
    parse_container_ok_json(status, &text)
}

const WS_UPGRADE_HEADERS: [&str; 6] = [
    "upgrade",
    "connection",
    "sec-websocket-key",
    "sec-websocket-version",
    "sec-websocket-protocol",
    "sec-websocket-extensions",
];

pub struct DirectOpIdentity<'a> {
    pub session_id: &'a str,
    pub expected_generation: &'a str,
    pub expected_workspace_id: &'a str,
}

pub enum DirectOpError {
    Unavailable(String),
    Transport(String),
}

async fn post_direct_op_checked(
    env: &Env,
    path: &str,
    body: String,
    id: DirectOpIdentity<'_>,
) -> Result<Response, DirectOpError> {
    let stub = container_stub(env, id.session_id).map_err(DirectOpError::Unavailable)?;
    let url = format!("{CONTAINER_BASE_URL}{path}");
    let headers = Headers::new();
    let _ = headers.set("content-type", "application/json");
    let _ = headers.set("x-nacho-session-id", id.session_id);
    let _ = headers.set("x-nacho-expected-generation", id.expected_generation);
    let _ = headers.set("x-nacho-expected-workspace-id", id.expected_workspace_id);
    let mut init = RequestInit::new();
    init.with_method(Method::Post);
    init.with_headers(headers);
    init.with_body(Some(JsValue::from_str(&body)));
    let req = Request::new_with_init(&url, &init).map_err(|e| DirectOpError::Transport(e.to_string()))?;
    stub_fetch(&stub, req).await.map_err(DirectOpError::Transport)
}

async fn post_direct_op(
    env: &Env,
    path: &str,
    body: String,
    id: DirectOpIdentity<'_>,
) -> Result<Response, String> {
    post_direct_op_checked(env, path, body, id)
        .await
        .map_err(|err| match err {
            DirectOpError::Unavailable(msg) | DirectOpError::Transport(msg) => msg,
        })
}

pub async fn export_file(
    env: &Env,
    session_id: &str,
    body: String,
    expected_generation: &str,
    expected_workspace_id: &str,
) -> Result<Response, String> {
    post_direct_op(
        env,
        "/__sandbox/files/export",
        body,
        DirectOpIdentity {
            session_id,
            expected_generation,
            expected_workspace_id,
        },
    )
    .await
}

pub async fn export_changes(
    env: &Env,
    body: String,
    id: DirectOpIdentity<'_>,
) -> Result<Response, String> {
    post_direct_op(env, "/__sandbox/changes/export", body, id).await
}

pub async fn mark_published(
    env: &Env,
    body: String,
    id: DirectOpIdentity<'_>,
) -> Result<Response, String> {
    post_direct_op(env, "/__sandbox/changes/published", body, id).await
}

pub async fn probe_repo(
    env: &Env,
    body: String,
    id: DirectOpIdentity<'_>,
) -> Result<Response, DirectOpError> {
    post_direct_op_checked(env, "/__sandbox/hydrate/probe", body, id).await
}

pub async fn hydrate_repo(
    env: &Env,
    session_id: &str,
    incoming: &Request,
    validated: &compute_ops::ValidatedHydrateRepoHeaders,
) -> Result<Response, DirectOpError> {
    let headers = Headers::new();
    let _ = headers.set("content-type", &validated.content_type);
    let _ = headers.set("x-nacho-session-id", session_id);
    let _ = headers.set("x-nacho-expected-generation", &validated.expected_generation);
    let _ = headers.set(
        "x-nacho-expected-workspace-id",
        &validated.expected_workspace_id,
    );
    let _ = headers.set("x-nacho-repo-subpath", &validated.repo_subpath);
    let _ = headers.set("x-nacho-branch", &validated.branch);
    let _ = headers.set("x-nacho-base-commit", &validated.base_commit);
    let _ = headers.set("x-nacho-expected-tree-sha", &validated.expected_tree_sha);
    if let Some(ref name) = validated.git_user_name {
        let _ = headers.set("x-nacho-git-user-name", name);
    }
    if let Some(ref email) = validated.git_user_email {
        let _ = headers.set("x-nacho-git-user-email", email);
    }
    post_direct_stream(
        env,
        session_id,
        incoming,
        "/__sandbox/hydrate/repo",
        headers,
    )
    .await
}

pub async fn import_file(
    env: &Env,
    session_id: &str,
    incoming: &Request,
    values: Vec<(&str, String)>,
) -> Result<Response, DirectOpError> {
    let headers = Headers::new();
    for (name, value) in values {
        headers
            .set(name, &value)
            .map_err(|e| DirectOpError::Transport(e.to_string()))?;
    }
    let _ = headers.set("x-nacho-session-id", session_id);
    post_direct_stream(
        env,
        session_id,
        incoming,
        "/__sandbox/files/import",
        headers,
    )
    .await
}

async fn post_direct_stream(
    env: &Env,
    session_id: &str,
    incoming: &Request,
    path: &str,
    headers: Headers,
) -> Result<Response, DirectOpError> {
    let stub = container_stub(env, session_id).map_err(DirectOpError::Unavailable)?;
    let url = format!("{CONTAINER_BASE_URL}{path}");
    let mut init = RequestInit::new();
    init.with_method(Method::Post);
    init.with_headers(headers);
    if let Ok(body_stream) = Reflect::get(incoming.inner(), &JsValue::from_str("body"))
        && !body_stream.is_null()
        && !body_stream.is_undefined()
    {
        init.with_body(Some(body_stream));
    }
    let req = Request::new_with_init(&url, &init).map_err(|e| DirectOpError::Transport(e.to_string()))?;
    stub_fetch(&stub, req).await.map_err(DirectOpError::Transport)
}

pub async fn proxy_exec_ws(
    env: &Env,
    session_id: &str,
    incoming: &Request,
    expected_generation: &str,
) -> Result<Response, String> {
    let stub = container_stub(env, session_id)?;
    let url = format!("{CONTAINER_BASE_URL}/exec/ws");
    let headers = Headers::new();
    let _ = headers.set("x-nacho-session-id", session_id);
    let _ = headers.set("x-nacho-expected-generation", expected_generation);
    for name in WS_UPGRADE_HEADERS {
        if let Ok(Some(value)) = incoming.headers().get(name) {
            let _ = headers.set(name, &value);
        }
    }
    let mut init = RequestInit::new();
    init.with_method(Method::Get);
    init.with_headers(headers);
    let req = Request::new_with_init(&url, &init).map_err(|e| e.to_string())?;
    stub_fetch(&stub, req).await
}

async fn read_bounded_response(
    resp: &mut Response,
    max_bytes: usize,
    label: &str,
) -> Result<String, KernelError> {
    let content_len = resp.headers().get("content-length").ok().flatten();
    daemon_files::check_content_length(content_len.as_deref(), max_bytes, label)?;
    let stream = resp.stream().map_err(|err| {
        KernelError::plugin("container_response_failed", format!("{label}: {err}"))
    })?;
    daemon_files::read_bounded_stream(stream, max_bytes, label).await
}

pub async fn post_container_json(
    env: &Env,
    session_id: &str,
    path: &str,
    body: &Value,
    max_ok_bytes: usize,
) -> Result<(u16, String), KernelError> {
    let stub = container_stub(env, session_id)
        .map_err(|msg| KernelError::plugin("compute_unavailable", msg))?;
    let payload =
        serde_json::to_string(body).map_err(|e| KernelError::Serialization(e.to_string()))?;
    let req = build_request(session_id, Method::Post, path, Some(payload))
        .map_err(|e| KernelError::plugin("container_request_failed", e))?;
    let mut resp = stub_fetch(&stub, req)
        .await
        .map_err(|e| KernelError::plugin("container_request_failed", e))?;
    let status = resp.status_code();
    let cap = daemon_files::response_cap_for_status(status, max_ok_bytes);
    let text = read_bounded_response(&mut resp, cap, path).await?;
    Ok((status, text))
}

pub fn parse_container_ok_json(status: u16, text: &str) -> Result<Value, KernelError> {
    if status >= 400 {
        let (_, code, message) =
            compute_ops::parse_do_error(status, text, "container_request_failed");
        return Err(KernelError::plugin(code, message));
    }
    serde_json::from_str(text).map_err(|e| KernelError::Serialization(e.to_string()))
}

async fn post_full_hydrate_http(
    stub: &Stub,
    req: &ExecRequest,
    deleted_files: &[String],
    reset_gen: u64,
) -> Result<(), DoHttpError> {
    let mut merged = req.workspace_files.clone();
    if let Some(h) = req.hydration.as_ref() {
        for (k, v) in &h.untracked_files {
            merged.entry(k.clone()).or_insert_with(|| v.clone());
        }
    }
    let body = HydrateBody {
        session_id: &req.session_id,
        remote_url: req.hydration.as_ref().and_then(|h| h.remote_url.as_deref()),
        branch: req.hydration.as_ref().and_then(|h| h.branch.as_deref()),
        commit: req.hydration.as_ref().and_then(|h| h.commit.as_deref()),
        bundle_base64: req.hydration.as_ref().and_then(|h| h.bundle_base64.as_deref()),
        patch: req.hydration.as_ref().and_then(|h| h.patch.as_deref()),
        files: &merged,
        deleted_files,
    };
    let payload =
        serde_json::to_string(&body).map_err(|e| do_internal_error("hydrate_failed", e.to_string()))?;
    let http_req = build_request(&req.session_id, Method::Post, "/hydrate", Some(payload))
        .map_err(|e| do_internal_error("hydrate_failed", e))?;
    let _ = http_req
        .headers()
        .set("x-nacho-reset-gen", &reset_gen.to_string());
    let mut resp = stub_fetch(stub, http_req)
        .await
        .map_err(|e| do_internal_error("hydrate_failed", e))?;
    if resp.status_code() >= 400 {
        let text = resp.text().await.unwrap_or_default();
        let (status, code, message) =
            compute_ops::parse_do_error(resp.status_code(), &text, "hydrate_failed");
        return Err(DoHttpError {
            status,
            code,
            message,
        });
    }
    Ok(())
}

pub async fn exec_streaming(
    env: &Env,
    hub: &StreamHub,
    req: &ExecRequest,
    ctx: &ExecContext<'_>,
) -> Result<ExecResult, String> {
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
