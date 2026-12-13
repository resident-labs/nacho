use std::collections::BTreeSet;
use std::collections::hash_map::RandomState;
use std::fs::OpenOptions;
use std::hash::BuildHasher;
use std::io::ErrorKind;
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

use crate::export::{ExportResult, export_err, validate_export_path, verify_export_identity};
use crate::state::AppState;

const MAX_CAPTURE_ENTRIES: usize = 2_048;
const MAX_CAPTURE_FILE_BYTES: usize = 10 * 1024 * 1024;
const MAX_CAPTURE_TOTAL_BYTES: usize = 64 * 1024 * 1024;
const MAX_DISCOVERY_BYTES: usize = 1024 * 1024;
const MAX_ENTRIES: usize = 200;
pub(crate) const MAX_FILE_BYTES: usize = 10 * 1024 * 1024;
const MAX_TOTAL_BYTES: usize = 16 * 1024 * 1024;
const MAX_DIFF_LIST_BYTES: usize = 1024 * 1024;
const MAX_WIRE_RESPONSE_BYTES: usize = 24 * 1024 * 1024;
const MAX_PATH_BYTES: usize = 4096;
const MAX_SUBJECTS: usize = 64;
const MAX_SUBJECT_BYTES: usize = 256;
const MAX_TOTAL_SUBJECTS_BYTES: usize = 16 * 1024;
const MAX_STDERR_BYTES: usize = 8 * 1024;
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
    pub branch: Option<String>,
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

pub(crate) struct StreamCaps {
    pub(crate) max_stdout_bytes: usize,
    pub(crate) max_nul_records: Option<usize>,
    pub(crate) overflow_code: &'static str,
}

pub(crate) struct GitRunOutput {
    pub(crate) success: bool,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
}

struct TempIndexFile {
    path: PathBuf,
}

impl TempIndexFile {
    fn create_private() -> ExportResult<Self> {
        let base = std::env::temp_dir();
        for _ in 0..16 {
            let path = unique_temp_index_path(&base);
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            match opts.open(&path) {
                Ok(_) => return Ok(Self { path }),
                Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
                Err(_) => break,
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

    fn lock_path(&self) -> PathBuf {
        let mut os = self.path.as_os_str().to_os_string();
        os.push(".lock");
        PathBuf::from(os)
    }
}

impl Drop for TempIndexFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_file(self.lock_path());
    }
}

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

fn resolve_repo_root(workspace_dir: &Path, subpath: Option<&str>) -> ExportResult<PathBuf> {
    let root = match subpath {
        Some(raw) if !raw.is_empty() => {
            let segs = validate_export_path(raw)?;
            if segs.first() == Some(&".attachments") {
                return Err(export_err(
                    StatusCode::BAD_REQUEST,
                    "invalid_path",
                    "reserved attachment directory",
                ));
            }
            segs.into_iter()
                .fold(workspace_dir.to_path_buf(), |acc, seg| acc.join(seg))
        }
        _ => workspace_dir.to_path_buf(),
    };
    let git_path = root.join(".git");
    if !git_path.exists() {
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "not_a_git_repo",
            "checkout must contain a .git repository",
        ));
    }
    if !git_path.is_dir() {
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "unsupported_checkout_layout",
            "linked worktrees and .git indirection files are not supported",
        ));
    }
    Ok(root)
}

fn validate_candidate_path(raw: &str) -> ExportResult<()> {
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
        || raw
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == ".." || seg == ".git")
    {
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "invalid_path",
            "path must be a valid literal UTF-8 repo-relative path",
        ));
    }
    Ok(())
}

pub async fn export_changes(
    State(state): State<AppState>,
    Json(req): Json<ExportChangesReq>,
) -> ExportResult<Response> {
    let (expected_gen, expected_ws) =
        validate_identity_inputs(&req.expected_generation, &req.expected_workspace_id)?;
    let base_tree_sha = validate_oid(&req.base_tree_sha, "base_tree_sha")?;
    let base_commit_sha = validate_optional_oid(req.base_commit_sha.as_deref(), "base_commit_sha")?;
    let budget = DeltaBudget {
        max_entries: req.max_entries.min(MAX_ENTRIES),
        max_file_bytes: req.max_file_bytes.min(MAX_FILE_BYTES),
        max_total_bytes: req.max_total_bytes.min(MAX_TOTAL_BYTES),
    };
    let _writer_guard = state.try_enter_writer().ok_or_else(|| {
        export_err(
            StatusCode::CONFLICT,
            "container_busy",
            "workspace is frozen for snapshot export",
        )
    })?;
    let _ws_guard = state.workspace_lock.read().await;
    let workspace_id = verify_export_identity(&state, expected_gen, expected_ws).await?;
    let repo_root = resolve_repo_root(&state.workspace_dir, req.repo_subpath.as_deref())?;
    let git = GitRunner {
        repo_root: &repo_root,
        deadline: Instant::now() + OVERALL_TIMEOUT,
        explicit_git_dir: false,
    };
    let res = run_export_changes(
        &git,
        (&base_tree_sha, base_commit_sha.as_deref()),
        repo_root == state.workspace_dir,
        &budget,
        (&state.generation, &workspace_id),
    )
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
    let pin_ref = resolve_published_ref(req.branch.as_deref())?;
    let _writer_guard = state.try_enter_writer().ok_or_else(|| {
        export_err(
            StatusCode::CONFLICT,
            "container_busy",
            "workspace is frozen for snapshot export",
        )
    })?;
    let _ws_guard = state.workspace_lock.read().await;
    let workspace_id = verify_export_identity(&state, expected_gen, expected_ws).await?;
    let repo_root = resolve_repo_root(&state.workspace_dir, req.repo_subpath.as_deref())?;
    let git = GitRunner {
        repo_root: &repo_root,
        deadline: Instant::now() + OVERALL_TIMEOUT,
        explicit_git_dir: false,
    };
    verify_tree_object(&git, &snapshot_tree_sha, "tree_not_found").await?;
    let out = git
        .run(
            &[
                "update-ref",
                "--no-deref",
                &pin_ref,
                &snapshot_tree_sha,
            ],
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
    Ok(Json(MarkPublishedRes {
        generation: state.generation.clone(),
        workspace_id,
        published_tree_sha: snapshot_tree_sha,
    }))
}

fn resolve_published_ref(branch: Option<&str>) -> ExportResult<String> {
    let Some(branch) = branch else {
        return Ok("refs/nacho/published".to_owned());
    };
    if branch.is_empty() || branch.chars().any(char::is_control) {
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "invalid_branch",
            "branch must be non-empty without control characters",
        ));
    }
    let hex = crate::archive::sha256_hex(branch.as_bytes());
    Ok(format!("refs/nacho/published-branches/{hex}"))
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

async fn run_export_changes(
    git: &GitRunner<'_>,
    (base_tree_sha, base_commit_sha): (&str, Option<&str>),
    workspace_root: bool,
    budget: &DeltaBudget,
    identity: (&str, &str),
) -> ExportResult<ExportChangesRes> {
    verify_tree_object(git, base_tree_sha, "base_tree_not_found").await?;
    let tmp_index = seed_temp_index(git).await?;
    check_unmerged_index(git, tmp_index.path()).await?;
    if workspace_root {
        let reset = git
            .run(
                &["reset", "-q", base_tree_sha, "--", ".attachments"],
                Some(tmp_index.path()),
                None,
                StreamCaps {
                    max_stdout_bytes: MAX_DISCOVERY_BYTES,
                    max_nul_records: None,
                    overflow_code: "git_error",
                },
            )
            .await?;
        if !reset.success {
            return Err(export_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "git_error",
                "failed to exclude attachments",
            ));
        }
    }
    let candidates = discover_candidates(git, tmp_index.path(), workspace_root).await?;
    let (removals, additions) = partition_candidates(git, tmp_index.path(), &candidates).await?;
    apply_index_updates(git, tmp_index.path(), &removals, &additions).await?;
    let snapshot_tree_sha = write_snapshot_tree(git, tmp_index.path()).await?;
    let entries = if snapshot_tree_sha == base_tree_sha {
        Vec::new()
    } else {
        collect_tree_delta(git, base_tree_sha, &snapshot_tree_sha, budget).await?
    };
    let head_sha = resolve_head_commit(git).await?;
    let commit_subjects =
        collect_commit_subjects(git, base_commit_sha, head_sha.as_deref()).await?;
    Ok(ExportChangesRes {
        generation: identity.0.to_owned(),
        workspace_id: identity.1.to_owned(),
        base_tree_sha: base_tree_sha.to_owned(),
        snapshot_tree_sha,
        head_sha,
        commit_subjects,
        entries,
    })
}

pub(crate) struct GitRunner<'a> {
    pub(crate) repo_root: &'a Path,
    pub(crate) deadline: Instant,
    pub(crate) explicit_git_dir: bool,
}

impl<'a> GitRunner<'a> {
    pub(crate) async fn run(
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
        let mut cmd = Command::new("git");
        cmd.current_dir(self.repo_root)
            .kill_on_drop(true)
            .arg("--no-optional-locks")
            .args([
                "-c", "core.fsmonitor=false",
                "-c", "core.hooksPath=/dev/null",
                "-c", "core.autocrlf=false",
                "-c", "core.safecrlf=false",
                "-c", "core.quotePath=false",
                "-c", "core.symlinks=true",
                "-c", "diff.external=",
            ])
            .args(args)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_LITERAL_PATHSPECS", "1")
            .stdin(if has_stdin {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(parent) = self.repo_root.parent() {
            cmd.env("GIT_CEILING_DIRECTORIES", parent);
        }
        if self.explicit_git_dir {
            cmd.env("GIT_DIR", self.repo_root.join(".git"));
            cmd.env("GIT_WORK_TREE", self.repo_root);
        }
        if let Some(idx) = index_path {
            cmd.env("GIT_INDEX_FILE", idx);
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

pub(crate) fn stderr_summary(stderr: &[u8], fallback: &str) -> String {
    let text = String::from_utf8_lossy(stderr);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        fallback.to_owned()
    } else {
        trimmed.chars().take(240).collect()
    }
}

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

async fn seed_temp_index(git: &GitRunner<'_>) -> ExportResult<TempIndexFile> {
    let tmp_index = TempIndexFile::create_private()?;
    let real_index = git.repo_root.join(".git").join("index");
    if real_index.is_file() {
        let src_mtime = std::fs::metadata(&real_index)
            .ok()
            .and_then(|meta| meta.modified().ok());
        std::fs::copy(&real_index, tmp_index.path()).map_err(|_| {
            export_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "temp_index_failed",
                "failed to copy .git/index into temporary index",
            )
        })?;
        if let Some(mtime) = src_mtime
            && let Ok(file) = OpenOptions::new().write(true).open(tmp_index.path())
        {
            let _ = file.set_modified(mtime);
        }
        return Ok(tmp_index);
    }
    let _ = std::fs::remove_file(tmp_index.path());
    seed_index_without_existing_file(git, tmp_index.path()).await?;
    Ok(tmp_index)
}

async fn seed_index_without_existing_file(git: &GitRunner<'_>, tmp_index: &Path) -> ExportResult<()> {
    let caps = StreamCaps {
        max_stdout_bytes: 1024,
        max_nul_records: None,
        overflow_code: "git_error",
    };
    if resolve_head_commit(git).await?.is_some() {
        let out = git
            .run(&["read-tree", "HEAD"], Some(tmp_index), None, caps)
            .await?;
        if !out.success {
            return Err(export_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "index_seed_failed",
                stderr_summary(&out.stderr, "failed to seed temporary index from HEAD"),
            ));
        }
        return Ok(());
    }
    let sym = git
        .run(
            &["symbolic-ref", "-q", "HEAD"],
            None,
            None,
            StreamCaps {
                max_stdout_bytes: 256,
                max_nul_records: None,
                overflow_code: "git_error",
            },
        )
        .await?;
    if !sym.success {
        return Err(export_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "index_seed_failed",
            "cannot seed temporary index without .git/index or valid HEAD",
        ));
    }
    let empty = git
        .run(&["read-tree", "--empty"], Some(tmp_index), None, caps)
        .await?;
    if !empty.success {
        return Err(export_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "index_seed_failed",
            stderr_summary(&empty.stderr, "failed to initialize empty temporary index"),
        ));
    }
    Ok(())
}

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

async fn discover_candidates(
    git: &GitRunner<'_>,
    tmp_index: &Path,
    workspace_root: bool,
) -> ExportResult<BTreeSet<String>> {
    let mut paths = BTreeSet::new();
    let mut diff = vec!["diff-files", "--name-only", "-z"];
    let mut others = vec!["ls-files", "--others", "--exclude-standard", "-z"];
    if workspace_root {
        for args in [&mut diff, &mut others] {
            args.insert(0, "--no-literal-pathspecs");
            args.extend(["--", ":(exclude).attachments"]);
        }
    }
    let diff_out = git
        .run(
            &diff,
            Some(tmp_index),
            None,
            StreamCaps {
                max_stdout_bytes: MAX_DISCOVERY_BYTES,
                max_nul_records: Some(MAX_CAPTURE_ENTRIES),
                overflow_code: "capture_limit_exceeded",
            },
        )
        .await?;
    if !diff_out.success || !diff_out.stderr.is_empty() {
        return Err(export_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "git_error",
            stderr_summary(&diff_out.stderr, "git diff-files failed"),
        ));
    }
    parse_nul_paths(&diff_out.stdout, &mut paths)?;
    let others_out = git
        .run(
            &others,
            Some(tmp_index),
            None,
            StreamCaps {
                max_stdout_bytes: MAX_DISCOVERY_BYTES,
                max_nul_records: Some(MAX_CAPTURE_ENTRIES),
                overflow_code: "capture_limit_exceeded",
            },
        )
        .await?;
    if !others_out.success || !others_out.stderr.is_empty() {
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
        validate_candidate_path(text)?;
        out.insert(text.to_owned());
    }
    Ok(())
}

fn is_missing_or_not_dir(err: &std::io::Error) -> bool {
    if err.kind() == ErrorKind::NotFound {
        return true;
    }
    #[cfg(unix)]
    if err.raw_os_error() == Some(libc::ENOTDIR) {
        return true;
    }
    false
}

async fn partition_candidates(
    git: &GitRunner<'_>,
    tmp_index: &Path,
    candidates: &BTreeSet<String>,
) -> ExportResult<(Vec<String>, Vec<String>)> {
    let mut removals = Vec::new();
    let mut additions = Vec::new();
    let mut captured_bytes = 0_usize;
    for path in candidates {
        let full = git.repo_root.join(path);
        match std::fs::symlink_metadata(&full) {
            Err(err) if is_missing_or_not_dir(&err) => removals.push(path.clone()),
            Err(err) => {
                return Err(export_err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "stat_failed",
                    format!("failed to inspect {path}: {err}"),
                ));
            }
            Ok(meta) if meta.is_dir() => {
                classify_directory_candidate(git, tmp_index, path, &mut removals).await?;
            }
            Ok(meta) if meta.is_file() || meta.file_type().is_symlink() => {
                let size = usize::try_from(meta.len()).unwrap_or(usize::MAX);
                if size > MAX_CAPTURE_FILE_BYTES
                    || captured_bytes
                        .checked_add(size)
                        .is_none_or(|sum| sum > MAX_CAPTURE_TOTAL_BYTES)
                {
                    return Err(export_err(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "capture_limit_exceeded",
                        "dirty/untracked bytes exceed capture budget",
                    ));
                }
                captured_bytes = captured_bytes.saturating_add(size);
                additions.push(path.clone());
            }
            Ok(_) => {
                return Err(export_err(
                    StatusCode::BAD_REQUEST,
                    "unsupported_entry_type",
                    "only regular files and symlinks can be exported",
                ));
            }
        }
    }
    Ok((removals, additions))
}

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

async fn apply_index_updates(
    git: &GitRunner<'_>,
    tmp_index: &Path,
    removals: &[String],
    additions: &[String],
) -> ExportResult<()> {
    if !removals.is_empty() {
        let stdin = join_nul_bytes(removals);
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
        let stdin = join_nul_bytes(additions);
        let out = git
            .run(
                &["update-index", "-z", "--add", "--stdin"],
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

fn join_nul_bytes(paths: &[String]) -> Vec<u8> {
    let mut out = Vec::new();
    for path in paths {
        out.extend_from_slice(path.as_bytes());
        out.push(0);
    }
    out
}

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

async fn collect_tree_delta(
    git: &GitRunner<'_>,
    base_tree_sha: &str,
    snapshot_tree_sha: &str,
    budget: &DeltaBudget,
) -> ExportResult<Vec<ExportChangeEntry>> {
    let max_nuls = budget.max_entries.saturating_mul(2);
    let out = git
        .run(
            &[
                "diff-tree",
                "-r",
                "--no-renames",
                "-z",
                base_tree_sha,
                snapshot_tree_sha,
            ],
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
        validate_candidate_path(path)?;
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
