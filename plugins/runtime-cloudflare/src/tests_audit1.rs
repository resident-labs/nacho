use super::*;
use crate::stream_exec::{ExportFileReq, export_file_via_host, ws_exec_url};

fn project_json(id: &str, root: &str) -> Value {
    json!({
        "id": id,
        "name": id,
        "root_path": root,
        "git_branch": "main",
        "changed_count": 0
    })
}

fn add_project(host: &FakeHost, id: &str, root: &str) {
    host.projects
        .lock()
        .unwrap()
        .insert(id.to_owned(), project_json(id, root));
}

fn bind_session(host: &FakeHost, session_id: &str, project_id: &str) {
    host.session_projects
        .lock()
        .unwrap()
        .insert(session_id.to_owned(), project_id.to_owned());
}

fn push_git_hydrate_shell_responses(host: &FakeHost, sha: &str, bundle_b64: &str) {
    let mut shell = host.shell_responses.lock().unwrap();
    shell.push_back(shell_ok(&format!("{sha}\n--\n")));
    shell.push_back(shell_ok(&format!("{sha}\n")));
    shell.push_back(shell_ok("main\n"));
    shell.push_back(shell_ok(&format!("{bundle_b64}\n")));
    shell.push_back(shell_ok(""));
    shell.push_back(shell_ok(""));
    shell.push_back(shell_ok(""));
}

#[test]
fn unbound_session_gets_no_sync_or_pull_from_active_project() {
    let host = with_http(json!({
        "session_id": "s-unbound",
        "runtime_id": "cloudflare",
        "state": "awake",
        "tier": "container"
    }));
    add_project(&host, "proj-a", "/host/proj-a");
    *host.active_project_id.lock().unwrap() = Some("proj-a".to_owned());

    let ensure = dispatch(&host, "sandbox_ensure", json!({ "session_id": "s-unbound" }))
        .expect("ensure");
    assert_eq!(ensure["ready"], true);
    let urls: Vec<String> = host
        .http_requests()
        .iter()
        .filter_map(|r| r["url"].as_str().map(str::to_owned))
        .collect();
    assert!(!urls.iter().any(|u| u.ends_with("/hydrate")));
    assert!(!urls.iter().any(|u| u.ends_with("/workspace")));
    assert!(host.shell_requests().is_empty());

    let err = dispatch(&host, "pull_changes", json!({ "session_id": "s-unbound" }))
        .expect_err("unbound pull must fail");
    assert_eq!(err.code, "no_project");
    assert!(host.fs_writes().is_empty());
}

#[test]
fn rebind_before_rehydration_declines_pull_changes() {
    let host = with_config();
    add_project(&host, "proj-a", "/host/proj-a");
    add_project(&host, "proj-b", "/host/proj-b");
    bind_session(&host, "s-rebind", "proj-a");
    push_git_hydrate_shell_responses(&host, "abc1234", "QlVORExF");
    {
        let mut http = host.http_responses.lock().unwrap();
        http.push_back(json!({
            "status": 200,
            "headers": {},
            "body": json!({
                "session_id": "s-rebind",
                "runtime_id": "cloudflare",
                "state": "awake",
                "tier": "container"
            }).to_string()
        }));
        http.push_back(json!({ "status": 200, "headers": {}, "body": "{\"ok\":true}" }));
    }

    let _ = dispatch(&host, "sandbox_ensure", json!({ "session_id": "s-rebind" }))
        .expect("ensure");
    bind_session(&host, "s-rebind", "proj-b");

    let err = dispatch(&host, "pull_changes", json!({ "session_id": "s-rebind" }))
        .expect_err("rebound pull must decline");
    assert_eq!(err.code, "workspace_mismatch");
    assert!(host.fs_writes().is_empty());
}

#[test]
fn hydration_never_sends_remote_url_or_reads_git_origin() {
    let host = with_config();
    add_project(&host, "proj-a", "/host/proj-a");
    bind_session(&host, "s-nourl", "proj-a");
    push_git_hydrate_shell_responses(&host, "deadbeef", "QlVORExFX0RBVEE=");
    {
        let mut http = host.http_responses.lock().unwrap();
        http.push_back(json!({
            "status": 200,
            "headers": {},
            "body": json!({
                "session_id": "s-nourl",
                "runtime_id": "cloudflare",
                "state": "awake",
                "tier": "container"
            }).to_string()
        }));
        http.push_back(json!({ "status": 200, "headers": {}, "body": "{\"ok\":true}" }));
    }

    let _ = dispatch(&host, "sandbox_ensure", json!({ "session_id": "s-nourl" }))
        .expect("ensure");
    let shell_cmds: Vec<String> = host
        .shell_requests()
        .into_iter()
        .map(|req| req.command)
        .collect();
    assert!(!shell_cmds.iter().any(|cmd| cmd.contains("remote get-url")));

    let hydrate_req = host
        .http_requests()
        .into_iter()
        .find(|req| req["url"].as_str().is_some_and(|u| u.ends_with("/hydrate")))
        .expect("hydrate request");
    let body: Value = serde_json::from_str(hydrate_req["body"].as_str().unwrap()).unwrap();
    assert!(body.get("remote_url").is_none());
    assert_eq!(body["bundle_base64"], "QlVORExFX0RBVEE=");
    assert_eq!(body["commit"], "deadbeef");
}

#[test]
fn export_file_rejects_invalid_path_empty_generation_and_sleeping_container() {
    let host = with_config();
    let cfg = config();
    let bad = block_on(export_file_via_host(
        &host,
        &cfg,
        &ExportFileReq {
            session_id: "s1".to_owned(),
            path: "../secret".to_owned(),
            max_bytes: 1024,
            expected_generation: "1".to_owned(),
        },
    ))
    .expect_err("traversal");
    assert_eq!(bad.code, "invalid_path");

    let empty_gen = block_on(export_file_via_host(
        &host,
        &cfg,
        &ExportFileReq {
            session_id: "s1".to_owned(),
            path: "out/img.png".to_owned(),
            max_bytes: 1024,
            expected_generation: "  ".to_owned(),
        },
    ))
    .expect_err("empty generation");
    assert_eq!(empty_gen.code, "invalid_input");
    assert!(host.http_requests().is_empty());

    host.http_responses.lock().unwrap().push_back(json!({
        "status": 409,
        "headers": {},
        "body": json!({
            "error": "sandbox_unavailable",
            "message": "Sandbox container is not awake"
        }).to_string()
    }));
    let sleeping = block_on(export_file_via_host(
        &host,
        &cfg,
        &ExportFileReq {
            session_id: "s1".to_owned(),
            path: "out/img.png".to_owned(),
            max_bytes: 1024,
            expected_generation: "1".to_owned(),
        },
    ))
    .expect_err("sleeping");
    assert_eq!(sleeping.code, "sandbox_unavailable");
}

#[test]
fn export_file_checks_generation_and_returns_bytes() {
    let host = with_config();
    let cfg = config();
    {
        let mut http = host.http_responses.lock().unwrap();
        http.push_back(json!({
            "status": 409,
            "headers": {},
            "body": json!({
                "error": "sandbox_generation_changed",
                "message": "Generation mismatch"
            }).to_string()
        }));
        http.push_back(json!({
            "status": 200,
            "headers": {},
            "body": json!({
                "bytes_base64": "aGVsbG8=",
                "size_bytes": 5,
                "generation": "3"
            }).to_string()
        }));
    }

    let stale = block_on(export_file_via_host(
        &host,
        &cfg,
        &ExportFileReq {
            session_id: "s1".to_owned(),
            path: "out/img.png".to_owned(),
            max_bytes: 1024,
            expected_generation: "2".to_owned(),
        },
    ))
    .expect_err("stale gen");
    assert_eq!(stale.code, "sandbox_generation_changed");

    let ok = block_on(export_file_via_host(
        &host,
        &cfg,
        &ExportFileReq {
            session_id: "s1".to_owned(),
            path: "out/img.png".to_owned(),
            max_bytes: 1024,
            expected_generation: "3".to_owned(),
        },
    ))
    .expect("read ok");
    assert_eq!(ok.bytes_base64, "aGVsbG8=");
    assert_eq!(ok.size_bytes, 5);
    assert_eq!(ok.generation.as_deref(), Some("3"));
}

#[test]
fn ws_exec_url_builds_wss_and_validates_session_id() {
    assert_eq!(
        ws_exec_url("https://nacho.acct.workers.dev/", "s-1").unwrap(),
        "wss://nacho.acct.workers.dev/sessions/s-1/sandbox/exec/ws"
    );
    assert_eq!(
        ws_exec_url("http://127.0.0.1:8787", "s-2").unwrap(),
        "ws://127.0.0.1:8787/sessions/s-2/sandbox/exec/ws"
    );
    assert_eq!(
        ws_exec_url("https://nacho.acct.workers.dev", "bad/id").unwrap_err().code,
        "invalid_input"
    );
}
