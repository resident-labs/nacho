use nacho_contracts::runtime::RuntimeReadiness;
use serde_json::{Value, json};

use crate::host::HostError;

use super::{FakeHost, call, ok, register, target};

fn register_pair(host: &FakeHost) {
    register(
        host,
        target(
            "local",
            "nacho.runtime.local",
            "service.runtime.local",
            50,
            RuntimeReadiness::Ready,
        ),
    );
    register(
        host,
        target(
            "remote",
            "nacho.runtime.remote",
            "service.runtime.remote",
            100,
            RuntimeReadiness::Ready,
        ),
    );
}

fn pin_json(session_id: &str, provider_id: &str) -> Value {
    json!({
        "session_id": session_id,
        "state": {
            "kind": "active",
            "provider_id": provider_id,
            "service": format!("service.compute.{provider_id}"),
            "tier": "container",
            "generation": "gen-1"
        }
    })
}

fn promoting_pin_json(session_id: &str) -> Value {
    json!({
        "session_id": session_id,
        "state": {
            "kind": "promoting",
            "source_provider_id": "cf-isolate",
            "source_service": "service.compute.cf-isolate",
            "source_generation": "iso-1",
            "dest_provider_id": "cf-container",
            "dest_service": "service.compute.cf-container",
            "dest_generation": "ctr-1"
        }
    })
}

#[test]
fn rejects_switch_from_local_to_remote_when_local_compute_pin_exists() {
    let host = FakeHost::default();
    register_pair(&host);
    host.compute_pins
        .lock()
        .unwrap()
        .insert("s1".to_owned(), pin_json("s1", "local"));
    let err = call(
        &host,
        "set_thread_runtime",
        json!({ "session_id": "s1", "runtime_id": "remote" }),
    )
    .expect_err("must reject incompatible pin");
    assert_eq!(err.code, "incompatible_compute_pin");
    assert_eq!(host.stored("runtime_threads", "s1"), None);
}

#[test]
fn rejects_switch_from_remote_to_local_when_remote_pin_is_active_promoting_or_sleeping() {
    for pin in [pin_json("s1", "cf-container"), promoting_pin_json("s1")] {
        let host = FakeHost::default();
        register_pair(&host);
        ok(
            &host,
            "set_thread_runtime",
            json!({ "session_id": "s1", "runtime_id": "remote" }),
        );
        host.remote_compute.lock().unwrap().insert(
            "service.runtime.remote".to_owned(),
            Ok(json!({
                "session_id": "s1",
                "override_provider_id": null,
                "pin": pin
            })),
        );
        let err = call(
            &host,
            "set_thread_runtime",
            json!({ "session_id": "s1", "runtime_id": "local" }),
        )
        .expect_err("must reject live remote compute pin");
        assert_eq!(err.code, "incompatible_compute_pin");
        assert_eq!(host.stored("runtime_threads", "s1"), Some(json!("remote")));
        assert!(!host.calls().iter().any(|entry| entry.ends_with(".ensure")));
    }
}

#[test]
fn allows_switch_from_remote_to_local_when_remote_compute_is_none() {
    let host = FakeHost::default();
    register_pair(&host);
    ok(
        &host,
        "set_thread_runtime",
        json!({ "session_id": "s1", "runtime_id": "remote" }),
    );
    ok(
        &host,
        "set_thread_runtime",
        json!({ "session_id": "s1", "runtime_id": "local" }),
    );
    assert_eq!(host.stored("runtime_threads", "s1"), Some(json!("local")));
}

#[test]
fn fails_closed_when_local_authority_read_errors() {
    let host = FakeHost::default();
    register_pair(&host);
    *host.compute_error.lock().unwrap() = Some(HostError::new("storage_error", "db unavailable"));
    let err = call(
        &host,
        "set_thread_runtime",
        json!({ "session_id": "s1", "runtime_id": "remote" }),
    )
    .expect_err("must fail closed on read error");
    assert_eq!(err.code, "compute_authority_unreachable");
    assert_eq!(host.stored("runtime_threads", "s1"), None);
}

#[test]
fn fails_closed_when_remote_authority_returns_unknown_method_or_error() {
    for error in [
        HostError::new("unknown_method", "unsupported call"),
        HostError::new("transport", "network timeout"),
    ] {
        let host = FakeHost::default();
        register_pair(&host);
        ok(
            &host,
            "set_thread_runtime",
            json!({ "session_id": "s1", "runtime_id": "remote" }),
        );
        host.remote_compute
            .lock()
            .unwrap()
            .insert("service.runtime.remote".to_owned(), Err(error));
        let before = host.calls().len();
        let err = call(
            &host,
            "set_thread_runtime",
            json!({ "session_id": "s1", "runtime_id": "local" }),
        )
        .expect_err("must fail closed on remote read error");
        assert_eq!(err.code, "compute_authority_unreachable");
        assert_eq!(host.stored("runtime_threads", "s1"), Some(json!("remote")));
        assert!(
            !host.calls()[before..]
                .iter()
                .any(|entry| entry == "service.compute.get_session_compute")
        );
    }
}

#[test]
fn run_turn_and_resume_reject_incompatible_pin_before_dispatch() {
    let host = FakeHost::default();
    register_pair(&host);
    ok(&host, "set_default", json!({ "runtime_id": "remote" }));
    host.compute_pins
        .lock()
        .unwrap()
        .insert("s1".to_owned(), pin_json("s1", "local"));
    let turn_err = call(
        &host,
        "run_turn",
        json!({
            "session_id": "s1",
            "prompt": "hi",
            "model_config": { "provider": "p", "model": "m" }
        }),
    )
    .expect_err("run_turn must reject incompatible pin");
    assert_eq!(turn_err.code, "incompatible_compute_pin");
    let resume_err = call(&host, "resume", json!({ "session_id": "s1" }))
        .expect_err("resume must reject incompatible pin");
    assert_eq!(resume_err.code, "incompatible_compute_pin");
    assert!(!host.calls().iter().any(|entry| {
        entry == "service.runtime.remote.run_turn" || entry == "service.runtime.remote.resume"
    }));
}

#[test]
fn removed_compute_methods_return_unknown_method() {
    let host = FakeHost::default();
    for method in [
        "compute_status",
        "sleep_compute",
        "pull_changes",
        "remote_git_status",
        "remote_git_diff",
    ] {
        let err = call(&host, method, json!({ "session_id": "s1" }))
            .expect_err("removed method must fail");
        assert_eq!(err.code, "unknown_method", "method {method}");
    }
}
