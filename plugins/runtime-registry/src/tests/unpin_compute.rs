use serde_json::{Value, json};

use super::{HostError, call, ok, register_standard_pair, with_kernel};

#[test]
fn unpin_compute_delegates_to_exact_active_bound_runtime() {
    let host = with_kernel(Some(json!({
        "plugins": [
            { "id": "nacho.runtime.local", "state": "Active" },
            { "id": "nacho.runtime.cloudflare", "state": "Active" }
        ]
    })));
    register_standard_pair(&host);
    let _ = ok(
        &host,
        "set_thread_runtime",
        json!({ "session_id": "s-cf", "runtime_id": "cloudflare" }),
    );
    let _ = ok(
        &host,
        "set_thread_runtime",
        json!({ "session_id": "s-local", "runtime_id": "local" }),
    );

    assert_eq!(
        ok(&host, "unpin_compute", json!({ "session_id": "s-cf" })),
        Value::Null
    );
    assert_eq!(
        ok(&host, "unpin_compute", json!({ "session_id": "s-local" })),
        Value::Null
    );
    assert!(
        host.calls()
            .contains(&"service.runtime.cloudflare.unpin_compute".to_owned())
    );
    assert!(
        host.calls()
            .contains(&"service.runtime.local.unpin_compute".to_owned())
    );
}

#[test]
fn unpin_compute_fails_closed_when_unbound_or_disabled_or_provider_errors() {
    let host = with_kernel(Some(json!({
        "plugins": [
            { "id": "nacho.runtime.local", "state": "Active" },
            { "id": "nacho.runtime.cloudflare", "state": "Disabled" }
        ]
    })));
    register_standard_pair(&host);

    let unbound = call(&host, "unpin_compute", json!({ "session_id": "missing" }))
        .expect_err("unbound");
    assert_eq!(unbound.code, "runtime_unbound");

    let _ = ok(
        &host,
        "set_thread_runtime",
        json!({ "session_id": "s-disabled", "runtime_id": "cloudflare" }),
    );
    let disabled = call(&host, "unpin_compute", json!({ "session_id": "s-disabled" }))
        .expect_err("disabled");
    assert_eq!(disabled.code, "runtime_unavailable");
    assert!(!host.calls().iter().any(|c| c.ends_with(".unpin_compute")));

    let _ = ok(
        &host,
        "set_thread_runtime",
        json!({ "session_id": "s-err", "runtime_id": "local" }),
    );
    *host
        .compute_error
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(HostError::new("clear_failed", "busy"));
    let clear_err = call(&host, "unpin_compute", json!({ "session_id": "s-err" }))
        .expect_err("clear error");
    assert_eq!(clear_err.code, "clear_failed");
}

#[test]
fn unpin_compute_fails_closed_when_kernel_status_missing_or_malformed() {
    let missing_status = with_kernel(None);
    register_standard_pair(&missing_status);
    let _ = ok(
        &missing_status,
        "set_thread_runtime",
        json!({ "session_id": "s1", "runtime_id": "local" }),
    );
    let err = call(&missing_status, "unpin_compute", json!({ "session_id": "s1" }))
        .expect_err("missing kernel status");
    assert_eq!(err.code, "runtime_unavailable");
    assert!(!missing_status.calls().iter().any(|c| c.ends_with(".unpin_compute")));

    let malformed_status = with_kernel(Some(json!({ "unexpected": true })));
    register_standard_pair(&malformed_status);
    let _ = ok(
        &malformed_status,
        "set_thread_runtime",
        json!({ "session_id": "s2", "runtime_id": "local" }),
    );
    let err = call(
        &malformed_status,
        "unpin_compute",
        json!({ "session_id": "s2" }),
    )
    .expect_err("malformed kernel status");
    assert_eq!(err.code, "runtime_unavailable");
    assert!(!malformed_status.calls().iter().any(|c| c.ends_with(".unpin_compute")));
}
