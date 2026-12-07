#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Mutex;

use nacho_contracts::github::{GithubAuthMode, GithubConfigureReq, GithubStatusRes};
use nacho_contracts::http::{HttpRequest, HttpResponse};
use nacho_contracts::services;
use nacho_contracts::storage::{KvDeleteReq, KvGetReq, KvGetRes, KvPutReq};
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes};
use serde_json::{Value, json};

use crate::api;
use crate::host::{Host, HostError, HostFuture};

#[derive(Default)]
struct FakeHost {
    kv: Mutex<BTreeMap<(String, String), Value>>,
    tools: Mutex<Vec<String>>,
    accounts: Mutex<Vec<Value>>,
    http_calls: Mutex<Vec<(String, String)>>,
    gh_token: Mutex<Option<String>>,
}

impl FakeHost {
    fn handle_storage(&self, method: &str, input: Value) -> Result<Value, HostError> {
        match method {
            "kv_get" => {
                let req: KvGetReq = serde_json::from_value(input).unwrap();
                let value = self.kv.lock().unwrap().get(&(req.namespace, req.key)).cloned();
                Ok(serde_json::to_value(KvGetRes { value }).unwrap())
            }
            "kv_put" => {
                let req: KvPutReq = serde_json::from_value(input).unwrap();
                self.kv
                    .lock()
                    .unwrap()
                    .insert((req.namespace, req.key), req.value);
                Ok(Value::Null)
            }
            "kv_delete" => {
                let req: KvDeleteReq = serde_json::from_value(input).unwrap();
                self.kv.lock().unwrap().remove(&(req.namespace, req.key));
                Ok(Value::Null)
            }
            _ => Err(HostError::new("unknown_method", method)),
        }
    }

    fn handle_http(&self, input: Value) -> Result<Value, HostError> {
        let req: HttpRequest = serde_json::from_value(input).unwrap();
        self.http_calls
            .lock()
            .unwrap()
            .push((req.method.clone(), req.url.clone()));
        let (status, body) = mock_response(&req);
        Ok(serde_json::to_value(HttpResponse {
            status,
            headers: BTreeMap::new(),
            body,
        })
        .unwrap())
    }
}

fn mock_response(req: &HttpRequest) -> (u16, String) {
    if let Some(found) = mock_list_response(req) {
        return found;
    }
    if let Some(found) = mock_issue_response(&req.url) {
        return found;
    }
    if req.url.ends_with("/user") {
        (200, json!({"login": "octocat"}).to_string())
    } else if req.url.ends_with("/user/repos") {
        (
            201,
            json!({
                "full_name": "octocat/demo",
                "html_url": "https://github.com/octocat/demo",
                "clone_url": "https://github.com/octocat/demo.git",
                "private": true,
                "default_branch": "main"
            })
            .to_string(),
        )
    } else if req.url.ends_with("/pulls") && req.method == "POST" {
        (
            201,
            json!({
                "number": 7,
                "title": "Add feature",
                "state": "open",
                "draft": false,
                "html_url": "https://github.com/octocat/demo/pull/7",
                "head": {"ref": "feat/x", "sha": "abc123"},
                "base": {"ref": "main"}
            })
            .to_string(),
        )
    } else if req.url.ends_with("/pulls/7/merge") {
        (
            200,
            json!({"merged": true, "sha": "def456", "message": "Pull Request successfully merged"})
                .to_string(),
        )
    } else {
        (200, json!({}).to_string())
    }
}

fn mock_list_response(req: &HttpRequest) -> Option<(u16, String)> {
    if req.url.contains("/pulls?state=") {
        let count = if req.url.contains("per_page=2") { 2 } else { 0 };
        let items: Vec<Value> = (0..count)
            .map(|i| {
                json!({
                    "number": i + 1,
                    "title": format!("PR {}", i + 1),
                    "state": "open",
                    "draft": false,
                    "html_url": format!("https://github.com/octocat/demo/pull/{}", i + 1),
                    "head": {"ref": "feat/x", "sha": "abc123"},
                    "base": {"ref": "main"}
                })
            })
            .collect();
        Some((200, Value::Array(items).to_string()))
    } else if req.url.contains("/issues?state=") {
        let items: Vec<Value> = if req.url.contains("per_page=2") {
            vec![
                json!({
                    "number": 11,
                    "title": "Real issue",
                    "state": "open",
                    "html_url": "https://github.com/octocat/demo/issues/11"
                }),
                json!({
                    "number": 12,
                    "title": "A pull request",
                    "state": "open",
                    "html_url": "https://github.com/octocat/demo/pull/12",
                    "pull_request": {"url": "https://api.github.com/repos/octocat/demo/pulls/12"}
                }),
            ]
        } else {
            Vec::new()
        };
        Some((200, Value::Array(items).to_string()))
    } else {
        None
    }
}

fn mock_issue_response(url: &str) -> Option<(u16, String)> {
    if url.ends_with("/issues/5") {
        Some((
            200,
            json!({
                "number": 5,
                "title": "Something is broken",
                "state": "open",
                "html_url": "https://github.com/octocat/demo/issues/5",
                "body": "Steps to reproduce..."
            })
            .to_string(),
        ))
    } else if url.ends_with("/issues/6") {
        Some((
            200,
            json!({
                "number": 6,
                "title": "Add feature",
                "state": "open",
                "html_url": "https://github.com/octocat/demo/pull/6",
                "pull_request": {"url": "https://api.github.com/repos/octocat/demo/pulls/6"}
            })
            .to_string(),
        ))
    } else if url.ends_with("/issues/7") {
        Some((
            200,
            json!({
                "number": 7,
                "title": "No body yet",
                "state": "open",
                "html_url": "https://github.com/octocat/demo/issues/7",
                "body": null
            })
            .to_string(),
        ))
    } else {
        None
    }
}

impl Host for FakeHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        let out = match service {
            services::STORAGE => self.handle_storage(method, input),
            services::HTTP if method == "request" => self.handle_http(input),
            services::TOOLS if method == "register_tool" => {
                if let Some(name) = input["def"]["name"].as_str() {
                    self.tools.lock().unwrap().push(name.to_owned());
                }
                Ok(Value::Null)
            }
            services::TOOLS if method == "unregister_plugin" => {
                self.tools.lock().unwrap().clear();
                Ok(Value::Null)
            }
            services::ACCOUNTS if method == "register" => {
                self.accounts.lock().unwrap().push(input);
                Ok(Value::Null)
            }
            services::SHELL_LOCAL if method == "run" => match self.gh_token.lock().unwrap().clone() {
                Some(tok) => Ok(json!({"exit_code": 0, "stdout": tok, "stderr": ""})),
                None => Ok(json!({"exit_code": 1, "stdout": "", "stderr": "not logged in"})),
            },
            _ => Err(HostError::new("service_not_found", service)),
        };
        Box::pin(async move { out })
    }

    fn emit<'a>(&'a self, _topic: &'a str, _data: Value) -> HostFuture<'a, Result<(), HostError>> {
        Box::pin(async { Ok(()) })
    }
}

fn run<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(future)
}

#[test]
fn mount_registers_fourteen_github_tools_and_unmounts_cleanly() {
    let host = FakeHost::default();
    run(api::mount(&host)).unwrap();
    let tools = host.tools.lock().unwrap().clone();
    assert_eq!(tools.len(), 14);
    assert!(tools.contains(&"github_create_repo".to_owned()));
    assert!(tools.contains(&"github_commit_files".to_owned()));
    assert!(tools.contains(&"github_merge_pr".to_owned()));
    assert!(tools.contains(&"github_read_issue".to_owned()));
    run(api::unmount(&host)).unwrap();
    assert!(host.tools.lock().unwrap().is_empty());
}

#[test]
fn configure_and_invoke_repo_and_pr_tools() {
    let host = FakeHost::default();
    let cfg = GithubConfigureReq {
        token: "ghs_test_token".to_owned(),
        auth_mode: GithubAuthMode::AppInstallation,
        app_id: Some("12345".to_owned()),
        installation_id: Some("999".to_owned()),
        api_base: None,
    };
    let status: GithubStatusRes = serde_json::from_value(
        run(api::dispatch(&host, services::GITHUB, "configure", json!(cfg))).unwrap(),
    )
    .unwrap();
    assert!(status.connected);
    assert_eq!(status.account.as_deref(), Some("octocat"));
    assert_eq!(status.auth_mode, Some(GithubAuthMode::AppInstallation));
    let repo_call = InvokeToolReq {
        session_id: "s1".to_owned(),
        tool_name: "github_create_repo".to_owned(),
        arguments: json!({"name": "demo", "private": true}),
        parent_call_id: None,
    };
    let repo_res: InvokeToolRes = serde_json::from_value(
        run(api::dispatch(&host, services::GITHUB, "invoke_tool", json!(repo_call))).unwrap(),
    )
    .unwrap();
    assert!(repo_res.ok);
    assert!(repo_res.output.contains("octocat/demo"));
    let pr_call = InvokeToolReq {
        session_id: "s1".to_owned(),
        tool_name: "github_create_pr".to_owned(),
        arguments: json!({"owner": "octocat", "repo": "demo", "title": "Add feature", "head": "feat/x"}),
        parent_call_id: None,
    };
    let pr_res: InvokeToolRes = serde_json::from_value(
        run(api::dispatch(&host, services::GITHUB, "invoke_tool", json!(pr_call))).unwrap(),
    )
    .unwrap();
    assert!(pr_res.ok);
    assert!(pr_res.output.contains("\"number\": 7"));
}

#[test]
fn list_prs_and_issues_page_and_report_has_more() {
    let host = FakeHost::default();
    let cfg = GithubConfigureReq {
        token: "ghs_test_token".to_owned(),
        auth_mode: GithubAuthMode::AppInstallation,
        app_id: Some("12345".to_owned()),
        installation_id: Some("999".to_owned()),
        api_base: None,
    };
    run(api::dispatch(&host, services::GITHUB, "configure", json!(cfg))).unwrap();
    take_urls(&host);
    let prs: Value = run(api::dispatch(
        &host,
        services::GITHUB,
        "list_prs",
        json!({"owner": "octocat", "repo": "demo", "page": 2, "per_page": 2}),
    ))
    .unwrap();
    assert_eq!(prs["page"], 2);
    assert_eq!(prs["per_page"], 2);
    assert_eq!(prs["has_more"], true);
    assert_eq!(prs["pull_requests"].as_array().map_or(0, Vec::len), 2);
    assert_eq!(
        take_urls(&host),
        vec!["https://api.github.com/repos/octocat/demo/pulls?state=open&page=2&per_page=2"]
    );
    let prs: Value = run(api::dispatch(
        &host,
        services::GITHUB,
        "list_prs",
        json!({"owner": "octocat", "repo": "demo"}),
    ))
    .unwrap();
    assert_eq!(prs["page"], 1);
    assert_eq!(prs["per_page"], 20);
    assert_eq!(prs["has_more"], false);
    assert_eq!(
        take_urls(&host),
        vec!["https://api.github.com/repos/octocat/demo/pulls?state=open&page=1&per_page=20"]
    );
    let issues: Value = run(api::dispatch(
        &host,
        services::GITHUB,
        "list_issues",
        json!({"owner": "octocat", "repo": "demo", "page": 1, "per_page": 2}),
    ))
    .unwrap();
    assert_eq!(issues["page"], 1);
    assert_eq!(issues["per_page"], 2);
    assert_eq!(issues["has_more"], true);
    assert_eq!(issues["issues"].as_array().map_or(0, Vec::len), 1);
}

#[test]
fn list_pagination_out_of_range_rejected_without_http_calls() {
    let host = FakeHost::default();
    let cfg = GithubConfigureReq {
        token: "ghs_test_token".to_owned(),
        auth_mode: GithubAuthMode::AppInstallation,
        app_id: Some("12345".to_owned()),
        installation_id: Some("999".to_owned()),
        api_base: None,
    };
    run(api::dispatch(&host, services::GITHUB, "configure", json!(cfg))).unwrap();
    take_urls(&host);
    for (method, payload) in [
        (
            "list_prs",
            json!({"owner": "octocat", "repo": "demo", "page": 0}),
        ),
        (
            "list_issues",
            json!({"owner": "octocat", "repo": "demo", "per_page": 101}),
        ),
        (
            "list_prs",
            json!({"owner": "octocat", "repo": "demo", "per_page": 0}),
        ),
    ] {
        let err = run(api::dispatch(&host, services::GITHUB, method, payload)).unwrap_err();
        assert_eq!(err.code, "invalid_argument");
    }
    assert!(take_urls(&host).is_empty());
}

fn take_urls(host: &FakeHost) -> Vec<String> {
    host.http_calls
        .lock()
        .unwrap()
        .drain(..)
        .map(|(_, url)| url)
        .collect()
}

#[test]
fn read_issue_returns_summary_and_body_and_rejects_pull_requests() {
    let host = FakeHost::default();
    let cfg = GithubConfigureReq {
        token: "ghs_test_token".to_owned(),
        auth_mode: GithubAuthMode::AppInstallation,
        app_id: Some("12345".to_owned()),
        installation_id: Some("999".to_owned()),
        api_base: None,
    };
    run(api::dispatch(&host, services::GITHUB, "configure", json!(cfg))).unwrap();
    let res: Value = run(api::dispatch(
        &host,
        services::GITHUB,
        "read_issue",
        json!({"owner": "octocat", "repo": "demo", "number": 5}),
    ))
    .unwrap();
    assert_eq!(res["number"], 5);
    assert_eq!(res["title"], "Something is broken");
    assert_eq!(res["body"], "Steps to reproduce...");
    assert_eq!(res["html_url"], "https://github.com/octocat/demo/issues/5");
    let pr = run(api::dispatch(
        &host,
        services::GITHUB,
        "read_issue",
        json!({"owner": "octocat", "repo": "demo", "number": 6}),
    ));
    assert_eq!(pr.unwrap_err().code, "not_an_issue");
}

#[test]
fn read_issue_via_tool_and_null_body() {
    let host = FakeHost::default();
    let cfg = GithubConfigureReq {
        token: "ghs_test_token".to_owned(),
        auth_mode: GithubAuthMode::AppInstallation,
        app_id: Some("12345".to_owned()),
        installation_id: Some("999".to_owned()),
        api_base: None,
    };
    run(api::dispatch(&host, services::GITHUB, "configure", json!(cfg))).unwrap();
    let tool_call = InvokeToolReq {
        session_id: "s1".to_owned(),
        tool_name: "github_read_issue".to_owned(),
        arguments: json!({"owner": "octocat", "repo": "demo", "number": 5}),
        parent_call_id: None,
    };
    let via_tool: InvokeToolRes = serde_json::from_value(
        run(api::dispatch(&host, services::GITHUB, "invoke_tool", json!(tool_call))).unwrap(),
    )
    .unwrap();
    assert!(via_tool.ok);
    assert!(via_tool.output.contains("Something is broken"));
    let no_body: Value = run(api::dispatch(
        &host,
        services::GITHUB,
        "read_issue",
        json!({"owner": "octocat", "repo": "demo", "number": 7}),
    ))
    .unwrap();
    assert!(no_body["body"].is_null());
}

#[test]
fn auto_discovers_gh_cli_token_on_mount() {
    let host = FakeHost::default();
    *host.gh_token.lock().unwrap() = Some("gho_cli_token".to_owned());
    run(api::mount(&host)).unwrap();
    let status: GithubStatusRes = serde_json::from_value(
        run(api::dispatch(&host, services::GITHUB, "status", Value::Null)).unwrap(),
    )
    .unwrap();
    assert!(status.connected);
    assert_eq!(status.account.as_deref(), Some("octocat"));
    assert_eq!(status.auth_mode, Some(GithubAuthMode::GhCli));
}

#[test]
fn get_credential_enforces_strict_host_allowlist() {
    let host = FakeHost::default();
    *host.gh_token.lock().unwrap() = Some("gho_secret_123".to_owned());
    let ok: nacho_contracts::accounts::AccountCredentialRes = serde_json::from_value(
        run(api::dispatch(
            &host,
            services::GITHUB,
            "get_credential",
            json!({ "host": "api.github.com", "scopes": ["repo"] }),
        ))
        .unwrap(),
    )
    .unwrap();
    assert_eq!(ok.scheme, "Bearer");
    assert_eq!(ok.token, "gho_secret_123");
    assert_eq!(ok.identity.as_deref(), Some("octocat"));

    let blocked = run(api::dispatch(
        &host,
        services::GITHUB,
        "get_credential",
        json!({ "host": "evil.example.com", "scopes": ["repo"] }),
    ));
    assert!(blocked.is_err());
}
