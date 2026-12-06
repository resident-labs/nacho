use std::sync::Mutex;

use nacho_contracts::compute::{
    ComputeCapability, ComputeCapacityRes, ComputeEnsureReq, ComputeEnsureRes, ComputeProvider,
    ComputeSessionReq, ComputeTier, ProviderAdmission, RegisterComputeProviderReq,
    RemoteGitDiffReq, WorkspaceImportReq,
};
use nacho_contracts::projects::{GitDiffRes, GitStatusRes};
use nacho_contracts::services;
use nacho_contracts::tools::InvokeToolReq;
use nacho_contracts::workspace::{DeleteFileReq, SnapshotReq, SnapshotRes, WriteFileReq};
use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use worker::Env;

use crate::compute_ops;
use crate::container_cf;

pub const PLUGIN_ID: &str = "nacho.cf.compute";
pub const PROVIDER_ID: &str = "cloudflare";
pub const SERVICE: &str = "service.compute.cloudflare";
const VERSION: &str = "0.1.0";

pub struct ComputeCfPlugin {
    env: Env,
    ctx: Mutex<Option<Context>>,
}

impl ComputeCfPlugin {
    pub fn new(env: Env) -> Self {
        Self {
            env,
            ctx: Mutex::new(None),
        }
    }

    fn context(&self) -> Result<Context, KernelError> {
        self.ctx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| KernelError::plugin("not_mounted", "compute_cf is not mounted"))
    }
}

pub fn capacity_res() -> ComputeCapacityRes {
    ComputeCapacityRes {
        admission: ProviderAdmission::Open,
        available_slots: None,
        active_sessions: 0,
    }
}

fn capabilities() -> Vec<ComputeCapability> {
    vec![
        ComputeCapability::WorkspaceFiles,
        ComputeCapability::Shell,
        ComputeCapability::CodeExec,
        ComputeCapability::Hydrate,
        ComputeCapability::Changes,
        ComputeCapability::Sleep,
    ]
}

fn provider_descriptor() -> ComputeProvider {
    ComputeProvider {
        id: PROVIDER_ID.to_owned(),
        plugin_id: PLUGIN_ID.to_owned(),
        service: SERVICE.to_owned(),
        label: "Cloudflare".to_owned(),
        description: "Cloudflare Workers isolate and on-demand Linux container".to_owned(),
        tier: ComputeTier::Container,
        priority: 60,
        admission: ProviderAdmission::Open,
        capabilities: capabilities(),
        status_detail: None,
    }
}

async fn call_json<Req: Serialize, Res: DeserializeOwned>(
    ctx: &Context,
    service: &str,
    method: &str,
    req: &Req,
) -> Result<Res, KernelError> {
    let out = ctx
        .call_service(service, method, Payload::json(req)?)
        .await?;
    out.parse_json()
}

async fn call_void<Req: Serialize>(
    ctx: &Context,
    service: &str,
    method: &str,
    req: &Req,
) -> Result<(), KernelError> {
    let _ = ctx
        .call_service(service, method, Payload::json(req)?)
        .await?;
    Ok(())
}

async fn handle_ensure(env: &Env, req: ComputeEnsureReq) -> Result<Payload, KernelError> {
    let generation = container_cf::status_info(env, &req.session_id)
        .await
        .ok()
        .and_then(|info| info.generation);
    Payload::json(&ComputeEnsureRes {
        session_id: req.session_id,
        provider_id: PROVIDER_ID.to_owned(),
        service: SERVICE.to_owned(),
        tier: ComputeTier::Container,
        generation,
        capabilities: capabilities(),
        detail: None,
    })
}

async fn handle_invoke(ctx: &Context, req: InvokeToolReq) -> Result<Payload, KernelError> {
    let res = compute_ops::invoke_tool(ctx, &req).await?;
    Payload::json(&res)
}

async fn handle_clear(
    env: &Env,
    ctx: &Context,
    req: ComputeSessionReq,
) -> Result<Payload, KernelError> {
    if container_cf::has_container_binding(env) {
        let info = container_cf::status_info(env, &req.session_id)
            .await
            .map_err(|err| KernelError::plugin("clear_failed", err))?;
        if compute_ops::should_reset_container(info.status.state) {
            container_cf::reset(env, &req.session_id)
                .await
                .map_err(|err| KernelError::plugin("clear_failed", err))?;
        }
    }
    compute_ops::clear_session_vfs(ctx, &req.session_id).await?;
    Payload::json(&Value::Null)
}

async fn handle_changes(
    env: &Env,
    ctx: &Context,
    req: ComputeSessionReq,
) -> Result<Payload, KernelError> {
    if let Ok(Some(container_changes)) = container_cf::fetch_changes(env, &req.session_id).await {
        return Payload::json(&container_changes);
    }
    let snap: SnapshotRes = call_json(
        ctx,
        services::WORKSPACE,
        "snapshot",
        &SnapshotReq {
            session_id: req.session_id,
        },
    )
    .await?;
    Payload::json(&json!({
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
    }))
}

async fn handle_git_status(env: &Env, req: ComputeSessionReq) -> Result<Payload, KernelError> {
    if let Ok(Some(val)) = container_cf::fetch_changes(env, &req.session_id).await
        && let Some(status_val) = val.get("status")
        && let Ok(parsed) = serde_json::from_value::<GitStatusRes>(status_val.clone())
    {
        return Payload::json(&parsed);
    }
    Payload::json(&GitStatusRes::default())
}

async fn handle_git_diff(env: &Env, req: RemoteGitDiffReq) -> Result<Payload, KernelError> {
    if let Ok(Some(val)) = container_cf::fetch_changes(env, &req.session_id).await
        && let Some(path) = req.path.as_deref()
        && let Some(diff_val) = val.get("diffs").and_then(|diffs| diffs.get(path))
        && let Ok(parsed) = serde_json::from_value::<GitDiffRes>(diff_val.clone())
    {
        return Payload::json(&parsed);
    }
    Payload::json(&GitDiffRes::default())
}

async fn handle_import_workspace(
    ctx: &Context,
    req: WorkspaceImportReq,
) -> Result<Payload, KernelError> {
    for (path, content) in req.files {
        call_void(
            ctx,
            services::WORKSPACE,
            "write_file",
            &WriteFileReq {
                session_id: req.session_id.clone(),
                path,
                content,
            },
        )
        .await?;
    }
    for path in req.deleted_files {
        call_void(
            ctx,
            services::WORKSPACE,
            "delete_file",
            &DeleteFileReq {
                session_id: req.session_id.clone(),
                path,
            },
        )
        .await?;
    }
    if let Some(hydration) = req.hydration {
        let payload = json!({
            "session_id": req.session_id,
            "hydration": hydration,
        });
        call_void(ctx, services::WORKSPACE, "set_hydration", &payload).await?;
    }
    Payload::json(&json!({ "ok": true }))
}

async fn handle_status(env: &Env, req: ComputeSessionReq) -> Result<Payload, KernelError> {
    let (status, generation, workspace_id) = match container_cf::status_info(env, &req.session_id).await
    {
        Ok(info) => (info.status, info.generation, info.workspace_id),
        Err(_) => (container_cf::status(env, &req.session_id).await, None, None),
    };
    let mut val = serde_json::to_value(&status)
        .map_err(|e| KernelError::Serialization(e.to_string()))?;
    if let Some(obj) = val.as_object_mut() {
        if let Some(gen_id) = generation {
            obj.insert("generation".to_owned(), Value::String(gen_id));
        }
        if let Some(ws_id) = workspace_id {
            obj.insert("workspace_id".to_owned(), Value::String(ws_id));
        }
    }
    Payload::json(&val)
}

async fn dispatch(
    plugin: &ComputeCfPlugin,
    method: &str,
    input: Payload,
) -> Result<Payload, KernelError> {
    let ctx = plugin.context()?;
    match method {
        "capacity" => Payload::json(&capacity_res()),
        "ensure" => handle_ensure(&plugin.env, input.parse_json()?).await,
        "invoke_tool" => handle_invoke(&ctx, input.parse_json()?).await,
        "status" => handle_status(&plugin.env, input.parse_json()?).await,
        "sleep" => {
            let req: ComputeSessionReq = input.parse_json()?;
            let status = container_cf::sleep(&plugin.env, &req.session_id)
                .await
                .map_err(|err| KernelError::plugin("sleep_failed", err))?;
            Payload::json(&status)
        }
        "clear" => handle_clear(&plugin.env, &ctx, input.parse_json()?).await,
        "changes" => handle_changes(&plugin.env, &ctx, input.parse_json()?).await,
        "git_status" => handle_git_status(&plugin.env, input.parse_json()?).await,
        "git_diff" => handle_git_diff(&plugin.env, input.parse_json()?).await,
        "import_workspace" => handle_import_workspace(&ctx, input.parse_json()?).await,
        other => Err(KernelError::plugin("unknown_method", other)),
    }
}

impl PluginInstance for ComputeCfPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: PLUGIN_ID.to_owned(),
            version: VERSION.to_owned(),
            provides: vec![SERVICE.to_owned()],
            requires: vec![
                services::COMPUTE.to_owned(),
                services::WORKSPACE.to_owned(),
                services::CODEMODE.to_owned(),
            ],
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(SERVICE)?;
            *self.ctx.lock().unwrap_or_else(|e| e.into_inner()) = Some(ctx.clone());
            let req = RegisterComputeProviderReq {
                provider: provider_descriptor(),
            };
            call_void(&ctx, services::COMPUTE, "register", &req).await
        })
    }

    fn invoke_service<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            if service != SERVICE {
                return Err(KernelError::plugin("unknown_service", service));
            }
            dispatch(self, method, input).await
        })
    }
}
