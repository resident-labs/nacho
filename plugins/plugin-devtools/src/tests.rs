#![allow(clippy::expect_used)]

use std::collections::BTreeMap;
use std::sync::Mutex;

use nacho_contracts::services;
use nacho_contracts::storage::{KvGetReq, KvPutReq};
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes, RegisterToolReq};
use serde_json::{Value, json};

use crate::api;
use crate::host::{Host, HostError, HostFuture, decode};
use crate::manifest::SERVICE;

#[derive(Default)]
struct FakeHost {
    kv: Mutex<BTreeMap<(String, String), Value>>,
    tools: Mutex<Vec<String>>,
    files: Mutex<BTreeMap<String, String>>,
    ui_calls: Mutex<Vec<(String, Value)>>,
    kernel_calls: Mutex<Vec<(String, Value)>>,
}

impl FakeHost {
    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match service {
            services::STORAGE => self.handle_storage(method, input),
            services::TOOLS => self.handle_tools(method, input),
            services::KERNEL_CONTROL => self.handle_kernel(method, input),
            services::UI | "service.ui.shell" => self.handle_ui(method, input),
            services::WORKSPACE if method == "write_file" => self.handle_write(input),
            _ => Err(HostError::new("unsupported", format!("{service}.{method}"))),
        }
    }

    fn handle_storage(&self, method: &str, input: Value) -> Result<Value, HostError> {
        match method {
            "kv_get" => {
                let req: KvGetReq = decode(input)?;
                let val = self
                    .kv
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&(req.namespace, req.key))
                    .cloned();
                Ok(json!({ "value": val }))
            }
            "kv_put" => {
                let req: KvPutReq = decode(input)?;
                self.kv
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert((req.namespace, req.key), req.value);
                Ok(Value::Null)
            }
            _ => Err(HostError::new("unsupported", method)),
        }
    }

    fn handle_tools(&self, method: &str, input: Value) -> Result<Value, HostError> {
        match method {
            "register_tool" => {
                let req: RegisterToolReq = decode(input)?;
                self.tools
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(req.def.name);
                Ok(Value::Null)
            }
            "unregister_plugin" => {
                self.tools.lock().unwrap_or_else(|e| e.into_inner()).clear();
                Ok(Value::Null)
            }
            _ => Err(HostError::new("unsupported", method)),
        }
    }

    fn handle_kernel(&self, method: &str, input: Value) -> Result<Value, HostError> {
        match method {
            "status" => Ok(json!({
                "contracts_version": "0.1.0",
                "plugins": [{ "id": "nacho.ui.shell", "state": "Active" }]
            })),
            "list_persisted" => Ok(json!({ "plugins": [] })),
            other => {
                self.kernel_calls
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((other.to_owned(), input));
                Ok(json!({ "ok": true, "method": other }))
            }
        }
    }

    fn handle_ui(&self, method: &str, input: Value) -> Result<Value, HostError> {
        if method == "get_snapshot" {
            return Ok(json!({
                "root": null,
                "surfaces": [],
                "theme": {},
                "layout": {}
            }));
        }
        self.ui_calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((method.to_owned(), input));
        Ok(Value::Null)
    }

    fn handle_write(&self, input: Value) -> Result<Value, HostError> {
        let path = input
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let content = input
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        self.files
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(path, content);
        Ok(Value::Null)
    }
}

impl Host for FakeHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        let res = self.handle(service, method, input);
        Box::pin(async move { res })
    }

    fn emit<'a>(&'a self, _topic: &'a str, _data: Value) -> HostFuture<'a, Result<(), HostError>> {
        Box::pin(async { Ok(()) })
    }
}

fn run<F: std::future::Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    loop {
        if let std::task::Poll::Ready(out) = future.as_mut().poll(&mut cx) {
            return out;
        }
    }
}

fn call_tool(host: &FakeHost, name: &str, arguments: Value) -> Result<InvokeToolRes, HostError> {
    let req = InvokeToolReq {
        session_id: "sess-1".to_owned(),
        tool_name: name.to_owned(),
        arguments,
        parent_call_id: None,
    };
    let raw = run(api::dispatch(
        host,
        SERVICE,
        "invoke_tool",
        serde_json::to_value(req).expect("encode"),
    ))?;
    serde_json::from_value(raw).map_err(|e| HostError::new("decode", e.to_string()))
}

#[test]
fn mount_registers_all_scopes_by_default_and_scoping_down_blocks_tools() {
    let host = FakeHost::default();
    run(api::mount(&host)).expect("mount");
    let registered = host.tools.lock().expect("lock").clone();
    assert!(registered.contains(&"nacho_docs".to_owned()));
    assert!(registered.contains(&"ui_set_theme".to_owned()));
    assert!(registered.contains(&"plugin_load_file".to_owned()));
    assert!(registered.contains(&"plugin_enable".to_owned()));

    let _ = run(api::dispatch(
        &host,
        SERVICE,
        "set_permission",
        json!({ "scope": "plugin_install", "enabled": false }),
    ))
    .expect("disable scope");
    let after = host.tools.lock().expect("lock").clone();
    assert!(!after.contains(&"plugin_load_file".to_owned()));
    assert!(after.contains(&"ui_set_theme".to_owned()));

    let denied = call_tool(&host, "plugin_load_file", json!({ "path": "/tmp/a.wasm" }));
    assert!(denied.is_err());
    if let Err(err) = denied {
        assert_eq!(err.code, "permission_denied");
    }
}

#[test]
fn docs_and_live_ui_overrides_work_and_reset_cleanly() {
    let host = FakeHost::default();
    run(api::mount(&host)).expect("mount");

    let docs = call_tool(&host, "nacho_docs", json!({ "topic": "slots-themes" })).expect("docs");
    assert!(docs.ok);
    let parsed: Value = serde_json::from_str(&docs.output).expect("docs json");
    let content = parsed["content"].as_str().unwrap_or_default();
    assert!(content.contains("header_extra"));
    assert!(content.contains("ThemePatch"));

    let themed = call_tool(
        &host,
        "ui_set_theme",
        json!({ "accent": "#FF7A18", "radius": 10 }),
    )
    .expect("theme");
    assert!(themed.ok);

    let surfaced = call_tool(
        &host,
        "ui_register_surface",
        json!({
            "surface_id": "custom.pill",
            "slot": "header_extra",
            "root": { "type": "badge", "label": "LIVE", "tone": "accent" }
        }),
    )
    .expect("surface");
    assert!(surfaced.ok);

    let removed = call_tool(
        &host,
        "ui_remove_surface",
        json!({ "surface_id": "custom.pill" }),
    )
    .expect("remove");
    let removed_json: Value = serde_json::from_str(&removed.output).expect("removed json");
    assert_eq!(removed_json["removed"], true);

    let _ = run(api::dispatch(&host, SERVICE, "reset_overrides", Value::Null)).expect("reset");
    let calls = host.ui_calls.lock().expect("lock");
    assert!(calls.iter().any(|(m, _)| m == "set_theme_patch"));
    assert!(calls.iter().any(|(m, _)| m == "register_slot_surface"));
    assert!(calls.iter().any(|(m, _)| m == "unregister_plugin"));
}

#[test]
fn scaffolds_wasm_plugin_crate_with_valid_nacho_plugin_boilerplate() {
    let host = FakeHost::default();
    run(api::mount(&host)).expect("mount");

    let res = call_tool(
        &host,
        "plugin_scaffold",
        json!({ "name": "Focus Timer", "template": "ui_widget", "slot": "header_extra" }),
    )
    .expect("scaffold");
    assert!(res.ok);
    let res_json: Value = serde_json::from_str(&res.output).expect("scaffold json");
    assert_eq!(res_json["plugin_id"], "custom.focus-timer");
    let files = host.files.lock().expect("lock");
    let cargo = files
        .get(".nacho-plugins/focus-timer/Cargo.toml")
        .expect("Cargo.toml");
    assert!(cargo.contains("crate-type = [\"cdylib\"]"));
    let lib = files
        .get(".nacho-plugins/focus-timer/src/lib.rs")
        .expect("lib.rs");
    assert!(lib.contains("impl NachoPlugin for WidgetPlugin"));
    assert!(lib.contains("export_plugin!(WidgetPlugin)"));
    assert!(lib.contains("header_extra"));
}
