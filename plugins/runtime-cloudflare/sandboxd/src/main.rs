mod archive;
mod changes;
mod exec;
mod export;
mod export_changes;
mod files;
mod hydrate;
mod hydrate_repo;
mod import;
mod state;
mod storage;
mod tar_unpack;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_persist;
mod ws_exec;

use std::net::SocketAddr;
use std::path::PathBuf;

use axum::extract::{DefaultBodyLimit, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Serialize;

use crate::state::AppState;

const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;

#[derive(Serialize)]
struct HealthRes {
    ok: bool,
    generation: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    workspace_id: Option<String>,
    workspace: String,
    persist_dir: String,
    hydrated: bool,
    uptime_secs: u64,
}

async fn health(State(state): State<AppState>) -> Json<HealthRes> {
    Json(HealthRes {
        ok: true,
        generation: state.generation.clone(),
        workspace_id: state.workspace_id().await,
        workspace: state.workspace_dir.to_string_lossy().into_owned(),
        persist_dir: state.persist_dir.to_string_lossy().into_owned(),
        hydrated: state.is_hydrated().await,
        uptime_secs: state.started_at.elapsed().as_secs(),
    })
}

pub fn router(state: AppState) -> Router {
    let storage_import = post(storage::import_scope)
        .layer(DefaultBodyLimit::max(storage::max_import_body_bytes()));
    let storage_meta = get(storage::export_meta)
        .post(storage::import_meta)
        .layer(DefaultBodyLimit::max(storage::MAX_META_BYTES));
    Router::new()
        .route("/health", get(health))
        .route("/hydrate", post(hydrate::hydrate))
        .route(
            "/hydrate/repo",
            post(hydrate_repo::hydrate_repo).layer(DefaultBodyLimit::disable()),
        )
        .route("/hydrate/probe", post(hydrate_repo::probe_repo))
        .route("/sync", post(hydrate::sync))
        .route("/reset", post(hydrate::reset))
        .route("/exec", post(exec::exec_sync))
        .route("/exec/stream", post(exec::exec_stream))
        .route("/exec/ws", get(ws_exec::exec_ws))
        .route("/files/read", post(files::read_file))
        .route("/files/write", post(files::write_file))
        .route("/files/delete", post(files::delete_file))
        .route("/files/list", post(files::list_files))
        .route("/files/sizes", post(files::file_sizes))
        .route("/files/snapshot", post(files::snapshot_files))
        .route("/files/export", post(export::export_file))
        .route(
            "/files/import",
            post(import::import_file).layer(DefaultBodyLimit::max(export_changes::MAX_FILE_BYTES)),
        )
        .route("/changes", get(changes::get_changes))
        .route("/changes/export", post(export_changes::export_changes))
        .route("/changes/published", post(export_changes::mark_published))
        .route("/storage/export", get(storage::export_scope))
        .route("/storage/export/abort", post(storage::abort_export))
        .route("/storage/import", storage_import)
        .route("/storage/meta", storage_meta)
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(state)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let port: u16 = std::env::var("NACHO_SANDBOX_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(8080);
    let workspace_dir = PathBuf::from(
        std::env::var("NACHO_WORKSPACE_DIR").unwrap_or_else(|_| "/workspace".to_owned()),
    );
    let cargo_home = PathBuf::from(
        std::env::var("CARGO_HOME").unwrap_or_else(|_| "/cache/cargo".to_owned()),
    );
    let persist_dir = PathBuf::from(
        std::env::var("NACHO_PERSIST_DIR").unwrap_or_else(|_| "/persist".to_owned()),
    );
    std::fs::create_dir_all(&workspace_dir)?;
    std::fs::create_dir_all(&cargo_home)?;
    std::fs::create_dir_all(&persist_dir)?;
    let app = router(AppState::new(workspace_dir, cargo_home, persist_dir));
    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;
    Ok(())
}
