use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use nacho_contracts::compute::{
    ComputeCapability, ComputeCapacityRes, ComputeEnsureReq, ComputeEnsureRes, ComputeProvider,
    ComputeSessionReq, ComputeState, ComputeStatus, ComputeTier, ProviderAdmission,
    PullChangesRes, RegisterComputeProviderReq, RemoteGitDiffReq, UnregisterComputeProviderReq,
    WorkspaceExportRes, WorkspaceImportReq,
};
use nacho_contracts::exec::{ExecBackendHint, ExecRequest, ExecResult, RepoHydration};
use nacho_contracts::projects::{GitChangedFile, GitDiffRes, GitStatusRes};
use nacho_contracts::services;
use nacho_contracts::storage::{KvDeleteReq, KvGetReq, KvGetRes, KvPutReq};
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes};
use nacho_contracts::workspace::{
    DeleteFileReq, ListFilesReq, ListFilesRes, ReadFileReq, ReadFileRes, SnapshotReq, SnapshotRes,
    WriteFileReq,
};
use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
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
const META_NAMESPACE: &str = "sandbox_meta";
const ISOLATE_TIMEOUT_MS: u64 = 15_000;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct IsolateSessionMeta {
    #[serde(default)]
    cwd: String,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    pending_deletes: BTreeSet<String>,
    #[serde(default)]
    modified_files: BTreeSet<String>,
    #[serde(default)]
    incarnation_id: String,
}

pub struct ComputeCfIsolatePlugin {
    env: Env,
    ctx: Mutex<Option<Context>>,
}

fn meta_key(session_id: &str) -> String {
    format!("cf_isolate_meta/{session_id}")
}

fn new_incarnation_id() -> String {
    let ts = js_sys::Date::now() as u64;
    let rand_a = (js_sys::Math::random() * 4_294_967_296.0) as u32;
    let rand_b = (js_sys::Math::random() * 4_294_967_296.0) as u32;
    format!("iso-{ts:x}-{rand_a:08x}{rand_b:08x}")
}

async fn load_meta(ctx: &Context, session_id: &str) -> Result<IsolateSessionMeta, KernelError> {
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
        None => Ok(IsolateSessionMeta::default()),
    }
}

async fn save_meta(
    ctx: &Context,
    session_id: &str,
    meta: &IsolateSessionMeta,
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

async fn load_or_init_meta(
    ctx: &Context,
    session_id: &str,
) -> Result<IsolateSessionMeta, KernelError> {
    let mut meta = load_meta(ctx, session_id).await?;
    if meta.incarnation_id.is_empty() {
        meta.incarnation_id = new_incarnation_id();
        save_meta(ctx, session_id, &meta).await?;
    }
    Ok(meta)
}

async fn load_workspace_hydration(ctx: &Context, session_id: &str) -> Option<RepoHydration> {
    let payload = Payload::json(&json!({ "session_id": session_id })).ok()?;
    let out = ctx
        .call_service(services::WORKSPACE, "get_hydration", payload)
        .await
        .ok()?;
    out.parse_json::<Option<RepoHydration>>().ok().flatten()
}

fn isolate_git_status(meta: &IsolateSessionMeta) -> GitStatusRes {
    let mut files = Vec::new();
    for path in &meta.modified_files {
        files.push(GitChangedFile {
            path: path.clone(),
            status: "M".to_owned(),
            additions: 0,
            deletions: 0,
        });
    }
    for path in &meta.pending_deletes {
        files.push(GitChangedFile {
            path: path.clone(),
            status: "D".to_owned(),
            additions: 0,
            deletions: 0,
        });
    }
    GitStatusRes {
        is_repo: false,
        branch: None,
        files,
        total_additions: 0,
        total_deletions: 0,
    }
}

impl ComputeCfIsolatePlugin {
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
            .ok_or_else(|| KernelError::plugin("not_mounted", "compute-cf-isolate is not mounted"))
    }

    async fn record_write(
        &self,
        ctx: &Context,
        session_id: &str,
        path: &str,
    ) -> Result<(), KernelError> {
        let mut meta = load_or_init_meta(ctx, session_id).await?;
        meta.pending_deletes.remove(path);
        meta.modified_files.insert(path.to_owned());
        save_meta(ctx, session_id, &meta).await
    }

    async fn record_exec_changes(
        &self,
        ctx: &Context,
        session_id: &str,
        shell: Option<(String, BTreeMap<String, String>)>,
        res: &ExecResult,
    ) -> Result<(), KernelError> {
        let mut meta = load_or_init_meta(ctx, session_id).await?;
        if let Some((next_cwd, next_env)) = shell {
            meta.cwd = next_cwd;
            meta.env = next_env;
        }
        for path in res.file_changes.keys() {
            meta.pending_deletes.remove(path);
            meta.modified_files.insert(path.clone());
        }
        for path in &res.deleted_files {
            meta.modified_files.remove(path);
            meta.pending_deletes.insert(path.clone());
        }
        save_meta(ctx, session_id, &meta).await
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
        self.record_write(ctx, &req.session_id, &args.path).await?;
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
        self.record_write(ctx, &req.session_id, &args.path).await?;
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
        let meta = load_or_init_meta(ctx, &req.session_id).await?;
        let exec_req = ExecRequest {
            session_id: req.session_id.clone(),
            code: args.command,
            language: "shell".to_owned(),
            workspace_files: files,
            backend,
            timeout_ms: args.timeout_ms.unwrap_or(ISOLATE_TIMEOUT_MS),
            hydration: None,
        };
        let outcome = isolate_shell::run_isolate_shell(&exec_req, meta.cwd, meta.env).await?;
        self.commit_exec_files(ctx, &req.session_id, &outcome.result)
            .await?;
        self.record_exec_changes(
            ctx,
            &req.session_id,
            Some((outcome.cwd, outcome.env)),
            &outcome.result,
        )
        .await?;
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
                arguments: json!({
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
        self.record_exec_changes(ctx, &req.session_id, None, &result)
            .await?;
        Ok(cf_tools::exec_tool_result(
            &result,
            args.description.as_deref(),
            "Code",
        ))
    }

    async fn exec_legacy(&self, ctx: &Context, req: ExecRequest) -> Result<ExecResult, KernelError> {
        if cf_tools::is_shell_lang(&req.language) {
            let meta = load_or_init_meta(ctx, &req.session_id).await?;
            let outcome = isolate_shell::run_isolate_shell(&req, meta.cwd, meta.env).await?;
            self.record_exec_changes(
                ctx,
                &req.session_id,
                Some((outcome.cwd, outcome.env)),
                &outcome.result,
            )
            .await?;
            return Ok(outcome.result);
        }
        if cf_tools::is_js_lang(&req.language) {
            let result = isolate_loader::run_javascript(&self.env, &req).await?;
            self.record_exec_changes(ctx, &req.session_id, None, &result)
                .await?;
            return Ok(result);
        }
        Ok(isolate_loader::error_exec_result(format!(
            "Unsupported language in isolate: {}",
            req.language
        )))
    }

    async fn ensure_session(
        &self,
        ctx: &Context,
        req: ComputeEnsureReq,
    ) -> Result<ComputeEnsureRes, KernelError> {
        let meta = load_or_init_meta(ctx, &req.session_id).await?;
        Ok(ComputeEnsureRes {
            session_id: req.session_id,
            provider_id: PROVIDER_ID.to_owned(),
            service: SERVICE.to_owned(),
            tier: ComputeTier::Isolate,
            generation: Some(meta.incarnation_id),
            capabilities: isolate_capabilities(),
            detail: None,
        })
    }

    async fn clear_session(
        &self,
        ctx: &Context,
        req: ComputeSessionReq,
    ) -> Result<(), KernelError> {
        let files = self.snapshot_files(ctx, &req.session_id).await?;
        for path in files.keys() {
            let del = DeleteFileReq {
                session_id: req.session_id.clone(),
                path: path.clone(),
            };
            let _ = ctx
                .call_service(services::WORKSPACE, "delete_file", Payload::json(&del)?)
                .await?;
        }
        delete_meta(ctx, &req.session_id).await
    }

    async fn export_workspace(
        &self,
        ctx: &Context,
        req: ComputeSessionReq,
    ) -> Result<WorkspaceExportRes, KernelError> {
        let files = self.snapshot_files(ctx, &req.session_id).await?;
        let meta = load_or_init_meta(ctx, &req.session_id).await?;
        let hydration = load_workspace_hydration(ctx, &req.session_id).await;
        Ok(WorkspaceExportRes {
            files,
            deleted_files: meta.pending_deletes.into_iter().collect(),
            cwd: (!meta.cwd.is_empty()).then_some(meta.cwd),
            env: meta.env,
            generation: Some(meta.incarnation_id),
            hydration,
        })
    }

    async fn git_status(
        &self,
        ctx: &Context,
        req: ComputeSessionReq,
    ) -> Result<GitStatusRes, KernelError> {
        let meta = load_meta(ctx, &req.session_id).await?;
        Ok(isolate_git_status(&meta))
    }

    async fn raw_changes(
        &self,
        ctx: &Context,
        req: ComputeSessionReq,
    ) -> Result<Value, KernelError> {
        let files = self.snapshot_files(ctx, &req.session_id).await?;
        let meta = load_meta(ctx, &req.session_id).await?;
        let status = isolate_git_status(&meta);
        let deleted_files: Vec<String> = meta.pending_deletes.into_iter().collect();
        Ok(json!({
            "source": "isolate_vfs",
            "files": files,
            "deleted_files": deleted_files,
            "status": status,
            "diffs": {}
        }))
    }

    async fn import_workspace(
        &self,
        ctx: &Context,
        req: WorkspaceImportReq,
    ) -> Result<(), KernelError> {
        for (path, content) in req.files {
            let write = WriteFileReq {
                session_id: req.session_id.clone(),
                path,
                content,
            };
            let _ = ctx
                .call_service(services::WORKSPACE, "write_file", Payload::json(&write)?)
                .await?;
        }
        for path in req.deleted_files {
            let delete = DeleteFileReq {
                session_id: req.session_id.clone(),
                path,
            };
            let _ = ctx
                .call_service(services::WORKSPACE, "delete_file", Payload::json(&delete)?)
                .await?;
        }
        if let Some(hydration) = req.hydration {
            let payload = json!({ "session_id": req.session_id, "hydration": hydration });
            let _ = ctx
                .call_service(services::WORKSPACE, "set_hydration", Payload::json(&payload)?)
                .await?;
        }
        let mut meta = load_or_init_meta(ctx, &req.session_id).await?;
        if let Some(cwd) = req.cwd {
            meta.cwd = cwd;
        }
        if !req.env.is_empty() {
            meta.env = req.env;
        }
        save_meta(ctx, &req.session_id, &meta).await
    }

    async fn dispatch_compute(
        &self,
        ctx: &Context,
        method: &str,
        input: Payload,
    ) -> Result<Payload, KernelError> {
        match method {
            "ensure" => Payload::json(&self.ensure_session(ctx, input.parse_json()?).await?),
            "invoke_tool" => Payload::json(&self.invoke_tool(ctx, input.parse_json()?).await?),
            "capacity" => Payload::json(&capacity_res()),
            "status" => Payload::json(&status_res(input.parse_json()?)),
            "clear" => {
                self.clear_session(ctx, input.parse_json()?).await?;
                Payload::json(&Value::Null)
            }
            "export_workspace" => {
                Payload::json(&self.export_workspace(ctx, input.parse_json()?).await?)
            }
            "import_workspace" => {
                self.import_workspace(ctx, input.parse_json()?).await?;
                Payload::json(&Value::Null)
            }
            "pull_changes" => {
                let _: ComputeSessionReq = input.parse_json()?;
                Payload::json(&PullChangesRes::default())
            }
            "git_status" => Payload::json(&self.git_status(ctx, input.parse_json()?).await?),
            "git_diff" => {
                let _: RemoteGitDiffReq = input.parse_json()?;
                Payload::json(&GitDiffRes::default())
            }
            "changes" => Payload::json(&self.raw_changes(ctx, input.parse_json()?).await?),
            other => Err(KernelError::plugin("unknown_method", other)),
        }
    }
}

pub fn capacity_res() -> ComputeCapacityRes {
    ComputeCapacityRes {
        admission: ProviderAdmission::Open,
        available_slots: None,
        active_sessions: 0,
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
            let ctx = self.context()?;
            if service == services::EXEC && method == "exec" {
                let res = self.exec_legacy(&ctx, input.parse_json()?).await?;
                return Payload::json(&res);
            }
            if service != SERVICE {
                return Err(KernelError::plugin(
                    "unknown_method",
                    format!("unsupported call {service}.{method}"),
                ));
            }
            self.dispatch_compute(&ctx, method, input).await
        })
    }
}
