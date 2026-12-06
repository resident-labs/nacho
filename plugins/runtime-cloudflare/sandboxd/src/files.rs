use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::state::{AppState, MAX_SYNC_FILE_BYTES, safe_rel_path, should_skip_rel};

const MAX_SEARCH_HITS: usize = 200;
const MAX_SEARCH_FILE_BYTES: u64 = 2 * 1024 * 1024;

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
pub struct EditFileReq {
    pub path: String,
    pub old_text: String,
    pub new_text: String,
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

#[derive(Debug, Deserialize)]
pub struct SearchFilesReq {
    pub query: String,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Serialize)]
struct SearchHit {
    path: String,
    line_no: u32,
    line: String,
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

pub async fn edit_file(State(state): State<AppState>, Json(req): Json<EditFileReq>) -> Response {
    let Some(_writer) = state.try_enter_writer() else {
        return err_resp(StatusCode::CONFLICT, "container_busy", "container_busy");
    };
    if !state.is_hydrated().await {
        return uninitialized_resp();
    }
    if req.old_text.is_empty() {
        return err_resp(
            StatusCode::BAD_REQUEST,
            "invalid_arguments",
            "old_text must not be empty",
        );
    }
    let Some(rel) = safe_rel_path(&req.path) else {
        return err_resp(StatusCode::BAD_REQUEST, "invalid_path", "invalid file path");
    };
    let _guard = state.workspace_lock.write().await;
    let target = state.workspace_dir.join(rel);
    let Ok(current) = fs::read_to_string(&target) else {
        return err_resp(
            StatusCode::NOT_FOUND,
            "not_found",
            format!("file not found: {}", req.path),
        );
    };
    if !current.contains(&req.old_text) {
        return err_resp(
            StatusCode::BAD_REQUEST,
            "old_text_not_found",
            "old_text was not found in the file",
        );
    }
    let updated = current.replacen(&req.old_text, &req.new_text, 1);
    if let Err(err) = fs::write(&target, updated) {
        return err_resp(StatusCode::INTERNAL_SERVER_ERROR, "io_error", err.to_string());
    }
    let (additions, deletions) = diff_counts(&req.old_text, &req.new_text);
    (
        StatusCode::OK,
        Json(json!({ "ok": true, "additions": additions, "deletions": deletions })),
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

pub async fn search_files(
    State(state): State<AppState>,
    Json(req): Json<SearchFilesReq>,
) -> Response {
    if !state.is_hydrated().await {
        return uninitialized_resp();
    }
    let _guard = state.workspace_lock.read().await;
    let prefix = normalize_prefix(req.path.as_deref());
    let limit = req.limit.unwrap_or(MAX_SEARCH_HITS).min(MAX_SEARCH_HITS);
    let needle = req.query.to_lowercase();
    let mut files = Vec::new();
    collect_files(&state.workspace_dir, &state.workspace_dir, &prefix, &mut files);
    files.sort();
    let mut hits = Vec::new();
    for rel in files {
        let path = state.workspace_dir.join(&rel);
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        if meta.len() > MAX_SEARCH_FILE_BYTES {
            continue;
        }
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
        for (idx, line) in content.lines().enumerate() {
            if line.to_lowercase().contains(&needle) {
                hits.push(SearchHit {
                    path: rel.clone(),
                    line_no: idx as u32 + 1,
                    line: line.to_owned(),
                });
                if hits.len() >= limit {
                    return (StatusCode::OK, Json(json!({ "ok": true, "hits": hits })))
                        .into_response();
                }
            }
        }
    }
    (StatusCode::OK, Json(json!({ "ok": true, "hits": hits }))).into_response()
}

pub async fn snapshot_files(State(state): State<AppState>) -> Response {
    if !state.is_hydrated().await {
        return uninitialized_resp();
    }
    let _guard = state.workspace_lock.read().await;
    let mut paths = Vec::new();
    collect_files(&state.workspace_dir, &state.workspace_dir, "", &mut paths);
    paths.sort();
    let mut files = BTreeMap::new();
    for rel in paths {
        let path = state.workspace_dir.join(&rel);
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        if meta.len() > MAX_SYNC_FILE_BYTES {
            continue;
        }
        if let Ok(content) = fs::read_to_string(&path) {
            files.insert(rel, content);
        }
    }
    (StatusCode::OK, Json(json!({ "ok": true, "files": files }))).into_response()
}
