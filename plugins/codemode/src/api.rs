use nacho_contracts::exec::{
    CodeModeRunReq, CodeModeRunRes, ExecBackendHint, ExecRequest, ExecResult, RepoHydration,
};
use nacho_contracts::llm::ToolDef;
use nacho_contracts::services;
use nacho_contracts::storage::{KvDeleteReq, KvGetReq, KvGetRes, KvPutReq};
use nacho_contracts::workspace::{
    DeleteFileReq, ListFilesReq, ListFilesRes, ReadFileReq, ReadFileRes, SnapshotReq, SnapshotRes,
    WriteFileReq,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::host::{Host, HostError, call_json, call_void, decode, encode};
use crate::vfs;

const ISOLATE_TIMEOUT_MS: u64 = 15_000;
const AUTO_TIMEOUT_MS: u64 = 180_000;
const CONTAINER_TIMEOUT_MS: u64 = 300_000;
const MAX_TIMEOUT_MS: u64 = 600_000;
const HYDRATION_NAMESPACE: &str = "repo_hydration";

#[derive(Deserialize)]
struct SetHydrationReq {
    session_id: String,
    hydration: RepoHydration,
}

#[derive(Deserialize)]
struct GetHydrationReq {
    session_id: String,
}

pub(crate) async fn dispatch<H: Host>(
    host: &H,
    service: &str,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    match (service, method) {
        (services::WORKSPACE, "read_file") => read_file(host, input).await,
        (services::WORKSPACE, "write_file") => write_file(host, input).await,
        (services::WORKSPACE, "delete_file") => delete_file(host, input).await,
        (services::WORKSPACE, "list_files") => list_files(host, input).await,
        (services::WORKSPACE, "snapshot") => snapshot(host, input).await,
        (services::WORKSPACE, "file_sizes") => file_sizes(host, input).await,
        (services::WORKSPACE, "set_hydration") => set_hydration(host, input).await,
        (services::WORKSPACE, "get_hydration") => get_hydration(host, input).await,
        (services::WORKSPACE, "clear_hydration") => clear_hydration(host, input).await,
        (services::CODEMODE, "tool_def") => tool_def(),
        (services::CODEMODE, "run") => run(host, input).await,
        _ => Err(unknown(service, method)),
    }
}

async fn set_hydration<H: Host>(host: &H, input: Value) -> Result<Value, HostError> {
    let request: SetHydrationReq = decode(input)?;
    let value = encode(&request.hydration)?;
    let put = KvPutReq {
        namespace: HYDRATION_NAMESPACE.to_owned(),
        key: request.session_id,
        value,
    };
    call_void(host, services::STORAGE, "kv_put", &put).await?;
    Ok(Value::Null)
}

async fn get_hydration<H: Host>(host: &H, input: Value) -> Result<Value, HostError> {
    let request: GetHydrationReq = decode(input)?;
    let hydration = load_hydration(host, &request.session_id).await?;
    encode(&hydration)
}

async fn clear_hydration<H: Host>(host: &H, input: Value) -> Result<Value, HostError> {
    let request: GetHydrationReq = decode(input)?;
    let del = KvDeleteReq {
        namespace: HYDRATION_NAMESPACE.to_owned(),
        key: request.session_id,
    };
    call_void(host, services::STORAGE, "kv_delete", &del).await?;
    Ok(Value::Null)
}

async fn load_hydration<H: Host>(
    host: &H,
    session_id: &str,
) -> Result<Option<RepoHydration>, HostError> {
    let req = KvGetReq {
        namespace: HYDRATION_NAMESPACE.to_owned(),
        key: session_id.to_owned(),
    };
    let res: KvGetRes = call_json(host, services::STORAGE, "kv_get", &req).await?;
    let Some(value) = res.value else {
        return Ok(None);
    };
    serde_json::from_value(value)
        .map(Some)
        .map_err(|err| HostError::new("invalid_hydration", err.to_string()))
}

fn effective_timeout_ms(backend: ExecBackendHint, requested: Option<u64>) -> u64 {
    let default_ms = match backend {
        ExecBackendHint::Isolate | ExecBackendHint::LocalWasm => ISOLATE_TIMEOUT_MS,
        ExecBackendHint::Container => CONTAINER_TIMEOUT_MS,
        ExecBackendHint::Auto => AUTO_TIMEOUT_MS,
    };
    requested.unwrap_or(default_ms).clamp(1_000, MAX_TIMEOUT_MS)
}

async fn read_file<H: Host>(host: &H, input: Value) -> Result<Value, HostError> {
    let request: ReadFileReq = decode(input)?;
    let content = vfs::read(host, &request.session_id, &request.path).await?;
    encode(&ReadFileRes { content })
}

async fn write_file<H: Host>(host: &H, input: Value) -> Result<Value, HostError> {
    let request: WriteFileReq = decode(input)?;
    vfs::write(host, &request.session_id, &request.path, &request.content).await?;
    Ok(Value::Null)
}

async fn delete_file<H: Host>(host: &H, input: Value) -> Result<Value, HostError> {
    let request: DeleteFileReq = decode(input)?;
    vfs::remove(host, &request.session_id, &request.path).await?;
    Ok(Value::Null)
}

async fn list_files<H: Host>(host: &H, input: Value) -> Result<Value, HostError> {
    let request: ListFilesReq = decode(input)?;
    let files = vfs::list(host, &request.session_id, &request.prefix).await?;
    encode(&ListFilesRes { files })
}

async fn snapshot<H: Host>(host: &H, input: Value) -> Result<Value, HostError> {
    let request: SnapshotReq = decode(input)?;
    let files = vfs::snapshot(host, &request.session_id).await?;
    encode(&SnapshotRes { files })
}

async fn file_sizes<H: Host>(host: &H, input: Value) -> Result<Value, HostError> {
    let request: SnapshotReq = decode(input)?;
    let files = vfs::file_sizes(host, &request.session_id).await?;
    Ok(json!({ "files": files }))
}

fn tool_def() -> Result<Value, HostError> {
    encode(&ToolDef {
        name: "code_exec".to_owned(),
        description: "Execute code against the session workspace in an isolated backend."
            .to_owned(),
        parameters: json!({
            "type": "object",
            "properties": {
                "code": { "type": "string" },
                "language": { "type": "string" },
                "backend": {
                    "type": "string",
                    "enum": ["auto", "isolate", "container", "local_wasm"]
                }
            },
            "required": ["code"]
        }),
    })
}

async fn run<H: Host>(host: &H, input: Value) -> Result<Value, HostError> {
    let request: CodeModeRunReq = decode(input)?;
    let workspace_files = vfs::snapshot(host, &request.session_id).await?;
    let hydration = load_hydration(host, &request.session_id).await?;
    let timeout_ms = effective_timeout_ms(request.backend, request.timeout_ms);
    let exec_request = ExecRequest {
        session_id: request.session_id.clone(),
        code: request.code,
        language: request.language,
        workspace_files,
        backend: request.backend,
        timeout_ms,
        cwd: request.cwd,
        hydration,
    };
    let result: ExecResult = call_json(host, services::EXEC, "exec", &exec_request).await?;
    let report = vfs::commit(
        host,
        &request.session_id,
        result.file_changes,
        result.deleted_files,
    )
    .await?;
    encode(&CodeModeRunRes {
        stdout: result.stdout,
        stderr: result.stderr,
        exit_code: result.exit_code,
        files_modified: report.modified,
        files_deleted: report.deleted,
        backend_used: result.backend_used,
    })
}

fn unknown(service: &str, method: &str) -> HostError {
    HostError::new(
        "unknown_method",
        format!("unsupported call {service}.{method}"),
    )
}
