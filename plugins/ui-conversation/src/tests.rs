use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Mutex;

use nacho_contracts::agent::{LoopPhase, RunTurnReq, TurnRes};
use nacho_contracts::runtime::{
    GetThreadRuntimeReq, ListRuntimesRes, RuntimeReadiness, RuntimeTarget, SetDefaultRuntimeReq,
    SetThreadRuntimeReq, ThreadRuntimeRes,
};
use nacho_contracts::services;
use nacho_contracts::session::{
    CreateSessionReq, ForkSessionReq, SessionEvent, SessionKind, SessionMeta,
};
use nacho_contracts::storage::{KvGetReq, KvPutReq};
use nacho_contracts::ui::{UiActionRes, UiSurface};
use serde_json::{Value, json};

use crate::api;
use crate::host::{Host, HostError, HostFuture};
use crate::manifest::SERVICE;

mod bundles;
mod empty_response;
mod remote;

#[derive(Default)]
struct FakeHost {
    store: Mutex<BTreeMap<(String, String), Value>>,
    sessions: Mutex<Vec<SessionMeta>>,
    events: Mutex<BTreeMap<String, Vec<SessionEvent>>>,
    providers: Mutex<Value>,
    projects: Mutex<Value>,
    kernel: Mutex<Value>,
    plugin_repos: Mutex<Value>,
    devtools: Mutex<Option<Value>>,
    runtimes: Mutex<ListRuntimesRes>,
    assignments: Mutex<BTreeMap<String, String>>,
    runtime_turns: Mutex<Vec<RunTurnReq>>,
    bindings: Mutex<Vec<Value>>,
    runtime_sets: Mutex<Vec<SetThreadRuntimeReq>>,
    calls: Mutex<Vec<String>>,
    running: Mutex<bool>,
    steers: Mutex<Vec<Value>>,
    runtime_steers: Mutex<Vec<Value>>,
    remote_running: Mutex<Vec<String>>,
    command_reply: Mutex<Option<Result<Value, HostError>>>,
    command_requests: Mutex<Vec<Value>>,
    command_list: Mutex<Value>,
    selected_models: Mutex<Vec<Value>>,
}

impl FakeHost {
    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match (service, method) {
            (services::STORAGE, "kv_get") => self.kv_get(input),
            (services::STORAGE, "kv_put") => self.kv_put(input),
            (services::SESSION, "list_sessions") => Ok(json!({ "sessions": self.sessions() })),
            (services::SESSION, "create_session") => self.create_session(input),
            (services::SESSION, "fork_session") => self.fork_session(input),
            (services::SESSION, "get_events") => self.get_events(input),
            (services::WORKSPACE, "snapshot") => Ok(json!({ "files": {} })),
            (services::KERNEL_CONTROL, "status") => Ok(self.kernel()),
            (services::KERNEL_CONTROL, "enable_plugin") => Ok(json!({ "enabled": true })),
            (services::KERNEL_CONTROL, "disable_plugin") => Ok(json!({ "disabled": true })),
            (services::KERNEL_CONTROL, "unload_plugin") => Ok(json!({ "unloaded": true })),
            (services::KERNEL_CONTROL, "load_plugin_file") => {
                Ok(json!({ "plugin_id": "custom.tool", "reloaded": false }))
            }
            (services::PROVIDERS, "get_state") => Ok(self.providers()),
            (services::PROVIDERS, "resolve_model") => Ok(self.resolve_model()),
            (services::PROVIDERS, "select_model") => self.select_model(input),
            (services::PROVIDERS, "test_provider") => Ok(json!({"ok": true, "message": "reachable"})),
            (services::PROVIDERS, _) => Ok(Value::Null),
            (services::PROJECTS, "list") => Ok(self.projects()),
            (services::PROJECTS, "git_status") => Ok(json!({
                "is_repo": true,
                "branch": "main",
                "files": [],
                "total_additions": 7,
                "total_deletions": 2
            })),
            (services::PROJECTS, "bind_session") => self.bind(input),
            (services::PROJECTS, _) => Ok(Value::Null),
            (services::RUNTIMES, "list") => Ok(json!(self.runtimes())),
            (services::RUNTIMES, "get_thread_runtime") => self.get_thread_runtime(input),
            (services::RUNTIMES, "set_thread_runtime") => self.set_thread_runtime(input),
            (services::RUNTIMES, "set_default") => self.set_default(input),
            (services::RUNTIMES, "run_turn") => self.run_turn(input),
            (services::RUNTIMES, "steer") if self.remote_mounted() => self.steer_runtime(input),
            (services::RUNTIMES, "cancel_turn") => Ok(Value::Null),
            (services::RUNTIMES, "turn_status") if self.remote_mounted() => {
                self.remote_turn_status(input)
            }
            (services::COMMANDS, "run") => self.run_command(input),
            (services::COMMANDS, "list") => Ok(self.command_list()),
            (services::LOOP, m) => self.handle_loop(m, input),
            ("service.ui.shell", m) => self.handle_shell(m, input),
            (services::PLUGIN_REPOS, "get_state") => {
                Ok(self.plugin_repos.lock().unwrap_or_else(|e| e.into_inner()).clone())
            }
            (services::PLUGIN_REPOS, _) => Ok(Value::Null),
            (services::DEVTOOLS, "get_permissions") => self
                .devtools
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .ok_or_else(|| HostError::new("service_not_found", "devtools missing")),
            (services::BROWSER_AUTH, "open_url") => Ok(json!({ "opened": true })),
            _ => Err(HostError::new("unknown", format!("unknown call {service}.{method}"))),
        }
    }

    fn steer_runtime(&self, input: Value) -> Result<Value, HostError> {
        let mut steers = self
            .runtime_steers
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        steers.push(input);
        Ok(json!({ "queued": steers.len() }))
    }

    fn select_model(&self, input: Value) -> Result<Value, HostError> {
        self.selected_models
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(input);
        Ok(Value::Null)
    }

    fn remote_turn_status(&self, input: Value) -> Result<Value, HostError> {
        let running = self
            .remote_running
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .contains(&input["session_id"].as_str().unwrap_or_default().to_owned());
        Ok(json!({ "session_id": input["session_id"], "running": running, "step": 0 }))
    }

    fn handle_loop(&self, method: &str, input: Value) -> Result<Value, HostError> {
        match method {
            "turn_status" => {
                let running = *self.running.lock().unwrap_or_else(|e| e.into_inner());
                Ok(json!({ "session_id": "", "running": running, "step": 1, "detail": null }))
            }
            "steer" => {
                let mut steers = self.steers.lock().unwrap_or_else(|e| e.into_inner());
                steers.push(input);
                Ok(json!({ "queued": steers.len() }))
            }
            _ => Err(HostError::new("unknown", format!("loop.{method}"))),
        }
    }

    fn command_list(&self) -> Value {
        self.command_list
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn run_command(&self, input: Value) -> Result<Value, HostError> {
        self.command_requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(input);
        self.command_reply
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .unwrap_or_else(|| {
                Err(HostError::new(
                    "service_not_found",
                    "service.commands not found",
                ))
            })
    }

    fn handle_shell(&self, method: &str, input: Value) -> Result<Value, HostError> {
        match method {
            "register_slot_provider" => Ok(Value::Null),
            "render_slot" => {
                if input.get("slot").and_then(Value::as_str) == Some("right_drawer") {
                    Ok(json!({ "nodes": [{ "type": "text", "value": "mock-right-drawer" }] }))
                } else {
                    Ok(json!({ "nodes": [] }))
                }
            }
            "list_extensions" => Ok(json!({ "settings_sections": [] })),
            _ => Err(HostError::new("unknown", format!("shell.{method}"))),
        }
    }

    fn remote_mounted(&self) -> bool {
        !self
            .remote_running
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .is_empty()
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

    fn sessions(&self) -> Vec<SessionMeta> {
        self.sessions
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn create_session(&self, input: Value) -> Result<Value, HostError> {
        let request: CreateSessionReq = decode(input)?;
        let meta = SessionMeta {
            id: request.id,
            title: request.title,
            parent_session_id: None,
            forked_from_seq: None,
            kind: SessionKind::Thread,
        };
        self.sessions
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(meta.clone());
        Ok(json!(meta))
    }

    fn fork_session(&self, input: Value) -> Result<Value, HostError> {
        let request: ForkSessionReq = decode(input)?;
        let meta = SessionMeta {
            id: request.new_session_id,
            title: request.title,
            parent_session_id: Some(request.source_session_id),
            forked_from_seq: Some(1),
            kind: SessionKind::Fork,
        };
        Ok(json!(meta))
    }

    fn get_events(&self, input: Value) -> Result<Value, HostError> {
        let request: nacho_contracts::session::GetEventsReq = decode(input)?;
        let events = self
            .events
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&request.session_id)
            .cloned()
            .unwrap_or_default();
        Ok(json!({ "events": events }))
    }

    fn providers(&self) -> Value {
        self.providers
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn resolve_model(&self) -> Value {
        let state = self.providers();
        json!({
            "config": {
                "provider": state["active_provider_id"],
                "model": state["active_model"],
                "base_url": null,
                "api_key": null,
                "max_tokens": null
            },
            "provider_label": "Anthropic",
            "supports_vision": state["active_supports_vision"].as_bool().unwrap_or(false),
            "ready": state["ready"]
        })
    }

    fn projects(&self) -> Value {
        self.projects
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn kernel(&self) -> Value {
        self.kernel
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn bind(&self, input: Value) -> Result<Value, HostError> {
        self.bindings
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(input);
        Ok(Value::Null)
    }

    fn runtimes(&self) -> ListRuntimesRes {
        self.runtimes
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn get_thread_runtime(&self, input: Value) -> Result<Value, HostError> {
        let request: GetThreadRuntimeReq = decode(input)?;
        let assignments = self
            .assignments
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        let assigned_runtime_id = assignments.get(&request.session_id).cloned();
        let runtime_id = assigned_runtime_id
            .clone()
            .unwrap_or_else(|| "local".to_owned());
        Ok(json!(ThreadRuntimeRes {
            session_id: request.session_id,
            runtime_id,
            assigned_runtime_id,
        }))
    }

    fn set_thread_runtime(&self, input: Value) -> Result<Value, HostError> {
        let request: SetThreadRuntimeReq = decode(input)?;
        self.runtime_sets
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(request);
        Ok(Value::Null)
    }

    fn set_default(&self, input: Value) -> Result<Value, HostError> {
        let request: SetDefaultRuntimeReq = decode(input)?;
        self.runtimes
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .default_runtime_id = request.runtime_id;
        Ok(Value::Null)
    }

    fn run_turn(&self, input: Value) -> Result<Value, HostError> {
        let request: RunTurnReq = decode(input)?;
        let turn = TurnRes {
            session_id: request.session_id.clone(),
            turn_id: 1,
            step: 1,
            phase: LoopPhase::Completed {
                answer: "done".to_owned(),
            },
            steps_executed: 1,
        };
        self.runtime_turns
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(request);
        Ok(json!(turn))
    }

    fn seed_studio(&self, value: Value) {
        self.store
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(("ui_state".to_owned(), "studio".to_owned()), value);
    }

    fn studio(&self) -> Value {
        self.store
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&("ui_state".to_owned(), "studio".to_owned()))
            .cloned()
            .unwrap_or(Value::Null)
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

    fn emit<'a>(&'a self, _topic: &'a str, _data: Value) -> HostFuture<'a, Result<(), HostError>> {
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
fn render(host: &FakeHost) -> String {
    block_on(api::dispatch(host, SERVICE, "render_ui", Value::Null))
        .unwrap()
        .to_string()
}

#[allow(clippy::unwrap_used)]
fn action(host: &FakeHost, action_id: &str, payload: Value) -> UiActionRes {
    let request = json!({
        "surface_id": "center-stage",
        "plugin_id": "nacho.ui.conversation",
        "service": SERVICE,
        "action_id": action_id,
        "payload": payload,
    });
    let value = block_on(api::dispatch(host, SERVICE, "ui_action", request)).unwrap();
    serde_json::from_value(value).unwrap()
}

fn provider_state(ready: bool) -> Value {
    json!({
        "providers": [
            {
                "id": "anthropic",
                "plugin_id": "nacho.provider.anthropic",
                "service": "service.provider.anthropic",
                "label": "Anthropic",
                "icon": "<svg viewBox=\"0 0 24 24\"></svg>",
                "protocol": "anthropic",
                "default_base_url": "api.anthropic.com/v1",
                "requires_key": true,
                "env_var": "ANTHROPIC_API_KEY",
                "models": ["claude-sonnet-4-5", "claude-opus-4-1"],
                "key_source": if ready { "stored" } else { "missing" },
                "masked_key": "sk-••••abcd"
            },
            {
                "id": "ollama",
                "label": "Ollama (Local)",
                "protocol": "openai-compatible",
                "default_base_url": "127.0.0.1:11434/v1",
                "requires_key": false,
                "env_var": null,
                "models": ["qwen2.5-coder:14b"],
                "key_source": "not_required"
            }
        ],
        "active_provider_id": "anthropic",
        "active_model": "claude-sonnet-4-5",
        "ready": ready
    })
}

fn target(
    id: &str,
    label: &str,
    icon: &str,
    readiness: RuntimeReadiness,
    connect: Option<&str>,
) -> RuntimeTarget {
    RuntimeTarget {
        id: id.to_owned(),
        plugin_id: format!("nacho.runtime.{id}"),
        service: format!("service.runtime.{id}"),
        label: label.to_owned(),
        icon: icon.to_owned(),
        description: "runtime target".to_owned(),
        priority: 0,
        readiness,
        status_detail: None,
        connect_action: connect.map(str::to_owned),
        connect_label: connect.map(|_| "Sign in".to_owned()),
        disconnect_action: connect.map(|_| "sign_out".to_owned()),
        deploy_plan: None,
        auth_prompt: None,
        inventory: None,
    }
}

fn runtimes(ready: bool) -> ListRuntimesRes {
    ListRuntimesRes {
        runtimes: vec![
            target("local", "This machine", "laptop", RuntimeReadiness::Ready, None),
            target(
                "cloudflare",
                "Cloudflare",
                "cloud",
                if ready {
                    RuntimeReadiness::Ready
                } else {
                    RuntimeReadiness::NeedsAuth
                },
                Some("sign_in"),
            ),
        ],
        default_runtime_id: "local".to_owned(),
    }
}

fn projects() -> Value {
    json!({
        "projects": [{
            "id": "nacho",
            "name": "nacho",
            "root_path": "/workspace/nacho",
            "git_branch": "feature/app-store",
            "changed_count": 2
        }],
        "active_project_id": "nacho"
    })
}

fn kernel() -> Value {
    json!({
        "plugins": [
            {"id": "nacho.github", "version": "0.1.0", "provides": ["service.github"], "requires": ["service.http"], "state": "Active"},
            {"id": "nacho.provider.anthropic", "version": "0.1.0", "provides": ["service.provider.anthropic"], "requires": ["service.providers"], "state": "Active"},
            {"id": "nacho.runtime.local", "version": "0.1.0", "provides": ["service.runtime.local"], "requires": ["service.runtimes"], "state": "Active"},
            {"id": "nacho.ui.sidebar", "version": "0.1.0", "provides": ["service.ui.sidebar"], "requires": ["service.ui"], "state": "Disabled"},
            {"id": "nacho.ui.shell", "version": "0.1.0", "provides": ["service.ui.shell"], "requires": ["service.ui"], "state": "Active"},
            {"id": "nacho.host.kernel-control", "version": "0.1.0", "provides": ["service.kernel_control"], "requires": [], "state": "Active"}
        ],
        "active_services": [],
        "active_subscriptions": 0,
        "active_interceptors": 0,
        "active_scopes": 0,
        "active_handles": 0
    })
}

mod attachments;
mod commands;
mod suggest;

#[test]
fn plugins_page_exposes_all_plugins_uniformly_with_controls() {
    let host = FakeHost {
        kernel: Mutex::new(kernel()),
        providers: Mutex::new(provider_state(true)),
        runtimes: Mutex::new(runtimes(true)),
        projects: Mutex::new(projects()),
        ..FakeHost::default()
    };
    host.seed_studio(json!({ "active_view": "plugins" }));
    let tree = render(&host);
    for needle in [
        "Plugins",
        "5 / 6 active",
        "nacho.github",
        "nacho.provider.anthropic",
        "nacho.runtime.local",
        "nacho.ui.shell",
        "nacho.ui.sidebar",
        "nacho.host.kernel-control",
        "plugin-toggle-nacho.ui.shell",
        "plugin-toggle-nacho.provider.anthropic",
        "plugin-toggle-nacho.runtime.local",
        "plugin-toggle-nacho.host.kernel-control",
        "plugin-unload-nacho.ui.shell",
        "plugin-unload-nacho.provider.anthropic",
        "Provides: service.provider.anthropic",
        "toggle_plugin",
        "unload_plugin",
        "load_plugin_file",
        "<svg viewBox=\\\"0 0 24 24\\\"></svg>",
    ] {
        assert!(tree.contains(needle), "missing {needle}");
    }
    assert!(!tree.contains("Protected core runtime"));
    assert!(!tree.contains("Providers & Runtimes"));
    assert!(!tree.contains("Marketplace"));
    assert!(!tree.contains("provider-anthropic"));
}

#[test]
fn plugin_actions_toggle_unload_and_load_file() {
    let host = FakeHost {
        kernel: Mutex::new(kernel()),
        providers: Mutex::new(provider_state(true)),
        runtimes: Mutex::new(runtimes(true)),
        projects: Mutex::new(projects()),
        ..FakeHost::default()
    };
    host.seed_studio(json!({ "active_view": "plugins" }));
    assert!(action(&host, "toggle_plugin", json!({ "plugin_id": "nacho.ui.shell", "checked": false })).ok);
    assert!(action(&host, "toggle_plugin", json!({ "plugin_id": "nacho.ui.sidebar", "checked": true })).ok);
    assert!(action(&host, "unload_plugin", json!({ "plugin_id": "nacho.host.kernel-control" })).ok);
    assert!(action(&host, "load_plugin_file", json!({ "fields": { "plugin_wasm_path": "/tmp/custom.wasm" } })).ok);
    let calls = host.calls.lock().unwrap_or_else(|e| e.into_inner()).clone();
    for expected in [
        "service.kernel_control.disable_plugin",
        "service.kernel_control.enable_plugin",
        "service.kernel_control.unload_plugin",
        "service.kernel_control.load_plugin_file",
    ] {
        assert!(calls.iter().any(|c| c == expected), "missing {expected}");
    }
}

#[test]
fn plugin_filters_narrow_visible_rows() {
    let host = FakeHost {
        kernel: Mutex::new(kernel()),
        providers: Mutex::new(provider_state(true)),
        runtimes: Mutex::new(runtimes(true)),
        projects: Mutex::new(projects()),
        ..FakeHost::default()
    };
    host.seed_studio(json!({ "active_view": "plugins" }));
    assert!(action(&host, "set_plugin_filter", json!({ "filter": "inactive" })).ok);
    let inactive_tree = render(&host);
    assert!(inactive_tree.contains("nacho.ui.sidebar"));
    assert!(!inactive_tree.contains("plugin-toggle-nacho.github"));

    assert!(action(&host, "set_plugin_filter", json!({ "filter": "all" })).ok);
    assert!(action(&host, "set_plugin_search", json!({ "query": "anthropic" })).ok);
    let searched = render(&host);
    assert!(searched.contains("nacho.provider.anthropic"));
    assert!(!searched.contains("plugin-toggle-nacho.github"));
}

#[test]
fn settings_page_renders_models_tab() {
    let host = FakeHost {
        providers: Mutex::new(provider_state(true)),
        runtimes: Mutex::new(runtimes(false)),
        projects: Mutex::new(projects()),
        ..FakeHost::default()
    };
    host.seed_studio(json!({
        "active_view": "settings",
        "selected_provider_id": "anthropic"
    }));
    let models_tree = render(&host);
    for needle in [
        "Settings",
        "settings-tab-models",
        "settings-tab-runtimes",
        "settings-tab-workspaces",
        "Default model",
        "settings-default-model-dd",
        "CONNECTED · 2",
        "Anthropic",
        "claude-sonnet-4-5",
        "settings-model-dd",
        "provider_api_key_anthropic",
        "\"masked\":true",
        "Test connection",
        "Disconnect",
        "\"icon\":\"trash\"",
        "fade_in",
    ] {
        assert!(models_tree.contains(needle), "missing {needle}");
    }
    assert!(!models_tree.contains("trash-2"));
}

#[test]
fn disconnected_provider_hides_models_until_connected_and_banner_is_semantic() {
    let host = FakeHost {
        providers: Mutex::new(provider_state(false)),
        runtimes: Mutex::new(runtimes(false)),
        projects: Mutex::new(projects()),
        ..FakeHost::default()
    };
    host.seed_studio(json!({
        "active_view": "settings",
        "selected_provider_id": "anthropic",
        "status_banner": "Connected — claude-sonnet-4-5"
    }));
    let tree = render(&host);
    assert!(tree.contains("AVAILABLE"));
    assert!(tree.contains("Paste API key..."));
    assert!(tree.contains("Connect"));
    assert!(!tree.contains("settings-model-dd"));
    assert!(tree.contains("circle-check"));
    assert!(tree.contains("success_soft"));
}

#[test]
fn toggle_pin_model_persists_pin_state_in_dropdowns() {
    let host = FakeHost {
        providers: Mutex::new(provider_state(true)),
        runtimes: Mutex::new(runtimes(true)),
        projects: Mutex::new(projects()),
        ..FakeHost::default()
    };
    let before = render(&host);
    assert!(before.contains("\"action_id\":\"toggle_pin_model\""));
    assert!(before.contains("\"pinned\":false"));
    assert!(!before.contains("\"pinned\":true"));
    let res = action(
        &host,
        "toggle_pin_model",
        json!({ "provider_id": "anthropic", "model": "claude-sonnet-4-5" }),
    );
    assert!(res.ok);
    let after = render(&host);
    assert!(after.contains("\"pinned\":true"));
    let res_unpin = action(
        &host,
        "toggle_pin_model",
        json!({ "provider_id": "anthropic", "model": "claude-sonnet-4-5" }),
    );
    assert!(res_unpin.ok);
    let after_unpin = render(&host);
    assert!(!after_unpin.contains("\"pinned\":true"));
}

#[test]
fn settings_page_switches_between_runtimes_and_workspaces_tabs() {
    let host = FakeHost {
        providers: Mutex::new(provider_state(true)),
        runtimes: Mutex::new(runtimes(false)),
        projects: Mutex::new(projects()),
        ..FakeHost::default()
    };
    host.seed_studio(json!({ "active_view": "settings" }));
    assert!(action(&host, "set_settings_tab", json!({ "tab": "runtimes" })).ok);
    let runtimes_tree = render(&host);
    assert!(runtimes_tree.contains("Execution Runtimes"));
    assert!(runtimes_tree.contains("runtime-connect-cloudflare"));

    assert!(action(&host, "set_settings_tab", json!({ "tab": "workspaces" })).ok);
    let workspaces_tree = render(&host);
    assert!(workspaces_tree.contains("Local Workspaces"));
    assert!(workspaces_tree.contains("workspace_path"));
}

#[test]
fn settings_runtimes_renders_auth_prompt_panel() {
    let mut list = runtimes(false);
    list.runtimes[1].readiness = RuntimeReadiness::SettingUp;
    list.runtimes[1].auth_prompt = Some(nacho_contracts::runtime::RuntimeAuthPrompt {
        title: "Sign in to Cloudflare".to_owned(),
        instructions: "Open the link below.".to_owned(),
        auth_url: ["https:", "/", "/dash.cloudflare.com/oauth2/auth?state=s1"].concat(),
        callback_placeholder: Some("Paste redirect URL".to_owned()),
        submit_action: "submit_auth_callback".to_owned(),
        submit_label: "Complete sign-in".to_owned(),
        cancel_action: Some("cancel_auth".to_owned()),
        error: None,
    });
    let host = FakeHost {
        providers: Mutex::new(provider_state(true)),
        runtimes: Mutex::new(list),
        projects: Mutex::new(projects()),
        ..FakeHost::default()
    };
    assert!(action(&host, "set_settings_tab", json!({ "tab": "runtimes" })).ok);
    let tree = render(&host);
    assert!(tree.contains("Sign in to Cloudflare"));
    assert!(tree.contains("Open sign-in page"));
    assert!(tree.contains("runtime-auth-copy-cloudflare"));
    assert!(tree.contains("runtime-auth-callback-cloudflare"));
    assert!(tree.contains("runtime-auth-submit-cloudflare"));
    assert!(tree.contains("runtime-auth-cancel-cloudflare"));
}

#[test]
fn chat_composer_exposes_runtime_project_and_model_dropdowns() {
    let host = FakeHost {
        providers: Mutex::new(provider_state(true)),
        runtimes: Mutex::new(runtimes(true)),
        projects: Mutex::new(projects()),
        ..FakeHost::default()
    };
    let tree = render(&host);
    assert!(tree.contains("composer-runtime-dd"));
    assert!(tree.contains("composer-project-dd"));
    assert!(tree.contains("composer-model-dd"));
    assert!(tree.contains("claude-sonnet-4-5"));
    assert!(tree.contains("menu_animation"));
    assert!(tree.contains("slide_down"));
    assert!(tree.contains("Inspect changes"));
    assert!(tree.contains("feature/app-store"));
    assert!(tree.contains("fade_in"));
}

#[test]
fn chat_header_shows_real_git_totals_only_in_active_threads() {
    let host = FakeHost {
        providers: Mutex::new(provider_state(true)),
        runtimes: Mutex::new(runtimes(true)),
        projects: Mutex::new(projects()),
        ..FakeHost::default()
    };
    let empty_tree = render(&host);
    assert!(!empty_tree.contains("conv-drawer-changes"));
    assert!(!empty_tree.contains("mock-right-drawer"));

    host.seed_studio(json!({ "selected_session_id": "sess-1" }));
    host.events
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            "sess-1".to_owned(),
            vec![tool_event(1, "user_message", json!({ "content": "hi" }))],
        );
    let tree = render(&host);
    assert!(tree.contains("file-diff"));
    assert!(tree.contains("+7 -2"));
    assert!(tree.contains("mock-right-drawer"));
}

#[test]
fn prompt_without_provider_switches_to_settings_and_banners() {
    let host = FakeHost {
        providers: Mutex::new(provider_state(false)),
        runtimes: Mutex::new(runtimes(true)),
        projects: Mutex::new(projects()),
        ..FakeHost::default()
    };
    let response = action(&host, "send_prompt", json!({"fields": {"prompt": "build it"}}));
    assert!(!response.ok);
    let studio = host.studio();
    assert_eq!(studio["active_view"], "settings");
    assert!(studio["status_banner"].as_str().is_some());
    assert!(host.runtime_turns.lock().expect("turns").is_empty());
}

#[test]
fn prompt_with_ready_provider_binds_and_dispatches() {
    let host = FakeHost {
        providers: Mutex::new(provider_state(true)),
        runtimes: Mutex::new(runtimes(true)),
        projects: Mutex::new(projects()),
        ..FakeHost::default()
    };
    let response = action(&host, "send_prompt", json!({"fields": {"prompt": "review the code"}}));
    assert!(response.ok);
    let turns = host.runtime_turns.lock().expect("turns");
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].model_config.model, "claude-sonnet-4-5");
    assert_eq!(host.bindings.lock().expect("bindings").len(), 1);
    assert_eq!(host.runtime_sets.lock().expect("sets").len(), 1);
    assert_eq!(host.studio()["active_view"], "chat");
}

#[test]
fn render_returns_center_stage_surface() {
    let host = FakeHost {
        providers: Mutex::new(provider_state(true)),
        runtimes: Mutex::new(runtimes(true)),
        projects: Mutex::new(projects()),
        ..FakeHost::default()
    };
    let value = block_on(api::dispatch(&host, SERVICE, "render_ui", Value::Null)).expect("render");
    let surface: UiSurface = serde_json::from_value(value).expect("surface");
    assert_eq!(surface.id, "nacho.ui.conversation.center-stage");
    assert_eq!(surface.priority, 100);
}

fn tool_event(seq: u64, kind: &str, payload: Value) -> SessionEvent {
    SessionEvent {
        seq,
        session_id: "sess-tools".to_owned(),
        kind: kind.to_owned(),
        payload,
    }
}

#[test]
fn tool_rows_show_description_eye_and_write_diff() {
    let host = FakeHost {
        providers: Mutex::new(provider_state(true)),
        runtimes: Mutex::new(runtimes(true)),
        projects: Mutex::new(projects()),
        ..FakeHost::default()
    };
    host.seed_studio(json!({ "selected_session_id": "sess-tools" }));
    host.events
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            "sess-tools".to_owned(),
            vec![
                tool_event(1, "tool_call", json!({ "call_id": "c-bash", "name": "code_exec", "arguments": { "code": "fetch('https://example.com')", "description": "Fetch Cloudflare egress IP" } })),
                tool_event(2, "tool_result", json!({ "call_id": "c-bash", "result": { "ok": true, "summary": "Fetch Cloudflare egress IP", "output": "1.1.1.1" } })),
                tool_event(3, "tool_call", json!({ "call_id": "c-read", "name": "read_file", "arguments": { "path": "src/main.rs" } })),
                tool_event(4, "tool_result", json!({ "call_id": "c-read", "result": { "ok": true, "file_path": "src/main.rs", "output": "fn main() {}" } })),
                tool_event(5, "tool_call", json!({ "call_id": "c-write", "name": "write_file", "arguments": { "path": "scratch.txt", "content": "a\nb\nc\n" } })),
                tool_event(6, "tool_result", json!({ "call_id": "c-write", "result": { "ok": true, "file_path": "scratch.txt", "additions": 3, "deletions": 1 } })),
                tool_event(7, "user_message", json!({ "content": "hello user" })),
                tool_event(8, "assistant_message", json!({ "content": "hello assistant" })),
            ],
        );
    let tree = render(&host);
    assert!(tree.contains("Fetch Cloudflare egress IP"));
    assert!(tree.contains("1 write, 1 read"));
    assert!(tree.contains("main.rs, scratch.txt"));
    assert!(tree.contains("\"icon\":\"eye\""));
    assert!(tree.contains("\"title\":\"src/main.rs\""));
    assert!(tree.contains("\"icon\":\"file-pen-line\""));
    assert!(tree.contains("\"title\":\"scratch.txt\""));
    assert!(tree.contains("\"+3 -1\""));
    assert!(tree.contains("Copy message"));
    assert!(tree.contains("Copy message link"));
    assert!(tree.contains("Fork from this response"));
    assert!(!tree.contains("msg-fork-7"));
    assert!(tree.contains("msg-fork-8"));
}

fn mock_auth_repos_state() -> Value {
    json!({
        "auto_update": true,
        "contracts_version": "0.1.0",
        "updates_available": 0,
        "catalog": [],
        "sources": [
            {
                "id": "corp",
                "name": "Corp Plugins",
                "url": "https://plugins.corp.test",
                "enabled": true,
                "fingerprint": "AAAA BBBB",
                "plugin_count": 0,
                "auth": {
                    "allowed_hosts": ["plugins.corp.test"],
                    "methods": [
                        { "kind": "oauth_pkce", "label": "Sign in with Corp SSO", "icon": "shield", "scopes": ["plugins:read"] }
                    ]
                },
                "auth_state": { "state": "signed_out" }
            },
            {
                "id": "gh-pending",
                "name": "Private GH",
                "url": "https://gh.example.test",
                "enabled": true,
                "plugin_count": 2,
                "auth_state": {
                    "state": "pending_device",
                    "method_label": "Sign in with GitHub",
                    "user_code": "WXYZ-9999",
                    "verification_uri": "https://github.com/login/device"
                }
            },
            {
                "id": "gh-connected",
                "name": "Team Repo",
                "url": "https://team.example.test",
                "enabled": true,
                "plugin_count": 5,
                "auth_state": {
                    "state": "signed_in",
                    "method_label": "GitHub",
                    "identity": "@octocat"
                }
            }
        ]
    })
}

#[test]
fn repositories_tab_renders_dynamic_auth_states_and_actions() {
    let host = FakeHost {
        kernel: Mutex::new(kernel()),
        providers: Mutex::new(provider_state(true)),
        runtimes: Mutex::new(runtimes(true)),
        projects: Mutex::new(projects()),
        plugin_repos: Mutex::new(mock_auth_repos_state()),
        ..FakeHost::default()
    };
    host.seed_studio(json!({ "active_view": "plugins" }));
    assert!(action(&host, "set_plugin_tab", json!({ "tab": "repos" })).ok);
    let tree = render(&host);
    for needle in [
        "Sign in with Corp SSO",
        "Hosts: plugins.corp.test · Scopes: plugins:read",
        "WXYZ-9999",
        "Complete sign-in",
        "Open browser",
        "Signed in · @octocat",
        "Authenticated via GitHub",
        "Sign out",
    ] {
        assert!(tree.contains(needle), "missing {needle}");
    }
    let res = action(
        &host,
        "start_plugin_repo_auth",
        json!({ "repo_id": "corp", "method_index": 0 }),
    );
    assert!(res.ok);
    assert!(
        host.calls
            .lock()
            .expect("calls")
            .iter()
            .any(|c| c == "service.plugin_repos.start_auth")
    );
}

#[test]
fn model_dropdown_filters_reasoning_levels_and_hosts_workbench_below_header() {
    let mut state = provider_state(true);
    state["active_reasoning_effort"] = json!("high");
    state["active_reasoning_levels"] = json!(["low", "medium", "high"]);
    let host = FakeHost {
        providers: Mutex::new(state),
        runtimes: Mutex::new(runtimes(true)),
        projects: Mutex::new(projects()),
        ..FakeHost::default()
    };
    host.seed_studio(json!({ "selected_session_id": "sess-r" }));
    host.events
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            "sess-r".to_owned(),
            vec![tool_event(1, "user_message", json!({ "content": "hi" }))],
        );
    let tree = render(&host);
    for needle in [
        "claude-sonnet-4-5 · High",
        "\"title\":\"Reasoning\"",
        "\"subtitle\":\"claude-sonnet-4-5\"",
        "\"id\":\"reasoning-level-auto\"",
        "\"id\":\"reasoning-level-low\"",
        "\"id\":\"reasoning-level-medium\"",
        "\"id\":\"reasoning-level-high\"",
        "\"action_id\":\"set_reasoning\"",
        "mock-right-drawer",
        "\"id\":\"conv-drawer-changes\"",
        "\"action_id\":\"toggle_panel\"",
    ] {
        assert!(tree.contains(needle), "missing {needle}");
    }
    assert!(!tree.contains("conv-toggle-panel"));
    assert!(!tree.contains("conv-drawer-agents"));
    assert!(!tree.contains("conv-jump-settings"));
    assert!(!tree.contains("\"id\":\"reasoning-level-off\""));
    assert!(!tree.contains("\"id\":\"reasoning-level-extra\""));
    let res = action(&host, "set_reasoning", json!({ "reasoning_effort": "high" }));
    assert!(res.ok);
    assert!(
        host.calls
            .lock()
            .expect("calls")
            .iter()
            .any(|c| c == "service.providers.set_reasoning")
    );

    let plain_host = FakeHost {
        providers: Mutex::new(provider_state(true)),
        runtimes: Mutex::new(runtimes(true)),
        projects: Mutex::new(projects()),
        ..FakeHost::default()
    };
    let plain_tree = render(&plain_host);
    assert!(!plain_tree.contains("\"title\":\"Reasoning\""));
}

#[test]
fn sends_images_to_vision_models_and_rejects_text_only_models() {
    let image = json!({
        "id": "img_1",
        "name": "shot.png",
        "mime_type": "image/png",
        "size_bytes": 1200,
        "data_base64": "AAAA"
    });
    let mut text_state = provider_state(true);
    text_state["active_supports_vision"] = json!(false);
    let text_host = FakeHost {
        providers: Mutex::new(text_state),
        runtimes: Mutex::new(runtimes(true)),
        projects: Mutex::new(projects()),
        ..FakeHost::default()
    };
    let rejected = action(&text_host, "send_prompt", json!({ "text": "hi", "images": [image.clone()] }));
    assert!(!rejected.ok);
    assert!(rejected.message.unwrap_or_default().contains("does not support image attachments"));

    let mut vision_state = provider_state(true);
    vision_state["active_supports_vision"] = json!(true);
    let vision_host = FakeHost {
        providers: Mutex::new(vision_state),
        runtimes: Mutex::new(runtimes(true)),
        projects: Mutex::new(projects()),
        ..FakeHost::default()
    };
    let ok = action(
        &vision_host,
        "send_prompt",
        json!({ "text": "See [Image: shot.png; ref=img_1]", "images": [image.clone()] }),
    );
    assert!(ok.ok);
    let turns = vision_host.runtime_turns.lock().expect("turns");
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].images.len(), 1);
    assert_eq!(turns[0].images[0].id, "img_1");

    vision_host.events.lock().expect("events").insert(
        turns[0].session_id.clone(),
        vec![tool_event(
            1,
            "user_message",
            json!({ "content": "See [Image: shot.png; ref=img_1]", "images": [image] }),
        )],
    );
    let tree = render(&vision_host);
    assert!(tree.contains("\"type\":\"image_gallery\""));
    assert!(tree.contains("See [shot.png]"));
}

#[test]
fn deduplicates_resumed_tool_calls_by_call_id() {
    let host = FakeHost {
        providers: Mutex::new(provider_state(true)),
        runtimes: Mutex::new(runtimes(true)),
        projects: Mutex::new(projects()),
        ..FakeHost::default()
    };
    host.seed_studio(json!({ "selected_session_id": "sess-dedup" }));
    host.events
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            "sess-dedup".to_owned(),
            vec![
                tool_event(1, "user_message", json!({ "content": "build" })),
                tool_event(
                    2,
                    "tool_call",
                    json!({ "call_id": "call-1", "name": "run_command", "arguments": { "command": "cargo test", "description": "Run workspace tests" } }),
                ),
                tool_event(
                    3,
                    "tool_call",
                    json!({ "call_id": "call-1", "name": "run_command", "arguments": { "command": "cargo test", "description": "Run workspace tests" } }),
                ),
                tool_event(
                    4,
                    "tool_result",
                    json!({ "call_id": "call-1", "ok": true, "result": { "ok": true, "output": "ok" } }),
                ),
            ],
        );
    let tree = render(&host);
    assert_eq!(tree.matches("\"id\":\"tool-call-1\"").count(), 1);
    assert!(tree.contains("Run workspace tests"));
}

#[test]
fn settings_permissions_tab_renders_scopes_and_degrades_cleanly() {
    let host = FakeHost {
        providers: Mutex::new(provider_state(true)),
        runtimes: Mutex::new(runtimes(true)),
        projects: Mutex::new(projects()),
        devtools: Mutex::new(Some(json!({
            "scopes": [
                {
                    "id": "live_ui",
                    "label": "Live UI Editing",
                    "description": "Edit theme and widgets live.",
                    "enabled": true,
                    "tools": ["ui_set_theme"]
                }
            ]
        }))),
        ..FakeHost::default()
    };
    host.seed_studio(json!({ "active_view": "settings", "settings_tab": "permissions" }));
    let active_tree = render(&host);
    assert!(active_tree.contains("Agent Self-Editing Permissions"));
    assert!(active_tree.contains("Live UI Editing"));
    assert!(active_tree.contains("Reset live UI overrides"));

    *host.devtools.lock().unwrap_or_else(|e| e.into_inner()) = None;
    let degraded_tree = render(&host);
    assert!(degraded_tree.contains("No devtools permission provider is active."));
}

#[test]
fn running_turn_renders_stop_and_send_and_routes_prompt_to_steer() {
    let host = FakeHost {
        providers: Mutex::new(provider_state(true)),
        runtimes: Mutex::new(runtimes(true)),
        projects: Mutex::new(projects()),
        running: Mutex::new(true),
        ..FakeHost::default()
    };
    host.seed_studio(json!({ "selected_session_id": "sess-run" }));
    host.events
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            "sess-run".to_owned(),
            vec![tool_event(1, "user_message", json!({ "content": "start" }))],
        );

    let tree = render(&host);
    assert!(tree.contains("\"id\":\"conv-stop\""));
    assert!(tree.contains("\"id\":\"conv-send\""));
    assert!(tree.contains("Queue follow-up (Enter)"));

    let res = action(
        &host,
        "send_prompt",
        json!({ "fields": { "prompt": "also check tests" } }),
    );
    assert!(res.ok);
    assert!(host.runtime_turns.lock().expect("turns").is_empty());
    let steers = host.steers.lock().expect("steers");
    assert_eq!(steers.len(), 1);
    assert_eq!(steers[0]["session_id"], "sess-run");
    assert_eq!(steers[0]["content"], "also check tests");
}

#[test]
fn running_remote_turn_routes_steer_through_runtimes() {
    let host = FakeHost {
        providers: Mutex::new(provider_state(true)),
        runtimes: Mutex::new(runtimes(true)),
        projects: Mutex::new(projects()),
        ..FakeHost::default()
    };
    host.remote_running
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push("sess-remote".to_owned());
    host.seed_studio(json!({ "selected_session_id": "sess-remote" }));
    host.events
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            "sess-remote".to_owned(),
            vec![tool_event(1, "user_message", json!({ "content": "start" }))],
        );

    let res = action(
        &host,
        "send_prompt",
        json!({ "fields": { "prompt": "check remote" } }),
    );
    assert!(res.ok);
    assert!(host.steers.lock().expect("loop steers").is_empty());
    let steers = host.runtime_steers.lock().expect("runtime steers");
    assert_eq!(steers.len(), 1);
    assert_eq!(steers[0]["session_id"], "sess-remote");
    assert_eq!(steers[0]["content"], "check remote");
}

#[test]
fn settings_model_picker_enables_search_and_custom_value_dispatch() {
    let host = FakeHost {
        providers: Mutex::new(provider_state(true)),
        runtimes: Mutex::new(runtimes(true)),
        projects: Mutex::new(projects()),
        ..FakeHost::default()
    };
    host.seed_studio(json!({
        "active_view": "settings",
        "settings_tab": "providers",
        "selected_provider_id": "anthropic"
    }));

    let tree = render(&host);
    assert!(tree.contains("\"id\":\"settings-model-dd\""));
    assert!(tree.contains("\"search\":\"always\""));
    assert!(tree.contains("\"custom_action\":{"));
    assert!(tree.contains("\"action_id\":\"set_model\""));

    let res = action(
        &host,
        "set_model",
        json!({ "provider_id": "anthropic", "value": "custom-model-2026" }),
    );
    assert!(res.ok);
    assert_eq!(res.data, json!({ "model": "custom-model-2026" }));
    let selected = host.selected_models.lock().expect("selected models");
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0]["provider_id"], "anthropic");
    assert_eq!(selected[0]["model"], "custom-model-2026");
}
