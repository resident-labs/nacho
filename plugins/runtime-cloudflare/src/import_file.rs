use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::Deserialize;

use crate::api::CloudflareConfig;
use crate::compute_proxy::compute_endpoint;
use crate::export_changes::{MAX_FILE_BYTES, validate_session_segment};
use crate::hydrate_repo::{
    build_no_redirect_client, read_checked_response, validate_ascii_identity,
};
use crate::stream_exec::{StreamExecError, validate_rel_path};

pub struct ImportFileReq {
    pub session_id: String,
    pub path: String,
    pub bytes: Vec<u8>,
    pub expected_generation: String,
    pub expected_workspace_id: String,
}

#[derive(Debug, Deserialize)]
pub struct ImportFileRes {
    pub path: String,
    pub size_bytes: usize,
    pub generation: String,
    pub workspace_id: String,
    pub created: bool,
}

fn validate_destination(path: &str) -> Result<(), StreamExecError> {
    validate_rel_path(path)?;
    let parts: Vec<_> = path.split('/').collect();
    if let [".attachments", id, name] = parts.as_slice()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        && name.len() <= 200
    {
        return Ok(());
    }
    Err(StreamExecError::new(
        "invalid_path",
        "expected .attachments/<id>/<name>",
    ))
}

pub(crate) async fn import_file_direct(
    config: &CloudflareConfig,
    req: &ImportFileReq,
) -> Result<ImportFileRes, StreamExecError> {
    validate_session_segment(&req.session_id)?;
    validate_destination(&req.path)?;
    let (generation, workspace) =
        validate_ascii_identity(&req.expected_generation, &req.expected_workspace_id)?;
    if req.bytes.len() > MAX_FILE_BYTES {
        return Err(StreamExecError::new(
            "payload_too_large",
            "file exceeds 10 MiB limit",
        ));
    }
    let url = compute_endpoint(config, &req.session_id, "files/import");
    let mut post = build_no_redirect_client()?
        .post(&url)
        .header("content-type", "application/octet-stream")
        .header("x-nacho-expected-generation", generation)
        .header("x-nacho-expected-workspace-id", workspace)
        .header("x-nacho-file-path", URL_SAFE_NO_PAD.encode(&req.path))
        .header("x-nacho-file-size", req.bytes.len())
        .body(req.bytes.clone());
    if let Some(token) = config.api_token.as_deref().filter(|t| !t.trim().is_empty()) {
        post = post.bearer_auth(token);
    }
    let resp = post
        .send()
        .await
        .map_err(|err| StreamExecError::new("cloudflare_http", err.to_string()))?;
    let raw = read_checked_response(&url, resp)
        .await
        .map_err(import_error)?;
    let receipt: ImportFileRes = serde_json::from_slice(&raw)
        .map_err(|_| StreamExecError::new("cloudflare_decode", "invalid file import receipt"))?;
    if receipt.generation != generation {
        return Err(StreamExecError::new(
            "sandbox_generation_changed",
            "import generation changed",
        ));
    }
    if receipt.workspace_id != workspace {
        return Err(StreamExecError::new(
            "workspace_mismatch",
            "import workspace changed",
        ));
    }
    if receipt.path != req.path || receipt.size_bytes != req.bytes.len() {
        return Err(StreamExecError::new(
            "cloudflare_decode",
            "import path or size mismatch",
        ));
    }
    Ok(receipt)
}

fn import_error(err: StreamExecError) -> StreamExecError {
    let code = match err.code.as_str() {
        "sandbox_generation_changed"
        | "workspace_mismatch"
        | "workspace_unbound"
        | "container_busy"
        | "sandbox_unavailable"
        | "payload_too_large"
        | "invalid_input"
        | "invalid_path"
        | "attachment_conflict"
        | "import_failed" => &err.code,
        _ => "cloudflare_http",
    };
    StreamExecError::new(code, "attachment import failed")
}
