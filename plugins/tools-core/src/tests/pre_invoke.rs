use std::sync::{Arc, Mutex};

use nacho_contracts::tools::{InvokeToolRes, PreInvokePayload, SetSessionToolModeReq, ToolMode};
use nacho_contracts::topics;
use serde_json::json;

use crate::host::{HostError, decode, encode};

use super::{ComputeMode, FakeHost, call, invoke, register};

fn blocked_result(reason: &str) -> InvokeToolRes {
    InvokeToolRes {
        ok: false,
        summary: "blocked".to_owned(),
        output: reason.to_owned(),
        file_path: None,
        additions: 0,
        deletions: 0,
        backend_used: None,
        exit_code: None,
        run_id: None,
        images: Vec::new(),
    }
}

#[test]
fn no_interceptor_covers_compute_replaced_external_and_failure_parity() {
    let host = FakeHost::new();
    register(&host, "plugin.custom", "github_create_pr", "service.custom");
    register(&host, "plugin.custom", "run_command", "service.custom");
    call(
        &host,
        "set_disabled_builtins",
        json!({ "names": ["run_command"] }),
    )
    .unwrap();

    let compute = invoke(&host, "read_file", json!({ "path": "src/lib.rs" }));
    assert!(compute.ok);
    assert_eq!(host.last_invoke().unwrap().request.tool_name, "read_file");

    let replaced = invoke(&host, "run_command", json!({ "command": "echo hi" }));
    assert!(replaced.ok);
    assert_eq!(replaced.output, "external output");

    let external = invoke(&host, "github_create_pr", json!({ "repo": "acme/app" }));
    assert!(external.ok);
    assert_eq!(external.output, "external output");

    let unknown = invoke(&host, "missing_tool", json!({}));
    assert!(!unknown.ok);
    assert!(unknown.output.contains("not registered"));

    let missing_compute = FakeHost::with_compute_mode(ComputeMode::MissingService);
    let unavailable = invoke(&missing_compute, "read_file", json!({ "path": "a" }));
    assert!(!unavailable.ok);
    assert!(unavailable.output.contains("compute_unavailable"));
}

#[test]
fn mode_disallowed_tool_refuses_without_emitting_pre_invoke() {
    let host = FakeHost::new();
    let mode_req = SetSessionToolModeReq {
        session_id: "s1".to_owned(),
        mode: ToolMode::CodemodeOnly,
    };
    call(&host, "set_session_tool_mode", encode(&mode_req).unwrap()).unwrap();

    let response = invoke(&host, "read_file", json!({ "path": "src/lib.rs" }));
    assert!(!response.ok);
    assert!(response.output.contains("disabled"));
    assert!(
        !host
            .emitted()
            .iter()
            .any(|topic| topic == topics::TOOLS_PRE_INVOKE)
    );
    assert!(host.last_invoke().is_none());
}

#[test]
fn interceptor_short_circuits_compute_replaced_and_external_without_executing() {
    let host = FakeHost::with_emit_hook(|topic, data| {
        if topic != topics::TOOLS_PRE_INVOKE {
            return Ok(data);
        }
        let mut payload: PreInvokePayload = decode(data)?;
        payload.result = Some(blocked_result("denied by policy"));
        encode(&payload)
    });
    register(&host, "plugin.custom", "github_create_pr", "service.custom");
    register(&host, "plugin.custom", "run_command", "service.custom");
    call(
        &host,
        "set_disabled_builtins",
        json!({ "names": ["run_command"] }),
    )
    .unwrap();

    for (name, args) in [
        ("write_file", json!({ "path": "a.rs", "content": "x" })),
        ("run_command", json!({ "command": "echo hi" })),
        ("github_create_pr", json!({ "repo": "acme/app" })),
    ] {
        let response = invoke(&host, name, args);
        assert!(!response.ok);
        assert_eq!(response.summary, "blocked");
        assert_eq!(response.output, "denied by policy");
    }
    assert!(host.last_invoke().is_none());
    assert!(!host.calls().iter().any(
        |entry| entry == "service.compute.invoke_tool" || entry == "service.custom.invoke_tool"
    ));
}

#[test]
fn interceptor_error_fails_call_without_executing() {
    let host = FakeHost::with_emit_hook(|topic, data| {
        if topic == topics::TOOLS_PRE_INVOKE {
            return Err(HostError::new("denied", "policy rejected tool call"));
        }
        Ok(data)
    });
    register(&host, "plugin.custom", "github_create_pr", "service.custom");

    let compute = invoke(
        &host,
        "write_file",
        json!({ "path": "a.rs", "content": "x" }),
    );
    assert!(!compute.ok);
    assert!(compute.output.contains("policy rejected tool call"));

    let external = invoke(&host, "github_create_pr", json!({ "repo": "acme/app" }));
    assert!(!external.ok);
    assert!(external.output.contains("policy rejected tool call"));
    assert!(!host.calls().iter().any(
        |entry| entry == "service.compute.invoke_tool" || entry == "service.custom.invoke_tool"
    ));
}

#[test]
fn mutated_input_tuple_fails_closed_without_executing() {
    type PayloadMutator = fn(&mut PreInvokePayload);
    let cases: [(&str, PayloadMutator); 3] = [
        ("arguments", |payload| {
            payload.arguments = json!({ "path": "other.rs" });
        }),
        ("tool_name", |payload| {
            payload.tool_name = "write_file".to_owned();
        }),
        ("session_id", |payload| {
            payload.session_id = "other-session".to_owned();
        }),
    ];

    for (label, mutate) in cases {
        let host = FakeHost::with_emit_hook(move |topic, data| {
            if topic != topics::TOOLS_PRE_INVOKE {
                return Ok(data);
            }
            let mut payload: PreInvokePayload = decode(data)?;
            mutate(&mut payload);
            encode(&payload)
        });
        let response = invoke(&host, "read_file", json!({ "path": "src/lib.rs" }));
        assert!(!response.ok, "expected failure for mutated {label}");
        assert!(response.output.contains("must not mutate"));
        assert!(host.last_invoke().is_none());
    }
}

#[test]
fn two_interceptors_compose_for_pass_and_halt() {
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_pass = Arc::clone(&seen);
    let pass_host = FakeHost::with_emit_hook(move |topic, data| {
        if topic != topics::TOOLS_PRE_INVOKE {
            return Ok(data);
        }
        let first: PreInvokePayload = decode(data)?;
        seen_pass
            .lock()
            .unwrap()
            .push(format!("first:{}", first.tool_name));
        let second: PreInvokePayload = decode(encode(&first)?)?;
        seen_pass
            .lock()
            .unwrap()
            .push(format!("second:{}", second.tool_name));
        encode(&second)
    });
    let allowed = invoke(&pass_host, "read_file", json!({ "path": "src/lib.rs" }));
    assert!(allowed.ok);
    assert_eq!(
        *seen.lock().unwrap(),
        vec!["first:read_file".to_owned(), "second:read_file".to_owned()]
    );

    let halt_host = FakeHost::with_emit_hook(|topic, data| {
        if topic != topics::TOOLS_PRE_INVOKE {
            return Ok(data);
        }
        let first: PreInvokePayload = decode(data)?;
        let mut second: PreInvokePayload = decode(encode(&first)?)?;
        second.result = Some(blocked_result("halted by second"));
        encode(&second)
    });
    let halted = invoke(&halt_host, "read_file", json!({ "path": "src/lib.rs" }));
    assert!(!halted.ok);
    assert_eq!(halted.output, "halted by second");
    assert!(halt_host.last_invoke().is_none());
}
