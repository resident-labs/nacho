use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::http::StatusCode;
use flate2::read::GzDecoder;
use tar::{Archive, Entry, EntryType};

use crate::export::{ExportResult, export_err};

pub const MAX_UNPACK_ENTRIES: usize = 50_000;
pub const MAX_UNPACK_BYTES: u64 = 256 * 1024 * 1024;
pub const MAX_DECODED_TAR_BYTES: u64 = 384 * 1024 * 1024;
const MAX_PATH_BYTES: usize = 4096;
const COPY_BUF_BYTES: usize = 32 * 1024;

#[derive(Clone, Copy)]
pub struct UnpackBudget {
    pub max_entries: usize,
    pub max_bytes: u64,
    pub max_decoded_tar_bytes: u64,
}

impl Default for UnpackBudget {
    fn default() -> Self {
        Self {
            max_entries: MAX_UNPACK_ENTRIES,
            max_bytes: MAX_UNPACK_BYTES,
            max_decoded_tar_bytes: MAX_DECODED_TAR_BYTES,
        }
    }
}

struct BudgetTracker {
    max_entries: usize,
    max_bytes: u64,
    entries: usize,
    bytes: u64,
}

impl BudgetTracker {
    fn new(budget: UnpackBudget) -> Self {
        Self {
            max_entries: budget.max_entries,
            max_bytes: budget.max_bytes,
            entries: 0,
            bytes: 0,
        }
    }

    fn record_entry(&mut self) -> ExportResult<()> {
        self.entries = self.entries.saturating_add(1);
        if self.entries > self.max_entries {
            return Err(export_err(
                StatusCode::PAYLOAD_TOO_LARGE,
                "unpack_limit_exceeded",
                "archive exceeds maximum entry count",
            ));
        }
        Ok(())
    }

    fn record_bytes(&mut self, count: u64) -> ExportResult<()> {
        self.bytes = self.bytes.saturating_add(count);
        if self.bytes > self.max_bytes {
            return Err(export_err(
                StatusCode::PAYLOAD_TOO_LARGE,
                "unpack_limit_exceeded",
                "archive exceeds maximum unpacked byte limit",
            ));
        }
        Ok(())
    }
}

struct StreamLimiter<R> {
    inner: R,
    remaining: u64,
    exceeded: Arc<AtomicBool>,
}

impl<R: Read> StreamLimiter<R> {
    fn new(inner: R, max_bytes: u64, exceeded: Arc<AtomicBool>) -> Self {
        Self {
            inner,
            remaining: max_bytes,
            exceeded,
        }
    }

    fn drain_to_eof(&mut self) -> ExportResult<()> {
        let mut buf = [0_u8; 8192];
        loop {
            let n = self.read(&mut buf).map_err(|err| {
                if self.exceeded.load(Ordering::Relaxed) {
                    decoded_tar_limit_err()
                } else {
                    export_err(
                        StatusCode::BAD_REQUEST,
                        "invalid_archive",
                        format!("corrupt gzip trailer or stream: {err}"),
                    )
                }
            })?;
            if n == 0 {
                return Ok(());
            }
        }
    }
}

impl<R: Read> Read for StreamLimiter<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.remaining == 0 {
            let mut probe = [0_u8; 1];
            let n = self.inner.read(&mut probe)?;
            if n > 0 {
                self.exceeded.store(true, Ordering::Relaxed);
                return Err(io::Error::other("decoded tar stream exceeded budget"));
            }
            return Ok(0);
        }
        let max_len = usize::try_from(self.remaining).unwrap_or(usize::MAX);
        let to_read = buf.len().min(max_len);
        let n = self.inner.read(&mut buf[..to_read])?;
        self.remaining = self.remaining.saturating_sub(n as u64);
        Ok(n)
    }
}

fn decoded_tar_limit_err() -> (StatusCode, axum::Json<crate::export::ExportErrorRes>) {
    export_err(
        StatusCode::PAYLOAD_TOO_LARGE,
        "unpack_limit_exceeded",
        "decoded tar stream exceeds maximum byte limit",
    )
}

struct UnpackState {
    root_prefix: Option<String>,
    created_dirs: BTreeSet<PathBuf>,
    created_leaves: BTreeSet<PathBuf>,
    tracker: BudgetTracker,
}

impl UnpackState {
    fn new(budget: UnpackBudget) -> Self {
        Self {
            root_prefix: None,
            created_dirs: BTreeSet::new(),
            created_leaves: BTreeSet::new(),
            tracker: BudgetTracker::new(budget),
        }
    }
}

pub fn unpack_targz_reader_with_budget<R: Read>(
    reader: R,
    stage_dir: &Path,
    budget: UnpackBudget,
) -> ExportResult<()> {
    let exceeded = Arc::new(AtomicBool::new(false));
    let gz = GzDecoder::new(reader);
    let limiter = StreamLimiter::new(gz, budget.max_decoded_tar_bytes, Arc::clone(&exceeded));
    let mut archive = Archive::new(limiter);
    let mut state = UnpackState::new(budget);
    let loop_res = extract_all_entries(&mut archive, stage_dir, &mut state, &exceeded);
    if exceeded.load(Ordering::Relaxed) {
        return Err(decoded_tar_limit_err());
    }
    loop_res?;
    let mut limiter = archive.into_inner();
    limiter.drain_to_eof()?;
    if state.root_prefix.is_none() {
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "invalid_archive",
            "archive contains no entries",
        ));
    }
    Ok(())
}

fn extract_all_entries<R: Read>(
    archive: &mut Archive<StreamLimiter<R>>,
    stage_dir: &Path,
    state: &mut UnpackState,
    exceeded: &AtomicBool,
) -> ExportResult<()> {
    let entries = archive.entries().map_err(|err| {
        if exceeded.load(Ordering::Relaxed) {
            decoded_tar_limit_err()
        } else {
            export_err(
                StatusCode::BAD_REQUEST,
                "invalid_archive",
                format!("failed to read tar archive: {err}"),
            )
        }
    })?;
    for entry_res in entries {
        let entry = entry_res.map_err(|err| {
            if exceeded.load(Ordering::Relaxed) {
                decoded_tar_limit_err()
            } else {
                export_err(
                    StatusCode::BAD_REQUEST,
                    "invalid_archive",
                    format!("invalid tar entry: {err}"),
                )
            }
        })?;
        process_entry(entry, stage_dir, state)?;
    }
    Ok(())
}

fn process_entry<R: Read>(
    mut entry: Entry<'_, R>,
    stage_dir: &Path,
    state: &mut UnpackState,
) -> ExportResult<()> {
    state.tracker.record_entry()?;
    if let Ok(Some(exts)) = entry.pax_extensions() {
        for ext in exts {
            ext.map_err(|err| {
                export_err(
                    StatusCode::BAD_REQUEST,
                    "invalid_archive",
                    format!("malformed PAX extension: {err}"),
                )
            })?;
            state.tracker.record_entry()?;
        }
    }
    let entry_type = entry.header().entry_type();
    if entry_type == EntryType::XGlobalHeader {
        return Ok(());
    }
    if !matches!(
        entry_type,
        EntryType::Regular | EntryType::Directory | EntryType::Symlink
    ) {
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "unsupported_entry_type",
            "archive contains unsupported entry type",
        ));
    }
    let raw_path = decode_utf8_path(&entry.path_bytes(), "entry path")?;
    let Some(rel_segs) = strip_top_level_prefix(&raw_path, entry_type, &mut state.root_prefix)?
    else {
        return Ok(());
    };
    let rel = rel_segs.iter().collect::<PathBuf>();
    ensure_parent_dirs(stage_dir, &rel_segs, state)?;
    match entry_type {
        EntryType::Directory => extract_dir(stage_dir, &rel, state),
        EntryType::Regular => extract_regular_file(&mut entry, stage_dir, &rel, state),
        EntryType::Symlink => extract_symlink(&entry, stage_dir, &rel_segs, &rel, state),
        _ => Err(export_err(
            StatusCode::BAD_REQUEST,
            "unsupported_entry_type",
            "archive contains unsupported entry type",
        )),
    }
}

fn decode_utf8_path(raw: &[u8], field: &str) -> ExportResult<String> {
    if raw.len() > MAX_PATH_BYTES {
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "invalid_archive",
            format!("{field} exceeds maximum length"),
        ));
    }
    let text = std::str::from_utf8(raw).map_err(|_| {
        export_err(
            StatusCode::BAD_REQUEST,
            "invalid_archive",
            format!("{field} is not valid UTF-8"),
        )
    })?;
    if text.is_empty() || text.chars().any(char::is_control) {
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "invalid_archive",
            format!("{field} is empty or contains control characters"),
        ));
    }
    Ok(text.to_owned())
}

fn strip_top_level_prefix(
    raw: &str,
    entry_type: EntryType,
    root_prefix: &mut Option<String>,
) -> ExportResult<Option<Vec<String>>> {
    if raw.starts_with('/') || raw.starts_with('\\') || raw.contains('\\') {
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "invalid_archive",
            "archive path must be relative without backslashes",
        ));
    }
    let mut segs = Vec::new();
    for seg in raw.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." || seg == ".git" {
            return Err(export_err(
                StatusCode::BAD_REQUEST,
                "invalid_archive",
                "archive path contains forbidden segment",
            ));
        }
        segs.push(seg.to_owned());
    }
    if segs.is_empty() {
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "invalid_archive",
            "archive contains empty path entry",
        ));
    }
    match root_prefix {
        Some(expected) if expected != &segs[0] => {
            return Err(export_err(
                StatusCode::BAD_REQUEST,
                "invalid_archive",
                "archive must have a single top-level directory",
            ));
        }
        None => *root_prefix = Some(segs[0].clone()),
        Some(_) => {}
    }
    if segs.len() == 1 {
        if entry_type != EntryType::Directory {
            return Err(export_err(
                StatusCode::BAD_REQUEST,
                "invalid_archive",
                "archive top-level entry must be a directory",
            ));
        }
        return Ok(None);
    }
    Ok(Some(segs.split_off(1)))
}

fn ensure_parent_dirs(
    stage_dir: &Path,
    rel_segs: &[String],
    state: &mut UnpackState,
) -> ExportResult<()> {
    let mut cur = PathBuf::new();
    for seg in &rel_segs[..rel_segs.len().saturating_sub(1)] {
        cur.push(seg);
        if state.created_leaves.contains(&cur) {
            return Err(export_err(
                StatusCode::BAD_REQUEST,
                "invalid_archive",
                "archive directory collides with existing file or symlink",
            ));
        }
        if state.created_dirs.insert(cur.clone()) {
            state.tracker.record_entry()?;
            let abs = stage_dir.join(&cur);
            fs::create_dir(&abs).map_err(|err| {
                export_err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "unpack_failed",
                    format!("failed to create directory: {err}"),
                )
            })?;
        }
    }
    Ok(())
}

fn extract_dir(stage_dir: &Path, rel: &Path, state: &mut UnpackState) -> ExportResult<()> {
    if state.created_leaves.contains(rel) {
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "invalid_archive",
            "archive directory collides with existing file or symlink",
        ));
    }
    if state.created_dirs.insert(rel.to_path_buf()) {
        fs::create_dir(stage_dir.join(rel)).map_err(|err| {
            export_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "unpack_failed",
                format!("failed to create directory: {err}"),
            )
        })?;
    }
    Ok(())
}

fn extract_regular_file<R: Read>(
    entry: &mut Entry<'_, R>,
    stage_dir: &Path,
    rel: &Path,
    state: &mut UnpackState,
) -> ExportResult<()> {
    if state.created_dirs.contains(rel) || state.created_leaves.contains(rel) {
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "invalid_archive",
            "archive file collides with existing path",
        ));
    }
    let declared_size = entry.size();
    if state.tracker.bytes.saturating_add(declared_size) > state.tracker.max_bytes {
        return Err(export_err(
            StatusCode::PAYLOAD_TOO_LARGE,
            "unpack_limit_exceeded",
            "archive exceeds maximum unpacked byte limit",
        ));
    }
    let abs = stage_dir.join(rel);
    let mut file = create_new_file_nofollow(&abs)?;
    let mut buf = [0_u8; COPY_BUF_BYTES];
    loop {
        let n = entry.read(&mut buf).map_err(|err| {
            export_err(
                StatusCode::BAD_REQUEST,
                "invalid_archive",
                format!("failed to read tar file data: {err}"),
            )
        })?;
        if n == 0 {
            break;
        }
        state.tracker.record_bytes(n as u64)?;
        file.write_all(&buf[..n]).map_err(|err| {
            export_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "unpack_failed",
                format!("failed to write unpacked file: {err}"),
            )
        })?;
    }
    apply_file_mode(&abs, entry.header().mode().unwrap_or(0o644))?;
    state.created_leaves.insert(rel.to_path_buf());
    Ok(())
}

fn create_new_file_nofollow(path: &Path) -> ExportResult<File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    opts.open(path).map_err(|err| {
        export_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "unpack_failed",
            format!("failed to create unpacked file: {err}"),
        )
    })
}

fn apply_file_mode(path: &Path, raw_mode: u32) -> ExportResult<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if raw_mode & 0o111 != 0 { 0o755 } else { 0o644 };
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(|err| {
            export_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "unpack_failed",
                format!("failed to set file permissions: {err}"),
            )
        })?;
    }
    #[cfg(not(unix))]
    let _ = (path, raw_mode);
    Ok(())
}

fn extract_symlink<R: Read>(
    entry: &Entry<'_, R>,
    stage_dir: &Path,
    rel_segs: &[String],
    rel: &Path,
    state: &mut UnpackState,
) -> ExportResult<()> {
    if state.created_dirs.contains(rel) || state.created_leaves.contains(rel) {
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "invalid_archive",
            "archive symlink collides with existing path",
        ));
    }
    let Some(raw_link) = entry.link_name_bytes() else {
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "invalid_archive",
            "symlink entry missing target",
        ));
    };
    let target = decode_utf8_path(&raw_link, "symlink target")?;
    validate_symlink_target(rel_segs, &target)?;
    #[cfg(unix)]
    std::os::unix::fs::symlink(&target, stage_dir.join(rel)).map_err(|err| {
        export_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "unpack_failed",
            format!("failed to create symlink: {err}"),
        )
    })?;
    #[cfg(not(unix))]
    let _ = (stage_dir, target);
    state.created_leaves.insert(rel.to_path_buf());
    Ok(())
}

fn validate_symlink_target(rel_segs: &[String], target: &str) -> ExportResult<()> {
    if target.starts_with('/') || target.starts_with('\\') || target.contains('\\') {
        return Err(export_err(
            StatusCode::BAD_REQUEST,
            "invalid_archive",
            "symlink target must be relative",
        ));
    }
    let mut stack: Vec<&str> = rel_segs[..rel_segs.len().saturating_sub(1)]
        .iter()
        .map(String::as_str)
        .collect();
    for seg in target.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".git" {
            return Err(export_err(
                StatusCode::BAD_REQUEST,
                "invalid_archive",
                "symlink target must not reference .git",
            ));
        }
        if seg == ".." {
            if stack.pop().is_none() {
                return Err(export_err(
                    StatusCode::BAD_REQUEST,
                    "invalid_archive",
                    "symlink target escapes archive root",
                ));
            }
        } else {
            stack.push(seg);
        }
    }
    Ok(())
}
