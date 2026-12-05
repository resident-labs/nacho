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

struct RecordedHttp {
    method: String,
    url: String,
    body: Option<Value>,
}

struct CommitHost {
    calls: Mutex<Vec<RecordedHttp>>,
    branch_ref_status: u16,
    patch_ref_status: u16,
    blob_counter: Mutex<u32>,
}

impl CommitHost {
    fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            branch_ref_status: 200,
            patch_ref_status: 200,
            blob_counter: Mutex::new(0),
        }
    }

    fn with_missing_branch() -> Self {
        Self {
            branch_ref_status: 404,
            ..Self::new()
        }
    }

    fn with_branch_status(status: u16) -> Self {
        Self {
            branch_ref_status: status,
            ..Self::new()
        }
    }

    fn with_patch_status(status: u16) -> Self {
        Self {
            patch_ref_status: status,
            ..Self::new()
        }
    }

    fn recorded_calls(&self) -> Vec<(String, String)> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .map(|c| (c.method.clone(), c.url.clone()))
            .collect()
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
        if method == "GET" && url.ends_with("/git/ref/heads/main") {
            return (200, json!({ "object": { "sha": "base_sha_1" } }).to_string());
        }
        if method == "GET" && url.contains("/git/ref/heads/") {
            return match self.branch_ref_status {
                200 => (
                    200,
                    json!({ "object": { "sha": "parent_sha_1" } }).to_string(),
                ),
                code => (code, json!({ "message": "Not Found" }).to_string()),
            };
        }
        if method == "GET" && url.contains("/git/commits/") {
            return (200, json!({ "tree": { "sha": "base_tree_1" } }).to_string());
        }
        if method == "POST" && url.ends_with("/git/blobs") {
            let mut counter = self.blob_counter.lock().unwrap();
            *counter += 1;
            return (201, json!({ "sha": format!("blob_sha_{}", *counter) }).to_string());
        }
        self.route_write_http(method, url)
    }

    fn route_write_http(&self, method: &str, url: &str) -> (u16, String) {
        if method == "POST" && url.ends_with("/git/trees") {
            return (201, json!({ "sha": "new_tree_1" }).to_string());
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
fn commit_files_updates_existing_branch_and_tool_dispatch_works() {
    let host = CommitHost::new();
    let req = InvokeToolReq {
        session_id: "s1".to_owned(),
        tool_name: "github_commit_files".to_owned(),
        arguments: json!({
            "owner": "octocat",
            "repo": "demo",
            "branch": "feat/x",
            "message": "Add two files",
            "files": [
                { "path": "src/a.rs", "content": "fn a() {}\n" },
                { "path": "src/b.rs", "content": "fn b() {}\n" }
            ]
        }),
    };
    let tool_res: InvokeToolRes = serde_json::from_value(
        run(api::dispatch(&host, services::GITHUB, "invoke_tool", json!(req))).unwrap(),
    )
    .unwrap();
    assert!(tool_res.ok);
    let out: Value = serde_json::from_str(&tool_res.output).unwrap();
    assert_eq!(out["branch"], "feat/x");
    assert_eq!(out["commit_sha"], "new_commit_1");
    assert_eq!(out["tree_sha"], "new_tree_1");
    assert_eq!(out["parent_sha"], "parent_sha_1");
    assert_eq!(out["files_committed"], 2);
    assert_eq!(out["files_deleted"], 0);
    assert_eq!(out["created_branch"], false);
    let calls = host.recorded_calls();
    assert_eq!(calls.len(), 7);
    assert_eq!(calls[0].0, "GET");
    assert!(calls[0].1.ends_with("/repos/octocat/demo/git/ref/heads/feat/x"));
    assert_eq!(calls[1].0, "GET");
    assert!(calls[1].1.ends_with("/repos/octocat/demo/git/commits/parent_sha_1"));
    assert_eq!(calls[6].0, "PATCH");
    assert!(calls[6].1.ends_with("/repos/octocat/demo/git/refs/heads/feat/x"));
    let patch_body = host.calls.lock().unwrap()[6].body.clone().unwrap();
    assert_eq!(patch_body["sha"], "new_commit_1");
    assert_eq!(patch_body["force"], false);
}

#[test]
fn commit_files_creates_new_branch_from_base_branch_when_missing() {
    let host = CommitHost::with_missing_branch();
    let res = run(api::dispatch(
        &host,
        services::GITHUB,
        "commit_files",
        json!({
            "owner": "octocat",
            "repo": "demo",
            "branch": "feat/new",
            "base_branch": "main",
            "message": "Initial commit on branch",
            "files": [{ "path": "README.md", "content": "hello\n" }]
        }),
    ))
    .unwrap();
    assert_eq!(res["created_branch"], true);
    assert_eq!(res["parent_sha"], "base_sha_1");
    let calls = host.recorded_calls();
    assert_eq!(calls.len(), 7);
    assert!(calls[0].1.ends_with("/git/ref/heads/feat/new"));
    assert!(calls[1].1.ends_with("/git/ref/heads/main"));
    assert_eq!(calls[6].0, "POST");
    assert!(calls[6].1.ends_with("/repos/octocat/demo/git/refs"));
    let ref_body = host.calls.lock().unwrap()[6].body.clone().unwrap();
    assert_eq!(ref_body["ref"], "refs/heads/feat/new");
    assert_eq!(ref_body["sha"], "new_commit_1");
}

#[test]
fn commit_files_handles_base64_binary_executable_mode_and_deletions() {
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
    let calls = host.calls.lock().unwrap();
    let first_blob = calls[2].body.as_ref().unwrap();
    assert_eq!(first_blob["encoding"], "base64");
    assert_eq!(first_blob["content"], payload);
    let tree_body = calls[4].body.as_ref().unwrap();
    assert_eq!(tree_body["base_tree"], "base_tree_1");
    let entries = tree_body["tree"].as_array().unwrap();
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[0]["path"], "bin/run.sh");
    assert_eq!(entries[0]["mode"], "100755");
    assert_eq!(entries[0]["sha"], "blob_sha_1");
    assert_eq!(entries[1]["path"], "bin/latest");
    assert_eq!(entries[1]["mode"], "120000");
    assert_eq!(entries[2]["path"], "old/legacy.txt");
    assert_eq!(entries[2]["mode"], "100644");
    assert!(entries[2]["sha"].is_null());
}

#[test]
fn commit_files_allows_deletion_only_commit_without_blob_uploads() {
    let host = CommitHost::new();
    let res = run(api::dispatch(
        &host,
        services::GITHUB,
        "commit_files",
        json!({
            "owner": "octocat",
            "repo": "demo",
            "branch": "feat/clean",
            "message": "Remove obsolete file",
            "deleted_paths": ["obsolete.txt"]
        }),
    ))
    .unwrap();
    assert_eq!(res["files_committed"], 0);
    assert_eq!(res["files_deleted"], 1);
    let calls = host.recorded_calls();
    assert_eq!(calls.len(), 5);
    assert!(!calls.iter().any(|(_, url)| url.ends_with("/git/blobs")));
}

#[test]
fn commit_files_rejects_invalid_and_duplicate_paths_before_http() {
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
        "bad\nline.txt",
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
                "message": "bad path",
                "files": [{ "path": bad, "content": "x" }]
            }),
        ))
        .unwrap_err();
        assert_eq!(err.code, "invalid_path", "expected invalid_path for {bad:?}");
        assert!(host.recorded_calls().is_empty());
    }
    let host = CommitHost::new();
    let err = run(api::dispatch(
        &host,
        services::GITHUB,
        "commit_files",
        json!({
            "owner": "octocat",
            "repo": "demo",
            "branch": "feat/x",
            "message": "conflict",
            "files": [{ "path": "a.txt", "content": "x" }],
            "deleted_paths": ["a.txt"]
        }),
    ))
    .unwrap_err();
    assert_eq!(err.code, "duplicate_path");
    assert!(host.recorded_calls().is_empty());
}

#[test]
fn commit_files_rejects_empty_commit_before_http() {
    let host = CommitHost::new();
    let empty_err = run(api::dispatch(
        &host,
        services::GITHUB,
        "commit_files",
        json!({
            "owner": "octocat",
            "repo": "demo",
            "branch": "feat/x",
            "message": "nothing changed"
        }),
    ))
    .unwrap_err();
    assert_eq!(empty_err.code, "empty_commit");
    assert!(host.recorded_calls().is_empty());
}

#[test]
fn commit_files_rejects_invalid_encoding_base64_and_mode() {
    let host = CommitHost::new();
    let bad_enc = run(api::dispatch(
        &host,
        services::GITHUB,
        "commit_files",
        json!({
            "owner": "octocat",
            "repo": "demo",
            "branch": "feat/x",
            "message": "bad encoding",
            "files": [{ "path": "a.txt", "content": "hi", "encoding": "hex" }]
        }),
    ))
    .unwrap_err();
    assert_eq!(bad_enc.code, "invalid_encoding");

    let bad_b64 = run(api::dispatch(
        &host,
        services::GITHUB,
        "commit_files",
        json!({
            "owner": "octocat",
            "repo": "demo",
            "branch": "feat/x",
            "message": "bad b64",
            "files": [{ "path": "a.bin", "content": "!!!not-base64!!!", "encoding": "base64" }]
        }),
    ))
    .unwrap_err();
    assert_eq!(bad_b64.code, "invalid_base64");

    let bad_mode = run(api::dispatch(
        &host,
        services::GITHUB,
        "commit_files",
        json!({
            "owner": "octocat",
            "repo": "demo",
            "branch": "feat/x",
            "message": "bad mode",
            "files": [{ "path": "a.txt", "content": "hi", "mode": "040000" }]
        }),
    ))
    .unwrap_err();
    assert_eq!(bad_mode.code, "invalid_mode");
    assert!(host.recorded_calls().is_empty());
}

#[test]
fn commit_files_enforces_per_file_and_batch_size_caps() {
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
            "message": "batch too big",
            "files": [
                { "path": "one.txt", "content": nine_mib },
                { "path": "two.txt", "content": nine_mib }
            ]
        }),
    ))
    .unwrap_err();
    assert_eq!(batch_err.code, "batch_too_large");
    assert!(host.recorded_calls().is_empty());
}

#[test]
fn commit_files_enforces_max_file_count_cap() {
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
            "message": "too many",
            "files": too_many
        }),
    ))
    .unwrap_err();
    assert_eq!(count_err.code, "too_many_files");
    assert!(host.recorded_calls().is_empty());
}

#[test]
fn commit_files_propagates_non_fast_forward_error() {
    let nff_host = CommitHost::with_patch_status(422);
    let nff_err = run(api::dispatch(
        &nff_host,
        services::GITHUB,
        "commit_files",
        json!({
            "owner": "octocat",
            "repo": "demo",
            "branch": "feat/x",
            "message": "update",
            "files": [{ "path": "a.txt", "content": "hi" }]
        }),
    ))
    .unwrap_err();
    assert_eq!(nff_err.code, "github_http_error");
    assert!(nff_err.message.contains("422"));
    assert!(nff_err.message.contains("not a fast forward"));
}

#[test]
fn commit_files_propagates_missing_and_forbidden_ref_errors() {
    let missing_host = CommitHost::with_missing_branch();
    let missing_err = run(api::dispatch(
        &missing_host,
        services::GITHUB,
        "commit_files",
        json!({
            "owner": "octocat",
            "repo": "demo",
            "branch": "feat/missing",
            "message": "update without base",
            "files": [{ "path": "a.txt", "content": "hi" }]
        }),
    ))
    .unwrap_err();
    assert_eq!(missing_err.code, "github_http_error");
    assert!(missing_err.message.contains("404"));
    assert_eq!(missing_host.recorded_calls().len(), 1);

    let forbidden_host = CommitHost::with_branch_status(403);
    let forbidden_err = run(api::dispatch(
        &forbidden_host,
        services::GITHUB,
        "commit_files",
        json!({
            "owner": "octocat",
            "repo": "demo",
            "branch": "feat/x",
            "base_branch": "main",
            "message": "should not fall back on 403",
            "files": [{ "path": "a.txt", "content": "hi" }]
        }),
    ))
    .unwrap_err();
    assert_eq!(forbidden_err.code, "github_http_error");
    assert!(forbidden_err.message.contains("403"));
    assert_eq!(forbidden_host.recorded_calls().len(), 1);
}
