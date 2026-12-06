use nacho_contracts::compute::{
    ComputeCapability, ComputeCapacityRes, ComputePin, ComputeState, ComputeStatus, ComputeTier,
    PinState, ProviderAdmission, RegisterComputeProviderReq, SessionComputeRes,
};
use nacho_contracts::projects::{GitDiffRes, GitStatusRes, ProjectInfo};
use serde_json::{Value, json};

use super::{
    FakeHost, block_on, decode, dispatch, run_input, turn_body, ui_action, with_config, with_http,
    worker_url,
};
use crate::api;
use crate::manifest::{
    CONTAINER_PROVIDER_ID, CONTAINER_SERVICE, ISOLATE_PROVIDER_ID, ISOLATE_SERVICE,
};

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
        state: PinState::Active {
            provider_id: provider_id.to_owned(),
            service: format!("service.compute.{provider_id}"),
            tier: ComputeTier::Container,
            generation: Some("gen-1".to_owned()),
        },
        retired_source: None,
    })
    .expect("pin json")
}

#[test]
fn mount_registers_and_sign_out_unregisters_cf_compute_providers() {
    let host = with_config();
    block_on(api::mount(&host)).expect("mount");
    let regs: Vec<RegisterComputeProviderReq> = host
        .compute_registered
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .cloned()
        .map(|val| decode(val).expect("register req"))
        .collect();
    assert_eq!(regs.len(), 2);
    assert_eq!(regs[0].provider.id, ISOLATE_PROVIDER_ID);
    assert_eq!(regs[0].provider.service, ISOLATE_SERVICE);
    assert_eq!(regs[0].provider.tier, ComputeTier::Isolate);
    assert_eq!(regs[0].provider.priority, 60);
    assert_eq!(
        regs[0].provider.compatible_targets,
        vec![CONTAINER_PROVIDER_ID.to_owned()]
    );
    assert_eq!(regs[1].provider.id, CONTAINER_PROVIDER_ID);
    assert_eq!(regs[1].provider.service, CONTAINER_SERVICE);
    assert_eq!(regs[1].provider.tier, ComputeTier::Container);
    assert_eq!(regs[1].provider.priority, 50);
    assert!(
        !regs[1]
            .provider
            .capabilities
            .contains(&ComputeCapability::ExecStream)
    );

    let res = ui_action(&host, "sign_out");
    assert!(res.ok);
    let unregs = host
        .compute_unregistered
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    assert_eq!(
        unregs,
        vec![
            ISOLATE_PROVIDER_ID.to_owned(),
            CONTAINER_PROVIDER_ID.to_owned()
        ]
    );
}

#[test]
fn isolate_and_container_proxies_route_to_compute_only_endpoints() {
    let host = with_http(json!({ "ok": true }));
    let _ = dispatch_compute(
        &host,
        ISOLATE_SERVICE,
        "ensure",
        json!({ "session_id": "s-iso" }),
    )
    .expect("isolate ensure");
    let _ = dispatch_compute(
        &host,
        ISOLATE_SERVICE,
        "export_workspace",
        json!({ "session_id": "s-iso" }),
    )
    .expect("isolate export");
    let _ = dispatch_compute(
        &host,
        CONTAINER_SERVICE,
        "import_workspace",
        json!({ "session_id": "s-ctr", "files": {}, "deleted_files": [] }),
    )
    .expect("container import");
    let _ = dispatch_compute(
        &host,
        CONTAINER_SERVICE,
        "sleep",
        json!({ "session_id": "s-ctr" }),
    )
    .expect("container sleep");
    let urls: Vec<String> = host
        .http_requests()
        .into_iter()
        .filter_map(|req| req["url"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(
        urls,
        vec![
            format!("{}/compute/sessions/s-iso/isolate/ensure", worker_url()),
            format!(
                "{}/compute/sessions/s-iso/isolate/export_workspace",
                worker_url()
            ),
            format!(
                "{}/compute/sessions/s-ctr/container/import_workspace",
                worker_url()
            ),
            format!("{}/compute/sessions/s-ctr/container/sleep", worker_url()),
        ]
    );
}

#[test]
fn isolate_proxy_preserves_needs_container_error_code() {
    let host = with_config();
    *host.http.lock().unwrap_or_else(|e| e.into_inner()) = Some(json!({
        "status": 500,
        "headers": {},
        "body": json!({
            "code": "needs_container",
            "error": "command 'cargo' requires full Linux container compute"
        }).to_string()
    }));
    let err = dispatch_compute(
        &host,
        ISOLATE_SERVICE,
        "invoke_tool",
        json!({
            "session_id": "s-iso",
            "tool_name": "run_command",
            "arguments": { "command": "cargo test" }
        }),
    )
    .expect_err("expected needs_container");
    assert_eq!(err.code, "needs_container");
    assert!(err.message.contains("cargo"));
}

#[test]
fn capacity_fails_closed_when_unconfigured_and_do_authority_methods_require_config() {
    let host = FakeHost::default();
    let val = dispatch_compute(&host, CONTAINER_SERVICE, "capacity", Value::Null)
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
            "pin": active_pin("s-do", "cf-container")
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
            format!("{}/sessions/s-do/service/service.compute/status", worker_url()),
            format!("{}/sessions/s-do/service/service.compute/sleep", worker_url()),
        ]
    );
}

#[test]
fn runtime_forwards_remote_git_workbench_methods_to_do_authority() {
    let host = with_config();
    {
        let mut responses = host
            .http_responses
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        responses.push_back(ok_json_response(
            serde_json::to_value(GitStatusRes {
                is_repo: true,
                branch: Some("feat/cf".to_owned()),
                files: Vec::new(),
                total_additions: 3,
                total_deletions: 1,
            })
            .expect("git status"),
        ));
        responses.push_back(ok_json_response(
            serde_json::to_value(GitDiffRes {
                path: "src/lib.rs".to_owned(),
                additions: 2,
                deletions: 1,
                lines: Vec::new(),
            })
            .expect("git diff"),
        ));
    }
    let git_status: GitStatusRes = decode(
        dispatch(&host, "remote_git_status", json!({ "session_id": "s-do" })).expect("git_status"),
    )
    .expect("decode git_status");
    assert_eq!(git_status.branch.as_deref(), Some("feat/cf"));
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
            format!("{}/sessions/s-do/service/service.compute/git_status", worker_url()),
            format!("{}/sessions/s-do/service/service.compute/git_diff", worker_url()),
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

fn isolate_ensure_response(session_id: &str) -> Value {
    ok_json_response(json!({
        "session_id": session_id,
        "provider_id": ISOLATE_PROVIDER_ID,
        "service": ISOLATE_SERVICE,
        "tier": "isolate",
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
        responses.push_back(isolate_ensure_response("s-unbound"));
        responses.push_back(ok_json_response(json!({ "ok": true })));
        responses.push_back(isolate_ensure_response("s-bound"));
    }

    dispatch_compute(
        &host,
        ISOLATE_SERVICE,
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
        ISOLATE_SERVICE,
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
            format!("{}/compute/sessions/s-unbound/isolate/ensure", worker_url()),
            format!(
                "{}/compute/sessions/s-bound/isolate/import_workspace",
                worker_url()
            ),
            format!("{}/compute/sessions/s-bound/isolate/ensure", worker_url()),
        ]
    );
    assert!(!urls.iter().any(|url| url.contains("/hydrate")));
    let import_body: Value =
        serde_json::from_str(reqs[1]["body"].as_str().expect("import body")).expect("import json");
    assert_eq!(import_body["files"]["README.md"], json!("hello cloud"));
}
