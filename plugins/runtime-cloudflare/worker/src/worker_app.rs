use std::cell::RefCell;
use std::sync::Arc;

use crate::{
    compute_cf, container_cf, exec_cf, http_cf, kernel_control_cf, storage_do, stream_cf,
    workspace_router,
};

use llm::LlmNativePlugin;
use nacho_accounts::AccountsNativePlugin;
use nacho_commands::CommandsNativePlugin;
use nacho_compute_registry::ComputeRegistryNativePlugin;
use nacho_contracts::agent::{ResumeReq, RunTurnReq};
use nacho_contracts::compute::{ComputePoolPolicy, ComputeSessionReq};
use nacho_contracts::exec::RepoHydration;
use nacho_contracts::services;
use nacho_contracts::session::GetEventsReq;
use nacho_contracts::storage::{KvGetReq, KvGetRes};
use nacho_contracts::workspace::SnapshotReq;
use nacho_durable_loop::DurableLoopNativePlugin;
use nacho_github::GithubNativePlugin;
use nacho_kernel::{Kernel, KernelError, Payload, PluginInstance};
use nacho_orchestration::OrchestrationNativePlugin;
use nacho_projects::ProjectsNativePlugin;
use nacho_provider_alibaba_token_plan::ProviderAlibabaTokenPlanNativePlugin;
use nacho_provider_anthropic::ProviderAnthropicNativePlugin;
use nacho_provider_deepseek::ProviderDeepseekNativePlugin;
use nacho_provider_gemini::ProviderGeminiNativePlugin;
use nacho_provider_openai::ProviderOpenaiNativePlugin;
use nacho_provider_opencode_go::ProviderOpencodeGoNativePlugin;
use nacho_provider_openrouter::ProviderOpenrouterNativePlugin;
use nacho_providers::ProvidersNativePlugin;
use nacho_catalog_models_dev::CatalogModelsDevNativePlugin;
use nacho_swarm::SwarmNativePlugin;
use nacho_tools_core::ToolsCoreNativePlugin;
use nacho_ui_conversation::ConversationNativePlugin;
use nacho_ui_registry::UiRegistryNativePlugin;
use nacho_ui_shell::ShellNativePlugin;
use nacho_ui_sidebar::SidebarNativePlugin;
use nacho_ui_theme_obsidian::ThemeObsidianNativePlugin;
use nacho_ui_workbench::WorkbenchNativePlugin;
use session_log::SessionLogNativePlugin;
use futures_util::StreamExt;
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Value};
use worker::{
    durable_object, event, Context as WorkerContext, DurableObject, Env, Request, Response, State,
};

pub use compute_cf::ComputeCfPlugin;
pub use exec_cf::CfSandboxBackend;
pub use http_cf::CfHttpPlugin;
pub use storage_do::DoSqliteStoragePlugin;
use stream_cf::{CfStreamBridgePlugin, StreamHub, sse_frame};

const SESSION_BINDING: &str = "NACHO_SESSION";
const API_TOKEN_SECRET: &str = "NACHO_API_TOKEN";
const NOT_FOUND: &str = "not_found";
const UI_OBJECT: &str = "ui";

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0_u8;
    for (a, b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

fn check_auth(req: &Request, env: &Env) -> Option<worker::Result<Response>> {
    let expected = env
        .secret(API_TOKEN_SECRET)
        .ok()
        .map(|secret| secret.to_string())
        .filter(|token| !token.trim().is_empty());
    let Some(expected) = expected else {
        return Some(
            Response::from_json(&json!({ "error": "auth_unconfigured" }))
                .map(|response| response.with_status(503)),
        );
    };
    let provided = req
        .headers()
        .get("authorization")
        .ok()
        .flatten()
        .and_then(|header| header.strip_prefix("Bearer ").map(str::to_owned));
    match provided {
        Some(token) if constant_time_eq(token.as_bytes(), expected.as_bytes()) => None,
        _ => Some(
            Response::from_json(&json!({ "error": "unauthorized" }))
                .map(|response| response.with_status(401)),
        ),
    }
}

fn worker_failure(error: worker::Error) -> KernelError {
    KernelError::plugin("worker", error.to_string())
}

fn json_failure(error: serde_json::Error) -> KernelError {
    KernelError::Serialization(error.to_string())
}

fn json_response<T: Serialize>(value: &T, status: u16) -> Result<Response, KernelError> {
    Response::from_json(value)
        .map(|response| response.with_status(status))
        .map_err(worker_failure)
}

fn error_response(error: &KernelError) -> worker::Result<Response> {
    let (status, body) = match error {
        KernelError::ServiceNotFound(_) | KernelError::PluginNotFound(_) => (
            404,
            json!({ "code": "not_found", "error": error.to_string() }),
        ),
        KernelError::Plugin { code, message } => {
            let status = crate::compute_ops::plugin_error_status(code);
            (status, json!({ "code": code, "error": message }))
        }
        _ => (
            500,
            json!({ "code": "internal", "error": error.to_string() }),
        ),
    };
    Response::from_json(&body).map(|response| response.with_status(status))
}

fn payload_response(payload: Payload) -> Result<Response, KernelError> {
    let mut response = Response::from_bytes(payload.body).map_err(worker_failure)?;
    response
        .headers_mut()
        .set("content-type", &payload.content_type)
        .map_err(worker_failure)?;
    Ok(response)
}

fn not_found_response() -> worker::Result<Response> {
    Response::from_json(&json!({ "error": NOT_FOUND })).map(|response| response.with_status(404))
}

fn split_session_path(path: &str) -> Option<(&str, &str)> {
    let rest = path.strip_prefix("/sessions/")?;
    let (session, tail) = rest.split_once('/').unwrap_or((rest, ""));
    if session.is_empty() {
        return None;
    }
    Some((session, tail))
}

fn split_service_path(path: &str) -> Option<(&str, &str)> {
    let rest = path.strip_prefix("service/")?;
    let (service, method) = rest.split_once('/')?;
    if service.is_empty() || method.is_empty() || method.contains('/') {
        return None;
    }
    Some((service, method))
}

fn split_compute_path(path: &str) -> Option<(&str, &str)> {
    let rest = path.strip_prefix("/compute/sessions/")?;
    let (session, tail) = rest.split_once('/')?;
    if session.is_empty() || tail.is_empty() {
        return None;
    }
    Some((session, tail))
}

fn is_ui_path(path: &str) -> bool {
    matches!(path, "/ui" | "/ui/action")
}

fn object_name(path: &str) -> Option<&str> {
    if is_ui_path(path) {
        return Some(UI_OBJECT);
    }
    if let Some((session_id, _)) = split_compute_path(path) {
        return Some(session_id);
    }
    split_session_path(path).map(|(session_id, _)| session_id)
}

fn query_u64(url: &worker::Url, key: &str) -> u64 {
    url.query_pairs()
        .find(|(name, _)| name.as_ref() == key)
        .and_then(|(_, value)| value.parse().ok())
        .unwrap_or_default()
}

fn query_usize(url: &worker::Url, key: &str) -> Option<usize> {
    url.query_pairs()
        .find(|(name, _)| name.as_ref() == key)
        .and_then(|(_, value)| value.parse().ok())
}

fn map_direct_op_response(
    result: Result<Response, container_cf::DirectOpError>,
) -> Result<Response, KernelError> {
    match result {
        Ok(resp) => Ok(resp),
        Err(container_cf::DirectOpError::Unavailable(_)) => json_response(
            &json!({
                "error": "sandbox_unavailable",
                "message": "Sandbox container binding is unavailable"
            }),
            409,
        ),
        Err(container_cf::DirectOpError::Transport(message)) => json_response(
            &json!({
                "error": "container_transport_error",
                "message": message
            }),
            502,
        ),
    }
}

async fn read_capped_request_text(
    req: &mut Request,
    max_bytes: usize,
) -> Result<String, (u16, Value)> {
    if let Ok(Some(len_raw)) = req.headers().get("content-length")
        && let Ok(len) = len_raw.trim().parse::<usize>()
        && len > max_bytes
    {
        return Err((
            413,
            json!({
                "error": "payload_too_large",
                "message": "request body exceeds maximum allowed size"
            }),
        ));
    }
    let Ok(mut stream) = req.stream() else {
        let text = req.text().await.map_err(|err| {
            (
                400,
                json!({ "error": "invalid_input", "message": err.to_string() }),
            )
        })?;
        if text.len() > max_bytes {
            return Err((
                413,
                json!({
                    "error": "payload_too_large",
                    "message": "request body exceeds maximum allowed size"
                }),
            ));
        }
        return Ok(text);
    };
    let mut out = Vec::new();
    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res.map_err(|err| {
            (
                400,
                json!({ "error": "invalid_input", "message": err.to_string() }),
            )
        })?;
        if out.len().saturating_add(chunk.len()) > max_bytes {
            return Err((
                413,
                json!({
                    "error": "payload_too_large",
                    "message": "request body exceeds maximum allowed size"
                }),
            ));
        }
        out.extend_from_slice(&chunk);
    }
    String::from_utf8(out).map_err(|_| {
        (
            400,
            json!({ "error": "invalid_input", "message": "request body must be valid UTF-8" }),
        )
    })
}

async fn body_payload(req: &mut Request) -> Result<Payload, KernelError> {
    let text = req.text().await.map_err(worker_failure)?;
    let value = if text.trim().is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&text).map_err(json_failure)?
    };
    Payload::json(&value)
}

async fn read_json<T: DeserializeOwned>(req: &mut Request) -> Result<T, KernelError> {
    let text = req.text().await.map_err(worker_failure)?;
    serde_json::from_str(&text).map_err(json_failure)
}

async fn compute_payload(session_id: &str, req: &mut Request) -> Result<Payload, KernelError> {
    let text = req.text().await.map_err(worker_failure)?;
    let mut value = if text.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str::<Value>(&text).map_err(json_failure)?
    };
    if let Some(map) = value.as_object_mut() {
        map.insert("session_id".to_owned(), Value::String(session_id.to_owned()));
        if let Some(nested) = map.get_mut("request").and_then(Value::as_object_mut) {
            nested.insert("session_id".to_owned(), Value::String(session_id.to_owned()));
        }
    }
    Payload::json(&value)
}

#[event(fetch)]
async fn fetch(req: Request, env: Env, _ctx: WorkerContext) -> worker::Result<Response> {
    if let Some(denied) = check_auth(&req, &env) {
        return denied;
    }
    let path = req.path();
    if let Some((_, "capacity")) = split_compute_path(&path) {
        return Response::from_json(&compute_cf::capacity_res());
    }
    let Some(name) = object_name(&path) else {
        return not_found_response();
    };
    let namespace = env.durable_object(SESSION_BINDING)?;
    let stub = namespace.id_from_name(name)?.get_stub()?;
    stub.fetch_with_request(req).await
}

async fn ensure_default_pool_policy(kernel: &Kernel) {
    let check = KvGetReq {
        namespace: "compute_pool".to_owned(),
        key: "policy".to_owned(),
    };
    let existing = match Payload::json(&check) {
        Ok(payload) => kernel
            .call_service(services::STORAGE, "kv_get", payload)
            .await
            .ok()
            .and_then(|out| out.parse_json::<KvGetRes>().ok())
            .and_then(|res| res.value),
        Err(_) => None,
    };
    if existing.is_some() {
        return;
    }
    let policy = ComputePoolPolicy {
        isolate_first: true,
        tiers: Vec::new(),
    };
    if let Ok(payload) = Payload::json(&policy) {
        let _ = kernel
            .call_service(services::COMPUTE, "configure_pool", payload)
            .await;
    }
}

#[durable_object]
pub struct NachoSessionDo {
    kernel: RefCell<Option<Kernel>>,
    compute_kernel: RefCell<Option<Kernel>>,
    sandbox: Arc<CfSandboxBackend>,
    hub: StreamHub,
    state: State,
    env: Env,
}

impl NachoSessionDo {
    async fn boot_compute_kernel(&self) -> Result<Kernel, KernelError> {
        let kernel = Kernel::new();
        let storage = DoSqliteStoragePlugin::new(self.state.storage().sql(), self.hub.clone());
        let plugins: Vec<Arc<dyn PluginInstance>> = vec![
            Arc::new(storage),
            Arc::new(CfHttpPlugin::default()),
            Arc::new(workspace_router::CfSandboxPlugin::new(Arc::clone(
                &self.sandbox,
            ))),
            Arc::new(ComputeRegistryNativePlugin::new()),
            Arc::new(ComputeCfPlugin::new(self.env.clone())),
        ];
        for plugin in plugins {
            kernel.register_plugin(plugin, Payload::empty()).await?;
        }
        Ok(kernel)
    }

    async fn compute_kernel(&self) -> Result<Kernel, KernelError> {
        if let Some(kernel) = self.kernel.borrow().clone() {
            return Ok(kernel);
        }
        if let Some(kernel) = self.compute_kernel.borrow().clone() {
            return Ok(kernel);
        }
        let kernel = self.boot_compute_kernel().await?;
        *self.compute_kernel.borrow_mut() = Some(kernel.clone());
        Ok(kernel)
    }

    async fn boot_kernel(&self) -> Result<Kernel, KernelError> {
        let kernel = Kernel::new();
        let storage = DoSqliteStoragePlugin::new(self.state.storage().sql(), self.hub.clone());
        let bridge = CfStreamBridgePlugin::new(kernel.clone(), self.hub.clone());
        let plugins: Vec<Arc<dyn PluginInstance>> = vec![
            Arc::new(storage),
            Arc::new(CfHttpPlugin::default()),
            Arc::new(workspace_router::CfSandboxPlugin::new(Arc::clone(
                &self.sandbox,
            ))),
            Arc::new(ComputeRegistryNativePlugin::new()),
            Arc::new(ComputeCfPlugin::new(self.env.clone())),
            Arc::new(bridge),
            Arc::new(kernel_control_cf::CfKernelControlPlugin::new(kernel.clone())),
            Arc::new(SessionLogNativePlugin::new()),
            Arc::new(LlmNativePlugin::new()),
            Arc::new(ProjectsNativePlugin::new()),
            Arc::new(ToolsCoreNativePlugin::new()),
            Arc::new(CommandsNativePlugin::new()),
            Arc::new(DurableLoopNativePlugin::new()),
            Arc::new(OrchestrationNativePlugin::new()),
            Arc::new(SwarmNativePlugin::new()),
            Arc::new(UiRegistryNativePlugin::new()),
            Arc::new(AccountsNativePlugin::new()),
            Arc::new(GithubNativePlugin::new()),
            Arc::new(ProvidersNativePlugin::new()),
            Arc::new(CatalogModelsDevNativePlugin::new()),
            Arc::new(ProviderAnthropicNativePlugin::new()),
            Arc::new(ProviderDeepseekNativePlugin::new()),
            Arc::new(ProviderOpenaiNativePlugin::new()),
            Arc::new(ProviderOpenrouterNativePlugin::new()),
            Arc::new(ProviderGeminiNativePlugin::new()),
            Arc::new(ProviderAlibabaTokenPlanNativePlugin::new()),
            Arc::new(ProviderOpencodeGoNativePlugin::new()),
            Arc::new(ThemeObsidianNativePlugin::new()),
            Arc::new(ShellNativePlugin::new()),
            Arc::new(SidebarNativePlugin::new()),
            Arc::new(ConversationNativePlugin::new()),
            Arc::new(WorkbenchNativePlugin::new()),
        ];
        for plugin in plugins {
            kernel.register_plugin(plugin, Payload::empty()).await?;
        }
        ensure_default_pool_policy(&kernel).await;
        kernel_control_cf::apply_persisted_disabled(&kernel).await;
        tracing::debug!("cloud kernel booted");
        Ok(kernel)
    }

    async fn kernel(&self) -> Result<Kernel, KernelError> {
        if let Some(kernel) = self.kernel.borrow().clone() {
            return Ok(kernel);
        }
        let kernel = self.boot_kernel().await?;
        *self.kernel.borrow_mut() = Some(kernel.clone());
        Ok(kernel)
    }

    fn status(&self, kernel: &Kernel) -> Result<Response, KernelError> {
        json_response(&kernel.status(), 200)
    }

    async fn call_service(
        &self,
        kernel: &Kernel,
        path: &str,
        req: &mut Request,
    ) -> Result<Response, KernelError> {
        let Some((service, method)) = split_service_path(path) else {
            return json_response(&json!({ "error": "invalid_service_path" }), 400);
        };
        let input = body_payload(req).await?;
        payload_response(kernel.call_service(service, method, input).await?)
    }

    async fn run_turn(
        &self,
        kernel: &Kernel,
        session_id: &str,
        req: &mut Request,
    ) -> Result<Response, KernelError> {
        let mut turn: RunTurnReq = read_json(req).await?;
        turn.session_id = session_id.to_owned();
        let output = kernel
            .call_service(services::LOOP, "run_turn", Payload::json(&turn)?)
            .await?;
        payload_response(output)
    }

    async fn stream_loop_call(
        &self,
        kernel: &Kernel,
        session_id: &str,
        method: &'static str,
        payload: Result<Payload, KernelError>,
    ) -> Result<Response, KernelError> {
        let (sink_id, tx, rx) = self.hub.open(session_id);
        let kernel = kernel.clone();
        let hub = self.hub.clone();
        wasm_bindgen_futures::spawn_local(async move {
            let frame = match payload {
                Ok(input) => match kernel.call_service(services::LOOP, method, input).await {
                    Ok(out) => match out.parse_json::<Value>() {
                        Ok(val) => json!({ "type": "done", "turn": val }),
                        Err(err) => json!({ "type": "error", "message": err.to_string() }),
                    },
                    Err(err) => json!({ "type": "error", "message": err.to_string() }),
                },
                Err(err) => json!({ "type": "error", "message": err.to_string() }),
            };
            let _ = tx.unbounded_send(Ok(sse_frame(&frame)));
            hub.close(sink_id);
            drop(tx);
        });
        let mut response = Response::from_stream(rx).map_err(worker_failure)?;
        response
            .headers_mut()
            .set("content-type", "text/event-stream; charset=utf-8")
            .map_err(worker_failure)?;
        response
            .headers_mut()
            .set("cache-control", "no-cache")
            .map_err(worker_failure)?;
        Ok(response)
    }

    async fn run_turn_stream(
        &self,
        kernel: &Kernel,
        session_id: &str,
        req: &mut Request,
    ) -> Result<Response, KernelError> {
        let mut turn: RunTurnReq = read_json(req).await?;
        turn.session_id = session_id.to_owned();
        self.stream_loop_call(kernel, session_id, "run_turn", Payload::json(&turn))
            .await
    }

    async fn resume_stream(
        &self,
        kernel: &Kernel,
        session_id: &str,
        req: &mut Request,
    ) -> Result<Response, KernelError> {
        let mut resume: ResumeReq = read_json(req).await?;
        resume.session_id = session_id.to_owned();
        self.stream_loop_call(kernel, session_id, "resume", Payload::json(&resume))
            .await
    }

    async fn resume(
        &self,
        kernel: &Kernel,
        session_id: &str,
        req: &mut Request,
    ) -> Result<Response, KernelError> {
        let mut resume: ResumeReq = read_json(req).await?;
        resume.session_id = session_id.to_owned();
        let output = kernel
            .call_service(services::LOOP, "resume", Payload::json(&resume)?)
            .await?;
        payload_response(output)
    }

    async fn get_events(
        &self,
        kernel: &Kernel,
        session_id: &str,
        req: &Request,
    ) -> Result<Response, KernelError> {
        let url = req.url().map_err(worker_failure)?;
        let events = GetEventsReq {
            session_id: session_id.to_owned(),
            after_seq: query_u64(&url, "after_seq"),
            limit: query_usize(&url, "limit"),
        };
        let output = kernel
            .call_service(services::SESSION, "get_events", Payload::json(&events)?)
            .await?;
        payload_response(output)
    }

    async fn sync_workspace(
        &self,
        kernel: &Kernel,
        session_id: &str,
        req: &mut Request,
    ) -> Result<Response, KernelError> {
        let body: serde_json::Value = read_json(req).await?;
        let (count, ignored) =
            crate::compute_ops::sync_workspace_payload(kernel, session_id, &body).await?;
        if ignored {
            tracing::info!(
                session_id,
                "ignoring baseline project workspace sync for already-promoted session"
            );
            return json_response(&json!({ "synced": 0, "ignored": true }), 200);
        }
        json_response(&json!({ "synced": count }), 200)
    }

    async fn set_hydration(
        &self,
        kernel: &Kernel,
        session_id: &str,
        req: &mut Request,
    ) -> Result<Response, KernelError> {
        let hydration: RepoHydration = read_json(req).await?;
        let payload = json!({
            "session_id": session_id,
            "hydration": hydration,
        });
        let _ = kernel
            .call_service(
                services::WORKSPACE,
                "set_hydration",
                Payload::json(&payload)?,
            )
            .await?;
        json_response(&json!({ "ok": true }), 200)
    }

    async fn compute_status(&self, session_id: &str) -> Result<Response, KernelError> {
        let status = container_cf::status(&self.env, session_id).await;
        json_response(&status, 200)
    }

    async fn compute_sleep(&self, session_id: &str) -> Result<Response, KernelError> {
        let kernel = self.compute_kernel().await?;
        let env = self.env.clone();
        match crate::compute_ops::dispatch_session_sleep(&kernel, session_id, move |sid| async move {
            container_cf::sleep(&env, &sid).await
        })
        .await?
        {
            Ok(status) => json_response(&status, 200),
            Err(err) => json_response(
                &json!({ "code": err.code, "error": err.message }),
                err.status,
            ),
        }
    }

    async fn remote_changes(
        &self,
        kernel: &Kernel,
        session_id: &str,
    ) -> Result<Response, KernelError> {
        let req = ComputeSessionReq {
            session_id: session_id.to_owned(),
        };
        let out = kernel
            .call_service(compute_cf::SERVICE, "changes", Payload::json(&req)?)
            .await?;
        payload_response(out)
    }

    async fn get_workspace(
        &self,
        kernel: &Kernel,
        session_id: &str,
    ) -> Result<Response, KernelError> {
        let snapshot = SnapshotReq {
            session_id: session_id.to_owned(),
        };
        let output = kernel
            .call_service(
                services::WORKSPACE,
                "snapshot",
                Payload::json(&snapshot)?,
            )
            .await?;
        payload_response(output)
    }

    async fn ui_snapshot(&self, kernel: &Kernel) -> Result<Response, KernelError> {
        let output = kernel
            .call_service(services::UI, "get_snapshot", Payload::empty())
            .await?;
        payload_response(output)
    }

    async fn ui_action(
        &self,
        kernel: &Kernel,
        req: &mut Request,
    ) -> Result<Response, KernelError> {
        let input = body_payload(req).await?;
        let output = kernel
            .call_service(services::UI, "dispatch_action", input)
            .await?;
        payload_response(output)
    }

    async fn dispatch_ui(&self, path: &str, req: &mut Request) -> Result<Response, KernelError> {
        let kernel = self.kernel().await?;
        match (req.method().as_ref(), path) {
            ("GET", "/ui") => self.ui_snapshot(&kernel).await,
            ("POST", "/ui/action") => self.ui_action(&kernel, req).await,
            _ => json_response(&json!({ "error": NOT_FOUND }), 404),
        }
    }

    async fn compute_export_file(
        &self,
        session_id: &str,
        req: &mut Request,
    ) -> Result<Response, KernelError> {
        let payload: Value = read_json(req).await?;
        let expected_gen = payload
            .get("expected_generation")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let expected_ws = payload
            .get("expected_workspace_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let (Some(expected_gen), Some(expected_ws)) = (expected_gen, expected_ws) else {
            return json_response(
                &json!({
                    "error": "invalid_input",
                    "message": "expected_generation and expected_workspace_id are required"
                }),
                400,
            );
        };
        let export_body = json!({
            "path": payload.get("path").cloned().unwrap_or(Value::Null),
            "max_bytes": payload.get("max_bytes").cloned().unwrap_or(Value::Null),
            "expected_generation": expected_gen,
            "expected_workspace_id": expected_ws,
        });
        let raw = serde_json::to_string(&export_body).map_err(json_failure)?;
        match container_cf::export_file(&self.env, session_id, raw, expected_gen, expected_ws).await
        {
            Ok(resp) => Ok(resp),
            Err(_) => json_response(
                &json!({
                    "error": "sandbox_unavailable",
                    "message": "Sandbox container binding is unavailable"
                }),
                409,
            ),
        }
    }

    async fn compute_export_changes(
        &self,
        session_id: &str,
        req: &mut Request,
    ) -> Result<Response, KernelError> {
        crate::compute_ops::validate_session_segment(session_id)?;
        let raw = req.text().await.map_err(worker_failure)?;
        let forward = match crate::compute_ops::parse_export_changes_forward(&raw) {
            Ok(fwd) => fwd,
            Err((status, body)) => return json_response(&body, status),
        };
        let id = container_cf::DirectOpIdentity {
            session_id,
            expected_generation: &forward.expected_generation,
            expected_workspace_id: &forward.expected_workspace_id,
        };
        match container_cf::export_changes(&self.env, forward.body, id).await {
            Ok(resp) => Ok(resp),
            Err(_) => json_response(
                &json!({
                    "error": "sandbox_unavailable",
                    "message": "Sandbox container binding is unavailable"
                }),
                409,
            ),
        }
    }

    async fn compute_mark_published(
        &self,
        session_id: &str,
        req: &mut Request,
    ) -> Result<Response, KernelError> {
        crate::compute_ops::validate_session_segment(session_id)?;
        let raw = req.text().await.map_err(worker_failure)?;
        let forward = match crate::compute_ops::parse_mark_published_forward(&raw) {
            Ok(fwd) => fwd,
            Err((status, body)) => return json_response(&body, status),
        };
        let id = container_cf::DirectOpIdentity {
            session_id,
            expected_generation: &forward.expected_generation,
            expected_workspace_id: &forward.expected_workspace_id,
        };
        match container_cf::mark_published(&self.env, forward.body, id).await {
            Ok(resp) => Ok(resp),
            Err(_) => json_response(
                &json!({
                    "error": "sandbox_unavailable",
                    "message": "Sandbox container binding is unavailable"
                }),
                409,
            ),
        }
    }

    async fn compute_hydrate_repo(
        &self,
        session_id: &str,
        req: &Request,
    ) -> Result<Response, KernelError> {
        crate::compute_ops::validate_session_segment(session_id)?;
        let header_val = |name: &str| req.headers().get(name).ok().flatten();
        let content_type = header_val("content-type");
        let expected_gen = header_val("x-nacho-expected-generation");
        let expected_ws = header_val("x-nacho-expected-workspace-id");
        let repo_subpath = header_val("x-nacho-repo-subpath");
        let branch = header_val("x-nacho-branch");
        let base_commit = header_val("x-nacho-base-commit");
        let expected_tree = header_val("x-nacho-expected-tree-sha");
        let git_user_name = header_val("x-nacho-git-user-name");
        let git_user_email = header_val("x-nacho-git-user-email");
        let inputs = crate::compute_ops::HydrateRepoHeaderInputs {
            content_type: content_type.as_deref(),
            expected_generation: expected_gen.as_deref(),
            expected_workspace_id: expected_ws.as_deref(),
            repo_subpath: repo_subpath.as_deref(),
            branch: branch.as_deref(),
            base_commit: base_commit.as_deref(),
            expected_tree_sha: expected_tree.as_deref(),
            git_user_name: git_user_name.as_deref(),
            git_user_email: git_user_email.as_deref(),
        };
        let validated = match crate::compute_ops::validate_hydrate_repo_headers(&inputs) {
            Ok(v) => v,
            Err((status, body)) => return json_response(&body, status),
        };
        map_direct_op_response(
            container_cf::hydrate_repo(&self.env, session_id, req, &validated).await,
        )
    }

    async fn compute_hydrate_probe(
        &self,
        session_id: &str,
        req: &mut Request,
    ) -> Result<Response, KernelError> {
        crate::compute_ops::validate_session_segment(session_id)?;
        let raw = match read_capped_request_text(req, crate::compute_ops::MAX_PROBE_BODY_BYTES).await
        {
            Ok(text) => text,
            Err((status, body)) => return json_response(&body, status),
        };
        let forward = match crate::compute_ops::parse_hydrate_probe_forward(&raw) {
            Ok(fwd) => fwd,
            Err((status, body)) => return json_response(&body, status),
        };
        let id = container_cf::DirectOpIdentity {
            session_id,
            expected_generation: &forward.expected_generation,
            expected_workspace_id: &forward.expected_workspace_id,
        };
        map_direct_op_response(container_cf::probe_repo(&self.env, forward.body, id).await)
    }

    async fn compute_exec_ws(
        &self,
        session_id: &str,
        req: &Request,
    ) -> Result<Response, KernelError> {
        let expected_gen = req
            .headers()
            .get("x-nacho-expected-generation")
            .ok()
            .flatten()
            .map(|v| v.trim().to_owned())
            .filter(|s| !s.is_empty());
        let Some(expected_gen) = expected_gen else {
            return json_response(
                &json!({
                    "error": "invalid_input",
                    "message": "x-nacho-expected-generation header is required"
                }),
                400,
            );
        };
        match container_cf::proxy_exec_ws(&self.env, session_id, req, &expected_gen).await {
            Ok(resp) => Ok(resp),
            Err(err) => json_response(
                &json!({
                    "error": "sandbox_unavailable",
                    "message": err
                }),
                503,
            ),
        }
    }

    async fn compute_unpin_session(&self, session_id: &str) -> Result<Response, KernelError> {
        crate::compute_ops::validate_session_segment(session_id)?;
        let kernel = self.compute_kernel().await?;
        let out = crate::compute_ops::unpin_session(&kernel, session_id).await?;
        payload_response(out)
    }

    async fn dispatch_compute(
        &self,
        session_id: &str,
        method: &str,
        req: &mut Request,
    ) -> Result<Response, KernelError> {
        let kernel = self.compute_kernel().await?;
        let input = compute_payload(session_id, req).await?;
        let out = kernel
            .call_service(compute_cf::SERVICE, method, input)
            .await?;
        payload_response(out)
    }

    async fn admit_direct_compute(
        &self,
        session_id: &str,
    ) -> Result<crate::compute_ops::WorkspaceOwner, KernelError> {
        crate::compute_ops::validate_session_segment(session_id)?;
        let kernel = self.compute_kernel().await?;
        crate::compute_ops::admit_workspace_route_kernel(&kernel, session_id).await
    }

    async fn dispatch_compute_route(
        &self,
        route: crate::compute_ops::ComputeRoute<'_>,
        req: &mut Request,
    ) -> Result<Response, KernelError> {
        let direct_sid = match route {
            crate::compute_ops::ComputeRoute::ExecWs(sid)
            | crate::compute_ops::ComputeRoute::ExportFile(sid)
            | crate::compute_ops::ComputeRoute::ImportFile(sid)
            | crate::compute_ops::ComputeRoute::ChangesExport(sid)
            | crate::compute_ops::ComputeRoute::ChangesPublished(sid)
            | crate::compute_ops::ComputeRoute::HydrateRepo(sid)
            | crate::compute_ops::ComputeRoute::HydrateProbe(sid) => Some(sid),
            _ => None,
        };
        if let Some(sid) = direct_sid {
            let owner = self.admit_direct_compute(sid).await?;
            if matches!(route, crate::compute_ops::ComputeRoute::ImportFile(_))
                && !owner.is_container()
            {
                return json_response(&json!({ "error": "sandbox_unavailable" }), 409);
            }
        }
        match route {
            crate::compute_ops::ComputeRoute::ExecWs(sid) => self.compute_exec_ws(sid, req).await,
            crate::compute_ops::ComputeRoute::ExportFile(sid) => {
                self.compute_export_file(sid, req).await
            }
            crate::compute_ops::ComputeRoute::ImportFile(sid) => {
                let values = crate::compute_ops::validate_import_headers(|name| {
                    req.headers().get(name).ok().flatten()
                });
                let headers = match values {
                    Ok(values) => values,
                    Err((status, body)) => return json_response(&body, status),
                };
                map_direct_op_response(
                    container_cf::import_file(&self.env, sid, req, headers).await,
                )
            }
            crate::compute_ops::ComputeRoute::ChangesExport(sid) => {
                self.compute_export_changes(sid, req).await
            }
            crate::compute_ops::ComputeRoute::ChangesPublished(sid) => {
                self.compute_mark_published(sid, req).await
            }
            crate::compute_ops::ComputeRoute::HydrateRepo(sid) => {
                self.compute_hydrate_repo(sid, req).await
            }
            crate::compute_ops::ComputeRoute::HydrateProbe(sid) => {
                self.compute_hydrate_probe(sid, req).await
            }
            crate::compute_ops::ComputeRoute::UnpinSession(sid) => {
                self.compute_unpin_session(sid).await
            }
            crate::compute_ops::ComputeRoute::Method(sid, tail) => {
                self.dispatch_compute(sid, tail, req).await
            }
            crate::compute_ops::ComputeRoute::NotFound => {
                json_response(&json!({ "error": NOT_FOUND }), 404)
            }
        }
    }

    async fn dispatch(&self, req: &mut Request) -> Result<Response, KernelError> {
        let path = req.path();
        if let Some(route) =
            crate::compute_ops::classify_compute_route(req.method().as_ref(), &path)
        {
            return self.dispatch_compute_route(route, req).await;
        }
        if is_ui_path(&path) {
            return self.dispatch_ui(&path, req).await;
        }
        let Some((session_id, endpoint)) = split_session_path(&path) else {
            return json_response(&json!({ "error": NOT_FOUND }), 404);
        };
        let kernel = self.kernel().await?;
        self.dispatch_session(&kernel, session_id, endpoint, req)
            .await
    }

    async fn dispatch_session(
        &self,
        kernel: &Kernel,
        session_id: &str,
        endpoint: &str,
        req: &mut Request,
    ) -> Result<Response, KernelError> {
        match (req.method().as_ref(), endpoint) {
            ("GET", "status") => self.status(kernel),
            ("POST", "turn") => self.run_turn(kernel, session_id, req).await,
            ("POST", "turn/stream") => self.run_turn_stream(kernel, session_id, req).await,
            ("POST", "resume") => self.resume(kernel, session_id, req).await,
            ("POST", "resume/stream") => self.resume_stream(kernel, session_id, req).await,
            ("GET", "events") => self.get_events(kernel, session_id, req).await,
            ("GET", "workspace") => self.get_workspace(kernel, session_id).await,
            ("POST", "workspace") => self.sync_workspace(kernel, session_id, req).await,
            ("POST", "hydrate") => self.set_hydration(kernel, session_id, req).await,
            ("GET", "compute/status") => self.compute_status(session_id).await,
            ("POST", "compute/sleep") => self.compute_sleep(session_id).await,
            ("GET", "changes") => self.remote_changes(kernel, session_id).await,
            ("POST", service_path) if service_path.starts_with("service/") => {
                self.call_service(kernel, service_path, req).await
            }
            _ => json_response(&json!({ "error": NOT_FOUND }), 404),
        }
    }
}

impl DurableObject for NachoSessionDo {
    fn new(state: State, env: Env) -> Self {
        let hub = StreamHub::default();
        let sandbox = Arc::new(CfSandboxBackend::new(env.clone(), hub.clone()));
        Self {
            kernel: RefCell::new(None),
            compute_kernel: RefCell::new(None),
            sandbox,
            hub,
            state,
            env,
        }
    }

    async fn fetch(&self, mut req: Request) -> worker::Result<Response> {
        match self.dispatch(&mut req).await {
            Ok(response) => Ok(response),
            Err(error) => error_response(&error),
        }
    }
}