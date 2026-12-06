#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Mutex;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use nacho_contracts::github::{GithubAuthMode, GithubConfig};
use nacho_contracts::http::{HttpRequest, HttpResponse};
use nacho_contracts::services;
use nacho_contracts::storage::{KvGetReq, KvGetRes};
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes};
use serde_json::{Value, json};

use crate::api;
use crate::commit::{MAX_FILE_BYTES, MAX_FILES_PER_COMMIT};
use crate::host::{Host, HostError, HostFuture};

const PARENT_SHA: &str = "0123456789abcdef0123456789abcdef01234567";
const CREATED_TREE_SHA: &str = "fedcba9876543210fedcba9876543210fedcba98";
const OTHER_TREE_SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

struct RecordedHttp {
    method: String,
    url: String,
    body: Option<Value>,
}

struct CommitHost {
    calls: Mutex<Vec<RecordedHttp>>,
    patch_ref_status: u16,
    base_tree_sha: &'static str,
    tree_sha: &'static str,
    blob_counter: Mutex<u32>,
}

impl CommitHost {
    fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            patch_ref_status: 200,
            base_tree_sha: "base_tree_1",
            tree_sha: "new_tree_1",
            blob_counter: Mutex::new(0),
        }
    }

    fn with_tree_sha(tree_sha: &'static str) -> Self {
        Self {
            base_tree_sha: tree_sha,
            tree_sha,
            ..Self::new()
        }
    }

    fn with_patch_status(status: u16) -> Self {
        Self {
            patch_ref_status: status,
            ..Self::new()
        }
    }

    fn call_count(&self) -> usize {
        self.calls.lock().unwrap().len()
    }

    fn call_at(&self, index: usize) -> (String, String, Option<Value>) {
        let calls = self.calls.lock().unwrap();
        let entry = &calls[index];
        (entry.method.clone(), entry.url.clone(), entry.body.clone())
    }

    fn handle_http(&self, input: Value) -> Result<Value, HostError> {
        let req: HttpRequest = serde_json::from_value(input).unwrap();
        let parsed_body = req
            .body
            .as_deref()
            .map(|raw| serde_json::from_str::<Value>(raw).unwrap());
        self.calls.lock().unwrap().push(RecordedHttp {
            method: req.method.clone(),
            url: req.url.clone(),
            body: parsed_body,
        });
        let (status, body) = self.route_http(&req.method, &req.url);
        Ok(serde_json::to_value(HttpResponse {
            status,
            headers: BTreeMap::new(),
            body,
        })
        .unwrap())
    }

    fn route_http(&self, method: &str, url: &str) -> (u16, String) {
        if method == "GET" && url.ends_with("/repos/octocat/demo") {
            return (200, json!({ "default_branch": "main" }).to_string());
        }
        if method == "GET" && url.ends_with("/git/ref/heads/main") {
            return (
                200,
                json!({ "ref": "refs/heads/main", "object": { "sha": PARENT_SHA } }).to_string(),
            );
        }
        if method == "GET" && url.ends_with("/git/ref/heads/feat/missing") {
            return (404, json!({ "message": "Not Found" }).to_string());
        }
        if method == "GET" && url.contains("/git/commits/") {
            return (
                200,
                json!({
                    "sha": PARENT_SHA,
                    "tree": { "sha": self.base_tree_sha },
                    "parents": [{ "sha": OTHER_TREE_SHA }]
                })
                .to_string(),
            );
        }
        if method == "POST" && url.ends_with("/git/blobs") {
            let mut counter = self.blob_counter.lock().unwrap();
            *counter += 1;
            return (201, json!({ "sha": format!("blob_sha_{}", *counter) }).to_string());
        }
        if method == "POST" && url.ends_with("/git/trees") {
            return (201, json!({ "sha": self.tree_sha }).to_string());
        }
        if method == "POST" && url.ends_with("/git/commits") {
            return (201, json!({ "sha": "new_commit_1" }).to_string());
        }
        if method == "POST" && url.ends_with("/git/refs") {
            return (
                201,
                json!({ "ref": "refs/heads/feat/new", "object": { "sha": "new_commit_1" } })
                    .to_string(),
            );
        }
        if method == "PATCH" && url.contains("/git/refs/heads/") {
            return match self.patch_ref_status {
                200 => (200, json!({ "object": { "sha": "new_commit_1" } }).to_string()),
                code => (
                    code,
                    json!({ "message": "Update is not a fast forward" }).to_string(),
                ),
            };
        }
        (500, json!({ "message": "unexpected request" }).to_string())
    }
}

impl Host for CommitHost {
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
                    token: "ghs_test_token".to_owned(),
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
            services::HTTP if method == "request" => self.handle_http(input),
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
fn commit_files_updates_existing_branch_via_tool_dispatch() {
    let host = CommitHost::new();
    let req = InvokeToolReq {
        session_id: "s1".to_owned(),
        tool_name: "github_commit_files".to_owned(),
        arguments: json!({
            "owner": "octocat",
            "repo": "demo",
            "branch": "feat/x",
            "parent_sha": PARENT_SHA,
            "message": "Add two files",
            "files": [
                { "path": "src/a.rs", "content": "fn a() {}\n" },
                { "path": "src/b.rs", "content": "fn b() {}\n" }
            ]
        }),
        parent_call_id: None,
    };
    let tool_res: InvokeToolRes = serde_json::from_value(
        run(api::dispatch(&host, services::GITHUB, "invoke_tool", json!(req))).unwrap(),
    )
    .unwrap();
    let out: Value = serde_json::from_str(&tool_res.output).unwrap();
    assert!(tool_res.ok);
    assert_eq!(
        out,
        json!({
            "branch": "feat/x",
            "commit_sha": "new_commit_1",
            "tree_sha": "new_tree_1",
            "parent_sha": PARENT_SHA,
            "files_committed": 2,
            "files_deleted": 0,
            "created_branch": false,
        })
    );
    assert_eq!(host.call_count(), 6);
    assert_eq!(
        host.call_at(0).1,
        format!("https://api.github.com/repos/octocat/demo/git/commits/{PARENT_SHA}")
    );
    assert_eq!(
        host.call_at(4).2.unwrap(),
        json!({
            "message": "Add two files",
            "tree": "new_tree_1",
            "parents": [PARENT_SHA],
        })
    );
    let (method, url, body) = host.call_at(5);
    assert_eq!(
        (method, url, body.unwrap()),
        (
            "PATCH".to_owned(),
            "https://api.github.com/repos/octocat/demo/git/refs/heads/feat/x".to_owned(),
            json!({ "sha": "new_commit_1", "force": false }),
        )
    );
}

#[test]
fn commit_files_creates_branch_explicitly_via_post_refs() {
    let host = CommitHost::new();
    let res = run(api::dispatch(
        &host,
        services::GITHUB,
        "commit_files",
        json!({
            "owner": "octocat",
            "repo": "demo",
            "branch": "feat/new",
            "parent_sha": PARENT_SHA,
            "create_branch": true,
            "message": "Initial commit on branch",
            "files": [{ "path": "README.md", "content": "hello\n" }]
        }),
    ))
    .unwrap();
    assert_eq!(res["created_branch"], true);
    assert_eq!(host.call_count(), 5);
    let (method, url, body) = host.call_at(4);
    assert_eq!(
        (method, url, body.unwrap()),
        (
            "POST".to_owned(),
            "https://api.github.com/repos/octocat/demo/git/refs".to_owned(),
            json!({ "ref": "refs/heads/feat/new", "sha": "new_commit_1" }),
        )
    );
}

#[test]
fn commit_files_percent_encodes_slash_branch_segments() {
    let host = CommitHost::new();
    run(api::dispatch(
        &host,
        services::GITHUB,
        "commit_files",
        json!({
            "owner": "octocat",
            "repo": "demo",
            "branch": "feat/a%20b",
            "parent_sha": PARENT_SHA,
            "message": "Literal percent in branch",
            "files": [{ "path": "README.md", "content": "hi\n" }]
        }),
    ))
    .unwrap();
    let (method, url, _) = host.call_at(4);
    assert_eq!(method, "PATCH");
    assert!(url.ends_with("/repos/octocat/demo/git/refs/heads/feat/a%2520b"));
}

#[test]
fn commit_files_handles_base64_modes_and_deletions() {
    let host = CommitHost::new();
    let payload = STANDARD.encode([0_u8, 159, 146, 150, 255]);
    let res = run(api::dispatch(
        &host,
        services::GITHUB,
        "commit_files",
        json!({
            "owner": "octocat",
            "repo": "demo",
            "branch": "feat/bin",
            "parent_sha": PARENT_SHA,
            "message": "Add script and remove legacy",
            "files": [
                {
                    "path": "bin/run.sh",
                    "content": payload,
                    "encoding": "base64",
                    "mode": "100755"
                },
                {
                    "path": "bin/latest",
                    "content": "run.sh",
                    "mode": "120000"
                }
            ],
            "deleted_paths": ["old/legacy.txt"]
        }),
    ))
    .unwrap();
    assert_eq!(res["files_committed"], 2);
    assert_eq!(res["files_deleted"], 1);
    assert_eq!(
        host.call_at(1).2.unwrap(),
        json!({ "content": payload, "encoding": "base64" })
    );
    assert_eq!(
        host.call_at(3).2.unwrap(),
        json!({
            "base_tree": "base_tree_1",
            "tree": [
                { "path": "bin/run.sh", "mode": "100755", "type": "blob", "sha": "blob_sha_1" },
                { "path": "bin/latest", "mode": "120000", "type": "blob", "sha": "blob_sha_2" },
                { "path": "old/legacy.txt", "mode": "100644", "type": "blob", "sha": Value::Null }
            ]
        })
    );
}

#[test]
fn commit_files_refuses_moved_branch_without_rewriting() {
    let host = CommitHost::with_patch_status(422);
    let err = run(api::dispatch(
        &host,
        services::GITHUB,
        "commit_files",
        json!({
            "owner": "octocat",
            "repo": "demo",
            "branch": "feat/x",
            "parent_sha": PARENT_SHA,
            "message": "update",
            "files": [{ "path": "a.txt", "content": "hi" }]
        }),
    ))
    .unwrap_err();
    assert_eq!(err.code, "github_http_error");
    assert!(err.message.contains("422"));
    assert_eq!(host.call_count(), 5);
    assert_eq!(host.call_at(4).2.unwrap()["force"], false);
}

#[test]
fn commit_files_rejects_invalid_parent_sha_and_empty_commit() {
    let host = CommitHost::new();
    let bad_sha = run(api::dispatch(
        &host,
        services::GITHUB,
        "commit_files",
        json!({
            "owner": "octocat",
            "repo": "demo",
            "branch": "feat/x",
            "parent_sha": "ABCDEF0123456789abcdef0123456789abcdef01",
            "message": "bad sha",
            "files": [{ "path": "a.txt", "content": "hi" }]
        }),
    ))
    .unwrap_err();
    assert_eq!(bad_sha.code, "invalid_parent_sha");

    let empty = run(api::dispatch(
        &host,
        services::GITHUB,
        "commit_files",
        json!({
            "owner": "octocat",
            "repo": "demo",
            "branch": "feat/x",
            "parent_sha": PARENT_SHA,
            "message": "nothing changed"
        }),
    ))
    .unwrap_err();
    assert_eq!(empty.code, "empty_commit");
    assert_eq!(host.call_count(), 0);
}

#[test]
fn commit_files_rejects_invalid_and_duplicate_paths() {
    let bad_paths = [
        "",
        "/etc/passwd",
        "dir/",
        "../secret.txt",
        "a/../b.txt",
        "./a.txt",
        "a//b.txt",
        ".git/config",
        "bad\0null.txt",
    ];
    for bad in bad_paths {
        let host = CommitHost::new();
        let err = run(api::dispatch(
            &host,
            services::GITHUB,
            "commit_files",
            json!({
                "owner": "octocat",
                "repo": "demo",
                "branch": "feat/x",
                "parent_sha": PARENT_SHA,
                "message": "bad path",
                "files": [{ "path": bad, "content": "x" }]
            }),
        ))
        .unwrap_err();
        assert_eq!(err.code, "invalid_path");
        assert_eq!(host.call_count(), 0);
    }
    let host = CommitHost::new();
    let dup = run(api::dispatch(
        &host,
        services::GITHUB,
        "commit_files",
        json!({
            "owner": "octocat",
            "repo": "demo",
            "branch": "feat/x",
            "parent_sha": PARENT_SHA,
            "message": "conflict",
            "files": [{ "path": "a.txt", "content": "x" }],
            "deleted_paths": ["a.txt"]
        }),
    ))
    .unwrap_err();
    assert_eq!(dup.code, "duplicate_path");
    assert_eq!(host.call_count(), 0);
}

#[test]
fn commit_files_rejects_invalid_base64_and_enum_values() {
    let host = CommitHost::new();
    let bad_b64 = run(api::dispatch(
        &host,
        services::GITHUB,
        "commit_files",
        json!({
            "owner": "octocat",
            "repo": "demo",
            "branch": "feat/x",
            "parent_sha": PARENT_SHA,
            "message": "bad b64",
            "files": [{ "path": "a.bin", "content": "!!!not-base64!!!", "encoding": "base64" }]
        }),
    ))
    .unwrap_err();
    assert_eq!(bad_b64.code, "invalid_base64");

    let bad_enc = run(api::dispatch(
        &host,
        services::GITHUB,
        "commit_files",
        json!({
            "owner": "octocat",
            "repo": "demo",
            "branch": "feat/x",
            "parent_sha": PARENT_SHA,
            "message": "bad enc",
            "files": [{ "path": "a.txt", "content": "hi", "encoding": "hex" }]
        }),
    ))
    .unwrap_err();
    assert_eq!(bad_enc.code, "deserialize");

    let bad_mode = run(api::dispatch(
        &host,
        services::GITHUB,
        "commit_files",
        json!({
            "owner": "octocat",
            "repo": "demo",
            "branch": "feat/x",
            "parent_sha": PARENT_SHA,
            "message": "bad mode",
            "files": [{ "path": "a.txt", "content": "hi", "mode": "040000" }]
        }),
    ))
    .unwrap_err();
    assert_eq!(bad_mode.code, "deserialize");
    assert_eq!(host.call_count(), 0);
}

#[test]
fn commit_files_enforces_decoded_size_caps() {
    let host = CommitHost::new();
    let oversized = "a".repeat(MAX_FILE_BYTES + 1);
    let file_err = run(api::dispatch(
        &host,
        services::GITHUB,
        "commit_files",
        json!({
            "owner": "octocat",
            "repo": "demo",
            "branch": "feat/x",
            "parent_sha": PARENT_SHA,
            "message": "too big",
            "files": [{ "path": "big.txt", "content": oversized }]
        }),
    ))
    .unwrap_err();
    assert_eq!(file_err.code, "file_too_large");

    let nine_mib = "b".repeat(9 * 1024 * 1024);
    let batch_err = run(api::dispatch(
        &host,
        services::GITHUB,
        "commit_files",
        json!({
            "owner": "octocat",
            "repo": "demo",
            "branch": "feat/x",
            "parent_sha": PARENT_SHA,
            "message": "batch too big",
            "files": [
                { "path": "one.txt", "content": nine_mib },
                { "path": "two.txt", "content": nine_mib }
            ]
        }),
    ))
    .unwrap_err();
    assert_eq!(batch_err.code, "batch_too_large");
    assert_eq!(host.call_count(), 0);
}

#[test]
fn commit_files_enforces_entry_count_cap() {
    let host = CommitHost::new();
    let too_many: Vec<Value> = (0..=MAX_FILES_PER_COMMIT)
        .map(|idx| json!({ "path": format!("f{idx}.txt"), "content": "x" }))
        .collect();
    let count_err = run(api::dispatch(
        &host,
        services::GITHUB,
        "commit_files",
        json!({
            "owner": "octocat",
            "repo": "demo",
            "branch": "feat/x",
            "parent_sha": PARENT_SHA,
            "message": "too many",
            "files": too_many
        }),
    ))
    .unwrap_err();
    assert_eq!(count_err.code, "too_many_files");
    assert_eq!(host.call_count(), 0);
}

#[test]
fn commit_files_verifies_expected_tree_sha_before_publishing_ref() {
    let host = CommitHost::with_tree_sha(CREATED_TREE_SHA);
    let ok = run(api::dispatch(
        &host,
        services::GITHUB,
        "commit_files",
        json!({
            "owner": "octocat",
            "repo": "demo",
            "branch": "feat/x",
            "parent_sha": PARENT_SHA,
            "expected_tree_sha": CREATED_TREE_SHA,
            "message": "verified tree",
            "files": [{ "path": "a.txt", "content": "hi" }]
        }),
    ))
    .unwrap();
    assert_eq!(ok["tree_sha"], CREATED_TREE_SHA);
    assert_eq!(ok["commit_sha"], "new_commit_1");

    let mismatch_host = CommitHost::with_tree_sha(CREATED_TREE_SHA);
    let err = run(api::dispatch(
        &mismatch_host,
        services::GITHUB,
        "commit_files",
        json!({
            "owner": "octocat",
            "repo": "demo",
            "branch": "feat/x",
            "parent_sha": PARENT_SHA,
            "expected_tree_sha": OTHER_TREE_SHA,
            "message": "mismatched tree",
            "files": [{ "path": "a.txt", "content": "hi" }]
        }),
    ))
    .unwrap_err();
    assert_eq!(err.code, "tree_mismatch");
    let calls = mismatch_host.calls.lock().unwrap();
    assert!(calls.iter().all(|c| !c.url.contains("/git/refs")));
    assert!(calls.iter().all(|c| !c.url.ends_with("/git/commits")));

    let invalid_host = CommitHost::new();
    let bad_sha = run(api::dispatch(
        &invalid_host,
        services::GITHUB,
        "commit_files",
        json!({
            "owner": "octocat",
            "repo": "demo",
            "branch": "feat/x",
            "parent_sha": PARENT_SHA,
            "expected_tree_sha": "not-a-sha",
            "message": "bad expected tree",
            "files": [{ "path": "a.txt", "content": "hi" }]
        }),
    ))
    .unwrap_err();
    assert_eq!(bad_sha.code, "invalid_expected_tree_sha");
    assert_eq!(invalid_host.call_count(), 0);
}

#[test]
fn read_branch_resolves_explicit_default_and_missing_branches() {
    let host = CommitHost::with_tree_sha(CREATED_TREE_SHA);
    let explicit = run(api::dispatch(
        &host,
        services::GITHUB,
        "read_branch",
        json!({ "owner": "octocat", "repo": "demo", "branch": "main" }),
    ))
    .unwrap();
    assert_eq!(explicit["branch"], "main");
    assert_eq!(explicit["commit_sha"], PARENT_SHA);
    assert_eq!(explicit["tree_sha"], CREATED_TREE_SHA);
    assert_eq!(explicit["parents"], json!([OTHER_TREE_SHA]));

    let default_res = run(api::dispatch(
        &host,
        services::GITHUB,
        "read_branch",
        json!({ "owner": "octocat", "repo": "demo" }),
    ))
    .unwrap();
    assert_eq!(default_res["branch"], "main");
    assert_eq!(default_res["commit_sha"], PARENT_SHA);
    assert_eq!(default_res["tree_sha"], CREATED_TREE_SHA);

    let missing = run(api::dispatch(
        &host,
        services::GITHUB,
        "read_branch",
        json!({ "owner": "octocat", "repo": "demo", "branch": "feat/missing" }),
    ))
    .unwrap_err();
    assert!(missing.code.contains("404") || missing.message.contains("404"));
}
