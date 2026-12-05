use std::collections::BTreeMap;
use std::sync::Mutex;

use nacho_contracts::compute::{
    ComputeCapability, ComputeCapacityRes, ComputeEnsureReq, ComputeEnsureRes, ComputeProvider,
    ComputeSessionReq, ComputeTier, ProviderAdmission, PullChangesRes, RegisterComputeProviderReq,
    RemoteGitDiffReq, UnregisterComputeProviderReq, WorkspaceImportReq,
};
use nacho_contracts::projects::{GitDiffRes, GitStatusRes, SearchHit};
use nacho_contracts::services;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes};
use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};
use serde_json::{Value, json};
use worker::Env;

use crate::cf_tools::{
    self, CODE_EXEC, CodeArgs, EDIT_FILE, EditArgs, LIST_FILES, ListArgs, READ_FILE, RUN_COMMAND,
    ReadArgs, RunArgs, SEARCH_FILES, SearchArgs, WRITE_FILE, WriteArgs,
};
use crate::container_cf::{self, ContainerExecParams};
use crate::stream_cf::StreamHub;

pub const PLUGIN_ID: &str = "nacho.cf.compute-container";
pub const PROVIDER_ID: &str = "cf-container";
pub const SERVICE: &str = "service.compute.cf_container";
const VERSION: &str = "0.1.0";
const CONTAINER_TIMEOUT_MS: u64 = 300_000;
const TOOL_TIMEOUT_MS: u64 = 30_000;

#[derive(Default)]
pub struct ContainerSessionState {
    pub cwd: String,
    pub env: BTreeMap<String, String>,
}

pub struct ComputeCfContainerPlugin {
    env: Env,
    hub: StreamHub,
    ctx: Mutex<Option<Context>>,
    sessions: Mutex<BTreeMap<String, ContainerSessionState>>,
}

impl ComputeCfContainerPlugin {
    pub fn new(env: Env, hub: StreamHub) -> Self {
        Self {
            env,
            hub,
            ctx: Mutex::new(None),
            sessions: Mutex::new(BTreeMap::new()),
        }
    }
}

pub fn container_capabilities() -> Vec<ComputeCapability> {
    vec![
        ComputeCapability::WorkspaceFiles,
        ComputeCapability::Shell,
        ComputeCapability::CodeExec,
        ComputeCapability::Hydrate,
        ComputeCapability::Changes,
        ComputeCapability::Sleep,
        ComputeCapability::ExecStream,
    ]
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

pub async fn dispatch_method(
    env: &Env,
    hub: &StreamHub,
    sessions: Option<&Mutex<BTreeMap<String, ContainerSessionState>>>,
    method: &str,
    input: Payload,
) -> Result<Payload, KernelError> {
    match method {
        "ensure" => Payload::json(&ensure_session(env, input.parse_json()?).await?),
        "invoke_tool" => {
            Payload::json(&invoke_tool(env, hub, sessions, input.parse_json()?).await?)
        }
        "capacity" => Payload::json(&capacity_res(env, sessions)),
        "status" => {
            let req: ComputeSessionReq = input.parse_json()?;
            Payload::json(&container_cf::status(env, &req.session_id).await)
        }
        "sleep" => {
            let req: ComputeSessionReq = input.parse_json()?;
            let status = container_cf::sleep(env, &req.session_id)
                .await
                .map_err(container_err)?;
            Payload::json(&status)
        }
        "clear" => clear_session(env, sessions, input.parse_json()?).await,
        "import_workspace" => import_workspace(env, sessions, input.parse_json()?).await,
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

fn capacity_res(
    env: &Env,
    sessions: Option<&Mutex<BTreeMap<String, ContainerSessionState>>>,
) -> ComputeCapacityRes {
    let admission = if container_cf::has_container_binding(env) {
        ProviderAdmission::Open
    } else {
        ProviderAdmission::Unavailable
    };
    let active = sessions.map_or(0, |s| s.lock().unwrap_or_else(|e| e.into_inner()).len() as u32);
    ComputeCapacityRes {
        admission,
        available_slots: None,
        active_sessions: active,
    }
}

async fn ensure_session(env: &Env, req: ComputeEnsureReq) -> Result<ComputeEnsureRes, KernelError> {
    if !container_cf::has_container_binding(env) {
        return Err(KernelError::plugin(
            "compute_unavailable",
            "SANDBOX_CONTAINER binding is not configured",
        ));
    }
    let status = container_cf::ensure_ready(env, &req.session_id)
        .await
        .map_err(container_err)?;
    Ok(ComputeEnsureRes {
        session_id: req.session_id.clone(),
        provider_id: PROVIDER_ID.to_owned(),
        service: SERVICE.to_owned(),
        tier: ComputeTier::Container,
        generation: Some(format!("{PROVIDER_ID}:{}", req.session_id)),
        capabilities: container_capabilities(),
        detail: status.detail,
    })
}

async fn clear_session(
    env: &Env,
    sessions: Option<&Mutex<BTreeMap<String, ContainerSessionState>>>,
    req: ComputeSessionReq,
) -> Result<Payload, KernelError> {
    if let Some(map) = sessions {
        map.lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&req.session_id);
    }
    container_cf::reset(env, &req.session_id)
        .await
        .map_err(container_err)?;
    Payload::json(&Value::Null)
}

async fn import_workspace(
    env: &Env,
    sessions: Option<&Mutex<BTreeMap<String, ContainerSessionState>>>,
    req: WorkspaceImportReq,
) -> Result<Payload, KernelError> {
    container_cf::import_workspace(env, &req.session_id, &req.files, &req.deleted_files)
        .await
        .map_err(container_err)?;
    if let Some(map) = sessions {
        let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.entry(req.session_id).or_default();
        if let Some(cwd) = req.cwd {
            entry.cwd = cwd;
        }
        entry.env = req.env;
    }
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
    env: &Env,
    hub: &StreamHub,
    sessions: Option<&Mutex<BTreeMap<String, ContainerSessionState>>>,
    req: InvokeToolReq,
) -> Result<InvokeToolRes, KernelError> {
    match req.tool_name.as_str() {
        READ_FILE => read_file_tool(env, &req).await,
        WRITE_FILE => write_file_tool(env, &req).await,
        EDIT_FILE => edit_file_tool(env, &req).await,
        LIST_FILES => list_files_tool(env, &req).await,
        SEARCH_FILES => search_files_tool(env, &req).await,
        RUN_COMMAND => run_command_tool(env, hub, sessions, &req).await,
        CODE_EXEC => code_exec_tool(env, hub, sessions, &req).await,
        other => Err(KernelError::plugin(
            "unknown_tool",
            format!("tool {other} is not supported by {PROVIDER_ID}"),
        )),
    }
}

fn session_ctx(
    sessions: Option<&Mutex<BTreeMap<String, ContainerSessionState>>>,
    session_id: &str,
) -> (String, BTreeMap<String, String>) {
    let Some(map) = sessions else {
        return (String::new(), BTreeMap::new());
    };
    let guard = map.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .get(session_id)
        .map(|s| (s.cwd.clone(), s.env.clone()))
        .unwrap_or_default()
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
    env: &Env,
    hub: &StreamHub,
    sessions: Option<&Mutex<BTreeMap<String, ContainerSessionState>>>,
    req: &InvokeToolReq,
) -> Result<InvokeToolRes, KernelError> {
    let args: RunArgs = cf_tools::decode_args(&req.arguments)?;
    let (cwd, env_vars) = session_ctx(sessions, &req.session_id);
    let params = ContainerExecParams {
        session_id: &req.session_id,
        command: &args.command,
        cwd: &cwd,
        timeout_ms: args.timeout_ms.unwrap_or(CONTAINER_TIMEOUT_MS),
        env_vars: &env_vars,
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
    env: &Env,
    hub: &StreamHub,
    sessions: Option<&Mutex<BTreeMap<String, ContainerSessionState>>>,
    req: &InvokeToolReq,
) -> Result<InvokeToolRes, KernelError> {
    let args: CodeArgs = cf_tools::decode_args(&req.arguments)?;
    let lang = args.language.as_deref().unwrap_or("js");
    let command = build_code_command(lang, &args.code);
    let (cwd, env_vars) = session_ctx(sessions, &req.session_id);
    let params = ContainerExecParams {
        session_id: &req.session_id,
        command: &command,
        cwd: &cwd,
        timeout_ms: args.timeout_ms.unwrap_or(CONTAINER_TIMEOUT_MS),
        env_vars: &env_vars,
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

fn build_code_command(lang: &str, code: &str) -> String {
    if cf_tools::is_shell_lang(lang) {
        return code.to_owned();
    }
    if cf_tools::is_js_lang(lang) {
        return format!("node -e {}", shell_quote(code));
    }
    if matches!(lang.trim().to_ascii_lowercase().as_str(), "py" | "python" | "python3") {
        return format!("python3 -c {}", shell_quote(code));
    }
    code.to_owned()
}

fn shell_quote(raw: &str) -> String {
    format!("'{}'", raw.replace('\'', "'\\''"))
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
            requires: vec![services::COMPUTE.to_owned()],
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
            dispatch_method(&self.env, &self.hub, Some(&self.sessions), method, input).await
        })
    }
}
