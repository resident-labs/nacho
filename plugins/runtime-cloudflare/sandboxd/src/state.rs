use std::collections::BTreeMap;
use std::collections::hash_map::{DefaultHasher, RandomState};
use std::fs;
use std::hash::{BuildHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use tokio::sync::RwLock;

pub const MAX_SYNC_FILE_BYTES: u64 = 512 * 1024;
pub const SKIP_DIRS: [&str; 6] = ["target", ".git", "node_modules", ".wrangler", "dist", "build"];
static BOOT_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone)]
pub struct AppState {
    pub workspace_dir: PathBuf,
    pub cargo_home: PathBuf,
    pub persist_dir: PathBuf,
    pub generation: String,
    pub started_at: Instant,
    pub inner: Arc<RwLock<SandboxMeta>>,
}

#[derive(Default)]
pub struct SandboxMeta {
    pub hydrated: bool,
    pub baseline_hashes: BTreeMap<String, u64>,
}

fn new_boot_generation() -> String {
    let seq = BOOT_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let hi = RandomState::new().hash_one((nanos, pid, seq));
    let lo = RandomState::new().hash_one((seq, pid, nanos));
    format!("boot-{hi:016x}{lo:016x}")
}

impl AppState {
    pub fn new(workspace_dir: PathBuf, cargo_home: PathBuf, persist_dir: PathBuf) -> Self {
        Self {
            workspace_dir,
            cargo_home,
            persist_dir,
            generation: new_boot_generation(),
            started_at: Instant::now(),
            inner: Arc::new(RwLock::new(SandboxMeta::default())),
        }
    }

    pub async fn mark_hydrated(&self) {
        let hashes = scan_workspace_hashes(&self.workspace_dir);
        let mut guard = self.inner.write().await;
        guard.hydrated = true;
        guard.baseline_hashes = hashes;
    }

    pub async fn refresh_baseline(&self) {
        let hashes = scan_workspace_hashes(&self.workspace_dir);
        let mut guard = self.inner.write().await;
        guard.baseline_hashes = hashes;
    }

    pub async fn is_hydrated(&self) -> bool {
        self.inner.read().await.hydrated
    }

    pub async fn baseline_hashes(&self) -> BTreeMap<String, u64> {
        self.inner.read().await.baseline_hashes.clone()
    }
}

pub fn safe_rel_path(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim().trim_start_matches("./");
    if trimmed.is_empty() || trimmed.starts_with('/') || trimmed.starts_with('\\') {
        return None;
    }
    let mut out = PathBuf::new();
    for seg in trimmed.split(['/', '\\']) {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return None;
        }
        out.push(seg);
    }
    if out.as_os_str().is_empty() {
        None
    } else {
        Some(out)
    }
}

pub fn resolve_workspace_cwd(base: &Path, raw: &str) -> Result<PathBuf, String> {
    let canon_base = fs::canonicalize(base)
        .map_err(|err| format!("failed to canonicalize workspace root: {err}"))?;
    let rel = normalize_workspace_rel(base, raw)?;
    let candidate = if rel.as_os_str().is_empty() {
        canon_base.clone()
    } else {
        canon_base.join(rel)
    };
    let canon_cand = fs::canonicalize(&candidate)
        .map_err(|_| format!("working directory does not exist or is not a directory: {raw}"))?;
    if !canon_cand.is_dir() {
        return Err(format!(
            "working directory does not exist or is not a directory: {raw}"
        ));
    }
    if !canon_cand.starts_with(&canon_base) {
        return Err(format!("working directory escapes workspace: {raw}"));
    }
    Ok(canon_cand)
}

fn normalize_workspace_rel(base: &Path, raw: &str) -> Result<PathBuf, String> {
    if raw.trim().is_empty() {
        return Ok(PathBuf::new());
    }
    if raw.contains('\\') {
        return Err(format!("invalid working directory: {raw}"));
    }
    let rel_raw = if raw.starts_with('/') {
        strip_workspace_prefix(base, raw)?
    } else {
        raw
    };
    let mut out = PathBuf::new();
    for seg in rel_raw.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(format!("working directory escapes workspace: {raw}"));
        }
        out.push(seg);
    }
    Ok(out)
}

fn strip_workspace_prefix<'a>(base: &Path, raw: &'a str) -> Result<&'a str, String> {
    let base_str = base.to_string_lossy();
    let base_norm = base_str.trim_end_matches('/');
    if raw.trim_end_matches('/') == base_norm {
        return Ok("");
    }
    let prefix = format!("{base_norm}/");
    raw.strip_prefix(&prefix)
        .ok_or_else(|| format!("working directory escapes workspace: {raw}"))
}

pub fn should_skip_rel(rel: &str) -> bool {
    rel.split('/').any(|seg| SKIP_DIRS.contains(&seg))
}

pub fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

pub fn scan_workspace_hashes(root: &Path) -> BTreeMap<String, u64> {
    let mut out = BTreeMap::new();
    collect_hashes(root, root, &mut out);
    out
}

fn collect_hashes(root: &Path, dir: &Path, out: &mut BTreeMap<String, u64>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(rel) = path.strip_prefix(root) else {
            continue;
        };
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if should_skip_rel(&rel_str) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_dir() {
            collect_hashes(root, &path, out);
        } else if meta.is_file()
            && meta.len() <= MAX_SYNC_FILE_BYTES
            && let Ok(bytes) = fs::read(&path)
        {
            out.insert(rel_str, hash_bytes(&bytes));
        }
    }
}
