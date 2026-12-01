use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use nacho_contracts::file_store::{
    AttachmentMeta, AttachmentRef, DeleteFileReq, GetMetaReq, ImportPathReq, MAX_FILE_BYTES,
    PutFileReq, ResolveForSessionReq, ResolveForSessionRes, ResolveLocalReq, ResolveLocalRes,
};
use nacho_kernel::{Context, KernelError, Payload};
use serde_json::json;

use crate::paths::{
    confine_staged_name, confine_stored_path, copy_bounded, generate_id, guess_mime_type, now_ms,
    open_regular_nofollow, prepare_target_dir, sanitize_name, validate_token,
};
use crate::storage;

pub(crate) async fn dispatch(
    ctx: &Context,
    root_dir: &Path,
    staging_dir: &Path,
    method: &str,
    input: Payload,
) -> Result<Payload, KernelError> {
    match method {
        "put" => {
            let req: PutFileReq = input.parse_json()?;
            Payload::json(&put(ctx, root_dir, staging_dir, req).await?)
        }
        "import_path" => {
            let req: ImportPathReq = input.parse_json()?;
            Payload::json(&import_path(ctx, root_dir, req).await?)
        }
        "get_meta" => {
            let req: GetMetaReq = input.parse_json()?;
            Payload::json(&get_meta(ctx, req).await?)
        }
        "resolve_local" => {
            let req: ResolveLocalReq = input.parse_json()?;
            Payload::json(&resolve_local(ctx, root_dir, req).await?)
        }
        "resolve_for_session" => {
            let req: ResolveForSessionReq = input.parse_json()?;
            Payload::json(&resolve_for_session(ctx, root_dir, req).await?)
        }
        "delete" => {
            let req: DeleteFileReq = input.parse_json()?;
            Payload::json(&delete(ctx, root_dir, req).await?)
        }
        other => Err(KernelError::plugin(
            "unknown_method",
            format!("unsupported method file_store.{other}"),
        )),
    }
}

async fn put(
    ctx: &Context,
    root_dir: &Path,
    staging_dir: &Path,
    req: PutFileReq,
) -> Result<AttachmentRef, KernelError> {
    validate_token(&req.scope_id, "scope_id")?;
    let safe_name = sanitize_name(&req.name);
    let mime_type = normalize_mime(&req.mime_type);
    let id = generate_id()?;
    let target_dir = prepare_target_dir(root_dir, &req.scope_id, &id)?;
    let dest_path = target_dir.join(&safe_name);
    let write_result = match (req.bytes_base64, req.staged_name) {
        (Some(encoded), None) => write_base64_file(&encoded, &dest_path),
        (None, Some(staged_name)) => move_staged_file(staging_dir, &staged_name, &dest_path),
        _ => Err(KernelError::plugin(
            "invalid_input",
            "provide exactly one of bytes_base64 or staged_name",
        )),
    };
    let size_bytes = match write_result {
        Ok(size) => size,
        Err(err) => {
            let _ = fs::remove_dir_all(&target_dir);
            return Err(err);
        }
    };
    persist_meta(ctx, &target_dir, AttachmentMeta {
        id,
        scope_id: req.scope_id,
        name: safe_name,
        mime_type,
        size_bytes,
        created_at_ms: now_ms(),
    })
    .await
}

async fn import_path(
    ctx: &Context,
    root_dir: &Path,
    req: ImportPathReq,
) -> Result<AttachmentRef, KernelError> {
    if req.session_id.trim().is_empty() {
        return Err(KernelError::plugin("invalid_input", "invalid session_id"));
    }
    validate_token(&req.scope_id, "scope_id")?;
    let source_path = Path::new(&req.path);
    let mut source_file = open_regular_nofollow(source_path)?;
    let source_len = source_file
        .metadata()
        .map_err(|err| KernelError::plugin("io_error", err.to_string()))?
        .len();
    if source_len > MAX_FILE_BYTES {
        return Err(KernelError::plugin(
            "payload_too_large",
            "file exceeds maximum size",
        ));
    }
    let raw_name = source_path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("file");
    let safe_name = sanitize_name(raw_name);
    let mime_type = guess_mime_type(&safe_name).to_owned();
    let id = generate_id()?;
    let target_dir = prepare_target_dir(root_dir, &req.scope_id, &id)?;
    let dest_path = target_dir.join(&safe_name);
    let size_bytes = match copy_bounded(&mut source_file, &dest_path, MAX_FILE_BYTES) {
        Ok(size) => size,
        Err(err) => {
            let _ = fs::remove_dir_all(&target_dir);
            return Err(err);
        }
    };
    persist_meta(ctx, &target_dir, AttachmentMeta {
        id,
        scope_id: req.scope_id,
        name: safe_name,
        mime_type,
        size_bytes,
        created_at_ms: now_ms(),
    })
    .await
}

async fn get_meta(ctx: &Context, req: GetMetaReq) -> Result<AttachmentMeta, KernelError> {
    validate_token(&req.id, "id")?;
    storage::get_meta(ctx, &req.id).await
}

async fn resolve_local(
    ctx: &Context,
    root_dir: &Path,
    req: ResolveLocalReq,
) -> Result<ResolveLocalRes, KernelError> {
    validate_token(&req.id, "id")?;
    let meta = storage::get_meta(ctx, &req.id).await?;
    let host_path = confine_stored_path(root_dir, &meta.scope_id, &meta.id, &meta.name)?;
    let _ = open_regular_nofollow(&host_path)?;
    Ok(ResolveLocalRes {
        host_path: host_path.to_string_lossy().into_owned(),
        name: meta.name,
        mime_type: meta.mime_type,
        size_bytes: meta.size_bytes,
    })
}

async fn resolve_for_session(
    ctx: &Context,
    root_dir: &Path,
    req: ResolveForSessionReq,
) -> Result<ResolveForSessionRes, KernelError> {
    if req.session_id.trim().is_empty() {
        return Err(KernelError::plugin("invalid_input", "invalid session_id"));
    }
    let local = resolve_local(ctx, root_dir, ResolveLocalReq { id: req.id }).await?;
    Ok(ResolveForSessionRes {
        session_path: local.host_path.clone(),
        host_path: local.host_path,
        name: local.name,
        mime_type: local.mime_type,
        size_bytes: local.size_bytes,
    })
}

async fn delete(
    ctx: &Context,
    root_dir: &Path,
    req: DeleteFileReq,
) -> Result<serde_json::Value, KernelError> {
    validate_token(&req.id, "id")?;
    let meta = storage::get_meta(ctx, &req.id).await?;
    if let Ok(path) = confine_stored_path(root_dir, &meta.scope_id, &meta.id, &meta.name) {
        let _ = fs::remove_file(&path);
        if let Some(parent) = path.parent() {
            let _ = fs::remove_dir(parent);
        }
    }
    storage::delete_meta(ctx, &meta.id).await?;
    Ok(json!({ "deleted": true }))
}

fn write_base64_file(encoded: &str, dest_path: &Path) -> Result<u64, KernelError> {
    let bytes = STANDARD
        .decode(encoded)
        .map_err(|err| KernelError::plugin("invalid_input", format!("invalid base64: {err}")))?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(KernelError::plugin(
            "payload_too_large",
            "file exceeds maximum size",
        ));
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dest_path)
        .map_err(|err| KernelError::plugin("io_error", err.to_string()))?;
    file.write_all(&bytes)
        .map_err(|err| KernelError::plugin("io_error", err.to_string()))?;
    file.flush()
        .map_err(|err| KernelError::plugin("io_error", err.to_string()))?;
    Ok(bytes.len() as u64)
}

fn move_staged_file(
    staging_dir: &Path,
    staged_name: &str,
    dest_path: &Path,
) -> Result<u64, KernelError> {
    let staged_path = confine_staged_name(staging_dir, staged_name)?;
    let mut source = open_regular_nofollow(&staged_path)?;
    let size_bytes = copy_bounded(&mut source, dest_path, MAX_FILE_BYTES)?;
    drop(source);
    let _ = fs::remove_file(&staged_path);
    Ok(size_bytes)
}

async fn persist_meta(
    ctx: &Context,
    target_dir: &Path,
    meta: AttachmentMeta,
) -> Result<AttachmentRef, KernelError> {
    if let Err(err) = storage::put_meta(ctx, &meta).await {
        let _ = fs::remove_dir_all(target_dir);
        return Err(err);
    }
    Ok(AttachmentRef {
        id: meta.id,
        name: meta.name,
        mime_type: meta.mime_type,
        size_bytes: meta.size_bytes,
    })
}

fn normalize_mime(mime: &str) -> String {
    let trimmed = mime.trim();
    if trimmed.is_empty() {
        "application/octet-stream".to_owned()
    } else {
        trimmed.to_owned()
    }
}
