use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::{Query, State};
use axum::http::{HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::json;
use tokio::io::AsyncReadExt;

use crate::archive::{
    ARCHIVE_META_VERSION, StageError, StageRequest, StagedArchive, WorkspaceMeta,
    dir_has_entries_strict, extract_zstd_tar_from_channel, parse_workspace_meta,
    scan_workspace_for_export, sha256_hex, stage_archive,
};
use crate::hydrate::clear_workspace_dir;
use crate::state::{AppState, MAX_WORKSPACE_ARCHIVE_BYTES, WorkspaceFreezeGuard};

pub const MAX_ARCHIVE_BYTES: usize = 96 * 1024 * 1024;
pub const MAX_META_BYTES: usize = 16 * 1024 * 1024;
const STREAM_CHUNK_BYTES: usize = 64 * 1024;
const HEADER_ARCHIVE_SHA256: &str = "x-archive-sha256";
const HEADER_FREEZE_LEASE_MS: &str = "x-freeze-lease-ms";
static EXPORT_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Deserialize)]
pub struct ScopeQuery {
    pub scope: String,
    #[serde(default)]
    pub empty: Option<String>,
    #[serde(default)]
    pub expected_generation: Option<String>,
}

impl ScopeQuery {
    fn is_empty_marker(&self) -> bool {
        matches!(self.empty.as_deref(), Some("1" | "true"))
    }
}

fn scope_dir(state: &AppState, scope: &str) -> Option<PathBuf> {
    match scope {
        "workspace" => Some(state.workspace_dir.clone()),
        "persist" => Some(state.persist_dir.clone()),
        "cargo" => Some(state.cargo_home.join("registry").join("cache")),
        _ => None,
    }
}

fn scope_max_bytes(state: &AppState, scope: &str) -> usize {
    if scope == "workspace" {
        state.max_workspace_archive_bytes
    } else {
        MAX_ARCHIVE_BYTES
    }
}

pub fn max_import_body_bytes() -> usize {
    MAX_WORKSPACE_ARCHIVE_BYTES.max(MAX_ARCHIVE_BYTES)
}

fn temp_archive_path(scope: &str) -> PathBuf {
    let seq = EXPORT_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    std::env::temp_dir().join(format!("nacho-export-{scope}-{pid}-{seq}.tar.zst"))
}

fn error_response(status: StatusCode, msg: &str) -> Response {
    (status, Json(json!({ "ok": false, "error": msg }))).into_response()
}

pub async fn abort_export(State(state): State<AppState>) -> Response {
    state.abort_workspace_export();
    (StatusCode::OK, Json(json!({ "ok": true }))).into_response()
}

pub async fn export_meta(
    State(state): State<AppState>,
    Query(query): Query<ScopeQuery>,
) -> Response {
    if query.scope != "workspace" {
        return error_response(StatusCode::BAD_REQUEST, "unsupported storage scope");
    }
    if let Some(expected) = query.expected_generation.as_deref()
        && expected != state.generation
    {
        return error_response(StatusCode::CONFLICT, "generation_mismatch");
    }
    let (hydrated, baseline_hashes) = state.snapshot_meta().await;
    let meta = WorkspaceMeta {
        version: ARCHIVE_META_VERSION,
        hydrated,
        baseline_hashes,
    };
    let Ok(bytes) = serde_json::to_vec(&meta) else {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, "meta serialize failed");
    };
    if bytes.len() > MAX_META_BYTES {
        return error_response(StatusCode::PAYLOAD_TOO_LARGE, "workspace_meta_too_large");
    }
    let sha = sha256_hex(&bytes);
    let len = bytes.len();
    let mut resp = Response::new(Body::from(bytes));
    let headers = resp.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    if let Ok(val) = HeaderValue::from_str(&len.to_string()) {
        headers.insert(header::CONTENT_LENGTH, val);
    }
    if let Ok(val) = HeaderValue::from_str(&sha) {
        headers.insert(HeaderName::from_static(HEADER_ARCHIVE_SHA256), val);
    }
    resp
}

pub async fn import_meta(
    State(state): State<AppState>,
    Query(query): Query<ScopeQuery>,
    body: Bytes,
) -> Response {
    if query.scope != "workspace" {
        return error_response(StatusCode::BAD_REQUEST, "unsupported storage scope");
    }
    let Some(_writer_guard) = state.try_enter_writer() else {
        return error_response(StatusCode::CONFLICT, "container_busy");
    };
    let _ws_guard = state.workspace_lock.write().await;
    if body.len() > MAX_META_BYTES {
        return error_response(StatusCode::PAYLOAD_TOO_LARGE, "workspace_meta_too_large");
    }
    let meta = match parse_workspace_meta(&body) {
        Ok(m) => m,
        Err(err) => return error_response(StatusCode::BAD_REQUEST, &err),
    };
    state.restore_meta(meta.hydrated, meta.baseline_hashes).await;
    let hydrated = state.is_hydrated().await;
    let workspace_id = state.workspace_id().await;
    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "scope": "workspace",
            "hydrated": hydrated,
            "workspace_id": workspace_id,
        })),
    )
        .into_response()
}

pub async fn export_scope(
    State(state): State<AppState>,
    Query(query): Query<ScopeQuery>,
) -> Response {
    if query.scope == "workspace" {
        return export_workspace(&state, query.expected_generation.as_deref()).await;
    }
    let Some(dir) = scope_dir(&state, &query.scope) else {
        return error_response(StatusCode::BAD_REQUEST, "unsupported storage scope");
    };
    let has_entries = match dir_has_entries_strict(&dir) {
        Ok(v) => v,
        Err(err) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &err),
    };
    if !has_entries {
        return StatusCode::NO_CONTENT.into_response();
    }
    let archive_path = temp_archive_path(&query.scope);
    let req = StageRequest {
        dir,
        excludes: Vec::new(),
        max_bytes: MAX_ARCHIVE_BYTES,
        archive_path: archive_path.clone(),
    };
    finish_staged_export(req, archive_path, None, None).await
}

async fn export_workspace(state: &AppState, expected_generation: Option<&str>) -> Response {
    if let Some(expected) = expected_generation
        && expected != state.generation
    {
        return error_response(StatusCode::CONFLICT, "generation_mismatch");
    }
    let freeze_guard = match state.try_freeze_workspace_export() {
        Ok(guard) => guard,
        Err(reason) => return error_response(StatusCode::CONFLICT, reason),
    };
    let ws_dir = state.workspace_dir.clone();
    let scan = match tokio::task::spawn_blocking(move || scan_workspace_for_export(&ws_dir)).await {
        Ok(Ok(scan)) => scan,
        Ok(Err(err)) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &err),
        Err(err) => {
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("workspace scan task failed: {err}"),
            );
        }
    };
    let lease_ms = state.freeze_lease.as_millis().to_string();
    if !scan.has_entries {
        freeze_guard.commit_freeze();
        let mut resp = StatusCode::NO_CONTENT.into_response();
        if let Ok(val) = HeaderValue::from_str(&lease_ms) {
            resp.headers_mut()
                .insert(HeaderName::from_static(HEADER_FREEZE_LEASE_MS), val);
        }
        return resp;
    }
    let archive_path = temp_archive_path("workspace");
    let req = StageRequest {
        dir: state.workspace_dir.clone(),
        excludes: scan.excludes,
        max_bytes: state.max_workspace_archive_bytes,
        archive_path: archive_path.clone(),
    };
    finish_staged_export(req, archive_path, Some(freeze_guard), Some(lease_ms)).await
}

async fn finish_staged_export(
    req: StageRequest,
    archive_path: PathBuf,
    freeze_guard: Option<WorkspaceFreezeGuard>,
    lease_ms: Option<String>,
) -> Response {
    let staged = match tokio::task::spawn_blocking(move || stage_archive(req)).await {
        Ok(Ok(staged)) => staged,
        Ok(Err(StageError::TooLarge)) => {
            return error_response(StatusCode::PAYLOAD_TOO_LARGE, "workspace_too_large");
        }
        Ok(Err(StageError::Failed(msg))) => {
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &msg);
        }
        Err(err) => {
            let _ = tokio::fs::remove_file(&archive_path).await;
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("archive task failed: {err}"),
            );
        }
    };
    stream_archive(&archive_path, staged, freeze_guard, lease_ms).await
}

async fn stream_archive(
    archive: &Path,
    staged: StagedArchive,
    freeze_guard: Option<WorkspaceFreezeGuard>,
    lease_ms: Option<String>,
) -> Response {
    if staged.bytes == 0 {
        let _ = tokio::fs::remove_file(archive).await;
        if let Some(guard) = freeze_guard {
            guard.commit_freeze();
        }
        return StatusCode::NO_CONTENT.into_response();
    }
    let Ok(file) = tokio::fs::File::open(archive).await else {
        let _ = tokio::fs::remove_file(archive).await;
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, "archive open failed");
    };
    let _ = tokio::fs::remove_file(archive).await;
    if let Some(guard) = freeze_guard {
        guard.commit_freeze();
    }
    let stream = futures_util::stream::try_unfold(file, |mut f| async move {
        let mut buf = vec![0_u8; STREAM_CHUNK_BYTES];
        let n = f.read(&mut buf).await?;
        if n == 0 {
            Ok::<_, std::io::Error>(None)
        } else {
            buf.truncate(n);
            Ok(Some((buf, f)))
        }
    });
    let mut resp = Response::new(Body::from_stream(stream));
    let headers = resp.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/zstd"),
    );
    if let Ok(val) = HeaderValue::from_str(&staged.bytes.to_string()) {
        headers.insert(header::CONTENT_LENGTH, val);
    }
    if let Ok(val) = HeaderValue::from_str(&staged.sha256_hex) {
        headers.insert(HeaderName::from_static(HEADER_ARCHIVE_SHA256), val);
    }
    if let Some(lease) = lease_ms
        && let Ok(val) = HeaderValue::from_str(&lease)
    {
        headers.insert(HeaderName::from_static(HEADER_FREEZE_LEASE_MS), val);
    }
    resp
}

pub async fn import_scope(
    State(state): State<AppState>,
    Query(query): Query<ScopeQuery>,
    body: Body,
) -> Response {
    if query.scope == "workspace" {
        return import_workspace(&state, query.is_empty_marker(), body).await;
    }
    let Some(dir) = scope_dir(&state, &query.scope) else {
        return error_response(StatusCode::BAD_REQUEST, "unsupported storage scope");
    };
    if tokio::fs::create_dir_all(&dir).await.is_err() {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, "failed to create dir");
    }
    let max_bytes = scope_max_bytes(&state, &query.scope);
    match stream_import_to_dir(&dir, body, max_bytes).await {
        Ok(bytes) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "scope": query.scope, "bytes": bytes })),
        )
            .into_response(),
        Err((status, msg)) => error_response(status, &msg),
    }
}

async fn import_workspace(state: &AppState, empty: bool, body: Body) -> Response {
    let Some(_writer_guard) = state.try_enter_writer() else {
        return error_response(StatusCode::CONFLICT, "container_busy");
    };
    let _ws_guard = state.workspace_lock.write().await;
    state.invalidate_workspace_id().await;
    if let Err(err) = clear_workspace_dir(&state.workspace_dir) {
        return error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("failed to clear workspace: {err}"),
        );
    }
    if empty {
        let workspace_id = state.mark_restored().await;
        return (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "scope": "workspace",
                "bytes": 0,
                "hydrated": true,
                "workspace_id": workspace_id,
            })),
        )
            .into_response();
    }
    let bytes = match stream_import_to_dir(
        &state.workspace_dir,
        body,
        state.max_workspace_archive_bytes,
    )
    .await
    {
        Ok(n) => n,
        Err((status, msg)) => {
            let _ = clear_workspace_dir(&state.workspace_dir);
            return error_response(status, &msg);
        }
    };
    let workspace_id = state.mark_restored().await;
    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "scope": "workspace",
            "bytes": bytes,
            "hydrated": true,
            "workspace_id": workspace_id,
        })),
    )
        .into_response()
}

async fn stream_import_to_dir(
    dir: &Path,
    body: Body,
    max_bytes: usize,
) -> Result<usize, (StatusCode, String)> {
    let (tx, rx) = tokio::sync::mpsc::channel::<bytes::Bytes>(16);
    let target_dir = dir.to_path_buf();
    let extract_task =
        tokio::task::spawn_blocking(move || extract_zstd_tar_from_channel(&target_dir, rx));
    let mut stream = body.into_data_stream();
    let mut total = 0_usize;
    let mut stream_err: Option<(StatusCode, String)> = None;
    while let Some(chunk) = stream.next().await {
        let Ok(bytes) = chunk else {
            stream_err = Some((StatusCode::BAD_REQUEST, "stream read failed".to_owned()));
            break;
        };
        total = total.saturating_add(bytes.len());
        if total > max_bytes {
            stream_err = Some((
                StatusCode::PAYLOAD_TOO_LARGE,
                "archive exceeds size cap".to_owned(),
            ));
            break;
        }
        if tx.send(bytes).await.is_err() {
            break;
        }
    }
    drop(tx);
    let extract_res = extract_task
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("extract join failed: {e}")))?;
    if let Some(err) = stream_err {
        return Err(err);
    }
    extract_res.map_err(|msg| (StatusCode::BAD_REQUEST, msg))?;
    Ok(total)
}
