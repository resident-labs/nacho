#![allow(clippy::expect_used, clippy::unwrap_used)]

use nacho_contracts::services;
use serde_json::{Value, json};

use crate::api;
use crate::tests_list::{configured_host, run};

fn repo_payload(method: &str, owner: &str, repo: &str) -> Value {
    match method {
        "get_file" => json!({ "owner": owner, "repo": repo, "path": "README.md" }),
        "put_file" => json!({
            "owner": owner,
            "repo": repo,
            "path": "README.md",
            "content": "hi",
            "message": "update"
        }),
        "create_branch" => json!({
            "owner": owner,
            "repo": repo,
            "branch": "feat/new",
            "from_branch": "main"
        }),
        "create_pr" => json!({
            "owner": owner,
            "repo": repo,
            "title": "Test PR",
            "head": "feat/new"
        }),
        "read_pr" | "merge_pr" => json!({ "owner": owner, "repo": repo, "number": 1 }),
        "create_issue" => json!({ "owner": owner, "repo": repo, "title": "Test issue" }),
        "comment_issue" => json!({
            "owner": owner,
            "repo": repo,
            "number": 1,
            "body": "hello"
        }),
        _ => json!({ "owner": owner, "repo": repo }),
    }
}

#[test]
fn malformed_owner_and_repo_rejected_without_http_calls() {
    let host = configured_host();
    let methods = [
        "get_file",
        "put_file",
        "create_branch",
        "list_prs",
        "list_issues",
        "create_pr",
        "read_pr",
        "merge_pr",
        "create_issue",
        "comment_issue",
    ];
    let bad_segments = ["", ".", "..", "a/b", "a?b", "a#b", "a\\b"];
    for method in methods {
        for bad in bad_segments {
            for (owner, repo) in [(bad, "demo"), ("octocat", bad)] {
                let payload = repo_payload(method, owner, repo);
                let err = run(api::dispatch(&host, services::GITHUB, method, payload)).unwrap_err();
                assert_eq!(err.code, "invalid_argument");
            }
        }
    }
    assert!(host.take_urls().is_empty());
}

#[test]
fn file_path_traversal_and_control_chars_rejected_without_http_calls() {
    let host = configured_host();
    let bad_paths = [
        "",
        "/",
        "dir/",
        ".",
        "..",
        "../secret",
        "a/../b",
        "a/./b",
        "a//b",
        "a\\b",
        "a\0b",
    ];
    for bad in bad_paths {
        let get_err = run(api::dispatch(
            &host,
            services::GITHUB,
            "get_file",
            json!({ "owner": "octocat", "repo": "demo", "path": bad }),
        ))
        .unwrap_err();
        assert_eq!(get_err.code, "invalid_argument");

        let put_err = run(api::dispatch(
            &host,
            services::GITHUB,
            "put_file",
            json!({
                "owner": "octocat",
                "repo": "demo",
                "path": bad,
                "content": "hi",
                "message": "update"
            }),
        ))
        .unwrap_err();
        assert_eq!(put_err.code, "invalid_argument");
    }
    assert!(host.take_urls().is_empty());
}

#[test]
fn invalid_ref_and_branch_rejected_without_http_calls() {
    let host = configured_host();
    let bad_refs = [
        "/main",
        "main/",
        "..",
        "a/../b",
        "a/./b",
        "a\\b",
        "main branch",
        "main\nx",
    ];
    let empty_err = run(api::dispatch(
        &host,
        services::GITHUB,
        "create_branch",
        json!({ "owner": "octocat", "repo": "demo", "branch": "feat/x", "from_branch": "" }),
    ))
    .unwrap_err();
    assert_eq!(empty_err.code, "invalid_argument");

    for bad in bad_refs {
        let cases = [
            (
                "create_branch",
                json!({ "owner": "octocat", "repo": "demo", "branch": "feat/x", "from_branch": bad }),
            ),
            (
                "get_file",
                json!({ "owner": "octocat", "repo": "demo", "path": "README.md", "ref_name": bad }),
            ),
            (
                "put_file",
                json!({
                    "owner": "octocat",
                    "repo": "demo",
                    "path": "README.md",
                    "content": "hi",
                    "message": "update",
                    "branch": bad
                }),
            ),
        ];
        for (method, payload) in cases {
            let err = run(api::dispatch(&host, services::GITHUB, method, payload)).unwrap_err();
            assert_eq!(err.code, "invalid_argument");
        }
    }
    assert!(host.take_urls().is_empty());
}

#[test]
fn invalid_state_rejected_without_http_calls() {
    let host = configured_host();
    let bad_states = ["open&per_page=1", "OPEN", "", "closed#x", "all?page=2"];
    for method in ["list_prs", "list_issues"] {
        for state in bad_states {
            let err = run(api::dispatch(
                &host,
                services::GITHUB,
                method,
                json!({ "owner": "octocat", "repo": "demo", "state": state }),
            ))
            .unwrap_err();
            assert_eq!(err.code, "invalid_argument");
        }
    }
    assert!(host.take_urls().is_empty());
}

#[test]
fn zero_number_rejected_without_http_calls() {
    let host = configured_host();
    for (method, payload) in [
        (
            "read_pr",
            json!({ "owner": "octocat", "repo": "demo", "number": 0 }),
        ),
        (
            "merge_pr",
            json!({ "owner": "octocat", "repo": "demo", "number": 0 }),
        ),
        (
            "comment_issue",
            json!({ "owner": "octocat", "repo": "demo", "number": 0, "body": "hi" }),
        ),
    ] {
        let err = run(api::dispatch(&host, services::GITHUB, method, payload)).unwrap_err();
        assert_eq!(err.code, "invalid_argument");
    }
    assert!(host.take_urls().is_empty());
}

#[test]
fn dot_github_repo_and_encoded_file_path_succeed() {
    let host = configured_host();
    host.enqueue(
        200,
        json!({ "path": "docs/my file.md", "sha": "abc", "content": "aGk=" }),
    );
    let file = run(api::dispatch(
        &host,
        services::GITHUB,
        "get_file",
        json!({
            "owner": "org",
            "repo": ".github",
            "path": "docs/my file.md",
            "ref_name": "feat/x"
        }),
    ))
    .unwrap();
    assert_eq!(file["content"], "hi");
    assert_eq!(
        host.take_urls(),
        vec!["https://api.github.com/repos/org/.github/contents/docs/my%20file.md?ref=feat%2Fx"]
    );

    host.enqueue(200, json!([]));
    run(api::dispatch(
        &host,
        services::GITHUB,
        "list_prs",
        json!({ "owner": "org", "repo": ".github", "state": "closed" }),
    ))
    .unwrap();
    assert_eq!(
        host.take_urls(),
        vec!["https://api.github.com/repos/org/.github/pulls?state=closed&per_page=20&page=1"]
    );
}

#[test]
fn create_branch_encodes_dot_github_repo_and_from_branch_segments() {
    let host = configured_host();
    host.enqueue(200, json!({ "object": { "sha": "deadbeef" } }));
    host.enqueue(
        201,
        json!({ "ref": "refs/heads/feat/new", "object": { "sha": "deadbeef" } }),
    );
    let created = run(api::dispatch(
        &host,
        services::GITHUB,
        "create_branch",
        json!({
            "owner": "org",
            "repo": ".github",
            "branch": "fix-#12",
            "from_branch": "feat/a%20b"
        }),
    ))
    .unwrap();
    assert_eq!(created["sha"], "deadbeef");
    assert_eq!(
        host.take_urls(),
        vec![
            "https://api.github.com/repos/org/.github/git/ref/heads/feat/a%2520b",
            "https://api.github.com/repos/org/.github/git/refs",
        ]
    );
}

#[test]
fn literal_punctuation_in_repo_and_file_paths_succeeds() {
    let host = configured_host();
    host.enqueue(
        200,
        json!({ "path": "docs/q?a#1.md", "sha": "abc", "content": "aGk=" }),
    );
    let file = run(api::dispatch(
        &host,
        services::GITHUB,
        "get_file",
        json!({
            "owner": "org",
            "repo": "foo..bar",
            "path": "/docs/q?a#1.md"
        }),
    ))
    .unwrap();
    assert_eq!(file["content"], "hi");
    assert_eq!(
        host.take_urls(),
        vec!["https://api.github.com/repos/org/foo..bar/contents/docs/q%3Fa%231.md"]
    );
}
