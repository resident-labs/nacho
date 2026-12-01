use nacho_contracts::agent::SteerRes;
use nacho_contracts::tools::TurnStatusRes;
use serde_json::json;

use nacho_contracts::runtime::RuntimeReadiness;

use super::{FakeHost, decode, ok, register, target};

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

fn assign(host: &FakeHost, session_id: &str, runtime_id: &str) {
    ok(
        host,
        "set_thread_runtime",
        json!({ "session_id": session_id, "runtime_id": runtime_id }),
    );
}

fn status(host: &FakeHost, session_id: &str) -> TurnStatusRes {
    decode(ok(host, "turn_status", json!({ "session_id": session_id }))).expect("status")
}

#[test]
fn turn_status_reaches_the_remote_target_of_the_thread() {
    let host = FakeHost::default();
    register_pair(&host);
    assign(&host, "remote-1", "remote");
    assert!(status(&host, "remote-1").running);
    assert!(
        host.calls()
            .contains(&"service.runtime.remote.turn_status".to_owned())
    );
    assert!(
        !host
            .calls()
            .contains(&"service.runtime.local.turn_status".to_owned())
    );
}

#[test]
fn turn_status_reaches_the_local_target_of_the_thread() {
    let host = FakeHost::default();
    register_pair(&host);
    assign(&host, "local-1", "local");
    assert!(!status(&host, "local-1").running);
    assert!(
        host.calls()
            .contains(&"service.runtime.local.turn_status".to_owned())
    );
}

#[test]
fn cancel_turn_reaches_the_remote_target_of_the_thread() {
    let host = FakeHost::default();
    register_pair(&host);
    assign(&host, "remote-1", "remote");
    ok(&host, "cancel_turn", json!({ "session_id": "remote-1" }));
    assert!(
        host.calls()
            .contains(&"service.runtime.remote.cancel_turn".to_owned())
    );
    assert!(
        !host
            .calls()
            .contains(&"service.runtime.local.cancel_turn".to_owned())
    );
}

fn steer(host: &FakeHost, session_id: &str, content: &str) -> SteerRes {
    decode(ok(
        host,
        "steer",
        json!({ "session_id": session_id, "content": content }),
    ))
    .expect("steer")
}

#[test]
fn steer_reaches_the_remote_target_of_the_thread() {
    let host = FakeHost::default();
    register_pair(&host);
    assign(&host, "remote-1", "remote");
    assert_eq!(steer(&host, "remote-1", "focus").queued, 1);
    assert!(
        host.calls()
            .contains(&"service.runtime.remote.steer".to_owned())
    );
    assert!(
        !host
            .calls()
            .contains(&"service.runtime.local.steer".to_owned())
    );
}

#[test]
fn steer_reaches_the_local_target_of_the_thread() {
    let host = FakeHost::default();
    register_pair(&host);
    assign(&host, "local-1", "local");
    assert_eq!(steer(&host, "local-1", "focus").queued, 1);
    assert!(
        host.calls()
            .contains(&"service.runtime.local.steer".to_owned())
    );
}

#[test]
fn runtime_without_lifecycle_methods_falls_back_to_the_loop() {
    let host = FakeHost::default();
    register(
        &host,
        target(
            "bare",
            "nacho.runtime.bare",
            "service.runtime.bare",
            100,
            RuntimeReadiness::Ready,
        ),
    );
    assign(&host, "bare-1", "bare");
    assert!(status(&host, "bare-1").running);
    assert_eq!(steer(&host, "bare-1", "focus").queued, 2);
    ok(&host, "cancel_turn", json!({ "session_id": "bare-1" }));
    let calls = host.calls();
    assert!(calls.contains(&"service.runtime.bare.turn_status".to_owned()));
    assert!(calls.contains(&"service.runtime.bare.steer".to_owned()));
    assert!(calls.contains(&"service.loop.turn_status".to_owned()));
    assert!(calls.contains(&"service.loop.steer".to_owned()));
    assert!(calls.contains(&"service.loop.cancel_turn".to_owned()));
}

#[test]
fn lifecycle_calls_use_the_loop_before_any_runtime_registers() {
    let host = FakeHost::default();
    assert!(status(&host, "s1").running);
    assert_eq!(steer(&host, "s1", "focus").queued, 2);
    let calls = host.calls();
    assert!(calls.contains(&"service.loop.turn_status".to_owned()));
    assert!(calls.contains(&"service.loop.steer".to_owned()));
}
