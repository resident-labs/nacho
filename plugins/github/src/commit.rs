use std::collections::BTreeSet;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use nacho_contracts::github::GithubConfig;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::client;
use crate::host::{Host, HostError};

pub(crate) const MAX_FILE_BYTES: usize = 10 * 1024 * 1024;
pub(crate) const MAX_BATCH_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const MAX_FILES_PER_COMMIT: usize = 200;
const MAX_BASE64_LEN: usize = MAX_FILE_BYTES.div_ceil(3) * 4;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
pub(crate) enum FileEncoding {
    #[default]
    #[serde(rename = "utf-8")]
    Utf8,
    #[serde(rename = "base64")]
    Base64,
}

impl FileEncoding {
    fn as_str(self) -> &'static str {
        match self {
            Self::Utf8 => "utf-8",
            Self::Base64 => "base64",
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
pub(crate) enum FileMode {
    #[default]
    #[serde(rename = "100644")]
    Normal,
    #[serde(rename = "100755")]
    Executable,
    #[serde(rename = "120000")]
    Symlink,
}

impl FileMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "100644",
            Self::Executable => "100755",
            Self::Symlink => "120000",
        }
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct CommitFileInput {
    pub path: String,
    pub content: String,
    #[serde(default)]
    pub encoding: FileEncoding,
    #[serde(default)]
    pub mode: FileMode,
}

#[derive(Debug, Deserialize)]
pub(crate) struct CommitFilesArgs {
    pub owner: String,
    pub repo: String,
    pub branch: String,
    pub parent_sha: String,
    pub message: String,
    #[serde(default)]
    pub files: Vec<CommitFileInput>,
    #[serde(default)]
    pub deleted_paths: Vec<String>,
    #[serde(default)]
    pub create_branch: bool,
    #[serde(default)]
    pub expected_tree_sha: Option<String>,
}

pub(crate) async fn commit_files<H: Host>(
    host: &H,
    args: CommitFilesArgs,
) -> Result<Value, HostError> {
    validate_args(&args)?;
    let cfg = client::require_config(host).await?;
    let repo_prefix = format!(
        "/repos/{}/{}",
        percent_encode_segment(&args.owner),
        percent_encode_segment(&args.repo),
    );
    let base_tree = fetch_base_tree(host, &cfg, &repo_prefix, &args.parent_sha).await?;
    let entries = create_tree_entries(host, &cfg, &repo_prefix, &args).await?;
    let tree_sha = create_tree(host, &cfg, &repo_prefix, &base_tree, entries).await?;
    if let Some(expected) = args.expected_tree_sha.as_deref()
        && tree_sha != expected
    {
        return Err(HostError::new(
            "tree_mismatch",
            format!("created tree `{tree_sha}` did not match expected_tree_sha `{expected}`"),
        ));
    }
    let commit_sha = create_commit_object(host, &cfg, &repo_prefix, &args, &tree_sha).await?;
    publish_branch_ref(host, &cfg, &repo_prefix, &args, &commit_sha).await?;
    Ok(json!({
        "branch": args.branch,
        "commit_sha": commit_sha,
        "tree_sha": tree_sha,
        "parent_sha": args.parent_sha,
        "files_committed": args.files.len(),
        "files_deleted": args.deleted_paths.len(),
        "created_branch": args.create_branch,
    }))
}

fn validate_args(args: &CommitFilesArgs) -> Result<(), HostError> {
    validate_repo_segment("owner", &args.owner)?;
    validate_repo_segment("repo", &args.repo)?;
    validate_branch_name(&args.branch)?;
    validate_commit_sha(&args.parent_sha)?;
    if let Some(expected) = args.expected_tree_sha.as_deref() {
        validate_hex_sha(expected, "invalid_expected_tree_sha", "expected_tree_sha")?;
    }
    if args.message.trim().is_empty() {
        return Err(HostError::new(
            "invalid_message",
            "commit message must not be empty",
        ));
    }
    let total_entries = args.files.len().saturating_add(args.deleted_paths.len());
    if total_entries == 0 {
        return Err(HostError::new(
            "empty_commit",
            "commit must include at least one file or deleted path",
        ));
    }
    if total_entries > MAX_FILES_PER_COMMIT {
        return Err(HostError::new(
            "too_many_files",
            format!("commit has {total_entries} entries, exceeding cap of {MAX_FILES_PER_COMMIT}"),
        ));
    }
    let mut seen = BTreeSet::new();
    validate_files(&args.files, &mut seen)?;
    validate_deleted_paths(&args.deleted_paths, &mut seen)
}

pub(crate) fn validate_repo_segment(label: &str, raw: &str) -> Result<(), HostError> {
    let invalid = raw.is_empty()
        || raw == "."
        || raw == ".."
        || raw.chars().any(|ch| {
            ch.is_control() || ch.is_whitespace() || matches!(ch, '/' | '\\' | '?' | '#')
        });
    if invalid {
        return Err(HostError::new(
            "invalid_argument",
            format!("invalid {label} `{raw}`"),
        ));
    }
    Ok(())
}

pub(crate) fn validate_branch_name(raw: &str) -> Result<(), HostError> {
    let bad_chars = raw.is_empty()
        || raw.starts_with('/')
        || raw.ends_with('/')
        || raw.contains("..")
        || raw.chars().any(|ch| ch.is_control() || ch.is_whitespace());
    if bad_chars || raw.split('/').any(|seg| seg.is_empty() || seg == ".") {
        return Err(HostError::new(
            "invalid_branch",
            format!("invalid branch `{raw}`"),
        ));
    }
    Ok(())
}

fn validate_commit_sha(sha: &str) -> Result<(), HostError> {
    validate_hex_sha(sha, "invalid_parent_sha", "parent_sha")
}

pub(crate) fn validate_hex_sha(sha: &str, code: &str, field: &str) -> Result<(), HostError> {
    let valid = sha.len() == 40
        && sha
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
    if !valid {
        return Err(HostError::new(
            code,
            format!("{field} must be a 40-character lowercase hex SHA, got `{sha}`"),
        ));
    }
    Ok(())
}

fn validate_file_path(path: &str) -> Result<(), HostError> {
    if path.is_empty()
        || path.starts_with('/')
        || path.ends_with('/')
        || path.chars().any(char::is_control)
    {
        return Err(HostError::new(
            "invalid_path",
            format!("invalid relative file path `{path}`"),
        ));
    }
    for segment in path.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." || segment == ".git" {
            return Err(HostError::new(
                "invalid_path",
                format!("invalid relative file path `{path}`"),
            ));
        }
    }
    Ok(())
}

fn validate_files(
    files: &[CommitFileInput],
    seen: &mut BTreeSet<String>,
) -> Result<(), HostError> {
    let mut total_bytes: usize = 0;
    for file in files {
        validate_file_path(&file.path)?;
        if !seen.insert(file.path.clone()) {
            return Err(HostError::new(
                "duplicate_path",
                format!("duplicate file path `{}` in commit", file.path),
            ));
        }
        let raw_len = validate_file_size(file.encoding, &file.content, &file.path)?;
        total_bytes = total_bytes.saturating_add(raw_len);
        if total_bytes > MAX_BATCH_BYTES {
            return Err(HostError::new(
                "batch_too_large",
                format!("commit payload exceeds {MAX_BATCH_BYTES} byte cap"),
            ));
        }
    }
    Ok(())
}

fn validate_deleted_paths(
    deleted_paths: &[String],
    seen: &mut BTreeSet<String>,
) -> Result<(), HostError> {
    for path in deleted_paths {
        validate_file_path(path)?;
        if !seen.insert(path.clone()) {
            return Err(HostError::new(
                "duplicate_path",
                format!("duplicate or conflicting path `{path}` in commit"),
            ));
        }
    }
    Ok(())
}

fn validate_file_size(
    encoding: FileEncoding,
    content: &str,
    path: &str,
) -> Result<usize, HostError> {
    match encoding {
        FileEncoding::Utf8 => {
            if content.len() > MAX_FILE_BYTES {
                return Err(file_too_large(path));
            }
            Ok(content.len())
        }
        FileEncoding::Base64 => {
            if content.len() > MAX_BASE64_LEN {
                return Err(file_too_large(path));
            }
            let decoded = STANDARD.decode(content.as_bytes()).map_err(|error| {
                HostError::new(
                    "invalid_base64",
                    format!("invalid base64 content for `{path}`: {error}"),
                )
            })?;
            if decoded.len() > MAX_FILE_BYTES {
                return Err(file_too_large(path));
            }
            Ok(decoded.len())
        }
    }
}

fn file_too_large(path: &str) -> HostError {
    HostError::new(
        "file_too_large",
        format!("file `{path}` exceeds {MAX_FILE_BYTES} byte cap"),
    )
}

pub(crate) fn percent_encode_segment(segment: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push('%');
            out.push(char::from(HEX[usize::from(byte >> 4)]));
            out.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
    out
}

fn encode_branch_path(branch: &str) -> String {
    branch
        .split('/')
        .map(percent_encode_segment)
        .collect::<Vec<_>>()
        .join("/")
}

async fn fetch_base_tree<H: Host>(
    host: &H,
    cfg: &GithubConfig,
    repo_prefix: &str,
    parent_sha: &str,
) -> Result<String, HostError> {
    let path = format!("{repo_prefix}/git/commits/{parent_sha}");
    let res = client::request_json(host, cfg, "GET", &path, None).await?;
    require_str(
        &res["tree"]["sha"],
        "missing_tree_sha",
        "could not resolve parent commit tree SHA",
    )
}

async fn create_tree_entries<H: Host>(
    host: &H,
    cfg: &GithubConfig,
    repo_prefix: &str,
    args: &CommitFilesArgs,
) -> Result<Vec<Value>, HostError> {
    let blob_path = format!("{repo_prefix}/git/blobs");
    let mut entries = Vec::with_capacity(args.files.len() + args.deleted_paths.len());
    for file in &args.files {
        let body = json!({
            "content": file.content,
            "encoding": file.encoding.as_str(),
        });
        let blob = client::request_json(host, cfg, "POST", &blob_path, Some(&body)).await?;
        let sha = require_str(
            &blob["sha"],
            "missing_blob_sha",
            "GitHub did not return blob SHA",
        )?;
        entries.push(json!({
            "path": file.path,
            "mode": file.mode.as_str(),
            "type": "blob",
            "sha": sha,
        }));
    }
    for path in &args.deleted_paths {
        entries.push(json!({
            "path": path,
            "mode": FileMode::Normal.as_str(),
            "type": "blob",
            "sha": Value::Null,
        }));
    }
    Ok(entries)
}

async fn create_tree<H: Host>(
    host: &H,
    cfg: &GithubConfig,
    repo_prefix: &str,
    base_tree: &str,
    entries: Vec<Value>,
) -> Result<String, HostError> {
    let path = format!("{repo_prefix}/git/trees");
    let body = json!({
        "base_tree": base_tree,
        "tree": entries,
    });
    let res = client::request_json(host, cfg, "POST", &path, Some(&body)).await?;
    require_str(
        &res["sha"],
        "missing_tree_sha",
        "GitHub did not return tree SHA",
    )
}

async fn create_commit_object<H: Host>(
    host: &H,
    cfg: &GithubConfig,
    repo_prefix: &str,
    args: &CommitFilesArgs,
    tree_sha: &str,
) -> Result<String, HostError> {
    let path = format!("{repo_prefix}/git/commits");
    let body = json!({
        "message": args.message.trim(),
        "tree": tree_sha,
        "parents": [args.parent_sha],
    });
    let res = client::request_json(host, cfg, "POST", &path, Some(&body)).await?;
    require_str(
        &res["sha"],
        "missing_commit_sha",
        "GitHub did not return commit SHA",
    )
}

async fn publish_branch_ref<H: Host>(
    host: &H,
    cfg: &GithubConfig,
    repo_prefix: &str,
    args: &CommitFilesArgs,
    commit_sha: &str,
) -> Result<(), HostError> {
    if args.create_branch {
        let path = format!("{repo_prefix}/git/refs");
        let body = json!({
            "ref": format!("refs/heads/{}", args.branch),
            "sha": commit_sha,
        });
        let _ = client::request_json(host, cfg, "POST", &path, Some(&body)).await?;
    } else {
        let path = format!(
            "{repo_prefix}/git/refs/heads/{}",
            encode_branch_path(&args.branch),
        );
        let body = json!({
            "sha": commit_sha,
            "force": false,
        });
        let _ = client::request_json(host, cfg, "PATCH", &path, Some(&body)).await?;
    }
    Ok(())
}

fn require_str(value: &Value, code: &str, message: &str) -> Result<String, HostError> {
    value
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| HostError::new(code, message))
}
