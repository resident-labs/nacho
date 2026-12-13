use std::collections::BTreeMap;
use std::future::Future;

use nacho_contracts::compute::{
    ComputeCapability, ComputeEnsureReq, ComputeEnsureRes, ComputeSessionReq, ComputeState,
    ComputeTier, UnpinSessionReq,
};
use nacho_contracts::services;
use nacho_contracts::storage::{KvGetReq, KvGetRes, KvPutReq};
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes};
use nacho_contracts::workspace::{DeleteFileReq, WriteFileReq};
use nacho_kernel::{Context, Kernel, KernelError, Payload};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const CF_PROVIDER_ID: &str = "cloudflare";
pub const CF_COMPUTE_SERVICE: &str = "service.compute.cloudflare";
pub const PROMOTION_STALE_MS: u64 = 120_000;
pub const RESETTING_STALE_MS: u64 = 120_000;
const OWNER_NAMESPACE: &str = "compute_cf_owner";
const WORKSPACE_ROOT: &str = "/workspace";
const PROMOTION_WAIT_MAX_ATTEMPTS: usize = 240;
#[cfg(target_arch = "wasm32")]
const PROMOTION_WAIT_STEP_MS: u64 = 250;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceOwner {
    Vfs { reset_gen: u64 },
    Promoting { since: u64, reset_gen: u64 },
    Container { reset_gen: u64 },
    Resetting { since: u64, reset_gen: u64 },
}

impl WorkspaceOwner {
    pub fn reset_gen(self) -> u64 {
        match self {
            Self::Vfs { reset_gen }
            | Self::Promoting { reset_gen, .. }
            | Self::Container { reset_gen }
            | Self::Resetting { reset_gen, .. } => reset_gen,
        }
    }

    pub fn is_vfs(self) -> bool {
        matches!(self, Self::Vfs { .. })
    }

    pub fn is_container(self) -> bool {
        matches!(self, Self::Container { .. })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClearAdmission {
    Admitted {
        reset_gen: u64,
        since: u64,
        prior_owner: Option<WorkspaceOwner>,
    },
    Coalesced {
        reset_gen: u64,
    },
}

#[derive(Debug, Deserialize)]
struct StoredWorkspaceOwner {
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    since: u64,
    #[serde(default)]
    promoted: bool,
    #[serde(default)]
    reset_gen: u64,
}

#[cfg(target_arch = "wasm32")]
pub fn now_ms() -> u64 {
    js_sys::Date::now().max(0.0) as u64
}

#[cfg(not(target_arch = "wasm32"))]
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(not(target_arch = "wasm32"))]
struct YieldOnce(bool);

#[cfg(not(target_arch = "wasm32"))]
impl Future for YieldOnce {
    type Output = ();

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<()> {
        if self.0 {
            std::task::Poll::Ready(())
        } else {
            self.0 = true;
            cx.waker().wake_by_ref();
            std::task::Poll::Pending
        }
    }
}

#[cfg(target_arch = "wasm32")]
pub async fn promotion_poll_delay() {
    worker::Delay::from(std::time::Duration::from_millis(PROMOTION_WAIT_STEP_MS)).await;
}

#[cfg(not(target_arch = "wasm32"))]
pub async fn promotion_poll_delay() {
    YieldOnce(false).await;
}

#[derive(Debug, PartialEq, Eq)]
pub enum ComputeRoute<'a> {
    ExecWs(&'a str),
    ExportFile(&'a str),
    ImportFile(&'a str),
    ChangesExport(&'a str),
    ChangesPublished(&'a str),
    HydrateRepo(&'a str),
    HydrateProbe(&'a str),
    UnpinSession(&'a str),
    Method(&'a str, &'a str),
    NotFound,
}

pub fn classify_compute_route<'a>(method: &str, path: &'a str) -> Option<ComputeRoute<'a>> {
    let rest = path.strip_prefix("/compute/sessions/")?;
    let (session_id, tail) = rest.split_once('/')?;
    if session_id.is_empty() || tail.is_empty() {
        return Some(ComputeRoute::NotFound);
    }
    match (method, tail) {
        ("GET", "exec/ws") => Some(ComputeRoute::ExecWs(session_id)),
        ("POST", "export") => Some(ComputeRoute::ExportFile(session_id)),
        ("POST", "files/import") => Some(ComputeRoute::ImportFile(session_id)),
        ("POST", "changes/export") => Some(ComputeRoute::ChangesExport(session_id)),
        ("POST", "changes/published") => Some(ComputeRoute::ChangesPublished(session_id)),
        ("POST", "hydrate/repo") => Some(ComputeRoute::HydrateRepo(session_id)),
        ("POST", "hydrate/probe") => Some(ComputeRoute::HydrateProbe(session_id)),
        ("POST", "unpin_session") => Some(ComputeRoute::UnpinSession(session_id)),
        _ if tail.contains('/') => Some(ComputeRoute::NotFound),
        _ => Some(ComputeRoute::Method(session_id, tail)),
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct WorkerExportChangesReq {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    repo_subpath: Option<String>,
    base_tree_sha: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    base_commit_sha: Option<String>,
    expected_generation: String,
    expected_workspace_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_entries: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_file_bytes: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_total_bytes: Option<usize>,
}

#[derive(Debug, Serialize, Deserialize)]
struct WorkerMarkPublishedReq {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    repo_subpath: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    branch: Option<String>,
    snapshot_tree_sha: String,
    expected_generation: String,
    expected_workspace_id: String,
}

pub struct ValidatedChangesForward {
    pub expected_generation: String,
    pub expected_workspace_id: String,
    pub body: String,
}

pub const MAX_PROBE_BODY_BYTES: usize = 16 * 1024;
const MAX_IMPORT_BYTES: usize = 10 * 1024 * 1024;
const MAX_ENCODED_PATH_BYTES: usize = (".attachments/".len() + 128 + 1 + 200).div_ceil(3) * 4;

fn is_printable_ascii(raw: &str) -> bool {
    raw.bytes().all(|b| (0x20..=0x7e).contains(&b))
}

fn is_hex_oid(raw: &str) -> bool {
    raw.len() == 40 && raw.bytes().all(|b| b.is_ascii_hexdigit())
}

fn invalid_input_err(message: impl Into<String>) -> (u16, Value) {
    (
        400,
        json!({
            "error": "invalid_input",
            "message": message.into()
        }),
    )
}

fn validate_identity_pair(gen_raw: &str, ws_raw: &str) -> Result<(String, String), (u16, Value)> {
    let gen_id = gen_raw.trim();
    let ws_id = ws_raw.trim();
    if gen_id.is_empty()
        || ws_id.is_empty()
        || !is_printable_ascii(gen_id)
        || !is_printable_ascii(ws_id)
    {
        return Err(invalid_input_err(
            "expected_generation and expected_workspace_id must be non-empty printable ASCII",
        ));
    }
    Ok((gen_id.to_owned(), ws_id.to_owned()))
}

pub fn validate_import_headers(
    header: impl Fn(&str) -> Option<String>,
) -> Result<Vec<(&'static str, String)>, (u16, Value)> {
    let (generation, workspace) = validate_identity_pair(
        &header("x-nacho-expected-generation").unwrap_or_default(),
        &header("x-nacho-expected-workspace-id").unwrap_or_default(),
    )?;
    let path = header("x-nacho-file-path").unwrap_or_default();
    let size = header("x-nacho-file-size")
        .and_then(|s| s.parse::<usize>().ok())
        .ok_or_else(|| invalid_input_err("missing or invalid file size"))?;
    if size > MAX_IMPORT_BYTES {
        return Err((413, json!({ "error": "payload_too_large" })));
    }
    if header("content-type").as_deref() != Some("application/octet-stream")
        || path.is_empty()
        || path.len() > MAX_ENCODED_PATH_BYTES
    {
        return Err(invalid_input_err("invalid file headers"));
    }
    Ok(vec![
        ("content-type", "application/octet-stream".to_owned()),
        ("x-nacho-expected-generation", generation),
        ("x-nacho-expected-workspace-id", workspace),
        ("x-nacho-file-path", path),
        ("x-nacho-file-size", size.to_string()),
    ])
}

fn validate_oid_field(raw: &str, field: &str) -> Result<String, (u16, Value)> {
    let trimmed = raw.trim();
    if !is_hex_oid(trimmed) {
        return Err(invalid_input_err(format!(
            "{field} must be a 40-character hexadecimal Git OID"
        )));
    }
    Ok(trimmed.to_ascii_lowercase())
}

fn encode_forward<T: Serialize>(
    expected_generation: String,
    expected_workspace_id: String,
    payload: &T,
) -> Result<ValidatedChangesForward, (u16, Value)> {
    let body = serde_json::to_string(payload).map_err(|_| {
        (
            500,
            json!({ "error": "serialize_failed", "message": "failed to encode request" }),
        )
    })?;
    Ok(ValidatedChangesForward {
        expected_generation,
        expected_workspace_id,
        body,
    })
}

pub fn parse_export_changes_forward(raw: &str) -> Result<ValidatedChangesForward, (u16, Value)> {
    let req: WorkerExportChangesReq = serde_json::from_str(raw)
        .map_err(|err| invalid_input_err(format!("invalid export changes request: {err}")))?;
    let (expected_generation, expected_workspace_id) =
        validate_identity_pair(&req.expected_generation, &req.expected_workspace_id)?;
    let base_tree_sha = validate_oid_field(&req.base_tree_sha, "base_tree_sha")?;
    let base_commit_sha = match req.base_commit_sha.as_deref().map(str::trim) {
        Some(val) if !val.is_empty() => Some(validate_oid_field(val, "base_commit_sha")?),
        _ => None,
    };
    let forward = WorkerExportChangesReq {
        repo_subpath: req.repo_subpath.filter(|s| !s.is_empty()),
        base_tree_sha,
        base_commit_sha,
        expected_generation: expected_generation.clone(),
        expected_workspace_id: expected_workspace_id.clone(),
        max_entries: req.max_entries,
        max_file_bytes: req.max_file_bytes,
        max_total_bytes: req.max_total_bytes,
    };
    encode_forward(expected_generation, expected_workspace_id, &forward)
}

#[derive(Debug, Serialize, Deserialize)]
struct WorkerHydrateProbeReq {
    repo_subpath: String,
    expected_base_tree_sha: String,
    expected_generation: String,
    expected_workspace_id: String,
}

pub struct HydrateRepoHeaderInputs<'a> {
    pub content_type: Option<&'a str>,
    pub expected_generation: Option<&'a str>,
    pub expected_workspace_id: Option<&'a str>,
    pub repo_subpath: Option<&'a str>,
    pub branch: Option<&'a str>,
    pub base_commit: Option<&'a str>,
    pub expected_tree_sha: Option<&'a str>,
    pub git_user_name: Option<&'a str>,
    pub git_user_email: Option<&'a str>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ValidatedHydrateRepoHeaders {
    pub content_type: String,
    pub expected_generation: String,
    pub expected_workspace_id: String,
    pub repo_subpath: String,
    pub branch: String,
    pub base_commit: String,
    pub expected_tree_sha: String,
    pub git_user_name: Option<String>,
    pub git_user_email: Option<String>,
}

fn validate_repo_subpath(raw: &str) -> Result<String, (u16, Value)> {
    if raw.is_empty()
        || raw.len() > 4096
        || !is_printable_ascii(raw)
        || raw.starts_with('/')
        || raw.starts_with('\\')
        || raw.contains('\\')
    {
        return Err(invalid_input_err(
            "repo_subpath must be a clean ASCII workspace-relative path",
        ));
    }
    let mut segs = Vec::new();
    for seg in raw.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." || seg == ".git" {
            return Err(invalid_input_err(
                "repo_subpath must not contain empty, '.', '..', or '.git' segments",
            ));
        }
        segs.push(seg);
    }
    Ok(segs.join("/"))
}

fn validate_branch_name(raw: &str) -> Result<String, (u16, Value)> {
    let invalid_char = |ch: char| {
        ch.is_control()
            || matches!(
                ch,
                ' ' | '~' | '^' | ':' | '?' | '*' | '[' | '\\' | '\x7f'
            )
    };
    if raw.is_empty()
        || raw.len() > 255
        || !is_printable_ascii(raw)
        || raw.trim() != raw
        || raw == "HEAD"
        || raw == "@"
        || raw.starts_with('/')
        || raw.ends_with('/')
        || raw.starts_with('.')
        || raw.ends_with('.')
        || raw.contains("..")
        || raw.contains("//")
        || raw.contains("@{")
        || raw.chars().any(invalid_char)
        || raw
            .split('/')
            .any(|seg| seg.is_empty() || seg.starts_with('.') || seg.ends_with(".lock"))
    {
        return Err(invalid_input_err(
            "branch must be a valid ASCII local Git branch name",
        ));
    }
    Ok(raw.to_owned())
}

fn validate_optional_git_identity(
    raw: Option<&str>,
    field: &str,
) -> Result<Option<String>, (u16, Value)> {
    let Some(val) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if val.len() > 256 || !is_printable_ascii(val) {
        return Err(invalid_input_err(format!("{field} header is invalid")));
    }
    Ok(Some(val.to_owned()))
}

pub fn validate_hydrate_repo_headers(
    inputs: &HydrateRepoHeaderInputs<'_>,
) -> Result<ValidatedHydrateRepoHeaders, (u16, Value)> {
    let media = inputs
        .content_type
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim();
    if !media.eq_ignore_ascii_case("application/gzip")
        && !media.eq_ignore_ascii_case("application/octet-stream")
    {
        return Err(invalid_input_err(
            "content-type must be application/gzip or application/octet-stream",
        ));
    }
    let (expected_generation, expected_workspace_id) = validate_identity_pair(
        inputs.expected_generation.unwrap_or(""),
        inputs.expected_workspace_id.unwrap_or(""),
    )?;
    let repo_subpath = validate_repo_subpath(inputs.repo_subpath.unwrap_or("").trim())?;
    let branch = validate_branch_name(inputs.branch.unwrap_or("").trim())?;
    let base_commit = validate_oid_field(inputs.base_commit.unwrap_or(""), "x-nacho-base-commit")?;
    let expected_tree_sha = validate_oid_field(
        inputs.expected_tree_sha.unwrap_or(""),
        "x-nacho-expected-tree-sha",
    )?;
    let git_user_name =
        validate_optional_git_identity(inputs.git_user_name, "x-nacho-git-user-name")?;
    let git_user_email =
        validate_optional_git_identity(inputs.git_user_email, "x-nacho-git-user-email")?;
    Ok(ValidatedHydrateRepoHeaders {
        content_type: media.to_ascii_lowercase(),
        expected_generation,
        expected_workspace_id,
        repo_subpath,
        branch,
        base_commit,
        expected_tree_sha,
        git_user_name,
        git_user_email,
    })
}

pub fn parse_hydrate_probe_forward(raw: &str) -> Result<ValidatedChangesForward, (u16, Value)> {
    let req: WorkerHydrateProbeReq = serde_json::from_str(raw)
        .map_err(|err| invalid_input_err(format!("invalid hydrate probe request: {err}")))?;
    let (expected_generation, expected_workspace_id) =
        validate_identity_pair(&req.expected_generation, &req.expected_workspace_id)?;
    let repo_subpath = validate_repo_subpath(req.repo_subpath.trim())?;
    let expected_base_tree_sha =
        validate_oid_field(&req.expected_base_tree_sha, "expected_base_tree_sha")?;
    let forward = WorkerHydrateProbeReq {
        repo_subpath,
        expected_base_tree_sha,
        expected_generation: expected_generation.clone(),
        expected_workspace_id: expected_workspace_id.clone(),
    };
    encode_forward(expected_generation, expected_workspace_id, &forward)
}

pub fn parse_mark_published_forward(raw: &str) -> Result<ValidatedChangesForward, (u16, Value)> {
    let req: WorkerMarkPublishedReq = serde_json::from_str(raw)
        .map_err(|err| invalid_input_err(format!("invalid mark published request: {err}")))?;
    let (expected_generation, expected_workspace_id) =
        validate_identity_pair(&req.expected_generation, &req.expected_workspace_id)?;
    let snapshot_tree_sha = validate_oid_field(&req.snapshot_tree_sha, "snapshot_tree_sha")?;
    let forward = WorkerMarkPublishedReq {
        repo_subpath: req.repo_subpath.filter(|s| !s.is_empty()),
        branch: req.branch,
        snapshot_tree_sha,
        expected_generation: expected_generation.clone(),
        expected_workspace_id: expected_workspace_id.clone(),
    };
    encode_forward(expected_generation, expected_workspace_id, &forward)
}

pub fn should_hydrate_on_ensure(
    state: ComputeState,
    hydrated: bool,
    generation: Option<&str>,
    hydrated_generation: Option<&str>,
) -> bool {
    !(state == ComputeState::Awake
        && (hydrated || (generation.is_some() && generation == hydrated_generation)))
}

pub fn parse_workspace_owner(value: Option<Value>) -> WorkspaceOwner {
    let Some(val) = value else {
        return WorkspaceOwner::Vfs { reset_gen: 0 };
    };
    let Ok(record) = serde_json::from_value::<StoredWorkspaceOwner>(val) else {
        return WorkspaceOwner::Vfs { reset_gen: 0 };
    };
    match record.state.as_deref() {
        Some("container") => WorkspaceOwner::Container {
            reset_gen: record.reset_gen,
        },
        Some("promoting") => WorkspaceOwner::Promoting {
            since: record.since,
            reset_gen: record.reset_gen,
        },
        Some("resetting") => WorkspaceOwner::Resetting {
            since: record.since,
            reset_gen: record.reset_gen,
        },
        Some(_) => WorkspaceOwner::Vfs {
            reset_gen: record.reset_gen,
        },
        None if record.promoted => WorkspaceOwner::Container {
            reset_gen: record.reset_gen,
        },
        None => WorkspaceOwner::Vfs {
            reset_gen: record.reset_gen,
        },
    }
}

pub async fn workspace_owner(
    ctx: &Context,
    session_id: &str,
) -> Result<WorkspaceOwner, KernelError> {
    let req = KvGetReq {
        namespace: OWNER_NAMESPACE.to_owned(),
        key: session_id.to_owned(),
    };
    let out = ctx
        .call_service(services::STORAGE, "kv_get", Payload::json(&req)?)
        .await?;
    let res: KvGetRes = out.parse_json()?;
    Ok(parse_workspace_owner(res.value))
}

pub async fn workspace_owner_kernel(
    kernel: &Kernel,
    session_id: &str,
) -> Result<WorkspaceOwner, KernelError> {
    let req = KvGetReq {
        namespace: OWNER_NAMESPACE.to_owned(),
        key: session_id.to_owned(),
    };
    let out = kernel
        .call_service(services::STORAGE, "kv_get", Payload::json(&req)?)
        .await?;
    let res: KvGetRes = out.parse_json()?;
    Ok(parse_workspace_owner(res.value))
}

pub async fn set_workspace_owner(
    ctx: &Context,
    session_id: &str,
    owner: WorkspaceOwner,
) -> Result<(), KernelError> {
    let value = match owner {
        WorkspaceOwner::Vfs { reset_gen } => {
            json!({ "state": "vfs", "reset_gen": reset_gen })
        }
        WorkspaceOwner::Promoting { since, reset_gen } => {
            json!({ "state": "promoting", "since": since, "reset_gen": reset_gen })
        }
        WorkspaceOwner::Container { reset_gen } => {
            json!({ "state": "container", "reset_gen": reset_gen })
        }
        WorkspaceOwner::Resetting { since, reset_gen } => {
            json!({ "state": "resetting", "since": since, "reset_gen": reset_gen })
        }
    };
    let req = KvPutReq {
        namespace: OWNER_NAMESPACE.to_owned(),
        key: session_id.to_owned(),
        value,
    };
    let _ = ctx
        .call_service(services::STORAGE, "kv_put", Payload::json(&req)?)
        .await?;
    Ok(())
}

pub fn is_promotion_stale(since: u64) -> bool {
    now_ms().saturating_sub(since) >= PROMOTION_STALE_MS
}

pub fn is_resetting_stale(since: u64) -> bool {
    since == 0 || now_ms().saturating_sub(since) >= RESETTING_STALE_MS
}

pub async fn wait_for_promotion_settle(
    ctx: &Context,
    session_id: &str,
) -> Result<WorkspaceOwner, KernelError> {
    for _ in 0..PROMOTION_WAIT_MAX_ATTEMPTS {
        let owner = workspace_owner(ctx, session_id).await?;
        match owner {
            WorkspaceOwner::Promoting { since, .. } if !is_promotion_stale(since) => {
                promotion_poll_delay().await;
            }
            settled => return Ok(settled),
        }
    }
    workspace_owner(ctx, session_id).await
}

pub async fn wait_for_reset_settle(
    ctx: &Context,
    session_id: &str,
) -> Result<WorkspaceOwner, KernelError> {
    for _ in 0..PROMOTION_WAIT_MAX_ATTEMPTS {
        let owner = workspace_owner(ctx, session_id).await?;
        match owner {
            WorkspaceOwner::Resetting { since, .. } if !is_resetting_stale(since) => {
                promotion_poll_delay().await;
            }
            settled => return Ok(settled),
        }
    }
    workspace_owner(ctx, session_id).await
}

pub fn reset_completed(owner: WorkspaceOwner, target_gen: u64) -> bool {
    !matches!(owner, WorkspaceOwner::Resetting { .. }) && owner.reset_gen() >= target_gen
}

fn check_settled_workspace_owner(owner: WorkspaceOwner) -> Result<WorkspaceOwner, KernelError> {
    match owner {
        WorkspaceOwner::Resetting { .. } => Err(workspace_resetting_err()),
        WorkspaceOwner::Promoting { .. } => Err(promotion_in_progress_err()),
        settled => Ok(settled),
    }
}

pub async fn admit_workspace_route(
    ctx: &Context,
    session_id: &str,
) -> Result<WorkspaceOwner, KernelError> {
    let owner = match workspace_owner(ctx, session_id).await? {
        WorkspaceOwner::Resetting { .. } => wait_for_reset_settle(ctx, session_id).await?,
        WorkspaceOwner::Promoting { .. } => wait_for_promotion_settle(ctx, session_id).await?,
        other => other,
    };
    check_settled_workspace_owner(owner)
}

pub async fn admit_workspace_route_kernel(
    kernel: &Kernel,
    session_id: &str,
) -> Result<WorkspaceOwner, KernelError> {
    for _ in 0..PROMOTION_WAIT_MAX_ATTEMPTS {
        match workspace_owner_kernel(kernel, session_id).await? {
            WorkspaceOwner::Resetting { since, .. } if !is_resetting_stale(since) => {
                promotion_poll_delay().await;
            }
            WorkspaceOwner::Promoting { since, .. } if !is_promotion_stale(since) => {
                promotion_poll_delay().await;
            }
            settled => return check_settled_workspace_owner(settled),
        }
    }
    check_settled_workspace_owner(workspace_owner_kernel(kernel, session_id).await?)
}

pub async fn dispatch_session_sleep<T, F, Fut>(
    kernel: &Kernel,
    session_id: &str,
    sleep_fn: F,
) -> Result<T, KernelError>
where
    F: FnOnce(String) -> Fut,
    Fut: Future<Output = T>,
{
    validate_session_segment(session_id)?;
    let _ = admit_workspace_route_kernel(kernel, session_id).await?;
    Ok(sleep_fn(session_id.to_owned()).await)
}

pub async fn dispatch_compute_sleep<T, F, Fut>(
    ctx: &Context,
    input: Payload,
    sleep_fn: F,
) -> Result<Payload, KernelError>
where
    T: Serialize,
    F: FnOnce(String) -> Fut,
    Fut: Future<Output = Result<T, KernelError>>,
{
    let req: ComputeSessionReq = input.parse_json()?;
    let _ = admit_workspace_route(ctx, &req.session_id).await?;
    let status = sleep_fn(req.session_id).await?;
    Payload::json(&status)
}

pub async fn wait_for_clear_completion(
    ctx: &Context,
    session_id: &str,
    target_gen: u64,
) -> Result<(), KernelError> {
    let settled = wait_for_reset_settle(ctx, session_id).await?;
    if reset_completed(settled, target_gen) {
        return Ok(());
    }
    if matches!(settled, WorkspaceOwner::Resetting { .. }) {
        return Err(workspace_resetting_err());
    }
    Err(KernelError::plugin(
        "container_busy",
        "Session workspace reset failed because container was busy",
    ))
}

#[cfg(test)]
pub async fn is_session_promoted(ctx: &Context, session_id: &str) -> Result<bool, KernelError> {
    Ok(workspace_owner(ctx, session_id).await?.is_container())
}

pub async fn begin_workspace_clear(
    ctx: &Context,
    session_id: &str,
) -> Result<ClearAdmission, KernelError> {
    match workspace_owner(ctx, session_id).await? {
        WorkspaceOwner::Resetting { since, reset_gen } if !is_resetting_stale(since) => {
            Ok(ClearAdmission::Coalesced { reset_gen })
        }
        WorkspaceOwner::Resetting {
            since: prev_since,
            reset_gen,
        } => {
            let since = now_ms().max(prev_since.saturating_add(1));
            set_workspace_owner(
                ctx,
                session_id,
                WorkspaceOwner::Resetting { since, reset_gen },
            )
            .await?;
            Ok(ClearAdmission::Admitted {
                reset_gen,
                since,
                prior_owner: None,
            })
        }
        prior => {
            let next_gen = prior.reset_gen().saturating_add(1);
            let since = now_ms().max(1);
            set_workspace_owner(
                ctx,
                session_id,
                WorkspaceOwner::Resetting {
                    since,
                    reset_gen: next_gen,
                },
            )
            .await?;
            Ok(ClearAdmission::Admitted {
                reset_gen: next_gen,
                since,
                prior_owner: Some(prior),
            })
        }
    }
}

pub async fn rollback_workspace_clear_on_busy(
    ctx: &Context,
    session_id: &str,
    reserved_gen: u64,
    reserved_since: u64,
    prior_owner: Option<WorkspaceOwner>,
) -> Result<(), KernelError> {
    let Some(prior) = prior_owner else {
        return Ok(());
    };
    if matches!(
        workspace_owner(ctx, session_id).await?,
        WorkspaceOwner::Resetting { since, reset_gen }
            if since == reserved_since && reset_gen == reserved_gen
    ) {
        set_workspace_owner(ctx, session_id, prior).await?;
    }
    Ok(())
}

pub async fn finish_workspace_clear(
    ctx: &Context,
    session_id: &str,
    reserved_gen: u64,
    reserved_since: u64,
) -> Result<bool, KernelError> {
    let is_owner = matches!(
        workspace_owner(ctx, session_id).await?,
        WorkspaceOwner::Resetting { since, reset_gen }
            if since == reserved_since && reset_gen == reserved_gen
    );
    if !is_owner {
        return Ok(false);
    }
    let _ = ctx
        .call_service(
            services::WORKSPACE,
            "clear_vfs",
            Payload::json(&ComputeSessionReq {
                session_id: session_id.to_owned(),
            })?,
        )
        .await?;
    let still_owner = matches!(
        workspace_owner(ctx, session_id).await?,
        WorkspaceOwner::Resetting { since, reset_gen }
            if since == reserved_since && reset_gen == reserved_gen
    );
    if !still_owner {
        return Ok(false);
    }
    set_workspace_owner(
        ctx,
        session_id,
        WorkspaceOwner::Vfs {
            reset_gen: reserved_gen,
        },
    )
    .await?;
    Ok(true)
}

pub fn is_javascript_language(language: &str) -> bool {
    matches!(
        language.trim().to_ascii_lowercase().as_str(),
        "" | "js" | "javascript" | "ts" | "typescript" | "nacho-script"
    )
}

pub fn js_unavailable_after_promotion_err() -> KernelError {
    KernelError::plugin(
        "js_unavailable_after_promotion",
        "JavaScript code_exec is unavailable after container promotion; use run_command or /exec/ws",
    )
}

pub fn promotion_in_progress_err() -> KernelError {
    KernelError::plugin(
        "promotion_in_progress",
        "Session workspace is promoting to container; retry the request",
    )
}

pub fn workspace_reset_err() -> KernelError {
    KernelError::plugin(
        "workspace_reset",
        "Session workspace was reset during execution; retry the request",
    )
}

pub fn workspace_resetting_err() -> KernelError {
    KernelError::plugin(
        "workspace_resetting",
        "Session workspace reset is in progress; retry the request",
    )
}

pub fn plugin_error_status(code: &str) -> u16 {
    match code {
        "unknown_method" => 404,
        "invalid_request" | "invalid_arguments" | "invalid_session_id" => 400,
        "container_busy"
        | "clear_pending"
        | "checkout_uninitialized"
        | "js_unavailable_after_promotion"
        | "promotion_in_progress"
        | "workspace_reset"
        | "workspace_resetting" => 409,
        "workspace_too_large" | "snapshot_too_large" | "sizes_too_large" | "response_too_large" => {
            413
        }
        "sleep_unsupported"
        | "sleep_snapshot_failed"
        | "sandbox_start_timeout"
        | "workspace_restore_failed"
        | "workspace_lost_unexpectedly"
        | "compute_unavailable"
        | "container_unavailable" => 503,
        _ => 500,
    }
}

pub fn parse_do_error(status: u16, body: &str, default_code: &str) -> (u16, String, String) {
    if let Ok(parsed) = serde_json::from_str::<Value>(body) {
        let code = parsed
            .get("code")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(default_code)
            .to_owned();
        let message = parsed
            .get("message")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                parsed
                    .get("error")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
            })
            .unwrap_or(body)
            .to_owned();
        return (status, code, message);
    }
    let trimmed = body.trim();
    let msg = if trimmed.is_empty() {
        format!("container request failed ({status})")
    } else {
        trimmed.to_owned()
    };
    (status, default_code.to_owned(), msg)
}

pub fn parse_deployment_kind(body: &str) -> Option<&'static str> {
    let parsed: Value = serde_json::from_str(body).ok()?;
    match parsed.get("deployment").and_then(Value::as_str)? {
        "container" => Some("container"),
        "isolate_only" => Some("isolate_only"),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealthIdentity {
    pub generation: String,
    pub workspace_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnsureHealth {
    Ready(HealthIdentity),
    Unhydrated,
}

pub fn parse_ensure_health(body: &str) -> Result<EnsureHealth, String> {
    let parsed: Value = serde_json::from_str(body)
        .map_err(|err| format!("invalid container health payload: {err}"))?;
    let generation = parsed
        .get("generation")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| "container health payload missing generation".to_owned())?;
    let workspace_id = match parsed.get("workspace_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err("container health payload missing workspace_id".to_owned());
            }
            Some(trimmed.to_owned())
        }
        Some(_) => return Err("container health payload missing workspace_id".to_owned()),
    };
    if let Some(workspace_id) = workspace_id {
        return Ok(EnsureHealth::Ready(HealthIdentity {
            generation,
            workspace_id,
        }));
    }
    if parsed.get("hydrated").and_then(Value::as_bool) == Some(false) {
        return Ok(EnsureHealth::Unhydrated);
    }
    Err("container health payload missing workspace_id".to_owned())
}

pub fn parse_health_identity(body: &str) -> Result<HealthIdentity, String> {
    match parse_ensure_health(body)? {
        EnsureHealth::Ready(identity) => Ok(identity),
        EnsureHealth::Unhydrated => {
            Err("container health payload missing workspace_id".to_owned())
        }
    }
}

pub async fn ensure_container_awake<F, Fut, H, HFut>(
    already_container: bool,
    reset_gen: u64,
    mut fetch_health: F,
    hydrate_empty: H,
) -> Result<HealthIdentity, KernelError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<String, KernelError>>,
    H: FnOnce(u64) -> HFut,
    HFut: Future<Output = Result<(), KernelError>>,
{
    let first = fetch_health().await?;
    match parse_ensure_health(&first)
        .map_err(|err| KernelError::plugin("ensure_failed", err))?
    {
        EnsureHealth::Ready(identity) => Ok(identity),
        EnsureHealth::Unhydrated if already_container => {
            hydrate_empty(reset_gen).await?;
            let second = fetch_health().await?;
            parse_health_identity(&second)
                .map_err(|err| KernelError::plugin("ensure_failed", err))
        }
        EnsureHealth::Unhydrated => Err(KernelError::plugin(
            "ensure_failed",
            "container health payload missing workspace_id",
        )),
    }
}

pub async fn resolve_ensure_owner<F, Fut>(
    ctx: &Context,
    session_id: &str,
    needs_container: bool,
    recover: F,
) -> Result<WorkspaceOwner, KernelError>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<(), KernelError>>,
{
    let mut owner = workspace_owner(ctx, session_id).await?;
    if matches!(owner, WorkspaceOwner::Resetting { .. }) {
        owner = wait_for_reset_settle(ctx, session_id).await?;
        if matches!(owner, WorkspaceOwner::Resetting { .. }) {
            return Err(workspace_resetting_err());
        }
    }
    if !needs_container && matches!(owner, WorkspaceOwner::Promoting { .. }) {
        owner = wait_for_promotion_settle(ctx, session_id).await?;
        match owner {
            WorkspaceOwner::Promoting { since, .. } if is_promotion_stale(since) => {
                recover().await?;
                owner = workspace_owner(ctx, session_id).await?;
            }
            WorkspaceOwner::Promoting { .. } => {
                return Err(promotion_in_progress_err());
            }
            WorkspaceOwner::Resetting { .. } => {
                return Err(workspace_resetting_err());
            }
            WorkspaceOwner::Container { .. } | WorkspaceOwner::Vfs { .. } => {}
        }
    }
    Ok(owner)
}

pub fn provider_capabilities(has_container: bool) -> Vec<ComputeCapability> {
    let mut caps = vec![
        ComputeCapability::WorkspaceFiles,
        ComputeCapability::Shell,
        ComputeCapability::CodeExec,
        ComputeCapability::CodeExecJs,
        ComputeCapability::Hydrate,
        ComputeCapability::Changes,
    ];
    if has_container {
        caps.push(ComputeCapability::ExecStream);
        caps.push(ComputeCapability::Sleep);
    }
    caps
}

pub fn provider_container_capabilities(has_container: bool) -> Option<Vec<ComputeCapability>> {
    if has_container {
        Some(vec![
            ComputeCapability::WorkspaceFiles,
            ComputeCapability::Shell,
            ComputeCapability::CodeExec,
            ComputeCapability::Hydrate,
            ComputeCapability::Changes,
            ComputeCapability::ExecStream,
            ComputeCapability::Sleep,
        ])
    } else {
        None
    }
}

pub fn provider_tier(has_container: bool) -> ComputeTier {
    if has_container {
        ComputeTier::Container
    } else {
        ComputeTier::Isolate
    }
}

pub fn requires_container_wake(req: &ComputeEnsureReq) -> bool {
    matches!(req.min_tier, Some(ComputeTier::Container))
        || req
            .required_capabilities
            .contains(&ComputeCapability::ExecStream)
}

pub async fn ensure_session<F, Fut>(
    req: ComputeEnsureReq,
    has_container: bool,
    wake: F,
) -> Result<ComputeEnsureRes, KernelError>
where
    F: FnOnce(String) -> Fut,
    Fut: Future<Output = Result<HealthIdentity, KernelError>>,
{
    if requires_container_wake(&req) {
        if !has_container {
            return Err(KernelError::plugin(
                "compute_unavailable",
                "Cloudflare container binding is not configured",
            ));
        }
        let identity = wake(req.session_id.clone()).await?;
        let generation = identity.generation.trim();
        let workspace_id = identity.workspace_id.trim();
        if generation.is_empty() || workspace_id.is_empty() {
            return Err(KernelError::plugin(
                "ensure_failed",
                "container wake returned empty generation or workspace_id",
            ));
        }
        return Ok(ComputeEnsureRes {
            session_id: req.session_id,
            provider_id: CF_PROVIDER_ID.to_owned(),
            service: CF_COMPUTE_SERVICE.to_owned(),
            tier: ComputeTier::Container,
            generation: Some(generation.to_owned()),
            workspace_id: Some(workspace_id.to_owned()),
            capabilities: provider_container_capabilities(true)
                .unwrap_or_else(|| provider_capabilities(true)),
            detail: None,
        });
    }
    Ok(ComputeEnsureRes {
        session_id: req.session_id,
        provider_id: CF_PROVIDER_ID.to_owned(),
        service: CF_COMPUTE_SERVICE.to_owned(),
        tier: ComputeTier::Isolate,
        generation: None,
        workspace_id: None,
        capabilities: provider_capabilities(false),
        detail: None,
    })
}

pub fn validate_session_segment(session_id: &str) -> Result<(), KernelError> {
    if session_id.is_empty()
        || session_id == "."
        || session_id == ".."
        || !session_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~'))
    {
        return Err(KernelError::plugin(
            "invalid_session_id",
            "session_id must be a single ASCII unreserved path segment",
        ));
    }
    Ok(())
}

pub async fn sync_workspace_payload(
    kernel: &Kernel,
    session_id: &str,
    body: &Value,
) -> Result<(usize, bool), KernelError> {
    let owner = admit_workspace_route_kernel(kernel, session_id).await?;
    let baseline = body
        .get("baseline")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if baseline && !owner.is_vfs() {
        return Ok((0, true));
    }
    let mut count = 0_usize;
    if let Some(files) = body.get("files").and_then(Value::as_object) {
        for (path, content) in files {
            if let Some(text) = content.as_str() {
                let write = WriteFileReq {
                    session_id: session_id.to_owned(),
                    path: path.clone(),
                    content: text.to_owned(),
                };
                kernel
                    .call_service(services::WORKSPACE, "write_file", Payload::json(&write)?)
                    .await?;
                count += 1;
            }
        }
    }
    Ok((count, false))
}

pub async fn unpin_session(kernel: &Kernel, session_id: &str) -> Result<Payload, KernelError> {
    let pin_out = kernel
        .call_service(
            services::COMPUTE,
            "get_session_compute",
            Payload::json(&ComputeSessionReq {
                session_id: session_id.to_owned(),
            })?,
        )
        .await?;
    let pin_val: Value = pin_out.parse_json()?;
    let had_cf_pin = pin_val
        .get("pin")
        .and_then(|pin| pin.get("service"))
        .and_then(Value::as_str)
        == Some(CF_COMPUTE_SERVICE);
    let req = UnpinSessionReq {
        session_id: session_id.to_owned(),
    };
    let out = kernel
        .call_service(services::COMPUTE, "unpin_session", Payload::json(&req)?)
        .await?;
    if !had_cf_pin || !workspace_owner_kernel(kernel, session_id).await?.is_vfs() {
        let clear_req = ComputeSessionReq {
            session_id: session_id.to_owned(),
        };
        let _ = kernel
            .call_service(CF_COMPUTE_SERVICE, "clear", Payload::json(&clear_req)?)
            .await?;
    }
    Ok(out)
}

pub fn normalize_workspace_cwd(raw: &str) -> Result<String, String> {
    if raw.trim().is_empty() {
        return Ok(String::new());
    }
    if raw.contains('\\') {
        return Err(format!("invalid_cwd: unsupported path separator in {raw}"));
    }
    let rel_raw = if raw.starts_with('/') {
        let root_trimmed = raw.trim_end_matches('/');
        if root_trimmed == WORKSPACE_ROOT {
            ""
        } else if let Some(rest) = raw.strip_prefix("/workspace/") {
            rest
        } else {
            return Err(format!("invalid_cwd: working directory escapes workspace: {raw}"));
        }
    } else {
        raw
    };
    let mut segments = Vec::new();
    for seg in rel_raw.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(format!("invalid_cwd: working directory escapes workspace: {raw}"));
        }
        segments.push(seg);
    }
    Ok(segments.join("/"))
}

pub fn resolve_container_cwd(
    session_cwd: &str,
    requested_cwd: Option<&str>,
) -> Result<String, String> {
    match requested_cwd.filter(|path| !path.trim().is_empty()) {
        Some(raw) => normalize_workspace_cwd(raw),
        None => Ok(session_cwd.to_owned()),
    }
}

pub fn resolve_isolate_cwd(
    session_cwd: &str,
    requested_cwd: Option<&str>,
    files: &BTreeMap<String, String>,
) -> Result<String, String> {
    let Some(raw) = requested_cwd.filter(|path| !path.trim().is_empty()) else {
        return Ok(session_cwd.to_owned());
    };
    let rel = normalize_workspace_cwd(raw)?;
    if !rel.is_empty() && !crate::shell::dir_exists(files, &rel) {
        return Err(format!(
            "invalid_cwd: working directory does not exist: {raw}"
        ));
    }
    Ok(rel)
}

pub fn next_session_cwd(
    previous_cwd: &str,
    requested_cwd: Option<&str>,
    outcome_cwd: &str,
) -> String {
    if requested_cwd.is_some_and(|path| !path.trim().is_empty()) {
        previous_cwd.to_owned()
    } else {
        outcome_cwd.to_owned()
    }
}

pub async fn invoke_tool(
    ctx: &Context,
    request: &InvokeToolReq,
) -> Result<InvokeToolRes, KernelError> {
    if request.tool_name == "delete_file" {
        let path = request
            .arguments
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .ok_or_else(|| KernelError::plugin("invalid_arguments", "path is required"))?;
        let _ = ctx
            .call_service(
                services::WORKSPACE,
                "delete_file",
                Payload::json(&DeleteFileReq {
                    session_id: request.session_id.clone(),
                    path: path.to_owned(),
                })?,
            )
            .await?;
        return Ok(InvokeToolRes {
            ok: true,
            summary: format!("Deleted {path}"),
            output: String::new(),
            file_path: Some(path.to_owned()),
            additions: 0,
            deletions: 0,
            backend_used: None,
            exit_code: None,
            run_id: None,
            images: Vec::new(),
        });
    }
    nacho_compute_local::invoke_builtin_tool(ctx, request).await
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use std::collections::BTreeMap;
    use std::future::Future;
    use std::sync::{Arc, Mutex};

    use nacho_codemode::CodeModeNativePlugin;
    use nacho_contracts::exec::{ExecBackendHint, ExecRequest, ExecResult};
    use nacho_contracts::storage::{KvGetRes, KvListRes};
    use nacho_contracts::workspace::{ReadFileReq, ReadFileRes, WriteFileReq};
    use nacho_kernel::{BoxFuture, Kernel, Manifest, PluginInstance};
    use serde_json::{Value, json};

    use super::*;

    #[derive(Default)]
    struct FakeWorkspace {
        files: Mutex<BTreeMap<String, String>>,
    }

    impl PluginInstance for FakeWorkspace {
        fn describe(&self) -> Manifest {
            Manifest {
                id: "test.workspace".to_owned(),
                version: "0.1.0".to_owned(),
                provides: vec![services::WORKSPACE.to_owned()],
                requires: Vec::new(),
            }
        }

        fn mount<'a>(
            &'a self,
            ctx: Context,
            _config: Payload,
        ) -> BoxFuture<'a, Result<(), KernelError>> {
            Box::pin(async move {
                let _ = ctx.provide_service(services::WORKSPACE)?;
                Ok(())
            })
        }

        fn invoke_service<'a>(
            &'a self,
            _service: &'a str,
            method: &'a str,
            input: Payload,
        ) -> BoxFuture<'a, Result<Payload, KernelError>> {
            Box::pin(async move {
                match method {
                    "read_file" => {
                        let req: ReadFileReq = input.parse_json()?;
                        let content = self.files.lock().unwrap().get(&req.path).cloned();
                        Payload::json(&ReadFileRes { content })
                    }
                    "write_file" => {
                        let req: WriteFileReq = input.parse_json()?;
                        self.files.lock().unwrap().insert(req.path, req.content);
                        Payload::json(&Value::Null)
                    }
                    "delete_file" => {
                        let req: DeleteFileReq = input.parse_json()?;
                        self.files.lock().unwrap().remove(&req.path);
                        Payload::json(&Value::Null)
                    }
                    other => Err(KernelError::plugin("unknown_method", other)),
                }
            })
        }
    }

    struct CaptureCtx {
        ctx: Mutex<Option<Context>>,
    }

    impl PluginInstance for CaptureCtx {
        fn describe(&self) -> Manifest {
            Manifest {
                id: "test.capture".to_owned(),
                version: "0.1.0".to_owned(),
                provides: Vec::new(),
                requires: vec![services::WORKSPACE.to_owned()],
            }
        }

        fn mount<'a>(
            &'a self,
            ctx: Context,
            _config: Payload,
        ) -> BoxFuture<'a, Result<(), KernelError>> {
            Box::pin(async move {
                *self.ctx.lock().unwrap() = Some(ctx);
                Ok(())
            })
        }
    }

    fn run<F: Future>(future: F) -> F::Output {
        let mut future = std::pin::pin!(future);
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        loop {
            if let std::task::Poll::Ready(out) = future.as_mut().poll(&mut cx) {
                return out;
            }
        }
    }

    fn boot_test_ctx() -> (Arc<FakeWorkspace>, Context) {
        let kernel = Kernel::new();
        let ws = Arc::new(FakeWorkspace::default());
        let cap = Arc::new(CaptureCtx {
            ctx: Mutex::new(None),
        });
        run(kernel.register_plugin(ws.clone(), Payload::empty())).unwrap();
        run(kernel.register_plugin(cap.clone(), Payload::empty())).unwrap();
        let ctx = cap.ctx.lock().unwrap().clone().unwrap();
        (ws, ctx)
    }

    #[test]
    fn edit_file_rejects_empty_old_text_and_preserves_bytes() {
        let (ws, ctx) = boot_test_ctx();
        ws.files
            .lock()
            .unwrap()
            .insert("app.rs".to_owned(), "fn main() {}".to_owned());
        let req = InvokeToolReq {
            session_id: "s1".to_owned(),
            tool_name: "edit_file".to_owned(),
            arguments: json!({ "path": "app.rs", "old_text": "", "new_text": "x" }),
            parent_call_id: None,
        };
        let err = run(invoke_tool(&ctx, &req)).unwrap_err();
        assert!(matches!(err, KernelError::Plugin { ref code, .. } if code == "invalid_arguments"));
        assert_eq!(
            ws.files.lock().unwrap().get("app.rs").map(String::as_str),
            Some("fn main() {}")
        );
    }

    #[test]
    fn parse_do_error_preserves_sleep_and_clear_status_codes() {
        let (st, code, msg) = parse_do_error(
            409,
            r#"{"ok":false,"code":"container_busy","error":"in-flight"}"#,
            "sleep_failed",
        );
        assert_eq!(st, 409);
        assert_eq!(code, "container_busy");
        assert_eq!(msg, "in-flight");

        let (st2, code2, msg2) = parse_do_error(
            413,
            r#"{"ok":false,"code":"workspace_too_large","error":"cap exceeded"}"#,
            "sleep_failed",
        );
        assert_eq!(st2, 413);
        assert_eq!(code2, "workspace_too_large");
        assert_eq!(msg2, "cap exceeded");

        let (st3, code3, msg3) = parse_do_error(503, "raw outage", "sleep_failed");
        assert_eq!(st3, 503);
        assert_eq!(code3, "sleep_failed");
        assert_eq!(msg3, "raw outage");
    }

    #[derive(Default)]
    struct FakeStorage;

    impl PluginInstance for FakeStorage {
        fn describe(&self) -> Manifest {
            Manifest {
                id: "test.storage".to_owned(),
                version: "0.1.0".to_owned(),
                provides: vec![services::STORAGE.to_owned()],
                requires: Vec::new(),
            }
        }

        fn mount<'a>(
            &'a self,
            ctx: Context,
            _config: Payload,
        ) -> BoxFuture<'a, Result<(), KernelError>> {
            Box::pin(async move {
                let _ = ctx.provide_service(services::STORAGE)?;
                Ok(())
            })
        }

        fn invoke_service<'a>(
            &'a self,
            _service: &'a str,
            method: &'a str,
            _input: Payload,
        ) -> BoxFuture<'a, Result<Payload, KernelError>> {
            Box::pin(async move {
                match method {
                    "kv_get" => Payload::json(&KvGetRes { value: None }),
                    "kv_list" => Payload::json(&KvListRes {
                        entries: Vec::new(),
                    }),
                    "kv_put" | "kv_delete" => Payload::json(&Value::Null),
                    other => Err(KernelError::plugin("unknown_method", other)),
                }
            })
        }
    }

    #[derive(Default)]
    struct FakeExec {
        last_req: Mutex<Option<ExecRequest>>,
    }

    impl PluginInstance for FakeExec {
        fn describe(&self) -> Manifest {
            Manifest {
                id: "test.exec".to_owned(),
                version: "0.1.0".to_owned(),
                provides: vec![services::EXEC.to_owned()],
                requires: Vec::new(),
            }
        }

        fn mount<'a>(
            &'a self,
            ctx: Context,
            _config: Payload,
        ) -> BoxFuture<'a, Result<(), KernelError>> {
            Box::pin(async move {
                let _ = ctx.provide_service(services::EXEC)?;
                Ok(())
            })
        }

        fn invoke_service<'a>(
            &'a self,
            _service: &'a str,
            method: &'a str,
            input: Payload,
        ) -> BoxFuture<'a, Result<Payload, KernelError>> {
            Box::pin(async move {
                if method != "exec" {
                    return Err(KernelError::plugin("unknown_method", method));
                }
                let req: ExecRequest = input.parse_json()?;
                *self.last_req.lock().unwrap() = Some(req);
                Payload::json(&ExecResult {
                    stdout: "ok".to_owned(),
                    stderr: String::new(),
                    exit_code: 0,
                    file_changes: BTreeMap::new(),
                    deleted_files: Vec::new(),
                    backend_used: "cf-container".to_owned(),
                })
            })
        }
    }

    #[test]
    fn normalize_workspace_cwd_handles_roots_relatives_whitespace_and_rejects_escapes() {
        for root in ["", "   ", ".", "./", "/workspace", "/workspace/", "/workspace/."] {
            assert_eq!(normalize_workspace_cwd(root).unwrap(), "");
        }
        for sub in ["sub", "./sub", "sub/", "/workspace/sub", "/workspace/./sub/"] {
            assert_eq!(normalize_workspace_cwd(sub).unwrap(), "sub");
        }
        assert_eq!(normalize_workspace_cwd(" spaced ").unwrap(), " spaced ");
        assert_eq!(
            normalize_workspace_cwd("/workspace/ spaced ").unwrap(),
            " spaced "
        );
        for bad in ["../etc", "sub/../etc", "/workspace/../etc", "/etc", "a\\b"] {
            assert!(normalize_workspace_cwd(bad).is_err());
        }
        assert_eq!(
            resolve_container_cwd("old", Some("/workspace/sub")).unwrap(),
            "sub"
        );
        assert_eq!(resolve_container_cwd("old", None).unwrap(), "old");
        assert_eq!(
            next_session_cwd("old", Some("/workspace/sub"), "sub"),
            "old"
        );
        assert_eq!(next_session_cwd("old", Some("  "), "new"), "new");
        assert_eq!(next_session_cwd("old", None, "new"), "new");
    }

    fn run_isolate_shell(
        files: &BTreeMap<String, String>,
        session_cwd: &str,
        req_cwd: Option<&str>,
        code: &str,
    ) -> Result<(String, String), String> {
        let resolved = resolve_isolate_cwd(session_cwd, req_cwd, files)?;
        let req = ExecRequest {
            session_id: "s1".to_owned(),
            code: code.to_owned(),
            language: "shell".to_owned(),
            workspace_files: files.clone(),
            backend: ExecBackendHint::Isolate,
            timeout_ms: 15_000,
            cwd: req_cwd.map(str::to_owned),
            hydration: None,
        };
        let outcome = run(crate::shell::run_stateful(
            &req,
            resolved,
            BTreeMap::new(),
            false,
        ));
        let next = next_session_cwd(session_cwd, req_cwd, &outcome.cwd);
        Ok((outcome.result.stdout, next))
    }

    #[test]
    fn isolate_cwd_runs_real_shell_pwd_and_reads_relative_file_without_persisting() {
        let mut files = BTreeMap::new();
        files.insert("root.txt".to_owned(), "from-root".to_owned());
        files.insert("sub/data.txt".to_owned(), "from-sub".to_owned());

        for spec in ["sub", "./sub", "/workspace/sub"] {
            let (out, next) = run_isolate_shell(&files, "", Some(spec), "pwd && cat data.txt")
                .expect("sub cwd");
            assert_eq!(out, "/workspace/sub\nfrom-sub");
            assert_eq!(next, "");
        }

        for root in ["./", "/workspace/."] {
            let (out, next) = run_isolate_shell(&files, "sub", Some(root), "pwd && cat root.txt")
                .expect("root cwd");
            assert_eq!(out, "/workspace\nfrom-root");
            assert_eq!(next, "sub");
        }

        for missing in ["missing", "/workspace/missing", "../outside", "/etc"] {
            let err = run_isolate_shell(&files, "", Some(missing), "pwd").unwrap_err();
            assert!(err.starts_with("invalid_cwd:"));
        }

        let (follow_out, _) =
            run_isolate_shell(&files, "", None, "pwd && cat root.txt").expect("omitted cwd");
        assert_eq!(follow_out, "/workspace\nfrom-root");
    }

    #[test]
    fn isolate_write_and_remove_under_leading_space_dir_keeps_sibling_untouched() {
        let mut files = BTreeMap::new();
        files.insert(" docs/old.txt".to_owned(), "spaced-old".to_owned());
        files.insert("docs/old.txt".to_owned(), "plain-old".to_owned());

        let resolved = resolve_isolate_cwd("", Some(" docs"), &files).expect("spaced cwd");
        assert_eq!(resolved, " docs");
        let req = ExecRequest {
            session_id: "s1".to_owned(),
            code: "echo fresh > new.txt && rm old.txt".to_owned(),
            language: "shell".to_owned(),
            workspace_files: files,
            backend: ExecBackendHint::Isolate,
            timeout_ms: 15_000,
            cwd: Some(" docs".to_owned()),
            hydration: None,
        };
        let outcome = run(crate::shell::run_stateful(
            &req,
            resolved,
            BTreeMap::new(),
            false,
        ));
        assert_eq!(outcome.result.exit_code, 0);
        assert_eq!(
            outcome
                .result
                .file_changes
                .get(" docs/new.txt")
                .map(String::as_str),
            Some("fresh")
        );
        assert!(!outcome.result.file_changes.contains_key("docs/new.txt"));
        assert_eq!(outcome.result.deleted_files, vec![" docs/old.txt".to_owned()]);
    }

    #[test]
    fn invoke_tool_run_command_preserves_cwd_and_container_backend() {
        let kernel = Kernel::new();
        let exec = Arc::new(FakeExec::default());
        let cap = Arc::new(CaptureCtx {
            ctx: Mutex::new(None),
        });
        run(kernel.register_plugin(Arc::new(FakeStorage), Payload::empty())).unwrap();
        run(kernel.register_plugin(exec.clone(), Payload::empty())).unwrap();
        run(kernel.register_plugin(Arc::new(CodeModeNativePlugin::new()), Payload::empty()))
            .unwrap();
        run(kernel.register_plugin(cap.clone(), Payload::empty())).unwrap();
        let ctx = cap.ctx.lock().unwrap().clone().unwrap();

        let req = InvokeToolReq {
            session_id: "s1".to_owned(),
            tool_name: "run_command".to_owned(),
            arguments: json!({
                "command": "pwd",
                "cwd": "packages/app",
                "backend": "container"
            }),
            parent_call_id: None,
        };
        let res = run(invoke_tool(&ctx, &req)).unwrap();
        assert!(res.ok);
        assert_eq!(res.backend_used.as_deref(), Some("cf-container"));
        let sent = exec.last_req.lock().unwrap().clone().unwrap();
        assert_eq!(sent.language, "shell");
        assert_eq!(sent.cwd.as_deref(), Some("packages/app"));
        assert_eq!(sent.backend, ExecBackendHint::Container);
    }

    #[test]
    fn file_import_has_a_dedicated_route_and_forwards_only_bounded_headers() {
        let route = "/compute/sessions/s1/files/import";
        assert_eq!(
            classify_compute_route("POST", route),
            Some(ComputeRoute::ImportFile("s1"))
        );
        assert_eq!(
            classify_compute_route("GET", route),
            Some(ComputeRoute::NotFound)
        );
        let mut values = BTreeMap::from([
            ("authorization", "do-not-forward"),
            ("content-type", "application/octet-stream"),
            ("x-nacho-expected-generation", "boot-1"),
            ("x-nacho-expected-workspace-id", "ws-1"),
            ("x-nacho-file-size", "10485760"),
            ("x-nacho-file-path", "LmF0dGFjaG1lbnRzL2lkL2E"),
        ]);
        let headers = validate_import_headers(|k| values.get(k).map(ToString::to_string)).unwrap();
        assert!(!headers.iter().any(|(name, _)| *name == "authorization"));
        values.insert("x-nacho-file-size", "10485761");
        assert_eq!(
            validate_import_headers(|k| values.get(k).map(ToString::to_string))
                .unwrap_err()
                .0,
            413
        );
        values.remove("x-nacho-expected-workspace-id");
        assert_eq!(
            validate_import_headers(|k| values.get(k).map(ToString::to_string))
                .unwrap_err()
                .0,
            400
        );
    }

    #[test]
    #[allow(clippy::too_many_lines, clippy::cognitive_complexity)]
    fn worker_route_dispatch_and_typed_changes_requests_reject_malformed_inputs() {
        assert_eq!(
            classify_compute_route("POST", "/compute/sessions/s1/changes/export"),
            Some(ComputeRoute::ChangesExport("s1"))
        );
        assert_eq!(
            classify_compute_route("POST", "/compute/sessions/s1/changes/published"),
            Some(ComputeRoute::ChangesPublished("s1"))
        );
        assert_eq!(
            classify_compute_route("GET", "/compute/sessions/s1/changes/export"),
            Some(ComputeRoute::NotFound)
        );
        assert_eq!(
            classify_compute_route("POST", "/compute/sessions/s1/other/nested"),
            Some(ComputeRoute::NotFound)
        );

        let bad_subpath = parse_export_changes_forward(
            &json!({
                "repo_subpath": 123,
                "expected_generation": "boot-1",
                "expected_workspace_id": "ws-1",
                "base_tree_sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            })
            .to_string(),
        )
        .err()
        .unwrap();
        assert_eq!(bad_subpath.0, 400);
        assert_eq!(bad_subpath.1["error"], json!("invalid_input"));

        let bad_pub_subpath = parse_mark_published_forward(
            &json!({
                "repo_subpath": ["bad"],
                "expected_generation": "boot-1",
                "expected_workspace_id": "ws-1",
                "snapshot_tree_sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            })
            .to_string(),
        )
        .err()
        .unwrap();
        assert_eq!(bad_pub_subpath.0, 400);
        assert_eq!(bad_pub_subpath.1["error"], json!("invalid_input"));

        let missing_id = parse_export_changes_forward(
            &json!({
                "expected_generation": "",
                "expected_workspace_id": "ws-1",
                "base_tree_sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            })
            .to_string(),
        )
        .err()
        .unwrap();
        assert_eq!(missing_id.0, 400);

        let ok = parse_export_changes_forward(
            &json!({
                "session_id": "attacker-session",
                "repo_subpath": "owner/repo",
                "base_tree_sha": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
                "base_commit_sha": "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB",
                "expected_generation": "boot-1",
                "expected_workspace_id": "ws-1",
                "max_entries": 50,
                "max_file_bytes": 1024,
                "max_total_bytes": 4096
            })
            .to_string(),
        )
        .unwrap();
        let parsed: Value = serde_json::from_str(&ok.body).unwrap();
        assert_eq!(ok.expected_generation, "boot-1");
        assert_eq!(ok.expected_workspace_id, "ws-1");
        assert!(parsed.get("session_id").is_none());
        assert_eq!(parsed["repo_subpath"], json!("owner/repo"));
        assert_eq!(
            parsed["base_tree_sha"],
            json!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );
        assert_eq!(parsed["max_entries"], json!(50));

        let ok_pub = parse_mark_published_forward(
            &json!({
                "session_id": "attacker-session",
                "snapshot_tree_sha": "CCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC",
                "expected_generation": "boot-1",
                "expected_workspace_id": "ws-1"
            })
            .to_string(),
        )
        .unwrap();
        let parsed_pub: Value = serde_json::from_str(&ok_pub.body).unwrap();
        assert!(parsed_pub.get("session_id").is_none());
        assert_eq!(
            parsed_pub["snapshot_tree_sha"],
            json!("cccccccccccccccccccccccccccccccccccccccc")
        );
    }

    #[test]
    fn worker_hydrate_repo_and_probe_routes_and_validation() {
        assert_eq!(
            classify_compute_route("POST", "/compute/sessions/s1/hydrate/repo"),
            Some(ComputeRoute::HydrateRepo("s1"))
        );
        assert_eq!(
            classify_compute_route("POST", "/compute/sessions/s1/hydrate/probe"),
            Some(ComputeRoute::HydrateProbe("s1"))
        );
        assert_eq!(
            classify_compute_route("GET", "/compute/sessions/s1/hydrate/repo"),
            Some(ComputeRoute::NotFound)
        );

        let valid = validate_hydrate_repo_headers(&HydrateRepoHeaderInputs {
            content_type: Some("application/gzip"),
            expected_generation: Some("boot-1"),
            expected_workspace_id: Some("ws-1"),
            repo_subpath: Some("owner/repo"),
            branch: Some("feat/test"),
            base_commit: Some("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"),
            expected_tree_sha: Some("BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB"),
            git_user_name: Some("Alice"),
            git_user_email: Some("alice@example.com"),
        })
        .unwrap();
        assert_eq!(valid.repo_subpath, "owner/repo");
        assert_eq!(valid.base_commit, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        assert_eq!(
            valid.expected_tree_sha,
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
        );

        let bad_branch = validate_hydrate_repo_headers(&HydrateRepoHeaderInputs {
            content_type: Some("application/gzip"),
            expected_generation: Some("boot-1"),
            expected_workspace_id: Some("ws-1"),
            repo_subpath: Some("owner/repo"),
            branch: Some("../bad"),
            base_commit: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
            expected_tree_sha: Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
            git_user_name: None,
            git_user_email: None,
        })
        .unwrap_err();
        assert_eq!(bad_branch.0, 400);

        let probe_ok = parse_hydrate_probe_forward(
            &json!({
                "session_id": "ignored",
                "repo_subpath": "owner/repo",
                "expected_base_tree_sha": "DDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDD",
                "expected_generation": "boot-1",
                "expected_workspace_id": "ws-1"
            })
            .to_string(),
        )
        .unwrap();
        let probe_json: Value = serde_json::from_str(&probe_ok.body).unwrap();
        assert!(probe_json.get("session_id").is_none());
        assert_eq!(
            probe_json["expected_base_tree_sha"],
            json!("dddddddddddddddddddddddddddddddddddddddd")
        );
    }
}
