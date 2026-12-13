use std::collections::BTreeMap;
use std::collections::hash_map::{DefaultHasher, RandomState};
use std::fs;
use std::hash::{BuildHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::sync::RwLock;

pub const MAX_SYNC_FILE_BYTES: u64 = 512 * 1024;
pub const MAX_WORKSPACE_ARCHIVE_BYTES: usize = 256 * 1024 * 1024;
pub const DEFAULT_FREEZE_LEASE: Duration = Duration::from_secs(60);
pub const SKIP_DIRS: [&str; 6] = ["target", ".git", "node_modules", ".wrangler", "dist", "build"];
static BOOT_SEQ: AtomicU64 = AtomicU64::new(1);
static WORKSPACE_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone)]
pub struct AppState {
    pub workspace_dir: PathBuf,
    pub cargo_home: PathBuf,
    pub persist_dir: PathBuf,
    pub proc_dir: PathBuf,
    pub freeze_lease: Duration,
    pub generation: String,
    pub started_at: Instant,
    pub max_workspace_archive_bytes: usize,
    pub inner: Arc<RwLock<SandboxMeta>>,
    pub workspace_lock: Arc<RwLock<()>>,
    pub quiescence: Arc<Mutex<QuiescenceState>>,
}

#[derive(Default)]
pub struct SandboxMeta {
    pub hydrated: bool,
    pub workspace_id: Option<String>,
    pub baseline_hashes: BTreeMap<String, u64>,
}

#[derive(Default)]
pub struct QuiescenceState {
    pub active_writers: usize,
    pub freeze_until: Option<Instant>,
}

impl QuiescenceState {
    fn is_frozen(&self, now: Instant) -> bool {
        self.freeze_until.is_some_and(|deadline| now < deadline)
    }
}

pub struct WriterGuard {
    quiescence: Arc<Mutex<QuiescenceState>>,
}

impl Drop for WriterGuard {
    fn drop(&mut self) {
        let mut guard = self
            .quiescence
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.active_writers = guard.active_writers.saturating_sub(1);
    }
}

pub struct WorkspaceFreezeGuard {
    quiescence: Arc<Mutex<QuiescenceState>>,
    committed: bool,
}

impl WorkspaceFreezeGuard {
    pub fn commit_freeze(mut self) {
        self.committed = true;
    }
}

impl Drop for WorkspaceFreezeGuard {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        let mut guard = self
            .quiescence
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.freeze_until = None;
    }
}

fn new_unique_id(prefix: &str, counter: &AtomicU64) -> String {
    let seq = counter.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let hi = RandomState::new().hash_one((nanos, pid, seq));
    let lo = RandomState::new().hash_one((seq, pid, nanos));
    format!("{prefix}-{hi:016x}{lo:016x}")
}

#[cfg(target_os = "linux")]
fn proc_has_other_process(proc_root: &Path) -> Result<bool, &'static str> {
    let self_pid = i32::try_from(std::process::id()).unwrap_or(0);
    let entries = fs::read_dir(proc_root).map_err(|_| "proc_unreadable")?;
    let mut saw_self = false;
    for entry_res in entries {
        let entry = entry_res.map_err(|_| "proc_entry_unreadable")?;
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<i32>().ok())
        else {
            continue;
        };
        if pid == self_pid {
            saw_self = true;
            continue;
        }
        if pid == 1 {
            continue;
        }
        return Ok(true);
    }
    if !saw_self {
        return Err("proc_missing_self");
    }
    Ok(false)
}

#[cfg(not(target_os = "linux"))]
fn proc_has_other_process(_proc_root: &Path) -> Result<bool, &'static str> {
    Err("proc_unsupported")
}

impl AppState {
    pub fn new(workspace_dir: PathBuf, cargo_home: PathBuf, persist_dir: PathBuf) -> Self {
        Self {
            workspace_dir,
            cargo_home,
            persist_dir,
            proc_dir: PathBuf::from("/proc"),
            freeze_lease: DEFAULT_FREEZE_LEASE,
            generation: new_unique_id("boot", &BOOT_SEQ),
            started_at: Instant::now(),
            max_workspace_archive_bytes: MAX_WORKSPACE_ARCHIVE_BYTES,
            inner: Arc::new(RwLock::new(SandboxMeta::default())),
            workspace_lock: Arc::new(RwLock::new(())),
            quiescence: Arc::new(Mutex::new(QuiescenceState::default())),
        }
    }

    pub async fn invalidate_workspace_id(&self) {
        let mut guard = self.inner.write().await;
        guard.hydrated = false;
        guard.workspace_id = None;
        guard.baseline_hashes.clear();
    }

    #[cfg(test)]
    pub fn with_max_workspace_archive_bytes(mut self, max_bytes: usize) -> Self {
        self.max_workspace_archive_bytes = max_bytes;
        self
    }

    #[cfg(test)]
    pub fn with_proc_dir(mut self, proc_dir: PathBuf) -> Self {
        self.proc_dir = proc_dir;
        self
    }

    #[cfg(test)]
    pub fn with_freeze_lease(mut self, lease: Duration) -> Self {
        self.freeze_lease = lease;
        self
    }

    pub fn try_enter_writer(&self) -> Option<WriterGuard> {
        let mut guard = self
            .quiescence
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let now = Instant::now();
        if guard.is_frozen(now) {
            return None;
        }
        guard.freeze_until = None;
        guard.active_writers += 1;
        Some(WriterGuard {
            quiescence: Arc::clone(&self.quiescence),
        })
    }

    pub fn try_freeze_workspace_export(&self) -> Result<WorkspaceFreezeGuard, &'static str> {
        let mut guard = self
            .quiescence
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let now = Instant::now();
        if guard.is_frozen(now) || guard.active_writers > 0 {
            return Err("container_busy");
        }
        guard.freeze_until = None;
        if proc_has_other_process(&self.proc_dir)? {
            return Err("container_busy");
        }
        guard.freeze_until = Some(now + self.freeze_lease);
        Ok(WorkspaceFreezeGuard {
            quiescence: Arc::clone(&self.quiescence),
            committed: false,
        })
    }

    pub fn abort_workspace_export(&self) {
        let mut guard = self
            .quiescence
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.freeze_until = None;
    }

    pub async fn mark_hydrated(&self) -> String {
        let hashes = scan_workspace_hashes(&self.workspace_dir);
        let id = new_unique_id("ws", &WORKSPACE_SEQ);
        let mut guard = self.inner.write().await;
        guard.hydrated = true;
        guard.workspace_id = Some(id.clone());
        guard.baseline_hashes = hashes;
        id
    }

    pub async fn mark_restored(&self) -> String {
        let id = new_unique_id("ws", &WORKSPACE_SEQ);
        let mut guard = self.inner.write().await;
        guard.hydrated = true;
        guard.workspace_id = Some(id.clone());
        guard.baseline_hashes.clear();
        id
    }

    pub async fn initialized_workspace_id(&self) -> Option<String> {
        let guard = self.inner.read().await;
        if guard.hydrated {
            guard.workspace_id.clone()
        } else {
            None
        }
    }

    pub async fn workspace_id(&self) -> Option<String> {
        self.inner.read().await.workspace_id.clone()
    }

    pub async fn restore_meta(&self, hydrated: bool, baseline_hashes: BTreeMap<String, u64>) {
        let mut guard = self.inner.write().await;
        if hydrated {
            guard.hydrated = true;
            if guard.workspace_id.is_none() {
                guard.workspace_id = Some(new_unique_id("ws", &WORKSPACE_SEQ));
            }
        } else {
            guard.hydrated = false;
            guard.workspace_id = None;
        }
        guard.baseline_hashes = baseline_hashes;
    }

    pub async fn snapshot_meta(&self) -> (bool, BTreeMap<String, u64>) {
        let guard = self.inner.read().await;
        (guard.hydrated, guard.baseline_hashes.clone())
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
    Path::new(rel).starts_with(".attachments") || rel.split('/').any(|seg| SKIP_DIRS.contains(&seg))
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
