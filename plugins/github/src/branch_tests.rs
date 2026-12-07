#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Mutex;

use nacho_contracts::github::{GithubAuthMode, GithubConfig};
use nacho_contracts::http::{HttpRequest, HttpResponse};
use nacho_contracts::services;
use nacho_contracts::storage::{KvGetReq, KvGetRes};
use serde_json::{Value, json};

use crate::api;
use crate::host::{Host, HostError, HostFuture};

const COMMIT_SHA: &str = "0123456789abcdef0123456789abcdef01234567";
const TREE_SHA: &str = "fedcba9876543210fedcba9876543210fedcba98";
const PARENT_SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const OTHER_SHA: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

struct BranchHost {
    default_branch: &'static str,
    repo_status: u16,
    ref_status: u16,
    commit_body: Mutex<Value>,
    urls: Mutex<Vec<String>>,
}

impl BranchHost {
    fn new() -> Self {
        Self {
            default_branch: "trunk",
            repo_status: 200,
            ref_status: 200,
            commit_body: Mutex::new(json!({
                "sha": COMMIT_SHA,
                "tree": { "sha": TREE_SHA },
                "parents": [{ "sha": PARENT_SHA }]
            })),
            urls: Mutex::new(Vec::new()),
        }
    }

    fn with_statuses(repo_status: u16, ref_status: u16) -> Self {
        Self {
            repo_status,
            ref_status,
            ..Self::new()
        }
    }

    fn route(&self, url: &str) -> (u16, String) {
        self.urls.lock().unwrap().push(url.to_owned());
        if url.ends_with("/repos/octocat/demo") {
            return match self.repo_status {
                200 => (200, json!({ "default_branch": self.default_branch }).to_string()),
                code => (code, json!({ "message": "repo error" }).to_string()),
            };
        }
        if url.contains("/git/ref/heads/") {
            return match self.ref_status {
                200 => (
                    200,
                    json!({ "ref": "refs/heads/trunk", "object": { "sha": COMMIT_SHA } }).to_string(),
                ),
                code => (code, json!({ "message": "ref error" }).to_string()),
            };
        }
        if url.contains("/git/commits/") {
            let body = self.commit_body.lock().unwrap().clone();
            return (200, body.to_string());
        }
        (500, json!({ "message": "unexpected url" }).to_string())
    }
}

impl Host for BranchHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        let out = match service {
            services::STORAGE if method == "kv_get" => {
                let _req: KvGetReq = serde_json::from_value(input).unwrap();
                let cfg = GithubConfig {
                    token: "ghs_test".to_owned(),
                    auth_mode: GithubAuthMode::Token,
                    account: Some("octocat".to_owned()),
                    app_id: None,
                    installation_id: None,
                    api_base: None,
                };
                Ok(serde_json::to_value(KvGetRes {
                    value: Some(serde_json::to_value(cfg).unwrap()),
                })
                .unwrap())
            }
            services::HTTP if method == "request" => {
                let req: HttpRequest = serde_json::from_value(input).unwrap();
                let (status, body) = self.route(&req.url);
                Ok(serde_json::to_value(HttpResponse {
                    status,
                    headers: BTreeMap::new(),
                    body,
                })
                .unwrap())
            }
            _ => Err(HostError::new("unexpected", format!("{service}.{method}"))),
        };
        Box::pin(async move { out })
    }

    fn emit<'a>(&'a self, _topic: &'a str, _data: Value) -> HostFuture<'a, Result<(), HostError>> {
        Box::pin(async { Ok(()) })
    }
}

fn run<F: std::future::Future>(fut: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(fut)
}

#[test]
fn read_branch_encodes_special_branch_and_resolves_non_main_default() {
    let host = BranchHost::new();
    let explicit = run(api::dispatch(
        &host,
        services::GITHUB,
        "read_branch",
        json!({ "owner": "octocat", "repo": "demo", "branch": "fix/issue#42" }),
    ))
    .unwrap();
    assert_eq!(explicit["exists"], true);
    assert_eq!(explicit["branch"], "fix/issue#42");
    assert_eq!(explicit["commit_sha"], COMMIT_SHA);
    assert_eq!(explicit["tree_sha"], TREE_SHA);
    assert_eq!(explicit["parents"], json!([PARENT_SHA]));
    assert!(
        host.urls
            .lock()
            .unwrap()
            .iter()
            .any(|u| u.ends_with("/repos/octocat/demo/git/ref/heads/fix/issue%2342"))
    );

    let default_branch = run(api::dispatch(
        &host,
        services::GITHUB,
        "read_branch",
        json!({ "owner": "octocat", "repo": "demo" }),
    ))
    .unwrap();
    assert_eq!(default_branch["exists"], true);
    assert_eq!(default_branch["branch"], "trunk");
    assert!(
        host.urls
            .lock()
            .unwrap()
            .iter()
            .any(|u| u.ends_with("/repos/octocat/demo/git/ref/heads/trunk"))
    );

    let missing_ref = BranchHost::with_statuses(200, 404);
    let absent = run(api::dispatch(
        &missing_ref,
        services::GITHUB,
        "read_branch",
        json!({ "owner": "octocat", "repo": "demo", "branch": "feat/new" }),
    ))
    .unwrap();
    assert_eq!(absent["exists"], false);
    assert_eq!(absent["branch"], "feat/new");
    assert!(absent["commit_sha"].is_null());
    assert!(absent["tree_sha"].is_null());
    assert_eq!(absent["parents"], json!([]));
}

#[test]
fn read_branch_rejects_empty_branch_and_distinguishes_errors() {
    let host = BranchHost::new();
    let empty_err = run(api::dispatch(
        &host,
        services::GITHUB,
        "read_branch",
        json!({ "owner": "octocat", "repo": "demo", "branch": "" }),
    ))
    .unwrap_err();
    assert_eq!(empty_err.code, "invalid_branch");

    for bad in ["release/v1..2", "topic.lock"] {
        let err = run(api::dispatch(
            &host,
            services::GITHUB,
            "read_branch",
            json!({ "owner": "octocat", "repo": "demo", "branch": bad }),
        ))
        .unwrap_err();
        assert_eq!(err.code, "invalid_branch");
    }
    assert!(host.urls.lock().unwrap().is_empty());

    let inaccessible = BranchHost::with_statuses(404, 404);
    assert!(
        run(api::dispatch(
            &inaccessible,
            services::GITHUB,
            "read_branch",
            json!({ "owner": "octocat", "repo": "demo", "branch": "feat/new" }),
        ))
        .is_err()
    );

    let rate_limited = BranchHost::with_statuses(200, 429);
    assert!(
        run(api::dispatch(
            &rate_limited,
            services::GITHUB,
            "read_branch",
            json!({ "owner": "octocat", "repo": "demo", "branch": "trunk" }),
        ))
        .is_err()
    );

    let outage = BranchHost::with_statuses(200, 500);
    assert!(
        run(api::dispatch(
            &outage,
            services::GITHUB,
            "read_branch",
            json!({ "owner": "octocat", "repo": "demo", "branch": "trunk" }),
        ))
        .is_err()
    );
}

#[test]
fn read_branch_verifies_commit_oid_and_strict_parents() {
    let host = BranchHost::new();
    *host.commit_body.lock().unwrap() = json!({
        "sha": OTHER_SHA,
        "tree": { "sha": TREE_SHA },
        "parents": [{ "sha": PARENT_SHA }]
    });
    let mismatch = run(api::dispatch(
        &host,
        services::GITHUB,
        "read_branch",
        json!({ "owner": "octocat", "repo": "demo", "branch": "trunk" }),
    ))
    .unwrap_err();
    assert_eq!(mismatch.code, "commit_sha_mismatch");

    *host.commit_body.lock().unwrap() = json!({
        "sha": COMMIT_SHA,
        "tree": { "sha": TREE_SHA }
    });
    let missing_parents = run(api::dispatch(
        &host,
        services::GITHUB,
        "read_branch",
        json!({ "owner": "octocat", "repo": "demo", "branch": "trunk" }),
    ))
    .unwrap_err();
    assert_eq!(missing_parents.code, "invalid_parents");

    *host.commit_body.lock().unwrap() = json!({
        "sha": COMMIT_SHA,
        "tree": { "sha": TREE_SHA },
        "parents": [{ "sha": PARENT_SHA }, { "sha": "not-a-sha" }]
    });
    let bad_parent = run(api::dispatch(
        &host,
        services::GITHUB,
        "read_branch",
        json!({ "owner": "octocat", "repo": "demo", "branch": "trunk" }),
    ))
    .unwrap_err();
    assert_eq!(bad_parent.code, "invalid_parents");
}
