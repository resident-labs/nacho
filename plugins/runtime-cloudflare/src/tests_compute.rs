use nacho_contracts::compute::{
    ComputeCapability, ComputeCapacityRes, ComputePin, ComputeTier, PinState, ProviderAdmission,
    RegisterComputeProviderReq,
};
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
        pinned_at_ms: 1_000,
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
    assert_eq!(
        regs[0].provider.compatible_targets,
        vec![CONTAINER_PROVIDER_ID.to_owned()]
    );
    assert_eq!(regs[1].provider.id, CONTAINER_PROVIDER_ID);
    assert_eq!(regs[1].provider.service, CONTAINER_SERVICE);
    assert_eq!(regs[1].provider.tier, ComputeTier::Container);
    assert!(
        regs[1]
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
fn capacity_fails_closed_when_unconfigured_and_runtime_drops_compute_methods() {
    let host = FakeHost::default();
    let val = dispatch_compute(&host, CONTAINER_SERVICE, "capacity", Value::Null)
        .expect("capacity");
    let cap: ComputeCapacityRes = decode(val).expect("capacity res");
    assert_eq!(cap.admission, ProviderAdmission::Unavailable);

    for removed in [
        "compute_status",
        "sleep_compute",
        "pull_changes",
        "remote_git_status",
        "remote_git_diff",
    ] {
        let err = dispatch(&host, removed, json!({ "session_id": "s1" }))
            .expect_err("removed method");
        assert_eq!(err.code, "unknown_method");
    }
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
