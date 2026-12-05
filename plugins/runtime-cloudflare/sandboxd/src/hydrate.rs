use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use tokio::process::Command;

use crate::state::{AppState, safe_rel_path};

const GIT_TIMEOUT_SECS: u64 = 60;
static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HydrateMode {
    #[default]
    Checkout,
    Fetch,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GitIdentity {
    pub name: String,
    pub email: String,
}

#[derive(Debug, Deserialize)]
pub struct HydrateReq {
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
    #[serde(default)]
    pub target_path: Option<String>,
    #[serde(default)]
    pub git_identity: Option<GitIdentity>,
    #[serde(default)]
    pub workspace_id: Option<String>,
    #[serde(default)]
    pub mode: HydrateMode,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

pub(crate) fn unique_temp_path(prefix: &str, ext: &str) -> PathBuf {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    std::env::temp_dir().join(format!("{prefix}-{pid}-{seq}.{ext}"))
}

fn parse_target_segments(raw: &str) -> Result<Vec<&str>, (StatusCode, String)> {
    if raw.is_empty()
        || raw.len() > 4096
        || raw.starts_with('/')
        || raw.starts_with('\\')
        || raw.contains('\\')
        || raw.chars().any(char::is_control)
    {
        return Err((StatusCode::BAD_REQUEST, "invalid target_path".to_owned()));
    }
    let mut segs = Vec::new();
    for seg in raw.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err((StatusCode::BAD_REQUEST, "invalid target_path".to_owned()));
        }
        segs.push(seg);
    }
    Ok(segs)
}

#[cfg(unix)]
fn open_dir_nofollow(path: &Path) -> Result<std::os::fd::OwnedFd, (StatusCode, String)> {
    use std::ffi::CString;
    use std::os::fd::FromRawFd;
    use std::os::unix::ffi::OsStrExt;
    let cpath = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| (StatusCode::BAD_REQUEST, "invalid workspace root".to_owned()))?;
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let fd = unsafe { libc::open(cpath.as_ptr(), flags) };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        let status = match err.raw_os_error() {
            Some(libc::ELOOP) | Some(libc::ENOTDIR) => StatusCode::BAD_REQUEST,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        return Err((status, format!("cannot open directory without following symlinks: {err}")));
    }
    Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
}

#[cfg(unix)]
fn open_or_create_subdir_nofollow(
    dir_fd: &std::os::fd::OwnedFd,
    segment: &str,
) -> Result<std::os::fd::OwnedFd, (StatusCode, String)> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd};
    let cseg = CString::new(segment)
        .map_err(|_| (StatusCode::BAD_REQUEST, "invalid target_path".to_owned()))?;
    let mk = unsafe { libc::mkdirat(dir_fd.as_raw_fd(), cseg.as_ptr(), 0o755) };
    if mk < 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::EEXIST) {
            return Err((StatusCode::BAD_REQUEST, format!("cannot create target_path: {err}")));
        }
    }
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let fd = unsafe { libc::openat(dir_fd.as_raw_fd(), cseg.as_ptr(), flags) };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        return Err((
            StatusCode::BAD_REQUEST,
            format!("target_path cannot traverse symlinks or non-directories: {err}"),
        ));
    }
    Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
}

#[cfg(unix)]
fn resolve_target_root(
    workspace_dir: &Path,
    target_path: Option<&str>,
) -> Result<PathBuf, (StatusCode, String)> {
    if !workspace_dir.exists() {
        fs::create_dir_all(workspace_dir).map_err(internal_err)?;
    }
    let mut dir_fd = open_dir_nofollow(workspace_dir)?;
    let Some(raw) = target_path else {
        return Ok(workspace_dir.to_path_buf());
    };
    let segments = parse_target_segments(raw)?;
    let mut cur = workspace_dir.to_path_buf();
    for seg in segments {
        dir_fd = open_or_create_subdir_nofollow(&dir_fd, seg)?;
        cur.push(seg);
    }
    Ok(cur)
}

#[cfg(not(unix))]
fn resolve_target_root(
    workspace_dir: &Path,
    target_path: Option<&str>,
) -> Result<PathBuf, (StatusCode, String)> {
    fs::create_dir_all(workspace_dir).map_err(internal_err)?;
    let Some(raw) = target_path else {
        return Ok(workspace_dir.to_path_buf());
    };
    let segments = parse_target_segments(raw)?;
    let mut cur = workspace_dir.to_path_buf();
    for seg in segments {
        cur.push(seg);
        fs::create_dir_all(&cur).map_err(internal_err)?;
    }
    Ok(cur)
}

pub async fn hydrate(
    State(state): State<AppState>,
    Json(req): Json<HydrateReq>,
) -> Result<(StatusCode, Json<HydrateRes>), (StatusCode, String)> {
    let _ws_guard = state.workspace_lock.write().await;
    let target_root = resolve_target_root(&state.workspace_dir, req.target_path.as_deref())?;
    if req.mode == HydrateMode::Fetch {
        return hydrate_fetch(&state, &target_root, &req).await;
    }
    hydrate_checkout(&state, &target_root, &req).await
}

async fn hydrate_fetch(
    state: &AppState,
    target_root: &Path,
    req: &HydrateReq,
) -> Result<(StatusCode, Json<HydrateRes>), (StatusCode, String)> {
    let Some(bundle) = req
        .bundle_base64
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    else {
        return Err((
            StatusCode::BAD_REQUEST,
            "fetch mode requires bundle_base64".to_owned(),
        ));
    };
    let ws_id = state.workspace_id().await;
    if let Err(err) = fetch_bundle_into_origin(target_root, bundle, req.branch.as_deref()).await {
        return Ok((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(HydrateRes {
                ok: false,
                hydrated: state.is_hydrated().await,
                files_written: 0,
                files_deleted: 0,
                workspace_id: ws_id,
                warning: Some(err),
            }),
        ));
    }
    let mut warning = None;
    if let Some(identity) = req.git_identity.as_ref()
        && let Err(err) = apply_git_identity(target_root, identity).await
    {
        append_warning(&mut warning, err);
    }
    Ok((
        StatusCode::OK,
        Json(HydrateRes {
            ok: true,
            hydrated: state.is_hydrated().await,
            files_written: 0,
            files_deleted: 0,
            workspace_id: ws_id,
            warning,
        }),
    ))
}

async fn hydrate_checkout(
    state: &AppState,
    target_root: &Path,
    req: &HydrateReq,
) -> Result<(StatusCode, Json<HydrateRes>), (StatusCode, String)> {
    let (source_ok, mut warning) = hydrate_git_source(target_root, req).await;
    if let Some(patch) = req.patch.as_deref().filter(|s| !s.trim().is_empty())
        && let Err(err) = apply_patch(target_root, patch).await
    {
        append_warning(&mut warning, err);
    }
    let (written, deleted) =
        apply_overlay(target_root, &req.files, &req.deleted_files).map_err(internal_err)?;
    let has_files = workspace_has_entries(target_root);
    if !source_ok && !has_files && warning.is_some() {
        return Ok((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(HydrateRes {
                ok: false,
                hydrated: false,
                files_written: written,
                files_deleted: deleted,
                workspace_id: None,
                warning,
            }),
        ));
    }
    if has_files && !target_root.join(".git").exists() {
        let _ = init_baseline_git(target_root, req.branch.as_deref()).await;
    }
    if let Some(identity) = req.git_identity.as_ref()
        && target_root.join(".git").exists()
        && let Err(err) = apply_git_identity(target_root, identity).await
    {
        append_warning(&mut warning, err);
    }
    state.mark_hydrated(req.workspace_id.clone()).await;
    Ok((
        StatusCode::OK,
        Json(HydrateRes {
            ok: true,
            hydrated: true,
            files_written: written,
            files_deleted: deleted,
            workspace_id: state.workspace_id().await,
            warning,
        }),
    ))
}

async fn hydrate_git_source(root: &Path, req: &HydrateReq) -> (bool, Option<String>) {
    if let Some(bundle) = req
        .bundle_base64
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        return match unpack_bundle(root, bundle, req.branch.as_deref(), req.commit.as_deref())
            .await
        {
            Ok(()) => (true, None),
            Err(err) => (false, Some(err)),
        };
    }
    (false, None)
}

async fn apply_git_identity(root: &Path, identity: &GitIdentity) -> Result<(), String> {
    let name = identity.name.trim();
    let email = identity.email.trim();
    if !name.is_empty() {
        run_git(root, &["config", "user.name", name]).await?;
    }
    if !email.is_empty() {
        run_git(root, &["config", "user.email", email]).await?;
    }
    Ok(())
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
    run_git(
        root,
        &["commit", "-q", "--allow-empty", "-m", "workspace baseline"],
    )
    .await
}

pub async fn sync(
    State(state): State<AppState>,
    Json(req): Json<SyncReq>,
) -> Result<Json<HydrateRes>, (StatusCode, String)> {
    let _ws_guard = state.workspace_lock.write().await;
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
        workspace_id: state.workspace_id().await,
        warning: None,
    }))
}

pub async fn reset(State(state): State<AppState>) -> Result<Json<HydrateRes>, (StatusCode, String)> {
    let _ws_guard = state.workspace_lock.write().await;
    clear_workspace_confined(&state.workspace_dir)?;
    let mut guard = state.inner.write().await;
    guard.hydrated = false;
    guard.workspace_id = None;
    guard.baseline_hashes.clear();
    Ok(Json(HydrateRes {
        ok: true,
        hydrated: false,
        files_written: 0,
        files_deleted: 0,
        workspace_id: None,
        warning: None,
    }))
}

#[cfg(unix)]
fn clear_workspace_confined(root: &Path) -> Result<(), (StatusCode, String)> {
    if !root.exists() {
        return fs::create_dir_all(root).map_err(internal_err);
    }
    let dir_fd = open_dir_nofollow(root)?;
    clear_dir_fd(&dir_fd).map_err(internal_err)
}

#[cfg(not(unix))]
fn clear_workspace_confined(root: &Path) -> Result<(), (StatusCode, String)> {
    clear_workspace(root).map_err(internal_err)
}

#[cfg(unix)]
fn clear_dir_fd(dir_fd: &std::os::fd::OwnedFd) -> std::io::Result<()> {
    use std::ffi::CStr;
    use std::os::fd::{AsRawFd, FromRawFd};
    let dup_fd = unsafe { libc::dup(dir_fd.as_raw_fd()) };
    if dup_fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let dirp = unsafe { libc::fdopendir(dup_fd) };
    if dirp.is_null() {
        unsafe { libc::close(dup_fd) };
        return Err(std::io::Error::last_os_error());
    }
    let mut entries = Vec::new();
    loop {
        let ent = unsafe { libc::readdir(dirp) };
        if ent.is_null() {
            break;
        }
        let name = unsafe { CStr::from_ptr((*ent).d_name.as_ptr()) };
        if name.to_bytes() != b"." && name.to_bytes() != b".." {
            entries.push(name.to_owned());
        }
    }
    unsafe { libc::closedir(dirp) };
    for name in entries {
        let rc = unsafe { libc::unlinkat(dir_fd.as_raw_fd(), name.as_ptr(), 0) };
        if rc == 0 {
            continue;
        }
        let err = std::io::Error::last_os_error();
        if !matches!(err.raw_os_error(), Some(libc::EISDIR) | Some(libc::EPERM)) {
            return Err(err);
        }
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        let child_fd = unsafe { libc::openat(dir_fd.as_raw_fd(), name.as_ptr(), flags) };
        if child_fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let child = unsafe { std::os::fd::OwnedFd::from_raw_fd(child_fd) };
        clear_dir_fd(&child)?;
        let rm = unsafe { libc::unlinkat(dir_fd.as_raw_fd(), name.as_ptr(), libc::AT_REMOVEDIR) };
        if rm < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

fn clear_workspace(root: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        if !root.exists() {
            return fs::create_dir_all(root);
        }
        let dir_fd = open_dir_nofollow(root)
            .map_err(|(_, msg)| std::io::Error::new(std::io::ErrorKind::InvalidInput, msg))?;
        clear_dir_fd(&dir_fd)
    }
    #[cfg(not(unix))]
    {
        if !root.exists() {
            return fs::create_dir_all(root);
        }
        for entry in fs::read_dir(root)? {
            let path = entry?.path();
            let meta = fs::symlink_metadata(&path)?;
            if meta.file_type().is_dir() {
                fs::remove_dir_all(&path)?;
            } else {
                fs::remove_file(&path)?;
            }
        }
        Ok(())
    }
}

#[cfg(unix)]
fn write_overlay_file_nofollow(
    root_fd: &std::os::fd::OwnedFd,
    rel: &Path,
    content: &[u8],
) -> std::io::Result<bool> {
    use std::ffi::CString;
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::os::fd::{AsRawFd, FromRawFd};
    let parts: Vec<String> = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    let Some((leaf, parents)) = parts.split_last() else {
        return Ok(false);
    };
    let mut dir_fd: Option<std::os::fd::OwnedFd> = None;
    for seg in parents {
        let parent = dir_fd.as_ref().unwrap_or(root_fd);
        let next = open_or_create_subdir_nofollow(parent, seg)
            .map_err(|(_, msg)| std::io::Error::new(std::io::ErrorKind::InvalidInput, msg))?;
        dir_fd = Some(next);
    }
    let parent_fd = dir_fd.as_ref().unwrap_or(root_fd);
    let cleaf = CString::new(leaf.as_str())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid filename"))?;
    let flags = libc::O_RDWR | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let fd = unsafe { libc::openat(parent_fd.as_raw_fd(), cleaf.as_ptr(), flags, 0o644) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let owned = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
    let mut file = fs::File::from(owned);
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "overlay target is not a regular file",
        ));
    }
    let mut existing = Vec::new();
    let _ = file.read_to_end(&mut existing);
    if existing == content {
        return Ok(false);
    }
    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    file.write_all(content)?;
    Ok(true)
}

#[cfg(unix)]
fn delete_overlay_file_nofollow(
    root_fd: &std::os::fd::OwnedFd,
    rel: &Path,
) -> std::io::Result<bool> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd};
    let parts: Vec<String> = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    let Some((leaf, parents)) = parts.split_last() else {
        return Ok(false);
    };
    let mut dir_fd: Option<std::os::fd::OwnedFd> = None;
    let dir_flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    for seg in parents {
        let parent = dir_fd.as_ref().unwrap_or(root_fd);
        let cseg = CString::new(seg.as_str())
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid dir"))?;
        let fd = unsafe { libc::openat(parent.as_raw_fd(), cseg.as_ptr(), dir_flags) };
        if fd < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ENOENT) {
                return Ok(false);
            }
            return Err(err);
        }
        dir_fd = Some(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) });
    }
    let parent_fd = dir_fd.as_ref().unwrap_or(root_fd);
    let cleaf = CString::new(leaf.as_str())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid filename"))?;
    let rc = unsafe { libc::unlinkat(parent_fd.as_raw_fd(), cleaf.as_ptr(), 0) };
    if rc == 0 {
        return Ok(true);
    }
    let err = std::io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::ENOENT) {
        Ok(false)
    } else {
        Err(err)
    }
}

#[cfg(unix)]
fn apply_overlay(
    root: &Path,
    files: &BTreeMap<String, String>,
    deleted_files: &[String],
) -> std::io::Result<(usize, usize)> {
    let root_fd = open_dir_nofollow(root)
        .map_err(|(_, msg)| std::io::Error::new(std::io::ErrorKind::InvalidInput, msg))?;
    let mut written = 0;
    for (raw, content) in files {
        let Some(rel) = safe_rel_path(raw) else {
            continue;
        };
        if write_overlay_file_nofollow(&root_fd, &rel, content.as_bytes())? {
            written += 1;
        }
    }
    let mut deleted = 0;
    for raw in deleted_files {
        let Some(rel) = safe_rel_path(raw) else {
            continue;
        };
        if delete_overlay_file_nofollow(&root_fd, &rel)? {
            deleted += 1;
        }
    }
    Ok((written, deleted))
}

#[cfg(not(unix))]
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

async fn write_temp_bundle(bundle_b64: &str) -> Result<PathBuf, String> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(bundle_b64.trim())
        .map_err(|e| format!("invalid git bundle base64: {e}"))?;
    let bundle_path = unique_temp_path("nacho-hydrate-bundle", "bundle");
    fs::write(&bundle_path, bytes).map_err(|e| e.to_string())?;
    Ok(bundle_path)
}

async fn fetch_bundle_into_origin(
    root: &Path,
    bundle_b64: &str,
    branch: Option<&str>,
) -> Result<(), String> {
    if !root.join(".git").exists() {
        return Err("cannot fetch into directory without .git".to_owned());
    }
    let bundle_path = write_temp_bundle(bundle_b64).await?;
    let bundle_str = bundle_path.to_string_lossy().into_owned();
    let res = fetch_bundle_refs(root, &bundle_str, branch).await;
    let _ = fs::remove_file(&bundle_path);
    res
}

async fn fetch_bundle_refs(
    root: &Path,
    bundle_str: &str,
    branch: Option<&str>,
) -> Result<(), String> {
    let heads = run_git_stdout(root, &["bundle", "list-heads", bundle_str]).await?;
    let has_branch_refs = heads.lines().any(|line| {
        line.split_whitespace()
            .nth(1)
            .is_some_and(|r| r.starts_with("refs/heads/"))
    });
    let refspec = if has_branch_refs {
        "refs/heads/*:refs/remotes/origin/*".to_owned()
    } else {
        let target_branch = branch
            .map(str::trim)
            .filter(|b| !b.is_empty() && *b != "HEAD")
            .unwrap_or("main");
        format!("+HEAD:refs/remotes/origin/{target_branch}")
    };
    run_git(
        root,
        &[
            "fetch",
            "--force",
            "--no-tags",
            "--no-recurse-submodules",
            "--no-write-fetch-head",
            bundle_str,
            &refspec,
        ],
    )
    .await
}

async fn unpack_bundle(
    root: &Path,
    bundle_b64: &str,
    branch: Option<&str>,
    commit: Option<&str>,
) -> Result<(), String> {
    let bundle_path = write_temp_bundle(bundle_b64).await?;
    let bundle_str = bundle_path.to_string_lossy().into_owned();
    if !root.join(".git").exists() {
        clear_workspace(root).map_err(|e| e.to_string())?;
        run_git(root, &["init", "-q"]).await?;
    }
    let res = fetch_bundle_refs(root, &bundle_str, branch).await;
    let _ = fs::remove_file(&bundle_path);
    res?;
    checkout_target(root, branch, commit).await
}

async fn checkout_target(
    root: &Path,
    branch: Option<&str>,
    commit: Option<&str>,
) -> Result<(), String> {
    if let Some(sha) = commit.map(str::trim).filter(|s| !s.is_empty()) {
        return run_git(root, &["checkout", "--force", sha]).await;
    }
    if let Some(b) = branch.map(str::trim).filter(|s| !s.is_empty() && *s != "HEAD") {
        let origin_ref = format!("refs/remotes/origin/{b}");
        if run_git(root, &["checkout", "--force", "-B", b, &origin_ref])
            .await
            .is_ok()
        {
            return Ok(());
        }
        return run_git(root, &["checkout", "--force", b]).await;
    }
    let refs = run_git_stdout(
        root,
        &["for-each-ref", "--format=%(refname:short)", "refs/remotes/origin"],
    )
    .await?;
    if let Some(first) = refs.lines().map(str::trim).find(|s| !s.is_empty()) {
        let local = first.strip_prefix("origin/").unwrap_or(first);
        return run_git(root, &["checkout", "--force", "-B", local, first]).await;
    }
    Ok(())
}

async fn apply_patch(root: &Path, patch: &str) -> Result<(), String> {
    if !root.join(".git").exists() {
        return Ok(());
    }
    let patch_path = unique_temp_path("nacho-hydrate-patch", "patch");
    fs::write(&patch_path, patch).map_err(|e| e.to_string())?;
    let patch_str = patch_path.to_string_lossy().into_owned();
    let res = run_git(root, &["apply", "--whitespace=nowarn", &patch_str]).await;
    let _ = fs::remove_file(&patch_path);
    res
}

async fn run_git_stdout(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let mut cmd = Command::new("git");
    cmd.args(args)
        .current_dir(cwd)
        .env("GIT_TERMINAL_PROMPT", "0")
        .kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(GIT_TIMEOUT_SECS), cmd.output())
        .await
        .map_err(|_| format!("git {:?} timed out after {GIT_TIMEOUT_SECS}s", args))?
        .map_err(|e| format!("git failed: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr);
        Err(format!("git {:?} failed: {}", args, stderr.trim()))
    }
}

async fn run_git(cwd: &Path, args: &[&str]) -> Result<(), String> {
    run_git_stdout(cwd, args).await.map(|_| ())
}

fn internal_err(err: std::io::Error) -> (StatusCode, String) {
    (StatusCode::INTERNAL_SERVER_ERROR, err.to_string())
}
