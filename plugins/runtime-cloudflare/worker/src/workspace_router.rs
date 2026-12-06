use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use nacho_codemode::CodeModeNativePlugin;
use nacho_contracts::compute::ComputeSessionReq;
use nacho_contracts::exec::{
    CodeModeRunReq, CodeModeRunRes, ExecBackendHint, ExecRequest, ExecResult, RepoHydration,
};
use nacho_contracts::services;
use nacho_contracts::workspace::{
    DeleteFileReq, ListFilesReq, ListFilesRes, ReadFileReq, ReadFileRes, SnapshotReq, SnapshotRes,
    WriteFileReq,
};
use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};
use serde_json::{Value, json};

use crate::compute_ops::{self, WorkspaceOwner};
use crate::shell::{self, ShellRunOutcome};

const PLUGIN_ID: &str = "nacho.cf.sandbox";
const VERSION: &str = "0.1.0";
const ISOLATE_TIMEOUT_MS: u64 = 15_000;
const AUTO_TIMEOUT_MS: u64 = 180_000;
const DEFAULT_CONTAINER_TIMEOUT_MS: u64 = 180_000;
const MAX_TIMEOUT_MS: u64 = 600_000;
const NEEDS_CONTAINER_CODE: &str = "needs_container";

pub trait SandboxBackend: Send + Sync + 'static {
    fn read_file<'a>(
        &'a self,
        session_id: &'a str,
        path: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, KernelError>>;

    fn write_file<'a>(
        &'a self,
        session_id: &'a str,
        path: &'a str,
        content: &'a str,
    ) -> BoxFuture<'a, Result<(), KernelError>>;

    fn delete_file<'a>(
        &'a self,
        session_id: &'a str,
        path: &'a str,
    ) -> BoxFuture<'a, Result<(), KernelError>>;

    fn list_files<'a>(
        &'a self,
        session_id: &'a str,
        prefix: &'a str,
    ) -> BoxFuture<'a, Result<Vec<String>, KernelError>>;

    fn file_sizes<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFuture<'a, Result<BTreeMap<String, u64>, KernelError>>;

    fn snapshot<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFuture<'a, Result<BTreeMap<String, String>, KernelError>>;

    fn promote_checkout<'a>(
        &'a self,
        session_id: &'a str,
        files: BTreeMap<String, String>,
        hydration: Option<RepoHydration>,
        reset_gen: u64,
    ) -> BoxFuture<'a, Result<(), KernelError>>;

    fn has_container_binding(&self) -> bool;

    fn is_container_available<'a>(&'a self, session_id: &'a str) -> BoxFuture<'a, bool>;

    fn exec_container<'a>(
        &'a self,
        req: &'a ExecRequest,
    ) -> BoxFuture<'a, Result<ExecResult, KernelError>>;

    fn exec_isolate_js<'a>(
        &'a self,
        req: ExecRequest,
    ) -> BoxFuture<'a, Result<ExecResult, KernelError>>;

    fn session_shell_ctx(&self, session_id: &str) -> (String, BTreeMap<String, String>);

    fn save_session_shell_ctx(
        &self,
        session_id: &str,
        requested_cwd: Option<&str>,
        outcome: &ShellRunOutcome,
    );
}

impl<B: SandboxBackend> SandboxBackend for Arc<B> {
    fn read_file<'a>(
        &'a self,
        session_id: &'a str,
        path: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, KernelError>> {
        (**self).read_file(session_id, path)
    }

    fn write_file<'a>(
        &'a self,
        session_id: &'a str,
        path: &'a str,
        content: &'a str,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        (**self).write_file(session_id, path, content)
    }

    fn delete_file<'a>(
        &'a self,
        session_id: &'a str,
        path: &'a str,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        (**self).delete_file(session_id, path)
    }

    fn list_files<'a>(
        &'a self,
        session_id: &'a str,
        prefix: &'a str,
    ) -> BoxFuture<'a, Result<Vec<String>, KernelError>> {
        (**self).list_files(session_id, prefix)
    }

    fn file_sizes<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFuture<'a, Result<BTreeMap<String, u64>, KernelError>> {
        (**self).file_sizes(session_id)
    }

    fn snapshot<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFuture<'a, Result<BTreeMap<String, String>, KernelError>> {
        (**self).snapshot(session_id)
    }

    fn promote_checkout<'a>(
        &'a self,
        session_id: &'a str,
        files: BTreeMap<String, String>,
        hydration: Option<RepoHydration>,
        reset_gen: u64,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        (**self).promote_checkout(session_id, files, hydration, reset_gen)
    }

    fn has_container_binding(&self) -> bool {
        (**self).has_container_binding()
    }

    fn is_container_available<'a>(&'a self, session_id: &'a str) -> BoxFuture<'a, bool> {
        (**self).is_container_available(session_id)
    }

    fn exec_container<'a>(
        &'a self,
        req: &'a ExecRequest,
    ) -> BoxFuture<'a, Result<ExecResult, KernelError>> {
        (**self).exec_container(req)
    }

    fn exec_isolate_js<'a>(
        &'a self,
        req: ExecRequest,
    ) -> BoxFuture<'a, Result<ExecResult, KernelError>> {
        (**self).exec_isolate_js(req)
    }

    fn session_shell_ctx(&self, session_id: &str) -> (String, BTreeMap<String, String>) {
        (**self).session_shell_ctx(session_id)
    }

    fn save_session_shell_ctx(
        &self,
        session_id: &str,
        requested_cwd: Option<&str>,
        outcome: &ShellRunOutcome,
    ) {
        (**self).save_session_shell_ctx(session_id, requested_cwd, outcome);
    }
}

pub struct CfSandboxPlugin<B: SandboxBackend> {
    inner: CodeModeNativePlugin,
    backend: B,
    ctx: Mutex<Option<Context>>,
}

impl<B: SandboxBackend> CfSandboxPlugin<B> {
    pub fn new(backend: B) -> Self {
        Self {
            inner: CodeModeNativePlugin::new(),
            backend,
            ctx: Mutex::new(None),
        }
    }

    fn context(&self) -> Result<Context, KernelError> {
        self.ctx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| KernelError::plugin("not_mounted", "cf sandbox is not mounted"))
    }

    async fn run_promotion_handoff(
        &self,
        session_id: &str,
        reset_gen: u64,
    ) -> Result<(), KernelError> {
        let snap_req = Payload::json(&SnapshotReq {
            session_id: session_id.to_owned(),
        })?;
        let snap: SnapshotRes = self
            .inner
            .invoke_service(services::WORKSPACE, "snapshot", snap_req)
            .await?
            .parse_json()?;
        let hyd_req = Payload::json(&SnapshotReq {
            session_id: session_id.to_owned(),
        })?;
        let hydration: Option<RepoHydration> = self
            .inner
            .invoke_service(services::WORKSPACE, "get_hydration", hyd_req)
            .await?
            .parse_json()?;
        self.backend
            .promote_checkout(session_id, snap.files, hydration, reset_gen)
            .await
    }

    async fn clear_inner_vfs(&self, session_id: &str) -> Result<(), KernelError> {
        let snap_req = SnapshotReq {
            session_id: session_id.to_owned(),
        };
        let snap: SnapshotRes = self
            .inner
            .invoke_service(services::WORKSPACE, "snapshot", Payload::json(&snap_req)?)
            .await?
            .parse_json()?;
        for path in snap.files.keys() {
            let _ = self
                .inner
                .invoke_service(
                    services::WORKSPACE,
                    "delete_file",
                    Payload::json(&DeleteFileReq {
                        session_id: session_id.to_owned(),
                        path: path.clone(),
                    })?,
                )
                .await?;
        }
        let _ = self
            .inner
            .invoke_service(
                services::WORKSPACE,
                "clear_hydration",
                Payload::json(&snap_req)?,
            )
            .await?;
        Ok(())
    }

    async fn promote_reset_gen(&self, ctx: &Context, session_id: &str) -> Result<Option<u64>, KernelError> {
        let mut initial = compute_ops::workspace_owner(ctx, session_id).await?;
        if matches!(initial, WorkspaceOwner::Resetting { .. }) {
            initial = compute_ops::wait_for_reset_settle(ctx, session_id).await?;
            if matches!(initial, WorkspaceOwner::Resetting { .. }) {
                return Err(compute_ops::workspace_resetting_err());
            }
        }
        match initial {
            WorkspaceOwner::Container { .. } => Ok(None),
            WorkspaceOwner::Promoting { since, .. } if !compute_ops::is_promotion_stale(since) => {
                match compute_ops::wait_for_promotion_settle(ctx, session_id).await? {
                    WorkspaceOwner::Container { .. } => Ok(None),
                    WorkspaceOwner::Resetting { .. } => Err(compute_ops::workspace_resetting_err()),
                    WorkspaceOwner::Promoting { since: s, .. }
                        if !compute_ops::is_promotion_stale(s) =>
                    {
                        Err(compute_ops::promotion_in_progress_err())
                    }
                    other => Ok(Some(other.reset_gen())),
                }
            }
            WorkspaceOwner::Resetting { .. } => Err(compute_ops::workspace_resetting_err()),
            other => Ok(Some(other.reset_gen())),
        }
    }

    async fn promote(&self, ctx: &Context, session_id: &str) -> Result<(), KernelError> {
        if !self.backend.has_container_binding() {
            return Err(KernelError::plugin(
                "compute_unavailable",
                "Cloudflare container binding is not configured",
            ));
        }
        let Some(reset_gen) = self.promote_reset_gen(ctx, session_id).await? else {
            return Ok(());
        };
        let claimed_since = compute_ops::now_ms();
        let promoting = WorkspaceOwner::Promoting {
            since: claimed_since,
            reset_gen,
        };
        compute_ops::set_workspace_owner(ctx, session_id, promoting).await?;
        self.run_promotion_handoff(session_id, reset_gen).await?;
        match compute_ops::workspace_owner(ctx, session_id).await? {
            WorkspaceOwner::Promoting {
                since,
                reset_gen: current_gen,
            } if since == claimed_since && current_gen == reset_gen => {
                compute_ops::set_workspace_owner(
                    ctx,
                    session_id,
                    WorkspaceOwner::Container { reset_gen },
                )
                .await
            }
            WorkspaceOwner::Container { .. } => Ok(()),
            WorkspaceOwner::Resetting { .. } => Err(compute_ops::workspace_reset_err()),
            WorkspaceOwner::Promoting { .. } | WorkspaceOwner::Vfs { .. } => {
                Err(compute_ops::promotion_in_progress_err())
            }
        }
    }
}

fn is_shell(language: &str) -> bool {
    matches!(
        language.trim().to_ascii_lowercase().as_str(),
        "shell" | "sh" | "bash" | "zsh"
    )
}

fn error_exec_result(stderr: String, backend: &str) -> ExecResult {
    ExecResult {
        stdout: String::new(),
        stderr,
        exit_code: 1,
        file_changes: BTreeMap::new(),
        deleted_files: Vec::new(),
        backend_used: backend.to_owned(),
    }
}

fn missing_cmd_result(missing: &str) -> ExecResult {
    ExecResult {
        stdout: String::new(),
        stderr: format!(
            "cf-shell: {missing}: requires full Linux container (not yet attached to this Worker). Available in zero-container isolate: ls, cd, pwd, find, cat, head, tail, wc, grep, sed, awk, jq, sort, uniq, cut, tr, diff, xargs, test, printf, basename, dirname, realpath, stat, touch, rm, cp, mv, mkdir, echo, tee, seq, export, env, curl; or use code_exec with JavaScript."
        ),
        exit_code: 127,
        file_changes: BTreeMap::new(),
        deleted_files: Vec::new(),
        backend_used: "cf-shell".to_owned(),
    }
}

fn extract_session_id(input: &Payload) -> Option<String> {
    let val: Value = input.parse_json().ok()?;
    val.get("session_id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
}

async fn dispatch_promoted_workspace<B: SandboxBackend>(
    plugin: &CfSandboxPlugin<B>,
    method: &str,
    input: Payload,
) -> Result<Payload, KernelError> {
    match method {
        "read_file" => {
            let req: ReadFileReq = input.parse_json()?;
            let content = plugin.backend.read_file(&req.session_id, &req.path).await?;
            Payload::json(&ReadFileRes { content })
        }
        "write_file" => {
            let req: WriteFileReq = input.parse_json()?;
            plugin
                .backend
                .write_file(&req.session_id, &req.path, &req.content)
                .await?;
            Payload::json(&Value::Null)
        }
        "delete_file" => {
            let req: DeleteFileReq = input.parse_json()?;
            plugin
                .backend
                .delete_file(&req.session_id, &req.path)
                .await?;
            Payload::json(&Value::Null)
        }
        "list_files" => {
            let req: ListFilesReq = input.parse_json()?;
            let files = plugin
                .backend
                .list_files(&req.session_id, &req.prefix)
                .await?;
            Payload::json(&ListFilesRes { files })
        }
        "snapshot" => {
            let req: SnapshotReq = input.parse_json()?;
            let files = plugin.backend.snapshot(&req.session_id).await?;
            Payload::json(&SnapshotRes { files })
        }
        "file_sizes" => {
            let req: SnapshotReq = input.parse_json()?;
            let sizes = plugin.backend.file_sizes(&req.session_id).await?;
            Payload::json(&json!({ "files": sizes }))
        }
        "set_hydration" | "get_hydration" | "clear_hydration" => {
            plugin
                .inner
                .invoke_service(services::WORKSPACE, method, input)
                .await
        }
        other => Err(KernelError::plugin("unknown_method", other)),
    }
}

async fn run_promoted_codemode<B: SandboxBackend>(
    plugin: &CfSandboxPlugin<B>,
    req: CodeModeRunReq,
) -> Result<Payload, KernelError> {
    if compute_ops::is_javascript_language(&req.language) {
        return Err(compute_ops::js_unavailable_after_promotion_err());
    }
    let exec_req = ExecRequest {
        session_id: req.session_id,
        code: req.code,
        language: req.language,
        workspace_files: BTreeMap::new(),
        backend: ExecBackendHint::Container,
        timeout_ms: req.timeout_ms.unwrap_or(DEFAULT_CONTAINER_TIMEOUT_MS),
        cwd: req.cwd,
        hydration: None,
    };
    let result = plugin.backend.exec_container(&exec_req).await?;
    Payload::json(&CodeModeRunRes {
        stdout: result.stdout,
        stderr: result.stderr,
        exit_code: result.exit_code,
        files_modified: result.file_changes.into_keys().collect(),
        files_deleted: result.deleted_files,
        backend_used: result.backend_used,
    })
}

fn is_needs_container_err(err: &KernelError) -> bool {
    match err {
        KernelError::Plugin { code, message } => {
            code == NEEDS_CONTAINER_CODE
                || (code == "kernel" && message.contains("[needs_container]"))
        }
        _ => false,
    }
}

fn effective_isolate_timeout_ms(backend: ExecBackendHint, requested: Option<u64>) -> u64 {
    let default_ms = match backend {
        ExecBackendHint::Isolate | ExecBackendHint::LocalWasm => ISOLATE_TIMEOUT_MS,
        ExecBackendHint::Container => DEFAULT_CONTAINER_TIMEOUT_MS,
        ExecBackendHint::Auto => AUTO_TIMEOUT_MS,
    };
    requested.unwrap_or(default_ms).clamp(1_000, MAX_TIMEOUT_MS)
}

async fn resolve_settled_owner<B: SandboxBackend>(
    plugin: &CfSandboxPlugin<B>,
    ctx: &Context,
    session_id: &str,
) -> Result<WorkspaceOwner, KernelError> {
    let owner = match compute_ops::workspace_owner(ctx, session_id).await? {
        WorkspaceOwner::Promoting { .. } => {
            compute_ops::wait_for_promotion_settle(ctx, session_id).await?
        }
        WorkspaceOwner::Resetting { .. } => {
            compute_ops::wait_for_reset_settle(ctx, session_id).await?
        }
        other => other,
    };
    if let WorkspaceOwner::Promoting { since, .. } = owner
        && compute_ops::is_promotion_stale(since)
    {
        plugin.promote(ctx, session_id).await?;
        return compute_ops::workspace_owner(ctx, session_id).await;
    }
    Ok(owner)
}

async fn commit_isolate_changes<B: SandboxBackend>(
    plugin: &CfSandboxPlugin<B>,
    session_id: &str,
    changes: BTreeMap<String, String>,
    deleted: Vec<String>,
) -> Result<(Vec<String>, Vec<String>), KernelError> {
    let mut modified_paths = Vec::with_capacity(changes.len());
    for (path, content) in changes {
        let req = WriteFileReq {
            session_id: session_id.to_owned(),
            path: path.clone(),
            content,
        };
        let _ = plugin
            .inner
            .invoke_service(services::WORKSPACE, "write_file", Payload::json(&req)?)
            .await?;
        modified_paths.push(path);
    }
    let mut deleted_paths = Vec::with_capacity(deleted.len());
    for path in deleted {
        let req = DeleteFileReq {
            session_id: session_id.to_owned(),
            path: path.clone(),
        };
        let _ = plugin
            .inner
            .invoke_service(services::WORKSPACE, "delete_file", Payload::json(&req)?)
            .await?;
        deleted_paths.push(path);
    }
    Ok((modified_paths, deleted_paths))
}

async fn run_isolate_exec<B: SandboxBackend>(
    plugin: &CfSandboxPlugin<B>,
    req: ExecRequest,
) -> Result<ExecResult, KernelError> {
    if is_shell(&req.language) {
        run_isolate_shell(plugin, req).await
    } else if compute_ops::is_javascript_language(&req.language) {
        plugin.backend.exec_isolate_js(req).await
    } else {
        let lang = req.language;
        Ok(error_exec_result(
            format!(
                "Cloudflare sandbox runs JavaScript (language: \"js\") via code_exec or POSIX shell commands via run_command. Unsupported language: {lang}"
            ),
            "cf-isolate",
        ))
    }
}

async fn ensure_vfs_commit_owner(
    ctx: &Context,
    session_id: &str,
    captured_reset_gen: u64,
) -> Result<(), KernelError> {
    match compute_ops::workspace_owner(ctx, session_id).await? {
        WorkspaceOwner::Vfs { reset_gen } if reset_gen == captured_reset_gen => Ok(()),
        WorkspaceOwner::Vfs { .. } | WorkspaceOwner::Resetting { .. } => {
            Err(compute_ops::workspace_reset_err())
        }
        WorkspaceOwner::Promoting { .. } | WorkspaceOwner::Container { .. } => {
            Err(compute_ops::promotion_in_progress_err())
        }
    }
}

async fn run_isolate_codemode<B: SandboxBackend>(
    plugin: &CfSandboxPlugin<B>,
    ctx: &Context,
    req: CodeModeRunReq,
    captured_reset_gen: u64,
) -> Result<Payload, KernelError> {
    let snap_req = SnapshotReq {
        session_id: req.session_id.clone(),
    };
    let snap: SnapshotRes = plugin
        .inner
        .invoke_service(services::WORKSPACE, "snapshot", Payload::json(&snap_req)?)
        .await?
        .parse_json()?;
    let hydration: Option<RepoHydration> = plugin
        .inner
        .invoke_service(
            services::WORKSPACE,
            "get_hydration",
            Payload::json(&snap_req)?,
        )
        .await?
        .parse_json()?;
    let exec_req = ExecRequest {
        session_id: req.session_id.clone(),
        code: req.code.clone(),
        language: req.language.clone(),
        workspace_files: snap.files,
        backend: req.backend,
        timeout_ms: effective_isolate_timeout_ms(req.backend, req.timeout_ms),
        cwd: req.cwd.clone(),
        hydration,
    };
    let result = match run_isolate_exec(plugin, exec_req).await {
        Ok(out) => out,
        Err(err) if is_needs_container_err(&err) => {
            plugin.promote(ctx, &req.session_id).await?;
            return run_promoted_codemode(plugin, req).await;
        }
        Err(err) => return Err(err),
    };
    ensure_vfs_commit_owner(ctx, &req.session_id, captured_reset_gen).await?;
    let (files_modified, files_deleted) = commit_isolate_changes(
        plugin,
        &req.session_id,
        result.file_changes,
        result.deleted_files,
    )
    .await?;
    Payload::json(&CodeModeRunRes {
        stdout: result.stdout,
        stderr: result.stderr,
        exit_code: result.exit_code,
        files_modified,
        files_deleted,
        backend_used: result.backend_used,
    })
}

async fn dispatch_codemode_run<B: SandboxBackend>(
    plugin: &CfSandboxPlugin<B>,
    ctx: &Context,
    input: Payload,
) -> Result<Payload, KernelError> {
    let req: CodeModeRunReq = input.parse_json()?;
    if compute_ops::is_javascript_language(&req.language)
        && req.backend == ExecBackendHint::Container
    {
        return Err(compute_ops::js_unavailable_after_promotion_err());
    }
    match resolve_settled_owner(plugin, ctx, &req.session_id).await? {
        WorkspaceOwner::Container { .. } => run_promoted_codemode(plugin, req).await,
        WorkspaceOwner::Promoting { .. } => Err(compute_ops::promotion_in_progress_err()),
        WorkspaceOwner::Resetting { .. } => Err(compute_ops::workspace_resetting_err()),
        WorkspaceOwner::Vfs { reset_gen } => {
            if req.backend == ExecBackendHint::Container {
                plugin.promote(ctx, &req.session_id).await?;
                return run_promoted_codemode(plugin, req).await;
            }
            run_isolate_codemode(plugin, ctx, req, reset_gen).await
        }
    }
}

async fn run_isolate_shell<B: SandboxBackend>(
    plugin: &CfSandboxPlugin<B>,
    req: ExecRequest,
) -> Result<ExecResult, KernelError> {
    if req.backend == ExecBackendHint::Auto
        && let Some(missing) = shell::command_needs_container(&req.code)
    {
        if plugin.backend.is_container_available(&req.session_id).await {
            return Err(KernelError::plugin(NEEDS_CONTAINER_CODE, missing));
        }
        return Ok(missing_cmd_result(&missing));
    }
    let (session_cwd, env_vars) = plugin.backend.session_shell_ctx(&req.session_id);
    let cwd = match compute_ops::resolve_isolate_cwd(
        &session_cwd,
        req.cwd.as_deref(),
        &req.workspace_files,
    ) {
        Ok(cwd) => cwd,
        Err(err) => return Ok(error_exec_result(err, "cf-shell")),
    };
    let abort_on_missing = req.backend == ExecBackendHint::Auto;
    let outcome = shell::run_stateful(&req, cwd, env_vars, abort_on_missing).await;
    if let Some(missing) = outcome.missing_command.as_deref()
        && req.backend == ExecBackendHint::Auto
        && plugin.backend.is_container_available(&req.session_id).await
    {
        return Err(KernelError::plugin(NEEDS_CONTAINER_CODE, missing));
    }
    plugin
        .backend
        .save_session_shell_ctx(&req.session_id, req.cwd.as_deref(), &outcome);
    Ok(outcome.result)
}

async fn dispatch_exec<B: SandboxBackend>(
    plugin: &CfSandboxPlugin<B>,
    ctx: &Context,
    method: &str,
    input: Payload,
) -> Result<Payload, KernelError> {
    if method != "exec" {
        return Err(KernelError::plugin("unknown_method", method));
    }
    let req: ExecRequest = input.parse_json()?;
    if compute_ops::is_javascript_language(&req.language)
        && req.backend == ExecBackendHint::Container
    {
        return Err(compute_ops::js_unavailable_after_promotion_err());
    }
    let result = match resolve_settled_owner(plugin, ctx, &req.session_id).await? {
        WorkspaceOwner::Container { .. } => {
            if compute_ops::is_javascript_language(&req.language) {
                return Err(compute_ops::js_unavailable_after_promotion_err());
            }
            plugin.backend.exec_container(&req).await?
        }
        WorkspaceOwner::Promoting { .. } => {
            return Err(compute_ops::promotion_in_progress_err());
        }
        WorkspaceOwner::Resetting { .. } => {
            return Err(compute_ops::workspace_resetting_err());
        }
        WorkspaceOwner::Vfs { .. } => {
            if req.backend == ExecBackendHint::Container {
                plugin.promote(ctx, &req.session_id).await?;
                plugin.backend.exec_container(&req).await?
            } else {
                run_isolate_exec(plugin, req).await?
            }
        }
    };
    Payload::json(&result)
}

async fn dispatch_workspace<B: SandboxBackend>(
    plugin: &CfSandboxPlugin<B>,
    ctx: &Context,
    method: &str,
    input: Payload,
) -> Result<Payload, KernelError> {
    if method == "promote" {
        let req: ComputeSessionReq = input.parse_json()?;
        plugin.promote(ctx, &req.session_id).await?;
        return Payload::json(&Value::Null);
    }
    if method == "clear_vfs" {
        let req: ComputeSessionReq = input.parse_json()?;
        plugin.clear_inner_vfs(&req.session_id).await?;
        return Payload::json(&Value::Null);
    }
    if matches!(method, "set_hydration" | "get_hydration" | "clear_hydration") {
        if let Some(session_id) = extract_session_id(&input) {
            let _ = compute_ops::admit_workspace_route(ctx, &session_id).await?;
        }
        return plugin
            .inner
            .invoke_service(services::WORKSPACE, method, input)
            .await;
    }
    if let Some(session_id) = extract_session_id(&input) {
        return match resolve_settled_owner(plugin, ctx, &session_id).await? {
            WorkspaceOwner::Container { .. } => {
                dispatch_promoted_workspace(plugin, method, input).await
            }
            WorkspaceOwner::Promoting { .. } => Err(compute_ops::promotion_in_progress_err()),
            WorkspaceOwner::Resetting { .. } => Err(compute_ops::workspace_resetting_err()),
            WorkspaceOwner::Vfs { .. } => {
                plugin
                    .inner
                    .invoke_service(services::WORKSPACE, method, input)
                    .await
            }
        };
    }
    plugin
        .inner
        .invoke_service(services::WORKSPACE, method, input)
        .await
}

impl<B: SandboxBackend> PluginInstance for CfSandboxPlugin<B> {
    fn describe(&self) -> Manifest {
        Manifest {
            id: PLUGIN_ID.to_owned(),
            version: VERSION.to_owned(),
            provides: vec![
                services::WORKSPACE.to_owned(),
                services::CODEMODE.to_owned(),
                services::EXEC.to_owned(),
            ],
            requires: vec![services::STORAGE.to_owned()],
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(services::EXEC)?;
            *self.ctx.lock().unwrap_or_else(|e| e.into_inner()) = Some(ctx.clone());
            self.inner.mount(ctx, config).await
        })
    }

    fn invoke_service<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            let ctx = self.context()?;
            if service == services::EXEC {
                return dispatch_exec(self, &ctx, method, input).await;
            }
            if service == services::WORKSPACE {
                return dispatch_workspace(self, &ctx, method, input).await;
            }
            if service == services::CODEMODE && method == "run" {
                return dispatch_codemode_run(self, &ctx, input).await;
            }
            self.inner.invoke_service(service, method, input).await
        })
    }
}
