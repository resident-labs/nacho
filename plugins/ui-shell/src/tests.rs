use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Mutex;

use nacho_contracts::services;
use nacho_contracts::storage::{KvDeleteReq, KvGetReq, KvListReq, KvPutReq};
use nacho_contracts::topics;
use nacho_contracts::ui::{UiActionRes, UiNode, UiSurface, UiTone};
use serde_json::{Value, json};

use crate::api;
use crate::extensions::{ListExtensionsRes, RenderSlotRes};
use crate::host::{Host, HostError, HostFuture};
use crate::manifest::SERVICE;

#[derive(Default)]
struct FakeHost {
    store: Mutex<BTreeMap<(String, String), Value>>,
    renders: Mutex<BTreeMap<String, Value>>,
    active: Mutex<Option<BTreeMap<String, Value>>>,
    calls: Mutex<Vec<String>>,
    emitted: Mutex<Vec<String>>,
}

impl FakeHost {
    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match (service, method) {
            (services::STORAGE, "kv_get") => self.kv_get(input),
            (services::STORAGE, "kv_put") => self.kv_put(input),
            (services::STORAGE, "kv_delete") => self.kv_delete(input),
            (services::STORAGE, "kv_list") => self.kv_list(input),
            (services::KERNEL_CONTROL, "status") => self.kernel_status(),
            (services::UI, "register_provider") => Ok(Value::Null),
            (services::UI, "register_keybindings") => Ok(Value::Null),
            (services::UI, "set_layout_patch") => Ok(Value::Null),
            (svc, "render_ui") => self
                .renders
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .get(svc)
                .cloned()
                .ok_or_else(|| HostError::new("render_failed", format!("no mock for {svc}"))),
            _ => Err(HostError::new("unknown", "unknown call")),
        }
    }

    fn kv_get(&self, input: Value) -> Result<Value, HostError> {
        let request: KvGetReq = decode(input)?;
        let store = self.store.lock().unwrap_or_else(|error| error.into_inner());
        let value = store.get(&(request.namespace, request.key)).cloned();
        Ok(json!({ "value": value }))
    }

    fn kv_put(&self, input: Value) -> Result<Value, HostError> {
        let request: KvPutReq = decode(input)?;
        self.store
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert((request.namespace, request.key), request.value);
        Ok(Value::Null)
    }

    fn kv_delete(&self, input: Value) -> Result<Value, HostError> {
        let request: KvDeleteReq = decode(input)?;
        self.store
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&(request.namespace, request.key));
        Ok(Value::Null)
    }

    fn kv_list(&self, input: Value) -> Result<Value, HostError> {
        let request: KvListReq = decode(input)?;
        let store = self.store.lock().unwrap_or_else(|error| error.into_inner());
        let entries: Vec<Value> = store
            .iter()
            .filter(|((ns, key), _)| ns == &request.namespace && key.starts_with(&request.prefix))
            .map(|((_, key), value)| json!({ "key": key, "value": value }))
            .collect();
        Ok(json!({ "entries": entries }))
    }

    fn kernel_status(&self) -> Result<Value, HostError> {
        let active = self.active.lock().unwrap_or_else(|error| error.into_inner());
        let Some(map) = active.as_ref() else {
            return Err(HostError::new("service_not_found", "no kernel_control"));
        };
        let plugins: Vec<Value> = map
            .iter()
            .map(|(id, state)| json!({ "id": id, "state": state }))
            .collect();
        Ok(json!({ "plugins": plugins }))
    }

    fn set_active(&self, entries: BTreeMap<String, Value>) {
        *self.active.lock().unwrap_or_else(|error| error.into_inner()) = Some(entries);
    }

    fn mock_render(&self, service: &str, surface: &UiSurface) {
        let val = serde_json::to_value(surface).unwrap_or(Value::Null);
        self.renders
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(service.to_owned(), val);
    }

    fn studio(&self) -> Value {
        self.store
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&("ui_state".to_owned(), "studio".to_owned()))
            .cloned()
            .unwrap_or(Value::Null)
    }

    fn set_direct_view(&self, view: &str) {
        self.store
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(
                ("ui_state".to_owned(), "studio".to_owned()),
                json!({ "active_view": view }),
            );
    }

    fn previous_view(&self) -> Value {
        self.store
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&("ui_state".to_owned(), "previous_view".to_owned()))
            .cloned()
            .unwrap_or(Value::Null)
    }

    fn calls(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn emitted(&self) -> Vec<String> {
        self.emitted
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
}

impl Host for FakeHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        self.calls
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(format!("{service}.{method}"));
        let result = self.handle(service, method, input);
        Box::pin(async move { result })
    }

    fn emit<'a>(&'a self, topic: &'a str, _data: Value) -> HostFuture<'a, Result<(), HostError>> {
        self.emitted
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(topic.to_owned());
        Box::pin(async { Ok(()) })
    }
}

fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    loop {
        if let std::task::Poll::Ready(value) = future.as_mut().poll(&mut context) {
            return value;
        }
    }
}

fn decode<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, HostError> {
    serde_json::from_value(value).map_err(|error| HostError::new("decode", error.to_string()))
}

#[allow(clippy::unwrap_used)]
fn call_shell(host: &FakeHost, method: &str, input: Value) -> Value {
    block_on(api::dispatch(host, SERVICE, method, input)).unwrap()
}

#[allow(clippy::unwrap_used)]
fn action(host: &FakeHost, action_id: &str, payload: Value) -> UiActionRes {
    let request = json!({
        "surface_id": "window",
        "plugin_id": "nacho.ui.shell",
        "service": SERVICE,
        "action_id": action_id,
        "payload": payload,
    });
    let value = call_shell(host, "ui_action", request);
    serde_json::from_value(value).unwrap()
}

fn text_node(value: &str) -> UiNode {
    UiNode::Text {
        value: value.to_owned(),
        tone: UiTone::Default,
        bold: false,
    }
}

#[test]
fn mount_registers_window_root_provider() {
    let host = FakeHost::default();
    block_on(api::mount(&host)).expect("mount");
    let calls = host.calls();
    assert!(calls.iter().any(|call| call == "service.ui.register_provider"));
    assert!(calls.iter().any(|call| call == "service.ui.set_layout_patch"));
}

#[test]
fn render_composes_registered_slots_and_toggles_panel() {
    let host = FakeHost::default();
    call_shell(
        &host,
        "register_slot_provider",
        json!({
            "id": "left",
            "plugin_id": "sidebar",
            "service": "service.sidebar",
            "slot": "left_rail",
            "priority": 10
        }),
    );
    host.mock_render(
        "service.sidebar",
        &UiSurface {
            id: "left".to_owned(),
            plugin_id: "sidebar".to_owned(),
            service: "service.sidebar".to_owned(),
            priority: 10,
            root: text_node("sidebar-body"),
        },
    );
    call_shell(
        &host,
        "register_slot_surface",
        json!({
            "id": "bar",
            "plugin_id": "status",
            "service": "service.status",
            "slot": "status_bar",
            "priority": 10,
            "root": { "type": "text", "value": "status-ready" }
        }),
    );
    let rendered = call_shell(&host, "render_ui", Value::Null).to_string();
    assert!(rendered.contains("sidebar-body"));
    assert!(rendered.contains("status-ready"));
    let closed = action(&host, "toggle_panel", Value::Null);
    assert!(closed.ok);
    assert_eq!(host.studio()["drawer"], "closed");
    let reopened = action(&host, "toggle_panel", Value::Null);
    assert!(reopened.ok);
    assert_eq!(host.studio()["drawer"], "changes");
}

#[test]
fn custom_view_renders_and_slot_rendering_returns_nodes() {
    let host = FakeHost::default();
    host.set_active(BTreeMap::from([("ext-a".to_owned(), json!("Active"))]));
    call_shell(
        &host,
        "register_view",
        json!({
            "id": "rooms",
            "plugin_id": "ext-a",
            "title": "Rooms",
            "icon": "message-square",
            "slot": "view:rooms",
            "order": 50
        }),
    );
    call_shell(
        &host,
        "register_slot_surface",
        json!({
            "id": "rooms-surface",
            "plugin_id": "ext-a",
            "slot": "view:rooms",
            "priority": 10,
            "root": { "type": "text", "value": "Rooms View Active" }
        }),
    );
    let sw = action(&host, "set_view", json!({ "view": "rooms" }));
    assert!(sw.ok);
    let rendered = call_shell(&host, "render_ui", Value::Null).to_string();
    assert!(rendered.contains("Rooms View Active"));

    let slot_res: RenderSlotRes = serde_json::from_value(call_shell(
        &host,
        "render_slot",
        json!({ "slot": "view:rooms" }),
    ))
    .expect("slot");
    assert_eq!(slot_res.nodes.len(), 1);
}

#[test]
fn list_extensions_filters_inactive_plugins() {
    let host = FakeHost::default();
    host.set_active(BTreeMap::from([
        ("ext-a".to_owned(), json!("Active")),
        ("ext-off".to_owned(), json!("Disabled")),
    ]));
    call_shell(
        &host,
        "register_settings_section",
        json!({
            "id": "pool",
            "plugin_id": "ext-a",
            "label": "Model Pool",
            "icon": "layers",
            "slot": "settings:pool",
            "order": 60
        }),
    );
    call_shell(
        &host,
        "register_drawer_tab",
        json!({
            "id": "logs",
            "plugin_id": "ext-off",
            "label": "Logs",
            "icon": "terminal",
            "slot": "drawer:logs",
            "order": 40
        }),
    );
    let ext: ListExtensionsRes =
        serde_json::from_value(call_shell(&host, "list_extensions", Value::Null)).expect("ext");
    assert_eq!(ext.settings_sections.len(), 1);
    assert!(ext.drawer_tabs.is_empty());
}

#[test]
fn toggle_sidebar_and_drawer_and_reject_unknown_view() {
    let host = FakeHost::default();
    let response = action(&host, "toggle_sidebar", Value::Null);
    assert!(response.ok);
    assert_eq!(host.studio()["sidebar_open"], json!(false));
    assert_eq!(host.emitted(), vec![topics::UI_UPDATED.to_owned()]);

    action(&host, "set_view", json!({ "view": "plugins" }));
    action(&host, "toggle_drawer", json!({ "drawer": "files" }));
    assert_eq!(host.studio()["drawer"], "files");
    assert_eq!(host.studio()["active_view"], "chat");
    action(&host, "toggle_drawer", json!({ "drawer": "files" }));
    assert_eq!(host.studio()["drawer"], "closed");

    action(&host, "close_drawer", Value::Null);
    action(&host, "dismiss_banner", Value::Null);
    assert!(host.studio()["status_banner"].is_null());

    let bad = action(&host, "set_view", json!({ "view": "nope" }));
    assert!(!bad.ok);
}

#[test]
fn render_returns_pure_root_ui_surface() {
    let host = FakeHost::default();
    let value = call_shell(&host, "render_ui", Value::Null);
    let surface: UiSurface = serde_json::from_value(value).expect("surface");
    assert_eq!(surface.priority, 100);
}

#[test]
fn select_session_shows_it_in_chat_and_refuses_a_missing_id() {
    let host = FakeHost::default();
    action(&host, "set_view", json!({ "view": "plugins" }));
    let response = action(&host, "select_session", json!({ "session_id": "sess-9" }));
    assert!(response.ok);
    assert_eq!(host.studio()["selected_session_id"], "sess-9");
    assert_eq!(host.studio()["active_view"], "chat");
    assert_eq!(host.emitted().last(), Some(&topics::UI_UPDATED.to_owned()));

    let missing = action(&host, "select_session", Value::Null);
    assert!(!missing.ok);
    assert_eq!(host.studio()["selected_session_id"], "sess-9");
}

#[test]
fn overlay_slot_omits_spacer_nodes() {
    let host = FakeHost::default();
    call_shell(
        &host,
        "register_slot_provider",
        json!({
            "id": "mv-overlay",
            "plugin_id": "media-viewer",
            "service": "service.media_viewer",
            "slot": "overlay",
            "priority": 100
        }),
    );
    host.mock_render(
        "service.media_viewer",
        &UiSurface {
            id: "mv-overlay".to_owned(),
            plugin_id: "media-viewer".to_owned(),
            service: "service.media_viewer".to_owned(),
            priority: 100,
            root: UiNode::Spacer,
        },
    );
    let surface: UiSurface =
        serde_json::from_value(call_shell(&host, "render_ui", Value::Null)).expect("surface");
    let UiNode::Box { children, .. } = surface.root else {
        panic!("expected root box");
    };
    assert_eq!(children.len(), 1);
    assert!(!children.iter().any(|n| matches!(n, UiNode::Spacer)));

    host.mock_render(
        "service.media_viewer",
        &UiSurface {
            id: "mv-overlay".to_owned(),
            plugin_id: "media-viewer".to_owned(),
            service: "service.media_viewer".to_owned(),
            priority: 100,
            root: UiNode::Overlay {
                id: "mv".to_owned(),
                dim_backdrop: true,
                dismiss: None,
                children: Vec::new(),
            },
        },
    );
    let surface: UiSurface =
        serde_json::from_value(call_shell(&host, "render_ui", Value::Null)).expect("surface");
    let UiNode::Box { children, .. } = surface.root else {
        panic!("expected root box");
    };
    assert_eq!(children.len(), 2);
    assert!(matches!(children[1], UiNode::Overlay { .. }));
}

mod back;
