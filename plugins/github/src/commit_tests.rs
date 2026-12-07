#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use nacho_contracts::github::{GithubAuthMode, GithubConfigureReq};
use nacho_contracts::http::{HttpRequest, HttpResponse};
use nacho_contracts::services;
use nacho_contracts::storage::{KvDeleteReq, KvGetReq, KvGetRes, KvPutReq};
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes};
use serde_json::{Value, json};

use crate::api;
use crate::commit::{
    CommitFileInput, CommitFilesArgs, FileEncoding, FileMode, MAX_BATCH_BYTES, MAX_FILE_BYTES,
    MAX_FILES_PER_COMMIT, commit_files,
};
use crate::host::{Host, HostError, HostFuture};

const PARENT_SHA: &str = "1111111111111111111111111111111111111111";
const OTHER_SHA: &str = "2222222222222222222222222222222222222222";
const BASE_TREE_SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const NEW_TREE_SHA: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const NEW_COMMIT_SHA: &str = "cccccccccccccccccccccccccccccccccccccccc";

#[derive(Debug, Clone)]
struct RecordedCall {
    method: String,
    url: String,
    body: Option<Value>,
}

#[derive(Default)]
struct FakeHost {
    kv: Mutex<BTreeMap<(String, String), Value>>,
    calls: Mutex<Vec<RecordedCall>>,
    responses: Mutex<VecDeque<(u16, Value)>>,
}

impl FakeHost {
    fn configured() -> Self {
        let host = Self::default();
        let cfg = GithubConfigureReq {
            token: "ghs_test_token".to_owned(),
            auth_mode: GithubAuthMode::Token,
            app_id: None,
            installation_id: None,
            api_base: None,
        };
        run(api::dispatch(&host, services::GITHUB, "configure", json!(cfg))).unwrap();
        host.calls.lock().unwrap().clear();
        host
    }

    fn enqueue(&self, status: u16, body: Value) {
        self.responses.lock().unwrap().push_back((status, body));
    }

    fn recorded(&self) -> Vec<RecordedCall> {
        self.calls.lock().unwrap().clone()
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
        if req.url.ends_with("/user") {
            return Ok(http_ok(200, json!({"login": "octocat"})));
        }
        let parsed = req
            .body
            .as_deref()
            .map(|raw| serde_json::from_str::<Value>(raw).unwrap());
        self.calls.lock().unwrap().push(RecordedCall {
            method: req.method,
            url: req.url,
            body: parsed,
        });
        let (status, body) = self
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .expect("missing mocked GitHub HTTP response");
        Ok(http_ok(status, body))
    }
}

fn http_ok(status: u16, body: Value) -> Value {
    serde_json::to_value(HttpResponse {
        status,
        headers: BTreeMap::new(),
        body: body.to_string(),
    })
    .unwrap()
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
            services::ACCOUNTS if method == "register" => Ok(Value::Null),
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

fn sample_args() -> CommitFilesArgs {
    CommitFilesArgs {
        owner: "octocat".to_owned(),
        repo: "demo".to_owned(),
        branch: "main".to_owned(),
        parent_sha: PARENT_SHA.to_owned(),
        message: "Update files".to_owned(),
        files: vec![CommitFileInput {
            path: "README.md".to_owned(),
            content: "hello".to_owned(),
            encoding: FileEncoding::Utf8,
            mode: FileMode::Normal,
        }],
        deleted_paths: Vec::new(),
        create_branch: false,
        expected_tree_sha: None,
    }
}

fn enqueue_existing_branch_commit(host: &FakeHost, blob_count: usize) {
    host.enqueue(200, json!({"object": {"sha": PARENT_SHA}}));
    enqueue_git_objects(host, blob_count);
    host.enqueue(200, json!({"object": {"sha": NEW_COMMIT_SHA}}));
}

fn enqueue_git_objects(host: &FakeHost, blob_count: usize) {
    host.enqueue(200, json!({"tree": {"sha": BASE_TREE_SHA}}));
    for idx in 0..blob_count {
        host.enqueue(201, json!({"sha": format!("blob-sha-{idx}")}));
    }
    host.enqueue(201, json!({"sha": NEW_TREE_SHA}));
    host.enqueue(201, json!({"sha": NEW_COMMIT_SHA}));
}

#[test]
fn commits_utf8_base64_modes_and_deletions_with_head_check() {
    let host = FakeHost::configured();
    enqueue_existing_branch_commit(&host, 3);
    let b64 = STANDARD.encode([0_u8, 159, 146, 150]);
    let args = CommitFilesArgs {
        files: vec![
            CommitFileInput {
                path: "src/lib.rs".to_owned(),
                content: "pub fn ok() {}\n".to_owned(),
                encoding: FileEncoding::Utf8,
                mode: FileMode::Normal,
            },
            CommitFileInput {
                path: "bin/run.sh".to_owned(),
                content: b64.clone(),
                encoding: FileEncoding::Base64,
                mode: FileMode::Executable,
            },
            CommitFileInput {
                path: "current".to_owned(),
                content: "src/lib.rs".to_owned(),
                encoding: FileEncoding::Utf8,
                mode: FileMode::Symlink,
            },
        ],
        deleted_paths: vec!["old/removed.txt".to_owned()],
        ..sample_args()
    };

    let res = run(commit_files(&host, args)).unwrap();
    assert_eq!(res["commit_sha"], NEW_COMMIT_SHA);
    assert_eq!(res["tree_sha"], NEW_TREE_SHA);
    assert_eq!(res["files_committed"], 3);
    assert_eq!(res["files_deleted"], 1);
    assert_eq!(res["created_branch"], false);

    let calls = host.recorded();
    assert_eq!(calls.len(), 8);
    assert_eq!(calls[0].method, "GET");
    assert!(calls[0].url.ends_with("/repos/octocat/demo/git/ref/heads/main"));
    assert!(calls[1].url.ends_with(&format!("/git/commits/{PARENT_SHA}")));
    assert_blob_and_tree_payloads(&calls, &b64);
    assert_commit_and_ref_payloads(&calls);
}

fn assert_blob_and_tree_payloads(calls: &[RecordedCall], b64: &str) {
    assert_eq!(calls[2].body.as_ref().unwrap()["encoding"], "utf-8");
    assert_eq!(calls[3].body.as_ref().unwrap()["encoding"], "base64");
    assert_eq!(calls[3].body.as_ref().unwrap()["content"], b64);
    let tree_req = calls[5].body.as_ref().unwrap();
    assert_eq!(tree_req["base_tree"], BASE_TREE_SHA);
    assert_eq!(
        tree_req["tree"],
        json!([
            {"path": "src/lib.rs", "mode": "100644", "type": "blob", "sha": "blob-sha-0"},
            {"path": "bin/run.sh", "mode": "100755", "type": "blob", "sha": "blob-sha-1"},
            {"path": "current", "mode": "120000", "type": "blob", "sha": "blob-sha-2"},
            {"path": "old/removed.txt", "mode": "100644", "type": "blob", "sha": Value::Null},
        ])
    );
}

fn assert_commit_and_ref_payloads(calls: &[RecordedCall]) {
    let commit_req = calls[6].body.as_ref().unwrap();
    assert_eq!(commit_req["message"], "Update files");
    assert_eq!(commit_req["tree"], NEW_TREE_SHA);
    assert_eq!(commit_req["parents"], json!([PARENT_SHA]));
    assert_eq!(calls[7].method, "PATCH");
    assert!(calls[7].url.ends_with("/repos/octocat/demo/git/refs/heads/main"));
    let ref_req = calls[7].body.as_ref().unwrap();
    assert_eq!(ref_req["sha"], NEW_COMMIT_SHA);
    assert_eq!(ref_req["force"], false);
}

#[test]
fn create_branch_skips_head_check_and_posts_ref() {
    let host = FakeHost::configured();
    enqueue_git_objects(&host, 1);
    host.enqueue(201, json!({"ref": "refs/heads/feat/new"}));
    let args = CommitFilesArgs {
        branch: "feat/new".to_owned(),
        create_branch: true,
        ..sample_args()
    };

    let res = run(commit_files(&host, args)).unwrap();
    assert_eq!(res["created_branch"], true);
    let calls = host.recorded();
    assert_eq!(calls.len(), 5);
    assert_eq!(calls[0].method, "GET");
    assert!(calls[0].url.ends_with(&format!("/git/commits/{PARENT_SHA}")));
    assert_eq!(calls[4].method, "POST");
    assert!(calls[4].url.ends_with("/repos/octocat/demo/git/refs"));
    assert_eq!(calls[4].body.as_ref().unwrap()["ref"], "refs/heads/feat/new");
    assert_eq!(calls[4].body.as_ref().unwrap()["sha"], NEW_COMMIT_SHA);
}

#[test]
fn accepts_double_dot_repo_name_and_encodes_branch_segments() {
    let host = FakeHost::configured();
    enqueue_existing_branch_commit(&host, 1);
    let args = CommitFilesArgs {
        repo: "demo..repo".to_owned(),
        branch: "feat/a#b%c".to_owned(),
        ..sample_args()
    };

    run(commit_files(&host, args)).unwrap();
    let calls = host.recorded();
    assert!(calls[0]
        .url
        .ends_with("/repos/octocat/demo..repo/git/ref/heads/feat/a%23b%25c"));
    assert!(calls[5]
        .url
        .ends_with("/repos/octocat/demo..repo/git/refs/heads/feat/a%23b%25c"));
}

#[test]
fn fails_fast_when_branch_tip_differs_from_parent_sha() {
    let host = FakeHost::configured();
    host.enqueue(200, json!({"object": {"sha": OTHER_SHA}}));

    let err = run(commit_files(&host, sample_args())).unwrap_err();
    assert_eq!(err.code, "branch_head_mismatch");
    assert_eq!(host.recorded().len(), 1);
}

#[test]
fn fails_fast_when_existing_branch_is_missing() {
    let host = FakeHost::configured();
    host.enqueue(404, json!({"message": "Not Found"}));

    let err = run(commit_files(&host, sample_args())).unwrap_err();
    assert_eq!(err.code, "branch_head_check_failed");
    assert!(err.message.contains("404"));
    assert_eq!(host.recorded().len(), 1);
}

#[test]
fn propagates_concurrent_non_fast_forward_conflict_on_patch() {
    let host = FakeHost::configured();
    host.enqueue(200, json!({"object": {"sha": PARENT_SHA}}));
    enqueue_git_objects(&host, 1);
    host.enqueue(422, json!({"message": "Update is not a fast forward"}));

    let err = run(commit_files(&host, sample_args())).unwrap_err();
    assert_eq!(err.code, "github_http_error");
    assert!(err.message.contains("422"));
}

#[test]
fn propagates_existing_branch_conflict_when_creating_branch() {
    let host = FakeHost::configured();
    enqueue_git_objects(&host, 1);
    host.enqueue(422, json!({"message": "Reference already exists"}));
    let args = CommitFilesArgs {
        create_branch: true,
        ..sample_args()
    };

    let err = run(commit_files(&host, args)).unwrap_err();
    assert_eq!(err.code, "github_http_error");
    assert!(err.message.contains("422"));
}

#[test]
fn rejects_empty_changeset_and_blank_message_before_http() {
    let host = FakeHost::configured();
    let empty = CommitFilesArgs {
        files: Vec::new(),
        deleted_paths: Vec::new(),
        ..sample_args()
    };
    assert_eq!(run(commit_files(&host, empty)).unwrap_err().code, "empty_commit");

    let blank = CommitFilesArgs {
        message: "   \n\t  ".to_owned(),
        ..sample_args()
    };
    assert_eq!(run(commit_files(&host, blank)).unwrap_err().code, "invalid_message");
    assert!(host.recorded().is_empty());
}

#[test]
fn rejects_invalid_repo_branch_and_parent_sha_before_http() {
    let host = FakeHost::configured();
    for bad_repo in ["", ".", "..", "a/b", "a?b", "a#b"] {
        let args = CommitFilesArgs {
            repo: bad_repo.to_owned(),
            ..sample_args()
        };
        assert_eq!(
            run(commit_files(&host, args)).unwrap_err().code,
            "invalid_argument",
            "repo `{bad_repo}` should be rejected"
        );
    }
    for bad_branch in [
        "",
        "/main",
        "main/",
        "feat//x",
        "feat/../x",
        "feat\\x",
        "release/v1..2",
        "topic.lock",
        "feat/.hidden",
        "feat/a@{b}",
        "feat/a~1",
        "feat/a^1",
        "feat/a:b",
        "feat/a?b",
        "feat/a*b",
        "feat/a[b",
        "feat/end.",
        "@",
    ] {
        for create_branch in [false, true] {
            let args = CommitFilesArgs {
                branch: bad_branch.to_owned(),
                create_branch,
                ..sample_args()
            };
            assert_eq!(
                run(commit_files(&host, args)).unwrap_err().code,
                "invalid_argument",
                "branch `{bad_branch}` (create_branch={create_branch}) should be rejected"
            );
        }
    }
    for bad_sha in ["", "abc", "111111111111111111111111111111111111111G", "111111111111111111111111111111111111111A"] {
        let args = CommitFilesArgs {
            parent_sha: bad_sha.to_owned(),
            ..sample_args()
        };
        assert_eq!(
            run(commit_files(&host, args)).unwrap_err().code,
            "invalid_parent_sha",
            "sha `{bad_sha}` should be rejected"
        );
    }
    assert!(host.recorded().is_empty());
}

#[test]
fn rejects_unnormalized_and_duplicate_paths_before_http() {
    let host = FakeHost::configured();
    for bad_path in ["", "/a", "a/", "a//b", "./a", "a/../b", ".git/config", "a\\b"] {
        let args = CommitFilesArgs {
            files: vec![CommitFileInput {
                path: bad_path.to_owned(),
                content: "x".to_owned(),
                encoding: FileEncoding::Utf8,
                mode: FileMode::Normal,
            }],
            ..sample_args()
        };
        assert_eq!(
            run(commit_files(&host, args)).unwrap_err().code,
            "invalid_path",
            "path `{bad_path}` should be rejected"
        );
    }
    let dup_files = CommitFilesArgs {
        files: vec![
            CommitFileInput {
                path: "a.txt".to_owned(),
                content: "1".to_owned(),
                encoding: FileEncoding::Utf8,
                mode: FileMode::Normal,
            },
            CommitFileInput {
                path: "a.txt".to_owned(),
                content: "2".to_owned(),
                encoding: FileEncoding::Utf8,
                mode: FileMode::Normal,
            },
        ],
        ..sample_args()
    };
    assert_eq!(run(commit_files(&host, dup_files)).unwrap_err().code, "duplicate_path");

    let cross_dup = CommitFilesArgs {
        deleted_paths: vec!["README.md".to_owned()],
        ..sample_args()
    };
    assert_eq!(run(commit_files(&host, cross_dup)).unwrap_err().code, "duplicate_path");
    assert!(host.recorded().is_empty());
}

#[test]
fn rejects_size_entry_count_and_base64_violations_before_http() {
    let host = FakeHost::configured();
    let too_many = CommitFilesArgs {
        files: Vec::new(),
        deleted_paths: (0..=MAX_FILES_PER_COMMIT).map(|i| format!("f{i}.txt")).collect(),
        ..sample_args()
    };
    assert_eq!(run(commit_files(&host, too_many)).unwrap_err().code, "too_many_files");

    let oversized = CommitFilesArgs {
        files: vec![CommitFileInput {
            path: "big.bin".to_owned(),
            content: "a".repeat(MAX_FILE_BYTES + 1),
            encoding: FileEncoding::Utf8,
            mode: FileMode::Normal,
        }],
        ..sample_args()
    };
    assert_eq!(run(commit_files(&host, oversized)).unwrap_err().code, "file_too_large");

    let bad_b64 = CommitFilesArgs {
        files: vec![CommitFileInput {
            path: "bad.bin".to_owned(),
            content: "%%%not-base64%%%".to_owned(),
            encoding: FileEncoding::Base64,
            mode: FileMode::Normal,
        }],
        ..sample_args()
    };
    assert_eq!(run(commit_files(&host, bad_b64)).unwrap_err().code, "invalid_base64");

    let half_plus = (MAX_BATCH_BYTES / 2) + 1;
    let over_batch = CommitFilesArgs {
        files: vec![
            CommitFileInput {
                path: "p1.bin".to_owned(),
                content: "x".repeat(half_plus),
                encoding: FileEncoding::Utf8,
                mode: FileMode::Normal,
            },
            CommitFileInput {
                path: "p2.bin".to_owned(),
                content: "y".repeat(half_plus),
                encoding: FileEncoding::Utf8,
                mode: FileMode::Normal,
            },
        ],
        ..sample_args()
    };
    assert_eq!(run(commit_files(&host, over_batch)).unwrap_err().code, "batch_too_large");
    assert!(host.recorded().is_empty());
}

#[test]
fn dispatch_rejects_invalid_mode_and_runs_github_commit_files_tool() {
    let host = FakeHost::configured();
    let bad_mode = json!({
        "owner": "octocat",
        "repo": "demo",
        "branch": "main",
        "parent_sha": PARENT_SHA,
        "message": "bad mode",
        "files": [{"path": "a.txt", "content": "x", "mode": "100600"}]
    });
    assert!(run(api::dispatch(&host, services::GITHUB, "commit_files", bad_mode)).is_err());
    assert!(host.recorded().is_empty());

    enqueue_existing_branch_commit(&host, 1);
    let call = InvokeToolReq {
        session_id: "s1".to_owned(),
        tool_name: "github_commit_files".to_owned(),
        arguments: json!({
            "owner": "octocat",
            "repo": "demo",
            "branch": "main",
            "parent_sha": PARENT_SHA,
            "message": "Tool commit",
            "files": [{"path": "README.md", "content": "hi"}]
        }),
        parent_call_id: None,
    };
    let res: InvokeToolRes = serde_json::from_value(
        run(api::dispatch(&host, services::GITHUB, "invoke_tool", json!(call))).unwrap(),
    )
    .unwrap();
    assert!(res.ok);
    assert!(res.summary.contains("Committed 1 file(s), deleted 0 file(s) on main"));
    assert!(res.output.contains(NEW_COMMIT_SHA));
}

#[test]
fn verifies_expected_tree_sha_before_publishing_ref() {
    let host = FakeHost::configured();
    let bad = CommitFilesArgs {
        expected_tree_sha: Some("not-a-sha".to_owned()),
        ..sample_args()
    };
    assert_eq!(
        run(commit_files(&host, bad)).unwrap_err().code,
        "invalid_expected_tree_sha"
    );
    assert!(host.recorded().is_empty());

    host.enqueue(200, json!({"object": {"sha": PARENT_SHA}}));
    host.enqueue(200, json!({"tree": {"sha": BASE_TREE_SHA}}));
    host.enqueue(201, json!({"sha": "blob-sha-0"}));
    host.enqueue(201, json!({"sha": NEW_TREE_SHA}));
    let mismatch = CommitFilesArgs {
        expected_tree_sha: Some(OTHER_SHA.to_owned()),
        ..sample_args()
    };
    assert_eq!(
        run(commit_files(&host, mismatch)).unwrap_err().code,
        "tree_mismatch"
    );
    assert_eq!(host.recorded().len(), 4);

    let host_ok = FakeHost::configured();
    enqueue_existing_branch_commit(&host_ok, 1);
    let matched = CommitFilesArgs {
        expected_tree_sha: Some(NEW_TREE_SHA.to_owned()),
        ..sample_args()
    };
    let res = run(commit_files(&host_ok, matched)).unwrap();
    assert_eq!(res["tree_sha"], NEW_TREE_SHA);
    assert_eq!(res["commit_sha"], NEW_COMMIT_SHA);
}
