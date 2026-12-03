use nacho_contracts::tools::{ListToolsRes, SessionToolModeRes, ToolMode};
use serde_json::json;

use super::{FakeHost, call, decode, invoke, register};

fn session_names(host: &FakeHost, session_id: &str) -> Vec<String> {
    let listed: ListToolsRes = decode(
        call(host, "list_defs", json!({ "session_id": session_id })).unwrap(),
    )
    .unwrap();
    listed.tools.into_iter().map(|tool| tool.name).collect()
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
fn sandbox_session_enforces_tool_mode_in_list_and_invoke() {
    let host = FakeHost::with_sandbox("sandbox-router", false);
    register(&host, "plugin.custom", "custom_tool", "service.custom");
    call(
        &host,
        "set_session_tool_mode",
        json!({ "session_id": "s1", "mode": "codemode_only" }),
    )
    .unwrap();

    let names = session_names(&host, "s1");
    assert!(!names.contains(&"run_command".to_owned()));
    assert!(!names.contains(&"custom_tool".to_owned()));

    let blocked = invoke(&host, "run_command", json!({ "command": "pwd" }));
    assert!(!blocked.ok);
    assert!(
        blocked
            .output
            .contains("disabled in codemode_only tool mode")
    );
}
