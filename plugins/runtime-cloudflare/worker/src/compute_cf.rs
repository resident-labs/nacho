use std::sync::Mutex;

use nacho_contracts::compute::{
    ComputeCapacityRes, ComputeEnsureReq, ComputeProvider, ComputeSessionReq, ComputeTier,
    ProviderAdmission, RegisterComputeProviderReq, RemoteGitDiffReq, WorkspaceImportReq,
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
pub const PROVIDER_ID: &str = compute_ops::CF_PROVIDER_ID;
pub const SERVICE: &str = compute_ops::CF_COMPUTE_SERVICE;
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

fn provider_descriptor(has_container: bool) -> ComputeProvider {
    ComputeProvider {
        id: PROVIDER_ID.to_owned(),
        plugin_id: PLUGIN_ID.to_owned(),
        service: SERVICE.to_owned(),
        label: "Cloudflare".to_owned(),
        description: "Cloudflare Workers isolate and on-demand Linux container".to_owned(),
        tier: compute_ops::provider_tier(has_container),
        priority: 60,
        admission: ProviderAdmission::Open,
        capabilities: compute_ops::provider_capabilities(has_container),
        container_capabilities: compute_ops::provider_container_capabilities(has_container),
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

async fn ensure_awake_for_owner(
    env: &Env,
    sid: &str,
    already_container: bool,
    owner_reset_gen: u64,
) -> Result<compute_ops::HealthIdentity, KernelError> {
    compute_ops::ensure_container_awake(
        already_container,
        owner_reset_gen,
        || {
            let health_sid = sid.to_owned();
            async move {
                container_cf::fetch_health_raw(env, &health_sid)
                    .await
                    .map_err(|err| KernelError::plugin(&err.code, err.message))
            }
        },
        |reset_gen| {
            let hydrate_sid = sid.to_owned();
            async move {
                container_cf::hydrate_for_ensure(
                    env,
                    &hydrate_sid,
                    std::collections::BTreeMap::new(),
                    None,
                    reset_gen,
                )
                .await
                .map_err(|err| KernelError::plugin(&err.code, err.message))
            }
        },
    )
    .await
}

async fn handle_ensure(
    env: &Env,
    ctx: &Context,
    req: ComputeEnsureReq,
) -> Result<Payload, KernelError> {
    let has_container = container_cf::has_container_binding(env);
    let sid = req.session_id.clone();
    let owner = compute_ops::resolve_ensure_owner(
        ctx,
        &sid,
        compute_ops::requires_container_wake(&req),
        || {
            let promote_sid = sid.clone();
            async move {
                call_void(
                    ctx,
                    services::WORKSPACE,
                    "promote",
                    &ComputeSessionReq {
                        session_id: promote_sid,
                    },
                )
                .await
            }
        },
    )
    .await?;
    let already_container = owner.is_container();
    let owner_reset_gen = owner.reset_gen();
    let effective_req = if already_container {
        ComputeEnsureReq {
            min_tier: Some(ComputeTier::Container),
            ..req
        }
    } else {
        req
    };
    let res = compute_ops::ensure_session(effective_req, has_container, |sid| async move {
        if !already_container {
            call_void(
                ctx,
                services::WORKSPACE,
                "promote",
                &ComputeSessionReq {
                    session_id: sid.clone(),
                },
            )
            .await?;
        }
        ensure_awake_for_owner(env, &sid, already_container, owner_reset_gen).await
    })
    .await?;
    Payload::json(&res)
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
    match compute_ops::begin_workspace_clear(ctx, &req.session_id).await? {
        compute_ops::ClearAdmission::Coalesced { reset_gen } => {
            compute_ops::wait_for_clear_completion(ctx, &req.session_id, reset_gen).await?;
        }
        compute_ops::ClearAdmission::Admitted {
            reset_gen,
            since,
            prior_owner,
        } => {
            if container_cf::has_container_binding(env)
                && let Err(err) = container_cf::clear(env, &req.session_id, reset_gen).await
            {
                if err.code == "container_busy" {
                    let _ = compute_ops::rollback_workspace_clear_on_busy(
                        ctx,
                        &req.session_id,
                        reset_gen,
                        since,
                        prior_owner,
                    )
                    .await;
                }
                return Err(KernelError::plugin(&err.code, err.message));
            }
            if !compute_ops::finish_workspace_clear(ctx, &req.session_id, reset_gen, since).await? {
                compute_ops::wait_for_clear_completion(ctx, &req.session_id, reset_gen).await?;
            }
        }
    }
    Payload::json(&Value::Null)
}

async fn handle_changes(
    env: &Env,
    ctx: &Context,
    req: ComputeSessionReq,
) -> Result<Payload, KernelError> {
    let owner = compute_ops::admit_workspace_route(ctx, &req.session_id).await?;
    if owner.is_container() {
        let container_changes = container_cf::fetch_changes_waking(env, &req.session_id).await?;
        return Payload::json(&container_changes);
    }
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

async fn handle_git_status(
    env: &Env,
    ctx: &Context,
    req: ComputeSessionReq,
) -> Result<Payload, KernelError> {
    let _ = compute_ops::admit_workspace_route(ctx, &req.session_id).await?;
    if let Ok(Some(val)) = container_cf::fetch_changes(env, &req.session_id).await
        && let Some(status_val) = val.get("status")
        && let Ok(parsed) = serde_json::from_value::<GitStatusRes>(status_val.clone())
    {
        return Payload::json(&parsed);
    }
    Payload::json(&GitStatusRes::default())
}

async fn handle_git_diff(
    env: &Env,
    ctx: &Context,
    req: RemoteGitDiffReq,
) -> Result<Payload, KernelError> {
    let _ = compute_ops::admit_workspace_route(ctx, &req.session_id).await?;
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
    let owner = compute_ops::admit_workspace_route(ctx, &req.session_id).await?;
    if !owner.is_vfs() {
        tracing::info!(
            session_id = %req.session_id,
            "ignoring baseline workspace import for already-promoted session"
        );
        return Payload::json(&json!({ "ok": true, "ignored": true }));
    }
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
    let info = container_cf::status_info(env, &req.session_id).await.ok();
    let status = match &info {
        Some(info) => info.status.clone(),
        None => container_cf::status(env, &req.session_id).await,
    };
    let mut val = serde_json::to_value(&status)
        .map_err(|e| KernelError::Serialization(e.to_string()))?;
    if let (Some(obj), Some(info)) = (val.as_object_mut(), info) {
        if let Some(dep) = info.deployment {
            obj.insert("deployment".to_owned(), Value::String(dep.to_owned()));
        }
        if let Some(gen_id) = info.generation {
            obj.insert("generation".to_owned(), Value::String(gen_id));
        }
        if let Some(ws_id) = info.workspace_id {
            obj.insert("workspace_id".to_owned(), Value::String(ws_id));
        }
        if let Some(supported) = info.inactivity_timeout_supported {
            obj.insert(
                "inactivity_timeout_supported".to_owned(),
                Value::Bool(supported),
            );
        }
        if let Some(err) = info.inactivity_timeout_error {
            obj.insert("inactivity_timeout_error".to_owned(), Value::String(err));
        }
        if let Some(last_exit) = info.last_exit {
            obj.insert("last_exit".to_owned(), last_exit);
        }
        if let Some(in_flight) = info.in_flight {
            obj.insert("in_flight".to_owned(), Value::from(in_flight));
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
        "ensure" => handle_ensure(&plugin.env, &ctx, input.parse_json()?).await,
        "invoke_tool" => handle_invoke(&ctx, input.parse_json()?).await,
        "status" => handle_status(&plugin.env, input.parse_json()?).await,
        "sleep" => {
            let env = plugin.env.clone();
            compute_ops::dispatch_compute_sleep(&ctx, input, move |sid| async move {
                container_cf::sleep(&env, &sid)
                    .await
                    .map_err(|err| KernelError::plugin(&err.code, err.message))
            })
            .await
        }
        "clear" => handle_clear(&plugin.env, &ctx, input.parse_json()?).await,
        "changes" => handle_changes(&plugin.env, &ctx, input.parse_json()?).await,
        "git_status" => handle_git_status(&plugin.env, &ctx, input.parse_json()?).await,
        "git_diff" => handle_git_diff(&plugin.env, &ctx, input.parse_json()?).await,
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
                services::STORAGE.to_owned(),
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
            let has_container = container_cf::has_container_binding(&self.env);
            let req = RegisterComputeProviderReq {
                provider: provider_descriptor(has_container),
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
