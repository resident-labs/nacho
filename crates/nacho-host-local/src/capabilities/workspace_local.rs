use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use nacho_contracts::projects::{
    GitChangedFile, GitDiffReq, GitDiffRes, GitStatusReq, GitStatusRes, GitWorktreeAddReq,
    GitWorktreeAddRes, GitWorktreeRemoveReq, LocalFileEntry, LocalFsEditReq, LocalFsListReq,
    LocalFsListRes, LocalFsReadReq, LocalFsReadRes, LocalFsSearchReq, LocalFsSearchRes,
    LocalFsWriteReq, SearchHit, ShellCancelReq, ShellRunReq, ShellRunRes,
};
use nacho_contracts::tools::CancelTurnReq;
use nacho_contracts::ui::{DiffLine, DiffLineKind};
use nacho_contracts::{services, topics};
use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};
use tokio::process::Command;
use tokio::sync::{Notify, watch};

const PLUGIN_ID: &str = "nacho.host.workspace-local";
const DEFAULT_LIST_LIMIT: usize = 200;
const DEFAULT_SEARCH_LIMIT: usize = 60;
const MAX_OUTPUT_BYTES: usize = 64 * 1024;
const DEFAULT_TIMEOUT_MS: u64 = 30_000;
const MAX_TIMEOUT_MS: u64 = 600_000;
const GIT_CACHE_TTL: Duration = Duration::from_secs(5);
const SKIP_DIRS: [&str; 6] = [".git", "target", "node_modules", ".next", "dist", ".wrangler"];

type ShellHandle = (u64, watch::Sender<bool>);

struct GitCacheEntry {
    status: GitStatusRes,
    updated_at: Instant,
    refreshing: bool,
}

type GitCacheMap = Arc<Mutex<HashMap<String, GitCacheEntry>>>;
type InFlightGitMap = Mutex<HashMap<String, Arc<Notify>>>;

pub struct LocalWorkspacePlugin {
    git_cache: GitCacheMap,
    git_inflight: InFlightGitMap,
    active_shells: Mutex<HashMap<String, Vec<ShellHandle>>>,
    next_shell_id: AtomicU64,
    ctx: Mutex<Option<Context>>,
}

impl LocalWorkspacePlugin {
    pub fn new() -> Self {
        Self {
            git_cache: Arc::new(Mutex::new(HashMap::new())),
            git_inflight: Mutex::new(HashMap::new()),
            active_shells: Mutex::new(HashMap::new()),
            next_shell_id: AtomicU64::new(1),
            ctx: Mutex::new(None),
        }
    }

    fn context(&self) -> Option<Context> {
        self.ctx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn register_shell(&self, session_id: Option<&str>) -> (u64, watch::Receiver<bool>) {
        let id = self.next_shell_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = watch::channel(false);
        if let Some(sid) = session_id.filter(|value| !value.trim().is_empty()) {
            self.active_shells
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .entry(sid.to_owned())
                .or_default()
                .push((id, tx));
        }
        (id, rx)
    }

    fn unregister_shell(&self, session_id: Option<&str>, shell_id: u64) {
        let Some(sid) = session_id.filter(|value| !value.trim().is_empty()) else {
            return;
        };
        let mut guard = self.active_shells.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entries) = guard.get_mut(sid) {
            entries.retain(|(id, _)| *id != shell_id);
            if entries.is_empty() {
                guard.remove(sid);
            }
        }
    }

    fn cancel_session_shells(&self, session_id: &str) -> usize {
        let entries = self
            .active_shells
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id)
            .unwrap_or_default();
        let count = entries.len();
        for (_, tx) in entries {
            let _ = tx.send(true);
        }
        count
    }

    fn take_cached_git_status(&self, root: &str) -> Option<(GitStatusRes, bool)> {
        let mut guard = self.git_cache.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.get_mut(root)?;
        let stale = entry.updated_at.elapsed() >= GIT_CACHE_TTL;
        let should_refresh = stale && !entry.refreshing;
        if should_refresh {
            entry.refreshing = true;
        }
        Some((entry.status.clone(), should_refresh))
    }

    fn store_git_status(&self, root: String, status: GitStatusRes) {
        self.git_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                root,
                GitCacheEntry {
                    status,
                    updated_at: Instant::now(),
                    refreshing: false,
                },
            );
    }

    fn invalidate_git_cache(&self, root: &str) {
        let roots: Vec<String> = {
            let mut guard = self.git_cache.lock().unwrap_or_else(|e| e.into_inner());
            let mut to_refresh = Vec::new();
            let expired = Instant::now()
                .checked_sub(GIT_CACHE_TTL)
                .unwrap_or_else(Instant::now);
            for (key, entry) in guard.iter_mut() {
                if root.trim().is_empty() || key == root {
                    entry.updated_at = expired;
                    if !entry.refreshing {
                        entry.refreshing = true;
                        to_refresh.push(key.clone());
                    }
                }
            }
            to_refresh
        };
        for target in roots {
            self.spawn_git_refresh(target);
        }
    }

    fn spawn_git_refresh(&self, root: String) {
        let cache = Arc::clone(&self.git_cache);
        let ctx = self.context();
        tokio::spawn(async move {
            let fresh = compute_git_status(&root).await;
            let changed = {
                let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
                let changed = guard
                    .get(&root)
                    .is_none_or(|existing| existing.status != fresh);
                guard.insert(
                    root,
                    GitCacheEntry {
                        status: fresh,
                        updated_at: Instant::now(),
                        refreshing: false,
                    },
                );
                changed
            };
            if changed
                && let Some(ctx) = ctx
                && let Ok(payload) = Payload::json(&serde_json::json!({ "kind": "git_status" }))
            {
                let _ = ctx.emit(topics::UI_UPDATED, payload).await;
            }
        });
    }
}

impl Default for LocalWorkspacePlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl PluginInstance for LocalWorkspacePlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: PLUGIN_ID.to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![
                services::FS_LOCAL.to_owned(),
                services::SHELL_LOCAL.to_owned(),
                services::GIT_LOCAL.to_owned(),
            ],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            for service in self.describe().provides {
                ctx.provide_service(service)?;
            }
            ctx.subscribe(topics::AGENT_CANCEL_REQUESTED)?;
            *self.ctx.lock().unwrap_or_else(|e| e.into_inner()) = Some(ctx);
            Ok(())
        })
    }

    fn unmount<'a>(&'a self) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            self.ctx.lock().unwrap_or_else(|e| e.into_inner()).take();
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            match service {
                services::FS_LOCAL => self.dispatch_fs(method, input),
                services::SHELL_LOCAL => self.dispatch_shell(method, input).await,
                services::GIT_LOCAL => self.dispatch_git(method, input).await,
                _ => Err(KernelError::ServiceNotFound(service.to_owned())),
            }
        })
    }

    fn on_event<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            if topic == topics::AGENT_CANCEL_REQUESTED {
                let request: CancelTurnReq = data.parse_json()?;
                self.cancel_session_shells(&request.session_id);
            }
            Ok(())
        })
    }
}

impl LocalWorkspacePlugin {
    fn dispatch_fs(&self, method: &str, input: Payload) -> Result<Payload, KernelError> {
        match method {
            "read" => fs_read(input.parse_json()?),
            "write" => {
                let req: LocalFsWriteReq = input.parse_json()?;
                let root = req.root.clone();
                let res = fs_write(req)?;
                self.invalidate_git_cache(&root);
                Ok(res)
            }
            "edit" => {
                let req: LocalFsEditReq = input.parse_json()?;
                let root = req.root.clone();
                let res = fs_edit(req)?;
                self.invalidate_git_cache(&root);
                Ok(res)
            }
            "list" => fs_list(input.parse_json()?),
            "search" => fs_search(input.parse_json()?),
            other => Err(KernelError::plugin(
                "unknown_method",
                format!("unknown fs method: {other}"),
            )),
        }
    }

    async fn dispatch_shell(&self, method: &str, input: Payload) -> Result<Payload, KernelError> {
        match method {
            "run" => {
                let req: ShellRunReq = input.parse_json()?;
                let cwd = req.cwd.clone();
                let read_only = is_read_only_shell(&req.command);
                let session = req.session_id.clone();
                let (shell_id, rx) = self.register_shell(session.as_deref());
                let res = shell_run(req, rx).await;
                self.unregister_shell(session.as_deref(), shell_id);
                if !read_only {
                    self.invalidate_git_cache(&cwd);
                }
                res
            }
            "cancel_session" => {
                let req: ShellCancelReq = input.parse_json()?;
                let killed = self.cancel_session_shells(&req.session_id);
                Payload::json(&serde_json::json!({ "cancelled": killed }))
            }
            other => Err(KernelError::plugin(
                "unknown_method",
                format!("unknown shell method: {other}"),
            )),
        }
    }

    async fn dispatch_git(&self, method: &str, input: Payload) -> Result<Payload, KernelError> {
        match method {
            "status" => self.git_status(input.parse_json()?).await,
            "diff" => git_diff(input.parse_json()?).await,
            "worktree_add" => git_worktree_add(input.parse_json()?).await,
            "worktree_remove" => git_worktree_remove(input.parse_json()?).await,
            other => Err(KernelError::plugin(
                "unknown_method",
                format!("unknown git method: {other}"),
            )),
        }
    }

    async fn git_status(&self, req: GitStatusReq) -> Result<Payload, KernelError> {
        if let Some((cached, should_refresh)) = self.take_cached_git_status(&req.root) {
            if should_refresh {
                self.spawn_git_refresh(req.root);
            }
            return Payload::json(&cached);
        }
        let existing_wait = {
            let mut inflight = self.git_inflight.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(notify) = inflight.get(&req.root) {
                Some(Arc::clone(notify))
            } else {
                inflight.insert(req.root.clone(), Arc::new(Notify::new()));
                None
            }
        };
        if let Some(notify) = existing_wait {
            notify.notified().await;
            if let Some((cached, _)) = self.take_cached_git_status(&req.root) {
                return Payload::json(&cached);
            }
        }
        let status = compute_git_status(&req.root).await;
        self.store_git_status(req.root.clone(), status.clone());
        if let Some(notify) = self
            .git_inflight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&req.root)
        {
            notify.notify_waiters();
        }
        Payload::json(&status)
    }
}

fn is_read_only_shell(command: &str) -> bool {
    let trimmed = command.trim();
    const PREFIXES: [&str; 6] = [
        "git status",
        "git rev-parse",
        "git diff",
        "git ls-files",
        "git remote",
        "git rev-list",
    ];
    PREFIXES.iter().any(|prefix| trimmed.starts_with(prefix))
}

fn resolve_scoped(root: &str, rel: &str) -> Result<PathBuf, KernelError> {
    let base = PathBuf::from(root);
    if !base.is_dir() {
        return Err(KernelError::plugin("fs", format!("workspace directory not found: {root}")));
    }
    let clean = rel.trim().trim_start_matches("./");
    if clean.is_empty() || clean == "." {
        return Ok(base);
    }
    let rel_path = Path::new(clean);
    if rel_path.is_absolute() {
        return Err(KernelError::plugin("fs", format!("path must be relative: {rel}")));
    }
    for component in rel_path.components() {
        if matches!(component, Component::ParentDir | Component::RootDir | Component::Prefix(_)) {
            return Err(KernelError::plugin("fs", format!("unsafe path traversal: {rel}")));
        }
    }
    Ok(base.join(rel_path))
}

const MAX_FULL_READ_BYTES: usize = 512 * 1024;

fn fs_read(req: LocalFsReadReq) -> Result<Payload, KernelError> {
    let target = resolve_scoped(&req.root, &req.path)?;
    let raw = fs::read_to_string(&target).map_err(io_err)?;
    let total_lines = raw.lines().count() as u32;
    if req.full && req.start_line.is_none() && req.end_line.is_none() {
        if raw.len() > MAX_FULL_READ_BYTES {
            return Err(KernelError::plugin(
                "file_too_large",
                format!("{} exceeds {MAX_FULL_READ_BYTES} bytes", req.path),
            ));
        }
        return Payload::json(&LocalFsReadRes {
            content: raw,
            total_lines,
        });
    }
    let all_lines: Vec<&str> = raw.lines().collect();
    let start = req.start_line.unwrap_or(1).max(1) as usize - 1;
    let end = req
        .end_line
        .map(|line| (line as usize).min(all_lines.len()))
        .unwrap_or(all_lines.len());
    let content = if start >= end {
        String::new()
    } else {
        all_lines[start..end].join("\n")
    };
    Payload::json(&LocalFsReadRes {
        content: truncate_text(&content),
        total_lines,
    })
}

fn fs_write(req: LocalFsWriteReq) -> Result<Payload, KernelError> {
    let target = resolve_scoped(&req.root, &req.path)?;
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(io_err)?;
    }
    fs::write(&target, &req.content).map_err(io_err)?;
    Payload::json(&serde_json::json!({ "ok": true, "path": req.path }))
}

fn fs_edit(req: LocalFsEditReq) -> Result<Payload, KernelError> {
    let target = resolve_scoped(&req.root, &req.path)?;
    let existing = fs::read_to_string(&target).map_err(io_err)?;
    if !existing.contains(&req.old_text) {
        return Err(KernelError::plugin(
            "edit_mismatch",
            format!("old_text not found in {}", req.path),
        ));
    }
    let updated = existing.replacen(&req.old_text, &req.new_text, 1);
    fs::write(&target, &updated).map_err(io_err)?;
    let additions = req.new_text.lines().count() as u32;
    let deletions = req.old_text.lines().count() as u32;
    Payload::json(&serde_json::json!({
        "ok": true,
        "path": req.path,
        "additions": additions,
        "deletions": deletions,
    }))
}

fn fs_list(req: LocalFsListReq) -> Result<Payload, KernelError> {
    let root = PathBuf::from(&req.root);
    let start = resolve_scoped(&req.root, &req.path)?;
    let limit = req.limit.unwrap_or(DEFAULT_LIST_LIMIT);
    let mut entries = Vec::new();
    walk_entries(&root, &start, limit, &mut entries);
    entries.sort_by(|left, right| left.path.cmp(&right.path));
    Payload::json(&LocalFsListRes { entries })
}

fn walk_entries(root: &Path, dir: &Path, limit: usize, out: &mut Vec<LocalFileEntry>) {
    if out.len() >= limit {
        return;
    }
    let Ok(read_dir) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = read_dir.flatten().map(|entry| entry.path()).collect();
    paths.sort();
    for path in paths {
        if out.len() >= limit {
            break;
        }
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        if SKIP_DIRS.contains(&name) {
            continue;
        }
        let is_dir = path.is_dir();
        if is_dir {
            walk_entries(root, &path, limit, out);
        } else if let Ok(rel) = path.strip_prefix(root) {
            let size_bytes = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            out.push(LocalFileEntry {
                path: rel.to_string_lossy().replace('\\', "/"),
                size_bytes,
                is_dir: false,
            });
        }
    }
}

fn fs_search(req: LocalFsSearchReq) -> Result<Payload, KernelError> {
    let root = PathBuf::from(&req.root);
    let start = resolve_scoped(&req.root, &req.path)?;
    let limit = req.limit.unwrap_or(DEFAULT_SEARCH_LIMIT);
    let needle = req.query.to_lowercase();
    if needle.is_empty() {
        return Payload::json(&LocalFsSearchRes { hits: Vec::new() });
    }
    let mut files = Vec::new();
    walk_entries(&root, &start, 600, &mut files);
    let mut hits = Vec::new();
    for entry in files {
        if hits.len() >= limit || entry.size_bytes > 512 * 1024 {
            continue;
        }
        let Ok(content) = fs::read_to_string(root.join(&entry.path)) else {
            continue;
        };
        collect_file_hits(&entry.path, &content, &needle, limit, &mut hits);
    }
    Payload::json(&LocalFsSearchRes { hits })
}

fn collect_file_hits(
    path: &str,
    content: &str,
    needle: &str,
    limit: usize,
    hits: &mut Vec<SearchHit>,
) {
    for (idx, line) in content.lines().enumerate() {
        if hits.len() >= limit {
            break;
        }
        if line.to_lowercase().contains(needle) {
            hits.push(SearchHit {
                path: path.to_owned(),
                line_no: idx as u32 + 1,
                line: line.trim().chars().take(180).collect(),
            });
        }
    }
}

fn resolve_shell_cwd(raw: &str) -> Result<Option<PathBuf>, KernelError> {
    if raw.trim().is_empty() {
        return Ok(None);
    }
    let path = PathBuf::from(raw);
    if !path.is_dir() {
        return Err(KernelError::plugin(
            "invalid_cwd",
            format!("working directory does not exist or is not a directory: {raw}"),
        ));
    }
    Ok(Some(path))
}

fn spawn_shell_child(req: &ShellRunReq) -> Result<tokio::process::Child, KernelError> {
    let cwd = resolve_shell_cwd(&req.cwd)?;
    let mut cmd = Command::new("bash");
    cmd.arg("-lc")
        .arg(&req.command)
        .stdin(if req.stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    cmd.process_group(0);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let mut child = cmd.spawn().map_err(io_err)?;
    if let Some(input) = req.stdin.clone()
        && let Some(mut stdin) = child.stdin.take()
    {
        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt as _;
            let _ = stdin.write_all(input.as_bytes()).await;
            let _ = stdin.shutdown().await;
        });
    }
    Ok(child)
}

async fn shell_run(
    req: ShellRunReq,
    mut cancel_rx: watch::Receiver<bool>,
) -> Result<Payload, KernelError> {
    let timeout_ms = req
        .timeout_ms
        .unwrap_or(DEFAULT_TIMEOUT_MS)
        .clamp(500, MAX_TIMEOUT_MS);
    let mut child = spawn_shell_child(&req)?;
    let pid = child.id();
    let out_task = spawn_pipe_reader(child.stdout.take());
    let err_task = spawn_pipe_reader(child.stderr.take());
    let sleep = tokio::time::sleep(Duration::from_millis(timeout_ms));
    tokio::pin!(sleep);
    tokio::select! {
        status = child.wait() => {
            let status = status.map_err(io_err)?;
            let stdout = join_pipe_reader(out_task).await;
            let stderr = join_pipe_reader(err_task).await;
            Payload::json(&ShellRunRes {
                stdout,
                stderr,
                exit_code: status.code().unwrap_or(1),
            })
        }
        _ = &mut sleep => {
            terminate_process_group(pid, &mut child).await;
            Err(KernelError::plugin(
                "shell_timeout",
                format!("command timed out after {timeout_ms}ms"),
            ))
        }
        _ = wait_cancelled(&mut cancel_rx) => {
            terminate_process_group(pid, &mut child).await;
            Payload::json(&ShellRunRes {
                stdout: String::new(),
                stderr: "Command cancelled.".to_owned(),
                exit_code: 130,
            })
        }
    }
}

fn spawn_pipe_reader<R>(pipe: Option<R>) -> tokio::task::JoinHandle<String>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let Some(mut reader) = pipe else {
            return String::new();
        };
        let mut buf = Vec::new();
        let _ = reader.read_to_end(&mut buf).await;
        truncate_text(&String::from_utf8_lossy(&buf))
    })
}

async fn join_pipe_reader(handle: tokio::task::JoinHandle<String>) -> String {
    handle.await.unwrap_or_default()
}

async fn wait_cancelled(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
    std::future::pending::<()>().await;
}

async fn terminate_process_group(pid: Option<u32>, child: &mut tokio::process::Child) {
    #[cfg(unix)]
    if let Some(pgid) = pid
        .and_then(|pid| libc::pid_t::try_from(pid).ok())
        .filter(|pgid| *pgid > 1)
    {
        signal_process_group(pgid, libc::SIGTERM);
        if tokio::time::timeout(Duration::from_millis(250), child.wait())
            .await
            .is_ok()
        {
            return;
        }
        signal_process_group(pgid, libc::SIGKILL);
    }
    #[cfg(not(unix))]
    let _ = pid;
    let _ = child.kill().await;
    let _ = child.wait().await;
}

#[cfg(unix)]
#[expect(
    unsafe_code,
    reason = "killpg takes the validated positive child process group ID"
)]
fn signal_process_group(pgid: libc::pid_t, signal: libc::c_int) {
    let _ = unsafe { libc::killpg(pgid, signal) };
}

async fn git_worktree_add(req: GitWorktreeAddReq) -> Result<Payload, KernelError> {
    if !Path::new(&req.root).is_dir() {
        return Err(KernelError::plugin("git", format!("repo root not found: {}", req.root)));
    }
    if let Some(parent) = Path::new(&req.path).parent() {
        fs::create_dir_all(parent).map_err(io_err)?;
    }
    let output = Command::new("git")
        .args(["worktree", "add", "-b", &req.branch, &req.path, "HEAD"])
        .current_dir(&req.root)
        .output()
        .await
        .map_err(io_err)?;
    if !output.status.success() {
        let msg = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(KernelError::plugin("git_worktree", msg));
    }
    Payload::json(&GitWorktreeAddRes {
        path: req.path,
        branch: req.branch,
    })
}

async fn git_worktree_remove(req: GitWorktreeRemoveReq) -> Result<Payload, KernelError> {
    if Path::new(&req.root).is_dir() {
        let _ = Command::new("git")
            .args(["worktree", "remove", "--force", &req.path])
            .current_dir(&req.root)
            .output()
            .await;
        if let Some(branch) = req.branch.as_deref().filter(|b| !b.is_empty()) {
            let _ = Command::new("git")
                .args(["branch", "-D", branch])
                .current_dir(&req.root)
                .output()
                .await;
        }
    }
    Payload::json(&serde_json::json!({ "removed": true }))
}

async fn compute_git_status(root: &str) -> GitStatusRes {
    let (porcelain_opt, numstat_opt) = tokio::join!(
        run_git(root, &["status", "--porcelain=v1", "-b"]),
        run_git(root, &["diff", "--numstat"]),
    );
    let Some(porcelain) = porcelain_opt else {
        return GitStatusRes::default();
    };
    let (branch, body) = split_porcelain_branch(&porcelain);
    let stats = parse_numstat(numstat_opt.as_deref().unwrap_or_default());
    let files = parse_porcelain(body, &stats);
    let total_additions = files.iter().map(|f| f.additions).sum();
    let total_deletions = files.iter().map(|f| f.deletions).sum();
    GitStatusRes {
        is_repo: true,
        branch,
        files,
        total_additions,
        total_deletions,
    }
}

fn split_porcelain_branch(raw: &str) -> (Option<String>, &str) {
    let Some((first, rest)) = raw.split_once('\n') else {
        if let Some(header) = raw.strip_prefix("## ") {
            return (parse_branch_header(header), "");
        }
        return (None, raw);
    };
    if let Some(header) = first.strip_prefix("## ") {
        (parse_branch_header(header), rest)
    } else {
        (None, raw)
    }
}

fn parse_branch_header(header: &str) -> Option<String> {
    let trimmed = header.trim();
    if trimmed.is_empty() || trimmed.starts_with("HEAD (") {
        return None;
    }
    let clean = trimmed
        .strip_prefix("No commits yet on ")
        .or_else(|| trimmed.strip_prefix("Initial commit on "))
        .unwrap_or(trimmed);
    let name = clean.split("...").next().unwrap_or(clean).trim();
    (!name.is_empty()).then(|| name.to_owned())
}

async fn git_diff(req: GitDiffReq) -> Result<Payload, KernelError> {
    let mut args = vec!["diff", "--unified=3"];
    if let Some(ref path) = req.path {
        args.push("--");
        args.push(path.as_str());
    }
    let raw = run_git(&req.root, &args).await.unwrap_or_default();
    if raw.trim().is_empty()
        && let Some(ref path) = req.path
        && let Ok(target) = resolve_scoped(&req.root, path)
        && let Ok(content) = fs::read_to_string(target)
    {
        return Payload::json(&untracked_diff(path, &content));
    }
    let path_label = req.path.unwrap_or_else(|| "Workspace diff".to_owned());
    Payload::json(&parse_unified_diff(&path_label, &raw))
}

async fn run_git(root: &str, args: &[&str]) -> Option<String> {
    if !Path::new(root).is_dir() {
        return None;
    }
    let output = Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn parse_numstat(raw: &str) -> BTreeMap<String, (u32, u32)> {
    let mut map = BTreeMap::new();
    for line in raw.lines() {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() >= 3 {
            let add = parts[0].parse().unwrap_or(0);
            let del = parts[1].parse().unwrap_or(0);
            map.insert(parts[2].to_owned(), (add, del));
        }
    }
    map
}

fn parse_porcelain(raw: &str, stats: &BTreeMap<String, (u32, u32)>) -> Vec<GitChangedFile> {
    raw.lines()
        .filter_map(|line| {
            if line.len() < 4 {
                return None;
            }
            let status = line[..2].trim().to_owned();
            let path = line[3..].trim().to_owned();
            let (additions, deletions) = stats.get(&path).copied().unwrap_or((0, 0));
            Some(GitChangedFile {
                path,
                status,
                additions,
                deletions,
            })
        })
        .collect()
}

fn untracked_diff(path: &str, content: &str) -> GitDiffRes {
    let lines: Vec<DiffLine> = content
        .lines()
        .take(200)
        .enumerate()
        .map(|(idx, text)| DiffLine {
            kind: DiffLineKind::Add,
            line_no: Some(idx as u32 + 1),
            text: text.to_owned(),
        })
        .collect();
    let additions = lines.len() as u32;
    GitDiffRes {
        path: path.to_owned(),
        additions,
        deletions: 0,
        lines,
    }
}

pub fn parse_unified_diff(path: &str, raw: &str) -> GitDiffRes {
    let mut lines = Vec::new();
    let mut additions = 0_u32;
    let mut deletions = 0_u32;
    let mut line_no = 0_u32;
    for raw_line in raw.lines().take(300) {
        if raw_line.starts_with("diff ")
            || raw_line.starts_with("index ")
            || raw_line.starts_with("--- ")
            || raw_line.starts_with("+++ ")
        {
            continue;
        }
        if let Some(hunk) = raw_line.strip_prefix("@@") {
            line_no = parse_hunk_start(hunk);
            continue;
        }
        if let Some(text) = raw_line.strip_prefix('+') {
            line_no += 1;
            additions += 1;
            lines.push(DiffLine {
                kind: DiffLineKind::Add,
                line_no: Some(line_no),
                text: text.to_owned(),
            });
        } else if let Some(text) = raw_line.strip_prefix('-') {
            deletions += 1;
            lines.push(DiffLine {
                kind: DiffLineKind::Remove,
                line_no: None,
                text: text.to_owned(),
            });
        } else {
            line_no += 1;
            let text = raw_line.strip_prefix(' ').unwrap_or(raw_line);
            lines.push(DiffLine {
                kind: DiffLineKind::Context,
                line_no: Some(line_no),
                text: text.to_owned(),
            });
        }
    }
    GitDiffRes {
        path: path.to_owned(),
        additions,
        deletions,
        lines,
    }
}

fn parse_hunk_start(hunk: &str) -> u32 {
    hunk.split_whitespace()
        .find_map(|token| token.strip_prefix('+'))
        .and_then(|spec| spec.split(',').next())
        .and_then(|num| num.parse::<u32>().ok())
        .map(|n| n.saturating_sub(1))
        .unwrap_or(0)
}

fn truncate_text(raw: &str) -> String {
    if raw.len() <= MAX_OUTPUT_BYTES {
        return raw.to_owned();
    }
    let mut end = MAX_OUTPUT_BYTES;
    while !raw.is_char_boundary(end) && end > 0 {
        end -= 1;
    }
    format!("{}\n... (truncated)", &raw[..end])
}

fn io_err(error: std::io::Error) -> KernelError {
    KernelError::plugin("fs_io", error.to_string())
}

#[cfg(all(test, unix))]
#[path = "workspace_local_process_tests.rs"]
mod process_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_unified_diff_counts_and_lines() {
        let sample = "@@ -1,2 +1,3 @@\n line1\n-old\n+new1\n+new2\n";
        let diff = parse_unified_diff("src/lib.rs", sample);
        assert_eq!(diff.additions, 2);
        assert_eq!(diff.deletions, 1);
        assert_eq!(diff.lines.len(), 4);
        assert_eq!(diff.lines[2].kind, DiffLineKind::Add);
        assert_eq!(diff.lines[2].line_no, Some(2));
    }

    #[test]
    fn rejects_parent_directory_escape() {
        assert!(resolve_scoped(".", "../outside").is_err());
        assert!(resolve_scoped(".", "/etc/passwd").is_err());
    }

    #[test]
    fn parses_porcelain_branch_headers() {
        let (b1, rest1) = split_porcelain_branch("## main...origin/main\n M Cargo.toml\n");
        assert_eq!(b1.as_deref(), Some("main"));
        assert_eq!(rest1, " M Cargo.toml\n");

        let (b2, rest2) = split_porcelain_branch("## No commits yet on dev");
        assert_eq!(b2.as_deref(), Some("dev"));
        assert_eq!(rest2, "");

        let (b3, _) = split_porcelain_branch("## HEAD (no branch)\n");
        assert_eq!(b3, None);
    }

    #[test]
    fn resolve_shell_cwd_rejects_missing_or_non_directory_explicit_cwd() {
        assert_eq!(resolve_shell_cwd("").unwrap(), None);
        assert_eq!(resolve_shell_cwd("   ").unwrap(), None);

        let dir = std::env::temp_dir().join(format!(
            "nacho-shell-cwd-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("note.txt");
        fs::write(&file, "hi").unwrap();

        assert_eq!(
            resolve_shell_cwd(&dir.to_string_lossy()).unwrap(),
            Some(dir.clone())
        );

        let missing = dir.join("does-not-exist");
        let missing_err = resolve_shell_cwd(&missing.to_string_lossy()).unwrap_err();
        assert!(matches!(
            missing_err,
            KernelError::Plugin { ref code, .. } if code == "invalid_cwd"
        ));

        let file_err = resolve_shell_cwd(&file.to_string_lossy()).unwrap_err();
        assert!(matches!(
            file_err,
            KernelError::Plugin { ref code, .. } if code == "invalid_cwd"
        ));

        let req = ShellRunReq {
            cwd: missing.to_string_lossy().into_owned(),
            command: "echo should-not-run".to_owned(),
            timeout_ms: Some(5_000),
            session_id: None,
            stdin: None,
        };
        assert!(spawn_shell_child(&req).is_err());

        let _ = fs::remove_dir_all(&dir);
    }
}
