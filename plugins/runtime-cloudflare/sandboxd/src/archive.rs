use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const ARCHIVE_META_VERSION: u32 = 1;
const COPY_BUF_BYTES: usize = 64 * 1024;
const ZSTD_LEVEL: i32 = 3;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceMeta {
    pub version: u32,
    pub hydrated: bool,
    pub baseline_hashes: BTreeMap<String, u64>,
}

#[derive(Debug, Default)]
pub struct WorkspaceScan {
    pub has_entries: bool,
    pub excludes: Vec<String>,
}

#[derive(Debug)]
pub struct StagedArchive {
    pub bytes: u64,
    pub sha256_hex: String,
}

#[derive(Debug)]
pub enum StageError {
    TooLarge,
    Failed(String),
}

pub struct StageRequest {
    pub dir: PathBuf,
    pub excludes: Vec<String>,
    pub max_bytes: usize,
    pub archive_path: PathBuf,
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

pub fn parse_workspace_meta(bytes: &[u8]) -> Result<WorkspaceMeta, String> {
    let meta: WorkspaceMeta =
        serde_json::from_slice(bytes).map_err(|e| format!("malformed workspace metadata: {e}"))?;
    if meta.version != ARCHIVE_META_VERSION {
        return Err(format!("unsupported workspace metadata version: {}", meta.version));
    }
    Ok(meta)
}

struct BoundedHashWriter {
    file: fs::File,
    hasher: Sha256,
    written: usize,
    max_bytes: usize,
    exceeded: bool,
}

impl BoundedHashWriter {
    fn new(file: fs::File, max_bytes: usize) -> Self {
        Self {
            file,
            hasher: Sha256::new(),
            written: 0,
            max_bytes,
            exceeded: false,
        }
    }

    fn finish(self) -> (u64, String) {
        let digest = self.hasher.finalize();
        let mut hex = String::with_capacity(64);
        for byte in digest {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{byte:02x}");
        }
        (self.written as u64, hex)
    }
}

impl Write for BoundedHashWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let next = self.written.saturating_add(buf.len());
        if next > self.max_bytes {
            self.exceeded = true;
            return Err(io::Error::other("archive_too_large"));
        }
        self.file.write_all(buf)?;
        self.hasher.update(buf);
        self.written = next;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

pub fn scan_workspace_for_export(root: &Path) -> Result<WorkspaceScan, String> {
    let mut scan = WorkspaceScan::default();
    walk_workspace_dir(root, "", &mut scan)?;
    Ok(scan)
}

fn walk_workspace_dir(dir: &Path, rel_prefix: &str, scan: &mut WorkspaceScan) -> Result<(), String> {
    let entries = fs::read_dir(dir).map_err(|e| format!("workspace read_dir failed: {e}"))?;
    let has_cargo_toml = dir.join("Cargo.toml").is_file();
    for entry_res in entries {
        let entry = entry_res.map_err(|e| format!("workspace entry failed: {e}"))?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| format!("workspace metadata failed for {name_str}: {e}"))?;
        let rel = if rel_prefix.is_empty() {
            format!("./{name_str}")
        } else {
            format!("{rel_prefix}/{name_str}")
        };
        if meta.is_dir() && is_excluded_cache_dir(rel_prefix, &name_str, has_cargo_toml) {
            scan.excludes.push(rel);
            continue;
        }
        scan.has_entries = true;
        if meta.is_dir() && name_str != ".git" {
            walk_workspace_dir(&path, &rel, scan)?;
        }
    }
    Ok(())
}

fn is_excluded_cache_dir(rel_prefix: &str, name: &str, parent_has_cargo: bool) -> bool {
    if name == "node_modules" {
        return true;
    }
    if name == "target" && (rel_prefix.is_empty() || parent_has_cargo) {
        return true;
    }
    false
}

pub fn dir_has_entries_strict(dir: &Path) -> Result<bool, String> {
    if !dir.exists() {
        return Ok(false);
    }
    let mut entries = fs::read_dir(dir).map_err(|e| format!("read_dir failed: {e}"))?;
    match entries.next() {
        Some(Ok(_)) => Ok(true),
        Some(Err(err)) => Err(format!("read_dir entry failed: {err}")),
        None => Ok(false),
    }
}

fn build_tar_export_cmd(dir: &Path, excludes: &[String]) -> Command {
    let mut cmd = Command::new("tar");
    cmd.arg("-cf").arg("-").arg("--no-wildcards").arg("--anchored");
    for ex in excludes {
        cmd.arg(format!("--exclude={ex}"));
    }
    cmd.arg("-C")
        .arg(dir)
        .arg(".")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    cmd
}

pub fn stage_archive(req: StageRequest) -> Result<StagedArchive, StageError> {
    let result = stage_archive_inner(&req);
    if result.is_err() {
        let _ = fs::remove_file(&req.archive_path);
    }
    result
}

fn stage_archive_inner(req: &StageRequest) -> Result<StagedArchive, StageError> {
    let file = fs::File::create(&req.archive_path)
        .map_err(|e| StageError::Failed(format!("create staging file failed: {e}")))?;
    let mut child = build_tar_export_cmd(&req.dir, &req.excludes)
        .spawn()
        .map_err(|e| StageError::Failed(format!("failed to start tar: {e}")))?;
    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(StageError::Failed("missing tar stdout".to_owned()));
    };
    let writer = BoundedHashWriter::new(file, req.max_bytes);
    let mut encoder = zstd::stream::write::Encoder::new(writer, ZSTD_LEVEL)
        .map_err(|e| StageError::Failed(format!("zstd init failed: {e}")))?;
    if let Err(err) = copy_to_encoder(&mut stdout, &mut encoder) {
        let _ = child.kill();
        let _ = child.wait();
        if encoder.get_ref().exceeded {
            return Err(StageError::TooLarge);
        }
        return Err(StageError::Failed(format!("archive stream failed: {err}")));
    }
    let finished = match encoder.finish() {
        Ok(w) => w,
        Err(err) => {
            let _ = child.kill();
            let _ = child.wait();
            if err.to_string().contains("archive_too_large") {
                return Err(StageError::TooLarge);
            }
            return Err(StageError::Failed(format!("zstd finish failed: {err}")));
        }
    };
    let status = child
        .wait()
        .map_err(|e| StageError::Failed(format!("tar wait failed: {e}")))?;
    if !status.success() {
        return Err(StageError::Failed("tar export exited non-zero".to_owned()));
    }
    let (bytes, sha256_hex) = finished.finish();
    Ok(StagedArchive { bytes, sha256_hex })
}

fn copy_to_encoder(
    stdout: &mut impl Read,
    encoder: &mut zstd::stream::write::Encoder<'_, BoundedHashWriter>,
) -> io::Result<()> {
    let mut buf = vec![0_u8; COPY_BUF_BYTES];
    loop {
        let n = stdout.read(&mut buf)?;
        if n == 0 {
            return Ok(());
        }
        encoder.write_all(&buf[..n])?;
    }
}

pub fn extract_zstd_tar_from_channel(
    dir: &Path,
    mut rx: tokio::sync::mpsc::Receiver<bytes::Bytes>,
) -> Result<(), String> {
    let mut child = Command::new("tar")
        .arg("--no-same-owner")
        .arg("-xf")
        .arg("-")
        .arg("-C")
        .arg(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("failed to start tar: {e}"))?;
    let Some(stdin) = child.stdin.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err("missing tar stdin".to_owned());
    };
    let mut decoder = zstd::stream::write::Decoder::new(stdin)
        .map_err(|e| format!("zstd decoder init failed: {e}"))?;
    while let Some(chunk) = rx.blocking_recv() {
        if let Err(err) = decoder.write_all(&chunk) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("zstd decode failed: {err}"));
        }
    }
    if let Err(err) = decoder.flush() {
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!("zstd flush failed: {err}"));
    }
    let stdin = decoder.into_inner();
    drop(stdin);
    let status = child.wait().map_err(|e| format!("tar wait failed: {e}"))?;
    if !status.success() {
        return Err("archive extract failed".to_owned());
    }
    Ok(())
}
