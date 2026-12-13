use std::ffi::CString;
use std::io::Read;
use std::path::Path;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use base64::Engine as _;
use serde::{Deserialize, Serialize};

use crate::state::AppState;

const MAX_EXPORT_BYTES: usize = 16 * 1024 * 1024;
const MAX_PATH_BYTES: usize = 4096;
const READ_CHUNK_BYTES: usize = 8192;

#[derive(Debug, Deserialize)]
pub struct ExportFileReq {
    pub path: String,
    pub max_bytes: usize,
    #[serde(default)]
    pub expected_generation: String,
    #[serde(default)]
    pub expected_workspace_id: String,
}

#[derive(Debug, Serialize)]
pub struct ExportFileRes {
    pub bytes_base64: String,
    pub size_bytes: usize,
    pub generation: String,
    pub workspace_id: String,
}

#[derive(Debug, Serialize)]
pub struct ExportErrorRes {
    pub error: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
}

pub(crate) type ExportResult<T> = Result<T, (StatusCode, Json<ExportErrorRes>)>;

pub(crate) fn export_err(
    status: StatusCode,
    code: &str,
    message: impl Into<String>,
) -> (StatusCode, Json<ExportErrorRes>) {
    (
        status,
        Json(ExportErrorRes {
            error: code.to_owned(),
            message: message.into(),
            generation: None,
            workspace_id: None,
        }),
    )
}

pub(crate) fn identity_err(
    code: &str,
    message: impl Into<String>,
    generation: Option<String>,
    workspace_id: Option<String>,
) -> (StatusCode, Json<ExportErrorRes>) {
    (
        StatusCode::CONFLICT,
        Json(ExportErrorRes {
            error: code.to_owned(),
            message: message.into(),
            generation,
            workspace_id,
        }),
    )
}

pub(crate) fn validate_export_path(raw: &str) -> ExportResult<Vec<&str>> {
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
            "path must be a clean workspace-relative path",
        ));
    }
    let mut segments = Vec::new();
    for seg in raw.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(export_err(
                StatusCode::BAD_REQUEST,
                "invalid_path",
                "path must not contain empty, '.', or '..' segments",
            ));
        }
        segments.push(seg);
    }
    if segments.is_empty() {
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "invalid_path",
            "path must not be empty",
        ));
    }
    Ok(segments)
}

pub(crate) async fn verify_export_identity(
    state: &AppState,
    expected_generation: &str,
    expected_workspace_id: &str,
) -> ExportResult<String> {
    let actual_ws = state.workspace_id().await;
    if state.generation != expected_generation {
        return Err(identity_err(
            "sandbox_generation_changed",
            "Sandbox container generation does not match expected generation",
            Some(state.generation.clone()),
            actual_ws,
        ));
    }
    let Some(workspace_id) = actual_ws else {
        return Err(identity_err(
            "workspace_unbound",
            "Sandbox workspace is not bound",
            Some(state.generation.clone()),
            None,
        ));
    };
    if workspace_id != expected_workspace_id {
        return Err(identity_err(
            "workspace_mismatch",
            "Sandbox workspace identity does not match expected workspace_id",
            Some(state.generation.clone()),
            Some(workspace_id),
        ));
    }
    Ok(workspace_id)
}

pub async fn export_file(
    State(state): State<AppState>,
    Json(req): Json<ExportFileReq>,
) -> ExportResult<Json<ExportFileRes>> {
    let expected_gen = req.expected_generation.trim();
    if expected_gen.is_empty() {
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "invalid_input",
            "expected_generation is required",
        ));
    }
    let expected_ws = req.expected_workspace_id.trim();
    if expected_ws.is_empty() {
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "invalid_input",
            "expected_workspace_id is required",
        ));
    }
    let limit = req.max_bytes.min(MAX_EXPORT_BYTES);
    let segments = validate_export_path(&req.path)?;
    let _ws_guard = state.workspace_lock.read().await;
    let workspace_id = verify_export_identity(&state, expected_gen, expected_ws).await?;
    let root = state.workspace_dir.clone();
    let owned_segments: Vec<String> = segments.into_iter().map(str::to_owned).collect();
    let bytes =
        tokio::task::spawn_blocking(move || read_confined_file(&root, &owned_segments, limit))
            .await
            .map_err(|_| {
                export_err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "export_failed",
                    "export task failed",
                )
            })??;
    let size_bytes = bytes.len();
    let bytes_base64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
    Ok(Json(ExportFileRes {
        bytes_base64,
        size_bytes,
        generation: state.generation.clone(),
        workspace_id,
    }))
}

#[cfg(unix)]
fn read_confined_file(root: &Path, segments: &[String], limit: usize) -> ExportResult<Vec<u8>> {
    let mut dir_fd = open_root_dir(root)?;
    for seg in &segments[..segments.len().saturating_sub(1)] {
        dir_fd = open_subdir_nofollow(&dir_fd, seg)?;
    }
    let Some(leaf) = segments.last() else {
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "invalid_path",
            "missing file name",
        ));
    };
    let leaf_fd = open_leaf_nonblock(&dir_fd, leaf)?;
    let file_size = verify_regular_file(&leaf_fd)?;
    if file_size > limit as u64 {
        return Err(export_err(
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
            "file exceeds max_bytes limit",
        ));
    }
    let file = std::fs::File::from(leaf_fd);
    read_bounded(file, limit)
}

#[cfg(not(unix))]
fn read_confined_file(_root: &Path, _segments: &[String], _limit: usize) -> ExportResult<Vec<u8>> {
    Err(export_err(
        StatusCode::NOT_IMPLEMENTED,
        "unsupported_platform",
        "confined file export requires unix",
    ))
}

pub(crate) fn read_bounded(mut file: std::fs::File, limit: usize) -> ExportResult<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = [0_u8; READ_CHUNK_BYTES];
    loop {
        let n = file.read(&mut buf).map_err(|_| {
            export_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "read_failed",
                "failed to read file",
            )
        })?;
        if n == 0 {
            break;
        }
        if out.len().saturating_add(n) > limit {
            return Err(export_err(
                StatusCode::PAYLOAD_TOO_LARGE,
                "payload_too_large",
                "file exceeds max_bytes limit",
            ));
        }
        out.extend_from_slice(&buf[..n]);
    }
    Ok(out)
}

#[cfg(unix)]
pub(crate) fn path_to_cstring(raw: &str) -> ExportResult<CString> {
    CString::new(raw).map_err(|_| {
        export_err(
            StatusCode::BAD_REQUEST,
            "invalid_path",
            "path contains invalid NUL byte",
        )
    })
}

#[cfg(unix)]
fn map_open_errno(err: std::io::Error) -> (StatusCode, Json<ExportErrorRes>) {
    match err.raw_os_error() {
        Some(libc::ELOOP) => export_err(
            StatusCode::BAD_REQUEST,
            "invalid_path",
            "symlinks are not allowed",
        ),
        Some(libc::ENOTDIR) | Some(libc::EISDIR) => export_err(
            StatusCode::BAD_REQUEST,
            "invalid_path",
            "path component has invalid file type",
        ),
        Some(libc::ENOENT) => export_err(StatusCode::NOT_FOUND, "not_found", "file not found"),
        Some(libc::EACCES) | Some(libc::EPERM) => {
            export_err(StatusCode::FORBIDDEN, "permission_denied", "permission denied")
        }
        _ => export_err(
            StatusCode::BAD_REQUEST,
            "invalid_path",
            "unable to open file",
        ),
    }
}

#[cfg(unix)]
pub(crate) fn open_root_dir(root: &Path) -> ExportResult<std::os::fd::OwnedFd> {
    use std::os::fd::FromRawFd;
    use std::os::unix::ffi::OsStrExt;
    let cpath = CString::new(root.as_os_str().as_bytes()).map_err(|_| {
        export_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "workspace_error",
            "invalid workspace root",
        )
    })?;
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let fd = unsafe { libc::open(cpath.as_ptr(), flags) };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        return Err(match err.raw_os_error() {
            Some(libc::ELOOP) | Some(libc::ENOTDIR) => export_err(
                StatusCode::BAD_REQUEST,
                "invalid_path",
                "workspace root must be a real directory",
            ),
            _ => export_err(
                StatusCode::NOT_FOUND,
                "workspace_unavailable",
                "workspace root is unavailable",
            ),
        });
    }
    Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
}

#[cfg(unix)]
pub(crate) fn open_subdir_nofollow(
    dir_fd: &std::os::fd::OwnedFd,
    segment: &str,
) -> ExportResult<std::os::fd::OwnedFd> {
    use std::os::fd::{AsRawFd, FromRawFd};
    let cseg = path_to_cstring(segment)?;
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let fd = unsafe { libc::openat(dir_fd.as_raw_fd(), cseg.as_ptr(), flags) };
    if fd < 0 {
        return Err(map_open_errno(std::io::Error::last_os_error()));
    }
    Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
}

#[cfg(unix)]
pub(crate) fn open_leaf_nonblock(
    dir_fd: &std::os::fd::OwnedFd,
    segment: &str,
) -> ExportResult<std::os::fd::OwnedFd> {
    use std::os::fd::{AsRawFd, FromRawFd};
    let cseg = path_to_cstring(segment)?;
    let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    let fd = unsafe { libc::openat(dir_fd.as_raw_fd(), cseg.as_ptr(), flags) };
    if fd < 0 {
        return Err(map_open_errno(std::io::Error::last_os_error()));
    }
    Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
}

#[cfg(unix)]
pub(crate) fn verify_regular_file(fd: &std::os::fd::OwnedFd) -> ExportResult<u64> {
    use std::os::fd::AsRawFd;
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    let rc = unsafe { libc::fstat(fd.as_raw_fd(), stat.as_mut_ptr()) };
    if rc != 0 {
        return Err(export_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "stat_failed",
            "failed to inspect file",
        ));
    }
    let stat = unsafe { stat.assume_init() };
    if (stat.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "invalid_path",
            "only regular files can be exported",
        ));
    }
    Ok(stat.st_size.max(0) as u64)
}
