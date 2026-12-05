use std::cell::RefCell;
use std::sync::Arc;

use crate::{container_cf, exec_cf, http_cf, kernel_control_cf, storage_do, stream_cf};

use llm::LlmNativePlugin;
use nacho_accounts::AccountsNativePlugin;
use nacho_codemode::CodeModeNativePlugin;
use nacho_commands::CommandsNativePlugin;
use nacho_contracts::agent::{ResumeReq, RunTurnReq};
use nacho_contracts::exec::RepoHydration;
use nacho_contracts::services;
use nacho_contracts::session::GetEventsReq;
use nacho_contracts::workspace::{DeleteFileReq, SnapshotReq, SnapshotRes, WriteFileReq};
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
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Value};
use worker::{
    durable_object, event, Context as WorkerContext, DurableObject, Env, Request, Response, State,
};

pub use exec_cf::CfExecRouterPlugin;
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
    let status = match error {
        KernelError::ServiceNotFound(_) | KernelError::PluginNotFound(_) => 404,
        _ => 500,
    };
    Response::from_json(&json!({ "error": error.to_string() }))
        .map(|response| response.with_status(status))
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

fn is_ui_path(path: &str) -> bool {
    matches!(path, "/ui" | "/ui/action")
}

fn object_name(path: &str) -> Option<&str> {
    if is_ui_path(path) {
        return Some(UI_OBJECT);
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

#[event(fetch)]
async fn fetch(req: Request, env: Env, _ctx: WorkerContext) -> worker::Result<Response> {
    if let Some(denied) = check_auth(&req, &env) {
        return denied;
    }
    let path = req.path();
    let Some(name) = object_name(&path) else {
        return not_found_response();
    };
    let namespace = env.durable_object(SESSION_BINDING)?;
    let stub = namespace.id_from_name(name)?.get_stub()?;
    stub.fetch_with_request(req).await
}

#[durable_object]
pub struct NachoSessionDo {
    kernel: RefCell<Option<Kernel>>,
    exec_router: RefCell<Option<Arc<CfExecRouterPlugin>>>,
    hub: StreamHub,
    state: State,
    env: Env,
}

impl NachoSessionDo {
    async fn boot_kernel(&self) -> Result<Kernel, KernelError> {
        let kernel = Kernel::new();
        let storage = DoSqliteStoragePlugin::new(self.state.storage().sql(), self.hub.clone());
        let exec_router = Arc::new(CfExecRouterPlugin::new(self.env.clone(), self.hub.clone()));
        *self.exec_router.borrow_mut() = Some(Arc::clone(&exec_router));
        let bridge = CfStreamBridgePlugin::new(kernel.clone(), self.hub.clone());
        let plugins: Vec<Arc<dyn PluginInstance>> = vec![
            Arc::new(storage),
            Arc::new(CfHttpPlugin::default()),
            exec_router,
            Arc::new(bridge),
            Arc::new(kernel_control_cf::CfKernelControlPlugin::new(kernel.clone())),
            Arc::new(SessionLogNativePlugin::new()),
            Arc::new(LlmNativePlugin::new()),
            Arc::new(CodeModeNativePlugin::new()),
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
        let mut count = 0_usize;
        if let Some(files) = body.get("files").and_then(Value::as_object) {
            for (path, content) in files {
                if let Some(text) = content.as_str() {
                    let write = WriteFileReq {
                        session_id: session_id.to_owned(),
                        path: path.clone(),
                        content: text.to_owned(),
                    };
                    kernel
                        .call_service(services::WORKSPACE, "write_file", Payload::json(&write)?)
                        .await?;
                    count += 1;
                }
            }
        }
        json_response(&json!({ "synced": count }), 200)
    }

    async fn set_hydration(
        &self,
        kernel: &Kernel,
        session_id: &str,
        req: &mut Request,
    ) -> Result<Response, KernelError> {
        let mut raw: Value = read_json(req).await?;
        if let Some(obj) = raw.as_object_mut() {
            obj.remove("remote_url");
        }
        if raw.get("mode").and_then(Value::as_str) == Some("fetch") {
            return match container_cf::hydrate_fetch_if_awake(&self.env, session_id, &raw)
                .await
                .map_err(|err| KernelError::plugin("container_hydrate", err))?
            {
                Some(resp) => Ok(resp),
                None => json_response(
                    &json!({
                        "error": "sandbox_unavailable",
                        "message": "Sandbox container must be awake and hydrated for fetch"
                    }),
                    409,
                ),
            };
        }
        if let Ok(mut hydration) = serde_json::from_value::<RepoHydration>(raw.clone()) {
            hydration.remote_url = None;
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
        }
        if let Some(resp) = container_cf::hydrate_direct(&self.env, session_id, &raw)
            .await
            .map_err(|err| KernelError::plugin("container_hydrate", err))?
        {
            return Ok(resp);
        }
        let workspace_id = raw.get("workspace_id").and_then(Value::as_str);
        json_response(&json!({ "ok": true, "workspace_id": workspace_id }), 200)
    }

    async fn reset_workspace(
        &self,
        kernel: &Kernel,
        session_id: &str,
    ) -> Result<Response, KernelError> {
        if let Some(router) = self.exec_router.borrow().clone() {
            router.reset_session(session_id);
        }
        let snap_req = SnapshotReq {
            session_id: session_id.to_owned(),
        };
        if let Ok(out) = kernel
            .call_service(
                services::WORKSPACE,
                "snapshot",
                Payload::json(&snap_req)?,
            )
            .await
            && let Ok(snap) = out.parse_json::<SnapshotRes>()
        {
            for path in snap.files.keys() {
                let del = DeleteFileReq {
                    session_id: session_id.to_owned(),
                    path: path.clone(),
                };
                let _ = kernel
                    .call_service(services::WORKSPACE, "delete_file", Payload::json(&del)?)
                    .await;
            }
        }
        let empty_hydration = json!({
            "session_id": session_id,
            "hydration": RepoHydration::default(),
        });
        let _ = kernel
            .call_service(
                services::WORKSPACE,
                "set_hydration",
                Payload::json(&empty_hydration)?,
            )
            .await;
        if let Some(resp) = container_cf::reset(&self.env, session_id)
            .await
            .map_err(|err| KernelError::plugin("container_reset", err))?
        {
            return Ok(resp);
        }
        json_response(&json!({ "ok": true }), 200)
    }

    async fn compute_status(&self, session_id: &str) -> Result<Response, KernelError> {
        let status = container_cf::status(&self.env, session_id).await;
        json_response(&status, 200)
    }

    async fn compute_sleep(&self, session_id: &str) -> Result<Response, KernelError> {
        match container_cf::sleep(&self.env, session_id).await {
            Ok(status) => json_response(&status, 200),
            Err(err) => json_response(&json!({ "error": err }), 400),
        }
    }

    async fn sandbox_export_file(
        &self,
        session_id: &str,
        req: &mut Request,
    ) -> Result<Response, KernelError> {
        let payload: Value = read_json(req).await?;
        let expected_generation = payload
            .get("expected_generation")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let Some(expected_generation) = expected_generation else {
            return json_response(
                &json!({
                    "error": "invalid_input",
                    "message": "expected_generation is required"
                }),
                400,
            );
        };
        let export_body = json!({
            "path": payload.get("path").cloned().unwrap_or(Value::Null),
            "max_bytes": payload.get("max_bytes").cloned().unwrap_or(Value::Null),
        });
        let raw = serde_json::to_string(&export_body).map_err(json_failure)?;
        match container_cf::export_file(
            &self.env,
            session_id,
            raw,
            Some(&expected_generation),
        )
        .await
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

    async fn sandbox_exec_ws(
        &self,
        session_id: &str,
        req: &Request,
    ) -> Result<Response, KernelError> {
        match container_cf::proxy_exec_ws(&self.env, session_id, req).await {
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

    async fn remote_changes(
        &self,
        kernel: &Kernel,
        session_id: &str,
    ) -> Result<Response, KernelError> {
        if let Ok(Some(container_changes)) = container_cf::fetch_changes(&self.env, session_id).await
        {
            return json_response(&container_changes, 200);
        }
        let snapshot_req = SnapshotReq {
            session_id: session_id.to_owned(),
        };
        let out = kernel
            .call_service(
                services::WORKSPACE,
                "snapshot",
                Payload::json(&snapshot_req)?,
            )
            .await?;
        let snap: SnapshotRes = out.parse_json()?;
        json_response(
            &json!({
                "source": "isolate_vfs",
                "files": snap.files,
                "deleted_files": [],
                "status": {
                    "is_repo": false,
                    "branch": null,
                    "files": [],
                    "total_additions": 0,
                    "total_deletions": 0
                },
                "diffs": {}
            }),
            200,
        )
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

    async fn dispatch(&self, req: &mut Request) -> Result<Response, KernelError> {
        let path = req.path();
        if is_ui_path(&path) {
            return self.dispatch_ui(&path, req).await;
        }
        let Some((session_id, endpoint)) = split_session_path(&path) else {
            return json_response(&json!({ "error": NOT_FOUND }), 404);
        };
        match (req.method().as_ref(), endpoint) {
            ("POST", "sandbox/files/export") => return self.sandbox_export_file(session_id, req).await,
            ("GET", "sandbox/exec/ws") => return self.sandbox_exec_ws(session_id, req).await,
            _ => {}
        }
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
            ("POST", "reset") => self.reset_workspace(kernel, session_id).await,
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
        Self {
            kernel: RefCell::new(None),
            exec_router: RefCell::new(None),
            hub: StreamHub::default(),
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