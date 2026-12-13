use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use futures_util::Stream;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::io::{AsyncRead, ReadBuf};

use crate::api::CloudflareConfig;
use crate::compute_proxy;
use crate::export_changes::{
    is_lower_hex_oid, read_error_bounded, read_response_bounded, validate_identity, validate_oid,
    validate_session_segment,
};
use crate::stream_exec::{StreamExecError, parse_export_http_error, validate_rel_path};

pub const MAX_HYDRATE_ARCHIVE_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_HYDRATE_RESPONSE_BYTES: usize = 64 * 1024;
const MAX_BRANCH_BYTES: usize = 255;
const MAX_IDENTITY_FIELD_BYTES: usize = 256;
const UPLOAD_CHUNK_BYTES: usize = 64 * 1024;
const HTTP_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HydrateRepoReq {
    pub session_id: String,
    pub repo_subpath: String,
    pub branch: String,
    pub base_commit: String,
    pub expected_tree_sha: String,
    pub expected_generation: String,
    pub expected_workspace_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_user_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_user_email: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HydrateRepoStatus {
    Hydrated,
    AlreadyPresent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HydrateRepoRes {
    pub status: HydrateRepoStatus,
    pub generation: String,
    pub workspace_id: String,
    pub repo_subpath: String,
    pub branch: String,
    pub head_sha: String,
    pub tree_sha: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProbeRepoReq {
    pub session_id: String,
    pub repo_subpath: String,
    pub expected_base_tree_sha: String,
    pub expected_generation: String,
    pub expected_workspace_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CheckoutProbeState {
    Absent,
    PlainCheckout {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        head_sha: Option<String>,
        has_expected_tree: bool,
    },
    Unsupported {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeRepoRes {
    pub generation: String,
    pub workspace_id: String,
    pub state: CheckoutProbeState,
}

struct ValidatedHydrateReq {
    repo_subpath: String,
    branch: String,
    base_commit: String,
    expected_tree_sha: String,
    expected_generation: String,
    expected_workspace_id: String,
    git_user_name: Option<String>,
    git_user_email: Option<String>,
}

struct StreamState {
    exceeded_cap: AtomicBool,
    empty_eof: AtomicBool,
}

struct BoundedArchiveStream<R> {
    reader: R,
    max_bytes: usize,
    total_read: usize,
    done: bool,
    state: Arc<StreamState>,
}

impl<R: AsyncRead + Unpin> Stream for BoundedArchiveStream<R> {
    type Item = Result<Vec<u8>, io::Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.done {
            return Poll::Ready(None);
        }
        let mut buf = vec![0_u8; UPLOAD_CHUNK_BYTES];
        let mut read_buf = ReadBuf::new(&mut buf);
        match Pin::new(&mut this.reader).poll_read(cx, &mut read_buf) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(err)) => {
                this.done = true;
                Poll::Ready(Some(Err(err)))
            }
            Poll::Ready(Ok(())) => {
                let n = read_buf.filled().len();
                if n == 0 {
                    this.done = true;
                    if this.total_read == 0 {
                        this.state.empty_eof.store(true, Ordering::Relaxed);
                        return Poll::Ready(Some(Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "archive stream must not be empty",
                        ))));
                    }
                    return Poll::Ready(None);
                }
                this.total_read = this.total_read.saturating_add(n);
                if this.total_read > this.max_bytes {
                    this.done = true;
                    this.state.exceeded_cap.store(true, Ordering::Relaxed);
                    return Poll::Ready(Some(Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "archive stream exceeds 32 MiB limit",
                    ))));
                }
                buf.truncate(n);
                Poll::Ready(Some(Ok(buf)))
            }
        }
    }
}

fn is_printable_ascii(raw: &str) -> bool {
    raw.bytes().all(|b| (0x20..=0x7e).contains(&b))
}

pub(crate) fn validate_ascii_identity<'a>(
    expected_gen: &'a str,
    expected_ws: &'a str,
) -> Result<(&'a str, &'a str), StreamExecError> {
    let (gen_id, ws_id) = validate_identity(expected_gen, expected_ws)?;
    if !is_printable_ascii(gen_id) || !is_printable_ascii(ws_id) {
        return Err(StreamExecError::new(
            "invalid_input",
            "expected_generation and expected_workspace_id must be printable ASCII",
        ));
    }
    Ok((gen_id, ws_id))
}

fn validate_repo_subpath(raw: &str) -> Result<String, StreamExecError> {
    if !is_printable_ascii(raw) {
        return Err(StreamExecError::new(
            "invalid_path",
            "repo_subpath must contain printable ASCII only",
        ));
    }
    validate_rel_path(raw)?;
    if raw.split('/').any(|seg| seg == ".git") {
        return Err(StreamExecError::new(
            "invalid_path",
            "repo_subpath must not contain .git",
        ));
    }
    Ok(raw.to_owned())
}

fn validate_branch_name(raw: &str) -> Result<String, StreamExecError> {
    let invalid_char = |ch: char| {
        ch.is_control()
            || matches!(
                ch,
                ' ' | '~' | '^' | ':' | '?' | '*' | '[' | '\\' | '\x7f'
            )
    };
    if raw.is_empty()
        || raw.len() > MAX_BRANCH_BYTES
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
        return Err(StreamExecError::new(
            "invalid_input",
            "branch must be a valid ASCII local Git branch name",
        ));
    }
    Ok(raw.to_owned())
}

fn validate_optional_git_field(
    raw: Option<&str>,
    field: &str,
) -> Result<Option<String>, StreamExecError> {
    let Some(val) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if val.len() > MAX_IDENTITY_FIELD_BYTES || !is_printable_ascii(val) {
        return Err(StreamExecError::new(
            "invalid_input",
            format!("{field} must be printable ASCII within maximum length"),
        ));
    }
    Ok(Some(val.to_owned()))
}

fn validate_hydrate_req(req: &HydrateRepoReq) -> Result<ValidatedHydrateReq, StreamExecError> {
    validate_session_segment(&req.session_id)?;
    let (expected_gen, expected_ws) =
        validate_ascii_identity(&req.expected_generation, &req.expected_workspace_id)?;
    let repo_subpath = validate_repo_subpath(&req.repo_subpath)?;
    let branch = validate_branch_name(&req.branch)?;
    let base_commit = validate_oid(&req.base_commit, "base_commit")?;
    let expected_tree_sha = validate_oid(&req.expected_tree_sha, "expected_tree_sha")?;
    let git_user_name = validate_optional_git_field(req.git_user_name.as_deref(), "git_user_name")?;
    let git_user_email =
        validate_optional_git_field(req.git_user_email.as_deref(), "git_user_email")?;
    Ok(ValidatedHydrateReq {
        repo_subpath,
        branch,
        base_commit,
        expected_tree_sha,
        expected_generation: expected_gen.to_owned(),
        expected_workspace_id: expected_ws.to_owned(),
        git_user_name,
        git_user_email,
    })
}

pub(crate) async fn hydrate_repo_direct<R>(
    config: &CloudflareConfig,
    req: &HydrateRepoReq,
    archive: R,
) -> Result<HydrateRepoRes, StreamExecError>
where
    R: AsyncRead + Send + Unpin + 'static,
{
    let valid = validate_hydrate_req(req)?;
    let url = compute_proxy::compute_endpoint(config, &req.session_id, "hydrate/repo");
    let raw = post_archive_streaming(config, &url, &valid, archive).await?;
    let parsed: HydrateRepoRes = serde_json::from_slice(&raw)
        .map_err(|err| StreamExecError::new("cloudflare_decode", err.to_string()))?;
    validate_hydrate_response(&parsed, &valid)?;
    Ok(parsed)
}

pub(crate) async fn probe_repo_direct(
    config: &CloudflareConfig,
    req: &ProbeRepoReq,
) -> Result<ProbeRepoRes, StreamExecError> {
    validate_session_segment(&req.session_id)?;
    let (expected_gen, expected_ws) =
        validate_ascii_identity(&req.expected_generation, &req.expected_workspace_id)?;
    let repo_subpath = validate_repo_subpath(&req.repo_subpath)?;
    let expected_base_tree_sha =
        validate_oid(&req.expected_base_tree_sha, "expected_base_tree_sha")?;
    let mut map = Map::new();
    map.insert("repo_subpath".to_owned(), Value::String(repo_subpath));
    map.insert(
        "expected_base_tree_sha".to_owned(),
        Value::String(expected_base_tree_sha),
    );
    map.insert(
        "expected_generation".to_owned(),
        Value::String(expected_gen.to_owned()),
    );
    map.insert(
        "expected_workspace_id".to_owned(),
        Value::String(expected_ws.to_owned()),
    );
    let url = compute_proxy::compute_endpoint(config, &req.session_id, "hydrate/probe");
    let raw = post_json_bounded(config, &url, Value::Object(map)).await?;
    let parsed: ProbeRepoRes = serde_json::from_slice(&raw)
        .map_err(|err| StreamExecError::new("cloudflare_decode", err.to_string()))?;
    validate_probe_response(&parsed, expected_gen, expected_ws)?;
    Ok(parsed)
}

pub(crate) fn build_no_redirect_client() -> Result<reqwest::Client, StreamExecError> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(HTTP_TIMEOUT)
        .build()
        .map_err(|err| StreamExecError::new("cloudflare_http", err.to_string()))
}

async fn post_archive_streaming<R>(
    config: &CloudflareConfig,
    url: &str,
    valid: &ValidatedHydrateReq,
    archive: R,
) -> Result<Vec<u8>, StreamExecError>
where
    R: AsyncRead + Send + Unpin + 'static,
{
    let client = build_no_redirect_client()?;
    let stream_state = Arc::new(StreamState {
        exceeded_cap: AtomicBool::new(false),
        empty_eof: AtomicBool::new(false),
    });
    let body_stream = BoundedArchiveStream {
        reader: archive,
        max_bytes: MAX_HYDRATE_ARCHIVE_BYTES,
        total_read: 0,
        done: false,
        state: Arc::clone(&stream_state),
    };
    let mut builder = client
        .post(url)
        .header("content-type", "application/gzip")
        .header("x-nacho-expected-generation", &valid.expected_generation)
        .header("x-nacho-expected-workspace-id", &valid.expected_workspace_id)
        .header("x-nacho-repo-subpath", &valid.repo_subpath)
        .header("x-nacho-branch", &valid.branch)
        .header("x-nacho-base-commit", &valid.base_commit)
        .header("x-nacho-expected-tree-sha", &valid.expected_tree_sha)
        .body(reqwest::Body::wrap_stream(body_stream));
    if let Some(ref name) = valid.git_user_name {
        builder = builder.header("x-nacho-git-user-name", name);
    }
    if let Some(ref email) = valid.git_user_email {
        builder = builder.header("x-nacho-git-user-email", email);
    }
    if let Some(token) = config.api_token.as_deref().filter(|t| !t.trim().is_empty()) {
        builder = builder.bearer_auth(token);
    }
    let resp = builder.send().await.map_err(|err| {
        if stream_state.exceeded_cap.load(Ordering::Relaxed) {
            StreamExecError::new("payload_too_large", "archive stream exceeds 32 MiB limit")
        } else if stream_state.empty_eof.load(Ordering::Relaxed) {
            StreamExecError::new("invalid_input", "archive stream must not be empty")
        } else {
            StreamExecError::new("cloudflare_http", err.to_string())
        }
    })?;
    read_checked_response(url, resp).await
}

async fn post_json_bounded(
    config: &CloudflareConfig,
    url: &str,
    body: Value,
) -> Result<Vec<u8>, StreamExecError> {
    let client = build_no_redirect_client()?;
    let mut builder = client
        .post(url)
        .header("content-type", "application/json")
        .body(body.to_string());
    if let Some(token) = config.api_token.as_deref().filter(|t| !t.trim().is_empty()) {
        builder = builder.bearer_auth(token);
    }
    let resp = builder
        .send()
        .await
        .map_err(|err| StreamExecError::new("cloudflare_http", err.to_string()))?;
    read_checked_response(url, resp).await
}

pub(crate) async fn read_checked_response(
    url: &str,
    resp: reqwest::Response,
) -> Result<Vec<u8>, StreamExecError> {
    let status = resp.status();
    if status.is_redirection() {
        return Err(StreamExecError::new(
            "cloudflare_http",
            format!("unexpected HTTP redirect ({}) from {url}", status.as_u16()),
        ));
    }
    if !status.is_success() {
        let code = status.as_u16();
        let err_bytes = read_error_bounded(resp, MAX_HYDRATE_RESPONSE_BYTES).await;
        let err_text = String::from_utf8_lossy(&err_bytes);
        return Err(parse_export_http_error(url, code, &err_text));
    }
    read_response_bounded(resp, MAX_HYDRATE_RESPONSE_BYTES).await
}

fn validate_hydrate_response(
    parsed: &HydrateRepoRes,
    valid: &ValidatedHydrateReq,
) -> Result<(), StreamExecError> {
    if parsed.generation != valid.expected_generation {
        return Err(StreamExecError::new(
            "sandbox_generation_changed",
            "hydrate response generation does not match expected generation",
        ));
    }
    if parsed.workspace_id != valid.expected_workspace_id {
        return Err(StreamExecError::new(
            "workspace_mismatch",
            "hydrate response workspace_id does not match expected workspace_id",
        ));
    }
    if parsed.repo_subpath != valid.repo_subpath {
        return Err(StreamExecError::new(
            "cloudflare_decode",
            "hydrate response repo_subpath does not match requested repo_subpath",
        ));
    }
    if parsed.branch.trim().is_empty() {
        return Err(StreamExecError::new(
            "cloudflare_decode",
            "hydrate response branch must not be empty",
        ));
    }
    if parsed.status == HydrateRepoStatus::Hydrated && parsed.branch != valid.branch {
        return Err(StreamExecError::new(
            "cloudflare_decode",
            "hydrate response branch does not match requested branch",
        ));
    }
    if !is_lower_hex_oid(&parsed.head_sha) || !is_lower_hex_oid(&parsed.tree_sha) {
        return Err(StreamExecError::new(
            "cloudflare_decode",
            "hydrate response head_sha and tree_sha must be 40-character lowercase hex OIDs",
        ));
    }
    if parsed.status == HydrateRepoStatus::Hydrated && parsed.tree_sha != valid.expected_tree_sha {
        return Err(StreamExecError::new(
            "tree_mismatch",
            "hydrate response tree_sha does not match expected_tree_sha",
        ));
    }
    Ok(())
}

fn validate_probe_response(
    parsed: &ProbeRepoRes,
    expected_gen: &str,
    expected_ws: &str,
) -> Result<(), StreamExecError> {
    if parsed.generation != expected_gen {
        return Err(StreamExecError::new(
            "sandbox_generation_changed",
            "probe response generation does not match expected generation",
        ));
    }
    if parsed.workspace_id != expected_ws {
        return Err(StreamExecError::new(
            "workspace_mismatch",
            "probe response workspace_id does not match expected workspace_id",
        ));
    }
    if let CheckoutProbeState::PlainCheckout {
        head_sha: Some(ref sha),
        ..
    } = parsed.state
        && !is_lower_hex_oid(sha)
    {
        return Err(StreamExecError::new(
            "cloudflare_decode",
            "probe response head_sha must be a 40-character lowercase hex OID",
        ));
    }
    Ok(())
}
