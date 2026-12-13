use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::Serialize;

use crate::export::{ExportResult, export_err, validate_export_path, verify_export_identity};
use crate::hydrate_repo::required_header;
use crate::state::AppState;

#[derive(Serialize)]
pub struct ImportFileRes {
    path: String,
    size_bytes: usize,
    generation: String,
    workspace_id: String,
    created: bool,
}

fn destination(headers: &HeaderMap) -> ExportResult<String> {
    let invalid = || {
        export_err(
            StatusCode::BAD_REQUEST,
            "invalid_path",
            "expected .attachments/<id>/<name>",
        )
    };
    let encoded = required_header(headers, "x-nacho-file-path")?;
    let path = String::from_utf8(URL_SAFE_NO_PAD.decode(encoded).map_err(|_| invalid())?)
        .map_err(|_| invalid())?;
    let segments = validate_export_path(&path)?;
    if let [".attachments", id, name] = segments.as_slice()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        && name.len() <= 200
    {
        return Ok(path);
    }
    Err(invalid())
}

pub async fn import_file(
    State(state): State<AppState>,
    headers: HeaderMap,
    bytes: Bytes,
) -> ExportResult<Json<ImportFileRes>> {
    let expected_gen = required_header(&headers, "x-nacho-expected-generation")?;
    let expected_ws = required_header(&headers, "x-nacho-expected-workspace-id")?;
    let size_bytes = bytes.len();
    if required_header(&headers, "x-nacho-file-size")?.parse::<usize>() != Ok(size_bytes) {
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "invalid_input",
            "file size mismatch",
        ));
    }
    let path = destination(&headers)?;
    let writer = state.try_enter_writer().ok_or_else(|| {
        export_err(
            StatusCode::CONFLICT,
            "container_busy",
            "workspace is frozen for snapshot export",
        )
    })?;
    let lock = state.workspace_lock.clone().write_owned().await;
    let workspace_id = verify_export_identity(&state, &expected_gen, &expected_ws).await?;
    let target = path.clone();
    let created = tokio::task::spawn_blocking(move || {
        let _guards = (writer, lock);
        publish(&state.workspace_dir, &target, &bytes)
    })
    .await
    .map_err(|_| {
        export_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "import_failed",
            "import task failed",
        )
    })??;
    Ok(Json(ImportFileRes {
        path,
        size_bytes,
        generation: state.generation,
        workspace_id,
        created,
    }))
}

#[cfg(not(target_os = "linux"))]
fn publish(_: &std::path::Path, _: &str, _: &[u8]) -> ExportResult<bool> {
    Err(export_err(
        StatusCode::NOT_IMPLEMENTED,
        "unsupported_platform",
        "confined file import requires Linux",
    ))
}

#[cfg(target_os = "linux")]
fn publish(root: &std::path::Path, path: &str, bytes: &[u8]) -> ExportResult<bool> {
    use crate::export::{
        open_leaf_nonblock, open_root_dir, open_subdir_nofollow, path_to_cstring, read_bounded,
        verify_regular_file,
    };
    use std::fs::File;
    use std::io::{Error, ErrorKind, Write};
    use std::os::fd::{AsRawFd, FromRawFd};

    let failed = || {
        export_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "import_failed",
            "cannot publish attachment",
        )
    };
    let mut dir = open_root_dir(root)?;
    let mut segments = path.split('/');
    let leaf = segments.next_back().ok_or_else(failed)?;
    for segment in segments {
        let name = path_to_cstring(segment)?;
        let rc = unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), 0o700) };
        if rc != 0 && Error::last_os_error().kind() != ErrorKind::AlreadyExists {
            return Err(failed());
        }
        dir = open_subdir_nofollow(&dir, segment)?;
    }
    let flags = libc::O_TMPFILE | libc::O_WRONLY | libc::O_CLOEXEC;
    let fd = unsafe { libc::openat(dir.as_raw_fd(), c".".as_ptr(), flags, 0o600) };
    if fd < 0 {
        return Err(failed());
    }
    let mut file = unsafe { File::from_raw_fd(fd) };
    file.write_all(bytes).map_err(|_| failed())?;
    let source = path_to_cstring(&format!("/proc/self/fd/{fd}"))?;
    let name = path_to_cstring(leaf)?;
    let rc = unsafe {
        libc::linkat(
            libc::AT_FDCWD,
            source.as_ptr(),
            dir.as_raw_fd(),
            name.as_ptr(),
            libc::AT_SYMLINK_FOLLOW,
        )
    };
    if rc == 0 {
        return Ok(true);
    }
    if Error::last_os_error().kind() != ErrorKind::AlreadyExists {
        return Err(failed());
    }
    let existing = open_leaf_nonblock(&dir, leaf)?;
    if verify_regular_file(&existing)? == bytes.len() as u64
        && read_bounded(File::from(existing), bytes.len())? == bytes
    {
        return Ok(false);
    }
    Err(export_err(
        StatusCode::CONFLICT,
        "attachment_conflict",
        "destination already has different contents",
    ))
}
