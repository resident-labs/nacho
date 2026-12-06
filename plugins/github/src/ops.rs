use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use nacho_contracts::github::GithubStatusRes;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::client;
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
    let cfg = client::require_config(host).await?;
    let ref_path = format!(
        "/repos/{}/{}/git/ref/heads/{}",
        args.owner, args.repo, args.from_branch
    );
    let base_ref = client::request_json(host, &cfg, "GET", &ref_path, None).await?;
    let sha = base_ref["object"]["sha"]
        .as_str()
        .ok_or_else(|| HostError::new("missing_sha", "could not resolve base branch SHA"))?;
    let create_path = format!("/repos/{}/{}/git/refs", args.owner, args.repo);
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

pub(crate) async fn get_file<H: Host>(host: &H, args: GetFileArgs) -> Result<Value, HostError> {
    let cfg = client::require_config(host).await?;
    let mut path = format!(
        "/repos/{}/{}/contents/{}",
        args.owner,
        args.repo,
        args.path.trim_start_matches('/')
    );
    if let Some(reference) = args.ref_name.as_deref().filter(|v| !v.is_empty()) {
        path.push_str(&format!("?ref={reference}"));
    }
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
    let cfg = client::require_config(host).await?;
    let clean_path = args.path.trim_start_matches('/');
    let mut get_path = format!("/repos/{}/{}/contents/{clean_path}", args.owner, args.repo);
    if let Some(branch) = args.branch.as_deref().filter(|v| !v.is_empty()) {
        get_path.push_str(&format!("?ref={branch}"));
    }
    let existing_sha = client::request_json(host, &cfg, "GET", &get_path, None)
        .await
        .ok()
        .and_then(|val| val.get("sha").and_then(Value::as_str).map(str::to_owned));
    let mut body = json!({
        "message": args.message,
        "content": STANDARD.encode(args.content.as_bytes()),
    });
    if let Some(branch) = args.branch.filter(|v| !v.is_empty()) {
        body["branch"] = json!(branch);
    }
    if let Some(sha) = existing_sha {
        body["sha"] = json!(sha);
    }
    let put_path = format!("/repos/{}/{}/contents/{clean_path}", args.owner, args.repo);
    let res = client::request_json(host, &cfg, "PUT", &put_path, Some(&body)).await?;
    Ok(json!({
        "path": res["content"]["path"],
        "sha": res["content"]["sha"],
        "commit_sha": res["commit"]["sha"],
    }))
}

pub(crate) async fn create_pr<H: Host>(host: &H, args: CreatePrArgs) -> Result<Value, HostError> {
    let cfg = client::require_config(host).await?;
    let path = format!("/repos/{}/{}/pulls", args.owner, args.repo);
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
    let cfg = client::require_config(host).await?;
    let path = format!(
        "/repos/{}/{}/pulls?state={}&per_page=20",
        args.owner, args.repo, args.state
    );
    let res = client::request_json(host, &cfg, "GET", &path, None).await?;
    let items: Vec<Value> = res
        .as_array()
        .map(|arr| arr.iter().map(pr_summary).collect())
        .unwrap_or_default();
    Ok(json!({ "pull_requests": items }))
}

pub(crate) async fn read_pr<H: Host>(host: &H, args: RepoNumberArgs) -> Result<Value, HostError> {
    let cfg = client::require_config(host).await?;
    let path = format!("/repos/{}/{}/pulls/{}", args.owner, args.repo, args.number);
    let pr = client::request_json(host, &cfg, "GET", &path, None).await?;
    let sha = pr["head"]["sha"].as_str().unwrap_or_default();
    let checks = if sha.is_empty() {
        Value::Null
    } else {
        let check_path = format!(
            "/repos/{}/{}/commits/{sha}/check-runs",
            args.owner, args.repo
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
    let cfg = client::require_config(host).await?;
    let path = format!(
        "/repos/{}/{}/pulls/{}/merge",
        args.owner, args.repo, args.number
    );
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
    let cfg = client::require_config(host).await?;
    let path = format!("/repos/{}/{}/issues", args.owner, args.repo);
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
    let cfg = client::require_config(host).await?;
    let path = format!(
        "/repos/{}/{}/issues?state={}&per_page=20",
        args.owner, args.repo, args.state
    );
    let res = client::request_json(host, &cfg, "GET", &path, None).await?;
    let items: Vec<Value> = res
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter(|item| item.get("pull_request").is_none())
                .map(issue_summary)
                .collect()
        })
        .unwrap_or_default();
    Ok(json!({ "issues": items }))
}

pub(crate) async fn read_issue<H: Host>(
    host: &H,
    args: RepoNumberArgs,
) -> Result<Value, HostError> {
    validate_repo_segment("owner", &args.owner)?;
    validate_repo_segment("repo", &args.repo)?;
    if args.number == 0 {
        return Err(HostError::new("invalid_argument", "number must be >= 1"));
    }
    let cfg = client::require_config(host).await?;
    let path = format!(
        "/repos/{}/{}/issues/{}",
        percent_encode_segment(&args.owner),
        percent_encode_segment(&args.repo),
        args.number,
    );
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

fn validate_repo_segment(label: &str, raw: &str) -> Result<(), HostError> {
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

fn percent_encode_segment(segment: &str) -> String {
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

pub(crate) async fn comment_issue<H: Host>(
    host: &H,
    args: CommentIssueArgs,
) -> Result<Value, HostError> {
    let cfg = client::require_config(host).await?;
    let path = format!(
        "/repos/{}/{}/issues/{}/comments",
        args.owner, args.repo, args.number
    );
    let body = json!({ "body": args.body });
    let res = client::request_json(host, &cfg, "POST", &path, Some(&body)).await?;
    Ok(json!({
        "id": res["id"],
        "html_url": res["html_url"],
    }))
}

fn pr_summary(pr: &Value) -> Value {
    json!({
        "number": pr["number"],
        "title": pr["title"],
        "state": pr["state"],
        "draft": pr["draft"],
        "html_url": pr["html_url"],
        "head": pr["head"]["ref"],
        "head_sha": pr["head"]["sha"],
        "base": pr["base"]["ref"],
    })
}

fn issue_summary(issue: &Value) -> Value {
    json!({
        "number": issue["number"],
        "title": issue["title"],
        "state": issue["state"],
        "html_url": issue["html_url"],
    })
}
