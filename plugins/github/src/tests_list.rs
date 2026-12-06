#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;

use nacho_contracts::github::{GithubAuthMode, GithubConfigureReq};
use nacho_contracts::http::{HttpRequest, HttpResponse};
use nacho_contracts::services;
use nacho_contracts::storage::{KvDeleteReq, KvGetReq, KvGetRes, KvPutReq};
use serde_json::{Value, json};

use crate::api;
use crate::host::{Host, HostError, HostFuture};
use crate::tools;

#[derive(Default)]
pub(super) struct ListFakeHost {
    kv: Mutex<BTreeMap<(String, String), Value>>,
    http_calls: Mutex<Vec<(String, String)>>,
    responses: Mutex<VecDeque<(u16, Value)>>,
}

impl ListFakeHost {
    pub(super) fn enqueue(&self, status: u16, body: Value) {
        self.responses.lock().unwrap().push_back((status, body));
    }

    pub(super) fn take_urls(&self) -> Vec<String> {
        self.http_calls
            .lock()
            .unwrap()
            .drain(..)
            .map(|(_, url)| url)
            .collect()
    }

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
        let (status, body) = if req.url.ends_with("/user") {
            (200, json!({"login": "octocat"}))
        } else {
            self.http_calls
                .lock()
                .unwrap()
                .push((req.method, req.url));
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or((200, json!([])))
        };
        Ok(serde_json::to_value(HttpResponse {
            status,
            headers: BTreeMap::new(),
            body: body.to_string(),
        })
        .unwrap())
    }
}

impl Host for ListFakeHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        let out = match service {
            services::STORAGE => self.handle_storage(method, input),
            services::HTTP if method == "request" => self.handle_http(input),
            services::ACCOUNTS if method == "register" => Ok(Value::Null),
            _ => Err(HostError::new("service_not_found", service)),
        };
        Box::pin(async move { out })
    }

    fn emit<'a>(&'a self, _topic: &'a str, _data: Value) -> HostFuture<'a, Result<(), HostError>> {
        Box::pin(async { Ok(()) })
    }
}

pub(super) fn run<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(future)
}

pub(super) fn configured_host() -> ListFakeHost {
    let host = ListFakeHost::default();
    let cfg = GithubConfigureReq {
        token: "ghp_test".to_owned(),
        auth_mode: GithubAuthMode::Token,
        app_id: None,
        installation_id: None,
        api_base: None,
    };
    run(api::dispatch(&host, services::GITHUB, "configure", json!(cfg))).unwrap();
    host
}

fn sample_pr(number: u64, merged_at: Value, author: Option<&str>, labels: &[&str]) -> Value {
    let user = match author {
        Some(login) => json!({ "login": login }),
        None => Value::Null,
    };
    let label_objs: Vec<Value> = labels.iter().map(|name| json!({ "name": name })).collect();
    json!({
        "number": number,
        "title": format!("PR {number}"),
        "state": "closed",
        "draft": false,
        "merged_at": merged_at,
        "merge_commit_sha": "merge-sha-1",
        "updated_at": "2026-01-02T03:04:05Z",
        "user": user,
        "labels": label_objs,
        "html_url": format!("https://github.com/octocat/demo/pull/{number}"),
        "head": { "ref": format!("branch-{number}"), "sha": format!("sha-{number}") },
        "base": { "ref": "main" }
    })
}

#[test]
fn list_prs_pagination_and_summary_fields() {
    let host = configured_host();
    host.enqueue(
        200,
        json!([
            sample_pr(10, json!("2026-01-02T03:04:05Z"), Some("alice"), &["bug", "urgent"]),
            sample_pr(11, Value::Null, Some("bob"), &[]),
        ]),
    );
    let full = run(api::dispatch(
        &host,
        services::GITHUB,
        "list_prs",
        json!({ "owner": "octocat", "repo": "demo", "state": "all", "page": 2, "per_page": 2 }),
    ))
    .unwrap();
    assert_eq!(full["page"], 2);
    assert_eq!(full["per_page"], 2);
    assert_eq!(full["has_more"], true);
    assert_eq!(full["pull_requests"][0]["merged"], true);
    assert_eq!(full["pull_requests"][0]["author"], "alice");
    assert_eq!(full["pull_requests"][0]["labels"], json!(["bug", "urgent"]));
    assert_eq!(full["pull_requests"][1]["merged"], false);
    assert_eq!(full["pull_requests"][1]["author"], "bob");
    assert_eq!(full["pull_requests"][1]["labels"], json!([]));
    assert_eq!(
        host.take_urls(),
        vec!["https://api.github.com/repos/octocat/demo/pulls?state=all&per_page=2&page=2"]
    );
}

#[test]
fn list_prs_partial_page_sets_has_more_false_and_nullable_author() {
    let host = configured_host();
    host.enqueue(200, json!([sample_pr(12, Value::Null, None, &[])]));
    let partial = run(api::dispatch(
        &host,
        services::GITHUB,
        "list_prs",
        json!({ "owner": "octocat", "repo": "demo", "page": 3, "per_page": 2 }),
    ))
    .unwrap();
    assert_eq!(partial["page"], 3);
    assert_eq!(partial["per_page"], 2);
    assert_eq!(partial["has_more"], false);
    assert_eq!(partial["pull_requests"][0]["updated_at"], "2026-01-02T03:04:05Z");
    assert_eq!(partial["pull_requests"][0]["merge_commit_sha"], "merge-sha-1");
    assert!(partial["pull_requests"][0]["author"].is_null());
    assert_eq!(partial["pull_requests"][0]["labels"], json!([]));
}

#[test]
fn list_prs_defaults_when_pagination_omitted() {
    let host = configured_host();
    host.enqueue(200, json!([]));
    let res = run(api::dispatch(
        &host,
        services::GITHUB,
        "list_prs",
        json!({ "owner": "octocat", "repo": "demo" }),
    ))
    .unwrap();
    assert_eq!(res["page"], 1);
    assert_eq!(res["per_page"], 20);
    assert_eq!(res["has_more"], false);
    assert_eq!(
        host.take_urls(),
        vec!["https://api.github.com/repos/octocat/demo/pulls?state=open&per_page=20&page=1"]
    );
}

#[test]
fn read_pr_uses_merged_flag_and_includes_author_and_labels() {
    let host = configured_host();
    let mut pr = sample_pr(42, Value::Null, Some("carol"), &["enhancement"]);
    pr["merged"] = json!(true);
    host.enqueue(200, pr);
    host.enqueue(200, json!({ "check_runs": [] }));
    let res = run(api::dispatch(
        &host,
        services::GITHUB,
        "read_pr",
        json!({ "owner": "octocat", "repo": "demo", "number": 42 }),
    ))
    .unwrap();
    assert_eq!(res["merged"], true);
    assert_eq!(res["author"], "carol");
    assert_eq!(res["labels"], json!(["enhancement"]));

    let mut unmerged = sample_pr(43, json!("2026-01-01T00:00:00Z"), Some("dave"), &[]);
    unmerged["merged"] = json!(false);
    host.enqueue(200, unmerged);
    host.enqueue(200, json!({ "check_runs": [] }));
    let res2 = run(api::dispatch(
        &host,
        services::GITHUB,
        "read_pr",
        json!({ "owner": "octocat", "repo": "demo", "number": 43 }),
    ))
    .unwrap();
    assert_eq!(res2["merged"], false);
}

#[test]
fn list_issues_computes_has_more_before_filtering_prs() {
    let host = configured_host();
    host.enqueue(
        200,
        json!([
            {
                "number": 1,
                "title": "PR disguised as issue",
                "state": "open",
                "html_url": "https://github.com/octocat/demo/pull/1",
                "pull_request": { "url": "https://api.github.com/repos/octocat/demo/pulls/1" }
            },
            {
                "number": 2,
                "title": "Real issue",
                "state": "open",
                "user": { "login": "dana" },
                "labels": [{ "name": "docs" }, { "name": "good first issue" }],
                "html_url": "https://github.com/octocat/demo/issues/2"
            }
        ]),
    );
    let mixed = run(api::dispatch(
        &host,
        services::GITHUB,
        "list_issues",
        json!({ "owner": "octocat", "repo": "demo", "page": 1, "per_page": 2 }),
    ))
    .unwrap();
    assert_eq!(mixed["page"], 1);
    assert_eq!(mixed["per_page"], 2);
    assert_eq!(mixed["has_more"], true);
    assert_eq!(mixed["issues"].as_array().unwrap().len(), 1);
    assert_eq!(mixed["issues"][0]["number"], 2);
    assert_eq!(mixed["issues"][0]["author"], "dana");
    assert_eq!(
        mixed["issues"][0]["labels"],
        json!(["docs", "good first issue"])
    );
    assert_eq!(
        host.take_urls(),
        vec!["https://api.github.com/repos/octocat/demo/issues?state=open&per_page=2&page=1"]
    );
}

#[test]
fn list_issues_all_prs_page_has_more_and_partial_page_ends() {
    let host = configured_host();
    host.enqueue(
        200,
        json!([
            { "number": 3, "title": "PR 3", "state": "open", "pull_request": {} },
            { "number": 4, "title": "PR 4", "state": "open", "pull_request": {} }
        ]),
    );
    let all_prs = run(api::dispatch(
        &host,
        services::GITHUB,
        "list_issues",
        json!({ "owner": "octocat", "repo": "demo", "page": 2, "per_page": 2 }),
    ))
    .unwrap();
    assert!(all_prs["issues"].as_array().unwrap().is_empty());
    assert_eq!(all_prs["has_more"], true);

    host.enqueue(
        200,
        json!([{
            "number": 5,
            "title": "Last issue",
            "state": "open",
            "html_url": "https://github.com/octocat/demo/issues/5"
        }]),
    );
    let partial = run(api::dispatch(
        &host,
        services::GITHUB,
        "list_issues",
        json!({ "owner": "octocat", "repo": "demo", "page": 3, "per_page": 2 }),
    ))
    .unwrap();
    assert_eq!(partial["issues"].as_array().unwrap().len(), 1);
    assert_eq!(partial["has_more"], false);
    assert!(partial["issues"][0]["author"].is_null());
    assert_eq!(partial["issues"][0]["labels"], json!([]));
}

#[test]
fn list_pagination_rejects_out_of_range_bounds() {
    let host = configured_host();
    for method in ["list_prs", "list_issues"] {
        for bad in [
            json!({ "owner": "octocat", "repo": "demo", "page": 0 }),
            json!({ "owner": "octocat", "repo": "demo", "per_page": 0 }),
            json!({ "owner": "octocat", "repo": "demo", "per_page": 101 }),
        ] {
            let err = run(api::dispatch(&host, services::GITHUB, method, bad)).unwrap_err();
            assert_eq!(err.code, "invalid_argument");
        }
    }
    assert!(host.take_urls().is_empty());
}

#[test]
fn list_tool_schemas_expose_pagination_properties() {
    let defs = tools::tool_defs();
    for name in ["github_list_prs", "github_list_issues"] {
        let def = defs.iter().find(|d| d.name == name).unwrap();
        let props = &def.parameters["properties"];
        assert_eq!(props["page"]["type"], "integer");
        assert_eq!(props["page"]["minimum"], 1);
        assert_eq!(props["per_page"]["type"], "integer");
        assert_eq!(props["per_page"]["minimum"], 1);
        assert_eq!(props["per_page"]["maximum"], 100);
    }
}
