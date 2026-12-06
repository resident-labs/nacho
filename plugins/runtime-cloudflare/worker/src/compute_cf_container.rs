use std::collections::BTreeMap;
use std::sync::Mutex;

use nacho_contracts::compute::{
    ComputeCapacityRes, ComputeEnsureReq, ComputeEnsureRes, ComputeProvider, ComputeSessionReq,
    ComputeTier, ProviderAdmission, PullChangesRes, RegisterComputeProviderReq, RemoteGitDiffReq,
    UnregisterComputeProviderReq, WorkspaceImportReq,
};
use nacho_contracts::exec::RepoHydration;
use nacho_contracts::projects::{GitDiffRes, GitStatusRes, SearchHit};
use nacho_contracts::services;
use nacho_contracts::storage::{KvDeleteReq, KvGetReq, KvGetRes, KvPutReq};
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes};
use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use worker::Env;

use crate::cf_tools::{
    self, CODE_EXEC, CodeArgs, EDIT_FILE, EditArgs, LIST_FILES, ListArgs, READ_FILE, RUN_COMMAND,
    ReadArgs, RunArgs, SEARCH_FILES, SearchArgs, WRITE_FILE, WriteArgs,
};
use crate::compute_helpers::{build_code_command, container_capabilities, shell_quote};
use crate::container_cf::{self, ContainerExecParams};
use crate::stream_cf::StreamHub;

pub const PLUGIN_ID: &str = "nacho.cf.compute-container";
pub const PROVIDER_ID: &str = "cf-container";
pub const SERVICE: &str = "service.compute.cf_container";
const VERSION: &str = "0.1.0";
const META_NAMESPACE: &str = "sandbox_meta";
const CONTAINER_TIMEOUT_MS: u64 = 300_000;
const TOOL_TIMEOUT_MS: u64 = 30_000;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ContainerSessionMeta {
    #[serde(default)]
    cwd: String,
    #[serde(default)]
    env: BTreeMap<String, String>,
}

pub struct ComputeCfContainerPlugin {
    env: Env,
    hub: StreamHub,
    ctx: Mutex<Option<Context>>,
}

impl ComputeCfContainerPlugin {
    pub fn new(env: Env, hub: StreamHub) -> Self {
        Self {
            env,
            hub,
            ctx: Mutex::new(None),
        }
    }

    fn context(&self) -> Result<Context, KernelError> {
        self.ctx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| {
                KernelError::plugin("not_mounted", "compute-cf-container is not mounted")
            })
    }
}

fn meta_key(session_id: &str) -> String {
    format!("cf_container_meta/{session_id}")
}

async fn load_meta(ctx: &Context, session_id: &str) -> Result<ContainerSessionMeta, KernelError> {
    let req = KvGetReq {
        namespace: META_NAMESPACE.to_owned(),
        key: meta_key(session_id),
    };
    let out = ctx
        .call_service(services::STORAGE, "kv_get", Payload::json(&req)?)
        .await?;
    let res: KvGetRes = out.parse_json()?;
    match res.value {
        Some(value) => serde_json::from_value(value)
            .map_err(|err| KernelError::Serialization(err.to_string())),
        None => Ok(ContainerSessionMeta::default()),
    }
}

async fn save_meta(
    ctx: &Context,
    session_id: &str,
    meta: &ContainerSessionMeta,
) -> Result<(), KernelError> {
    let value =
        serde_json::to_value(meta).map_err(|err| KernelError::Serialization(err.to_string()))?;
    let req = KvPutReq {
        namespace: META_NAMESPACE.to_owned(),
        key: meta_key(session_id),
        value,
    };
    let _ = ctx
        .call_service(services::STORAGE, "kv_put", Payload::json(&req)?)
        .await?;
    Ok(())
}

async fn delete_meta(ctx: &Context, session_id: &str) -> Result<(), KernelError> {
    let req = KvDeleteReq {
        namespace: META_NAMESPACE.to_owned(),
        key: meta_key(session_id),
    };
    let _ = ctx
        .call_service(services::STORAGE, "kv_delete", Payload::json(&req)?)
        .await?;
    Ok(())
}

async fn load_workspace_hydration(ctx: &Context, session_id: &str) -> Option<RepoHydration> {
    let payload = Payload::json(&json!({ "session_id": session_id })).ok()?;
    let out = ctx
        .call_service(services::WORKSPACE, "get_hydration", payload)
        .await
        .ok()?;
    out.parse_json::<Option<RepoHydration>>().ok().flatten()
}

fn provider_descriptor(env: &Env) -> ComputeProvider {
    let available = container_cf::has_container_binding(env);
    let admission = if available {
        ProviderAdmission::Open
    } else {
        ProviderAdmission::Unavailable
    };
    ComputeProvider {
        id: PROVIDER_ID.to_owned(),
        plugin_id: PLUGIN_ID.to_owned(),
        service: SERVICE.to_owned(),
        label: "Cloudflare Container".to_owned(),
        description: "Full Linux container on Cloudflare SandboxContainer".to_owned(),
        tier: ComputeTier::Container,
        priority: 80,
        admission,
        capabilities: container_capabilities(),
        compatible_targets: Vec::new(),
        status_detail: Some(if available {
            "SandboxContainer binding ready".to_owned()
        } else {
            "SandboxContainer binding unavailable".to_owned()
        }),
    }
}

pub async fn capacity_for_env(env: &Env, session_id: &str) -> ComputeCapacityRes {
    let admission = if container_cf::is_available(env, session_id).await {
        ProviderAdmission::Open
    } else {
        ProviderAdmission::Unavailable
    };
    ComputeCapacityRes {
        admission,
        available_slots: None,
        active_sessions: 0,
    }
}

async fn dispatch_method(
    ctx: &Context,
    env: &Env,
    hub: &StreamHub,
    method: &str,
    input: Payload,
) -> Result<Payload, KernelError> {
    match method {
        "ensure" => Payload::json(&ensure_session(ctx, env, input.parse_json()?).await?),
        "invoke_tool" => Payload::json(&invoke_tool(ctx, env, hub, input.parse_json()?).await?),
        "capacity" => capacity_call(env, input).await,
        "status" => {
            let req: ComputeSessionReq = input.parse_json()?;
            Payload::json(&container_cf::status(env, &req.session_id).await)
        }
        "sleep" => sleep_session(env, input.parse_json()?).await,
        "clear" => clear_session(ctx, env, input.parse_json()?).await,
        "import_workspace" => import_workspace(ctx, env, input.parse_json()?).await,
        "pull_changes" => {
            let _: ComputeSessionReq = input.parse_json()?;
            Payload::json(&PullChangesRes::default())
        }
        "git_status" => git_status(env, input.parse_json()?).await,
        "git_diff" => git_diff(env, input.parse_json()?).await,
        "changes" => raw_changes(env, input.parse_json()?).await,
        other => Err(KernelError::plugin("unknown_method", other)),
    }
}

async fn capacity_call(env: &Env, input: Payload) -> Result<Payload, KernelError> {
    let session_id = input
        .parse_json::<Value>()
        .ok()
        .and_then(|val| val.get("session_id").and_then(Value::as_str).map(str::to_owned))
        .filter(|sid| !sid.trim().is_empty())
        .unwrap_or_else(|| "_pool".to_owned());
    Payload::json(&capacity_for_env(env, &session_id).await)
}

async fn ensure_session(
    ctx: &Context,
    env: &Env,
    req: ComputeEnsureReq,
) -> Result<ComputeEnsureRes, KernelError> {
    if !container_cf::is_available(env, &req.session_id).await {
        return Err(KernelError::plugin(
            "compute_unavailable",
            "SANDBOX_CONTAINER is not available on this deployment",
        ));
    }
    let ready = container_cf::ensure_ready(env, &req.session_id)
        .await
        .map_err(container_err)?;
    if !ready.hydrated
        && let Some(hydration) = load_workspace_hydration(ctx, &req.session_id).await
    {
        container_cf::hydrate(env, &req.session_id, Some(&hydration), &BTreeMap::new(), &[])
            .await
            .map_err(container_err)?;
    }
    Ok(ComputeEnsureRes {
        session_id: req.session_id,
        provider_id: PROVIDER_ID.to_owned(),
        service: SERVICE.to_owned(),
        tier: ComputeTier::Container,
        generation: ready.generation,
        capabilities: container_capabilities(),
        detail: ready.status.detail,
    })
}

async fn sleep_session(env: &Env, req: ComputeSessionReq) -> Result<Payload, KernelError> {
    let info = container_cf::status_info(env, &req.session_id)
        .await
        .map_err(container_err)?;
    if !info.can_sleep {
        return Err(KernelError::plugin(
            "sleep_unsupported",
            "R2 persistence (NACHO_STORAGE) is required for durable container sleep",
        ));
    }
    let status = container_cf::sleep(env, &req.session_id)
        .await
        .map_err(container_err)?;
    Payload::json(&status)
}

async fn clear_session(
    ctx: &Context,
    env: &Env,
    req: ComputeSessionReq,
) -> Result<Payload, KernelError> {
    container_cf::reset(env, &req.session_id)
        .await
        .map_err(container_err)?;
    delete_meta(ctx, &req.session_id).await?;
    Payload::json(&Value::Null)
}

async fn import_workspace(
    ctx: &Context,
    env: &Env,
    req: WorkspaceImportReq,
) -> Result<Payload, KernelError> {
    let hydration = match req.hydration {
        Some(h) => Some(h),
        None => load_workspace_hydration(ctx, &req.session_id).await,
    };
    container_cf::hydrate(
        env,
        &req.session_id,
        hydration.as_ref(),
        &req.files,
        &req.deleted_files,
    )
    .await
    .map_err(container_err)?;
    let mut meta = load_meta(ctx, &req.session_id).await?;
    if let Some(cwd) = req.cwd {
        meta.cwd = cwd;
    }
    meta.env = req.env;
    save_meta(ctx, &req.session_id, &meta).await?;
    Payload::json(&Value::Null)
}

async fn git_status(env: &Env, req: ComputeSessionReq) -> Result<Payload, KernelError> {
    let changes = container_cf::fetch_changes(env, &req.session_id)
        .await
        .map_err(container_err)?;
    let status = changes
        .and_then(|val| val.get("status").cloned())
        .and_then(|val| serde_json::from_value::<GitStatusRes>(val).ok())
        .unwrap_or_default();
    Payload::json(&status)
}

async fn git_diff(env: &Env, req: RemoteGitDiffReq) -> Result<Payload, KernelError> {
    let Some(path) = req.path else {
        return Payload::json(&GitDiffRes::default());
    };
    let changes = container_cf::fetch_changes(env, &req.session_id)
        .await
        .map_err(container_err)?;
    let diff = changes
        .and_then(|val| val.get("diffs").and_then(|d| d.get(&path)).cloned())
        .and_then(|val| serde_json::from_value::<GitDiffRes>(val).ok())
        .unwrap_or_default();
    Payload::json(&diff)
}

async fn raw_changes(env: &Env, req: ComputeSessionReq) -> Result<Payload, KernelError> {
    let changes = container_cf::fetch_changes(env, &req.session_id)
        .await
        .map_err(container_err)?;
    let body = changes.unwrap_or_else(|| {
        json!({
            "source": "container_idle",
            "files": {},
            "deleted_files": [],
            "status": GitStatusRes::default(),
            "diffs": {}
        })
    });
    Payload::json(&body)
}

async fn invoke_tool(
    ctx: &Context,
    env: &Env,
    hub: &StreamHub,
    req: InvokeToolReq,
) -> Result<InvokeToolRes, KernelError> {
    match req.tool_name.as_str() {
        READ_FILE => read_file_tool(env, &req).await,
        WRITE_FILE => write_file_tool(env, &req).await,
        EDIT_FILE => edit_file_tool(env, &req).await,
        LIST_FILES => list_files_tool(env, &req).await,
        SEARCH_FILES => search_files_tool(env, &req).await,
        RUN_COMMAND => run_command_tool(ctx, env, hub, &req).await,
        CODE_EXEC => code_exec_tool(ctx, env, hub, &req).await,
        other => Err(KernelError::plugin(
            "unknown_tool",
            format!("tool {other} is not supported by {PROVIDER_ID}"),
        )),
    }
}

async fn read_container_file(env: &Env, session_id: &str, path: &str) -> Result<String, KernelError> {
    let quoted = shell_quote(path);
    let cmd = format!("cat -- {quoted}");
    let empty = BTreeMap::new();
    let params = ContainerExecParams {
        session_id,
        command: &cmd,
        cwd: "",
        timeout_ms: TOOL_TIMEOUT_MS,
        env_vars: &empty,
    };
    let res = container_cf::exec_sync(env, &params)
        .await
        .map_err(container_err)?;
    if res.exit_code != 0 {
        return Err(KernelError::plugin(
            "file_not_found",
            format!("file not found: {path}"),
        ));
    }
    Ok(res.stdout)
}

async fn read_file_tool(env: &Env, req: &InvokeToolReq) -> Result<InvokeToolRes, KernelError> {
    let args: ReadArgs = cf_tools::decode_args(&req.arguments)?;
    let content = read_container_file(env, &req.session_id, &args.path).await?;
    let total = content.lines().count() as u32;
    let sliced = cf_tools::slice_lines(&content, args.start_line, args.end_line);
    Ok(cf_tools::read_result(&args.path, sliced, total))
}

async fn write_file_tool(env: &Env, req: &InvokeToolReq) -> Result<InvokeToolRes, KernelError> {
    let args: WriteArgs = cf_tools::decode_args(&req.arguments)?;
    let previous = read_container_file(env, &req.session_id, &args.path)
        .await
        .unwrap_or_default();
    let (additions, deletions) = cf_tools::diff_counts(&previous, &args.content);
    let mut files = BTreeMap::new();
    files.insert(args.path.clone(), args.content.clone());
    container_cf::sync_files(env, &req.session_id, &files, &[])
        .await
        .map_err(container_err)?;
    Ok(cf_tools::write_result(
        &args.path,
        args.content.len(),
        additions,
        deletions,
    ))
}

async fn edit_file_tool(env: &Env, req: &InvokeToolReq) -> Result<InvokeToolRes, KernelError> {
    let args: EditArgs = cf_tools::decode_args(&req.arguments)?;
    if args.old_text.is_empty() {
        return Err(KernelError::plugin(
            "invalid_arguments",
            "old_text must not be empty",
        ));
    }
    let current = read_container_file(env, &req.session_id, &args.path).await?;
    let updated = cf_tools::apply_edit(&current, &args.old_text, &args.new_text)?;
    let (additions, deletions) = cf_tools::diff_counts(&args.old_text, &args.new_text);
    let mut files = BTreeMap::new();
    files.insert(args.path.clone(), updated);
    container_cf::sync_files(env, &req.session_id, &files, &[])
        .await
        .map_err(container_err)?;
    Ok(cf_tools::edit_result(&args.path, additions, deletions))
}

async fn list_files_tool(env: &Env, req: &InvokeToolReq) -> Result<InvokeToolRes, KernelError> {
    let args: ListArgs = cf_tools::decode_args(&req.arguments)?;
    let prefix = cf_tools::normalize_prefix(args.path.as_deref().unwrap_or_default());
    let target = if prefix.is_empty() { "." } else { &prefix };
    let cmd = format!(
        "find {} -maxdepth 4 -not -path '*/.git/*' -not -path '*/target/*' -not -path '*/node_modules/*' | sed 's|^\\./||' | sort | head -n 500",
        shell_quote(target)
    );
    let empty = BTreeMap::new();
    let params = ContainerExecParams {
        session_id: &req.session_id,
        command: &cmd,
        cwd: "",
        timeout_ms: TOOL_TIMEOUT_MS,
        env_vars: &empty,
    };
    let res = container_cf::exec_sync(env, &params)
        .await
        .map_err(container_err)?;
    let files: Vec<&str> = res
        .stdout
        .lines()
        .filter(|l| !l.is_empty() && *l != ".")
        .collect();
    Ok(InvokeToolRes {
        ok: true,
        summary: format!("Listed {} files under {target}", files.len()),
        output: files.join("\n"),
        file_path: None,
        additions: 0,
        deletions: 0,
        backend_used: Some(PROVIDER_ID.to_owned()),
        exit_code: None,
    })
}

async fn search_files_tool(env: &Env, req: &InvokeToolReq) -> Result<InvokeToolRes, KernelError> {
    let args: SearchArgs = cf_tools::decode_args(&req.arguments)?;
    let prefix = cf_tools::normalize_prefix(args.path.as_deref().unwrap_or_default());
    let target = if prefix.is_empty() { "." } else { &prefix };
    let cmd = format!(
        "grep -rnFi --exclude-dir=.git --exclude-dir=target --exclude-dir=node_modules -- {} {} | head -n 200",
        shell_quote(&args.query),
        shell_quote(target)
    );
    let empty = BTreeMap::new();
    let params = ContainerExecParams {
        session_id: &req.session_id,
        command: &cmd,
        cwd: "",
        timeout_ms: TOOL_TIMEOUT_MS,
        env_vars: &empty,
    };
    let res = container_cf::exec_sync(env, &params)
        .await
        .map_err(container_err)?;
    let hits = parse_grep_hits(&res.stdout);
    Ok(cf_tools::search_result(&args.query, &hits))
}

fn parse_grep_hits(stdout: &str) -> Vec<SearchHit> {
    let mut hits = Vec::new();
    for line in stdout.lines() {
        let mut parts = line.splitn(3, ':');
        let Some(raw_path) = parts.next() else {
            continue;
        };
        let Some(line_no) = parts.next().and_then(|n| n.parse::<u32>().ok()) else {
            continue;
        };
        let Some(text) = parts.next() else {
            continue;
        };
        hits.push(SearchHit {
            path: raw_path.trim_start_matches("./").to_owned(),
            line_no,
            line: text.to_owned(),
        });
    }
    hits
}

async fn run_command_tool(
    ctx: &Context,
    env: &Env,
    hub: &StreamHub,
    req: &InvokeToolReq,
) -> Result<InvokeToolRes, KernelError> {
    let args: RunArgs = cf_tools::decode_args(&req.arguments)?;
    let meta = load_meta(ctx, &req.session_id).await?;
    let params = ContainerExecParams {
        session_id: &req.session_id,
        command: &args.command,
        cwd: &meta.cwd,
        timeout_ms: args.timeout_ms.unwrap_or(CONTAINER_TIMEOUT_MS),
        env_vars: &meta.env,
    };
    let res = container_cf::exec_command_streaming(env, hub, &params)
        .await
        .map_err(container_err)?;
    Ok(cf_tools::exec_tool_result(
        &res,
        args.description.as_deref(),
        "Command",
    ))
}

async fn code_exec_tool(
    ctx: &Context,
    env: &Env,
    hub: &StreamHub,
    req: &InvokeToolReq,
) -> Result<InvokeToolRes, KernelError> {
    let args: CodeArgs = cf_tools::decode_args(&req.arguments)?;
    let lang = args.language.as_deref().unwrap_or("js");
    let command = build_code_command(lang, &args.code);
    let meta = load_meta(ctx, &req.session_id).await?;
    let params = ContainerExecParams {
        session_id: &req.session_id,
        command: &command,
        cwd: &meta.cwd,
        timeout_ms: args.timeout_ms.unwrap_or(CONTAINER_TIMEOUT_MS),
        env_vars: &meta.env,
    };
    let res = container_cf::exec_command_streaming(env, hub, &params)
        .await
        .map_err(container_err)?;
    Ok(cf_tools::exec_tool_result(
        &res,
        args.description.as_deref(),
        "Code",
    ))
}

fn container_err(message: String) -> KernelError {
    KernelError::plugin("cf_container", message)
}

impl PluginInstance for ComputeCfContainerPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: PLUGIN_ID.to_owned(),
            version: VERSION.to_owned(),
            provides: vec![SERVICE.to_owned()],
            requires: vec![services::COMPUTE.to_owned(), services::STORAGE.to_owned()],
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(SERVICE)?;
            let req = RegisterComputeProviderReq {
                provider: provider_descriptor(&self.env),
            };
            let _ = ctx
                .call_service(services::COMPUTE, "register", Payload::json(&req)?)
                .await?;
            *self.ctx.lock().unwrap_or_else(|e| e.into_inner()) = Some(ctx);
            Ok(())
        })
    }

    fn unmount<'a>(&'a self) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let ctx = self.ctx.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(ctx) = ctx {
                let req = UnregisterComputeProviderReq {
                    id: PROVIDER_ID.to_owned(),
                };
                if let Ok(payload) = Payload::json(&req) {
                    let _ = ctx
                        .call_service(services::COMPUTE, "unregister", payload)
                        .await;
                }
            }
            Ok(())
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
                return Err(KernelError::plugin(
                    "unknown_method",
                    format!("unsupported call {service}.{method}"),
                ));
            }
            let ctx = self.context()?;
            dispatch_method(&ctx, &self.env, &self.hub, method, input).await
        })
    }
}
