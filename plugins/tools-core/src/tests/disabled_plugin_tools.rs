use nacho_contracts::tools::InvokeToolReq;
use nacho_contracts::topics;
use serde_json::json;

use crate::{execute, store};

use super::{FakeHost, block_on, call, invoke, register, tool_names};

fn dispatch_req(tool_name: &str) -> InvokeToolReq {
    InvokeToolReq {
        session_id: "s1".to_owned(),
        tool_name: tool_name.to_owned(),
        arguments: json!({}),
    }
}

#[test]
fn disabled_tool_is_omitted_and_rejected_while_other_plugin_tools_stay_active() {
    let host = FakeHost::new();
    register(&host, "plugin.alpha", "github_merge_pr", "service.custom");
    register(&host, "plugin.alpha", "github_read_pr", "service.custom");

    call(
        &host,
        "set_disabled_plugin_tools",
        json!({
            "plugin_id": "plugin.alpha",
            "names": ["github_merge_pr", " github_merge_pr "]
        }),
    )
    .unwrap();

    assert!(
        host.emitted()
            .iter()
            .any(|topic| topic == topics::UI_UPDATED)
    );
    let names = tool_names(&host);
    assert!(!names.contains(&"github_merge_pr".to_owned()));
    assert!(names.contains(&"github_read_pr".to_owned()));

    let err = block_on(execute::dispatch_tool(
        &host,
        &dispatch_req("github_merge_pr"),
    ))
    .expect_err("disabled tool must fail");
    assert_eq!(err.code, "tool_disabled");

    let rejected = invoke(&host, "github_merge_pr", json!({}));
    assert!(!rejected.ok);
    assert!(rejected.output.contains("is disabled"));
    assert!(
        !host
            .calls()
            .iter()
            .any(|entry| entry == "service.custom.invoke_tool")
    );

    let allowed = invoke(&host, "github_read_pr", json!({}));
    assert!(allowed.ok);
    assert_eq!(allowed.output, "external output");
}

#[test]
fn reload_and_reregistration_keep_disabled_tool_suppressed() {
    let host = FakeHost::new();
    register(&host, "plugin.alpha", "github_merge_pr", "service.custom");
    register(&host, "plugin.alpha", "github_read_pr", "service.custom");

    call(
        &host,
        "set_disabled_plugin_tools",
        json!({ "plugin_id": "plugin.alpha", "names": ["github_merge_pr"] }),
    )
    .unwrap();

    call(
        &host,
        "unregister_plugin",
        json!({ "plugin_id": "plugin.alpha" }),
    )
    .unwrap();
    register(&host, "plugin.alpha", "github_merge_pr", "service.custom");
    register(&host, "plugin.alpha", "github_read_pr", "service.custom");

    let names = tool_names(&host);
    assert!(!names.contains(&"github_merge_pr".to_owned()));
    assert!(names.contains(&"github_read_pr".to_owned()));

    let err = block_on(execute::dispatch_tool(
        &host,
        &dispatch_req("github_merge_pr"),
    ))
    .expect_err("re-registered disabled tool must fail");
    assert_eq!(err.code, "tool_disabled");

    let rejected = invoke(&host, "github_merge_pr", json!({}));
    assert!(!rejected.ok);
    assert!(rejected.output.contains("is disabled"));

    let allowed = invoke(&host, "github_read_pr", json!({}));
    assert!(allowed.ok);
    assert_eq!(allowed.output, "external output");
}

#[test]
fn another_plugin_registering_same_tool_name_is_exposed_and_dispatched() {
    let host = FakeHost::new();
    register(&host, "plugin.alpha", "github_merge_pr", "service.custom");
    register(
        &host,
        "plugin.beta",
        "github_merge_pr",
        "service.custom_alt",
    );

    call(
        &host,
        "set_disabled_plugin_tools",
        json!({ "plugin_id": "plugin.alpha", "names": ["github_merge_pr"] }),
    )
    .unwrap();

    let names = tool_names(&host);
    assert!(names.contains(&"github_merge_pr".to_owned()));

    let response = invoke(&host, "github_merge_pr", json!({}));
    assert!(response.ok);
    assert_eq!(response.output, "alt output");
    let calls = host.calls();
    assert!(
        calls
            .iter()
            .any(|entry| entry == "service.custom_alt.invoke_tool")
    );
    assert!(
        !calls
            .iter()
            .any(|entry| entry == "service.custom.invoke_tool")
    );
}

#[test]
fn clearing_disabled_list_reexposes_tool_and_deletes_key() {
    let host = FakeHost::new();
    register(&host, "plugin.alpha", "github_merge_pr", "service.custom");

    call(
        &host,
        "set_disabled_plugin_tools",
        json!({ "plugin_id": "plugin.alpha", "names": ["github_merge_pr"] }),
    )
    .unwrap();
    assert!(!tool_names(&host).contains(&"github_merge_pr".to_owned()));
    assert!(!invoke(&host, "github_merge_pr", json!({})).ok);

    call(
        &host,
        "set_disabled_plugin_tools",
        json!({ "plugin_id": "plugin.alpha", "names": [] }),
    )
    .unwrap();

    assert!(block_on(store::disabled_plugin_tools(&host, "plugin.alpha")).is_empty());
    assert!(
        host.calls()
            .iter()
            .any(|entry| entry == "service.storage.kv_delete")
    );
    assert!(tool_names(&host).contains(&"github_merge_pr".to_owned()));

    let response = invoke(&host, "github_merge_pr", json!({}));
    assert!(response.ok);
    assert_eq!(response.output, "external output");
}

#[test]
fn invalid_plugin_id_or_tool_name_is_rejected() {
    let host = FakeHost::new();

    let empty_plugin = call(
        &host,
        "set_disabled_plugin_tools",
        json!({ "plugin_id": "   ", "names": ["github_merge_pr"] }),
    )
    .unwrap_err();
    assert_eq!(empty_plugin.code, "invalid_input");

    let empty_tool = call(
        &host,
        "set_disabled_plugin_tools",
        json!({ "plugin_id": "plugin.alpha", "names": ["github_merge_pr", "  "] }),
    )
    .unwrap_err();
    assert_eq!(empty_tool.code, "invalid_input");
}
