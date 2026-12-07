use nacho_contracts::llm::ToolDef;
use nacho_contracts::services;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes, RegisterToolReq};
use serde_json::{Value, json};

use crate::commit;
use crate::host::{Host, HostError, call_void, decode};
use crate::manifest::ID;
use crate::ops;

pub(crate) async fn register_tools<H: Host>(host: &H) {
    for def in tool_defs() {
        let req = RegisterToolReq {
            plugin_id: ID.to_owned(),
            service: services::GITHUB.to_owned(),
            def,
        };
        let _ = call_void(host, services::TOOLS, "register_tool", &req).await;
    }
}

pub(crate) async fn unregister_tools<H: Host>(host: &H) {
    let _ = host
        .call(
            services::TOOLS,
            "unregister_plugin",
            json!({ "plugin_id": ID }),
        )
        .await;
}

pub(crate) async fn invoke_tool<H: Host>(
    host: &H,
    request: InvokeToolReq,
) -> Result<InvokeToolRes, HostError> {
    match request.tool_name.as_str() {
        "github_whoami" => {
            let status = ops::whoami(host).await?;
            let who = status.account.as_deref().unwrap_or("connected");
            Ok(ok_json(format!("GitHub authenticated as {who}"), &status))
        }
        "github_create_repo"
        | "github_create_branch"
        | "github_get_file"
        | "github_put_file"
        | "github_commit_files" => {
            invoke_repo_tool(host, &request.tool_name, request.arguments).await
        }
        "github_create_pr" | "github_list_prs" | "github_read_pr" | "github_merge_pr" => {
            invoke_pr_tool(host, &request.tool_name, request.arguments).await
        }
        "github_create_issue"
        | "github_list_issues"
        | "github_read_issue"
        | "github_comment_issue" => {
            invoke_issue_tool(host, &request.tool_name, request.arguments).await
        }
        other => Err(HostError::new(
            "unknown_tool",
            format!("github plugin does not provide tool {other}"),
        )),
    }
}

async fn invoke_repo_tool<H: Host>(
    host: &H,
    name: &str,
    args: Value,
) -> Result<InvokeToolRes, HostError> {
    match name {
        "github_create_repo" => {
            let res = ops::create_repo(host, decode(args)?).await?;
            let full = res["full_name"].as_str().unwrap_or("repo");
            Ok(ok_json(format!("Created GitHub repo {full}"), &res))
        }
        "github_create_branch" => {
            let res = ops::create_branch(host, decode(args)?).await?;
            let branch = res["branch"].as_str().unwrap_or("branch");
            Ok(ok_json(format!("Created branch {branch}"), &res))
        }
        "github_get_file" => {
            let res = ops::get_file(host, decode(args)?).await?;
            let path = res["path"].as_str().unwrap_or("file");
            Ok(ok_json(format!("Read {path} from GitHub"), &res))
        }
        "github_commit_files" => {
            let args = decode(args).map_err(commit::pre_publish_error)?;
            let res = commit::commit_files(host, args).await?;
            let branch = res["branch"].as_str().unwrap_or("branch");
            let committed = res["files_committed"].as_u64().unwrap_or(0);
            let deleted = res["files_deleted"].as_u64().unwrap_or(0);
            Ok(ok_json(
                format!("Committed {committed} file(s), deleted {deleted} file(s) on {branch}"),
                &res,
            ))
        }
        _ => {
            let res = ops::put_file(host, decode(args)?).await?;
            let path = res["path"].as_str().unwrap_or("file");
            Ok(ok_json(format!("Committed {path} to GitHub"), &res))
        }
    }
}

async fn invoke_pr_tool<H: Host>(
    host: &H,
    name: &str,
    args: Value,
) -> Result<InvokeToolRes, HostError> {
    match name {
        "github_create_pr" => {
            let res = ops::create_pr(host, decode(args)?).await?;
            let num = res["number"].as_u64().unwrap_or(0);
            Ok(ok_json(format!("Opened PR #{num}"), &res))
        }
        "github_list_prs" => {
            let res = ops::list_prs(host, decode(args)?).await?;
            let count = res["pull_requests"].as_array().map_or(0, Vec::len);
            Ok(ok_json(format!("Listed {count} pull requests"), &res))
        }
        "github_read_pr" => {
            let res = ops::read_pr(host, decode(args)?).await?;
            let num = res["number"].as_u64().unwrap_or(0);
            Ok(ok_json(format!("Read PR #{num}"), &res))
        }
        _ => {
            let res = ops::merge_pr(host, decode(args)?).await?;
            Ok(ok_json("Merged pull request".to_owned(), &res))
        }
    }
}

async fn invoke_issue_tool<H: Host>(
    host: &H,
    name: &str,
    args: Value,
) -> Result<InvokeToolRes, HostError> {
    match name {
        "github_create_issue" => {
            let res = ops::create_issue(host, decode(args)?).await?;
            let num = res["number"].as_u64().unwrap_or(0);
            Ok(ok_json(format!("Created issue #{num}"), &res))
        }
        "github_list_issues" => {
            let res = ops::list_issues(host, decode(args)?).await?;
            let count = res["issues"].as_array().map_or(0, Vec::len);
            Ok(ok_json(format!("Listed {count} issues"), &res))
        }
        "github_read_issue" => {
            let res = ops::read_issue(host, decode(args)?).await?;
            let num = res["number"].as_u64().unwrap_or(0);
            Ok(ok_json(format!("Read issue #{num}"), &res))
        }
        _ => {
            let res = ops::comment_issue(host, decode(args)?).await?;
            Ok(ok_json("Posted GitHub comment".to_owned(), &res))
        }
    }
}

fn ok_json<T: serde::Serialize>(summary: String, value: &T) -> InvokeToolRes {
    let output = serde_json::to_string_pretty(value).unwrap_or_default();
    InvokeToolRes {
        ok: true,
        summary,
        output,
        file_path: None,
        additions: 0,
        deletions: 0,
        backend_used: None,
        exit_code: None,
        run_id: None,
        images: Vec::new(),
    }
}

pub(crate) fn tool_defs() -> Vec<ToolDef> {
    let mut defs = repo_defs();
    defs.extend(pr_defs());
    defs.extend(issue_defs());
    defs
}

fn repo_defs() -> Vec<ToolDef> {
    vec![
        def("github_whoami", "Check the authenticated GitHub user or GitHub App status.", json!({"type": "object", "properties": {}})),
        def("github_create_repo", "Create a new GitHub repository (private by default).", json!({
            "type": "object",
            "properties": {
                "name": {"type": "string"},
                "description": {"type": "string"},
                "private": {"type": "boolean"},
                "auto_init": {"type": "boolean"}
            },
            "required": ["name"]
        })),
        def("github_create_branch", "Create a new git branch on GitHub from a base branch.", json!({
            "type": "object",
            "properties": {
                "owner": {"type": "string"},
                "repo": {"type": "string"},
                "branch": {"type": "string"},
                "from_branch": {"type": "string"}
            },
            "required": ["owner", "repo", "branch"]
        })),
        def("github_get_file", "Read a file from a GitHub repository via the Contents API.", json!({
            "type": "object",
            "properties": {
                "owner": {"type": "string"},
                "repo": {"type": "string"},
                "path": {"type": "string"},
                "ref_name": {"type": "string"}
            },
            "required": ["owner", "repo", "path"]
        })),
        def("github_put_file", "Create or update a file on a GitHub repository branch.", json!({
            "type": "object",
            "properties": {
                "owner": {"type": "string"},
                "repo": {"type": "string"},
                "path": {"type": "string"},
                "content": {"type": "string"},
                "message": {"type": "string"},
                "branch": {"type": "string"}
            },
            "required": ["owner", "repo", "path", "content", "message"]
        })),
        commit_files_def(),
    ]
}

fn commit_files_def() -> ToolDef {
    def(
        "github_commit_files",
        "Commit file additions, updates, or deletions atomically on top of parent_sha via the Git Data API. When create_branch is false (default), verifies the branch tip matches parent_sha upfront and updates with force: false. Omitting mode writes 100644 even over an executable or symlink; pass the desired mode explicitly. Caps apply to decoded content (10 MiB per file, 16 MiB batch, 200 entries).",
        json!({
            "type": "object",
            "properties": {
                "owner": {"type": "string"},
                "repo": {"type": "string"},
                "branch": {"type": "string"},
                "parent_sha": {"type": "string"},
                "message": {"type": "string"},
                "files": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "path": {"type": "string"},
                            "content": {"type": "string"},
                            "encoding": {"type": "string", "enum": ["utf-8", "base64"]},
                            "mode": {"type": "string", "enum": ["100644", "100755", "120000"]}
                        },
                        "required": ["path", "content"]
                    }
                },
                "deleted_paths": {"type": "array", "items": {"type": "string"}},
                "create_branch": {"type": "boolean"},
                "expected_tree_sha": {"type": "string"}
            },
            "required": ["owner", "repo", "branch", "parent_sha", "message"]
        }),
    )
}

fn pr_defs() -> Vec<ToolDef> {
    vec![
        def("github_create_pr", "Open a GitHub Pull Request.", json!({
            "type": "object",
            "properties": {
                "owner": {"type": "string"},
                "repo": {"type": "string"},
                "title": {"type": "string"},
                "head": {"type": "string"},
                "base": {"type": "string"},
                "body": {"type": "string"},
                "draft": {"type": "boolean"}
            },
            "required": ["owner", "repo", "title", "head"]
        })),
        def("github_list_prs", "List GitHub Pull Requests for a repository.", json!({
            "type": "object",
            "properties": {
                "owner": {"type": "string"},
                "repo": {"type": "string"},
                "state": {"type": "string", "enum": ["open", "closed", "all"]},
                "page": {"type": "integer", "minimum": 1},
                "per_page": {"type": "integer", "minimum": 1, "maximum": 100}
            },
            "required": ["owner", "repo"]
        })),
        def("github_read_pr", "Read details and check runs for a GitHub Pull Request.", json!({
            "type": "object",
            "properties": {
                "owner": {"type": "string"},
                "repo": {"type": "string"},
                "number": {"type": "integer"}
            },
            "required": ["owner", "repo", "number"]
        })),
        def("github_merge_pr", "Merge a GitHub Pull Request (squash, merge, or rebase).", json!({
            "type": "object",
            "properties": {
                "owner": {"type": "string"},
                "repo": {"type": "string"},
                "number": {"type": "integer"},
                "method": {"type": "string", "enum": ["squash", "merge", "rebase"]}
            },
            "required": ["owner", "repo", "number"]
        })),
    ]
}

fn issue_defs() -> Vec<ToolDef> {
    vec![
        def("github_create_issue", "Create a new GitHub issue.", json!({
            "type": "object",
            "properties": {
                "owner": {"type": "string"},
                "repo": {"type": "string"},
                "title": {"type": "string"},
                "body": {"type": "string"},
                "labels": {"type": "array", "items": {"type": "string"}}
            },
            "required": ["owner", "repo", "title"]
        })),
        def("github_list_issues", "List GitHub issues for a repository.", json!({
            "type": "object",
            "properties": {
                "owner": {"type": "string"},
                "repo": {"type": "string"},
                "state": {"type": "string", "enum": ["open", "closed", "all"]},
                "page": {"type": "integer", "minimum": 1},
                "per_page": {"type": "integer", "minimum": 1, "maximum": 100}
            },
            "required": ["owner", "repo"]
        })),
        def("github_read_issue", "Read details for a GitHub issue.", json!({
            "type": "object",
            "properties": {
                "owner": {"type": "string"},
                "repo": {"type": "string"},
                "number": {"type": "integer", "minimum": 1}
            },
            "required": ["owner", "repo", "number"]
        })),
        def("github_comment_issue", "Post a comment on a GitHub issue or pull request.", json!({
            "type": "object",
            "properties": {
                "owner": {"type": "string"},
                "repo": {"type": "string"},
                "number": {"type": "integer"},
                "body": {"type": "string"}
            },
            "required": ["owner", "repo", "number", "body"]
        })),
    ]
}

fn def(name: &str, description: &str, parameters: Value) -> ToolDef {
    ToolDef {
        name: name.to_owned(),
        description: description.to_owned(),
        parameters,
    }
}
