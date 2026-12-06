use std::collections::BTreeSet;

use base64::Engine as _;
use nacho_contracts::http::{HttpRequest, HttpResponse};
use nacho_contracts::services;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::api::{CloudflareConfig, auth_headers};
use crate::compute_proxy;
use crate::host::{Host, call_json};
use crate::stream_exec::{
    StreamExecError, parse_export_http_error, validate_rel_path, validate_session_id,
};

pub const MAX_ENTRIES: usize = 200;
pub const MAX_FILE_BYTES: usize = 10 * 1024 * 1024;
pub const MAX_TOTAL_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_PATH_BYTES: usize = 4096;
pub const MAX_SUBJECTS: usize = 64;
pub const MAX_SUBJECT_BYTES: usize = 256;
pub const MAX_TOTAL_SUBJECTS_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportChangesReq {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_subpath: Option<String>,
    pub base_tree_sha: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_commit_sha: Option<String>,
    pub expected_generation: String,
    pub expected_workspace_id: String,
    pub max_entries: usize,
    pub max_file_bytes: usize,
    pub max_total_bytes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportChangesRes {
    pub generation: String,
    pub workspace_id: String,
    pub base_tree_sha: String,
    pub snapshot_tree_sha: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commit_subjects: Vec<String>,
    pub entries: Vec<ExportChangeEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExportChangeEntry {
    File {
        path: String,
        mode: String,
        bytes_base64: String,
        size_bytes: usize,
    },
    Delete {
        path: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MarkPublishedReq {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_subpath: Option<String>,
    pub snapshot_tree_sha: String,
    pub expected_generation: String,
    pub expected_workspace_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarkPublishedRes {
    pub generation: String,
    pub workspace_id: String,
    pub published_tree_sha: String,
}

struct EffectiveCaps {
    max_entries: usize,
    max_file_bytes: usize,
    max_total_bytes: usize,
}

fn validate_oid(raw: &str, field: &str) -> Result<String, StreamExecError> {
    let trimmed = raw.trim();
    if trimmed.len() != 40 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(StreamExecError::new(
            "invalid_input",
            format!("{field} must be a 40-character hexadecimal Git OID"),
        ));
    }
    Ok(trimmed.to_ascii_lowercase())
}

fn is_lower_hex_oid(raw: &str) -> bool {
    raw.len() == 40
        && raw
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn validate_identity<'a>(
    expected_gen: &'a str,
    expected_ws: &'a str,
) -> Result<(&'a str, &'a str), StreamExecError> {
    let gen_id = expected_gen.trim();
    let ws_id = expected_ws.trim();
    if gen_id.is_empty() || ws_id.is_empty() {
        return Err(StreamExecError::new(
            "invalid_input",
            "expected_generation and expected_workspace_id are required",
        ));
    }
    Ok((gen_id, ws_id))
}

fn validate_entry_path(path: &str) -> Result<(), StreamExecError> {
    if path.is_empty()
        || path.len() > MAX_PATH_BYTES
        || path.starts_with('/')
        || path.starts_with('\\')
        || path.contains('\\')
        || path.chars().any(char::is_control)
        || path
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == ".." || seg == ".git")
    {
        return Err(StreamExecError::new(
            "cloudflare_decode",
            "exported entry path is invalid",
        ));
    }
    Ok(())
}

pub(crate) async fn export_changes_via_host<H: Host>(
    host: &H,
    config: &CloudflareConfig,
    req: &ExportChangesReq,
) -> Result<ExportChangesRes, StreamExecError> {
    validate_session_id(&req.session_id)?;
    let (expected_gen, expected_ws) =
        validate_identity(&req.expected_generation, &req.expected_workspace_id)?;
    let base_tree_sha = validate_oid(&req.base_tree_sha, "base_tree_sha")?;
    let base_commit_sha = match req
        .base_commit_sha
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(sha) => Some(validate_oid(sha, "base_commit_sha")?),
        None => None,
    };
    if let Some(subpath) = req.repo_subpath.as_deref().filter(|s| !s.is_empty()) {
        validate_rel_path(subpath)?;
    }
    let caps = EffectiveCaps {
        max_entries: req.max_entries.min(MAX_ENTRIES),
        max_file_bytes: req.max_file_bytes.min(MAX_FILE_BYTES),
        max_total_bytes: req.max_total_bytes.min(MAX_TOTAL_BYTES),
    };
    let body = build_export_body(
        req,
        &base_tree_sha,
        base_commit_sha.as_deref(),
        (expected_gen, expected_ws),
        &caps,
    );
    let url = compute_proxy::compute_endpoint(config, &req.session_id, "changes/export");
    let resp = post_json(host, config, &url, body).await?;
    let parsed: ExportChangesRes = serde_json::from_str(&resp.body)
        .map_err(|err| StreamExecError::new("cloudflare_decode", err.to_string()))?;
    validate_export_changes_response(&parsed, expected_gen, expected_ws, &base_tree_sha, &caps)?;
    Ok(parsed)
}

fn build_export_body(
    req: &ExportChangesReq,
    base_tree_sha: &str,
    base_commit_sha: Option<&str>,
    identity: (&str, &str),
    caps: &EffectiveCaps,
) -> Value {
    let mut map = Map::new();
    if let Some(subpath) = req.repo_subpath.as_deref().filter(|s| !s.is_empty()) {
        map.insert("repo_subpath".to_owned(), Value::String(subpath.to_owned()));
    }
    map.insert(
        "base_tree_sha".to_owned(),
        Value::String(base_tree_sha.to_owned()),
    );
    if let Some(commit) = base_commit_sha {
        map.insert(
            "base_commit_sha".to_owned(),
            Value::String(commit.to_owned()),
        );
    }
    map.insert(
        "expected_generation".to_owned(),
        Value::String(identity.0.to_owned()),
    );
    map.insert(
        "expected_workspace_id".to_owned(),
        Value::String(identity.1.to_owned()),
    );
    map.insert("max_entries".to_owned(), Value::from(caps.max_entries));
    map.insert(
        "max_file_bytes".to_owned(),
        Value::from(caps.max_file_bytes),
    );
    map.insert(
        "max_total_bytes".to_owned(),
        Value::from(caps.max_total_bytes),
    );
    Value::Object(map)
}

pub(crate) async fn mark_published_via_host<H: Host>(
    host: &H,
    config: &CloudflareConfig,
    req: &MarkPublishedReq,
) -> Result<MarkPublishedRes, StreamExecError> {
    validate_session_id(&req.session_id)?;
    let (expected_gen, expected_ws) =
        validate_identity(&req.expected_generation, &req.expected_workspace_id)?;
    let snapshot_tree_sha = validate_oid(&req.snapshot_tree_sha, "snapshot_tree_sha")?;
    if let Some(subpath) = req.repo_subpath.as_deref().filter(|s| !s.is_empty()) {
        validate_rel_path(subpath)?;
    }
    let mut map = Map::new();
    if let Some(subpath) = req.repo_subpath.as_deref().filter(|s| !s.is_empty()) {
        map.insert("repo_subpath".to_owned(), Value::String(subpath.to_owned()));
    }
    map.insert(
        "snapshot_tree_sha".to_owned(),
        Value::String(snapshot_tree_sha.clone()),
    );
    map.insert(
        "expected_generation".to_owned(),
        Value::String(expected_gen.to_owned()),
    );
    map.insert(
        "expected_workspace_id".to_owned(),
        Value::String(expected_ws.to_owned()),
    );
    let url = compute_proxy::compute_endpoint(config, &req.session_id, "changes/published");
    let resp = post_json(host, config, &url, Value::Object(map)).await?;
    let parsed: MarkPublishedRes = serde_json::from_str(&resp.body)
        .map_err(|err| StreamExecError::new("cloudflare_decode", err.to_string()))?;
    validate_mark_published_response(&parsed, expected_gen, expected_ws, &snapshot_tree_sha)?;
    Ok(parsed)
}

async fn post_json<H: Host>(
    host: &H,
    config: &CloudflareConfig,
    url: &str,
    body: Value,
) -> Result<HttpResponse, StreamExecError> {
    let mut headers = auth_headers(config);
    headers.insert("content-type".to_owned(), "application/json".to_owned());
    let http_req = HttpRequest {
        method: "POST".to_owned(),
        url: url.to_owned(),
        headers,
        body: Some(body.to_string()),
    };
    let resp: HttpResponse = call_json(host, services::HTTP, "request", &http_req).await?;
    if resp.status >= 400 {
        return Err(parse_export_http_error(url, resp.status, &resp.body));
    }
    Ok(resp)
}

fn validate_export_changes_response(
    parsed: &ExportChangesRes,
    expected_gen: &str,
    expected_ws: &str,
    base_tree_sha: &str,
    caps: &EffectiveCaps,
) -> Result<(), StreamExecError> {
    if parsed.generation.trim() != expected_gen {
        return Err(StreamExecError::new(
            "sandbox_generation_changed",
            "changeset generation does not match expected generation",
        ));
    }
    if parsed.workspace_id.trim() != expected_ws {
        return Err(StreamExecError::new(
            "workspace_mismatch",
            "changeset workspace_id does not match expected workspace_id",
        ));
    }
    if parsed.base_tree_sha != base_tree_sha {
        return Err(StreamExecError::new(
            "cloudflare_decode",
            "response base_tree_sha does not match requested base_tree_sha",
        ));
    }
    if !is_lower_hex_oid(&parsed.snapshot_tree_sha) {
        return Err(StreamExecError::new(
            "cloudflare_decode",
            "response snapshot_tree_sha must be a 40-character lowercase hex OID",
        ));
    }
    if parsed.entries.is_empty() != (parsed.snapshot_tree_sha == parsed.base_tree_sha) {
        return Err(StreamExecError::new(
            "cloudflare_decode",
            "entries emptiness must match snapshot_tree_sha == base_tree_sha",
        ));
    }
    validate_subjects(&parsed.commit_subjects)?;
    validate_entries(&parsed.entries, caps)
}

fn validate_subjects(subjects: &[String]) -> Result<(), StreamExecError> {
    if subjects.len() > MAX_SUBJECTS {
        return Err(StreamExecError::new(
            "cloudflare_decode",
            "commit_subjects count exceeds maximum",
        ));
    }
    let mut total = 0_usize;
    for subject in subjects {
        if subject.len() > MAX_SUBJECT_BYTES {
            return Err(StreamExecError::new(
                "cloudflare_decode",
                "commit subject exceeds maximum byte length",
            ));
        }
        total = total
            .checked_add(subject.len())
            .filter(|&sum| sum <= MAX_TOTAL_SUBJECTS_BYTES)
            .ok_or_else(|| {
                StreamExecError::new(
                    "cloudflare_decode",
                    "total commit_subjects bytes exceed maximum",
                )
            })?;
    }
    Ok(())
}

fn validate_entries(
    entries: &[ExportChangeEntry],
    caps: &EffectiveCaps,
) -> Result<(), StreamExecError> {
    if entries.len() > caps.max_entries {
        return Err(StreamExecError::new(
            "payload_too_large",
            "exported entry count exceeds max_entries limit",
        ));
    }
    let mut seen = BTreeSet::new();
    let mut total_bytes = 0_usize;
    for entry in entries {
        match entry {
            ExportChangeEntry::Delete { path } => {
                validate_entry_path(path)?;
                if !seen.insert(path.as_str()) {
                    return Err(StreamExecError::new(
                        "cloudflare_decode",
                        "duplicate entry path in changeset response",
                    ));
                }
            }
            ExportChangeEntry::File {
                path,
                mode,
                bytes_base64,
                size_bytes,
            } => {
                validate_entry_path(path)?;
                if !seen.insert(path.as_str()) {
                    return Err(StreamExecError::new(
                        "cloudflare_decode",
                        "duplicate entry path in changeset response",
                    ));
                }
                validate_file_entry(mode, bytes_base64, *size_bytes, caps, &mut total_bytes)?;
            }
        }
    }
    Ok(())
}

fn validate_file_entry(
    mode: &str,
    bytes_base64: &str,
    size_bytes: usize,
    caps: &EffectiveCaps,
    total_bytes: &mut usize,
) -> Result<(), StreamExecError> {
    if !matches!(mode, "100644" | "100755" | "120000") {
        return Err(StreamExecError::new(
            "unsupported_entry_type",
            format!("unsupported exported file mode: {mode}"),
        ));
    }
    if size_bytes > caps.max_file_bytes {
        return Err(StreamExecError::new(
            "payload_too_large",
            "exported file exceeds max_file_bytes limit",
        ));
    }
    let max_b64_len = caps.max_file_bytes.div_ceil(3).saturating_mul(4);
    if bytes_base64.len() > max_b64_len {
        return Err(StreamExecError::new(
            "payload_too_large",
            "encoded file exceeds max_file_bytes limit",
        ));
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(bytes_base64)
        .map_err(|err| StreamExecError::new("cloudflare_decode", err.to_string()))?;
    if decoded.len() != size_bytes {
        return Err(StreamExecError::new(
            "cloudflare_decode",
            "reported size_bytes does not match decoded byte length",
        ));
    }
    *total_bytes = total_bytes
        .checked_add(size_bytes)
        .filter(|&sum| sum <= caps.max_total_bytes)
        .ok_or_else(|| {
            StreamExecError::new(
                "payload_too_large",
                "exported changeset exceeds max_total_bytes limit",
            )
        })?;
    Ok(())
}

fn validate_mark_published_response(
    parsed: &MarkPublishedRes,
    expected_gen: &str,
    expected_ws: &str,
    snapshot_tree_sha: &str,
) -> Result<(), StreamExecError> {
    if parsed.generation.trim() != expected_gen {
        return Err(StreamExecError::new(
            "sandbox_generation_changed",
            "published response generation does not match expected generation",
        ));
    }
    if parsed.workspace_id.trim() != expected_ws {
        return Err(StreamExecError::new(
            "workspace_mismatch",
            "published response workspace_id does not match expected workspace_id",
        ));
    }
    if parsed.published_tree_sha != snapshot_tree_sha {
        return Err(StreamExecError::new(
            "cloudflare_decode",
            "published_tree_sha does not match requested snapshot_tree_sha",
        ));
    }
    Ok(())
}
