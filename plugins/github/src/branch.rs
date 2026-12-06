use nacho_contracts::github::GithubConfig;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::client;
use crate::commit;
use crate::host::{Host, HostError};

#[derive(Debug, Deserialize)]
pub(crate) struct ReadBranchArgs {
    pub owner: String,
    pub repo: String,
    #[serde(default)]
    pub branch: Option<String>,
}

pub(crate) async fn read_branch<H: Host>(
    host: &H,
    args: ReadBranchArgs,
) -> Result<Value, HostError> {
    let prefix = repo_prefix(&args.owner, &args.repo)?;
    let cfg = client::require_config(host).await?;
    let branch = resolve_branch_name(host, &cfg, &prefix, args.branch.as_deref()).await?;
    let ref_path = format!("{prefix}/git/ref/heads/{}", encode_path_segments(&branch));
    let (ref_url, ref_resp) = client::request_raw(host, &cfg, "GET", &ref_path, None).await?;
    if ref_resp.status == 404 {
        let _ = client::request_json(host, &cfg, "GET", &prefix, None).await?;
        return Ok(json!({
            "exists": false,
            "branch": branch,
            "commit_sha": Value::Null,
            "tree_sha": Value::Null,
            "parents": [],
        }));
    }
    let head_ref = client::parse_github_response(&ref_url, &ref_resp)?;
    let commit_sha = parse_hex_field(&head_ref["object"]["sha"], "missing_sha", "branch head SHA")?;
    let commit_path = format!("{prefix}/git/commits/{commit_sha}");
    let commit_obj = client::request_json(host, &cfg, "GET", &commit_path, None).await?;
    let returned_sha = parse_hex_field(&commit_obj["sha"], "invalid_commit", "commit SHA")?;
    if returned_sha != commit_sha {
        return Err(HostError::new(
            "commit_sha_mismatch",
            format!("expected commit `{commit_sha}`, got `{returned_sha}`"),
        ));
    }
    let tree_sha = parse_hex_field(
        &commit_obj["tree"]["sha"],
        "missing_tree_sha",
        "commit tree SHA",
    )?;
    let parents = parse_parents(&commit_obj["parents"])?;
    Ok(json!({
        "exists": true,
        "branch": branch,
        "commit_sha": commit_sha,
        "tree_sha": tree_sha,
        "parents": parents,
    }))
}

async fn resolve_branch_name<H: Host>(
    host: &H,
    cfg: &GithubConfig,
    prefix: &str,
    explicit: Option<&str>,
) -> Result<String, HostError> {
    match explicit {
        Some(branch) => {
            validate_branch_ref(branch)?;
            Ok(branch.to_owned())
        }
        None => {
            let repo_info = client::request_json(host, cfg, "GET", prefix, None).await?;
            let default_branch = repo_info["default_branch"]
                .as_str()
                .ok_or_else(|| {
                    HostError::new("missing_default_branch", "could not resolve default branch")
                })?;
            validate_branch_ref(default_branch)?;
            Ok(default_branch.to_owned())
        }
    }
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

fn validate_branch_ref(raw: &str) -> Result<(), HostError> {
    let bad = raw.is_empty()
        || raw.starts_with('/')
        || raw.ends_with('/')
        || raw.contains('\\')
        || raw.contains("..")
        || raw
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace() || matches!(ch, '?' | '#'));
    if bad || raw.split('/').any(|seg| seg.is_empty() || seg == ".") {
        return Err(HostError::new(
            "invalid_argument",
            format!("invalid branch `{raw}`"),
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

fn parse_hex_field<'a>(value: &'a Value, code: &str, label: &str) -> Result<&'a str, HostError> {
    value
        .as_str()
        .filter(|sha| is_hex_sha(sha))
        .ok_or_else(|| HostError::new(code, format!("invalid or missing {label}")))
}

fn parse_parents(value: &Value) -> Result<Vec<String>, HostError> {
    let arr = value
        .as_array()
        .ok_or_else(|| HostError::new("invalid_parents", "commit parents must be an array"))?;
    let mut out = Vec::with_capacity(arr.len());
    for entry in arr {
        let sha = parse_hex_field(&entry["sha"], "invalid_parents", "commit parent SHA")?;
        out.push(sha.to_owned());
    }
    Ok(out)
}

fn is_hex_sha(sha: &str) -> bool {
    sha.len() == 40
        && sha
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}
