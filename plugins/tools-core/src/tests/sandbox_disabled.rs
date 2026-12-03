use nacho_contracts::tools::ListToolsRes;
use serde_json::json;

use super::{FakeHost, call, decode, invoke, register};

fn session_defs(host: &FakeHost, session_id: &str) -> ListToolsRes {
    decode(
        call(
            host,
            "list_defs",
            json!({ "session_id": session_id, "host_only": false }),
        )
        .unwrap(),
    )
    .unwrap()
}

fn find_def<'a>(listed: &'a ListToolsRes, name: &str) -> &'a str {
    let matches: Vec<_> = listed.tools.iter().filter(|t| t.name == name).collect();
    assert_eq!(matches.len(), 1, "expected exactly one {name}");
    matches[0].description.as_str()
}

#[test]
fn explicit_disabled_builtin_with_registrant_wins_in_sandbox_list_and_invoke() {
    let host = FakeHost::with_sandbox("sandbox-router", false);
    register(&host, "plugin.custom", "run_command", "service.custom");
    register(&host, "plugin.extra", "extra_tool", "service.custom");
    call(
        &host,
        "set_disabled_builtins",
        json!({ "names": ["run_command"] }),
    )
    .unwrap();

    let listed = session_defs(&host, "s1");
    assert_eq!(find_def(&listed, "run_command"), "external");
    assert_eq!(find_def(&listed, "read_file"), "sandbox read_file");
    assert_eq!(find_def(&listed, "extra_tool"), "external");
    assert_eq!(
        find_def(&listed, "custom_tool"),
        "sandbox colliding custom_tool"
    );

    let run_res = invoke(&host, "run_command", json!({ "command": "pwd" }));
    assert!(run_res.ok);
    assert_eq!(run_res.output, "external output");

    let read_res = invoke(&host, "read_file", json!({ "path": "src/lib.rs" }));
    assert!(read_res.ok);
    assert_eq!(read_res.output, "sandbox ran read_file");
    assert_eq!(read_res.backend_used.as_deref(), Some("sandbox-router"));

    let extra_res = invoke(&host, "extra_tool", json!({}));
    assert!(extra_res.ok);
    assert_eq!(extra_res.output, "external output");
}

#[test]
fn registered_builtin_without_set_disabled_builtins_keeps_sandbox_tool() {
    let host = FakeHost::with_sandbox("sandbox-router", false);
    register(&host, "plugin.custom", "run_command", "service.custom");

    let listed = session_defs(&host, "s1");
    assert_eq!(find_def(&listed, "run_command"), "sandbox run_command");

    let run_res = invoke(&host, "run_command", json!({ "command": "pwd" }));
    assert!(run_res.ok);
    assert_eq!(run_res.output, "sandbox ran run_command");
    assert_eq!(run_res.backend_used.as_deref(), Some("sandbox-router"));
}

#[test]
fn disabled_builtin_without_live_registrant_falls_back_to_sandbox() {
    let host = FakeHost::with_sandbox("sandbox-router", false);
    call(
        &host,
        "set_disabled_builtins",
        json!({ "names": ["run_command"] }),
    )
    .unwrap();

    let listed = session_defs(&host, "s1");
    assert_eq!(find_def(&listed, "run_command"), "sandbox run_command");

    let run_res = invoke(&host, "run_command", json!({ "command": "pwd" }));
    assert!(run_res.ok);
    assert_eq!(run_res.output, "sandbox ran run_command");
    assert_eq!(run_res.backend_used.as_deref(), Some("sandbox-router"));
}

#[test]
fn unregistering_replacement_reverts_sandbox_list_and_invoke_to_sandbox() {
    let host = FakeHost::with_sandbox("sandbox-router", false);
    register(&host, "plugin.custom", "run_command", "service.custom");
    call(
        &host,
        "set_disabled_builtins",
        json!({ "names": ["run_command"] }),
    )
    .unwrap();
    assert_eq!(
        invoke(&host, "run_command", json!({ "command": "pwd" })).output,
        "external output"
    );

    call(
        &host,
        "unregister_plugin",
        json!({ "plugin_id": "plugin.custom" }),
    )
    .unwrap();

    let listed = session_defs(&host, "s1");
    assert_eq!(find_def(&listed, "run_command"), "sandbox run_command");

    let run_res = invoke(&host, "run_command", json!({ "command": "pwd" }));
    assert!(run_res.ok);
    assert_eq!(run_res.output, "sandbox ran run_command");
    assert_eq!(run_res.backend_used.as_deref(), Some("sandbox-router"));
}

#[test]
fn clearing_disabled_builtins_reverts_sandbox_list_and_invoke_to_sandbox() {
    let host = FakeHost::with_sandbox("sandbox-router", false);
    register(&host, "plugin.custom", "run_command", "service.custom");
    call(
        &host,
        "set_disabled_builtins",
        json!({ "names": ["run_command"] }),
    )
    .unwrap();
    assert_eq!(
        invoke(&host, "run_command", json!({ "command": "pwd" })).output,
        "external output"
    );

    call(&host, "set_disabled_builtins", json!({ "names": [] })).unwrap();

    let listed = session_defs(&host, "s1");
    assert_eq!(find_def(&listed, "run_command"), "sandbox run_command");

    let run_res = invoke(&host, "run_command", json!({ "command": "pwd" }));
    assert!(run_res.ok);
    assert_eq!(run_res.output, "sandbox ran run_command");
    assert_eq!(run_res.backend_used.as_deref(), Some("sandbox-router"));
}
