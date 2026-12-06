#![allow(clippy::expect_used, clippy::unwrap_used)]

use nacho_contracts::services;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes};
use serde_json::{Value, json};

use crate::api;
use crate::tests_list::{configured_host, run};
use crate::tools;

#[test]
fn read_issue_returns_open_summary_and_body() {
    let host = configured_host();
    host.enqueue(
        200,
        json!({
            "number": 7,
            "title": "Crash on empty input",
            "state": "open",
            "user": { "login": "alice" },
            "labels": [{ "name": "bug" }, { "name": "triage" }],
            "body": "Steps to reproduce",
            "html_url": "https://github.com/octocat/demo/issues/7"
        }),
    );
    let open = run(api::dispatch(
        &host,
        services::GITHUB,
        "read_issue",
        json!({ "owner": "octocat", "repo": "demo", "number": 7 }),
    ))
    .unwrap();
    assert_eq!(open["number"], 7);
    assert_eq!(open["title"], "Crash on empty input");
    assert_eq!(open["state"], "open");
    assert_eq!(open["author"], "alice");
    assert_eq!(open["labels"], json!(["bug", "triage"]));
    assert_eq!(open["body"], "Steps to reproduce");
    assert_eq!(open["html_url"], "https://github.com/octocat/demo/issues/7");
    assert_eq!(
        host.take_urls(),
        vec!["https://api.github.com/repos/octocat/demo/issues/7"]
    );
}

#[test]
fn read_issue_returns_closed_summary_with_nullable_fields() {
    let host = configured_host();
    host.enqueue(
        200,
        json!({
            "number": 8,
            "title": "Old issue",
            "state": "closed",
            "user": null,
            "labels": [],
            "body": null,
            "html_url": "https://github.com/octocat/demo/issues/8"
        }),
    );
    let closed = run(api::dispatch(
        &host,
        services::GITHUB,
        "read_issue",
        json!({ "owner": "octocat", "repo": "demo", "number": 8 }),
    ))
    .unwrap();
    assert_eq!(closed["number"], 8);
    assert_eq!(closed["state"], "closed");
    assert!(closed["author"].is_null());
    assert_eq!(closed["labels"], json!([]));
    assert!(closed["body"].is_null());
    assert_eq!(
        closed["html_url"],
        "https://github.com/octocat/demo/issues/8"
    );
    assert_eq!(
        host.take_urls(),
        vec!["https://api.github.com/repos/octocat/demo/issues/8"]
    );
}

#[test]
fn read_issue_rejects_zero_number_and_malformed_repo_segments() {
    let host = configured_host();
    let bad_inputs = [
        json!({ "owner": "octocat", "repo": "demo", "number": 0 }),
        json!({ "owner": "", "repo": "demo", "number": 1 }),
        json!({ "owner": ".", "repo": "demo", "number": 1 }),
        json!({ "owner": "..", "repo": "demo", "number": 1 }),
        json!({ "owner": "a/b", "repo": "demo", "number": 1 }),
        json!({ "owner": "octocat", "repo": "", "number": 1 }),
        json!({ "owner": "octocat", "repo": ".", "number": 1 }),
        json!({ "owner": "octocat", "repo": "a..b", "number": 1 }),
        json!({ "owner": "octocat", "repo": "a/b", "number": 1 }),
        json!({ "owner": "octocat", "repo": "bad repo", "number": 1 }),
        json!({ "owner": "octo\ncat", "repo": "demo", "number": 1 }),
    ];
    for input in bad_inputs {
        let err = run(api::dispatch(&host, services::GITHUB, "read_issue", input)).unwrap_err();
        assert_eq!(err.code, "invalid_argument");
    }
    assert!(host.take_urls().is_empty());
}

#[test]
fn read_issue_rejects_pull_request_number() {
    let host = configured_host();
    host.enqueue(
        200,
        json!({
            "number": 42,
            "title": "A pull request",
            "state": "open",
            "pull_request": { "url": "https://api.github.com/repos/octocat/demo/pulls/42" },
            "html_url": "https://github.com/octocat/demo/pull/42"
        }),
    );
    let err = run(api::dispatch(
        &host,
        services::GITHUB,
        "read_issue",
        json!({ "owner": "octocat", "repo": "demo", "number": 42 }),
    ))
    .unwrap_err();
    assert_eq!(err.code, "not_an_issue");
    assert!(err.message.contains("read_pr"));
    assert_eq!(
        host.take_urls(),
        vec!["https://api.github.com/repos/octocat/demo/issues/42"]
    );
}

#[test]
fn github_read_issue_tool_invokes_read_issue_and_exposes_schema() {
    let defs = tools::tool_defs();
    let def = defs.iter().find(|d| d.name == "github_read_issue").unwrap();
    assert_eq!(def.parameters["properties"]["number"]["type"], "integer");
    assert_eq!(def.parameters["properties"]["number"]["minimum"], 1);
    assert_eq!(
        def.parameters["required"],
        json!(["owner", "repo", "number"])
    );

    let host = configured_host();
    host.enqueue(
        200,
        json!({
            "number": 19,
            "title": "Document read_issue",
            "state": "closed",
            "user": { "login": "bob" },
            "labels": [{ "name": "docs" }],
            "body": "Fixed in #20",
            "html_url": "https://github.com/octocat/demo/issues/19"
        }),
    );
    let call = InvokeToolReq {
        session_id: "s1".to_owned(),
        tool_name: "github_read_issue".to_owned(),
        arguments: json!({ "owner": "octocat", "repo": "demo", "number": 19 }),
        parent_call_id: None,
    };
    let res: InvokeToolRes = serde_json::from_value(
        run(api::dispatch(
            &host,
            services::GITHUB,
            "invoke_tool",
            json!(call),
        ))
        .unwrap(),
    )
    .unwrap();
    assert!(res.ok);
    assert_eq!(res.summary, "Read issue #19");
    let parsed: Value = serde_json::from_str(&res.output).unwrap();
    assert_eq!(parsed["number"], 19);
    assert_eq!(parsed["state"], "closed");
    assert_eq!(parsed["body"], "Fixed in #20");
    assert_eq!(
        host.take_urls(),
        vec!["https://api.github.com/repos/octocat/demo/issues/19"]
    );
}
