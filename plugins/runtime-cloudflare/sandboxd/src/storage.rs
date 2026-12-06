use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};

use axum::Json;
use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

use crate::state::AppState;

pub const MAX_ARCHIVE_BYTES: usize = 96 * 1024 * 1024;
const STREAM_CHUNK_BYTES: usize = 64 * 1024;
static EXPORT_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Deserialize)]
pub struct ScopeQuery {
    pub scope: String,
}

fn scope_dir(state: &AppState, scope: &str) -> Option<PathBuf> {
    match scope {
        "persist" => Some(state.persist_dir.clone()),
        "cargo" => Some(state.cargo_home.join("registry").join("cache")),
        "workspace" => Some(state.workspace_dir.clone()),
        _ => None,
    }
}

fn dir_has_entries(dir: &Path) -> bool {
    std::fs::read_dir(dir)
        .ok()
        .and_then(|mut it| it.next())
        .is_some()
}

fn temp_archive_path(scope: &str) -> PathBuf {
    let seq = EXPORT_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    std::env::temp_dir().join(format!("nacho-export-{scope}-{pid}-{seq}.tar.zst"))
}

fn error_response(status: StatusCode, msg: &str) -> Response {
    (status, Json(json!({ "ok": false, "error": msg }))).into_response()
}

pub async fn export_scope(
    State(state): State<AppState>,
    Query(query): Query<ScopeQuery>,
) -> Response {
    let Some(dir) = scope_dir(&state, &query.scope) else {
        return error_response(StatusCode::BAD_REQUEST, "unsupported storage scope");
    };
    if !dir_has_entries(&dir) {
        return StatusCode::NO_CONTENT.into_response();
    }
    let archive = temp_archive_path(&query.scope);
    let status = Command::new("tar")
        .arg("--zstd")
        .arg("-cf")
        .arg(&archive)
        .arg("-C")
        .arg(&dir)
        .arg(".")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;
    if !status.map(|s| s.success()).unwrap_or(false) {
        let _ = tokio::fs::remove_file(&archive).await;
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, "archive export failed");
    }
    stream_archive(&archive).await
}

async fn stream_archive(archive: &Path) -> Response {
    let Ok(meta) = tokio::fs::metadata(archive).await else {
        let _ = tokio::fs::remove_file(archive).await;
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, "archive missing");
    };
    let len = meta.len();
    if len == 0 {
        let _ = tokio::fs::remove_file(archive).await;
        return StatusCode::NO_CONTENT.into_response();
    }
    if len > MAX_ARCHIVE_BYTES as u64 {
        let _ = tokio::fs::remove_file(archive).await;
        return error_response(StatusCode::PAYLOAD_TOO_LARGE, "archive exceeds size cap");
    }
    let Ok(file) = tokio::fs::File::open(archive).await else {
        let _ = tokio::fs::remove_file(archive).await;
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, "archive open failed");
    };
    let _ = tokio::fs::remove_file(archive).await;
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
    if let Ok(val) = HeaderValue::from_str(&len.to_string()) {
        headers.insert(header::CONTENT_LENGTH, val);
    }
    resp
}

pub async fn import_scope(
    State(state): State<AppState>,
    Query(query): Query<ScopeQuery>,
    body: Body,
) -> Response {
    let Some(dir) = scope_dir(&state, &query.scope) else {
        return error_response(StatusCode::BAD_REQUEST, "unsupported storage scope");
    };
    if tokio::fs::create_dir_all(&dir).await.is_err() {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, "failed to create dir");
    }
    let Ok(mut child) = Command::new("tar")
        .arg("--zstd")
        .arg("--no-same-owner")
        .arg("-xf")
        .arg("-")
        .arg("-C")
        .arg(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, "failed to start tar");
    };
    let bytes = match pipe_body_to_child(&mut child, body).await {
        Ok(n) => n,
        Err((status, msg)) => return error_response(status, msg),
    };
    let ok = child.wait().await.map(|s| s.success()).unwrap_or(false);
    if !ok {
        return error_response(StatusCode::BAD_REQUEST, "archive extract failed");
    }
    if query.scope == "workspace" {
        state.mark_hydrated().await;
    }
    (
        StatusCode::OK,
        Json(json!({ "ok": true, "scope": query.scope, "bytes": bytes })),
    )
        .into_response()
}

async fn pipe_body_to_child(
    child: &mut tokio::process::Child,
    body: Body,
) -> Result<usize, (StatusCode, &'static str)> {
    let Some(mut stdin) = child.stdin.take() else {
        let _ = child.kill().await;
        return Err((StatusCode::INTERNAL_SERVER_ERROR, "missing tar stdin"));
    };
    let mut stream = body.into_data_stream();
    let mut total = 0_usize;
    while let Some(chunk) = stream.next().await {
        let Ok(bytes) = chunk else {
            let _ = child.kill().await;
            return Err((StatusCode::BAD_REQUEST, "stream read failed"));
        };
        total = total.saturating_add(bytes.len());
        if total > MAX_ARCHIVE_BYTES {
            let _ = child.kill().await;
            return Err((StatusCode::PAYLOAD_TOO_LARGE, "archive exceeds size cap"));
        }
        if stdin.write_all(&bytes).await.is_err() {
            let _ = child.kill().await;
            return Err((StatusCode::BAD_REQUEST, "tar write failed"));
        }
    }
    let _ = stdin.shutdown().await;
    Ok(total)
}
