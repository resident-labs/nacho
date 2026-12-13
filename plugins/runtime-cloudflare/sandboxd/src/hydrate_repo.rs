use std::collections::hash_map::RandomState;
use std::ffi::CString;
use std::fs;
use std::hash::BuildHasher;
use std::io::{ErrorKind, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use tokio::io::AsyncWriteExt;

use crate::export::{ExportResult, export_err, validate_export_path, verify_export_identity};
use crate::export_changes::{GitRunner, StreamCaps, stderr_summary};
use crate::state::AppState;
use crate::tar_unpack;

pub const MAX_HYDRATE_ARCHIVE_BYTES: usize = 32 * 1024 * 1024;
const MAX_BRANCH_BYTES: usize = 255;
const MAX_IDENTITY_FIELD_BYTES: usize = 256;
const HYDRATE_GIT_DEADLINE: Duration = Duration::from_secs(60);
static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HydrateRepoStatus {
    Hydrated,
    AlreadyPresent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HydrateRepoRes {
    pub status: HydrateRepoStatus,
    pub generation: String,
    pub workspace_id: String,
    pub repo_subpath: String,
    pub branch: String,
    pub head_sha: String,
    pub tree_sha: String,
}

#[derive(Debug, Deserialize)]
pub struct ProbeRepoReq {
    #[serde(default)]
    pub repo_subpath: String,
    #[serde(default)]
    pub expected_base_tree_sha: String,
    #[serde(default)]
    pub expected_generation: String,
    #[serde(default)]
    pub expected_workspace_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CheckoutProbeState {
    Absent,
    PlainCheckout {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        head_sha: Option<String>,
        has_expected_tree: bool,
    },
    Unsupported {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeRepoRes {
    pub generation: String,
    pub workspace_id: String,
    pub state: CheckoutProbeState,
}

struct HydrateHeaders {
    expected_generation: String,
    expected_workspace_id: String,
    repo_subpath: String,
    segments: Vec<String>,
    branch: String,
    base_commit: String,
    expected_tree_sha: String,
    git_user_name: String,
    git_user_email: String,
}

pub(crate) enum InstallOutcome {
    Installed,
    AlreadyExists,
}

struct TempStageDir {
    path: PathBuf,
    leaf_name: String,
    committed: bool,
}

impl TempStageDir {
    fn create_in(workspace_dir: &Path) -> ExportResult<Self> {
        fs::create_dir_all(workspace_dir).map_err(|err| {
            export_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "stage_dir_failed",
                format!("failed to ensure workspace directory: {err}"),
            )
        })?;
        for _ in 0..16 {
            let leaf_name = unique_stage_name();
            let path = workspace_dir.join(&leaf_name);
            match fs::create_dir(&path) {
                Ok(()) => {
                    return Ok(Self {
                        path,
                        leaf_name,
                        committed: false,
                    });
                }
                Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
                Err(_) => break,
            }
        }
        Err(export_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "stage_dir_failed",
            "failed to create staging directory",
        ))
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn leaf_name(&self) -> &str {
        &self.leaf_name
    }

    fn commit(&mut self) {
        self.committed = true;
    }
}

impl Drop for TempStageDir {
    fn drop(&mut self) {
        if !self.committed {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

fn unique_stage_name() -> String {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let rand = RandomState::new().hash_one((nanos, pid, seq));
    format!(".nacho-hydrate-stage-{pid}-{seq}-{rand:016x}")
}

fn is_printable_ascii(raw: &str) -> bool {
    raw.bytes().all(|b| (0x20..=0x7e).contains(&b))
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> ExportResult<Option<&'a str>> {
    let Some(val) = headers.get(name) else {
        return Ok(None);
    };
    let text = val.to_str().map_err(|_| {
        export_err(
            StatusCode::BAD_REQUEST,
            "invalid_input",
            format!("{name} header must be valid ASCII"),
        )
    })?;
    if !is_printable_ascii(text) {
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "invalid_input",
            format!("{name} header must contain printable ASCII only"),
        ));
    }
    Ok(Some(text))
}

pub(crate) fn required_header(headers: &HeaderMap, name: &str) -> ExportResult<String> {
    let Some(raw) = header_str(headers, name)? else {
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "invalid_input",
            format!("{name} header is required"),
        ));
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "invalid_input",
            format!("{name} header must not be empty"),
        ));
    }
    Ok(trimmed.to_owned())
}

fn optional_identity_header(
    headers: &HeaderMap,
    name: &str,
    default: &str,
) -> ExportResult<String> {
    let Some(raw) = header_str(headers, name)? else {
        return Ok(default.to_owned());
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(default.to_owned());
    }
    if trimmed.len() > MAX_IDENTITY_FIELD_BYTES {
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "invalid_input",
            format!("{name} header exceeds maximum length"),
        ));
    }
    Ok(trimmed.to_owned())
}

fn validate_content_type(headers: &HeaderMap) -> ExportResult<()> {
    let raw = header_str(headers, header::CONTENT_TYPE.as_str())?.unwrap_or("");
    let media = raw.split(';').next().unwrap_or("").trim();
    if media.eq_ignore_ascii_case("application/gzip")
        || media.eq_ignore_ascii_case("application/octet-stream")
    {
        return Ok(());
    }
    Err(export_err(
        StatusCode::BAD_REQUEST,
        "invalid_input",
        "content-type must be application/gzip or application/octet-stream",
    ))
}

fn validate_oid(raw: &str, field: &str) -> ExportResult<String> {
    let trimmed = raw.trim();
    if trimmed.len() != 40 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "invalid_input",
            format!("{field} must be a 40-character hexadecimal Git OID"),
        ));
    }
    Ok(trimmed.to_ascii_lowercase())
}

fn validate_repo_subpath(raw: &str) -> ExportResult<(String, Vec<String>)> {
    if !is_printable_ascii(raw) {
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "invalid_path",
            "repo_subpath must contain printable ASCII only",
        ));
    }
    let segs = validate_export_path(raw)?;
    if segs.first() == Some(&".attachments") {
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "invalid_path",
            "reserved attachment directory",
        ));
    }
    if segs.contains(&".git") {
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "invalid_path",
            "repo_subpath must not contain .git",
        ));
    }
    let owned: Vec<String> = segs.into_iter().map(str::to_owned).collect();
    let joined = owned.join("/");
    Ok((joined, owned))
}

pub(crate) fn validate_branch_name(raw: &str) -> ExportResult<String> {
    if raw.is_empty()
        || raw.len() > MAX_BRANCH_BYTES
        || !is_printable_ascii(raw)
        || raw.trim() != raw
        || raw == "HEAD"
        || raw == "@"
        || raw.starts_with('/')
        || raw.ends_with('/')
        || raw.starts_with('.')
        || raw.ends_with('.')
        || raw.contains("..")
        || raw.contains("//")
        || raw.contains("@{")
        || raw.chars().any(is_invalid_branch_char)
        || raw
            .split('/')
            .any(|seg| seg.is_empty() || seg.starts_with('.') || seg.ends_with(".lock"))
    {
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "invalid_input",
            "branch must be a valid ASCII local Git branch name",
        ));
    }
    Ok(raw.to_owned())
}

fn is_invalid_branch_char(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch,
            ' ' | '~' | '^' | ':' | '?' | '*' | '[' | '\\' | '\x7f'
        )
}

fn parse_hydrate_headers(headers: &HeaderMap) -> ExportResult<HydrateHeaders> {
    validate_content_type(headers)?;
    let expected_generation = required_header(headers, "x-nacho-expected-generation")?;
    let expected_workspace_id = required_header(headers, "x-nacho-expected-workspace-id")?;
    let raw_subpath = required_header(headers, "x-nacho-repo-subpath")?;
    let (repo_subpath, segments) = validate_repo_subpath(&raw_subpath)?;
    let raw_branch = required_header(headers, "x-nacho-branch")?;
    let branch = validate_branch_name(&raw_branch)?;
    let raw_base_commit = required_header(headers, "x-nacho-base-commit")?;
    let base_commit = validate_oid(&raw_base_commit, "x-nacho-base-commit")?;
    let raw_expected_tree = required_header(headers, "x-nacho-expected-tree-sha")?;
    let expected_tree_sha = validate_oid(&raw_expected_tree, "x-nacho-expected-tree-sha")?;
    let git_user_name = optional_identity_header(headers, "x-nacho-git-user-name", "User")?;
    let git_user_email =
        optional_identity_header(headers, "x-nacho-git-user-email", "user@local")?;
    Ok(HydrateHeaders {
        expected_generation,
        expected_workspace_id,
        repo_subpath,
        segments,
        branch,
        base_commit,
        expected_tree_sha,
        git_user_name,
        git_user_email,
    })
}

pub async fn hydrate_repo(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Body,
) -> ExportResult<Json<HydrateRepoRes>> {
    let req = parse_hydrate_headers(&headers)?;
    let _writer_guard = state.try_enter_writer().ok_or_else(|| {
        export_err(
            StatusCode::CONFLICT,
            "container_busy",
            "workspace is frozen for snapshot export",
        )
    })?;
    let _ws_guard = state.workspace_lock.write().await;
    let workspace_id =
        verify_export_identity(&state, &req.expected_generation, &req.expected_workspace_id)
            .await?;
    check_ancestors_no_symlink(&state.workspace_dir, &req.segments)?;
    let target = req
        .segments
        .iter()
        .fold(state.workspace_dir.clone(), |acc, seg| acc.join(seg));
    match fs::symlink_metadata(&target) {
        Err(err) if err.kind() == ErrorKind::NotFound => {
            let res = install_fresh_repo(
                &state,
                &workspace_id,
                &req,
                body,
                tar_unpack::UnpackBudget::default(),
            )
            .await?;
            Ok(Json(res))
        }
        Ok(meta) => {
            let res = verify_existing_repo(&state, &workspace_id, &req, &target, &meta).await?;
            Ok(Json(res))
        }
        Err(err) => Err(export_err(
            StatusCode::CONFLICT,
            "checkout_conflict",
            format!("unable to inspect target repo path: {err}"),
        )),
    }
}

pub async fn probe_repo(
    State(state): State<AppState>,
    Json(req): Json<ProbeRepoReq>,
) -> ExportResult<Json<ProbeRepoRes>> {
    let expected_gen = req.expected_generation.trim();
    let expected_ws = req.expected_workspace_id.trim();
    if expected_gen.is_empty() || expected_ws.is_empty() {
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "invalid_input",
            "expected_generation and expected_workspace_id are required",
        ));
    }
    let (_, segments) = validate_repo_subpath(&req.repo_subpath)?;
    let expected_tree = validate_oid(&req.expected_base_tree_sha, "expected_base_tree_sha")?;
    let _ws_guard = state.workspace_lock.read().await;
    let workspace_id = verify_export_identity(&state, expected_gen, expected_ws).await?;
    let probe_state = inspect_probe_state(&state.workspace_dir, &segments, &expected_tree).await;
    Ok(Json(ProbeRepoRes {
        generation: state.generation.clone(),
        workspace_id,
        state: probe_state,
    }))
}

async fn install_fresh_repo(
    state: &AppState,
    workspace_id: &str,
    req: &HydrateHeaders,
    body: Body,
    budget: tar_unpack::UnpackBudget,
) -> ExportResult<HydrateRepoRes> {
    let target = req
        .segments
        .iter()
        .fold(state.workspace_dir.clone(), |acc, seg| acc.join(seg));
    let archive_temp = create_private_archive_file()?;
    stream_body_to_handle(body, &archive_temp, MAX_HYDRATE_ARCHIVE_BYTES).await?;
    let mut stage = TempStageDir::create_in(&state.workspace_dir)?;
    let stage_path = stage.path().to_path_buf();
    let unpack_file = rewind_archive_handle(&archive_temp)?;
    tokio::task::spawn_blocking(move || {
        let _keep_alive = archive_temp;
        tar_unpack::unpack_targz_reader_with_budget(unpack_file, &stage_path, budget)
    })
    .await
    .map_err(|_| {
        export_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "unpack_failed",
            "archive unpack task panicked",
        )
    })??;
    let (head_sha, tree_sha) = init_root_commit(stage.path(), req).await?;
    if tree_sha != req.expected_tree_sha {
        return Err(export_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "tree_mismatch",
            format!(
                "computed tree {tree_sha} does not match expected tree {}",
                req.expected_tree_sha
            ),
        ));
    }
    match install_stage_noreplace(&state.workspace_dir, stage.leaf_name(), &req.segments)? {
        InstallOutcome::Installed => {
            stage.commit();
            Ok(HydrateRepoRes {
                status: HydrateRepoStatus::Hydrated,
                generation: state.generation.clone(),
                workspace_id: workspace_id.to_owned(),
                repo_subpath: req.repo_subpath.clone(),
                branch: req.branch.clone(),
                head_sha,
                tree_sha,
            })
        }
        InstallOutcome::AlreadyExists => {
            drop(stage);
            let meta = fs::symlink_metadata(&target).map_err(|err| {
                export_err(
                    StatusCode::CONFLICT,
                    "checkout_conflict",
                    format!("target appeared concurrently and could not be inspected: {err}"),
                )
            })?;
            verify_existing_repo(state, workspace_id, req, &target, &meta).await
        }
    }
}

#[cfg(test)]
pub(crate) async fn hydrate_repo_with_budget(
    state: &AppState,
    headers: &HeaderMap,
    body: Body,
    budget: tar_unpack::UnpackBudget,
) -> ExportResult<HydrateRepoRes> {
    let req = parse_hydrate_headers(headers)?;
    let _writer_guard = state.try_enter_writer().ok_or_else(|| {
        export_err(
            StatusCode::CONFLICT,
            "container_busy",
            "workspace is frozen for snapshot export",
        )
    })?;
    let _ws_guard = state.workspace_lock.write().await;
    let workspace_id =
        verify_export_identity(state, &req.expected_generation, &req.expected_workspace_id).await?;
    check_ancestors_no_symlink(&state.workspace_dir, &req.segments)?;
    install_fresh_repo(state, &workspace_id, &req, body, budget).await
}

fn create_private_archive_file() -> ExportResult<NamedTempFile> {
    tempfile::Builder::new()
        .prefix("nacho-hydrate-archive-")
        .suffix(".tar.gz")
        .tempfile()
        .map_err(|err| {
            export_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "temp_archive_failed",
                format!("failed to create private temporary archive file: {err}"),
            )
        })
}

fn rewind_archive_handle(archive_temp: &NamedTempFile) -> ExportResult<std::fs::File> {
    let mut handle = archive_temp.as_file().try_clone().map_err(|err| {
        export_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "temp_archive_failed",
            format!("failed to clone temporary archive handle: {err}"),
        )
    })?;
    handle.seek(SeekFrom::Start(0)).map_err(|err| {
        export_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "temp_archive_failed",
            format!("failed to rewind temporary archive handle: {err}"),
        )
    })?;
    Ok(handle)
}

async fn verify_existing_repo(
    state: &AppState,
    workspace_id: &str,
    req: &HydrateHeaders,
    target: &Path,
    meta: &fs::Metadata,
) -> ExportResult<HydrateRepoRes> {
    if !meta.file_type().is_dir() {
        return Err(export_err(
            StatusCode::CONFLICT,
            "checkout_conflict",
            "target path exists and is not a directory",
        ));
    }
    check_plain_git_dir(target)?;
    let git = GitRunner {
        repo_root: target,
        deadline: Instant::now() + HYDRATE_GIT_DEADLINE,
        explicit_git_dir: true,
    };
    if !git_has_tree(&git, &req.expected_tree_sha).await {
        return Err(export_err(
            StatusCode::CONFLICT,
            "checkout_conflict",
            "existing checkout does not contain expected base tree",
        ));
    }
    let Some(head_sha) = git_rev_parse_oid(&git, "HEAD").await else {
        return Err(export_err(
            StatusCode::CONFLICT,
            "checkout_conflict",
            "existing checkout HEAD does not resolve cleanly",
        ));
    };
    let Some(tree_sha) = git_rev_parse_oid(&git, "HEAD^{tree}").await else {
        return Err(export_err(
            StatusCode::CONFLICT,
            "checkout_conflict",
            "existing checkout HEAD tree does not resolve cleanly",
        ));
    };
    let observed_branch = git_observed_branch(&git)
        .await
        .unwrap_or_else(|| "HEAD".to_owned());
    Ok(HydrateRepoRes {
        status: HydrateRepoStatus::AlreadyPresent,
        generation: state.generation.clone(),
        workspace_id: workspace_id.to_owned(),
        repo_subpath: req.repo_subpath.clone(),
        branch: observed_branch,
        head_sha,
        tree_sha,
    })
}

async fn inspect_probe_state(
    workspace_dir: &Path,
    segments: &[String],
    expected_tree_sha: &str,
) -> CheckoutProbeState {
    if let Err((_, body)) = check_ancestors_no_symlink(workspace_dir, segments) {
        return CheckoutProbeState::Unsupported {
            reason: body.message.clone(),
        };
    }
    let target = segments
        .iter()
        .fold(workspace_dir.to_path_buf(), |acc, seg| acc.join(seg));
    let meta = match fs::symlink_metadata(&target) {
        Err(err) if err.kind() == ErrorKind::NotFound => return CheckoutProbeState::Absent,
        Err(err) => {
            return CheckoutProbeState::Unsupported {
                reason: format!("stat_failed: {err}"),
            };
        }
        Ok(m) => m,
    };
    if !meta.file_type().is_dir() {
        return CheckoutProbeState::Unsupported {
            reason: "target_not_directory".to_owned(),
        };
    }
    match fs::symlink_metadata(target.join(".git")) {
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return CheckoutProbeState::Unsupported {
                reason: "not_a_git_repo".to_owned(),
            };
        }
        Err(err) => {
            return CheckoutProbeState::Unsupported {
                reason: format!("git_stat_failed: {err}"),
            };
        }
        Ok(git_meta) if !git_meta.file_type().is_dir() => {
            return CheckoutProbeState::Unsupported {
                reason: "unsupported_checkout_layout".to_owned(),
            };
        }
        Ok(_) => {}
    }
    let git = GitRunner {
        repo_root: &target,
        deadline: Instant::now() + HYDRATE_GIT_DEADLINE,
        explicit_git_dir: true,
    };
    let head_sha = git_rev_parse_oid(&git, "HEAD").await;
    let has_expected_tree = git_has_tree(&git, expected_tree_sha).await;
    CheckoutProbeState::PlainCheckout {
        head_sha,
        has_expected_tree,
    }
}

fn check_ancestors_no_symlink(workspace_dir: &Path, segments: &[String]) -> ExportResult<()> {
    let mut cur = workspace_dir.to_path_buf();
    for seg in &segments[..segments.len().saturating_sub(1)] {
        cur.push(seg);
        match fs::symlink_metadata(&cur) {
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
            Ok(meta) if meta.file_type().is_dir() => continue,
            Ok(_) => {
                return Err(export_err(
                    StatusCode::CONFLICT,
                    "checkout_conflict",
                    "ancestor path component is not a real directory",
                ));
            }
            Err(err) => {
                return Err(export_err(
                    StatusCode::CONFLICT,
                    "checkout_conflict",
                    format!("unable to inspect ancestor path: {err}"),
                ));
            }
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub(crate) fn install_stage_noreplace(
    workspace_dir: &Path,
    stage_leaf: &str,
    segments: &[String],
) -> ExportResult<InstallOutcome> {
    use std::os::fd::AsRawFd;
    let Some(target_leaf) = segments.last() else {
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "invalid_path",
            "repo_subpath must not be empty",
        ));
    };
    let ws_fd = open_dir_nofollow(workspace_dir)?;
    let parent_fd = ensure_and_pin_parent_fd(&ws_fd, &segments[..segments.len() - 1])?;
    let c_stage = cstr_segment(stage_leaf)?;
    let c_target = cstr_segment(target_leaf)?;
    let rc = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            ws_fd.as_raw_fd(),
            c_stage.as_ptr(),
            parent_fd.as_raw_fd(),
            c_target.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if rc == 0 {
        return Ok(InstallOutcome::Installed);
    }
    let err = std::io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::EEXIST) | Some(libc::ENOTEMPTY) => Ok(InstallOutcome::AlreadyExists),
        _ => Err(export_err(
            StatusCode::CONFLICT,
            "checkout_conflict",
            format!("failed to install staged repository: {err}"),
        )),
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn install_stage_noreplace(
    _workspace_dir: &Path,
    _stage_leaf: &str,
    _segments: &[String],
) -> ExportResult<InstallOutcome> {
    Err(export_err(
        StatusCode::NOT_IMPLEMENTED,
        "unsupported_platform",
        "atomic no-replace repository install requires Linux renameat2",
    ))
}

#[cfg(target_os = "linux")]
fn open_dir_nofollow(path: &Path) -> ExportResult<std::os::fd::OwnedFd> {
    use std::os::fd::FromRawFd;
    use std::os::unix::ffi::OsStrExt;
    let cpath = CString::new(path.as_os_str().as_bytes()).map_err(|_| {
        export_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "install_failed",
            "workspace directory path contains NUL byte",
        )
    })?;
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let fd = unsafe { libc::open(cpath.as_ptr(), flags) };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        return Err(export_err(
            StatusCode::CONFLICT,
            "checkout_conflict",
            format!("failed to open workspace root directory: {err}"),
        ));
    }
    Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
}

#[cfg(target_os = "linux")]
fn ensure_and_pin_parent_fd(
    ws_fd: &std::os::fd::OwnedFd,
    parents: &[String],
) -> ExportResult<std::os::fd::OwnedFd> {
    use std::os::fd::{AsRawFd, FromRawFd};
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let mut cur = dup_fd(ws_fd)?;
    for seg in parents {
        let cseg = cstr_segment(seg)?;
        let mkdir_rc = unsafe { libc::mkdirat(cur.as_raw_fd(), cseg.as_ptr(), 0o755) };
        if mkdir_rc != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::EEXIST) {
                return Err(export_err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "install_failed",
                    format!("failed to create parent directory: {err}"),
                ));
            }
        }
        let next = unsafe { libc::openat(cur.as_raw_fd(), cseg.as_ptr(), flags) };
        if next < 0 {
            let err = std::io::Error::last_os_error();
            return Err(export_err(
                StatusCode::CONFLICT,
                "checkout_conflict",
                format!("parent path component is not a real directory: {err}"),
            ));
        }
        cur = unsafe { std::os::fd::OwnedFd::from_raw_fd(next) };
    }
    Ok(cur)
}

#[cfg(target_os = "linux")]
fn dup_fd(fd: &std::os::fd::OwnedFd) -> ExportResult<std::os::fd::OwnedFd> {
    use std::os::fd::{AsRawFd, FromRawFd};
    let duped = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if duped < 0 {
        return Err(export_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "install_failed",
            "failed to duplicate directory descriptor",
        ));
    }
    Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(duped) })
}

#[cfg(target_os = "linux")]
fn cstr_segment(seg: &str) -> ExportResult<CString> {
    CString::new(seg).map_err(|_| {
        export_err(
            StatusCode::BAD_REQUEST,
            "invalid_path",
            "path segment contains NUL byte",
        )
    })
}

fn check_plain_git_dir(target: &Path) -> ExportResult<()> {
    match fs::symlink_metadata(target.join(".git")) {
        Ok(meta) if meta.file_type().is_dir() => Ok(()),
        Ok(_) => Err(export_err(
            StatusCode::CONFLICT,
            "checkout_conflict",
            "linked worktrees and .git indirection files are not supported",
        )),
        Err(err) if err.kind() == ErrorKind::NotFound => Err(export_err(
            StatusCode::CONFLICT,
            "checkout_conflict",
            "existing directory is not a git repository",
        )),
        Err(err) => Err(export_err(
            StatusCode::CONFLICT,
            "checkout_conflict",
            format!("unable to inspect .git directory: {err}"),
        )),
    }
}

async fn stream_body_to_handle(
    body: Body,
    archive_temp: &NamedTempFile,
    max_bytes: usize,
) -> ExportResult<()> {
    let std_file = archive_temp.as_file().try_clone().map_err(|err| {
        export_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "temp_archive_failed",
            format!("failed to clone temp archive handle: {err}"),
        )
    })?;
    let mut file = tokio::fs::File::from_std(std_file);
    let mut stream = body.into_data_stream();
    let mut total = 0_usize;
    while let Some(item) = stream.next().await {
        let chunk = item.map_err(|err| {
            export_err(
                StatusCode::BAD_REQUEST,
                "body_read_failed",
                format!("failed to read archive stream: {err}"),
            )
        })?;
        total = total.saturating_add(chunk.len());
        if total > max_bytes {
            return Err(export_err(
                StatusCode::PAYLOAD_TOO_LARGE,
                "payload_too_large",
                "archive stream exceeds 32 MiB limit",
            ));
        }
        file.write_all(&chunk).await.map_err(|err| {
            export_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "temp_archive_failed",
                format!("failed to write staged archive: {err}"),
            )
        })?;
    }
    if total == 0 {
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "invalid_archive",
            "archive body must not be empty",
        ));
    }
    file.flush().await.map_err(|err| {
        export_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "temp_archive_failed",
            format!("failed to flush staged archive: {err}"),
        )
    })
}

async fn init_root_commit(stage_dir: &Path, req: &HydrateHeaders) -> ExportResult<(String, String)> {
    let git = GitRunner {
        repo_root: stage_dir,
        deadline: Instant::now() + HYDRATE_GIT_DEADLINE,
        explicit_git_dir: false,
    };
    run_git_stage(&git, &["init", "-q", "-b", &req.branch]).await?;
    run_git_stage(&git, &["config", "user.name", &req.git_user_name]).await?;
    run_git_stage(&git, &["config", "user.email", &req.git_user_email]).await?;
    run_git_stage(&git, &["add", "-f", "-A"]).await?;
    let commit_msg = format!("Base checkout ({})", req.base_commit);
    run_git_stage(&git, &["commit", "-q", "--allow-empty", "-m", &commit_msg]).await?;
    let explicit_git = GitRunner {
        repo_root: stage_dir,
        deadline: git.deadline,
        explicit_git_dir: true,
    };
    let tree_sha = git_rev_parse_oid(&explicit_git, "HEAD^{tree}")
        .await
        .ok_or_else(|| {
            export_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "git_error",
                "failed to resolve hydrated HEAD tree",
            )
        })?;
    let head_sha = git_rev_parse_oid(&explicit_git, "HEAD")
        .await
        .ok_or_else(|| {
            export_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "git_error",
                "failed to resolve hydrated HEAD commit",
            )
        })?;
    Ok((head_sha, tree_sha))
}

async fn run_git_stage(git: &GitRunner<'_>, args: &[&str]) -> ExportResult<()> {
    let out = git
        .run(
            args,
            None,
            None,
            StreamCaps {
                max_stdout_bytes: 8 * 1024,
                max_nul_records: None,
                overflow_code: "git_error",
            },
        )
        .await?;
    if out.success {
        return Ok(());
    }
    Err(export_err(
        StatusCode::INTERNAL_SERVER_ERROR,
        "git_error",
        stderr_summary(&out.stderr, "git command failed"),
    ))
}

async fn git_has_tree(git: &GitRunner<'_>, oid: &str) -> bool {
    let Ok(out) = git
        .run(
            &["cat-file", "-t", oid],
            None,
            None,
            StreamCaps {
                max_stdout_bytes: 64,
                max_nul_records: None,
                overflow_code: "git_error",
            },
        )
        .await
    else {
        return false;
    };
    out.success && String::from_utf8_lossy(&out.stdout).trim() == "tree"
}

async fn git_rev_parse_oid(git: &GitRunner<'_>, rev: &str) -> Option<String> {
    let out = git
        .run(
            &["rev-parse", "--verify", "--quiet", rev],
            None,
            None,
            StreamCaps {
                max_stdout_bytes: 128,
                max_nul_records: None,
                overflow_code: "git_error",
            },
        )
        .await
        .ok()?;
    if !out.success {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if text.len() == 40 && text.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(text.to_ascii_lowercase())
    } else {
        None
    }
}

async fn git_observed_branch(git: &GitRunner<'_>) -> Option<String> {
    let out = git
        .run(
            &["symbolic-ref", "--short", "-q", "HEAD"],
            None,
            None,
            StreamCaps {
                max_stdout_bytes: 512,
                max_nul_records: None,
                overflow_code: "git_error",
            },
        )
        .await
        .ok()?;
    if !out.success {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if text.is_empty() { None } else { Some(text) }
}
