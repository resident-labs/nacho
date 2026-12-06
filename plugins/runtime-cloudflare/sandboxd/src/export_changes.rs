use std::collections::BTreeSet;
use std::collections::hash_map::RandomState;
use std::ffi::CString;
use std::hash::BuildHasher;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::extract::State;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};

use crate::export::{
    ExportResult, export_err, open_root_dir, open_subdir_nofollow, path_to_cstring,
    validate_export_path, verify_export_identity,
};
use crate::state::AppState;

const MAX_CAPTURE_ENTRIES: usize = 2_048;
const MAX_CAPTURE_FILE_BYTES: usize = 10 * 1024 * 1024;
const MAX_CAPTURE_TOTAL_BYTES: usize = 64 * 1024 * 1024;
const MAX_DISCOVERY_BYTES: usize = 1024 * 1024;
const MAX_INDEX_BYTES: usize = 64 * 1024 * 1024;
const MAX_ENTRIES: usize = 200;
const MAX_FILE_BYTES: usize = 10 * 1024 * 1024;
const MAX_TOTAL_BYTES: usize = 16 * 1024 * 1024;
const MAX_DIFF_LIST_BYTES: usize = 1024 * 1024;
const MAX_WIRE_RESPONSE_BYTES: usize = 24 * 1024 * 1024;
const MAX_PATH_BYTES: usize = 4096;
const MAX_SUBJECTS: usize = 64;
const MAX_SUBJECT_BYTES: usize = 256;
const MAX_TOTAL_SUBJECTS_BYTES: usize = 16 * 1024;
const MAX_STDERR_BYTES: usize = 8 * 1024;
const MAX_CONFIG_BYTES: usize = 256 * 1024;
const READ_CHUNK_BYTES: usize = 8192;
const CMD_TIMEOUT: Duration = Duration::from_secs(10);
const OVERALL_TIMEOUT: Duration = Duration::from_secs(30);

static TMP_INDEX_SEQ: AtomicU64 = AtomicU64::new(1);

fn default_max_entries() -> usize {
    MAX_ENTRIES
}

fn default_max_file_bytes() -> usize {
    MAX_FILE_BYTES
}

fn default_max_total_bytes() -> usize {
    MAX_TOTAL_BYTES
}

#[derive(Debug, Deserialize)]
pub struct ExportChangesReq {
    #[serde(default)]
    pub repo_subpath: Option<String>,
    #[serde(default)]
    pub base_tree_sha: String,
    #[serde(default)]
    pub base_commit_sha: Option<String>,
    #[serde(default)]
    pub expected_generation: String,
    #[serde(default)]
    pub expected_workspace_id: String,
    #[serde(default = "default_max_entries")]
    pub max_entries: usize,
    #[serde(default = "default_max_file_bytes")]
    pub max_file_bytes: usize,
    #[serde(default = "default_max_total_bytes")]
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

#[derive(Debug, Deserialize)]
pub struct MarkPublishedReq {
    #[serde(default)]
    pub repo_subpath: Option<String>,
    #[serde(default)]
    pub snapshot_tree_sha: String,
    #[serde(default)]
    pub expected_generation: String,
    #[serde(default)]
    pub expected_workspace_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarkPublishedRes {
    pub generation: String,
    pub workspace_id: String,
    pub published_tree_sha: String,
}

struct DeltaBudget {
    max_entries: usize,
    max_file_bytes: usize,
    max_total_bytes: usize,
}

struct ExportRunParams<'a> {
    workspace_dir: &'a Path,
    subpath_segs: &'a [String],
    base_tree_sha: &'a str,
    base_commit_sha: Option<&'a str>,
    budget: &'a DeltaBudget,
    generation: &'a str,
    workspace_id: &'a str,
}

struct StreamCaps {
    max_stdout_bytes: usize,
    max_nul_records: Option<usize>,
    overflow_code: &'static str,
}

struct GitRunOutput {
    success: bool,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

#[cfg(unix)]
struct RepoHandles {
    repo_root_fd: std::os::fd::OwnedFd,
    git_dir_fd: std::os::fd::OwnedFd,
}

#[cfg(unix)]
struct TempIndexFile {
    path: PathBuf,
}

#[cfg(unix)]
impl TempIndexFile {
    fn create_private() -> ExportResult<(Self, std::fs::File)> {
        use std::os::fd::FromRawFd;
        use std::os::unix::ffi::OsStrExt;
        let base = std::env::temp_dir();
        for _ in 0..16 {
            let path = unique_temp_index_path(&base);
            let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) else {
                continue;
            };
            let flags = libc::O_CREAT | libc::O_EXCL | libc::O_RDWR | libc::O_CLOEXEC;
            let fd = unsafe { libc::open(cpath.as_ptr(), flags, 0o600) };
            if fd >= 0 {
                let file = unsafe { std::fs::File::from_raw_fd(fd) };
                return Ok((Self { path }, file));
            }
            if std::io::Error::last_os_error().raw_os_error() != Some(libc::EEXIST) {
                break;
            }
        }
        Err(export_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "temp_index_failed",
            "failed to create private temporary index",
        ))
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(unix)]
impl Drop for TempIndexFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(unix)]
fn unique_temp_index_path(base: &Path) -> PathBuf {
    let seq = TMP_INDEX_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let rand = RandomState::new().hash_one((nanos, pid, seq));
    base.join(format!("nacho-export-idx-{pid}-{seq}-{rand:016x}"))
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

fn validate_optional_oid(raw: Option<&str>, field: &str) -> ExportResult<Option<String>> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some(value) => validate_oid(value, field).map(Some),
        None => Ok(None),
    }
}

fn validate_identity_inputs<'a>(
    expected_gen: &'a str,
    expected_ws: &'a str,
) -> ExportResult<(&'a str, &'a str)> {
    let gen_trimmed = expected_gen.trim();
    if gen_trimmed.is_empty() {
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "invalid_input",
            "expected_generation is required",
        ));
    }
    let ws_trimmed = expected_ws.trim();
    if ws_trimmed.is_empty() {
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "invalid_input",
            "expected_workspace_id is required",
        ));
    }
    Ok((gen_trimmed, ws_trimmed))
}

fn validate_repo_subpath(subpath: Option<&str>) -> ExportResult<Vec<String>> {
    match subpath {
        Some(raw) if !raw.is_empty() => validate_export_path(raw)
            .map(|segs| segs.into_iter().map(str::to_owned).collect()),
        _ => Ok(Vec::new()),
    }
}

fn validate_candidate_path(raw: &str) -> ExportResult<Vec<&str>> {
    if raw.ends_with('/') {
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "unsupported_entry_type",
            "nested git repositories and directory entries are not supported",
        ));
    }
    if raw.is_empty()
        || raw.len() > MAX_PATH_BYTES
        || raw.starts_with('/')
        || raw.starts_with('\\')
        || raw.contains('\\')
        || raw.chars().any(char::is_control)
    {
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "invalid_path",
            "path must be a valid literal UTF-8 repo-relative path",
        ));
    }
    let mut segs = Vec::new();
    for seg in raw.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." || seg == ".git" {
            return Err(export_err(
                StatusCode::BAD_REQUEST,
                "invalid_path",
                "path contains disallowed segment",
            ));
        }
        segs.push(seg);
    }
    Ok(segs)
}

pub async fn export_changes(
    State(state): State<AppState>,
    Json(req): Json<ExportChangesReq>,
) -> ExportResult<Response> {
    let (expected_gen, expected_ws) =
        validate_identity_inputs(&req.expected_generation, &req.expected_workspace_id)?;
    let base_tree_sha = validate_oid(&req.base_tree_sha, "base_tree_sha")?;
    let base_commit_sha = validate_optional_oid(req.base_commit_sha.as_deref(), "base_commit_sha")?;
    let subpath_segs = validate_repo_subpath(req.repo_subpath.as_deref())?;
    let budget = DeltaBudget {
        max_entries: req.max_entries.min(MAX_ENTRIES),
        max_file_bytes: req.max_file_bytes.min(MAX_FILE_BYTES),
        max_total_bytes: req.max_total_bytes.min(MAX_TOTAL_BYTES),
    };
    let _ws_guard = state.workspace_lock.read().await;
    let workspace_id = verify_export_identity(&state, expected_gen, expected_ws).await?;
    let res = run_export_changes(&ExportRunParams {
        workspace_dir: &state.workspace_dir,
        subpath_segs: &subpath_segs,
        base_tree_sha: &base_tree_sha,
        base_commit_sha: base_commit_sha.as_deref(),
        budget: &budget,
        generation: &state.generation,
        workspace_id: &workspace_id,
    })
    .await?;
    serialize_bounded_response(&res)
}

pub async fn mark_published(
    State(state): State<AppState>,
    Json(req): Json<MarkPublishedReq>,
) -> ExportResult<Json<MarkPublishedRes>> {
    let (expected_gen, expected_ws) =
        validate_identity_inputs(&req.expected_generation, &req.expected_workspace_id)?;
    let snapshot_tree_sha = validate_oid(&req.snapshot_tree_sha, "snapshot_tree_sha")?;
    let subpath_segs = validate_repo_subpath(req.repo_subpath.as_deref())?;
    let _ws_guard = state.workspace_lock.read().await;
    let workspace_id = verify_export_identity(&state, expected_gen, expected_ws).await?;
    run_mark_published(&state.workspace_dir, &subpath_segs, &snapshot_tree_sha).await?;
    Ok(Json(MarkPublishedRes {
        generation: state.generation.clone(),
        workspace_id,
        published_tree_sha: snapshot_tree_sha,
    }))
}

fn serialize_bounded_response(res: &ExportChangesRes) -> ExportResult<Response> {
    let bytes = serde_json::to_vec(res).map_err(|_| {
        export_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "serialize_failed",
            "failed to serialize changeset response",
        )
    })?;
    if bytes.len() > MAX_WIRE_RESPONSE_BYTES {
        return Err(export_err(
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
            "serialized changeset response exceeds wire limit",
        ));
    }
    let mut response = Response::new(axum::body::Body::from(bytes));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    Ok(response)
}

#[cfg(not(unix))]
async fn run_export_changes(_params: &ExportRunParams<'_>) -> ExportResult<ExportChangesRes> {
    Err(export_err(
        StatusCode::NOT_IMPLEMENTED,
        "unsupported_platform",
        "confined changeset export requires unix",
    ))
}

#[cfg(not(unix))]
async fn run_mark_published(
    _workspace_dir: &Path,
    _subpath_segs: &[String],
    _snapshot_tree_sha: &str,
) -> ExportResult<()> {
    Err(export_err(
        StatusCode::NOT_IMPLEMENTED,
        "unsupported_platform",
        "confined changeset export requires unix",
    ))
}

#[cfg(unix)]
async fn run_mark_published(
    workspace_dir: &Path,
    subpath_segs: &[String],
    snapshot_tree_sha: &str,
) -> ExportResult<()> {
    let deadline = Instant::now() + OVERALL_TIMEOUT;
    let handles = open_repo_handles(workspace_dir, subpath_segs)?;
    let git = GitRunner {
        handles: &handles,
        deadline,
    };
    validate_repo_config(&git).await?;
    verify_tree_object(&git, snapshot_tree_sha, "tree_not_found").await?;
    let out = git
        .run(
            &["update-ref", "--no-deref", "refs/nacho/published", snapshot_tree_sha],
            None,
            None,
            StreamCaps {
                max_stdout_bytes: 1024,
                max_nul_records: None,
                overflow_code: "git_error",
            },
        )
        .await?;
    if !out.success {
        return Err(export_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "pin_failed",
            stderr_summary(&out.stderr, "failed to update published ref"),
        ));
    }
    Ok(())
}

#[cfg(unix)]
async fn run_export_changes(params: &ExportRunParams<'_>) -> ExportResult<ExportChangesRes> {
    let deadline = Instant::now() + OVERALL_TIMEOUT;
    let handles = open_repo_handles(params.workspace_dir, params.subpath_segs)?;
    let git = GitRunner {
        handles: &handles,
        deadline,
    };
    validate_repo_config(&git).await?;
    verify_tree_object(&git, params.base_tree_sha, "base_tree_not_found").await?;
    let tmp_index = seed_temp_index(&git).await?;
    check_unmerged_index(&git, tmp_index.path()).await?;
    let candidates = discover_candidates(&git, tmp_index.path()).await?;
    let (removals, additions) = ingest_candidates(&git, tmp_index.path(), &candidates).await?;
    apply_index_updates(&git, tmp_index.path(), &removals, &additions).await?;
    let snapshot_tree_sha = write_snapshot_tree(&git, tmp_index.path()).await?;
    let entries = if snapshot_tree_sha == params.base_tree_sha {
        Vec::new()
    } else {
        collect_tree_delta(&git, params.base_tree_sha, &snapshot_tree_sha, params.budget).await?
    };
    let head_sha = resolve_head_commit(&git).await?;
    let commit_subjects =
        collect_commit_subjects(&git, params.base_commit_sha, head_sha.as_deref()).await?;
    Ok(ExportChangesRes {
        generation: params.generation.to_owned(),
        workspace_id: params.workspace_id.to_owned(),
        base_tree_sha: params.base_tree_sha.to_owned(),
        snapshot_tree_sha,
        head_sha,
        commit_subjects,
        entries,
    })
}

#[cfg(unix)]
fn open_repo_handles(workspace_dir: &Path, subpath_segs: &[String]) -> ExportResult<RepoHandles> {
    let mut repo_root_fd = open_root_dir(workspace_dir)?;
    for seg in subpath_segs {
        repo_root_fd = open_subdir_nofollow(&repo_root_fd, seg)?;
    }
    let git_dir_fd = open_git_dir(&repo_root_fd)?;
    validate_git_dir_layout(&git_dir_fd)?;
    Ok(RepoHandles {
        repo_root_fd,
        git_dir_fd,
    })
}

#[cfg(unix)]
fn open_git_dir(repo_root_fd: &std::os::fd::OwnedFd) -> ExportResult<std::os::fd::OwnedFd> {
    use std::os::fd::{AsRawFd, FromRawFd};
    let cgit = path_to_cstring(".git")?;
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let fd = unsafe { libc::openat(repo_root_fd.as_raw_fd(), cgit.as_ptr(), flags) };
    if fd < 0 {
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "not_a_git_repo",
            "checkout must contain a real .git directory",
        ));
    }
    Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
}

#[cfg(unix)]
fn fstatat_nofollow(
    dir_fd: &std::os::fd::OwnedFd,
    name: &str,
) -> ExportResult<Option<libc::stat>> {
    use std::os::fd::AsRawFd;
    let cname = path_to_cstring(name)?;
    let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
    let rc = unsafe {
        libc::fstatat(
            dir_fd.as_raw_fd(),
            cname.as_ptr(),
            st.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc == 0 {
        return Ok(Some(unsafe { st.assume_init() }));
    }
    let err = std::io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::ENOENT) {
        return Ok(None);
    }
    Err(export_err(
        StatusCode::BAD_REQUEST,
        "invalid_path",
        format!("failed to inspect {name}"),
    ))
}

#[cfg(unix)]
fn open_required_git_subdir(
    dir_fd: &std::os::fd::OwnedFd,
    name: &str,
) -> ExportResult<std::os::fd::OwnedFd> {
    use std::os::fd::{AsRawFd, FromRawFd};
    let cname = path_to_cstring(name)?;
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let fd = unsafe { libc::openat(dir_fd.as_raw_fd(), cname.as_ptr(), flags) };
    if fd < 0 {
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "unsupported_repo_config",
            format!(".git/{name} must be a real directory"),
        ));
    }
    Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
}

#[cfg(unix)]
fn open_optional_git_subdir(
    dir_fd: &std::os::fd::OwnedFd,
    name: &str,
) -> ExportResult<Option<std::os::fd::OwnedFd>> {
    use std::os::fd::{AsRawFd, FromRawFd};
    let cname = path_to_cstring(name)?;
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let fd = unsafe { libc::openat(dir_fd.as_raw_fd(), cname.as_ptr(), flags) };
    if fd >= 0 {
        return Ok(Some(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) }));
    }
    if std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOENT) {
        return Ok(None);
    }
    Err(export_err(
        StatusCode::BAD_REQUEST,
        "unsupported_repo_config",
        format!(".git/{name} must be a real directory"),
    ))
}

#[cfg(unix)]
fn validate_git_dir_layout(git_dir_fd: &std::os::fd::OwnedFd) -> ExportResult<()> {
    let objects_fd = open_required_git_subdir(git_dir_fd, "objects")?;
    let _refs_fd = open_required_git_subdir(git_dir_fd, "refs")?;
    if fstatat_nofollow(git_dir_fd, "commondir")?.is_some() {
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "unsupported_repo_config",
            "git commondir/worktree indirection is not supported",
        ));
    }
    if let Some(cfg_st) = fstatat_nofollow(git_dir_fd, "config")?
        && (cfg_st.st_mode & libc::S_IFMT) != libc::S_IFREG
    {
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "unsupported_repo_config",
            ".git/config must be a regular file",
        ));
    }
    if let Some(obj_info_fd) = open_optional_git_subdir(&objects_fd, "info")?
        && fstatat_nofollow(&obj_info_fd, "alternates")?.is_some()
    {
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "unsupported_repo_config",
            "git object alternates are not supported",
        ));
    }
    if let Some(info_fd) = open_optional_git_subdir(git_dir_fd, "info")?
        && fstatat_nofollow(&info_fd, "sparse-checkout")?.is_some()
    {
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "unsupported_repo_config",
            "sparse-checkout repositories are not supported",
        ));
    }
    Ok(())
}

#[cfg(unix)]
struct GitRunner<'a> {
    handles: &'a RepoHandles,
    deadline: Instant,
}

#[cfg(unix)]
impl<'a> GitRunner<'a> {
    async fn run(
        &self,
        args: &[&str],
        index_path: Option<&Path>,
        stdin_bytes: Option<&[u8]>,
        caps: StreamCaps,
    ) -> ExportResult<GitRunOutput> {
        let timeout = self.next_timeout()?;
        let mut child = self.spawn_git(args, index_path, stdin_bytes.is_some())?;
        let res = tokio::time::timeout(timeout, drive_child(&mut child, stdin_bytes, &caps)).await;
        match res {
            Ok(Ok(output)) => Ok(output),
            Ok(Err(err)) => {
                kill_and_reap(&mut child).await;
                Err(err)
            }
            Err(_) => {
                kill_and_reap(&mut child).await;
                Err(export_err(
                    StatusCode::GATEWAY_TIMEOUT,
                    "export_timeout",
                    "git operation timed out",
                ))
            }
        }
    }

    fn next_timeout(&self) -> ExportResult<Duration> {
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(export_err(
                StatusCode::GATEWAY_TIMEOUT,
                "export_timeout",
                "changeset export deadline exceeded",
            ));
        }
        Ok(remaining.min(CMD_TIMEOUT))
    }

    fn spawn_git(
        &self,
        args: &[&str],
        index_path: Option<&Path>,
        has_stdin: bool,
    ) -> ExportResult<Child> {
        use std::os::fd::AsRawFd;
        let repo_raw = self.handles.repo_root_fd.as_raw_fd();
        let git_raw = self.handles.git_dir_fd.as_raw_fd();
        let mut cmd = Command::new("git");
        cmd.arg("--no-optional-locks")
            .arg(format!("--git-dir=/proc/self/fd/{git_raw}"))
            .arg(format!("--work-tree=/proc/self/fd/{repo_raw}"))
            .args([
                "-c", "core.fsmonitor=false",
                "-c", "core.hooksPath=/dev/null",
                "-c", "core.autocrlf=false",
                "-c", "core.safecrlf=false",
                "-c", "core.quotePath=false",
                "-c", "core.symlinks=true",
                "-c", "diff.external=",
                "-c", "core.excludesFile=/dev/null",
                "-c", "core.attributesFile=/dev/null",
                "-c", "core.alternateRefsCommand=",
                "-c", "core.sshCommand=",
                "-c", "core.askPass=",
                "-c", "core.editor=",
                "-c", "core.pager=",
            ])
            .args(args)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .stdin(if has_stdin {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(idx) = index_path {
            cmd.env("GIT_INDEX_FILE", idx);
        }
        unsafe {
            cmd.pre_exec(move || clear_cloexec_pair(repo_raw, git_raw));
        }
        cmd.spawn().map_err(|_| {
            export_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "git_spawn_failed",
                "failed to spawn git subprocess",
            )
        })
    }
}

#[cfg(unix)]
fn clear_cloexec_pair(fd_a: i32, fd_b: i32) -> std::io::Result<()> {
    for fd in [fd_a, fd_b] {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if flags < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let rc = unsafe { libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) };
        if rc < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

async fn kill_and_reap(child: &mut Child) {
    let _ = child.kill().await;
    let _ = child.wait().await;
}

async fn drive_child(
    child: &mut Child,
    stdin_bytes: Option<&[u8]>,
    caps: &StreamCaps,
) -> ExportResult<GitRunOutput> {
    let stdout_pipe = child.stdout.take().ok_or_else(|| {
        export_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "git_pipe_failed",
            "missing git stdout pipe",
        )
    })?;
    let stderr_pipe = child.stderr.take().ok_or_else(|| {
        export_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "git_pipe_failed",
            "missing git stderr pipe",
        )
    })?;
    let stdin_pipe = child.stdin.take();
    let write_fut = async move {
        if let (Some(mut pipe), Some(bytes)) = (stdin_pipe, stdin_bytes) {
            let _ = pipe.write_all(bytes).await;
            let _ = pipe.shutdown().await;
        }
        Ok::<(), (StatusCode, Json<crate::export::ExportErrorRes>)>(())
    };
    let stdout_fut = read_stream_capped(
        stdout_pipe,
        caps.max_stdout_bytes,
        caps.max_nul_records,
        caps.overflow_code,
    );
    let stderr_fut = read_stream_capped(stderr_pipe, MAX_STDERR_BYTES, None, "git_stderr_overflow");
    let (_, stdout, stderr) = tokio::try_join!(write_fut, stdout_fut, stderr_fut)?;
    let status = child.wait().await.map_err(|_| {
        export_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "git_wait_failed",
            "failed to wait for git subprocess",
        )
    })?;
    Ok(GitRunOutput {
        success: status.success(),
        stdout,
        stderr,
    })
}

async fn read_stream_capped<R: AsyncRead + Unpin>(
    mut reader: R,
    max_bytes: usize,
    max_nul_records: Option<usize>,
    overflow_code: &'static str,
) -> ExportResult<Vec<u8>> {
    let mut out = Vec::new();
    let mut nul_count = 0_usize;
    let mut buf = [0_u8; READ_CHUNK_BYTES];
    loop {
        let n = reader.read(&mut buf).await.map_err(|_| {
            export_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "git_read_failed",
                "failed to read git output",
            )
        })?;
        if n == 0 {
            break;
        }
        if out.len().saturating_add(n) > max_bytes {
            return Err(overflow_error(overflow_code));
        }
        if let Some(limit) = max_nul_records {
            nul_count = nul_count.saturating_add(buf[..n].iter().filter(|&&b| b == 0).count());
            if nul_count > limit {
                return Err(overflow_error(overflow_code));
            }
        }
        out.extend_from_slice(&buf[..n]);
    }
    Ok(out)
}

fn overflow_error(code: &'static str) -> (StatusCode, Json<crate::export::ExportErrorRes>) {
    let status = if matches!(code, "capture_limit_exceeded" | "payload_too_large") {
        StatusCode::PAYLOAD_TOO_LARGE
    } else {
        StatusCode::INTERNAL_SERVER_ERROR
    };
    export_err(status, code, format!("git output exceeded {code} limit"))
}

fn stderr_summary(stderr: &[u8], fallback: &str) -> String {
    let text = String::from_utf8_lossy(stderr);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        fallback.to_owned()
    } else {
        trimmed.chars().take(240).collect()
    }
}

#[cfg(unix)]
async fn validate_repo_config(git: &GitRunner<'_>) -> ExportResult<()> {
    let out = git
        .run(
            &["config", "--local", "--list", "-z"],
            None,
            None,
            StreamCaps {
                max_stdout_bytes: MAX_CONFIG_BYTES,
                max_nul_records: None,
                overflow_code: "unsupported_repo_config",
            },
        )
        .await?;
    if !out.success {
        return Ok(());
    }
    for entry in out.stdout.split(|&b| b == 0).filter(|s| !s.is_empty()) {
        let text = String::from_utf8_lossy(entry);
        let (key, val) = text.split_once('\n').unwrap_or((text.as_ref(), ""));
        let key_lower = key.to_ascii_lowercase();
        let val_lower = val.trim().to_ascii_lowercase();
        if is_unsupported_config_entry(&key_lower, &val_lower) {
            return Err(export_err(
                StatusCode::BAD_REQUEST,
                "unsupported_repo_config",
                format!("unsupported repository config key: {key_lower}"),
            ));
        }
    }
    Ok(())
}

fn is_unsupported_config_entry(key: &str, val: &str) -> bool {
    matches!(
        (key, val),
        ("core.sparsecheckout", "true" | "1" | "yes")
            | ("core.bare", "true" | "1" | "yes")
            | ("extensions.worktreeconfig", "true" | "1" | "yes")
    ) || key == "extensions.partialclone"
        || key == "core.worktree"
        || (key == "extensions.objectformat" && val != "sha1")
}

#[cfg(unix)]
async fn verify_tree_object(
    git: &GitRunner<'_>,
    oid: &str,
    not_found_code: &str,
) -> ExportResult<()> {
    let out = git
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
        .await?;
    if !out.success || String::from_utf8_lossy(&out.stdout).trim() != "tree" {
        return Err(export_err(
            StatusCode::CONFLICT,
            not_found_code,
            format!("Git tree object {oid} was not found"),
        ));
    }
    Ok(())
}

#[cfg(unix)]
async fn seed_temp_index(git: &GitRunner<'_>) -> ExportResult<TempIndexFile> {
    let (tmp_index, dst_file) = TempIndexFile::create_private()?;
    let copied = copy_real_index_if_present(&git.handles.git_dir_fd, dst_file)?;
    if copied {
        return Ok(tmp_index);
    }
    let _ = std::fs::remove_file(tmp_index.path());
    let out = git
        .run(
            &["read-tree", "HEAD"],
            Some(tmp_index.path()),
            None,
            StreamCaps {
                max_stdout_bytes: 1024,
                max_nul_records: None,
                overflow_code: "git_error",
            },
        )
        .await?;
    if !out.success {
        let empty = git
            .run(
                &["read-tree", "--empty"],
                Some(tmp_index.path()),
                None,
                StreamCaps {
                    max_stdout_bytes: 1024,
                    max_nul_records: None,
                    overflow_code: "git_error",
                },
            )
            .await?;
        if !empty.success {
            return Err(export_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "index_seed_failed",
                stderr_summary(&empty.stderr, "failed to initialize temporary index"),
            ));
        }
    }
    Ok(tmp_index)
}

#[cfg(unix)]
fn copy_real_index_if_present(
    git_dir_fd: &std::os::fd::OwnedFd,
    mut dst: std::fs::File,
) -> ExportResult<bool> {
    use std::os::fd::{AsRawFd, FromRawFd};
    let cname = path_to_cstring("index")?;
    let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    let fd = unsafe { libc::openat(git_dir_fd.as_raw_fd(), cname.as_ptr(), flags) };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ENOENT) {
            return Ok(false);
        }
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "unsupported_repo_config",
            ".git/index must be a regular file",
        ));
    }
    let src_fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
    let stat = fstat_fd(&src_fd)?;
    if (stat.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "unsupported_repo_config",
            ".git/index must be a regular file",
        ));
    }
    if stat.st_size.max(0) as u64 > MAX_INDEX_BYTES as u64 {
        return Err(export_err(
            StatusCode::PAYLOAD_TOO_LARGE,
            "capture_limit_exceeded",
            ".git/index exceeds maximum allowed size",
        ));
    }
    let mut src = std::fs::File::from(src_fd);
    copy_file_bounded(&mut src, &mut dst, MAX_INDEX_BYTES)?;
    Ok(true)
}

#[cfg(unix)]
fn copy_file_bounded(
    src: &mut std::fs::File,
    dst: &mut std::fs::File,
    max_bytes: usize,
) -> ExportResult<()> {
    let mut buf = [0_u8; READ_CHUNK_BYTES];
    let mut total = 0_usize;
    loop {
        let n = src.read(&mut buf).map_err(|_| {
            export_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "index_read_failed",
                "failed to read .git/index",
            )
        })?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n);
        if total > max_bytes {
            return Err(export_err(
                StatusCode::PAYLOAD_TOO_LARGE,
                "capture_limit_exceeded",
                ".git/index exceeds maximum allowed size",
            ));
        }
        dst.write_all(&buf[..n]).map_err(|_| {
            export_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "temp_index_failed",
                "failed to write temporary index",
            )
        })?;
    }
    Ok(())
}

#[cfg(unix)]
fn fstat_fd(fd: &std::os::fd::OwnedFd) -> ExportResult<libc::stat> {
    use std::os::fd::AsRawFd;
    let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
    let rc = unsafe { libc::fstat(fd.as_raw_fd(), st.as_mut_ptr()) };
    if rc != 0 {
        return Err(export_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "stat_failed",
            "failed to inspect file descriptor",
        ));
    }
    Ok(unsafe { st.assume_init() })
}

#[cfg(unix)]
async fn check_unmerged_index(git: &GitRunner<'_>, tmp_index: &Path) -> ExportResult<()> {
    let out = git
        .run(
            &["ls-files", "--unmerged", "-z"],
            Some(tmp_index),
            None,
            StreamCaps {
                max_stdout_bytes: 4096,
                max_nul_records: Some(1),
                overflow_code: "unmerged_index",
            },
        )
        .await;
    match out {
        Ok(res) if !res.success => Err(export_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "git_error",
            stderr_summary(&res.stderr, "failed to inspect unmerged index entries"),
        )),
        Ok(res) if !res.stdout.is_empty() => Err(export_err(
            StatusCode::CONFLICT,
            "unmerged_index",
            "repository has unmerged index entries",
        )),
        Ok(_) => Ok(()),
        Err((_status, body)) if body.error == "unmerged_index" => Err(export_err(
            StatusCode::CONFLICT,
            "unmerged_index",
            "repository has unmerged index entries",
        )),
        Err(other) => Err(other),
    }
}

#[cfg(unix)]
async fn discover_candidates(
    git: &GitRunner<'_>,
    tmp_index: &Path,
) -> ExportResult<BTreeSet<String>> {
    let mut paths = BTreeSet::new();
    let diff_out = git
        .run(
            &["diff-files", "--name-only", "-z"],
            Some(tmp_index),
            None,
            StreamCaps {
                max_stdout_bytes: MAX_DISCOVERY_BYTES,
                max_nul_records: Some(MAX_CAPTURE_ENTRIES),
                overflow_code: "capture_limit_exceeded",
            },
        )
        .await?;
    if !diff_out.success {
        return Err(export_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "git_error",
            stderr_summary(&diff_out.stderr, "git diff-files failed"),
        ));
    }
    parse_nul_paths(&diff_out.stdout, &mut paths)?;
    let others_out = git
        .run(
            &["ls-files", "--others", "--exclude-standard", "-z"],
            Some(tmp_index),
            None,
            StreamCaps {
                max_stdout_bytes: MAX_DISCOVERY_BYTES,
                max_nul_records: Some(MAX_CAPTURE_ENTRIES),
                overflow_code: "capture_limit_exceeded",
            },
        )
        .await?;
    if !others_out.success {
        return Err(export_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "git_error",
            stderr_summary(&others_out.stderr, "git ls-files failed"),
        ));
    }
    parse_nul_paths(&others_out.stdout, &mut paths)?;
    if paths.len() > MAX_CAPTURE_ENTRIES {
        return Err(export_err(
            StatusCode::PAYLOAD_TOO_LARGE,
            "capture_limit_exceeded",
            "dirty/untracked file count exceeds capture limit",
        ));
    }
    Ok(paths)
}

fn parse_nul_paths(bytes: &[u8], out: &mut BTreeSet<String>) -> ExportResult<()> {
    for slice in bytes.split(|&b| b == 0).filter(|s| !s.is_empty()) {
        let text = std::str::from_utf8(slice).map_err(|_| {
            export_err(
                StatusCode::BAD_REQUEST,
                "invalid_path",
                "repository contains non-UTF-8 path",
            )
        })?;
        let _ = validate_candidate_path(text)?;
        out.insert(text.to_owned());
    }
    Ok(())
}

#[cfg(unix)]
enum WalkParent {
    Dir(std::os::fd::OwnedFd),
    MissingOrReplacedFile,
}

#[cfg(unix)]
fn walk_to_parent(
    repo_root_fd: &std::os::fd::OwnedFd,
    segments: &[&str],
) -> ExportResult<WalkParent> {
    use std::os::fd::{AsRawFd, FromRawFd};
    let mut cur_fd: Option<std::os::fd::OwnedFd> = None;
    for seg in &segments[..segments.len().saturating_sub(1)] {
        let dir_raw = cur_fd
            .as_ref()
            .map_or(repo_root_fd.as_raw_fd(), AsRawFd::as_raw_fd);
        let cseg = path_to_cstring(seg)?;
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        let fd = unsafe { libc::openat(dir_raw, cseg.as_ptr(), flags) };
        if fd >= 0 {
            cur_fd = Some(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) });
            continue;
        }
        let errno = std::io::Error::last_os_error().raw_os_error();
        return classify_parent_open_error(dir_raw, &cseg, errno);
    }
    match cur_fd {
        Some(fd) => Ok(WalkParent::Dir(fd)),
        None => dup_dir_fd(repo_root_fd).map(WalkParent::Dir),
    }
}

#[cfg(unix)]
fn classify_parent_open_error(
    dir_raw: i32,
    cseg: &CString,
    errno: Option<i32>,
) -> ExportResult<WalkParent> {
    if errno == Some(libc::ENOENT) {
        return Ok(WalkParent::MissingOrReplacedFile);
    }
    if errno == Some(libc::ELOOP) {
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "invalid_path",
            "symlinked intermediate directory is not allowed",
        ));
    }
    if errno == Some(libc::ENOTDIR) {
        let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
        let rc = unsafe {
            libc::fstatat(dir_raw, cseg.as_ptr(), st.as_mut_ptr(), libc::AT_SYMLINK_NOFOLLOW)
        };
        if rc != 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOENT) {
                return Ok(WalkParent::MissingOrReplacedFile);
            }
            return Err(export_err(
                StatusCode::BAD_REQUEST,
                "invalid_path",
                "failed to inspect intermediate path segment",
            ));
        }
        let mode = unsafe { st.assume_init() }.st_mode & libc::S_IFMT;
        return match mode {
            libc::S_IFREG => Ok(WalkParent::MissingOrReplacedFile),
            libc::S_IFLNK => Err(export_err(
                StatusCode::BAD_REQUEST,
                "invalid_path",
                "symlinked intermediate directory is not allowed",
            )),
            _ => Err(export_err(
                StatusCode::BAD_REQUEST,
                "unsupported_entry_type",
                "unsupported intermediate path entry type",
            )),
        };
    }
    Err(export_err(
        StatusCode::BAD_REQUEST,
        "invalid_path",
        "unable to traverse intermediate directory",
    ))
}

#[cfg(unix)]
fn dup_dir_fd(fd: &std::os::fd::OwnedFd) -> ExportResult<std::os::fd::OwnedFd> {
    use std::os::fd::{AsRawFd, FromRawFd};
    let duped = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if duped < 0 {
        return Err(export_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "fd_dup_failed",
            "failed to duplicate directory descriptor",
        ));
    }
    Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(duped) })
}

#[cfg(unix)]
enum IngestedItem {
    Remove,
    Add { mode: &'static str, bytes: Vec<u8> },
    InspectDir,
}

#[cfg(unix)]
fn read_candidate_same_fd(
    repo_root_fd: &std::os::fd::OwnedFd,
    segments: &[&str],
    remaining_capture: usize,
) -> ExportResult<IngestedItem> {
    let parent_fd = match walk_to_parent(repo_root_fd, segments)? {
        WalkParent::Dir(fd) => fd,
        WalkParent::MissingOrReplacedFile => return Ok(IngestedItem::Remove),
    };
    let Some(leaf) = segments.last() else {
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "invalid_path",
            "missing file name",
        ));
    };
    let Some(st) = fstatat_nofollow(&parent_fd, leaf)? else {
        return Ok(IngestedItem::Remove);
    };
    match st.st_mode & libc::S_IFMT {
        libc::S_IFREG => read_regular_leaf(&parent_fd, leaf, remaining_capture),
        libc::S_IFLNK => read_symlink_leaf(&parent_fd, leaf, remaining_capture),
        libc::S_IFDIR => Ok(IngestedItem::InspectDir),
        _ => Err(export_err(
            StatusCode::BAD_REQUEST,
            "unsupported_entry_type",
            "only regular files and symlinks can be exported",
        )),
    }
}

#[cfg(unix)]
fn read_regular_leaf(
    parent_fd: &std::os::fd::OwnedFd,
    leaf: &str,
    remaining_capture: usize,
) -> ExportResult<IngestedItem> {
    use std::os::fd::{AsRawFd, FromRawFd};
    let cleaf = path_to_cstring(leaf)?;
    let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    let fd = unsafe { libc::openat(parent_fd.as_raw_fd(), cleaf.as_ptr(), flags) };
    if fd < 0 {
        let errno = std::io::Error::last_os_error().raw_os_error();
        if errno == Some(libc::ENOENT) {
            return Ok(IngestedItem::Remove);
        }
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "invalid_path",
            "failed to open worktree file safely",
        ));
    }
    let leaf_fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
    let stat = fstat_fd(&leaf_fd)?;
    if (stat.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "unsupported_entry_type",
            "leaf changed to non-regular file during capture",
        ));
    }
    let limit = MAX_CAPTURE_FILE_BYTES.min(remaining_capture);
    if stat.st_size.max(0) as u64 > limit as u64 {
        return Err(export_err(
            StatusCode::PAYLOAD_TOO_LARGE,
            "capture_limit_exceeded",
            "file exceeds capture byte budget",
        ));
    }
    let mode = if (stat.st_mode & 0o100) != 0 {
        "100755"
    } else {
        "100644"
    };
    let bytes = read_file_bounded(std::fs::File::from(leaf_fd), limit)?;
    Ok(IngestedItem::Add { mode, bytes })
}

#[cfg(unix)]
fn read_file_bounded(mut file: std::fs::File, limit: usize) -> ExportResult<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = [0_u8; READ_CHUNK_BYTES];
    loop {
        let n = file.read(&mut buf).map_err(|_| {
            export_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "read_failed",
                "failed to read worktree file",
            )
        })?;
        if n == 0 {
            break;
        }
        if out.len().saturating_add(n) > limit {
            return Err(export_err(
                StatusCode::PAYLOAD_TOO_LARGE,
                "capture_limit_exceeded",
                "file grew beyond capture byte budget",
            ));
        }
        out.extend_from_slice(&buf[..n]);
    }
    Ok(out)
}

#[cfg(unix)]
fn read_symlink_leaf(
    parent_fd: &std::os::fd::OwnedFd,
    leaf: &str,
    remaining_capture: usize,
) -> ExportResult<IngestedItem> {
    use std::os::fd::AsRawFd;
    let cleaf = path_to_cstring(leaf)?;
    let limit = MAX_CAPTURE_FILE_BYTES.min(remaining_capture);
    let mut buf = vec![0_u8; MAX_PATH_BYTES + 1];
    let n = unsafe {
        libc::readlinkat(
            parent_fd.as_raw_fd(),
            cleaf.as_ptr(),
            buf.as_mut_ptr().cast::<libc::c_char>(),
            buf.len(),
        )
    };
    if n < 0 {
        if std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOENT) {
            return Ok(IngestedItem::Remove);
        }
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "invalid_path",
            "failed to read symlink target",
        ));
    }
    let len = n as usize;
    if len > MAX_PATH_BYTES || len > limit {
        return Err(export_err(
            StatusCode::PAYLOAD_TOO_LARGE,
            "capture_limit_exceeded",
            "symlink target exceeds capture byte budget",
        ));
    }
    buf.truncate(len);
    Ok(IngestedItem::Add {
        mode: "120000",
        bytes: buf,
    })
}

#[cfg(unix)]
async fn ingest_candidates(
    git: &GitRunner<'_>,
    tmp_index: &Path,
    candidates: &BTreeSet<String>,
) -> ExportResult<(Vec<String>, Vec<(&'static str, String, String)>)> {
    let mut removals = Vec::new();
    let mut additions = Vec::new();
    let mut captured_bytes = 0_usize;
    for path in candidates {
        let segs = validate_candidate_path(path)?;
        let remaining = MAX_CAPTURE_TOTAL_BYTES.saturating_sub(captured_bytes);
        match read_candidate_same_fd(&git.handles.repo_root_fd, &segs, remaining)? {
            IngestedItem::Remove => removals.push(path.clone()),
            IngestedItem::Add { mode, bytes } => {
                captured_bytes = captured_bytes.saturating_add(bytes.len());
                let oid = hash_blob_raw(git, &bytes).await?;
                additions.push((mode, oid, path.clone()));
            }
            IngestedItem::InspectDir => {
                classify_directory_candidate(git, tmp_index, path, &mut removals).await?;
            }
        }
    }
    Ok((removals, additions))
}

#[cfg(unix)]
async fn classify_directory_candidate(
    git: &GitRunner<'_>,
    tmp_index: &Path,
    path: &str,
    removals: &mut Vec<String>,
) -> ExportResult<()> {
    let out = git
        .run(
            &["ls-files", "--stage", "-z", "--", path],
            Some(tmp_index),
            None,
            StreamCaps {
                max_stdout_bytes: 8192,
                max_nul_records: Some(4),
                overflow_code: "unsupported_entry_type",
            },
        )
        .await?;
    if !out.success {
        return Err(export_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "git_error",
            stderr_summary(&out.stderr, "failed to inspect staged mode for directory"),
        ));
    }
    let mut tracked_file = false;
    for rec in out.stdout.split(|&b| b == 0).filter(|s| !s.is_empty()) {
        let text = String::from_utf8_lossy(rec);
        let Some((meta, entry_path)) = text.split_once('\t') else {
            continue;
        };
        if entry_path != path {
            continue;
        }
        let mode = meta.split_whitespace().next().unwrap_or_default();
        if mode == "160000" {
            return Err(export_err(
                StatusCode::BAD_REQUEST,
                "unsupported_entry_type",
                "submodules (mode 160000) are not supported",
            ));
        }
        if matches!(mode, "100644" | "100755" | "120000") {
            tracked_file = true;
        }
    }
    if tracked_file {
        removals.push(path.to_owned());
        Ok(())
    } else {
        Err(export_err(
            StatusCode::BAD_REQUEST,
            "unsupported_entry_type",
            "directory entry is not a file-to-directory replacement",
        ))
    }
}

#[cfg(unix)]
async fn hash_blob_raw(git: &GitRunner<'_>, bytes: &[u8]) -> ExportResult<String> {
    let out = git
        .run(
            &["hash-object", "-w", "--stdin", "--no-filters"],
            None,
            Some(bytes),
            StreamCaps {
                max_stdout_bytes: 128,
                max_nul_records: None,
                overflow_code: "git_error",
            },
        )
        .await?;
    if !out.success {
        return Err(export_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "git_error",
            stderr_summary(&out.stderr, "git hash-object failed"),
        ));
    }
    let oid = String::from_utf8_lossy(&out.stdout);
    validate_oid(oid.trim(), "blob_oid")
}

#[cfg(unix)]
async fn apply_index_updates(
    git: &GitRunner<'_>,
    tmp_index: &Path,
    removals: &[String],
    additions: &[(&'static str, String, String)],
) -> ExportResult<()> {
    if !removals.is_empty() {
        let mut stdin = Vec::new();
        for path in removals {
            stdin.extend_from_slice(path.as_bytes());
            stdin.push(0);
        }
        let out = git
            .run(
                &["update-index", "-z", "--force-remove", "--stdin"],
                Some(tmp_index),
                Some(&stdin),
                StreamCaps {
                    max_stdout_bytes: 1024,
                    max_nul_records: None,
                    overflow_code: "git_error",
                },
            )
            .await?;
        if !out.success {
            return Err(export_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "git_error",
                stderr_summary(&out.stderr, "git update-index remove failed"),
            ));
        }
    }
    if !additions.is_empty() {
        let mut stdin = Vec::new();
        for (mode, oid, path) in additions {
            stdin.extend_from_slice(mode.as_bytes());
            stdin.push(b' ');
            stdin.extend_from_slice(oid.as_bytes());
            stdin.push(b'\t');
            stdin.extend_from_slice(path.as_bytes());
            stdin.push(0);
        }
        let out = git
            .run(
                &["update-index", "-z", "--index-info"],
                Some(tmp_index),
                Some(&stdin),
                StreamCaps {
                    max_stdout_bytes: 1024,
                    max_nul_records: None,
                    overflow_code: "git_error",
                },
            )
            .await?;
        if !out.success {
            return Err(export_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "git_error",
                stderr_summary(&out.stderr, "git update-index add failed"),
            ));
        }
    }
    Ok(())
}

#[cfg(unix)]
async fn write_snapshot_tree(git: &GitRunner<'_>, tmp_index: &Path) -> ExportResult<String> {
    let out = git
        .run(
            &["write-tree"],
            Some(tmp_index),
            None,
            StreamCaps {
                max_stdout_bytes: 128,
                max_nul_records: None,
                overflow_code: "git_error",
            },
        )
        .await?;
    if !out.success {
        return Err(export_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "git_error",
            stderr_summary(&out.stderr, "git write-tree failed"),
        ));
    }
    let tree = String::from_utf8_lossy(&out.stdout);
    validate_oid(tree.trim(), "snapshot_tree_sha")
}

struct DiffTreeItem {
    status: String,
    new_mode: String,
    new_oid: String,
    path: String,
}

#[cfg(unix)]
async fn collect_tree_delta(
    git: &GitRunner<'_>,
    base_tree_sha: &str,
    snapshot_tree_sha: &str,
    budget: &DeltaBudget,
) -> ExportResult<Vec<ExportChangeEntry>> {
    let max_nuls = budget.max_entries.saturating_mul(2);
    let out = git
        .run(
            &["diff-tree", "-r", "--no-renames", "-z", base_tree_sha, snapshot_tree_sha],
            None,
            None,
            StreamCaps {
                max_stdout_bytes: MAX_DIFF_LIST_BYTES,
                max_nul_records: Some(max_nuls),
                overflow_code: "payload_too_large",
            },
        )
        .await?;
    if !out.success {
        return Err(export_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "git_error",
            stderr_summary(&out.stderr, "git diff-tree failed"),
        ));
    }
    let items = parse_diff_tree_output(&out.stdout, budget.max_entries)?;
    let mut entries = Vec::with_capacity(items.len());
    let mut delta_bytes = 0_usize;
    for item in items {
        entries.push(materialize_diff_entry(git, item, budget, &mut delta_bytes).await?);
    }
    entries.sort_by(|a, b| entry_path(a).cmp(entry_path(b)));
    Ok(entries)
}

fn entry_path(entry: &ExportChangeEntry) -> &str {
    match entry {
        ExportChangeEntry::File { path, .. } | ExportChangeEntry::Delete { path } => path,
    }
}

fn parse_diff_tree_output(bytes: &[u8], max_entries: usize) -> ExportResult<Vec<DiffTreeItem>> {
    let mut parts = bytes.split(|&b| b == 0);
    let mut items = Vec::new();
    while let Some(header_raw) = parts.next() {
        if header_raw.is_empty() {
            continue;
        }
        let Some(path_raw) = parts.next() else {
            return Err(export_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "git_error",
                "malformed diff-tree output",
            ));
        };
        if items.len() >= max_entries {
            return Err(export_err(
                StatusCode::PAYLOAD_TOO_LARGE,
                "payload_too_large",
                "changeset exceeds max_entries limit",
            ));
        }
        let header = std::str::from_utf8(header_raw).map_err(|_| {
            export_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "git_error",
                "non-UTF-8 diff-tree header",
            )
        })?;
        let path = std::str::from_utf8(path_raw).map_err(|_| {
            export_err(
                StatusCode::BAD_REQUEST,
                "invalid_path",
                "diff contains non-UTF-8 path",
            )
        })?;
        let _ = validate_candidate_path(path)?;
        let fields: Vec<&str> = header
            .strip_prefix(':')
            .unwrap_or(header)
            .split_whitespace()
            .collect();
        if fields.len() < 5 {
            return Err(export_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "git_error",
                "unexpected diff-tree record format",
            ));
        }
        items.push(DiffTreeItem {
            new_mode: fields[1].to_owned(),
            new_oid: fields[3].to_owned(),
            status: fields[4].to_owned(),
            path: path.to_owned(),
        });
    }
    Ok(items)
}

#[cfg(unix)]
async fn materialize_diff_entry(
    git: &GitRunner<'_>,
    item: DiffTreeItem,
    budget: &DeltaBudget,
    delta_bytes: &mut usize,
) -> ExportResult<ExportChangeEntry> {
    if item.status == "D" {
        return Ok(ExportChangeEntry::Delete { path: item.path });
    }
    if !matches!(item.new_mode.as_str(), "100644" | "100755" | "120000") {
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "unsupported_entry_type",
            format!("unsupported git mode: {}", item.new_mode),
        ));
    }
    let oid = validate_oid(&item.new_oid, "blob_oid")?;
    let size = blob_size(git, &oid).await?;
    if size > budget.max_file_bytes {
        return Err(export_err(
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
            "blob exceeds max_file_bytes limit",
        ));
    }
    let next_total = delta_bytes
        .checked_add(size)
        .filter(|&sum| sum <= budget.max_total_bytes)
        .ok_or_else(|| {
            export_err(
                StatusCode::PAYLOAD_TOO_LARGE,
                "payload_too_large",
                "changeset exceeds max_total_bytes limit",
            )
        })?;
    let bytes = read_blob_exact(git, &oid, size).await?;
    *delta_bytes = next_total;
    let bytes_base64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
    Ok(ExportChangeEntry::File {
        path: item.path,
        mode: item.new_mode,
        bytes_base64,
        size_bytes: size,
    })
}

#[cfg(unix)]
async fn blob_size(git: &GitRunner<'_>, oid: &str) -> ExportResult<usize> {
    let out = git
        .run(
            &["cat-file", "-s", oid],
            None,
            None,
            StreamCaps {
                max_stdout_bytes: 64,
                max_nul_records: None,
                overflow_code: "git_error",
            },
        )
        .await?;
    if !out.success {
        return Err(export_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "git_error",
            stderr_summary(&out.stderr, "git cat-file -s failed"),
        ));
    }
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<usize>()
        .map_err(|_| {
            export_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "git_error",
                "invalid blob size from git cat-file -s",
            )
        })
}

#[cfg(unix)]
async fn read_blob_exact(git: &GitRunner<'_>, oid: &str, expected: usize) -> ExportResult<Vec<u8>> {
    let out = git
        .run(
            &["cat-file", "blob", oid],
            None,
            None,
            StreamCaps {
                max_stdout_bytes: expected,
                max_nul_records: None,
                overflow_code: "payload_too_large",
            },
        )
        .await?;
    if !out.success {
        return Err(export_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "git_error",
            stderr_summary(&out.stderr, "git cat-file blob failed"),
        ));
    }
    if out.stdout.len() != expected {
        return Err(export_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "git_error",
            "blob byte length did not match git cat-file -s",
        ));
    }
    Ok(out.stdout)
}

#[cfg(unix)]
async fn resolve_head_commit(git: &GitRunner<'_>) -> ExportResult<Option<String>> {
    let out = git
        .run(
            &["rev-parse", "--verify", "-q", "HEAD^{commit}"],
            None,
            None,
            StreamCaps {
                max_stdout_bytes: 128,
                max_nul_records: None,
                overflow_code: "git_error",
            },
        )
        .await?;
    if !out.success {
        return Ok(None);
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let trimmed = text.trim();
    if trimmed.len() == 40 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(Some(trimmed.to_ascii_lowercase()))
    } else {
        Ok(None)
    }
}

#[cfg(unix)]
async fn collect_commit_subjects(
    git: &GitRunner<'_>,
    base_commit_sha: Option<&str>,
    head_sha: Option<&str>,
) -> ExportResult<Vec<String>> {
    let (Some(base_c), Some(head_c)) = (base_commit_sha, head_sha) else {
        return Ok(Vec::new());
    };
    if base_c == head_c {
        return Ok(Vec::new());
    }
    let anc = git
        .run(
            &["merge-base", "--is-ancestor", base_c, head_c],
            None,
            None,
            StreamCaps {
                max_stdout_bytes: 64,
                max_nul_records: None,
                overflow_code: "git_error",
            },
        )
        .await?;
    if !anc.success {
        return Ok(Vec::new());
    }
    let range = format!("{base_c}..{head_c}");
    let out = git
        .run(
            &["log", "--reverse", "--format=%s", "-n", "64", &range],
            None,
            None,
            StreamCaps {
                max_stdout_bytes: MAX_TOTAL_SUBJECTS_BYTES * 4,
                max_nul_records: None,
                overflow_code: "subject_limit_exceeded",
            },
        )
        .await;
    let Ok(res) = out else {
        return Ok(Vec::new());
    };
    if !res.success {
        return Ok(Vec::new());
    }
    Ok(bound_subjects(&String::from_utf8_lossy(&res.stdout)))
}

fn bound_subjects(raw: &str) -> Vec<String> {
    let mut subjects = Vec::new();
    let mut total_bytes = 0_usize;
    for line in raw.lines() {
        if subjects.len() >= MAX_SUBJECTS {
            break;
        }
        let capped = truncate_utf8(line, MAX_SUBJECT_BYTES);
        if total_bytes.saturating_add(capped.len()) > MAX_TOTAL_SUBJECTS_BYTES {
            break;
        }
        total_bytes = total_bytes.saturating_add(capped.len());
        subjects.push(capped.to_owned());
    }
    subjects
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}
