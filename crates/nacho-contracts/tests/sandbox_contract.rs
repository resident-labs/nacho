use nacho_contracts::llm::ToolDef;
use nacho_contracts::runtime::{
    METHOD_SANDBOX_CAPACITY, METHOD_SANDBOX_ENSURE, METHOD_SANDBOX_INVOKE_TOOL,
    METHOD_SANDBOX_LIST_TOOLS, SandboxCapacityRes, SandboxEnsureReq, SandboxEnsureRes,
    SandboxInvokeToolReq, SandboxInvokeToolRes, SandboxListToolsReq, SandboxListToolsRes,
};
use serde_json::json;

#[test]
fn sandbox_ensure_roundtrip_preserves_fields() {
    let req = SandboxEnsureReq {
        session_id: "s-1".to_owned(),
    };
    let raw = serde_json::to_value(&req).unwrap();
    assert_eq!(raw, json!({ "session_id": "s-1" }));
    assert_eq!(serde_json::from_value::<SandboxEnsureReq>(raw).unwrap(), req);

    let res = SandboxEnsureRes {
        session_id: "s-1".to_owned(),
        runtime_id: "remote".to_owned(),
        ready: true,
        instance_id: Some("box-1".to_owned()),
        detail: Some("ready".to_owned()),
    };
    let raw_res = serde_json::to_value(&res).unwrap();
    assert_eq!(
        serde_json::from_value::<SandboxEnsureRes>(raw_res).unwrap(),
        res
    );

    let minimal = SandboxEnsureRes {
        session_id: "s-2".to_owned(),
        runtime_id: "remote".to_owned(),
        ready: false,
        instance_id: None,
        detail: None,
    };
    let raw_min = serde_json::to_value(&minimal).unwrap();
    assert!(raw_min.get("instance_id").is_none());
    assert!(raw_min.get("detail").is_none());
    assert_eq!(
        serde_json::from_value::<SandboxEnsureRes>(raw_min).unwrap(),
        minimal
    );
}

#[test]
fn sandbox_tools_and_capacity_roundtrip() {
    let list_req = SandboxListToolsReq {
        session_id: "s-3".to_owned(),
    };
    let raw_list = serde_json::to_value(&list_req).unwrap();
    assert_eq!(
        serde_json::from_value::<SandboxListToolsReq>(raw_list).unwrap(),
        list_req
    );

    let list_res = SandboxListToolsRes {
        tools: vec![ToolDef {
            name: "run_command".to_owned(),
            description: "Run a shell command.".to_owned(),
            parameters: json!({ "type": "object" }),
        }],
    };
    let raw_defs = serde_json::to_value(&list_res).unwrap();
    let decoded_defs: SandboxListToolsRes = serde_json::from_value(raw_defs).unwrap();
    assert_eq!(decoded_defs.tools.len(), 1);
    assert_eq!(decoded_defs.tools[0].name, "run_command");

    let invoke_req = SandboxInvokeToolReq {
        session_id: "s-3".to_owned(),
        tool_name: "run_command".to_owned(),
        arguments: json!({ "command": "pwd" }),
        host_only: false,
    };
    let raw_invoke = serde_json::to_value(&invoke_req).unwrap();
    let decoded_invoke: SandboxInvokeToolReq = serde_json::from_value(raw_invoke).unwrap();
    assert_eq!(decoded_invoke.tool_name, "run_command");

    let invoke_res = SandboxInvokeToolRes {
        ok: true,
        summary: "exit 0".to_owned(),
        output: "/workspace".to_owned(),
        file_path: None,
        additions: 0,
        deletions: 0,
        backend_used: Some("remote".to_owned()),
        exit_code: Some(0),
    };
    let raw_res = serde_json::to_value(&invoke_res).unwrap();
    let decoded_res: SandboxInvokeToolRes = serde_json::from_value(raw_res).unwrap();
    assert!(decoded_res.ok);
    assert_eq!(decoded_res.exit_code, Some(0));

    let cap = SandboxCapacityRes {
        available_slots: Some(4),
        active_sessions: 2,
        healthy: true,
    };
    let raw_cap = serde_json::to_value(&cap).unwrap();
    assert_eq!(
        serde_json::from_value::<SandboxCapacityRes>(raw_cap).unwrap(),
        cap
    );

    let empty_cap: SandboxCapacityRes = serde_json::from_value(json!({})).unwrap();
    assert_eq!(empty_cap, SandboxCapacityRes::default());
}

#[test]
fn sandbox_method_constants_match_wire_names() {
    assert_eq!(METHOD_SANDBOX_ENSURE, "sandbox_ensure");
    assert_eq!(METHOD_SANDBOX_LIST_TOOLS, "sandbox_list_tools");
    assert_eq!(METHOD_SANDBOX_INVOKE_TOOL, "sandbox_invoke_tool");
    assert_eq!(METHOD_SANDBOX_CAPACITY, "sandbox_capacity");
}
