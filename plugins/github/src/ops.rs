use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use nacho_contracts::github::GithubStatusRes;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::client;
use crate::commit;
use crate::host::{Host, HostError};

#[derive(Debug, Deserialize)]
pub(crate) struct CreateRepoArgs {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default = "default_true")]
    pub private: bool,
    #[serde(default)]
    pub auto_init: bool,
}

#[derive(Debug, Deserialize)]
pub(crate) struct CreateBranchArgs {
    pub owner: String,
    pub repo: String,
    pub branch: String,
    #[serde(default = "default_main")]
    pub from_branch: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ReadBranchArgs {
    pub owner: String,
    pub repo: String,
    #[serde(default)]
    pub branch: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct GetFileArgs {
    pub owner: String,
    pub repo: String,
    pub path: String,
    #[serde(default)]
    pub ref_name: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct PutFileArgs {
    pub owner: String,
    pub repo: String,
    pub path: String,
    pub content: String,
    pub message: String,
    #[serde(default)]
    pub branch: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct CreatePrArgs {
    pub owner: String,
    pub repo: String,
    pub title: String,
    pub head: String,
    #[serde(default = "default_main")]
    pub base: String,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub draft: bool,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ListPrsArgs {
    pub owner: String,
    pub repo: String,
    #[serde(default = "default_open")]
    pub state: String,
    #[serde(default)]
    pub page: Option<u32>,
    #[serde(default)]
    pub per_page: Option<u32>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct RepoNumberArgs {
    pub owner: String,
    pub repo: String,
    pub number: u64,
}

#[derive(Debug, Deserialize)]
pub(crate) struct MergePrArgs {
    pub owner: String,
    pub repo: String,
    pub number: u64,
    #[serde(default = "default_squash")]
    pub method: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct CreateIssueArgs {
    pub owner: String,
    pub repo: String,
    pub title: String,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub labels: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ListIssuesArgs {
    pub owner: String,
    pub repo: String,
    #[serde(default = "default_open")]
    pub state: String,
    #[serde(default)]
    pub page: Option<u32>,
    #[serde(default)]
    pub per_page: Option<u32>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct CommentIssueArgs {
    pub owner: String,
    pub repo: String,
    pub number: u64,
    pub body: String,
}

fn default_true() -> bool {
    true
}

fn default_main() -> String {
    "main".to_owned()
}

fn default_open() -> String {
    "open".to_owned()
}

fn default_squash() -> String {
    "squash".to_owned()
}

pub(crate) async fn whoami<H: Host>(host: &H) -> Result<GithubStatusRes, HostError> {
    let cfg = client::require_config(host).await?;
    Ok(client::status_from_config(Some(&cfg)))
}

pub(crate) async fn create_repo<H: Host>(
    host: &H,
    args: CreateRepoArgs,
) -> Result<Value, HostError> {
    let cfg = client::require_config(host).await?;
    let body = json!({
        "name": args.name.trim(),
        "description": args.description.unwrap_or_default(),
        "private": args.private,
        "auto_init": args.auto_init,
    });
    let res = client::request_json(host, &cfg, "POST", "/user/repos", Some(&body)).await?;
    Ok(json!({
        "full_name": res["full_name"],
        "html_url": res["html_url"],
        "clone_url": res["clone_url"],
        "private": res["private"],
        "default_branch": res["default_branch"],
    }))
}

pub(crate) async fn create_branch<H: Host>(
    host: &H,
    args: CreateBranchArgs,
) -> Result<Value, HostError> {
    let prefix = repo_prefix(&args.owner, &args.repo)?;
    validate_ref_name("from_branch", &args.from_branch)?;
    if args.branch.trim().is_empty() {
        return Err(HostError::new("invalid_argument", "branch is required"));
    }
    let cfg = client::require_config(host).await?;
    let ref_path = format!(
        "{prefix}/git/ref/heads/{}",
        encode_path_segments(&args.from_branch),
    );
    let base_ref = client::request_json(host, &cfg, "GET", &ref_path, None).await?;
    let sha = base_ref["object"]["sha"]
        .as_str()
        .ok_or_else(|| HostError::new("missing_sha", "could not resolve base branch SHA"))?;
    let create_path = format!("{prefix}/git/refs");
    let body = json!({
        "ref": format!("refs/heads/{}", args.branch),
        "sha": sha,
    });
    let created = client::request_json(host, &cfg, "POST", &create_path, Some(&body)).await?;
    Ok(json!({
        "branch": args.branch,
        "sha": created["object"]["sha"],
        "ref": created["ref"],
    }))
}

pub(crate) async fn read_branch<H: Host>(
    host: &H,
    args: ReadBranchArgs,
) -> Result<Value, HostError> {
    let prefix = repo_prefix(&args.owner, &args.repo)?;
    let cfg = client::require_config(host).await?;
    let branch = match args.branch.as_deref().map(str::trim).filter(|b| !b.is_empty()) {
        Some(branch) => {
            validate_ref_name("branch", branch)?;
            branch.to_owned()
        }
        None => {
            let repo_info = client::request_json(host, &cfg, "GET", &prefix, None).await?;
            let default_branch = repo_info["default_branch"]
                .as_str()
                .map(str::trim)
                .filter(|b| !b.is_empty())
                .ok_or_else(|| {
                    HostError::new("missing_default_branch", "could not resolve default branch")
                })?;
            validate_ref_name("branch", default_branch)?;
            default_branch.to_owned()
        }
    };
    let ref_path = format!("{prefix}/git/ref/heads/{}", encode_path_segments(&branch));
    let head_ref = client::request_json(host, &cfg, "GET", &ref_path, None).await?;
    let commit_sha = head_ref["object"]["sha"]
        .as_str()
        .filter(|sha| is_hex_sha(sha))
        .ok_or_else(|| HostError::new("missing_sha", "could not resolve branch head SHA"))?;
    let commit_path = format!("{prefix}/git/commits/{commit_sha}");
    let commit_obj = client::request_json(host, &cfg, "GET", &commit_path, None).await?;
    let tree_sha = commit_obj["tree"]["sha"]
        .as_str()
        .filter(|sha| is_hex_sha(sha))
        .ok_or_else(|| HostError::new("missing_tree_sha", "could not resolve commit tree SHA"))?;
    let parents: Vec<String> = commit_obj["parents"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|p| p["sha"].as_str().filter(|sha| is_hex_sha(sha)))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    Ok(json!({
        "branch": branch,
        "commit_sha": commit_sha,
        "tree_sha": tree_sha,
        "parents": parents,
    }))
}

fn is_hex_sha(sha: &str) -> bool {
    sha.len() == 40
        && sha
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

pub(crate) async fn get_file<H: Host>(host: &H, args: GetFileArgs) -> Result<Value, HostError> {
    let prefix = repo_prefix(&args.owner, &args.repo)?;
    let encoded_path = validate_and_encode_file_path(&args.path)?;
    let encoded_ref = match args.ref_name.as_deref().filter(|v| !v.is_empty()) {
        Some(reference) => {
            validate_ref_name("ref_name", reference)?;
            Some(commit::percent_encode_segment(reference))
        }
        None => None,
    };
    let cfg = client::require_config(host).await?;
    let path = match encoded_ref {
        Some(reference) => format!("{prefix}/contents/{encoded_path}?ref={reference}"),
        None => format!("{prefix}/contents/{encoded_path}"),
    };
    let res = client::request_json(host, &cfg, "GET", &path, None).await?;
    let encoded = res["content"]
        .as_str()
        .unwrap_or_default()
        .replace('\n', "");
    let decoded = STANDARD
        .decode(encoded.as_bytes())
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .unwrap_or_default();
    Ok(json!({
        "path": res["path"],
        "sha": res["sha"],
        "content": decoded,
    }))
}

pub(crate) async fn put_file<H: Host>(host: &H, args: PutFileArgs) -> Result<Value, HostError> {
    let prefix = repo_prefix(&args.owner, &args.repo)?;
    let encoded_path = validate_and_encode_file_path(&args.path)?;
    let branch = args.branch.filter(|v| !v.is_empty());
    let encoded_branch = match branch.as_deref() {
        Some(name) => {
            validate_ref_name("branch", name)?;
            Some(commit::percent_encode_segment(name))
        }
        None => None,
    };
    let cfg = client::require_config(host).await?;
    let put_path = format!("{prefix}/contents/{encoded_path}");
    let get_path = match encoded_branch {
        Some(ref_val) => format!("{put_path}?ref={ref_val}"),
        None => put_path.clone(),
    };
    let existing_sha = client::request_json(host, &cfg, "GET", &get_path, None)
        .await
        .ok()
        .and_then(|val| val.get("sha").and_then(Value::as_str).map(str::to_owned));
    let mut body = json!({
        "message": args.message,
        "content": STANDARD.encode(args.content.as_bytes()),
    });
    if let Some(branch) = branch {
        body["branch"] = json!(branch);
    }
    if let Some(sha) = existing_sha {
        body["sha"] = json!(sha);
    }
    let res = client::request_json(host, &cfg, "PUT", &put_path, Some(&body)).await?;
    Ok(json!({
        "path": res["content"]["path"],
        "sha": res["content"]["sha"],
        "commit_sha": res["commit"]["sha"],
    }))
}

pub(crate) async fn create_pr<H: Host>(host: &H, args: CreatePrArgs) -> Result<Value, HostError> {
    let prefix = repo_prefix(&args.owner, &args.repo)?;
    let cfg = client::require_config(host).await?;
    let path = format!("{prefix}/pulls");
    let body = json!({
        "title": args.title,
        "head": args.head,
        "base": args.base,
        "body": args.body.unwrap_or_default(),
        "draft": args.draft,
    });
    let res = client::request_json(host, &cfg, "POST", &path, Some(&body)).await?;
    Ok(pr_summary(&res))
}

pub(crate) async fn list_prs<H: Host>(host: &H, args: ListPrsArgs) -> Result<Value, HostError> {
    let prefix = repo_prefix(&args.owner, &args.repo)?;
    let state = validate_state(&args.state)?;
    let (page, per_page) = resolve_pagination(args.page, args.per_page)?;
    let cfg = client::require_config(host).await?;
    let path = format!("{prefix}/pulls?state={state}&per_page={per_page}&page={page}");
    let res = client::request_json(host, &cfg, "GET", &path, None).await?;
    let raw = res.as_array();
    let raw_count = raw.map_or(0, Vec::len);
    let items: Vec<Value> = raw
        .map(|arr| arr.iter().map(pr_summary).collect())
        .unwrap_or_default();
    Ok(json!({
        "pull_requests": items,
        "page": page,
        "per_page": per_page,
        "has_more": raw_count >= per_page as usize,
    }))
}

pub(crate) async fn read_pr<H: Host>(host: &H, args: RepoNumberArgs) -> Result<Value, HostError> {
    let prefix = repo_prefix(&args.owner, &args.repo)?;
    validate_positive_number(args.number)?;
    let cfg = client::require_config(host).await?;
    let path = format!("{prefix}/pulls/{}", args.number);
    let pr = client::request_json(host, &cfg, "GET", &path, None).await?;
    let sha = pr["head"]["sha"].as_str().unwrap_or_default();
    let checks = if sha.is_empty() {
        Value::Null
    } else {
        let check_path = format!(
            "{prefix}/commits/{}/check-runs",
            commit::percent_encode_segment(sha),
        );
        client::request_json(host, &cfg, "GET", &check_path, None)
            .await
            .unwrap_or(Value::Null)
    };
    let mut summary = pr_summary(&pr);
    summary["body"] = pr["body"].clone();
    summary["mergeable"] = pr["mergeable"].clone();
    summary["additions"] = pr["additions"].clone();
    summary["deletions"] = pr["deletions"].clone();
    summary["changed_files"] = pr["changed_files"].clone();
    summary["check_runs"] = checks["check_runs"].clone();
    Ok(summary)
}

pub(crate) async fn merge_pr<H: Host>(host: &H, args: MergePrArgs) -> Result<Value, HostError> {
    let prefix = repo_prefix(&args.owner, &args.repo)?;
    validate_positive_number(args.number)?;
    let cfg = client::require_config(host).await?;
    let path = format!("{prefix}/pulls/{}/merge", args.number);
    let body = json!({ "merge_method": args.method });
    let res = client::request_json(host, &cfg, "PUT", &path, Some(&body)).await?;
    Ok(json!({
        "merged": res["merged"],
        "sha": res["sha"],
        "message": res["message"],
    }))
}

pub(crate) async fn create_issue<H: Host>(
    host: &H,
    args: CreateIssueArgs,
) -> Result<Value, HostError> {
    let prefix = repo_prefix(&args.owner, &args.repo)?;
    let cfg = client::require_config(host).await?;
    let path = format!("{prefix}/issues");
    let body = json!({
        "title": args.title,
        "body": args.body.unwrap_or_default(),
        "labels": args.labels,
    });
    let res = client::request_json(host, &cfg, "POST", &path, Some(&body)).await?;
    Ok(issue_summary(&res))
}

pub(crate) async fn list_issues<H: Host>(
    host: &H,
    args: ListIssuesArgs,
) -> Result<Value, HostError> {
    let prefix = repo_prefix(&args.owner, &args.repo)?;
    let state = validate_state(&args.state)?;
    let (page, per_page) = resolve_pagination(args.page, args.per_page)?;
    let cfg = client::require_config(host).await?;
    let path = format!("{prefix}/issues?state={state}&per_page={per_page}&page={page}");
    let res = client::request_json(host, &cfg, "GET", &path, None).await?;
    let raw = res.as_array();
    let raw_count = raw.map_or(0, Vec::len);
    let items: Vec<Value> = raw
        .map(|arr| {
            arr.iter()
                .filter(|item| item.get("pull_request").is_none())
                .map(issue_summary)
                .collect()
        })
        .unwrap_or_default();
    Ok(json!({
        "issues": items,
        "page": page,
        "per_page": per_page,
        "has_more": raw_count >= per_page as usize,
    }))
}

pub(crate) async fn read_issue<H: Host>(
    host: &H,
    args: RepoNumberArgs,
) -> Result<Value, HostError> {
    let prefix = repo_prefix(&args.owner, &args.repo)?;
    validate_positive_number(args.number)?;
    let cfg = client::require_config(host).await?;
    let path = format!("{prefix}/issues/{}", args.number);
    let issue = client::request_json(host, &cfg, "GET", &path, None).await?;
    if issue.get("pull_request").is_some() {
        return Err(HostError::new(
            "not_an_issue",
            "number refers to a pull request; use read_pr / github_read_pr instead",
        ));
    }
    let mut summary = issue_summary(&issue);
    summary["body"] = issue["body"].clone();
    Ok(summary)
}

pub(crate) async fn comment_issue<H: Host>(
    host: &H,
    args: CommentIssueArgs,
) -> Result<Value, HostError> {
    let prefix = repo_prefix(&args.owner, &args.repo)?;
    validate_positive_number(args.number)?;
    let cfg = client::require_config(host).await?;
    let path = format!("{prefix}/issues/{}/comments", args.number);
    let body = json!({ "body": args.body });
    let res = client::request_json(host, &cfg, "POST", &path, Some(&body)).await?;
    Ok(json!({
        "id": res["id"],
        "html_url": res["html_url"],
    }))
}

fn repo_prefix(owner: &str, repo: &str) -> Result<String, HostError> {
    commit::validate_repo_segment("owner", owner)?;
    commit::validate_repo_segment("repo", repo)?;
    Ok(format!(
        "/repos/{}/{}",
        commit::percent_encode_segment(owner),
        commit::percent_encode_segment(repo),
    ))
}

fn validate_and_encode_file_path(path: &str) -> Result<String, HostError> {
    let trimmed = path.trim_start_matches('/');
    let bad_chars = trimmed.is_empty()
        || trimmed.ends_with('/')
        || trimmed.chars().any(|ch| ch.is_control() || ch == '\\');
    if bad_chars
        || trimmed
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return Err(HostError::new(
            "invalid_argument",
            format!("invalid file path `{path}`"),
        ));
    }
    Ok(encode_path_segments(trimmed))
}

fn validate_ref_name(label: &str, raw: &str) -> Result<(), HostError> {
    let bad_chars = raw.is_empty()
        || raw.starts_with('/')
        || raw.ends_with('/')
        || raw
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace() || ch == '\\');
    if bad_chars
        || raw
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return Err(HostError::new(
            "invalid_argument",
            format!("invalid {label} `{raw}`"),
        ));
    }
    Ok(())
}

fn encode_path_segments(raw: &str) -> String {
    raw.split('/')
        .map(commit::percent_encode_segment)
        .collect::<Vec<_>>()
        .join("/")
}

fn validate_state(state: &str) -> Result<&str, HostError> {
    match state {
        "open" | "closed" | "all" => Ok(state),
        _ => Err(HostError::new(
            "invalid_argument",
            format!("state must be one of `open`, `closed`, or `all`, got `{state}`"),
        )),
    }
}

fn validate_positive_number(number: u64) -> Result<(), HostError> {
    if number == 0 {
        return Err(HostError::new("invalid_argument", "number must be >= 1"));
    }
    Ok(())
}

fn resolve_pagination(
    page: Option<u32>,
    per_page: Option<u32>,
) -> Result<(u32, u32), HostError> {
    let page = page.unwrap_or(1);
    let per_page = per_page.unwrap_or(20);
    if page < 1 {
        return Err(HostError::new("invalid_argument", "page must be >= 1"));
    }
    if !(1..=100).contains(&per_page) {
        return Err(HostError::new(
            "invalid_argument",
            "per_page must be between 1 and 100",
        ));
    }
    Ok((page, per_page))
}

fn label_names(item: &Value) -> Vec<String> {
    item.get("labels")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|label| label.get("name").and_then(Value::as_str).map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn pr_summary(pr: &Value) -> Value {
    let merged = pr
        .get("merged")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| pr.get("merged_at").is_some_and(|v| !v.is_null()));
    json!({
        "number": pr["number"],
        "title": pr["title"],
        "state": pr["state"],
        "draft": pr["draft"],
        "merged": merged,
        "author": pr["user"]["login"],
        "labels": label_names(pr),
        "html_url": pr["html_url"],
        "head": pr["head"]["ref"],
        "head_sha": pr["head"]["sha"],
        "merge_commit_sha": pr["merge_commit_sha"],
        "updated_at": pr["updated_at"],
        "base": pr["base"]["ref"],
    })
}

fn issue_summary(issue: &Value) -> Value {
    json!({
        "number": issue["number"],
        "title": issue["title"],
        "state": issue["state"],
        "author": issue["user"]["login"],
        "labels": label_names(issue),
        "updated_at": issue["updated_at"],
        "html_url": issue["html_url"],
    })
}
