use std::collections::BTreeMap;

use nacho_contracts::exec::RepoHydration;
use nacho_contracts::http::{HttpRequest, HttpResponse};
use nacho_contracts::projects::{
    GetSessionProjectReq, GitDiffRes, GitStatusRes, ListSessionProjectsRes, LocalFsListReq,
    LocalFsListRes, LocalFsReadReq, LocalFsReadRes, LocalFsWriteReq, ProjectInfo,
    SessionProjectRes, ShellRunReq, ShellRunRes,
};
use nacho_contracts::runtime::{ComputeState, ComputeStatus, PullChangesRes};
use nacho_contracts::services;
use nacho_contracts::storage::KvDeleteReq;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::api::{CloudflareConfig, auth_headers, post_json, worker_endpoint};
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
    pub workspace_id: Option<String>,
    #[serde(default)]
    pub files: BTreeMap<String, String>,
    #[serde(default)]
    pub deleted_files: Vec<String>,
    #[serde(default)]
    pub status: GitStatusRes,
    #[serde(default)]
    pub diffs: BTreeMap<String, GitDiffRes>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct HydratedWorkspace {
    project_id: String,
    root_path: String,
    workspace_id: String,
}

fn hydrated_workspace_key(session_id: &str) -> String {
    format!("hydrated_ws:{session_id}")
}

fn make_workspace_id(project: &ProjectInfo) -> String {
    format!("{}:{}", project.id, project.root_path)
}

async fn save_hydrated_workspace<H: Host>(host: &H, session_id: &str, project: &ProjectInfo) {
    let identity = HydratedWorkspace {
        project_id: project.id.clone(),
        root_path: project.root_path.clone(),
        workspace_id: make_workspace_id(project),
    };
    let _ = store::put(host, NAMESPACE, &hydrated_workspace_key(session_id), &identity).await;
}

async fn delete_key<H: Host>(host: &H, key: &str) {
    let req = KvDeleteReq {
        namespace: NAMESPACE.to_owned(),
        key: key.to_owned(),
    };
    let _ = call_void(host, services::STORAGE, "kv_delete", &req).await;
}

async fn reset_if_project_switched<H: Host>(
    host: &H,
    config: &CloudflareConfig,
    session_id: &str,
    project: &ProjectInfo,
) -> bool {
    let existing = store::get::<HydratedWorkspace, _>(
        host,
        NAMESPACE,
        &hydrated_workspace_key(session_id),
    )
    .await
    .ok()
    .flatten();
    let Some(prev) = existing else {
        return true;
    };
    if prev.project_id == project.id && prev.root_path == project.root_path {
        return true;
    }
    let url = worker_endpoint(config, session_id, "reset");
    if post_json::<_, _, Value>(host, config, &url, &json!({})).await.is_err() {
        return false;
    }
    delete_key(host, &hydrated_workspace_key(session_id)).await;
    delete_key(host, &format!("synced:{session_id}")).await;
    delete_key(host, &format!("sync_fp:{session_id}")).await;
    true
}

pub(crate) async fn sync_project_workspace<H: Host>(
    host: &H,
    config: &CloudflareConfig,
    session_id: &str,
) {
    let Some(project) = active_project(host, session_id).await else {
        return;
    };
    if !reset_if_project_switched(host, config, session_id, &project).await {
        return;
    }
    let fp_key = format!("sync_fp:{session_id}");
    let current_fp = compute_repo_fingerprint(host, &project).await;
    if fingerprint_matches(host, &fp_key, current_fp.as_deref()).await {
        return;
    }
    let (hydrated_ok, commit) = push_hydration(host, config, session_id, &project).await;
    sync_workspace_files(
        host,
        config,
        session_id,
        &project,
        SyncMeta {
            hydrated_ok,
            commit,
            fp_key,
            current_fp,
        },
    )
    .await;
}

struct SyncMeta {
    hydrated_ok: bool,
    commit: String,
    fp_key: String,
    current_fp: Option<String>,
}

async fn sync_workspace_files<H: Host>(
    host: &H,
    config: &CloudflareConfig,
    session_id: &str,
    project: &ProjectInfo,
    meta: SyncMeta,
) {
    let marker_key = format!("synced:{session_id}");
    let marker_val = format!("{}:{}:{}", project.id, project.root_path, meta.commit);
    if marker_matches(host, &marker_key, &marker_val).await {
        sync_dirty_files(host, config, session_id, project).await;
        if meta.hydrated_ok {
            save_hydrated_workspace(host, session_id, project).await;
        }
        save_fingerprint(host, &meta.fp_key, meta.current_fp.as_deref()).await;
        return;
    }
    let paths = collect_project_paths(host, project).await;
    let pushed_files = push_file_batches(host, config, session_id, project, &paths).await;
    if meta.hydrated_ok {
        save_hydrated_workspace(host, session_id, project).await;
    }
    if pushed_files {
        let _ = store::put(host, NAMESPACE, &marker_key, &marker_val).await;
        save_fingerprint(host, &meta.fp_key, meta.current_fp.as_deref()).await;
    }
}

async fn push_hydration<H: Host>(
    host: &H,
    config: &CloudflareConfig,
    session_id: &str,
    project: &ProjectInfo,
) -> (bool, String) {
    let Some(info) = collect_git_hydration(host, project).await else {
        return (false, "nogit".to_owned());
    };
    let ws_id = make_workspace_id(project);
    let url = worker_endpoint(config, session_id, "hydrate");
    let mut payload = serde_json::to_value(&info).unwrap_or_else(|_| json!({}));
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("workspace_id".to_owned(), Value::String(ws_id.clone()));
    }
    let ack_ok = match post_json::<_, _, Value>(host, config, &url, &payload).await {
        Ok(resp) => {
            let remote_ws = resp.get("workspace_id").and_then(Value::as_str);
            resp.get("ok").and_then(Value::as_bool).unwrap_or(true)
                && remote_ws.is_none_or(|id| id == ws_id)
        }
        Err(_) => false,
    };
    (ack_ok, info.commit.unwrap_or_else(|| "nogit".to_owned()))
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
    for byte in project
        .id
        .as_bytes()
        .iter()
        .chain(b":")
        .chain(project.root_path.as_bytes())
        .chain(raw.as_bytes())
    {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    Some(format!("{}:{}:{hash:016x}", project.id, project.root_path))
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
    let bundle_base64 = create_git_bundle(host, root).await;
    let patch = run_git(host, root, "git diff HEAD")
        .await
        .ok()
        .filter(|p| !p.is_empty() && p.len() <= MAX_PATCH_BYTES);
    let untracked_files = collect_untracked_files(host, project).await;
    Some(RepoHydration {
        remote_url: None,
        branch,
        commit: Some(commit),
        bundle_base64,
        patch,
        untracked_files,
    })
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
            if post_json::<_, _, Value>(host, config, &url, &json!({ "files": batch }))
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
        && post_json::<_, _, Value>(host, config, &url, &json!({ "files": batch }))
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

pub(crate) async fn active_project<H: Host>(host: &H, session_id: &str) -> Option<ProjectInfo> {
    let before: ListSessionProjectsRes =
        call_json(host, services::PROJECTS, "list_session_projects", &Value::Null)
            .await
            .ok()?;
    let bound_id = before.assignments.get(session_id)?;
    let req = GetSessionProjectReq {
        session_id: session_id.to_owned(),
    };
    let res: SessionProjectRes =
        call_json(host, services::PROJECTS, "get_session_project", &req)
            .await
            .ok()?;
    let project = res.project.filter(|p| &p.id == bound_id)?;
    let after: ListSessionProjectsRes =
        call_json(host, services::PROJECTS, "list_session_projects", &Value::Null)
            .await
            .ok()?;
    if after.assignments.get(session_id).map(String::as_str) != Some(project.id.as_str()) {
        return None;
    }
    Some(project)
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

async fn verify_hydrated_workspace<H: Host>(
    host: &H,
    session_id: &str,
    project: &ProjectInfo,
) -> Result<HydratedWorkspace, HostError> {
    let stored = store::get::<HydratedWorkspace, _>(
        host,
        NAMESPACE,
        &hydrated_workspace_key(session_id),
    )
    .await?;
    let expected = HydratedWorkspace {
        project_id: project.id.clone(),
        root_path: project.root_path.clone(),
        workspace_id: make_workspace_id(project),
    };
    if stored.as_ref() != Some(&expected) {
        return Err(HostError::new(
            "workspace_mismatch",
            "Session workspace binding does not match hydrated workspace; rehydrate before pulling changes",
        ));
    }
    Ok(expected)
}

pub(crate) async fn pull_changes<H: Host>(
    host: &H,
    config: &CloudflareConfig,
    session_id: &str,
) -> Result<PullChangesRes, HostError> {
    let Some(project) = active_project(host, session_id).await else {
        return Err(HostError::new(
            "no_project",
            "No explicitly bound project to pull cloud changes into",
        ));
    };
    let expected = verify_hydrated_workspace(host, session_id, &project).await?;
    let url = worker_endpoint(config, session_id, "changes");
    let payload: RemoteChangesPayload = get_json(host, config, &url).await?;
    if payload.workspace_id.as_deref() != Some(expected.workspace_id.as_str()) {
        return Err(HostError::new(
            "workspace_mismatch",
            "Remote workspace identity does not match hydrated workspace",
        ));
    }
    let Some(rechecked) = active_project(host, session_id).await else {
        return Err(HostError::new(
            "workspace_mismatch",
            "Session project binding was removed during pull",
        ));
    };
    if rechecked.id != project.id || rechecked.root_path != project.root_path {
        return Err(HostError::new(
            "workspace_mismatch",
            "Session project binding changed during pull",
        ));
    }
    apply_pulled_changes(host, &project.root_path, payload).await
}

#[cfg(not(target_arch = "wasm32"))]
fn destination_has_symlink(root_path: &str, rel_path: &str) -> bool {
    let root = std::path::Path::new(root_path);
    if let Ok(meta) = std::fs::symlink_metadata(root)
        && meta.file_type().is_symlink()
    {
        return true;
    }
    let mut cur = root.to_path_buf();
    for seg in rel_path.split('/') {
        cur.push(seg);
        if let Ok(meta) = std::fs::symlink_metadata(&cur)
            && meta.file_type().is_symlink()
        {
            return true;
        }
    }
    false
}

#[cfg(target_arch = "wasm32")]
fn destination_has_symlink(_root_path: &str, _rel_path: &str) -> bool {
    false
}

async fn apply_pulled_changes<H: Host>(
    host: &H,
    root_path: &str,
    payload: RemoteChangesPayload,
) -> Result<PullChangesRes, HostError> {
    let mut applied = Vec::new();
    for (path, content) in payload.files {
        if !is_safe_rel(&path) || destination_has_symlink(root_path, &path) {
            continue;
        }
        let req = LocalFsWriteReq {
            root: root_path.to_owned(),
            path: path.clone(),
            content,
        };
        call_void(host, services::FS_LOCAL, "write", &req).await?;
        applied.push(path);
    }
    let deleted: Vec<String> = payload
        .deleted_files
        .into_iter()
        .filter(|path| is_safe_rel(path) && !destination_has_symlink(root_path, path))
        .collect();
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
        && !path.contains('\\')
        && !path.chars().any(char::is_control)
        && !path.split('/').any(|seg| seg.is_empty() || seg == "." || seg == "..")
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
