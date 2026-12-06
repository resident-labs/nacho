use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::Path;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::json;

use crate::state::{AppState, MAX_SYNC_FILE_BYTES, safe_rel_path, should_skip_rel};

pub const MAX_SNAPSHOT_FILE_BYTES: u64 = MAX_SYNC_FILE_BYTES;
pub const MAX_SNAPSHOT_TOTAL_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_WALK_ENTRIES: usize = 10_000;
pub const MAX_WALK_PATH_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone, Copy)]
pub struct WalkLimits {
    pub max_entries: usize,
    pub max_path_bytes: usize,
}

impl WalkLimits {
    pub const DEFAULT: Self = Self {
        max_entries: MAX_WALK_ENTRIES,
        max_path_bytes: MAX_WALK_PATH_BYTES,
    };
}

struct WalkBudget {
    limits: WalkLimits,
    entries: usize,
    path_bytes: usize,
}

#[derive(Debug, Deserialize)]
pub struct ReadFileReq {
    pub path: String,
    #[serde(default)]
    pub start_line: Option<u32>,
    #[serde(default)]
    pub end_line: Option<u32>,
}

#[derive(Debug, Deserialize)]
pub struct WriteFileReq {
    pub path: String,
    pub content: String,
}

#[derive(Debug, Deserialize)]
pub struct DeleteFileReq {
    pub path: String,
}

#[derive(Debug, Deserialize, Default)]
pub struct ListFilesReq {
    #[serde(default)]
    pub path: Option<String>,
}

fn err_resp(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    (
        status,
        Json(json!({ "ok": false, "code": code, "error": code, "message": message.into() })),
    )
        .into_response()
}

fn uninitialized_resp() -> Response {
    err_resp(
        StatusCode::CONFLICT,
        "checkout_uninitialized",
        "Workspace checkout is not initialized; call /hydrate first",
    )
}

fn normalize_prefix(raw: Option<&str>) -> String {
    let trimmed = raw
        .unwrap_or_default()
        .trim()
        .trim_start_matches("./")
        .trim_start_matches('/');
    if trimmed == "." {
        String::new()
    } else {
        trimmed.trim_end_matches('/').to_owned()
    }
}

fn slice_lines(content: &str, start: Option<u32>, end: Option<u32>) -> String {
    let lines: Vec<&str> = content.lines().collect();
    let total = lines.len() as u32;
    let first = start.unwrap_or(1).max(1);
    let last = end.unwrap_or(total).min(total);
    if first > total || last < first {
        return String::new();
    }
    lines
        .iter()
        .enumerate()
        .filter(|(idx, _)| {
            let num = *idx as u32 + 1;
            num >= first && num <= last
        })
        .map(|(_, line)| *line)
        .collect::<Vec<&str>>()
        .join("\n")
}

fn diff_counts(old_text: &str, new_text: &str) -> (u32, u32) {
    let old_lines: Vec<&str> = old_text.lines().collect();
    let new_lines: Vec<&str> = new_text.lines().collect();
    if old_lines.len() > 1200 || new_lines.len() > 1200 {
        return (new_lines.len() as u32, old_lines.len() as u32);
    }
    let mut table = vec![vec![0u32; new_lines.len() + 1]; old_lines.len() + 1];
    for (i, o) in old_lines.iter().enumerate() {
        for (j, n) in new_lines.iter().enumerate() {
            table[i + 1][j + 1] = if o == n {
                table[i][j] + 1
            } else {
                table[i][j + 1].max(table[i + 1][j])
            };
        }
    }
    let common = table[old_lines.len()][new_lines.len()];
    (new_lines.len() as u32 - common, old_lines.len() as u32 - common)
}

fn collect_files(root: &Path, dir: &Path, prefix: &str, out: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(rel) = path.strip_prefix(root) else {
            continue;
        };
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if should_skip_rel(&rel_str) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_dir() {
            collect_files(root, &path, prefix, out);
        } else if meta.is_file() && (prefix.is_empty() || rel_str.starts_with(prefix)) {
            out.push(rel_str);
        }
    }
}

pub async fn read_file(State(state): State<AppState>, Json(req): Json<ReadFileReq>) -> Response {
    if !state.is_hydrated().await {
        return uninitialized_resp();
    }
    let Some(rel) = safe_rel_path(&req.path) else {
        return err_resp(StatusCode::BAD_REQUEST, "invalid_path", "invalid file path");
    };
    let _guard = state.workspace_lock.read().await;
    let target = state.workspace_dir.join(rel);
    let Ok(content) = fs::read_to_string(&target) else {
        return err_resp(
            StatusCode::NOT_FOUND,
            "not_found",
            format!("file not found: {}", req.path),
        );
    };
    let total_lines = content.lines().count() as u32;
    let body = if req.start_line.is_none() && req.end_line.is_none() {
        content
    } else {
        slice_lines(&content, req.start_line, req.end_line)
    };
    (
        StatusCode::OK,
        Json(json!({ "ok": true, "content": body, "total_lines": total_lines })),
    )
        .into_response()
}

pub async fn write_file(State(state): State<AppState>, Json(req): Json<WriteFileReq>) -> Response {
    let Some(_writer) = state.try_enter_writer() else {
        return err_resp(StatusCode::CONFLICT, "container_busy", "container_busy");
    };
    if !state.is_hydrated().await {
        return uninitialized_resp();
    }
    let Some(rel) = safe_rel_path(&req.path) else {
        return err_resp(StatusCode::BAD_REQUEST, "invalid_path", "invalid file path");
    };
    let _guard = state.workspace_lock.write().await;
    let target = state.workspace_dir.join(rel);
    let previous = fs::read_to_string(&target).unwrap_or_default();
    let (additions, deletions) = diff_counts(&previous, &req.content);
    if let Some(parent) = target.parent()
        && let Err(err) = fs::create_dir_all(parent)
    {
        return err_resp(StatusCode::INTERNAL_SERVER_ERROR, "io_error", err.to_string());
    }
    if let Err(err) = fs::write(&target, &req.content) {
        return err_resp(StatusCode::INTERNAL_SERVER_ERROR, "io_error", err.to_string());
    }
    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "bytes": req.content.len(),
            "additions": additions,
            "deletions": deletions,
        })),
    )
        .into_response()
}

pub async fn delete_file(
    State(state): State<AppState>,
    Json(req): Json<DeleteFileReq>,
) -> Response {
    let Some(_writer) = state.try_enter_writer() else {
        return err_resp(StatusCode::CONFLICT, "container_busy", "container_busy");
    };
    if !state.is_hydrated().await {
        return uninitialized_resp();
    }
    let Some(rel) = safe_rel_path(&req.path) else {
        return err_resp(StatusCode::BAD_REQUEST, "invalid_path", "invalid file path");
    };
    let _guard = state.workspace_lock.write().await;
    let target = state.workspace_dir.join(rel);
    let deleted = if target.exists() {
        if let Err(err) = fs::remove_file(&target) {
            return err_resp(StatusCode::INTERNAL_SERVER_ERROR, "io_error", err.to_string());
        }
        true
    } else {
        false
    };
    (StatusCode::OK, Json(json!({ "ok": true, "deleted": deleted }))).into_response()
}

fn walk_dir_bounded(
    root: &Path,
    dir: &Path,
    budget: &mut WalkBudget,
    out: &mut BTreeMap<String, u64>,
) -> Result<(), String> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(rel) = path.strip_prefix(root) else {
            continue;
        };
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if should_skip_rel(&rel_str) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_dir() {
            walk_dir_bounded(root, &path, budget, out)?;
        } else if meta.is_file() {
            let next_entries = budget.entries.saturating_add(1);
            if next_entries > budget.limits.max_entries {
                return Err(format!(
                    "workspace exceeds {} file entry limit at {rel_str}",
                    budget.limits.max_entries
                ));
            }
            let next_path_bytes = budget.path_bytes.saturating_add(rel_str.len());
            if next_path_bytes > budget.limits.max_path_bytes {
                return Err(format!(
                    "workspace path metadata exceeds {} byte limit at {rel_str}",
                    budget.limits.max_path_bytes
                ));
            }
            budget.entries = next_entries;
            budget.path_bytes = next_path_bytes;
            out.insert(rel_str, meta.len());
        }
    }
    Ok(())
}

pub fn collect_file_sizes_bounded(
    root: &Path,
    limits: WalkLimits,
) -> Result<BTreeMap<String, u64>, String> {
    let mut sizes = BTreeMap::new();
    let mut budget = WalkBudget {
        limits,
        entries: 0,
        path_bytes: 0,
    };
    walk_dir_bounded(root, root, &mut budget, &mut sizes)?;
    Ok(sizes)
}

pub fn read_file_bounded(
    path: &Path,
    max_bytes: usize,
    rel: &str,
) -> Result<Option<Vec<u8>>, String> {
    let Ok(file) = fs::File::open(path) else {
        return Ok(None);
    };
    let take_limit = (max_bytes as u64).saturating_add(1);
    let mut buf = Vec::new();
    if file.take(take_limit).read_to_end(&mut buf).is_err() {
        return Ok(None);
    }
    if buf.len() > max_bytes {
        return Err(format!(
            "snapshot file {rel} exceeds {max_bytes} byte limit"
        ));
    }
    Ok(Some(buf))
}

pub fn collect_snapshot_bounded(
    root: &Path,
    limits: WalkLimits,
    max_file_bytes: usize,
    max_total_bytes: usize,
) -> Result<BTreeMap<String, String>, String> {
    let entries = collect_file_sizes_bounded(root, limits)?;
    let mut files = BTreeMap::new();
    let mut total_bytes: usize = 0;
    for (rel, _) in entries {
        let remaining = max_total_bytes.saturating_sub(total_bytes);
        let allowance = max_file_bytes.min(remaining);
        let Some(bytes) = read_file_bounded(&root.join(&rel), allowance, &rel)? else {
            continue;
        };
        let Ok(content) = String::from_utf8(bytes) else {
            continue;
        };
        total_bytes = total_bytes.saturating_add(content.len());
        files.insert(rel, content);
    }
    Ok(files)
}

pub async fn list_files(State(state): State<AppState>, Json(req): Json<ListFilesReq>) -> Response {
    if !state.is_hydrated().await {
        return uninitialized_resp();
    }
    let _guard = state.workspace_lock.read().await;
    let prefix = normalize_prefix(req.path.as_deref());
    let mut files = Vec::new();
    collect_files(&state.workspace_dir, &state.workspace_dir, &prefix, &mut files);
    files.sort();
    (StatusCode::OK, Json(json!({ "ok": true, "files": files }))).into_response()
}

pub async fn file_sizes(State(state): State<AppState>) -> Response {
    if !state.is_hydrated().await {
        return uninitialized_resp();
    }
    let _guard = state.workspace_lock.read().await;
    match collect_file_sizes_bounded(&state.workspace_dir, WalkLimits::DEFAULT) {
        Ok(sizes) => (StatusCode::OK, Json(json!({ "ok": true, "sizes": sizes }))).into_response(),
        Err(message) => err_resp(StatusCode::PAYLOAD_TOO_LARGE, "sizes_too_large", message),
    }
}

pub async fn snapshot_files(State(state): State<AppState>) -> Response {
    if !state.is_hydrated().await {
        return uninitialized_resp();
    }
    let _guard = state.workspace_lock.read().await;
    match collect_snapshot_bounded(
        &state.workspace_dir,
        WalkLimits::DEFAULT,
        MAX_SNAPSHOT_FILE_BYTES as usize,
        MAX_SNAPSHOT_TOTAL_BYTES,
    ) {
        Ok(files) => (StatusCode::OK, Json(json!({ "ok": true, "files": files }))).into_response(),
        Err(message) => err_resp(StatusCode::PAYLOAD_TOO_LARGE, "snapshot_too_large", message),
    }
}
