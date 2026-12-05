use std::collections::BTreeMap;
use std::collections::hash_map::DefaultHasher;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use tokio::sync::{Notify, RwLock};

pub const MAX_SYNC_FILE_BYTES: u64 = 512 * 1024;
pub const SKIP_DIRS: [&str; 6] = ["target", ".git", "node_modules", ".wrangler", "dist", "build"];

#[derive(Clone)]
pub struct AppState {
    pub workspace_dir: PathBuf,
    pub cargo_home: PathBuf,
    pub persist_dir: PathBuf,
    pub started_at: Instant,
    pub inner: Arc<RwLock<SandboxMeta>>,
    pub workspace_lock: Arc<RwLock<()>>,
    active_runs: Arc<AtomicUsize>,
    runs_drained: Arc<Notify>,
}

pub struct ActiveRunGuard {
    active_runs: Arc<AtomicUsize>,
    runs_drained: Arc<Notify>,
}

impl Drop for ActiveRunGuard {
    fn drop(&mut self) {
        if self.active_runs.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.runs_drained.notify_waiters();
        }
    }
}

#[derive(Default)]
pub struct SandboxMeta {
    pub hydrated: bool,
    pub workspace_id: Option<String>,
    pub baseline_hashes: BTreeMap<String, u64>,
}

impl AppState {
    pub fn new(workspace_dir: PathBuf, cargo_home: PathBuf, persist_dir: PathBuf) -> Self {
        Self {
            workspace_dir,
            cargo_home,
            persist_dir,
            started_at: Instant::now(),
            inner: Arc::new(RwLock::new(SandboxMeta::default())),
            workspace_lock: Arc::new(RwLock::new(())),
            active_runs: Arc::new(AtomicUsize::new(0)),
            runs_drained: Arc::new(Notify::new()),
        }
    }

    pub fn begin_run(&self) -> ActiveRunGuard {
        self.active_runs.fetch_add(1, Ordering::AcqRel);
        ActiveRunGuard {
            active_runs: Arc::clone(&self.active_runs),
            runs_drained: Arc::clone(&self.runs_drained),
        }
    }

    pub fn active_runs(&self) -> usize {
        self.active_runs.load(Ordering::Acquire)
    }

    pub async fn wait_for_runs_drained(&self, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if self.active_runs.load(Ordering::Acquire) == 0 {
                return true;
            }
            let notified = self.runs_drained.notified();
            if self.active_runs.load(Ordering::Acquire) == 0 {
                return true;
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return false;
            }
            let _ = tokio::time::timeout(deadline - now, notified).await;
        }
    }

    pub async fn mark_hydrated(&self, workspace_id: Option<String>) {
        let hashes = scan_workspace_hashes(&self.workspace_dir);
        let mut guard = self.inner.write().await;
        guard.hydrated = true;
        if workspace_id.is_some() {
            guard.workspace_id = workspace_id;
        }
        guard.baseline_hashes = hashes;
    }

    pub async fn workspace_id(&self) -> Option<String> {
        self.inner.read().await.workspace_id.clone()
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
