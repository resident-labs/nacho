use serde_json::json;

use super::{FakeHost, call, invoke, list_defs, register};

fn names(host: &FakeHost) -> Vec<String> {
    list_defs(host)
        .tools
        .into_iter()
        .map(|tool| tool.name)
        .collect()
}

#[test]
fn a_registered_tool_takes_the_name_of_a_disabled_builtin() {
    let host = FakeHost::new();
    call(
        &host,
        "set_disabled_builtins",
        json!({ "names": ["run_command"] }),
    )
    .unwrap();
    assert!(names(&host).contains(&"read_file".to_owned()));
    register(&host, "plugin.custom", "run_command", "service.custom");
    let listed = list_defs(&host);
    let shell: Vec<_> = listed
        .tools
        .iter()
        .filter(|tool| tool.name == "run_command")
        .collect();
    assert_eq!(shell.len(), 1);
    assert_eq!(shell[0].description, "external");
}

#[test]
fn a_disabled_builtin_is_dispatched_to_its_registrant() {
    let host = FakeHost::new();
    register(&host, "plugin.custom", "run_command", "service.custom");
    call(
        &host,
        "set_disabled_builtins",
        json!({ "names": ["run_command"] }),
    )
    .unwrap();
    let result = invoke(&host, "run_command", json!({ "command": "echo hi" }));
    assert_eq!(result.output, "external output");
}

#[test]
fn only_builtin_names_can_be_disabled_and_the_default_is_none() {
    let host = FakeHost::new();
    assert!(names(&host).contains(&"read_file".to_owned()));
    let err = call(&host, "set_disabled_builtins", json!({ "names": ["nope"] })).unwrap_err();
    assert_eq!(err.code, "invalid_input");
}

#[test]
fn a_disabled_builtin_without_a_registrant_still_lists_and_runs() {
    let host = FakeHost::new();
    call(
        &host,
        "set_disabled_builtins",
        json!({ "names": ["run_command"] }),
    )
    .unwrap();
    assert!(names(&host).contains(&"run_command".to_owned()));
    let result = invoke(&host, "run_command", json!({ "command": "echo hi" }));
    assert_eq!(result.output, "ran: echo hi");
}
