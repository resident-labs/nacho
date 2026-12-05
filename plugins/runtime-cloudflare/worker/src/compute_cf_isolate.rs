use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use nacho_contracts::compute::{
    ComputeCapability, ComputeCapacityRes, ComputeEnsureReq, ComputeEnsureRes, ComputeProvider,
    ComputeSessionReq, ComputeState, ComputeStatus, ComputeTier, ProviderAdmission,
    PullChangesRes, RegisterComputeProviderReq, RemoteGitDiffReq, UnregisterComputeProviderReq,
    WorkspaceExportRes,
};
use nacho_contracts::exec::{ExecBackendHint, ExecRequest, ExecResult};
use nacho_contracts::projects::{GitDiffRes, GitStatusRes};
use nacho_contracts::services;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes};
use nacho_contracts::workspace::{
    DeleteFileReq, ListFilesReq, ListFilesRes, ReadFileReq, ReadFileRes, SnapshotReq, SnapshotRes,
    WriteFileReq,
};
use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};
use serde_json::Value;
use worker::Env;

use crate::cf_tools::{
    self, CODE_EXEC, CodeArgs, EDIT_FILE, EditArgs, LIST_FILES, ListArgs, READ_FILE, RUN_COMMAND,
    ReadArgs, RunArgs, SEARCH_FILES, SearchArgs, WRITE_FILE, WriteArgs,
};
use crate::isolate_loader;
use crate::isolate_shell;

pub const PLUGIN_ID: &str = "nacho.cf.compute-isolate";
pub const PROVIDER_ID: &str = "cf-isolate";
pub const SERVICE: &str = "service.compute.cf_isolate";
const VERSION: &str = "0.1.0";
const ISOLATE_TIMEOUT_MS: u64 = 15_000;

#[derive(Default)]
struct IsolateSessionState {
    cwd: String,
    env: BTreeMap<String, String>,
    pending_deletes: BTreeSet<String>,
}

pub struct ComputeCfIsolatePlugin {
    env: Env,
    ctx: Mutex<Option<Context>>,
    sessions: Mutex<BTreeMap<String, IsolateSessionState>>,
}

impl ComputeCfIsolatePlugin {
    pub fn new(env: Env) -> Self {
        Self {
            env,
            ctx: Mutex::new(None),
            sessions: Mutex::new(BTreeMap::new()),
        }
    }

    fn context(&self) -> Result<Context, KernelError> {
        self.ctx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| KernelError::plugin("not_mounted", "compute-cf-isolate is not mounted"))
    }

    fn session_shell_state(&self, session_id: &str) -> (String, BTreeMap<String, String>) {
        let guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .get(session_id)
            .map(|s| (s.cwd.clone(), s.env.clone()))
            .unwrap_or_default()
    }

    fn record_write(&self, session_id: &str, path: &str) {
        let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.entry(session_id.to_owned()).or_default();
        entry.pending_deletes.remove(path);
    }

    fn record_exec_changes(
        &self,
        session_id: &str,
        cwd: Option<String>,
        env: Option<BTreeMap<String, String>>,
        res: &ExecResult,
    ) {
        let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.entry(session_id.to_owned()).or_default();
        if let Some(next_cwd) = cwd {
            entry.cwd = next_cwd;
        }
        if let Some(next_env) = env {
            entry.env = next_env;
        }
        for path in res.file_changes.keys() {
            entry.pending_deletes.remove(path);
        }
        for path in &res.deleted_files {
            entry.pending_deletes.insert(path.clone());
        }
    }

    async fn snapshot_files(
        &self,
        ctx: &Context,
        session_id: &str,
    ) -> Result<BTreeMap<String, String>, KernelError> {
        let req = SnapshotReq {
            session_id: session_id.to_owned(),
        };
        let out = ctx
            .call_service(services::WORKSPACE, "snapshot", Payload::json(&req)?)
            .await?;
        let snap: SnapshotRes = out.parse_json()?;
        Ok(snap.files)
    }

    async fn commit_exec_files(
        &self,
        ctx: &Context,
        session_id: &str,
        res: &ExecResult,
    ) -> Result<(), KernelError> {
        for (path, content) in &res.file_changes {
            let req = WriteFileReq {
                session_id: session_id.to_owned(),
                path: path.clone(),
                content: content.clone(),
            };
            let _ = ctx
                .call_service(services::WORKSPACE, "write_file", Payload::json(&req)?)
                .await?;
        }
        for path in &res.deleted_files {
            let req = DeleteFileReq {
                session_id: session_id.to_owned(),
                path: path.clone(),
            };
            let _ = ctx
                .call_service(services::WORKSPACE, "delete_file", Payload::json(&req)?)
                .await?;
        }
        Ok(())
    }

    async fn invoke_tool(
        &self,
        ctx: &Context,
        req: InvokeToolReq,
    ) -> Result<InvokeToolRes, KernelError> {
        match req.tool_name.as_str() {
            READ_FILE => self.read_file_tool(ctx, &req).await,
            WRITE_FILE => self.write_file_tool(ctx, &req).await,
            EDIT_FILE => self.edit_file_tool(ctx, &req).await,
            LIST_FILES => self.list_files_tool(ctx, &req).await,
            SEARCH_FILES => self.search_files_tool(ctx, &req).await,
            RUN_COMMAND => self.run_command_tool(ctx, &req).await,
            CODE_EXEC => self.code_exec_tool(ctx, &req).await,
            other => Err(KernelError::plugin(
                "unknown_tool",
                format!("tool {other} is not supported by {PROVIDER_ID}"),
            )),
        }
    }

    async fn read_file_tool(
        &self,
        ctx: &Context,
        req: &InvokeToolReq,
    ) -> Result<InvokeToolRes, KernelError> {
        let args: ReadArgs = cf_tools::decode_args(&req.arguments)?;
        let ws_req = ReadFileReq {
            session_id: req.session_id.clone(),
            path: args.path.clone(),
        };
        let out = ctx
            .call_service(services::WORKSPACE, "read_file", Payload::json(&ws_req)?)
            .await?;
        let res: ReadFileRes = out.parse_json()?;
        let Some(content) = res.content else {
            return Err(KernelError::plugin(
                "file_not_found",
                format!("file not found: {}", args.path),
            ));
        };
        let total = content.lines().count() as u32;
        let sliced = cf_tools::slice_lines(&content, args.start_line, args.end_line);
        Ok(cf_tools::read_result(&args.path, sliced, total))
    }

    async fn write_file_tool(
        &self,
        ctx: &Context,
        req: &InvokeToolReq,
    ) -> Result<InvokeToolRes, KernelError> {
        let args: WriteArgs = cf_tools::decode_args(&req.arguments)?;
        let read_req = ReadFileReq {
            session_id: req.session_id.clone(),
            path: args.path.clone(),
        };
        let previous = ctx
            .call_service(services::WORKSPACE, "read_file", Payload::json(&read_req)?)
            .await
            .ok()
            .and_then(|p| p.parse_json::<ReadFileRes>().ok())
            .and_then(|r| r.content)
            .unwrap_or_default();
        let (additions, deletions) = cf_tools::diff_counts(&previous, &args.content);
        let ws_req = WriteFileReq {
            session_id: req.session_id.clone(),
            path: args.path.clone(),
            content: args.content.clone(),
        };
        let _ = ctx
            .call_service(services::WORKSPACE, "write_file", Payload::json(&ws_req)?)
            .await?;
        self.record_write(&req.session_id, &args.path);
        Ok(cf_tools::write_result(
            &args.path,
            args.content.len(),
            additions,
            deletions,
        ))
    }

    async fn edit_file_tool(
        &self,
        ctx: &Context,
        req: &InvokeToolReq,
    ) -> Result<InvokeToolRes, KernelError> {
        let args: EditArgs = cf_tools::decode_args(&req.arguments)?;
        if args.old_text.is_empty() {
            return Err(KernelError::plugin(
                "invalid_arguments",
                "old_text must not be empty",
            ));
        }
        let read_req = ReadFileReq {
            session_id: req.session_id.clone(),
            path: args.path.clone(),
        };
        let out = ctx
            .call_service(services::WORKSPACE, "read_file", Payload::json(&read_req)?)
            .await?;
        let res: ReadFileRes = out.parse_json()?;
        let Some(current) = res.content else {
            return Err(KernelError::plugin(
                "file_not_found",
                format!("file not found: {}", args.path),
            ));
        };
        let updated = cf_tools::apply_edit(&current, &args.old_text, &args.new_text)?;
        let (additions, deletions) = cf_tools::diff_counts(&args.old_text, &args.new_text);
        let ws_req = WriteFileReq {
            session_id: req.session_id.clone(),
            path: args.path.clone(),
            content: updated,
        };
        let _ = ctx
            .call_service(services::WORKSPACE, "write_file", Payload::json(&ws_req)?)
            .await?;
        self.record_write(&req.session_id, &args.path);
        Ok(cf_tools::edit_result(&args.path, additions, deletions))
    }

    async fn list_files_tool(
        &self,
        ctx: &Context,
        req: &InvokeToolReq,
    ) -> Result<InvokeToolRes, KernelError> {
        let args: ListArgs = cf_tools::decode_args(&req.arguments)?;
        let prefix = cf_tools::normalize_prefix(args.path.as_deref().unwrap_or_default());
        let ws_req = ListFilesReq {
            session_id: req.session_id.clone(),
            prefix: prefix.clone(),
        };
        let out = ctx
            .call_service(services::WORKSPACE, "list_files", Payload::json(&ws_req)?)
            .await?;
        let res: ListFilesRes = out.parse_json()?;
        let label = if prefix.is_empty() { "." } else { &prefix };
        Ok(InvokeToolRes {
            ok: true,
            summary: format!("Listed {} files under {label}", res.files.len()),
            output: res.files.join("\n"),
            file_path: None,
            additions: 0,
            deletions: 0,
            backend_used: None,
            exit_code: None,
        })
    }

    async fn search_files_tool(
        &self,
        ctx: &Context,
        req: &InvokeToolReq,
    ) -> Result<InvokeToolRes, KernelError> {
        let args: SearchArgs = cf_tools::decode_args(&req.arguments)?;
        let files = self.snapshot_files(ctx, &req.session_id).await?;
        let prefix = cf_tools::normalize_prefix(args.path.as_deref().unwrap_or_default());
        let hits = cf_tools::scan_snapshot(&files, &args.query, &prefix);
        Ok(cf_tools::search_result(&args.query, &hits))
    }

    async fn run_command_tool(
        &self,
        ctx: &Context,
        req: &InvokeToolReq,
    ) -> Result<InvokeToolRes, KernelError> {
        let args: RunArgs = cf_tools::decode_args(&req.arguments)?;
        let backend = cf_tools::parse_backend(args.backend.as_deref());
        isolate_shell::preflight_shell(&args.command, backend)?;
        let files = self.snapshot_files(ctx, &req.session_id).await?;
        let exec_req = ExecRequest {
            session_id: req.session_id.clone(),
            code: args.command,
            language: "shell".to_owned(),
            workspace_files: files,
            backend,
            timeout_ms: args.timeout_ms.unwrap_or(ISOLATE_TIMEOUT_MS),
            hydration: None,
        };
        let (cwd, env_vars) = self.session_shell_state(&req.session_id);
        let outcome = isolate_shell::run_isolate_shell(&exec_req, cwd, env_vars).await?;
        self.commit_exec_files(ctx, &req.session_id, &outcome.result)
            .await?;
        self.record_exec_changes(
            &req.session_id,
            Some(outcome.cwd),
            Some(outcome.env),
            &outcome.result,
        );
        Ok(cf_tools::exec_tool_result(
            &outcome.result,
            args.description.as_deref(),
            "Command",
        ))
    }

    async fn code_exec_tool(
        &self,
        ctx: &Context,
        req: &InvokeToolReq,
    ) -> Result<InvokeToolRes, KernelError> {
        let args: CodeArgs = cf_tools::decode_args(&req.arguments)?;
        let backend = cf_tools::parse_backend(args.backend.as_deref());
        if backend == ExecBackendHint::Container {
            return Err(KernelError::plugin(
                "needs_container",
                "container backend explicitly requested",
            ));
        }
        let language = args.language.unwrap_or_else(|| "js".to_owned());
        if cf_tools::is_shell_lang(&language) {
            let run_req = InvokeToolReq {
                session_id: req.session_id.clone(),
                tool_name: RUN_COMMAND.to_owned(),
                arguments: serde_json::json!({
                    "command": args.code,
                    "description": args.description,
                    "timeout_ms": args.timeout_ms,
                    "backend": args.backend,
                }),
            };
            return self.run_command_tool(ctx, &run_req).await;
        }
        if !cf_tools::is_js_lang(&language) {
            let err = isolate_loader::error_exec_result(format!(
                "Cloudflare isolate runs JavaScript (language: \"js\") or POSIX shell commands. Unsupported language: {language}"
            ));
            return Ok(cf_tools::exec_tool_result(
                &err,
                args.description.as_deref(),
                "Code",
            ));
        }
        let files = self.snapshot_files(ctx, &req.session_id).await?;
        let exec_req = ExecRequest {
            session_id: req.session_id.clone(),
            code: args.code,
            language,
            workspace_files: files,
            backend,
            timeout_ms: args.timeout_ms.unwrap_or(ISOLATE_TIMEOUT_MS),
            hydration: None,
        };
        let result = isolate_loader::run_javascript(&self.env, &exec_req).await?;
        self.commit_exec_files(ctx, &req.session_id, &result).await?;
        self.record_exec_changes(&req.session_id, None, None, &result);
        Ok(cf_tools::exec_tool_result(
            &result,
            args.description.as_deref(),
            "Code",
        ))
    }

    async fn exec_legacy(&self, req: ExecRequest) -> Result<ExecResult, KernelError> {
        if cf_tools::is_shell_lang(&req.language) {
            let (cwd, env_vars) = self.session_shell_state(&req.session_id);
            let outcome = isolate_shell::run_isolate_shell(&req, cwd, env_vars).await?;
            self.record_exec_changes(
                &req.session_id,
                Some(outcome.cwd),
                Some(outcome.env),
                &outcome.result,
            );
            return Ok(outcome.result);
        }
        if cf_tools::is_js_lang(&req.language) {
            let result = isolate_loader::run_javascript(&self.env, &req).await?;
            self.record_exec_changes(&req.session_id, None, None, &result);
            return Ok(result);
        }
        Ok(isolate_loader::error_exec_result(format!(
            "Unsupported language in isolate: {}",
            req.language
        )))
    }

    async fn clear_session(
        &self,
        ctx: &Context,
        req: ComputeSessionReq,
    ) -> Result<(), KernelError> {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&req.session_id);
        let files = self.snapshot_files(ctx, &req.session_id).await?;
        for path in files.keys() {
            let del = DeleteFileReq {
                session_id: req.session_id.clone(),
                path: path.clone(),
            };
            let _ = ctx
                .call_service(services::WORKSPACE, "delete_file", Payload::json(&del)?)
                .await;
        }
        Ok(())
    }

    async fn export_workspace(
        &self,
        ctx: &Context,
        req: ComputeSessionReq,
    ) -> Result<WorkspaceExportRes, KernelError> {
        let files = self.snapshot_files(ctx, &req.session_id).await?;
        let guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let (cwd, env, deleted_files) = guard.get(&req.session_id).map_or_else(
            || (None, BTreeMap::new(), Vec::new()),
            |s| {
                (
                    (!s.cwd.is_empty()).then(|| s.cwd.clone()),
                    s.env.clone(),
                    s.pending_deletes.iter().cloned().collect(),
                )
            },
        );
        Ok(WorkspaceExportRes {
            files,
            deleted_files,
            cwd,
            env,
        })
    }

    async fn dispatch_compute(
        &self,
        ctx: &Context,
        method: &str,
        input: Payload,
    ) -> Result<Payload, KernelError> {
        match method {
            "ensure" => Payload::json(&ensure_res(input.parse_json()?)),
            "invoke_tool" => Payload::json(&self.invoke_tool(ctx, input.parse_json()?).await?),
            "capacity" => Payload::json(&self.capacity_res()),
            "status" => Payload::json(&status_res(input.parse_json()?)),
            "clear" => {
                self.clear_session(ctx, input.parse_json()?).await?;
                Payload::json(&Value::Null)
            }
            "export_workspace" => {
                Payload::json(&self.export_workspace(ctx, input.parse_json()?).await?)
            }
            "pull_changes" => {
                let _: ComputeSessionReq = input.parse_json()?;
                Payload::json(&PullChangesRes::default())
            }
            "git_status" => {
                let _: ComputeSessionReq = input.parse_json()?;
                Payload::json(&GitStatusRes::default())
            }
            "git_diff" => {
                let _: RemoteGitDiffReq = input.parse_json()?;
                Payload::json(&GitDiffRes::default())
            }
            other => Err(KernelError::plugin("unknown_method", other)),
        }
    }

    fn capacity_res(&self) -> ComputeCapacityRes {
        let active = self.sessions.lock().unwrap_or_else(|e| e.into_inner()).len() as u32;
        ComputeCapacityRes {
            admission: ProviderAdmission::Open,
            available_slots: None,
            active_sessions: active,
        }
    }
}

fn ensure_res(req: ComputeEnsureReq) -> ComputeEnsureRes {
    ComputeEnsureRes {
        session_id: req.session_id,
        provider_id: PROVIDER_ID.to_owned(),
        service: SERVICE.to_owned(),
        tier: ComputeTier::Isolate,
        generation: Some(PROVIDER_ID.to_owned()),
        capabilities: isolate_capabilities(),
        detail: None,
    }
}

fn status_res(req: ComputeSessionReq) -> ComputeStatus {
    ComputeStatus {
        session_id: req.session_id,
        runtime_id: PROVIDER_ID.to_owned(),
        state: ComputeState::IsolateOnly,
        tier: Some("isolate".to_owned()),
        instance_size: None,
        detail: Some("Cloudflare Workers isolate".to_owned()),
        can_sleep: false,
        can_pull_changes: true,
    }
}

pub fn isolate_capabilities() -> Vec<ComputeCapability> {
    vec![
        ComputeCapability::WorkspaceFiles,
        ComputeCapability::Shell,
        ComputeCapability::CodeExec,
        ComputeCapability::Changes,
    ]
}

fn provider_descriptor() -> ComputeProvider {
    ComputeProvider {
        id: PROVIDER_ID.to_owned(),
        plugin_id: PLUGIN_ID.to_owned(),
        service: SERVICE.to_owned(),
        label: "Cloudflare Isolate".to_owned(),
        description: "Fast V8 isolate with workspace VFS, POSIX shell, and JavaScript execution"
            .to_owned(),
        tier: ComputeTier::Isolate,
        priority: 100,
        admission: ProviderAdmission::Open,
        capabilities: isolate_capabilities(),
        compatible_targets: vec!["cf-container".to_owned()],
        status_detail: Some("Zero-container isolate ready".to_owned()),
    }
}

impl PluginInstance for ComputeCfIsolatePlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: PLUGIN_ID.to_owned(),
            version: VERSION.to_owned(),
            provides: vec![SERVICE.to_owned(), services::EXEC.to_owned()],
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
            ctx.provide_service(services::EXEC)?;
            let req = RegisterComputeProviderReq {
                provider: provider_descriptor(),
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
            if service == services::EXEC && method == "exec" {
                let res = self.exec_legacy(input.parse_json()?).await?;
                return Payload::json(&res);
            }
            if service != SERVICE {
                return Err(KernelError::plugin(
                    "unknown_method",
                    format!("unsupported call {service}.{method}"),
                ));
            }
            let ctx = self.context()?;
            self.dispatch_compute(&ctx, method, input).await
        })
    }
}
