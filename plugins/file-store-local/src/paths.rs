use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use nacho_kernel::KernelError;

const MAX_TOKEN_LEN: usize = 128;
const MAX_FILENAME_BYTES: usize = 200;
const COPY_CHUNK_BYTES: usize = 64 * 1024;
const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

pub(crate) fn validate_token(value: &str, field: &str) -> Result<(), KernelError> {
    let valid = !value.is_empty()
        && value.len() <= MAX_TOKEN_LEN
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-');
    if !valid {
        return Err(KernelError::plugin(
            "invalid_input",
            format!("invalid {field}"),
        ));
    }
    Ok(())
}

pub(crate) fn validate_single_component(value: &str, field: &str) -> Result<(), KernelError> {
    if value.is_empty()
        || value.contains(['/', '\\', '\0'])
        || value.chars().any(char::is_control)
        || value == "."
        || value == ".."
    {
        return Err(KernelError::plugin(
            "invalid_path",
            format!("invalid {field}"),
        ));
    }
    let mut components = Path::new(value).components();
    let is_single_normal = matches!(components.next(), Some(Component::Normal(_)))
        && components.next().is_none();
    if !is_single_normal {
        return Err(KernelError::plugin(
            "invalid_path",
            format!("invalid {field}"),
        ));
    }
    Ok(())
}

pub(crate) fn sanitize_name(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or_default();
    let mut clean: String = base.chars().filter(|ch| !ch.is_control()).collect();
    while clean.contains("..") {
        clean = clean.replace("..", "_");
    }
    let trimmed = clean.trim();
    if trimmed.is_empty() || trimmed == "." {
        return "file".to_owned();
    }
    truncate_utf8(trimmed, MAX_FILENAME_BYTES)
}

fn truncate_utf8(value: &str, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_owned()
}

pub(crate) fn generate_id() -> Result<String, KernelError> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes)
        .map_err(|err| KernelError::plugin("io_error", format!("random id failed: {err}")))?;
    let mut hex = String::with_capacity(32);
    for byte in bytes {
        hex.push(char::from(HEX_DIGITS[usize::from(byte >> 4)]));
        hex.push(char::from(HEX_DIGITS[usize::from(byte & 0x0f)]));
    }
    Ok(format!("att_{hex}"))
}

pub(crate) fn open_regular_nofollow(path: &Path) -> Result<File, KernelError> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let file = opts.open(path).map_err(map_io_open_error)?;
    let meta = file
        .metadata()
        .map_err(|err| KernelError::plugin("io_error", err.to_string()))?;
    if !meta.is_file() {
        return Err(KernelError::plugin("invalid_path", "not a regular file"));
    }
    Ok(file)
}

fn map_io_open_error(err: std::io::Error) -> KernelError {
    if err.kind() == ErrorKind::NotFound {
        return KernelError::plugin("not_found", "file not found");
    }
    #[cfg(unix)]
    if err.raw_os_error() == Some(libc::ELOOP) {
        return KernelError::plugin("invalid_path", "symlink is not allowed");
    }
    KernelError::plugin("io_error", err.to_string())
}

pub(crate) fn confine_existing_file(
    base_dir: &Path,
    candidate: &Path,
) -> Result<PathBuf, KernelError> {
    let canonical_base = fs::canonicalize(base_dir).map_err(map_io_open_error)?;
    let link_meta = fs::symlink_metadata(candidate).map_err(map_io_open_error)?;
    if link_meta.file_type().is_symlink() {
        return Err(KernelError::plugin("invalid_path", "symlink is not allowed"));
    }
    if !link_meta.is_file() {
        return Err(KernelError::plugin("invalid_path", "not a regular file"));
    }
    let canonical_candidate = fs::canonicalize(candidate).map_err(map_io_open_error)?;
    if !canonical_candidate.starts_with(&canonical_base) {
        return Err(KernelError::plugin(
            "invalid_path",
            "path escapes store root",
        ));
    }
    Ok(canonical_candidate)
}

pub(crate) fn confine_staged_name(
    staging_dir: &Path,
    staged_name: &str,
) -> Result<PathBuf, KernelError> {
    validate_single_component(staged_name, "staged_name")?;
    confine_existing_file(staging_dir, &staging_dir.join(staged_name))
}

pub(crate) fn confine_stored_path(
    root_dir: &Path,
    scope_id: &str,
    id: &str,
    name: &str,
) -> Result<PathBuf, KernelError> {
    validate_token(scope_id, "scope_id")?;
    validate_token(id, "id")?;
    validate_single_component(name, "name")?;
    let candidate = root_dir.join(scope_id).join(id).join(name);
    confine_existing_file(root_dir, &candidate)
}

pub(crate) fn prepare_target_dir(
    root_dir: &Path,
    scope_id: &str,
    id: &str,
) -> Result<PathBuf, KernelError> {
    validate_token(scope_id, "scope_id")?;
    validate_token(id, "id")?;
    fs::create_dir_all(root_dir)
        .map_err(|err| KernelError::plugin("io_error", err.to_string()))?;
    let canonical_root = fs::canonicalize(root_dir)
        .map_err(|err| KernelError::plugin("io_error", err.to_string()))?;
    let target = canonical_root.join(scope_id).join(id);
    fs::create_dir_all(&target)
        .map_err(|err| KernelError::plugin("io_error", err.to_string()))?;
    let canonical_target = fs::canonicalize(&target)
        .map_err(|err| KernelError::plugin("io_error", err.to_string()))?;
    if !canonical_target.starts_with(&canonical_root) {
        return Err(KernelError::plugin(
            "invalid_path",
            "target escapes store root",
        ));
    }
    Ok(canonical_target)
}

pub(crate) fn copy_bounded(
    reader: &mut File,
    dest_path: &Path,
    max_bytes: u64,
) -> Result<u64, KernelError> {
    let mut writer = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dest_path)
        .map_err(|err| KernelError::plugin("io_error", err.to_string()))?;
    let mut buf = vec![0_u8; COPY_CHUNK_BYTES];
    let mut total: u64 = 0;
    loop {
        let read_len = reader.read(&mut buf).map_err(|err| {
            let _ = fs::remove_file(dest_path);
            KernelError::plugin("io_error", err.to_string())
        })?;
        if read_len == 0 {
            break;
        }
        total = total.saturating_add(read_len as u64);
        if total > max_bytes {
            drop(writer);
            let _ = fs::remove_file(dest_path);
            return Err(KernelError::plugin(
                "payload_too_large",
                "file exceeds maximum size",
            ));
        }
        writer.write_all(&buf[..read_len]).map_err(|err| {
            let _ = fs::remove_file(dest_path);
            KernelError::plugin("io_error", err.to_string())
        })?;
    }
    writer
        .flush()
        .map_err(|err| KernelError::plugin("io_error", err.to_string()))?;
    Ok(total)
}

pub(crate) fn guess_mime_type(name: &str) -> &'static str {
    let ext = Path::new(name)
        .extension()
        .and_then(|value| value.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("svg") => "image/svg+xml",
        Some("pdf") => "application/pdf",
        Some("md" | "markdown") => "text/markdown",
        Some("txt" | "log") => "text/plain",
        Some("json") => "application/json",
        Some("html" | "htm") => "text/html",
        Some("css") => "text/css",
        Some("js" | "mjs") => "text/javascript",
        Some("csv") => "text/csv",
        Some("xml") => "application/xml",
        Some("zip") => "application/zip",
        Some("pptx") => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        Some("docx") => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        Some("xlsx") => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        _ => "application/octet-stream",
    }
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}
