use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use tokio::process::Command;

use crate::state::{AppState, safe_rel_path};

#[derive(Debug, Deserialize)]
pub struct HydrateReq {
    #[serde(default)]
    pub remote_url: Option<String>,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub commit: Option<String>,
    #[serde(default)]
    pub bundle_base64: Option<String>,
    #[serde(default)]
    pub patch: Option<String>,
    #[serde(default)]
    pub files: BTreeMap<String, String>,
    #[serde(default)]
    pub deleted_files: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct SyncReq {
    #[serde(default)]
    pub files: BTreeMap<String, String>,
    #[serde(default)]
    pub deleted_files: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct HydrateRes {
    pub ok: bool,
    pub hydrated: bool,
    pub files_written: usize,
    pub files_deleted: usize,
    pub generation: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

fn already_hydrated_response(
    generation: String,
    workspace_id: String,
) -> (StatusCode, Json<HydrateRes>) {
    (
        StatusCode::OK,
        Json(HydrateRes {
            ok: true,
            hydrated: true,
            files_written: 0,
            files_deleted: 0,
            generation,
            workspace_id: Some(workspace_id),
            warning: None,
        }),
    )
}

fn has_git_source(req: &HydrateReq) -> bool {
    req.bundle_base64
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
        || req
            .remote_url
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
}

pub async fn hydrate(
    State(state): State<AppState>,
    Json(req): Json<HydrateReq>,
) -> Result<(StatusCode, Json<HydrateRes>), (StatusCode, String)> {
    let Some(_writer_guard) = state.try_enter_writer() else {
        return Err((StatusCode::CONFLICT, "container_busy".to_owned()));
    };
    let _ws_guard = state.workspace_lock.write().await;
    if let Some(workspace_id) = state.initialized_workspace_id().await {
        return Ok(already_hydrated_response(
            state.generation.clone(),
            workspace_id,
        ));
    }
    state.invalidate_workspace_id().await;
    fs::create_dir_all(&state.workspace_dir).map_err(internal_err)?;
    let requested_source = has_git_source(&req);
    let (source_ok, mut warning) = hydrate_git_source(&state.workspace_dir, &req).await;
    if let Some(patch) = req.patch.as_deref().filter(|s| !s.trim().is_empty())
        && let Err(err) = apply_patch(&state.workspace_dir, patch).await
    {
        append_warning(&mut warning, err);
    }
    let (written, deleted) = apply_overlay(&state.workspace_dir, &req.files, &req.deleted_files)
        .map_err(internal_err)?;
    let has_files = workspace_has_entries(&state.workspace_dir);
    if !source_ok && warning.is_some() && (requested_source || !has_files) {
        return Ok((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(HydrateRes {
                ok: false,
                hydrated: false,
                files_written: written,
                files_deleted: deleted,
                generation: state.generation.clone(),
                workspace_id: None,
                warning,
            }),
        ));
    }
    if has_files && !state.workspace_dir.join(".git").exists() {
        let _ = init_baseline_git(&state.workspace_dir, req.branch.as_deref()).await;
    }
    let workspace_id = state.mark_hydrated().await;
    Ok((
        StatusCode::OK,
        Json(HydrateRes {
            ok: true,
            hydrated: true,
            files_written: written,
            files_deleted: deleted,
            generation: state.generation.clone(),
            workspace_id: Some(workspace_id),
            warning,
        }),
    ))
}

async fn hydrate_git_source(root: &Path, req: &HydrateReq) -> (bool, Option<String>) {
    if let Some(bundle) = req.bundle_base64.as_deref().filter(|s| !s.trim().is_empty()) {
        return match unpack_bundle(root, bundle, req.branch.as_deref(), req.commit.as_deref()).await
        {
            Ok(()) => (true, None),
            Err(err) => (false, Some(err)),
        };
    }
    if let Some(remote) = req.remote_url.as_deref().filter(|s| !s.trim().is_empty()) {
        return match clone_remote(root, remote, req.branch.as_deref(), req.commit.as_deref()).await
        {
            Ok(()) => (true, None),
            Err(err) => (false, Some(err)),
        };
    }
    (false, None)
}

fn append_warning(warning: &mut Option<String>, next: String) {
    *warning = Some(match warning.take() {
        Some(prev) => format!("{prev}; {next}"),
        None => next,
    });
}

fn workspace_has_entries(root: &Path) -> bool {
    fs::read_dir(root)
        .ok()
        .is_some_and(|mut entries| entries.next().is_some())
}

async fn init_baseline_git(root: &Path, branch: Option<&str>) -> Result<(), String> {
    let target_branch = branch
        .map(str::trim)
        .filter(|b| !b.is_empty() && *b != "HEAD")
        .unwrap_or("main");
    run_git(root, &["init", "-q", "-b", target_branch]).await?;
    run_git(root, &["config", "user.name", "Nacho"]).await?;
    run_git(root, &["config", "user.email", "nacho@local"]).await?;
    run_git(root, &["add", "-A"]).await?;
    run_git(root, &["commit", "-q", "--allow-empty", "-m", "workspace baseline"]).await
}

pub async fn sync(
    State(state): State<AppState>,
    Json(req): Json<SyncReq>,
) -> Result<Json<HydrateRes>, (StatusCode, String)> {
    let Some(_writer_guard) = state.try_enter_writer() else {
        return Err((StatusCode::CONFLICT, "container_busy".to_owned()));
    };
    let _ws_guard = state.workspace_lock.write().await;
    if !state.is_hydrated().await {
        return Err((StatusCode::CONFLICT, "checkout_uninitialized".to_owned()));
    }
    fs::create_dir_all(&state.workspace_dir).map_err(internal_err)?;
    let (written, deleted) = apply_overlay(&state.workspace_dir, &req.files, &req.deleted_files)
        .map_err(internal_err)?;
    if !state.workspace_dir.join(".git").exists() && (written > 0 || deleted > 0) {
        state.refresh_baseline().await;
    }
    Ok(Json(HydrateRes {
        ok: true,
        hydrated: state.is_hydrated().await,
        files_written: written,
        files_deleted: deleted,
        generation: state.generation.clone(),
        workspace_id: state.workspace_id().await,
        warning: None,
    }))
}

pub async fn reset(State(state): State<AppState>) -> Result<Json<HydrateRes>, (StatusCode, String)> {
    let Some(_writer_guard) = state.try_enter_writer() else {
        return Err((StatusCode::CONFLICT, "container_busy".to_owned()));
    };
    let _ws_guard = state.workspace_lock.write().await;
    state.invalidate_workspace_id().await;
    clear_workspace_dir(&state.workspace_dir).map_err(internal_err)?;
    Ok(Json(HydrateRes {
        ok: true,
        hydrated: false,
        files_written: 0,
        files_deleted: 0,
        generation: state.generation.clone(),
        workspace_id: None,
        warning: None,
    }))
}

pub fn clear_workspace_dir(root: &Path) -> std::io::Result<()> {
    if !root.exists() {
        return fs::create_dir_all(root);
    }
    for entry in fs::read_dir(root)? {
        let path = entry?.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.is_dir() {
            fs::remove_dir_all(&path)?;
        } else {
            fs::remove_file(&path)?;
        }
    }
    Ok(())
}

fn apply_overlay(
    root: &Path,
    files: &BTreeMap<String, String>,
    deleted_files: &[String],
) -> std::io::Result<(usize, usize)> {
    let mut written = 0;
    for (raw, content) in files {
        let Some(rel) = safe_rel_path(raw) else {
            continue;
        };
        let target = root.join(rel);
        if fs::read(&target)
            .ok()
            .is_some_and(|existing| existing == content.as_bytes())
        {
            continue;
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(target, content)?;
        written += 1;
    }
    let mut deleted = 0;
    for raw in deleted_files {
        let Some(rel) = safe_rel_path(raw) else {
            continue;
        };
        let target = root.join(rel);
        if target.exists() {
            let _ = fs::remove_file(target);
            deleted += 1;
        }
    }
    Ok((written, deleted))
}

async fn unpack_bundle(
    root: &Path,
    bundle_b64: &str,
    branch: Option<&str>,
    commit: Option<&str>,
) -> Result<(), String> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(bundle_b64.trim())
        .map_err(|e| format!("invalid git bundle base64: {e}"))?;
    let bundle_path = std::env::temp_dir().join("nacho-hydrate.bundle");
    fs::write(&bundle_path, bytes).map_err(|e| e.to_string())?;
    let bundle_str = bundle_path.to_string_lossy().into_owned();
    let res = if root.join(".git").exists() {
        run_git(root, &["fetch", &bundle_str, "--force"]).await
    } else {
        clear_workspace_dir(root).map_err(|e| e.to_string())?;
        run_git(root, &["clone", &bundle_str, "."]).await
    };
    let _ = fs::remove_file(&bundle_path);
    res?;
    checkout_target(root, branch, commit).await
}

async fn clone_remote(
    root: &Path,
    remote_url: &str,
    branch: Option<&str>,
    commit: Option<&str>,
) -> Result<(), String> {
    if root.join(".git").exists() {
        run_git(root, &["fetch", "--depth=1", "origin"]).await?;
        return checkout_target(root, branch, commit).await;
    }
    clear_workspace_dir(root).map_err(|e| e.to_string())?;
    let mut args = vec!["clone", "--depth=1"];
    if let Some(b) = branch.filter(|b| !b.is_empty() && *b != "HEAD") {
        args.push("--branch");
        args.push(b);
    }
    args.push(remote_url);
    args.push(".");
    run_git(root, &args).await?;
    checkout_target(root, None, commit).await
}

async fn checkout_target(
    root: &Path,
    branch: Option<&str>,
    commit: Option<&str>,
) -> Result<(), String> {
    if let Some(sha) = commit.filter(|s| !s.trim().is_empty())
        && run_git(root, &["checkout", "--force", sha]).await.is_ok()
    {
        return Ok(());
    }
    if let Some(b) = branch.filter(|s| !s.trim().is_empty() && *s != "HEAD") {
        let _ = run_git(root, &["checkout", "--force", b]).await;
    }
    Ok(())
}

async fn apply_patch(root: &Path, patch: &str) -> Result<(), String> {
    if !root.join(".git").exists() {
        return Ok(());
    }
    let patch_path = std::env::temp_dir().join("nacho-hydrate.patch");
    fs::write(&patch_path, patch).map_err(|e| e.to_string())?;
    let patch_str = patch_path.to_string_lossy().into_owned();
    let res = run_git(root, &["apply", "--whitespace=nowarn", &patch_str]).await;
    let _ = fs::remove_file(&patch_path);
    res
}

async fn run_git(cwd: &Path, args: &[&str]) -> Result<(), String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .await
        .map_err(|e| format!("git failed: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr);
        Err(format!("git {:?} failed: {}", args, stderr.trim()))
    }
}

fn internal_err(err: std::io::Error) -> (StatusCode, String) {
    (StatusCode::INTERNAL_SERVER_ERROR, err.to_string())
}
