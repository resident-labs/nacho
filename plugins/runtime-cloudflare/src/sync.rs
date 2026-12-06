use std::collections::BTreeMap;

use nacho_contracts::compute::{ComputeState, ComputeStatus, PullChangesRes, WorkspaceImportReq};
use nacho_contracts::exec::RepoHydration;
use nacho_contracts::http::{HttpRequest, HttpResponse};
use nacho_contracts::projects::{
    GetSessionProjectReq, GitDiffRes, GitStatusRes, LocalFsListReq, LocalFsListRes, LocalFsReadReq,
    LocalFsReadRes, LocalFsWriteReq, ProjectInfo, SessionProjectRes, ShellRunReq, ShellRunRes,
};
use nacho_contracts::services;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::api::{CloudflareConfig, auth_headers, post_json, worker_endpoint};
use crate::compute_proxy;
use crate::host::{Host, HostError, call_json, call_void};
use crate::manifest::NAMESPACE;
use crate::store;

const MAX_TOTAL_FILES: usize = 1_500;
const MAX_TOTAL_BYTES: usize = 16 * 1024 * 1024;
const MAX_SINGLE_FILE_BYTES: u64 = 256 * 1024;
const BATCH_MAX_FILES: usize = 48;
const BATCH_MAX_BYTES: usize = 256 * 1024;
const MAX_BUNDLE_B64_BYTES: usize = 6 * 1024 * 1024;
const MAX_PATCH_BYTES: usize = 512 * 1024;
const GIT_TIMEOUT_MS: u64 = 25_000;

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct RemoteChangesPayload {
    #[serde(default)]
    pub files: BTreeMap<String, String>,
    #[serde(default)]
    pub deleted_files: Vec<String>,
    #[serde(default)]
    pub status: GitStatusRes,
    #[serde(default)]
    pub diffs: BTreeMap<String, GitDiffRes>,
}

pub(crate) async fn sync_project_workspace<H: Host>(
    host: &H,
    config: &CloudflareConfig,
    session_id: &str,
) {
    let Some(project) = bound_session_project(host, session_id).await else {
        return;
    };
    sync_project(host, config, session_id, &project).await;
}

pub(crate) async fn sync_bound_session_project<H: Host>(
    host: &H,
    config: &CloudflareConfig,
    session_id: &str,
) {
    let Some(project) = bound_session_project(host, session_id).await else {
        return;
    };
    sync_project_compute(host, config, session_id, &project).await;
}

async fn sync_project_compute<H: Host>(
    host: &H,
    config: &CloudflareConfig,
    session_id: &str,
    project: &ProjectInfo,
) {
    let fp_key = format!("sync_fp:compute:{session_id}");
    let current_fp = compute_repo_fingerprint(host, project).await;
    if fingerprint_matches(host, &fp_key, current_fp.as_deref()).await {
        return;
    }
    let hydration = collect_git_hydration(host, project).await;
    let paths = collect_project_paths(host, project).await;
    let files = read_project_files(host, project, &paths).await;
    let req = WorkspaceImportReq {
        session_id: session_id.to_owned(),
        files,
        deleted_files: Vec::new(),
        cwd: None,
        env: BTreeMap::new(),
        hydration,
    };
    let url = compute_proxy::compute_endpoint(config, session_id, "import_workspace");
    if post_json::<_, _, Value>(host, config, &url, &req).await.is_ok() {
        save_fingerprint(host, &fp_key, current_fp.as_deref()).await;
    }
}

async fn read_project_files<H: Host>(
    host: &H,
    project: &ProjectInfo,
    paths: &[String],
) -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    let mut total = 0_usize;
    for path in paths {
        if let Some(content) = read_local_file(host, &project.root_path, path).await {
            if total.saturating_add(content.len()) > MAX_TOTAL_BYTES {
                break;
            }
            total = total.saturating_add(content.len());
            files.insert(path.clone(), content);
        }
    }
    files
}

async fn sync_project<H: Host>(
    host: &H,
    config: &CloudflareConfig,
    session_id: &str,
    project: &ProjectInfo,
) {
    let fp_key = format!("sync_fp:{session_id}");
    let current_fp = compute_repo_fingerprint(host, project).await;
    if fingerprint_matches(host, &fp_key, current_fp.as_deref()).await {
        return;
    }
    let commit = push_hydration(host, config, session_id, project).await;
    let marker_key = format!("synced:{session_id}");
    let marker_val = format!("{}:{commit}", project.id);
    if marker_matches(host, &marker_key, &marker_val).await {
        sync_dirty_files(host, config, session_id, project).await;
        save_fingerprint(host, &fp_key, current_fp.as_deref()).await;
        return;
    }
    let paths = collect_project_paths(host, project).await;
    if push_file_batches(host, config, session_id, project, &paths).await {
        let _ = store::put(host, NAMESPACE, &marker_key, &marker_val).await;
        save_fingerprint(host, &fp_key, current_fp.as_deref()).await;
    }
}

async fn push_hydration<H: Host>(
    host: &H,
    config: &CloudflareConfig,
    session_id: &str,
    project: &ProjectInfo,
) -> String {
    let Some(info) = collect_git_hydration(host, project).await else {
        return "nogit".to_owned();
    };
    let url = worker_endpoint(config, session_id, "hydrate");
    let _ = post_json::<_, _, Value>(host, config, &url, &info).await;
    info.commit.unwrap_or_else(|| "nogit".to_owned())
}

async fn fingerprint_matches<H: Host>(host: &H, key: &str, fp: Option<&str>) -> bool {
    let Some(fp) = fp else {
        return false;
    };
    marker_matches(host, key, fp).await
}

async fn marker_matches<H: Host>(host: &H, key: &str, expected: &str) -> bool {
    store::get::<String, _>(host, NAMESPACE, key)
        .await
        .ok()
        .flatten()
        .as_deref()
        == Some(expected)
}

async fn save_fingerprint<H: Host>(host: &H, key: &str, fp: Option<&str>) {
    if let Some(fp) = fp {
        let _ = store::put(host, NAMESPACE, key, &fp.to_owned()).await;
    }
}

async fn compute_repo_fingerprint<H: Host>(host: &H, project: &ProjectInfo) -> Option<String> {
    let raw = run_git(
        host,
        &project.root_path,
        "git rev-parse HEAD 2>/dev/null; printf '\\n--\\n'; git status --porcelain -uall 2>/dev/null",
    )
    .await
    .ok()?;
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in project.id.as_bytes().iter().chain(raw.as_bytes()) {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    Some(format!("{}:{hash:016x}", project.id))
}

async fn sync_dirty_files<H: Host>(
    host: &H,
    config: &CloudflareConfig,
    session_id: &str,
    project: &ProjectInfo,
) {
    let Ok(out) = run_git(
        host,
        &project.root_path,
        "git status --porcelain -uall | awk '{print $NF}'",
    )
    .await
    else {
        return;
    };
    let dirty: Vec<String> = out
        .lines()
        .map(str::trim)
        .filter(|p| !p.is_empty() && is_syncable_path(p))
        .map(str::to_owned)
        .collect();
    if !dirty.is_empty() {
        let _ = push_file_batches(host, config, session_id, project, &dirty).await;
    }
}

async fn collect_git_hydration<H: Host>(
    host: &H,
    project: &ProjectInfo,
) -> Option<RepoHydration> {
    let root = &project.root_path;
    let commit = run_git(host, root, "git rev-parse HEAD").await.ok()?;
    let commit = commit.trim().to_owned();
    if commit.is_empty() {
        return None;
    }
    let branch = run_git(host, root, "git rev-parse --abbrev-ref HEAD")
        .await
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let remote_url = run_git(host, root, "git remote get-url origin")
        .await
        .ok()
        .and_then(|s| sanitize_remote_url(&s));
    let needs_bundle = remote_url.is_none() || has_unpushed_commits(host, root).await;
    let bundle_base64 = if needs_bundle {
        create_git_bundle(host, root).await
    } else {
        None
    };
    let patch = run_git(host, root, "git diff HEAD")
        .await
        .ok()
        .filter(|p| !p.is_empty() && p.len() <= MAX_PATCH_BYTES);
    let untracked_files = collect_untracked_files(host, project).await;
    Some(RepoHydration {
        remote_url,
        branch,
        commit: Some(commit),
        bundle_base64,
        patch,
        untracked_files,
    })
}

fn sanitize_remote_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty() || authority.contains('@') || rest.contains(['?', '#']) {
        return None;
    }
    Some(trimmed.to_owned())
}

async fn has_unpushed_commits<H: Host>(host: &H, root: &str) -> bool {
    match run_git(host, root, "git rev-list --count @{u}..HEAD").await {
        Ok(text) => text.trim().parse::<u64>().unwrap_or(1) > 0,
        Err(_) => true,
    }
}

async fn create_git_bundle<H: Host>(host: &H, root: &str) -> Option<String> {
    let cmd = "tmp=$(mktemp) && git bundle create \"$tmp\" HEAD >/dev/null 2>&1 && base64 -w0 \"$tmp\"; code=$?; rm -f \"$tmp\"; exit $code";
    let encoded = run_git(host, root, cmd).await.ok()?;
    let trimmed = encoded.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_BUNDLE_B64_BYTES {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

async fn collect_untracked_files<H: Host>(
    host: &H,
    project: &ProjectInfo,
) -> BTreeMap<String, String> {
    let Ok(raw) = run_git(
        host,
        &project.root_path,
        "git ls-files --others --exclude-standard",
    )
    .await
    else {
        return BTreeMap::new();
    };
    let mut out = BTreeMap::new();
    let mut bytes = 0_usize;
    for path in raw.lines().map(str::trim).filter(|p| !p.is_empty() && is_syncable_path(p)) {
        if let Some(content) = read_local_file(host, &project.root_path, path).await {
            if content.len() as u64 > MAX_SINGLE_FILE_BYTES || bytes + content.len() > BATCH_MAX_BYTES {
                continue;
            }
            bytes += content.len();
            out.insert(path.to_owned(), content);
        }
    }
    out
}

async fn collect_project_paths<H: Host>(host: &H, project: &ProjectInfo) -> Vec<String> {
    if let Ok(raw) = run_git(
        host,
        &project.root_path,
        "git ls-files --cached --others --exclude-standard",
    )
    .await
    {
        let paths: Vec<String> = raw
            .lines()
            .map(str::trim)
            .filter(|p| !p.is_empty() && is_syncable_path(p))
            .take(MAX_TOTAL_FILES)
            .map(str::to_owned)
            .collect();
        if !paths.is_empty() {
            return paths;
        }
    }
    let list_req = LocalFsListReq {
        root: project.root_path.clone(),
        path: String::new(),
        limit: Some(MAX_TOTAL_FILES),
    };
    let Ok(listed) =
        call_json::<_, _, LocalFsListRes>(host, services::FS_LOCAL, "list", &list_req).await
    else {
        return Vec::new();
    };
    listed
        .entries
        .into_iter()
        .filter(|e| !e.is_dir && e.size_bytes <= MAX_SINGLE_FILE_BYTES && is_syncable_path(&e.path))
        .map(|e| e.path)
        .collect()
}

async fn push_file_batches<H: Host>(
    host: &H,
    config: &CloudflareConfig,
    session_id: &str,
    project: &ProjectInfo,
    paths: &[String],
) -> bool {
    if paths.is_empty() {
        return false;
    }
    let url = worker_endpoint(config, session_id, "workspace");
    let mut batch = BTreeMap::new();
    let mut batch_bytes = 0_usize;
    let mut total_bytes = 0_usize;
    let mut pushed_any = false;
    for path in paths {
        let Some(content) = read_local_file(host, &project.root_path, path).await else {
            continue;
        };
        if content.len() as u64 > MAX_SINGLE_FILE_BYTES {
            continue;
        }
        if total_bytes + content.len() > MAX_TOTAL_BYTES {
            break;
        }
        if !batch.is_empty()
            && (batch.len() >= BATCH_MAX_FILES || batch_bytes + content.len() > BATCH_MAX_BYTES)
        {
            if post_json::<_, _, Value>(
                host,
                config,
                &url,
                &json!({ "files": batch, "baseline": true }),
            )
            .await
            .is_ok()
            {
                pushed_any = true;
            }
            batch.clear();
            batch_bytes = 0;
        }
        batch_bytes += content.len();
        total_bytes += content.len();
        batch.insert(path.clone(), content);
    }
    if !batch.is_empty()
        && post_json::<_, _, Value>(
            host,
            config,
            &url,
            &json!({ "files": batch, "baseline": true }),
        )
        .await
        .is_ok()
    {
        pushed_any = true;
    }
    pushed_any
}

async fn read_local_file<H: Host>(host: &H, root: &str, path: &str) -> Option<String> {
    let req = LocalFsReadReq {
        root: root.to_owned(),
        path: path.to_owned(),
        start_line: None,
        end_line: None,
        full: true,
    };
    call_json::<_, _, LocalFsReadRes>(host, services::FS_LOCAL, "read", &req)
        .await
        .ok()
        .map(|res| res.content)
}

async fn run_git<H: Host>(host: &H, root: &str, command: &str) -> Result<String, HostError> {
    let req = ShellRunReq {
        cwd: root.to_owned(),
        command: command.to_owned(),
        timeout_ms: Some(GIT_TIMEOUT_MS),
        session_id: None,
        stdin: None,
    };
    let res: ShellRunRes = call_json(host, services::SHELL_LOCAL, "run", &req).await?;
    if res.exit_code == 0 {
        Ok(res.stdout)
    } else {
        Err(HostError::new("git_failed", res.stderr))
    }
}

pub(crate) async fn bound_session_project<H: Host>(
    host: &H,
    session_id: &str,
) -> Option<ProjectInfo> {
    let req = GetSessionProjectReq {
        session_id: session_id.to_owned(),
        explicit_only: true,
    };
    call_json::<_, _, SessionProjectRes>(host, services::PROJECTS, "get_session_project", &req)
        .await
        .ok()
        .and_then(|res| res.project)
}

pub(crate) fn is_syncable_path(path: &str) -> bool {
    let skip_dirs = ["target/", ".git/", "node_modules/", "build/", "dist/"];
    if skip_dirs
        .iter()
        .any(|dir| path.starts_with(dir) || path.contains(&format!("/{dir}")))
    {
        return false;
    }
    let skip_exts = [
        ".wasm", ".png", ".jpg", ".jpeg", ".gif", ".ico", ".sqlite", ".db", ".pdf", ".zip",
        ".tar", ".gz", ".rlib", ".so", ".dylib", ".dll", ".exe",
    ];
    !skip_exts.iter().any(|ext| path.ends_with(ext))
}

pub(crate) async fn compute_status<H: Host>(
    host: &H,
    config: &CloudflareConfig,
    session_id: &str,
) -> ComputeStatus {
    let url = worker_endpoint(config, session_id, "compute/status");
    match get_json::<_, ComputeStatus>(host, config, &url).await {
        Ok(status) => status,
        Err(_) => ComputeStatus {
            session_id: session_id.to_owned(),
            runtime_id: "cloudflare".to_owned(),
            state: ComputeState::IsolateOnly,
            tier: Some("isolate".to_owned()),
            instance_size: None,
            detail: None,
            can_sleep: false,
            can_pull_changes: false,
        },
    }
}

pub(crate) async fn sleep_compute<H: Host>(
    host: &H,
    config: &CloudflareConfig,
    session_id: &str,
) -> Result<ComputeStatus, HostError> {
    let url = worker_endpoint(config, session_id, "compute/sleep");
    post_json(host, config, &url, &json!({})).await
}

pub(crate) async fn fetch_remote_changes<H: Host>(
    host: &H,
    config: &CloudflareConfig,
    session_id: &str,
) -> RemoteChangesPayload {
    let url = worker_endpoint(config, session_id, "changes");
    get_json::<_, RemoteChangesPayload>(host, config, &url)
        .await
        .unwrap_or_default()
}

pub(crate) async fn remote_git_status<H: Host>(
    host: &H,
    config: &CloudflareConfig,
    session_id: &str,
) -> GitStatusRes {
    fetch_remote_changes(host, config, session_id).await.status
}

pub(crate) async fn remote_git_diff<H: Host>(
    host: &H,
    config: &CloudflareConfig,
    session_id: &str,
    path: Option<&str>,
) -> GitDiffRes {
    let Some(path) = path else {
        return GitDiffRes::default();
    };
    fetch_remote_changes(host, config, session_id)
        .await
        .diffs
        .remove(path)
        .unwrap_or_default()
}

pub(crate) async fn pull_changes_from_session<H: Host>(
    host: &H,
    config: &CloudflareConfig,
    session_id: &str,
) -> Result<PullChangesRes, HostError> {
    let Some(project) = bound_session_project(host, session_id).await else {
        return Err(HostError::new(
            "no_project",
            "No active local project to pull cloud changes into",
        ));
    };
    let url = worker_endpoint(config, session_id, "changes");
    let payload: RemoteChangesPayload = get_json(host, config, &url).await?;
    apply_remote_changes(host, &project, payload).await
}

pub(crate) async fn pull_changes_from_url<H: Host>(
    host: &H,
    config: &CloudflareConfig,
    session_id: &str,
    url: &str,
) -> Result<PullChangesRes, HostError> {
    let Some(project) = bound_session_project(host, session_id).await else {
        return Err(HostError::new(
            "no_project",
            "No active local project to pull cloud changes into",
        ));
    };
    let payload: RemoteChangesPayload = post_json(
        host,
        config,
        url,
        &json!({ "session_id": session_id }),
    )
    .await?;
    apply_remote_changes(host, &project, payload).await
}

async fn apply_remote_changes<H: Host>(
    host: &H,
    project: &ProjectInfo,
    payload: RemoteChangesPayload,
) -> Result<PullChangesRes, HostError> {
    let mut applied = Vec::new();
    for (path, content) in payload.files {
        if !is_safe_rel(&path) {
            continue;
        }
        let req = LocalFsWriteReq {
            root: project.root_path.clone(),
            path: path.clone(),
            content,
        };
        call_void(host, services::FS_LOCAL, "write", &req).await?;
        applied.push(path);
    }
    let mut deleted = Vec::new();
    for path in payload.deleted_files {
        if !is_safe_rel(&path) {
            continue;
        }
        let escaped = path.replace('\'', "'\\''");
        let cmd = format!("rm -f -- '{escaped}'");
        if run_git(host, &project.root_path, &cmd).await.is_ok() {
            deleted.push(path);
        }
    }
    let message = if applied.is_empty() && deleted.is_empty() {
        Some("Cloud workspace has no changes to pull.".to_owned())
    } else {
        Some(format!(
            "Pulled {} modified and {} deleted file(s) from cloud.",
            applied.len(),
            deleted.len()
        ))
    };
    Ok(PullChangesRes {
        applied_files: applied,
        deleted_files: deleted,
        message,
    })
}

fn is_safe_rel(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.starts_with('\\')
        && !path.split(['/', '\\']).any(|seg| seg == "..")
}

async fn get_json<H, Res>(
    host: &H,
    config: &CloudflareConfig,
    url: &str,
) -> Result<Res, HostError>
where
    H: Host,
    Res: serde::de::DeserializeOwned,
{
    let req = HttpRequest {
        method: "GET".to_owned(),
        url: url.to_owned(),
        headers: auth_headers(config),
        body: None,
    };
    let response: HttpResponse = call_json(host, services::HTTP, "request", &req).await?;
    if response.status >= 400 {
        return Err(HostError::new(
            "cloudflare_http",
            format!("GET {url} returned status {}", response.status),
        ));
    }
    serde_json::from_str(&response.body)
        .map_err(|error| HostError::new("cloudflare_decode", error.to_string()))
}
