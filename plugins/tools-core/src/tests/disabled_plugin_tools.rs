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
        parent_call_id: None,
    }
}

#[test]
fn hide_plugin_tools_suppresses_existing_and_future_tools_of_that_plugin() {
    let host = FakeHost::new();
    register(&host, "plugin.alpha", "github_merge_pr", "service.custom");
    register(&host, "plugin.alpha", "github_read_pr", "service.custom");

    call(&host, "hide_plugin_tools", json!({ "plugin_id": "plugin.alpha" })).unwrap();
    register(&host, "plugin.alpha", "github_future_tool", "service.custom");

    assert!(host.emitted().iter().any(|topic| topic == topics::UI_UPDATED));
    let names = tool_names(&host);
    assert!(!names.contains(&"github_merge_pr".to_owned()));
    assert!(!names.contains(&"github_read_pr".to_owned()));
    assert!(!names.contains(&"github_future_tool".to_owned()));

    let err = block_on(execute::dispatch_tool(&host, &dispatch_req("github_merge_pr")))
        .expect_err("hidden plugin tool must fail");
    assert_eq!(err.code, "tool_disabled");

    let rejected = invoke(&host, "github_future_tool", json!({}));
    assert!(!rejected.ok);
    assert!(rejected.output.contains("is disabled"));
    assert!(
        !host
            .calls()
            .iter()
            .any(|entry| entry == "service.custom.invoke_tool")
    );
}

#[test]
fn reload_and_reregistration_keep_plugin_tools_hidden() {
    let host = FakeHost::new();
    register(&host, "plugin.alpha", "github_merge_pr", "service.custom");

    call(&host, "hide_plugin_tools", json!({ "plugin_id": "plugin.alpha" })).unwrap();
    call(&host, "unregister_plugin", json!({ "plugin_id": "plugin.alpha" })).unwrap();
    register(&host, "plugin.alpha", "github_merge_pr", "service.custom");

    assert!(!tool_names(&host).contains(&"github_merge_pr".to_owned()));
    let err = block_on(execute::dispatch_tool(&host, &dispatch_req("github_merge_pr")))
        .expect_err("re-registered hidden plugin tool must fail");
    assert_eq!(err.code, "tool_disabled");
}

#[test]
fn another_plugin_registering_same_tool_name_is_exposed_and_dispatched() {
    let host = FakeHost::new();
    register(&host, "plugin.alpha", "github_merge_pr", "service.custom");
    register(&host, "plugin.beta", "github_merge_pr", "service.custom_alt");

    call(&host, "hide_plugin_tools", json!({ "plugin_id": "plugin.alpha" })).unwrap();

    assert!(tool_names(&host).contains(&"github_merge_pr".to_owned()));
    let response = invoke(&host, "github_merge_pr", json!({}));
    assert!(response.ok);
    assert_eq!(response.output, "alt output");
    let calls = host.calls();
    assert!(calls.iter().any(|entry| entry == "service.custom_alt.invoke_tool"));
    assert!(!calls.iter().any(|entry| entry == "service.custom.invoke_tool"));
}

#[test]
fn show_plugin_tools_deletes_marker_and_reexposes_tools() {
    let host = FakeHost::new();
    register(&host, "plugin.alpha", "github_merge_pr", "service.custom");

    call(&host, "hide_plugin_tools", json!({ "plugin_id": "plugin.alpha" })).unwrap();
    assert!(!tool_names(&host).contains(&"github_merge_pr".to_owned()));

    call(&host, "show_plugin_tools", json!({ "plugin_id": "plugin.alpha" })).unwrap();
    assert!(block_on(store::load_hidden_plugins(&host)).unwrap().is_empty());
    assert!(host.calls().iter().any(|entry| entry == "service.storage.kv_delete"));
    assert!(tool_names(&host).contains(&"github_merge_pr".to_owned()));

    let response = invoke(&host, "github_merge_pr", json!({}));
    assert!(response.ok);
    assert_eq!(response.output, "external output");
}

#[test]
fn empty_plugin_id_and_unknown_fields_are_rejected() {
    let host = FakeHost::new();

    let empty = call(&host, "hide_plugin_tools", json!({ "plugin_id": "   " })).unwrap_err();
    assert_eq!(empty.code, "invalid_input");

    let typo = call(
        &host,
        "hide_plugin_tools",
        json!({ "plugin_id": "plugin.alpha", "all": true }),
    )
    .unwrap_err();
    assert_eq!(typo.code, "deserialize");

    let show_typo = call(
        &host,
        "show_plugin_tools",
        json!({ "plugin_id": "plugin.alpha", "extra": 1 }),
    )
    .unwrap_err();
    assert_eq!(show_typo.code, "deserialize");
}

#[test]
fn malformed_marker_fails_closed_in_discovery_and_dispatch() {
    let host = FakeHost::new();
    register(&host, "plugin.alpha", "github_read_pr", "service.custom");
    for bad in [json!({}), json!(false), json!("yes")] {
        host.put(json!({
            "namespace": "tools_config",
            "key": "hidden_plugins/plugin.alpha",
            "value": bad
        }))
        .unwrap();

        let list_err = call(&host, "list_defs", json!({})).expect_err("malformed marker must fail");
        assert_eq!(list_err.code, "invalid_policy");

        let invoke_err = block_on(execute::dispatch_tool(&host, &dispatch_req("github_read_pr")))
            .expect_err("malformed marker must fail dispatch");
        assert_eq!(invoke_err.code, "invalid_policy");
    }
    assert!(
        !host
            .calls()
            .iter()
            .any(|entry| entry == "service.custom.invoke_tool")
    );
}

struct FailingPolicyListHost<'a>(&'a FakeHost);

impl crate::host::Host for FailingPolicyListHost<'_> {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: serde_json::Value,
    ) -> crate::host::HostFuture<'a, Result<serde_json::Value, crate::host::HostError>> {
        if service == nacho_contracts::services::STORAGE
            && method == "kv_list"
            && input.get("namespace").and_then(serde_json::Value::as_str) == Some("tools_config")
        {
            return Box::pin(async {
                Err(crate::host::HostError::new("storage_down", "storage read failed"))
            });
        }
        self.0.call(service, method, input)
    }

    fn emit<'a>(
        &'a self,
        topic: &'a str,
        data: serde_json::Value,
    ) -> crate::host::HostFuture<'a, Result<serde_json::Value, crate::host::HostError>> {
        self.0.emit(topic, data)
    }
}

#[test]
fn unreadable_store_fails_closed_in_discovery_and_dispatch() {
    let inner = FakeHost::new();
    register(&inner, "plugin.alpha", "github_read_pr", "service.custom");
    let host = FailingPolicyListHost(&inner);

    let list_err = block_on(crate::api::dispatch(
        &host,
        nacho_contracts::services::TOOLS,
        "list_defs",
        json!({}),
    ))
    .expect_err("storage error must fail list_defs");
    assert_eq!(list_err.code, "storage_down");

    let invoke_err = block_on(execute::dispatch_tool(&host, &dispatch_req("github_read_pr")))
        .expect_err("storage error must fail dispatch");
    assert_eq!(invoke_err.code, "storage_down");
    assert!(
        !inner
            .calls()
            .iter()
            .any(|entry| entry == "service.custom.invoke_tool")
    );
}
