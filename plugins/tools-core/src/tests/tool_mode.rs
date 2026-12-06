use nacho_contracts::tools::{
    InvokeToolReq, InvokeToolRes, ListToolsReq, ListToolsRes, PreInvokePayload, SessionToolModeRes,
    ToolMode,
};
use nacho_contracts::topics;
use serde_json::json;

use super::{FakeHost, call, decode, encode, invoke, register};

fn session_names(host: &FakeHost, session_id: &str) -> Vec<String> {
    session_names_with_parent(host, session_id, None)
}

fn session_names_with_parent(
    host: &FakeHost,
    session_id: &str,
    parent_call_id: Option<&str>,
) -> Vec<String> {
    let req = ListToolsReq {
        session_id: Some(session_id.to_owned()),
        parent_call_id: parent_call_id.map(str::to_owned),
    };
    let listed: ListToolsRes =
        decode(call(host, "list_defs", encode(&req).unwrap()).unwrap()).unwrap();
    listed.tools.into_iter().map(|tool| tool.name).collect()
}

fn invoke_with_parent(
    host: &FakeHost,
    name: &str,
    arguments: serde_json::Value,
    parent_call_id: Option<&str>,
) -> InvokeToolRes {
    let request = InvokeToolReq {
        session_id: "s1".to_owned(),
        tool_name: name.to_owned(),
        arguments,
        parent_call_id: parent_call_id.map(str::to_owned),
    };
    decode(call(host, "invoke", encode(&request).unwrap()).unwrap()).unwrap()
}

#[test]
fn default_mode_is_all_and_invalid_session_is_rejected() {
    let host = FakeHost::new();
    let res: SessionToolModeRes = decode(
        call(&host, "get_session_tool_mode", json!({ "session_id": "s1" })).unwrap(),
    )
    .unwrap();
    assert_eq!(res.mode, ToolMode::All);
    let err = call(
        &host,
        "set_session_tool_mode",
        json!({ "session_id": "  ", "mode": "normal" }),
    )
    .unwrap_err();
    assert_eq!(err.code, "invalid_input");
}

#[test]
fn normal_mode_hides_and_blocks_code_exec_while_keeping_discrete_tools() {
    let host = FakeHost::new();
    register(&host, "plugin.custom", "custom_tool", "service.custom");
    let set: SessionToolModeRes = decode(
        call(
            &host,
            "set_session_tool_mode",
            json!({ "session_id": "s1", "mode": "normal" }),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(set.mode, ToolMode::Normal);

    let names = session_names(&host, "s1");
    assert!(!names.contains(&"code_exec".to_owned()));
    assert!(names.contains(&"read_file".to_owned()));
    assert!(names.contains(&"run_command".to_owned()));
    assert!(names.contains(&"custom_tool".to_owned()));

    let blocked = invoke(&host, "code_exec", json!({ "code": "1 + 1" }));
    assert!(!blocked.ok);
    assert!(blocked.output.contains("disabled in normal tool mode"));

    let read = invoke(&host, "read_file", json!({ "path": "src/lib.rs" }));
    assert!(read.ok);
}

#[test]
fn codemode_only_exposes_only_code_exec_and_blocks_discrete_and_registered_tools() {
    let host = FakeHost::new();
    register(&host, "plugin.custom", "custom_tool", "service.custom");
    call(
        &host,
        "set_session_tool_mode",
        json!({ "session_id": "s1", "mode": "codemode_only" }),
    )
    .unwrap();

    let names = session_names(&host, "s1");
    assert_eq!(names, vec!["code_exec".to_owned()]);

    let blocked_read = invoke(&host, "read_file", json!({ "path": "src/lib.rs" }));
    assert!(!blocked_read.ok);
    assert!(
        blocked_read
            .output
            .contains("disabled in codemode_only tool mode")
    );

    let blocked_custom = invoke(&host, "custom_tool", json!({}));
    assert!(!blocked_custom.ok);
    assert!(
        blocked_custom
            .output
            .contains("disabled in codemode_only tool mode")
    );

    let other_session = session_names(&host, "s2");
    assert!(other_session.contains(&"read_file".to_owned()));
    assert!(other_session.contains(&"code_exec".to_owned()));

    call(
        &host,
        "set_session_tool_mode",
        json!({ "session_id": "s1", "mode": "all" }),
    )
    .unwrap();
    let restored = session_names(&host, "s1");
    assert!(restored.contains(&"read_file".to_owned()));
    assert!(restored.contains(&"code_exec".to_owned()));
}

#[test]
fn codemode_only_allows_nested_catalog_and_invoke_while_blocking_code_exec_recursion() {
    let host = FakeHost::new();
    register(&host, "plugin.custom", "custom_tool", "service.custom");
    call(
        &host,
        "set_session_tool_mode",
        json!({ "session_id": "s1", "mode": "codemode_only" }),
    )
    .unwrap();

    assert_eq!(session_names_with_parent(&host, "s1", None), vec!["code_exec"]);
    assert_eq!(
        session_names_with_parent(&host, "s1", Some("   ")),
        vec!["code_exec"]
    );
    let blank_blocked = invoke_with_parent(
        &host,
        "read_file",
        json!({ "path": "src/lib.rs" }),
        Some("  "),
    );
    assert!(!blank_blocked.ok);
    assert!(blank_blocked.output.contains("disabled in codemode_only tool mode"));

    let nested_names = session_names_with_parent(&host, "s1", Some("run-1"));
    assert!(!nested_names.contains(&"code_exec".to_owned()));
    assert!(nested_names.contains(&"read_file".to_owned()));
    assert!(nested_names.contains(&"run_command".to_owned()));
    assert!(nested_names.contains(&"custom_tool".to_owned()));

    let nested_read = invoke_with_parent(
        &host,
        "read_file",
        json!({ "path": "src/lib.rs" }),
        Some("run-1"),
    );
    assert!(nested_read.ok);

    let nested_custom = invoke_with_parent(&host, "custom_tool", json!({}), Some("run-1"));
    assert!(nested_custom.ok);
    assert_eq!(nested_custom.output, "external output");

    let recursive = invoke_with_parent(
        &host,
        "code_exec",
        json!({ "code": "1 + 1" }),
        Some("run-1"),
    );
    assert!(!recursive.ok);
    assert!(recursive.output.contains("nested tool call cannot invoke 'code_exec'"));
}

#[test]
fn nested_list_defs_requires_nonblank_session_id() {
    let host = FakeHost::new();
    let missing_sid = call(
        &host,
        "list_defs",
        encode(&ListToolsReq {
            session_id: None,
            parent_call_id: Some("run-1".to_owned()),
        })
        .unwrap(),
    )
    .unwrap_err();
    assert_eq!(missing_sid.code, "invalid_argument");

    let blank_sid = call(
        &host,
        "list_defs",
        encode(&ListToolsReq {
            session_id: Some("  ".to_owned()),
            parent_call_id: Some("run-1".to_owned()),
        })
        .unwrap(),
    )
    .unwrap_err();
    assert_eq!(blank_sid.code, "invalid_argument");
}

#[test]
fn nested_invoke_runs_pre_invoke_and_honors_denial() {
    let host = FakeHost::with_emit_hook(|topic, data| {
        if topic != topics::TOOLS_PRE_INVOKE {
            return Ok(data);
        }
        let mut payload: PreInvokePayload = decode(data)?;
        if payload.tool_name == "custom_tool" {
            payload.result = Some(InvokeToolRes {
                ok: false,
                summary: "blocked".to_owned(),
                output: "denied by dyna.ops".to_owned(),
                file_path: None,
                additions: 0,
                deletions: 0,
                backend_used: None,
                exit_code: None,
                run_id: None,
                images: Vec::new(),
            });
        }
        encode(&payload)
    });
    register(&host, "plugin.custom", "custom_tool", "service.custom");
    call(
        &host,
        "set_session_tool_mode",
        json!({ "session_id": "s1", "mode": "codemode_only" }),
    )
    .unwrap();

    let allowed = invoke_with_parent(
        &host,
        "read_file",
        json!({ "path": "src/lib.rs" }),
        Some("run-2"),
    );
    assert!(allowed.ok);
    assert!(
        host.emitted()
            .iter()
            .any(|topic| topic == topics::TOOLS_PRE_INVOKE)
    );

    let denied = invoke_with_parent(&host, "custom_tool", json!({}), Some("run-2"));
    assert!(!denied.ok);
    assert_eq!(denied.output, "denied by dyna.ops");
    assert!(
        !host
            .calls()
            .iter()
            .any(|entry| entry == "service.custom.invoke_tool")
    );
}
