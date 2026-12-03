use super::*;

#[test]
fn sandbox_ensure_fetches_compute_status_and_returns_ready() {
    let body = json!({
        "session_id": "s-cf-1",
        "runtime_id": "cloudflare",
        "state": "isolate_only",
        "tier": "isolate",
        "instance_size": "standard-1"
    });
    let host = with_http(body);
    let res = dispatch(&host, "sandbox_ensure", json!({ "session_id": "s-cf-1" })).expect("ensure");
    assert_eq!(res["session_id"], "s-cf-1");
    assert_eq!(res["runtime_id"], RUNTIME_ID);
    assert_eq!(res["ready"], true);
    assert_eq!(res["detail"], "acct (isolate, standard-1)");
    let reqs = host.http_requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0]["method"], "GET");
    assert_eq!(
        reqs[0]["url"],
        format!("{}/sessions/s-cf-1/compute/status", worker_url())
    );
    assert_eq!(reqs[0]["headers"]["authorization"], "Bearer tok-secret");
}

#[test]
fn sandbox_ensure_propagates_worker_http_errors_and_unconfigured() {
    let unconfigured = FakeHost::default();
    let err = dispatch(&unconfigured, "sandbox_ensure", json!({ "session_id": "s-1" }))
        .expect_err("unconfigured");
    assert_eq!(err.code, "cloudflare_unconfigured");

    let host = with_config();
    *host.http.lock().unwrap() = Some(json!({
        "status": 503,
        "headers": {},
        "body": "worker unavailable"
    }));
    let err = dispatch(&host, "sandbox_ensure", json!({ "session_id": "s-1" }))
        .expect_err("503 should fail");
    assert_eq!(err.code, "cloudflare_http");
    assert!(err.message.contains("503"));
}

#[test]
fn sandbox_rejects_invalid_session_ids() {
    let host = with_config();
    for bad in ["", ".", "..", "a/b", "a?b", "a#b", "a b"] {
        let err = dispatch(&host, "sandbox_ensure", json!({ "session_id": bad }))
            .expect_err("invalid session id");
        assert_eq!(err.code, "invalid_input", "for {bad:?}");
    }
}

#[test]
fn sandbox_list_tools_forwards_to_remote_tools_service() {
    let tools_reply = json!({
        "tools": [
            { "name": "read_file", "description": "Read file" },
            { "name": "run_command", "description": "Run command" }
        ]
    });
    let host = with_http(tools_reply.clone());
    let res = dispatch(
        &host,
        "sandbox_list_tools",
        json!({ "session_id": "s-cf-tools" }),
    )
    .expect("list_tools");
    assert_eq!(res, tools_reply);
    let reqs = host.http_requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0]["method"], "POST");
    assert_eq!(
        reqs[0]["url"],
        format!(
            "{}/sessions/s-cf-tools/service/{}/list_defs",
            worker_url(),
            services::TOOLS
        )
    );
    assert_eq!(reqs[0]["headers"]["authorization"], "Bearer tok-secret");
}

#[test]
fn sandbox_invoke_tool_forwards_to_remote_tools_service() {
    let invoke_reply = json!({
        "ok": true,
        "summary": "ran",
        "output": "hello from cf"
    });
    let host = with_http(invoke_reply.clone());
    let req = json!({
        "session_id": "s-cf-exec",
        "tool_name": "run_command",
        "arguments": { "command": "echo hello from cf" }
    });
    let res = dispatch(&host, "sandbox_invoke_tool", req.clone()).expect("invoke_tool");
    assert_eq!(res, invoke_reply);
    let reqs = host.http_requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0]["method"], "POST");
    assert_eq!(
        reqs[0]["url"],
        format!(
            "{}/sessions/s-cf-exec/service/{}/invoke",
            worker_url(),
            services::TOOLS
        )
    );
    let sent_body: Value = serde_json::from_str(reqs[0]["body"].as_str().unwrap()).unwrap();
    assert_eq!(sent_body, req);
}

#[test]
fn sandbox_capacity_reports_healthy_only_when_configured() {
    let unconfigured = FakeHost::default();
    let res = dispatch(&unconfigured, "sandbox_capacity", Value::Null).expect("capacity");
    assert_eq!(res["healthy"], false);
    assert!(res.get("available_slots").is_none());

    let configured = with_config();
    let res = dispatch(&configured, "sandbox_capacity", Value::Null).expect("capacity");
    assert_eq!(res["healthy"], true);
    assert_eq!(res["active_sessions"], 0);
}

#[test]
fn sandbox_tools_filter_out_non_workspace_worker_tools() {
    let tools_reply = json!({
        "tools": [
            { "name": "read_file", "description": "Read" },
            { "name": "code_exec", "description": "Exec" },
            { "name": "swarm_spawn", "description": "Swarm" },
            { "name": "delegate_task", "description": "Orch" },
            { "name": "github_create_pr", "description": "GitHub" }
        ]
    });
    let host = with_http(tools_reply);
    let res = dispatch(
        &host,
        "sandbox_list_tools",
        json!({ "session_id": "s-cf-filter" }),
    )
    .expect("list_tools");
    let names: Vec<&str> = res["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert_eq!(names, ["read_file", "code_exec"]);

    let err = dispatch(
        &host,
        "sandbox_invoke_tool",
        json!({
            "session_id": "s-cf-filter",
            "tool_name": "swarm_spawn",
            "arguments": {}
        }),
    )
    .expect_err("non-workspace tool should be rejected");
    assert_eq!(err.code, "tool_not_allowed");
    assert_eq!(host.http_requests().len(), 1);
}
