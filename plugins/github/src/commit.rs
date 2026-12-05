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

#[derive(Debug, Deserialize)]
pub(crate) struct CommitFileInput {
    pub path: String,
    pub content: String,
    #[serde(default)]
    pub encoding: Option<String>,
    #[serde(default)]
    pub mode: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct CommitFilesArgs {
    pub owner: String,
    pub repo: String,
    pub branch: String,
    #[serde(default)]
    pub base_branch: Option<String>,
    pub message: String,
    #[serde(default)]
    pub files: Vec<CommitFileInput>,
    #[serde(default)]
    pub deleted_paths: Vec<String>,
    #[serde(default)]
    pub force: bool,
}

struct ValidatedFile {
    path: String,
    content: String,
    encoding: &'static str,
    mode: &'static str,
}

struct ValidatedCommit {
    owner: String,
    repo: String,
    branch: String,
    base_branch: Option<String>,
    message: String,
    files: Vec<ValidatedFile>,
    deleted_paths: Vec<String>,
    force: bool,
}

pub(crate) async fn commit_files<H: Host>(
    host: &H,
    args: CommitFilesArgs,
) -> Result<Value, HostError> {
    let commit = validate_args(args)?;
    let cfg = client::require_config(host).await?;
    let (parent_sha, created_branch) = resolve_parent_ref(host, &cfg, &commit).await?;
    let base_tree = fetch_base_tree(host, &cfg, &commit, &parent_sha).await?;
    let entries = create_tree_entries(host, &cfg, &commit).await?;
    let tree_sha = create_tree(host, &cfg, &commit, &base_tree, entries).await?;
    let commit_sha = create_commit_object(host, &cfg, &commit, &tree_sha, &parent_sha).await?;
    update_branch_ref(host, &cfg, &commit, &commit_sha, created_branch).await?;
    Ok(json!({
        "branch": commit.branch,
        "commit_sha": commit_sha,
        "tree_sha": tree_sha,
        "parent_sha": parent_sha,
        "files_committed": commit.files.len(),
        "files_deleted": commit.deleted_paths.len(),
        "created_branch": created_branch,
    }))
}

fn validate_args(args: CommitFilesArgs) -> Result<ValidatedCommit, HostError> {
    let owner = validate_repo_segment("owner", &args.owner)?;
    let repo = validate_repo_segment("repo", &args.repo)?;
    let branch = validate_branch_name("branch", &args.branch)?;
    let base_branch = match args.base_branch.as_deref().map(str::trim) {
        Some(base) if !base.is_empty() => Some(validate_branch_name("base_branch", base)?),
        _ => None,
    };
    let message = args.message.trim().to_owned();
    if message.is_empty() {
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
    let files = validate_files(args.files, &mut seen)?;
    let deleted_paths = validate_deleted_paths(args.deleted_paths, &mut seen)?;
    Ok(ValidatedCommit {
        owner,
        repo,
        branch,
        base_branch,
        message,
        files,
        deleted_paths,
        force: args.force,
    })
}

fn validate_repo_segment(label: &str, raw: &str) -> Result<String, HostError> {
    let invalid = raw.is_empty()
        || raw.contains('/')
        || raw.contains("..")
        || raw
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace() || ch == '?' || ch == '#');
    if invalid {
        return Err(HostError::new(
            "invalid_argument",
            format!("invalid {label} `{raw}`"),
        ));
    }
    Ok(raw.to_owned())
}

fn validate_branch_name(label: &str, raw: &str) -> Result<String, HostError> {
    let bad_chars = raw.is_empty()
        || raw.starts_with('/')
        || raw.ends_with('/')
        || raw.contains("..")
        || raw
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace() || ch == '?' || ch == '#');
    if bad_chars || raw.split('/').any(|seg| seg.is_empty() || seg == ".") {
        return Err(HostError::new(
            "invalid_branch",
            format!("invalid {label} `{raw}`"),
        ));
    }
    Ok(raw.to_owned())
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
    files: Vec<CommitFileInput>,
    seen: &mut BTreeSet<String>,
) -> Result<Vec<ValidatedFile>, HostError> {
    let mut validated = Vec::with_capacity(files.len());
    let mut total_bytes: usize = 0;
    for file in files {
        validate_file_path(&file.path)?;
        if !seen.insert(file.path.clone()) {
            return Err(HostError::new(
                "duplicate_path",
                format!("duplicate file path `{}` in commit", file.path),
            ));
        }
        let (encoding, raw_len) =
            validate_encoding_and_size(file.encoding.as_deref(), &file.content, &file.path)?;
        total_bytes = total_bytes.saturating_add(raw_len);
        if total_bytes > MAX_BATCH_BYTES {
            return Err(HostError::new(
                "batch_too_large",
                format!("commit payload exceeds {MAX_BATCH_BYTES} byte cap"),
            ));
        }
        let mode = validate_mode(file.mode.as_deref())?;
        validated.push(ValidatedFile {
            path: file.path,
            content: file.content,
            encoding,
            mode,
        });
    }
    Ok(validated)
}

fn validate_deleted_paths(
    deleted_paths: Vec<String>,
    seen: &mut BTreeSet<String>,
) -> Result<Vec<String>, HostError> {
    let mut validated = Vec::with_capacity(deleted_paths.len());
    for path in deleted_paths {
        validate_file_path(&path)?;
        if !seen.insert(path.clone()) {
            return Err(HostError::new(
                "duplicate_path",
                format!("duplicate or conflicting path `{path}` in commit"),
            ));
        }
        validated.push(path);
    }
    Ok(validated)
}

fn validate_encoding_and_size(
    encoding: Option<&str>,
    content: &str,
    path: &str,
) -> Result<(&'static str, usize), HostError> {
    match encoding.unwrap_or("utf-8") {
        "utf-8" => {
            let raw_len = content.len();
            if raw_len > MAX_FILE_BYTES {
                return Err(file_too_large(path));
            }
            Ok(("utf-8", raw_len))
        }
        "base64" => {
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
            Ok(("base64", decoded.len()))
        }
        other => Err(HostError::new(
            "invalid_encoding",
            format!("unsupported encoding `{other}` for `{path}`"),
        )),
    }
}

fn validate_mode(mode: Option<&str>) -> Result<&'static str, HostError> {
    match mode.unwrap_or("100644") {
        "100644" => Ok("100644"),
        "100755" => Ok("100755"),
        "120000" => Ok("120000"),
        other => Err(HostError::new(
            "invalid_mode",
            format!("unsupported git file mode `{other}`"),
        )),
    }
}

fn file_too_large(path: &str) -> HostError {
    HostError::new(
        "file_too_large",
        format!("file `{path}` exceeds {MAX_FILE_BYTES} byte cap"),
    )
}

async fn resolve_parent_ref<H: Host>(
    host: &H,
    cfg: &GithubConfig,
    commit: &ValidatedCommit,
) -> Result<(String, bool), HostError> {
    let ref_path = format!(
        "/repos/{}/{}/git/ref/heads/{}",
        commit.owner, commit.repo, commit.branch
    );
    if let Some(base) = commit.base_branch.as_deref() {
        if let Some(existing) =
            client::request_json_opt(host, cfg, "GET", &ref_path, None).await?
        {
            let sha = require_str(
                &existing["object"]["sha"],
                "missing_sha",
                "could not resolve branch SHA",
            )?;
            return Ok((sha, false));
        }
        let base_path = format!(
            "/repos/{}/{}/git/ref/heads/{base}",
            commit.owner, commit.repo
        );
        let base_ref = client::request_json(host, cfg, "GET", &base_path, None).await?;
        let sha = require_str(
            &base_ref["object"]["sha"],
            "missing_sha",
            "could not resolve base branch SHA",
        )?;
        return Ok((sha, true));
    }
    let existing = client::request_json(host, cfg, "GET", &ref_path, None).await?;
    let sha = require_str(
        &existing["object"]["sha"],
        "missing_sha",
        "could not resolve branch SHA",
    )?;
    Ok((sha, false))
}

async fn fetch_base_tree<H: Host>(
    host: &H,
    cfg: &GithubConfig,
    commit: &ValidatedCommit,
    parent_sha: &str,
) -> Result<String, HostError> {
    let path = format!(
        "/repos/{}/{}/git/commits/{parent_sha}",
        commit.owner, commit.repo
    );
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
    commit: &ValidatedCommit,
) -> Result<Vec<Value>, HostError> {
    let blob_path = format!("/repos/{}/{}/git/blobs", commit.owner, commit.repo);
    let mut entries = Vec::with_capacity(commit.files.len() + commit.deleted_paths.len());
    for file in &commit.files {
        let body = json!({
            "content": file.content,
            "encoding": file.encoding,
        });
        let blob = client::request_json(host, cfg, "POST", &blob_path, Some(&body)).await?;
        let sha = require_str(
            &blob["sha"],
            "missing_blob_sha",
            "GitHub did not return blob SHA",
        )?;
        entries.push(json!({
            "path": file.path,
            "mode": file.mode,
            "type": "blob",
            "sha": sha,
        }));
    }
    for path in &commit.deleted_paths {
        entries.push(json!({
            "path": path,
            "mode": "100644",
            "type": "blob",
            "sha": Value::Null,
        }));
    }
    Ok(entries)
}

async fn create_tree<H: Host>(
    host: &H,
    cfg: &GithubConfig,
    commit: &ValidatedCommit,
    base_tree: &str,
    entries: Vec<Value>,
) -> Result<String, HostError> {
    let path = format!("/repos/{}/{}/git/trees", commit.owner, commit.repo);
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
    commit: &ValidatedCommit,
    tree_sha: &str,
    parent_sha: &str,
) -> Result<String, HostError> {
    let path = format!("/repos/{}/{}/git/commits", commit.owner, commit.repo);
    let body = json!({
        "message": commit.message,
        "tree": tree_sha,
        "parents": [parent_sha],
    });
    let res = client::request_json(host, cfg, "POST", &path, Some(&body)).await?;
    require_str(
        &res["sha"],
        "missing_commit_sha",
        "GitHub did not return commit SHA",
    )
}

async fn update_branch_ref<H: Host>(
    host: &H,
    cfg: &GithubConfig,
    commit: &ValidatedCommit,
    commit_sha: &str,
    created_branch: bool,
) -> Result<(), HostError> {
    if created_branch {
        let path = format!("/repos/{}/{}/git/refs", commit.owner, commit.repo);
        let body = json!({
            "ref": format!("refs/heads/{}", commit.branch),
            "sha": commit_sha,
        });
        let _ = client::request_json(host, cfg, "POST", &path, Some(&body)).await?;
    } else {
        let path = format!(
            "/repos/{}/{}/git/refs/heads/{}",
            commit.owner, commit.repo, commit.branch
        );
        let body = json!({
            "sha": commit_sha,
            "force": commit.force,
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
