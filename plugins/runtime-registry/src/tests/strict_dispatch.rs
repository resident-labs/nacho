use nacho_contracts::agent::TurnRes;
use nacho_contracts::runtime::RuntimeReadiness;
use serde_json::{Value, json};

use super::{FakeHost, call, decode, ok, register, target, with_kernel};

fn register_neutral_pair(host: &FakeHost) {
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
            "remote-a",
            "nacho.runtime.remote",
            "service.runtime.remote",
            100,
            RuntimeReadiness::Ready,
        ),
    );
}

fn turn_input(session_id: &str, expected_runtime_id: Option<&str>) -> Value {
    let mut val = json!({
        "session_id": session_id,
        "prompt": "hello",
        "model_config": { "provider": "p", "model": "m" }
    });
    if let Some(expected) = expected_runtime_id {
        val["expected_runtime_id"] = json!(expected);
    }
    val
}

fn resume_input(session_id: &str, expected_runtime_id: Option<&str>) -> Value {
    let mut val = json!({
        "session_id": session_id,
        "step_budget": 2
    });
    if let Some(expected) = expected_runtime_id {
        val["expected_runtime_id"] = json!(expected);
    }
    val
}

#[test]
fn strict_dispatch_matches_active_binding_without_rewriting_assignment() {
    let host = with_kernel(Some(json!({
        "plugins": [
            { "id": "nacho.runtime.local", "state": "Active" },
            { "id": "nacho.runtime.remote", "state": "Active" }
        ]
    })));
    register_neutral_pair(&host);
    let _ = ok(
        &host,
        "set_thread_runtime",
        json!({ "session_id": "s1", "runtime_id": "remote-a" }),
    );
    let emitted_before = host.emitted().len();

    let _: TurnRes = decode(ok(&host, "run_turn", turn_input("s1", Some("remote-a"))))
        .expect("strict run_turn");
    let _: TurnRes = decode(ok(&host, "resume", resume_input("s1", Some("remote-a"))))
        .expect("strict resume");

    assert!(
        host.calls()
            .contains(&"service.runtime.remote.run_turn".to_owned())
    );
    assert!(
        host.calls()
            .contains(&"service.runtime.remote.resume".to_owned())
    );
    assert_eq!(host.emitted().len(), emitted_before);
}

#[test]
fn strict_dispatch_refuses_unbound_thread_without_fallback_or_write() {
    let host = FakeHost::default();
    register_neutral_pair(&host);

    let err = call(&host, "run_turn", turn_input("unbound", Some("local")))
        .expect_err("unbound run_turn");
    assert_eq!(err.code, "runtime_assignment_mismatch");
    let err = call(&host, "resume", resume_input("unbound", Some("local")))
        .expect_err("unbound resume");
    assert_eq!(err.code, "runtime_assignment_mismatch");

    assert_eq!(host.stored("runtime_threads", "unbound"), None);
    assert!(!host.calls().iter().any(|c| c.ends_with(".run_turn")));
    assert!(!host.calls().iter().any(|c| c.ends_with(".resume")));
}

#[test]
fn strict_dispatch_refuses_disabled_runtime_binding() {
    let host = with_kernel(Some(json!({
        "plugins": [
            { "id": "nacho.runtime.local", "state": "Active" },
            { "id": "nacho.runtime.remote", "state": "Disabled" }
        ]
    })));
    register_neutral_pair(&host);
    let _ = ok(
        &host,
        "set_thread_runtime",
        json!({ "session_id": "s2", "runtime_id": "remote-a" }),
    );

    let err = call(&host, "run_turn", turn_input("s2", Some("remote-a")))
        .expect_err("disabled run_turn");
    assert_eq!(err.code, "runtime_assignment_mismatch");
    let err = call(&host, "resume", resume_input("s2", Some("remote-a")))
        .expect_err("disabled resume");
    assert_eq!(err.code, "runtime_assignment_mismatch");

    assert_eq!(host.stored("runtime_threads", "s2"), Some(json!("remote-a")));
    assert!(!host.calls().iter().any(|c| c.ends_with(".run_turn")));
    assert!(!host.calls().iter().any(|c| c.ends_with(".resume")));
}

#[test]
fn strict_dispatch_refuses_different_binding_without_overwriting() {
    let host = FakeHost::default();
    register_neutral_pair(&host);
    let _ = ok(
        &host,
        "set_thread_runtime",
        json!({ "session_id": "s3", "runtime_id": "local" }),
    );

    let err = call(&host, "run_turn", turn_input("s3", Some("remote-a")))
        .expect_err("mismatch run_turn");
    assert_eq!(err.code, "runtime_assignment_mismatch");
    let err = call(&host, "resume", resume_input("s3", Some("remote-a")))
        .expect_err("mismatch resume");
    assert_eq!(err.code, "runtime_assignment_mismatch");

    assert_eq!(host.stored("runtime_threads", "s3"), Some(json!("local")));
    assert!(!host.calls().iter().any(|c| c.ends_with(".run_turn")));
    assert!(!host.calls().iter().any(|c| c.ends_with(".resume")));
}

#[test]
fn omitted_expected_runtime_id_preserves_standalone_fallback() {
    let host = FakeHost::default();
    register(
        &host,
        target(
            "local",
            "nacho.runtime.local",
            "service.runtime.local",
            50,
            RuntimeReadiness::Ready,
        ),
    );

    let _: TurnRes =
        decode(ok(&host, "run_turn", turn_input("s4", None))).expect("fallback run_turn");
    let _: TurnRes =
        decode(ok(&host, "resume", resume_input("s4", None))).expect("fallback resume");

    assert_eq!(host.stored("runtime_threads", "s4"), Some(json!("local")));
    assert!(
        host.calls()
            .contains(&"service.runtime.local.run_turn".to_owned())
    );
    assert!(
        host.calls()
            .contains(&"service.runtime.local.resume".to_owned())
    );
}

#[test]
fn strict_dispatch_refuses_when_kernel_status_errors_or_is_malformed() {
    for status in [None, Some(json!({ "unexpected": true }))] {
        let host = with_kernel(status);
        register_neutral_pair(&host);
        let _ = ok(
            &host,
            "set_thread_runtime",
            json!({ "session_id": "s-match", "runtime_id": "local" }),
        );
        let emitted_before = host.emitted().len();

        let err = call(&host, "run_turn", turn_input("s-match", Some("local")))
            .expect_err("strict run_turn without valid kernel status");
        assert_eq!(err.code, "runtime_assignment_mismatch");
        let err = call(&host, "resume", resume_input("s-match", Some("local")))
            .expect_err("strict resume without valid kernel status");
        assert_eq!(err.code, "runtime_assignment_mismatch");

        assert_eq!(host.stored("runtime_threads", "s-match"), Some(json!("local")));
        assert_eq!(host.emitted().len(), emitted_before);
        assert!(!host.calls().iter().any(|c| c.ends_with(".run_turn")));
        assert!(!host.calls().iter().any(|c| c.ends_with(".resume")));
    }
}
