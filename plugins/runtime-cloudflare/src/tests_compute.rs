use nacho_contracts::compute::{
    ComputeCapability, ComputeCapacityRes, ComputePin, ComputeState, ComputeStatus, ComputeTier,
    ProviderAdmission, RegisterComputeProviderReq, SessionComputeRes,
};
use nacho_contracts::projects::{GitDiffRes, GitStatusRes, ProjectInfo};
use serde_json::{Value, json};

use super::{
    FakeHost, block_on, decode, dispatch, run_input, turn_body, ui_action, with_config, with_http,
    worker_url,
};
use crate::api;
use crate::manifest::{COMPUTE_PROVIDER_ID, COMPUTE_SERVICE};

fn dispatch_compute(
    host: &FakeHost,
    service: &str,
    method: &str,
    input: Value,
) -> Result<Value, crate::host::HostError> {
    block_on(api::dispatch(host, service, method, input))
}

fn active_pin(session_id: &str, provider_id: &str) -> Value {
    serde_json::to_value(ComputePin {
        session_id: session_id.to_owned(),
        provider_id: provider_id.to_owned(),
        service: format!("service.compute.{provider_id}"),
        tier: ComputeTier::Container,
        generation: Some("gen-1".to_owned()),
    })
    .expect("pin json")
}

#[test]
fn mount_registers_and_sign_out_unregisters_cf_compute_provider() {
    let host = with_config();
    host.store
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            ("runtime_cf".to_owned(), "deployment".to_owned()),
            json!({ "worker_url": worker_url(), "container_supported": true }),
        );
    block_on(api::mount(&host)).expect("mount");
    let regs: Vec<RegisterComputeProviderReq> = host
        .compute_registered
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .cloned()
        .map(|val| decode(val).expect("register req"))
        .collect();
    assert_eq!(regs.len(), 1);
    assert_eq!(regs[0].provider.id, COMPUTE_PROVIDER_ID);
    assert_eq!(regs[0].provider.service, COMPUTE_SERVICE);
    assert_eq!(regs[0].provider.tier, ComputeTier::Container);
    assert_eq!(regs[0].provider.priority, 60);
    assert!(
        regs[0]
            .provider
            .capabilities
            .contains(&ComputeCapability::ExecStream)
    );

    let res = ui_action(&host, "sign_out");
    assert!(res.ok);
    let store = host.store.lock().unwrap_or_else(|e| e.into_inner());
    assert!(!store.contains_key(&("runtime_cf".to_owned(), "config".to_owned())));
    assert!(!store.contains_key(&("runtime_cf".to_owned(), "deployment".to_owned())));
    drop(store);
    let unregs = host
        .compute_unregistered
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    assert_eq!(unregs, vec![COMPUTE_PROVIDER_ID.to_owned()]);
}

#[test]
fn compute_proxy_routes_to_compute_only_endpoints() {
    let host = with_http(json!({ "ok": true }));
    let _ = dispatch_compute(
        &host,
        COMPUTE_SERVICE,
        "ensure",
        json!({ "session_id": "s-cf" }),
    )
    .expect("ensure");
    let _ = dispatch_compute(
        &host,
        COMPUTE_SERVICE,
        "import_workspace",
        json!({ "session_id": "s-cf", "files": {}, "deleted_files": [] }),
    )
    .expect("import");
    let _ = dispatch_compute(
        &host,
        COMPUTE_SERVICE,
        "sleep",
        json!({ "session_id": "s-cf" }),
    )
    .expect("sleep");
    let urls: Vec<String> = host
        .http_requests()
        .into_iter()
        .filter_map(|req| req["url"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(
        urls,
        vec![
            format!("{}/compute/sessions/s-cf/ensure", worker_url()),
            format!("{}/compute/sessions/s-cf/import_workspace", worker_url()),
            format!("{}/compute/sessions/s-cf/sleep", worker_url()),
        ]
    );
}

#[test]
fn capacity_fails_closed_when_unconfigured_and_do_authority_methods_require_config() {
    let host = FakeHost::default();
    let val = dispatch_compute(&host, COMPUTE_SERVICE, "capacity", Value::Null)
        .expect("capacity");
    let cap: ComputeCapacityRes = decode(val).expect("capacity res");
    assert_eq!(cap.admission, ProviderAdmission::Unavailable);

    for method in [
        "get_session_compute",
        "compute_status",
        "sleep_compute",
        "pull_changes",
        "remote_git_status",
        "remote_git_diff",
    ] {
        let err = dispatch(&host, method, json!({ "session_id": "s1" }))
            .expect_err("unconfigured DO authority method must fail closed");
        assert_eq!(err.code, "cloudflare_unconfigured");
    }
}

fn ok_json_response(body: Value) -> Value {
    json!({
        "status": 200,
        "headers": {},
        "body": body.to_string()
    })
}

fn sample_status(session_id: &str, state: ComputeState, can_sleep: bool) -> Value {
    serde_json::to_value(ComputeStatus {
        session_id: session_id.to_owned(),
        runtime_id: "cf-container".to_owned(),
        state,
        tier: Some("container".to_owned()),
        instance_size: Some("standard".to_owned()),
        detail: Some("Container".to_owned()),
        can_sleep,
        can_pull_changes: true,
    })
    .expect("status")
}

#[test]
fn runtime_forwards_get_session_compute_and_status_to_do_authority() {
    let host = with_config();
    {
        let mut responses = host
            .http_responses
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        responses.push_back(ok_json_response(json!({
            "session_id": "s-do",
            "override_provider_id": null,
            "pin": active_pin("s-do", "cloudflare")
        })));
        responses.push_back(ok_json_response(sample_status(
            "s-do",
            ComputeState::Awake,
            true,
        )));
        responses.push_back(ok_json_response(sample_status(
            "s-do",
            ComputeState::Sleeping,
            false,
        )));
    }
    let pin_res: SessionComputeRes =
        decode(dispatch(&host, "get_session_compute", json!({ "session_id": "s-do" })).expect("pin"))
            .expect("decode pin");
    assert!(pin_res.pin.is_some());
    let status_res: ComputeStatus =
        decode(dispatch(&host, "compute_status", json!({ "session_id": "s-do" })).expect("status"))
            .expect("decode status");
    assert_eq!(status_res.state, ComputeState::Awake);
    let sleep_res: ComputeStatus =
        decode(dispatch(&host, "sleep_compute", json!({ "session_id": "s-do" })).expect("sleep"))
            .expect("decode sleep");
    assert_eq!(sleep_res.state, ComputeState::Sleeping);
    let urls: Vec<String> = host
        .http_requests()
        .into_iter()
        .filter_map(|req| req["url"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(
        urls,
        vec![
            format!("{}/sessions/s-do/service/service.compute/get_session_compute", worker_url()),
            format!("{}/sessions/s-do/compute/status", worker_url()),
            format!("{}/sessions/s-do/compute/sleep", worker_url()),
        ]
    );
}

#[test]
fn runtime_forwards_remote_git_workbench_methods_to_do_authority() {
    let host = with_config();
    let changes_body = json!({
        "files": { "src/lib.rs": "pub fn x() {}\n" },
        "deleted_files": [],
        "status": {
            "is_repo": true,
            "branch": "feat/cf",
            "files": [{ "path": "src/lib.rs", "status": "M", "additions": 3, "deletions": 1 }],
            "total_additions": 3,
            "total_deletions": 1
        },
        "diffs": {
            "src/lib.rs": {
                "path": "src/lib.rs",
                "additions": 2,
                "deletions": 1,
                "lines": []
            }
        }
    });
    {
        let mut responses = host
            .http_responses
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        responses.push_back(ok_json_response(changes_body.clone()));
        responses.push_back(ok_json_response(changes_body));
    }
    let git_status: GitStatusRes = decode(
        dispatch(&host, "remote_git_status", json!({ "session_id": "s-do" })).expect("git_status"),
    )
    .expect("decode git_status");
    assert_eq!(git_status.branch.as_deref(), Some("feat/cf"));
    assert_eq!(git_status.files.len(), 1);
    let git_diff: GitDiffRes = decode(
        dispatch(
            &host,
            "remote_git_diff",
            json!({ "session_id": "s-do", "path": "src/lib.rs" }),
        )
        .expect("git_diff"),
    )
    .expect("decode git_diff");
    assert_eq!(git_diff.path, "src/lib.rs");
    let urls: Vec<String> = host
        .http_requests()
        .into_iter()
        .filter_map(|req| req["url"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(
        urls,
        vec![
            format!("{}/sessions/s-do/changes", worker_url()),
            format!("{}/sessions/s-do/changes", worker_url()),
        ]
    );
}

#[test]
fn do_authority_methods_propagate_http_errors_instead_of_synthetic_empty() {
    let host = with_config();
    *host.http.lock().unwrap_or_else(|e| e.into_inner()) = Some(json!({
        "status": 503,
        "headers": {},
        "body": json!({ "code": "do_unreachable", "error": "DO down" }).to_string()
    }));
    let err = dispatch(&host, "get_session_compute", json!({ "session_id": "s-down" }))
        .expect_err("must propagate DO error");
    assert_eq!(err.code, "do_unreachable");
}

#[test]
fn switch_guard_rejects_live_native_compute_pin_on_run_turn_and_resume() {
    let host = with_http(turn_body("s-pinned"));
    host.session_pins
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert("s-pinned".to_owned(), active_pin("s-pinned", "cf-container"));

    let turn_err = dispatch(&host, "run_turn", run_input("s-pinned"))
        .expect_err("run_turn must reject live native pin");
    assert_eq!(turn_err.code, "incompatible_compute_pin");

    let resume_err = dispatch(
        &host,
        "resume",
        json!({ "session_id": "s-pinned", "step_budget": 2 }),
    )
    .expect_err("resume must reject live native pin");
    assert_eq!(resume_err.code, "incompatible_compute_pin");

    assert!(host.http_requests().is_empty());
    assert!(
        host.appended_events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    );
}

#[test]
fn switch_guard_fails_closed_when_compute_pin_read_errors() {
    let host = with_http(turn_body("s-err"));
    *host
        .fail_compute_read
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = true;

    let turn_err = dispatch(&host, "run_turn", run_input("s-err"))
        .expect_err("run_turn must fail closed on pin read error");
    assert_eq!(turn_err.code, "incompatible_compute_pin");

    let resume_err = dispatch(
        &host,
        "resume",
        json!({ "session_id": "s-err", "step_budget": 2 }),
    )
    .expect_err("resume must fail closed on pin read error");
    assert_eq!(resume_err.code, "incompatible_compute_pin");

    assert!(host.http_requests().is_empty());
}

fn seed_global_project(host: &FakeHost) {
    host.projects
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(ProjectInfo {
            id: "p-global".to_owned(),
            name: "global-repo".to_owned(),
            root_path: "/tmp/global-repo".to_owned(),
            git_branch: None,
            changed_count: 0,
        });
    host.local_files
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert("README.md".to_owned(), "hello cloud".to_owned());
}

fn cf_ensure_response(session_id: &str) -> Value {
    ok_json_response(json!({
        "session_id": session_id,
        "provider_id": COMPUTE_PROVIDER_ID,
        "service": COMPUTE_SERVICE,
        "tier": "container",
        "generation": "gen-1",
        "capabilities": ["workspace_files", "shell", "code_exec"]
    }))
}

#[test]
fn compute_hydration_skips_unbound_sessions_and_uses_compute_import_for_bound_sessions() {
    let host = with_config();
    seed_global_project(&host);
    {
        let mut responses = host
            .http_responses
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        responses.push_back(cf_ensure_response("s-unbound"));
        responses.push_back(ok_json_response(json!({ "ok": true })));
        responses.push_back(cf_ensure_response("s-bound"));
    }

    dispatch_compute(
        &host,
        COMPUTE_SERVICE,
        "ensure",
        json!({ "session_id": "s-unbound", "required_capabilities": [] }),
    )
    .expect("unbound ensure");

    host.session_projects
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert("s-bound".to_owned(), "p-global".to_owned());

    dispatch_compute(
        &host,
        COMPUTE_SERVICE,
        "ensure",
        json!({ "session_id": "s-bound", "required_capabilities": [] }),
    )
    .expect("bound ensure");

    let reqs = host.http_requests();
    let urls: Vec<String> = reqs
        .iter()
        .filter_map(|req| req["url"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(
        urls,
        vec![
            format!("{}/compute/sessions/s-unbound/ensure", worker_url()),
            format!("{}/compute/sessions/s-bound/import_workspace", worker_url()),
            format!("{}/compute/sessions/s-bound/ensure", worker_url()),
        ]
    );
    assert!(!urls.iter().any(|url| url.contains("/hydrate")));
    let import_body: Value =
        serde_json::from_str(reqs[1]["body"].as_str().expect("import body")).expect("import json");
    assert_eq!(import_body["files"]["README.md"], json!("hello cloud"));
}

fn shell_ok(stdout: &str) -> Value {
    json!({ "exit_code": 0, "stdout": stdout, "stderr": "" })
}

#[test]
fn clean_pushed_checkout_keeps_remote_url_and_exact_head_without_bundle() {
    let host = with_config();
    seed_global_project(&host);
    host.session_projects
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert("s-git".to_owned(), "p-global".to_owned());
    {
        let mut shells = host
            .shell_responses
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        shells.push_back(shell_ok("abc1234\n--\n"));
        shells.push_back(shell_ok("abc1234567890abcdef\n"));
        shells.push_back(shell_ok("main\n"));
        shells.push_back(shell_ok("https://github.com/org/repo.git\n"));
        shells.push_back(shell_ok("0\n"));
        shells.push_back(shell_ok(""));
        shells.push_back(shell_ok(""));
        shells.push_back(shell_ok("README.md\n"));
    }
    {
        let mut responses = host
            .http_responses
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        responses.push_back(ok_json_response(json!({ "ok": true })));
        responses.push_back(cf_ensure_response("s-git"));
    }
    dispatch_compute(
        &host,
        COMPUTE_SERVICE,
        "ensure",
        json!({ "session_id": "s-git", "required_capabilities": [] }),
    )
    .expect("ensure");
    let reqs = host.http_requests();
    let import_body: Value =
        serde_json::from_str(reqs[0]["body"].as_str().expect("import body")).expect("import json");
    assert_eq!(
        import_body["hydration"]["remote_url"],
        json!("https://github.com/org/repo.git")
    );
    assert_eq!(
        import_body["hydration"]["commit"],
        json!("abc1234567890abcdef")
    );
    assert!(import_body["hydration"]["bundle_base64"].is_null());
}

#[test]
fn workbench_reads_awake_dirty_pre_pin_workspace_without_allocating() {
    let host = with_config();
    {
        let mut responses = host
            .http_responses
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        responses.push_back(ok_json_response(sample_status(
            "s-prepin",
            ComputeState::Awake,
            true,
        )));
        responses.push_back(ok_json_response(json!({
            "files": { "src/main.rs": "fn main() {}\n" },
            "deleted_files": [],
            "status": {
                "is_repo": true,
                "branch": "main",
                "files": [{ "path": "src/main.rs", "status": "M", "additions": 1, "deletions": 0 }],
                "total_additions": 1,
                "total_deletions": 0
            },
            "diffs": {}
        })));
    }
    let status: ComputeStatus = decode(
        dispatch(&host, "compute_status", json!({ "session_id": "s-prepin" })).expect("status"),
    )
    .expect("decode status");
    assert_eq!(status.state, ComputeState::Awake);
    let git: GitStatusRes = decode(
        dispatch(&host, "remote_git_status", json!({ "session_id": "s-prepin" })).expect("git"),
    )
    .expect("decode git");
    assert_eq!(git.files.len(), 1);
    let urls: Vec<String> = host
        .http_requests()
        .into_iter()
        .filter_map(|req| req["url"].as_str().map(str::to_owned))
        .collect();
    assert!(urls.iter().all(|url| !url.contains("/compute/sessions/")));
    assert!(urls.iter().all(|url| !url.contains("/ensure")));
}

fn assert_remote_url_omitted(session_id: &str, origin_url: &str, secret: &str) {
    let host = with_config();
    seed_global_project(&host);
    host.session_projects
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(session_id.to_owned(), "p-global".to_owned());
    {
        let mut shells = host
            .shell_responses
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        shells.push_back(shell_ok("def5678\n--\n"));
        shells.push_back(shell_ok("def5678901234567890\n"));
        shells.push_back(shell_ok("main\n"));
        shells.push_back(shell_ok(&format!("{origin_url}\n")));
        shells.push_back(shell_ok(""));
        shells.push_back(shell_ok(""));
        shells.push_back(shell_ok(""));
        shells.push_back(shell_ok("README.md\n"));
    }
    {
        let mut responses = host
            .http_responses
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        responses.push_back(ok_json_response(json!({ "ok": true })));
        responses.push_back(cf_ensure_response(session_id));
    }
    dispatch_compute(
        &host,
        COMPUTE_SERVICE,
        "ensure",
        json!({ "session_id": session_id, "required_capabilities": [] }),
    )
    .expect("ensure");
    let reqs = host.http_requests();
    let raw_body = reqs[0]["body"].as_str().expect("import body");
    assert!(!raw_body.contains(secret));
    let import_body: Value = serde_json::from_str(raw_body).expect("import json");
    assert!(import_body["hydration"]["remote_url"].is_null());
}

#[test]
fn credential_bearing_remote_url_is_omitted_from_compute_hydration() {
    assert_remote_url_omitted(
        "s-cred",
        "https://x-access-token:sentinel-secret@github.com/owner/repo.git",
        "sentinel-secret",
    );
    assert_remote_url_omitted(
        "s-query",
        "https://github.com/owner/repo.git?token=sentinel-query-secret",
        "sentinel-query-secret",
    );
}

#[test]
fn unpin_compute_proxies_to_do_compute_endpoint_and_propagates_errors() {
    let unconfigured = FakeHost::default();
    let err = dispatch_compute(
        &unconfigured,
        crate::manifest::SERVICE,
        "unpin_compute",
        json!({ "session_id": "s-unpin" }),
    )
    .expect_err("unconfigured");
    assert_eq!(err.code, "cloudflare_unconfigured");

    let host = with_http(Value::Null);
    let res = dispatch_compute(
        &host,
        crate::manifest::SERVICE,
        "unpin_compute",
        json!({ "session_id": "s-unpin" }),
    )
    .expect("unpin ok");
    assert_eq!(res, Value::Null);
    let reqs = host.http_requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(
        reqs[0]["url"].as_str(),
        Some(format!("{}/compute/sessions/s-unpin/unpin_session", worker_url()).as_str())
    );

    let fail_host = with_config();
    fail_host
        .http_responses
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push_back(json!({
            "status": 502,
            "headers": {},
            "body": json!({ "code": "clear_failed", "error": "r2 delete failed" }).to_string(),
        }));
    let err = dispatch_compute(
        &fail_host,
        crate::manifest::SERVICE,
        "unpin_compute",
        json!({ "session_id": "s-unpin" }),
    )
    .expect_err("unpin fail");
    assert_eq!(err.code, "clear_failed");
}

#[test]
fn unpin_compute_validates_session_id_path_segment_before_http() {
    for bad in [
        "",
        ".",
        "..",
        "a/b",
        "a\\b",
        "a?x=1",
        "a#frag",
        "a%2fb",
        "a\nb",
        "a\0b",
        "has space",
        "ses-é",
    ] {
        let host = with_http(Value::Null);
        let err = dispatch_compute(
            &host,
            crate::manifest::SERVICE,
            "unpin_compute",
            json!({ "session_id": bad }),
        )
        .expect_err("bad session_id");
        assert_eq!(err.code, "invalid_session_id", "case {bad:?}");
        assert!(host.http_requests().is_empty(), "sent HTTP for {bad:?}");
    }

    let valid_id = "ses_01M94HS9V0B33B7TGSA79NJ1VX.v1";
    let host = with_http(Value::Null);
    let res = dispatch_compute(
        &host,
        crate::manifest::SERVICE,
        "unpin_compute",
        json!({ "session_id": valid_id }),
    )
    .expect("valid opaque id");
    assert_eq!(res, Value::Null);
    let reqs = host.http_requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(
        reqs[0]["url"].as_str(),
        Some(format!("{}/compute/sessions/{valid_id}/unpin_session", worker_url()).as_str())
    );
}

#[test]
fn mount_defaults_unknown_or_isolate_config_to_isolate_without_probing() {
    for deployment_entry in [
        None,
        Some(json!({ "worker_url": worker_url(), "container_supported": false })),
        Some(json!({ "worker_url": "https://other.workers.dev", "container_supported": true })),
    ] {
        let host = with_config();
        if let Some(val) = deployment_entry {
            host.store
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(("runtime_cf".to_owned(), "deployment".to_owned()), val);
        }
        block_on(api::mount(&host)).expect("mount");
        assert!(host.http_requests().is_empty());
        let regs: Vec<RegisterComputeProviderReq> = host
            .compute_registered
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .map(|val| decode(val).expect("register req"))
            .collect();
        assert_eq!(regs.len(), 1);
        assert_eq!(regs[0].provider.tier, ComputeTier::Isolate);
        assert!(
            !regs[0]
                .provider
                .capabilities
                .contains(&ComputeCapability::ExecStream)
        );
        assert!(
            !regs[0]
                .provider
                .capabilities
                .contains(&ComputeCapability::Sleep)
        );
    }
}

fn assert_refresh_case(http_status: u16, status_body: Value, expected_supported: bool) {
    let host = with_config();
    host.http_responses
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push_back(json!({
            "status": http_status,
            "headers": {},
            "body": status_body.to_string(),
        }));
    assert!(ui_action(&host, "refresh_deployments").ok);
    let reqs = host.http_requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(
        reqs[0]["url"].as_str(),
        Some(format!("{}/compute/sessions/_pool/status", worker_url()).as_str())
    );
    let observed = host
        .store
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&("runtime_cf".to_owned(), "deployment".to_owned()))
        .cloned()
        .expect("deployment entry");
    assert_eq!(observed["container_supported"], json!(expected_supported));
    assert_eq!(observed["worker_url"], json!(worker_url()));
    let regs: Vec<RegisterComputeProviderReq> = host
        .compute_registered
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .cloned()
        .map(|val| decode(val).expect("register req"))
        .collect();
    assert_eq!(regs.len(), 1);
    let expected_tier = if expected_supported {
        ComputeTier::Container
    } else {
        ComputeTier::Isolate
    };
    assert_eq!(regs[0].provider.tier, expected_tier);
    assert_eq!(
        regs[0]
            .provider
            .capabilities
            .contains(&ComputeCapability::ExecStream),
        expected_supported
    );
    assert_eq!(
        regs[0]
            .provider
            .capabilities
            .contains(&ComputeCapability::Sleep),
        expected_supported
    );
}

#[test]
fn refresh_deployments_probes_read_only_status_and_updates_host_capabilities() {
    assert_refresh_case(
        200,
        json!({ "state": "isolate_only", "deployment": "isolate_only" }),
        false,
    );
    assert_refresh_case(200, json!({ "state": "sleeping" }), false);
    assert_refresh_case(500, json!({ "error": "boom" }), false);
    assert_refresh_case(
        200,
        json!({ "state": "sleeping", "deployment": "container" }),
        true,
    );
}

struct SignOutDuringProbeHost {
    inner: FakeHost,
}

impl crate::host::Host for SignOutDuringProbeHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> crate::host::HostFuture<'a, Result<Value, crate::host::HostError>> {
        if service == nacho_contracts::services::HTTP && method == "request" {
            self.inner
                .store
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&("runtime_cf".to_owned(), "config".to_owned()));
        }
        self.inner.call(service, method, input)
    }

    fn emit<'a>(
        &'a self,
        topic: &'a str,
        data: Value,
    ) -> crate::host::HostFuture<'a, Result<(), crate::host::HostError>> {
        self.inner.emit(topic, data)
    }
}

#[test]
fn sign_out_during_refresh_deployments_stays_signed_out() {
    let host = SignOutDuringProbeHost {
        inner: with_http(json!({ "state": "sleeping", "deployment": "container" })),
    };
    let out = block_on(api::dispatch(
        &host,
        crate::manifest::SERVICE,
        "refresh_deployments",
        json!({}),
    ))
    .expect("refresh");
    assert_eq!(out["data"]["refreshed"], json!(false));
    let store = host.inner.store.lock().unwrap_or_else(|e| e.into_inner());
    assert!(!store.contains_key(&("runtime_cf".to_owned(), "config".to_owned())));
    assert!(!store.contains_key(&("runtime_cf".to_owned(), "deployment".to_owned())));
    drop(store);
    assert!(
        host.inner
            .compute_registered
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    );
}
