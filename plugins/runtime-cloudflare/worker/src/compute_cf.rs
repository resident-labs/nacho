use std::sync::Mutex;

use nacho_contracts::compute::{
    ComputeCapability, ComputeCapacityRes, ComputeEnsureReq, ComputeEnsureRes, ComputeProvider,
    ComputeSessionReq, ComputeTier, ProviderAdmission, RegisterComputeProviderReq,
    RemoteGitDiffReq, WorkspaceImportReq,
};
use nacho_contracts::exec::{CodeModeRunReq, CodeModeRunRes};
use nacho_contracts::projects::{GitDiffRes, GitStatusRes};
use nacho_contracts::services;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes};
use nacho_contracts::workspace::{
    DeleteFileReq, ListFilesReq, ListFilesRes, ReadFileReq, ReadFileRes, SnapshotReq, SnapshotRes,
    WriteFileReq,
};
use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use worker::Env;

use crate::cf_tools::{
    CODE_EXEC, CodeArgs, EDIT_FILE, EditArgs, LIST_FILES, ListArgs, READ_FILE, RUN_COMMAND,
    ReadArgs, RunArgs, SEARCH_FILES, SearchArgs, WRITE_FILE, WriteArgs, apply_edit, combine_output,
    decode_args, diff_counts, edit_result, normalize_prefix, parse_backend, read_result,
    scan_snapshot, search_result, slice_lines, write_result,
};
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
    let res = match req.tool_name.as_str() {
        READ_FILE => read_file_tool(ctx, &req).await?,
        WRITE_FILE => write_file_tool(ctx, &req).await?,
        EDIT_FILE => edit_file_tool(ctx, &req).await?,
        LIST_FILES => list_files_tool(ctx, &req).await?,
        SEARCH_FILES => search_files_tool(ctx, &req).await?,
        RUN_COMMAND => run_command_tool(ctx, &req).await?,
        CODE_EXEC => code_exec_tool(ctx, &req).await?,
        other => {
            return Err(KernelError::plugin(
                "unknown_tool",
                format!("unsupported tool {other}"),
            ));
        }
    };
    Payload::json(&res)
}

async fn read_file_tool(ctx: &Context, req: &InvokeToolReq) -> Result<InvokeToolRes, KernelError> {
    let args: ReadArgs = decode_args(&req.arguments)?;
    let res: ReadFileRes = call_json(
        ctx,
        services::WORKSPACE,
        "read_file",
        &ReadFileReq {
            session_id: req.session_id.clone(),
            path: args.path.clone(),
        },
    )
    .await?;
    let Some(content) = res.content else {
        return Err(KernelError::plugin(
            "not_found",
            format!("file not found: {}", args.path),
        ));
    };
    let total = content.lines().count() as u32;
    let sliced = slice_lines(&content, args.start_line, args.end_line);
    Ok(read_result(&args.path, sliced, total))
}

async fn write_file_tool(ctx: &Context, req: &InvokeToolReq) -> Result<InvokeToolRes, KernelError> {
    let args: WriteArgs = decode_args(&req.arguments)?;
    let existing: ReadFileRes = call_json(
        ctx,
        services::WORKSPACE,
        "read_file",
        &ReadFileReq {
            session_id: req.session_id.clone(),
            path: args.path.clone(),
        },
    )
    .await
    .unwrap_or(ReadFileRes { content: None });
    let (additions, deletions) = diff_counts(existing.content.as_deref().unwrap_or(""), &args.content);
    call_void(
        ctx,
        services::WORKSPACE,
        "write_file",
        &WriteFileReq {
            session_id: req.session_id.clone(),
            path: args.path.clone(),
            content: args.content.clone(),
        },
    )
    .await?;
    Ok(write_result(&args.path, args.content.len(), additions, deletions))
}

async fn edit_file_tool(ctx: &Context, req: &InvokeToolReq) -> Result<InvokeToolRes, KernelError> {
    let args: EditArgs = decode_args(&req.arguments)?;
    let res: ReadFileRes = call_json(
        ctx,
        services::WORKSPACE,
        "read_file",
        &ReadFileReq {
            session_id: req.session_id.clone(),
            path: args.path.clone(),
        },
    )
    .await?;
    let Some(content) = res.content else {
        return Err(KernelError::plugin(
            "not_found",
            format!("file not found: {}", args.path),
        ));
    };
    let updated = apply_edit(&content, &args.old_text, &args.new_text)?;
    let (additions, deletions) = diff_counts(&content, &updated);
    call_void(
        ctx,
        services::WORKSPACE,
        "write_file",
        &WriteFileReq {
            session_id: req.session_id.clone(),
            path: args.path.clone(),
            content: updated,
        },
    )
    .await?;
    Ok(edit_result(&args.path, additions, deletions))
}

async fn list_files_tool(ctx: &Context, req: &InvokeToolReq) -> Result<InvokeToolRes, KernelError> {
    let args: ListArgs = decode_args(&req.arguments)?;
    let listed: ListFilesRes = call_json(
        ctx,
        services::WORKSPACE,
        "list_files",
        &ListFilesReq {
            session_id: req.session_id.clone(),
            prefix: String::new(),
        },
    )
    .await?;
    let prefix = normalize_prefix(args.path.as_deref().unwrap_or(""));
    let filtered: Vec<String> = listed
        .files
        .into_iter()
        .filter(|path| prefix.is_empty() || path.starts_with(&prefix))
        .collect();
    Ok(InvokeToolRes {
        ok: true,
        summary: format!("Listed {} files", filtered.len()),
        output: filtered.join("\n"),
        file_path: None,
        additions: 0,
        deletions: 0,
        backend_used: None,
        exit_code: None,
    })
}

async fn search_files_tool(
    ctx: &Context,
    req: &InvokeToolReq,
) -> Result<InvokeToolRes, KernelError> {
    let args: SearchArgs = decode_args(&req.arguments)?;
    let snap: SnapshotRes = call_json(
        ctx,
        services::WORKSPACE,
        "snapshot",
        &SnapshotReq {
            session_id: req.session_id.clone(),
        },
    )
    .await?;
    let prefix = normalize_prefix(args.path.as_deref().unwrap_or(""));
    let hits = scan_snapshot(&snap.files, &args.query, &prefix);
    Ok(search_result(&args.query, &hits))
}

async fn run_command_tool(
    ctx: &Context,
    req: &InvokeToolReq,
) -> Result<InvokeToolRes, KernelError> {
    let args: RunArgs = decode_args(&req.arguments)?;
    let run_req = CodeModeRunReq {
        session_id: req.session_id.clone(),
        code: args.command,
        language: "shell".to_owned(),
        backend: parse_backend(args.backend.as_deref()),
        timeout_ms: args.timeout_ms,
    };
    let res: CodeModeRunRes = call_json(ctx, services::CODEMODE, "run", &run_req).await?;
    Ok(codemode_tool_result(
        &res,
        args.description.as_deref(),
        "Command",
    ))
}

async fn code_exec_tool(ctx: &Context, req: &InvokeToolReq) -> Result<InvokeToolRes, KernelError> {
    let args: CodeArgs = decode_args(&req.arguments)?;
    let run_req = CodeModeRunReq {
        session_id: req.session_id.clone(),
        code: args.code,
        language: args.language.unwrap_or_else(|| "js".to_owned()),
        backend: parse_backend(args.backend.as_deref()),
        timeout_ms: args.timeout_ms,
    };
    let res: CodeModeRunRes = call_json(ctx, services::CODEMODE, "run", &run_req).await?;
    Ok(codemode_tool_result(
        &res,
        args.description.as_deref(),
        "Code execution",
    ))
}

fn codemode_tool_result(
    res: &CodeModeRunRes,
    description: Option<&str>,
    label: &str,
) -> InvokeToolRes {
    let summary = description
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map_or_else(
            || format!("{label} exited with code {}", res.exit_code),
            str::to_owned,
        );
    InvokeToolRes {
        ok: res.exit_code == 0,
        summary,
        output: combine_output(&res.stdout, &res.stderr),
        file_path: None,
        additions: 0,
        deletions: 0,
        backend_used: (!res.backend_used.is_empty()).then(|| res.backend_used.clone()),
        exit_code: Some(res.exit_code),
    }
}

async fn handle_clear(
    env: &Env,
    ctx: &Context,
    req: ComputeSessionReq,
) -> Result<Payload, KernelError> {
    if container_cf::is_available(env, &req.session_id).await {
        container_cf::reset(env, &req.session_id)
            .await
            .map_err(|err| KernelError::plugin("clear_failed", err))?;
    }
    let snap: SnapshotRes = call_json(
        ctx,
        services::WORKSPACE,
        "snapshot",
        &SnapshotReq {
            session_id: req.session_id.clone(),
        },
    )
    .await
    .unwrap_or(SnapshotRes {
        files: Default::default(),
    });
    for path in snap.files.keys() {
        let _ = call_void(
            ctx,
            services::WORKSPACE,
            "delete_file",
            &DeleteFileReq {
                session_id: req.session_id.clone(),
                path: path.clone(),
            },
        )
        .await;
    }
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
        let _ = call_void(
            ctx,
            services::WORKSPACE,
            "delete_file",
            &DeleteFileReq {
                session_id: req.session_id.clone(),
                path,
            },
        )
        .await;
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
        "status" => {
            let req: ComputeSessionReq = input.parse_json()?;
            Payload::json(&container_cf::status(&plugin.env, &req.session_id).await)
        }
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
