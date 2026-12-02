use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::Mutex;

use nacho_contracts::projects::{ListProjectsRes, ProjectInfo, ProjectSessionReq};
use nacho_contracts::runtime::{
    ListRuntimesRes, RuntimeReadiness, RuntimeTarget, SetThreadRuntimeReq,
};
use nacho_contracts::services;
use nacho_contracts::session::{CreateSessionReq, DeleteSessionReq, SessionKind, SessionMeta};
use nacho_contracts::storage::{KvGetReq, KvPutReq};
use nacho_contracts::tools::TurnStatusReq;
use nacho_contracts::topics;
use nacho_contracts::ui::{UiActionRes, UiSurface};
use serde_json::{Value, json};

use crate::api;
use crate::host::{Host, HostError, HostFuture};
use crate::manifest::SERVICE;

mod remote;

#[derive(Default)]
struct FakeHost {
    store: Mutex<BTreeMap<(String, String), Value>>,
    sessions: Mutex<Vec<SessionMeta>>,
    running: Mutex<BTreeSet<String>>,
    remote_running: Mutex<BTreeSet<String>>,
    projects: Mutex<ListProjectsRes>,
    runtimes: Mutex<Option<ListRuntimesRes>>,
    accounts: Mutex<Option<Value>>,
    assignments: Mutex<BTreeMap<String, String>>,
    bindings: Mutex<Vec<ProjectSessionReq>>,
    runtime_sets: Mutex<Vec<SetThreadRuntimeReq>>,
    calls: Mutex<Vec<String>>,
    emitted: Mutex<Vec<String>>,
}

impl FakeHost {
    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match (service, method) {
            (services::STORAGE, "kv_get") => self.kv_get(input),
            (services::STORAGE, "kv_put") => self.kv_put(input),
            (services::SESSION, "list_sessions") => self.list_sessions(),
            (services::SESSION, "create_session") => self.create_session(input),
            (services::SESSION, "delete_session") => self.delete_session(input),
            (services::RUNTIMES, "turn_status") if self.remote_mounted() => {
                self.remote_turn_status(&input)
            }
            (services::LOOP, "turn_status") => self.turn_status(input),
            (services::PROJECTS, "list") => self.list_projects(),
            (services::PROJECTS, "bind_session") => self.bind_session(input),
            (services::RUNTIMES, "list") => self.runtime_list(),
            (services::RUNTIMES, "list_thread_runtimes") => self.list_thread_runtimes(),
            (services::RUNTIMES, "set_thread_runtime") => self.set_thread_runtime(input),
            (services::ACCOUNTS, "list") => Ok(self
                .accounts
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone()
                .unwrap_or_else(|| json!({ "accounts": [], "primary_id": null }))),
            ("service.ui.shell", "register_slot_provider") => Ok(Value::Null),
            ("service.ui.shell", "render_slot") => Ok(json!({ "nodes": [] })),
            ("service.ui.shell", "list_extensions") => Ok(json!({ "views": [] })),
            (services::UI, "register_keybindings") => Ok(Value::Null),
            _ => Err(HostError::new("unknown", "unknown call")),
        }
    }

    fn remote_mounted(&self) -> bool {
        !self
            .remote_running
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .is_empty()
    }

    fn remote_turn_status(&self, input: &Value) -> Result<Value, HostError> {
        let running = self
            .remote_running
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .contains(input["session_id"].as_str().unwrap_or_default());
        Ok(json!({ "session_id": input["session_id"], "running": running, "step": 0 }))
    }

    fn turn_status(&self, input: Value) -> Result<Value, HostError> {
        let request: TurnStatusReq = decode(input)?;
        let running = self
            .running
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .contains(&request.session_id);
        Ok(json!({
            "session_id": request.session_id,
            "running": running,
            "step": 0,
            "detail": null
        }))
    }

    fn mark_running(&self, id: &str) {
        self.running
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(id.to_owned());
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

    fn list_sessions(&self) -> Result<Value, HostError> {
        let sessions = self
            .sessions
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        Ok(json!({ "sessions": sessions }))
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

    fn delete_session(&self, input: Value) -> Result<Value, HostError> {
        let request: DeleteSessionReq = decode(input)?;
        self.sessions
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .retain(|meta| meta.id != request.id);
        Ok(Value::Null)
    }

    fn list_projects(&self) -> Result<Value, HostError> {
        let list = self
            .projects
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        Ok(json!(list))
    }

    fn bind_session(&self, input: Value) -> Result<Value, HostError> {
        let request: ProjectSessionReq = decode(input)?;
        self.bindings
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(request);
        Ok(Value::Null)
    }

    fn set_thread_runtime(&self, input: Value) -> Result<Value, HostError> {
        let request: SetThreadRuntimeReq = decode(input)?;
        self.runtime_sets
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(request);
        Ok(Value::Null)
    }

    fn studio(&self) -> Value {
        self.store
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&("ui_state".to_owned(), "studio".to_owned()))
            .cloned()
            .unwrap_or(Value::Null)
    }

    fn select(&self, id: &str) {
        self.store
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(
                ("ui_state".to_owned(), "studio".to_owned()),
                json!({ "selected_session_id": id }),
            );
    }

    fn seed_session(&self, id: &str, title: &str, parent: Option<&str>) {
        self.sessions
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(SessionMeta {
                id: id.to_owned(),
                title: title.to_owned(),
                parent_session_id: parent.map(str::to_owned),
                forked_from_seq: parent.map(|_| 1),
                kind: if parent.is_some() {
                    SessionKind::Fork
                } else {
                    SessionKind::Thread
                },
            });
    }

    fn seed_subagent(&self, id: &str, title: &str, parent: &str) {
        self.sessions
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(SessionMeta {
                id: id.to_owned(),
                title: title.to_owned(),
                parent_session_id: Some(parent.to_owned()),
                forked_from_seq: None,
                kind: SessionKind::Subagent,
            });
    }

    fn seed_project(&self, branch: &str) {
        let project = ProjectInfo {
            id: "nacho".to_owned(),
            name: "nacho".to_owned(),
            root_path: "/workspace/nacho".to_owned(),
            git_branch: Some(branch.to_owned()),
            changed_count: 0,
        };
        *self
            .projects
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = ListProjectsRes {
            projects: vec![project],
            active_project_id: Some("nacho".to_owned()),
        };
    }

    fn runtime_list(&self) -> Result<Value, HostError> {
        let runtimes = self
            .runtimes
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        runtimes.map_or_else(
            || Err(HostError::new("unknown", "unknown call")),
            |list| Ok(json!(list)),
        )
    }

    fn list_thread_runtimes(&self) -> Result<Value, HostError> {
        if self
            .runtimes
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .is_none()
        {
            return Err(HostError::new("unknown", "unknown call"));
        }
        let assignments = self
            .assignments
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        Ok(json!({ "assignments": assignments }))
    }

    fn seed_runtimes(&self, list: ListRuntimesRes) {
        *self
            .runtimes
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(list);
    }

    fn seed_assignment(&self, session_id: &str, runtime_id: &str) {
        self.assignments
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(session_id.to_owned(), runtime_id.to_owned());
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
fn render(host: &FakeHost) -> String {
    let value = block_on(api::dispatch(host, SERVICE, "render_ui", Value::Null)).unwrap();
    value.to_string()
}

#[allow(clippy::unwrap_used)]
fn action(host: &FakeHost, action_id: &str, payload: Value) -> UiActionRes {
    let request = json!({
        "surface_id": "left-rail",
        "plugin_id": "nacho.ui.sidebar",
        "service": SERVICE,
        "action_id": action_id,
        "payload": payload,
    });
    let value = block_on(api::dispatch(host, SERVICE, "ui_action", request)).unwrap();
    serde_json::from_value(value).unwrap()
}

#[test]
fn mount_registers_left_rail_provider() {
    let host = FakeHost::default();
    block_on(api::mount(&host)).expect("mount");
    assert_eq!(
        host.calls
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone(),
        vec![
            "service.ui.shell.register_slot_provider".to_owned(),
            "service.ui.register_keybindings".to_owned(),
        ]
    );
}

#[test]
fn render_draws_dsh_rail_navigation_and_search() {
    let host = FakeHost::default();
    host.seed_project("main");
    host.seed_session("sess-1", "Refactor kernel", None);
    host.seed_session("sess-2", "Forked thread", Some("sess-1"));
    let value = block_on(api::dispatch(&host, SERVICE, "render_ui", Value::Null)).expect("render");
    assert_eq!(value["root"]["style"]["width"], json!(252));
    let tree = value.to_string();
    assert!(tree.contains("Refactor kernel"));
    assert!(tree.contains("git-branch"));
    assert!(tree.contains("Plugins"));
    assert!(tree.contains("Settings"));
    assert!(tree.contains("sliders-horizontal"));
    assert!(tree.contains("Ctrl+K"));
    assert!(tree.contains("sun"));
    assert!(tree.contains("This machine"));
    assert!(tree.contains("nav-settings"));
    assert!(tree.contains("slide_right"));
}

#[test]
fn project_header_shows_branch() {
    let host = FakeHost::default();
    host.seed_project("feature/app-store");
    let tree = render(&host);
    assert!(tree.contains("nacho"));
    assert!(tree.contains("feature/app-store"));
}

#[test]
fn threads_show_runtime_icons_and_labels() {
    let host = FakeHost::default();
    host.seed_runtimes(runtime_list(RuntimeReadiness::Ready, "local"));
    host.seed_session("sess-1", "Local thread", None);
    host.seed_session("sess-2", "Forked cloud thread", Some("sess-1"));
    host.seed_session("sess-3", "Cloud thread", None);
    host.seed_assignment("sess-2", "cloudflare");
    host.seed_assignment("sess-3", "cloudflare");
    let tree = render(&host);
    assert!(tree.contains("\"name\":\"laptop\""));
    assert!(tree.contains("\"name\":\"cloud\""));
    assert!(tree.contains("\"name\":\"git-branch\""));
    assert!(!tree.contains("+1"));
    assert!(tree.contains("Local thread"));
    assert!(tree.contains("Cloud thread"));
}

#[test]
fn footer_shows_runtime_setup_state_generically() {
    let host = FakeHost::default();
    host.seed_runtimes(runtime_list(RuntimeReadiness::NeedsAuth, "cloudflare"));
    let tree = render(&host);
    assert!(tree.contains("Cloudflare · Setup"));
    assert!(tree.contains("\"status_tone\":\"warning\""));

    host.seed_runtimes(runtime_list(RuntimeReadiness::NeedsAuth, "local"));
    let local_tree = render(&host);
    assert!(local_tree.contains("This machine"));
    assert!(!local_tree.contains("Cloudflare · Setup"));
}

#[test]
fn search_filters_threads() {
    let host = FakeHost::default();
    host.seed_session("sess-1", "Alpha", None);
    host.seed_session("sess-2", "Beta", None);
    action(&host, "set_search", json!({ "text": "bet" }));
    let tree = render(&host);
    assert!(tree.contains("Beta"));
    assert!(!tree.contains("Alpha"));
    assert_eq!(host.studio()["search_query"], "bet");
}

#[test]
fn new_thread_clears_selection_without_creating_empty_session() {
    let host = FakeHost::default();
    host.seed_project("main");
    host.seed_runtimes(runtime_list(RuntimeReadiness::Ready, "local"));
    host.select("sess-1");
    let response = action(&host, "new_thread", Value::Null);
    assert!(response.ok);
    let studio = host.studio();
    assert!(studio["selected_session_id"].is_null());
    assert_eq!(studio["active_view"], "chat");
    let sessions = host
        .sessions
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    assert!(sessions.is_empty());
    assert_eq!(
        host.emitted().last(),
        Some(&topics::UI_UPDATED.to_owned())
    );
}

#[test]
fn delete_session_removes_thread_and_clears_selection() {
    let host = FakeHost::default();
    host.seed_session("sess-1", "First", None);
    host.seed_session("sess-2", "Second", None);
    host.select("sess-1");
    let res = action(&host, "delete_session", json!({ "session_id": "sess-1" }));
    assert!(res.ok);
    assert!(host.studio()["selected_session_id"].is_null());
    let tree = render(&host);
    assert!(!tree.contains("First"));
    assert!(tree.contains("Second"));
    assert!(tree.contains("thread-del-sess-2"));
}

#[test]
fn collapsed_sidebar_renders_compact_icon_rail() {
    let host = FakeHost::default();
    host.store
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(
            ("ui_state".to_owned(), "studio".to_owned()),
            json!({ "sidebar_open": false, "active_view": "plugins" }),
        );
    let value = block_on(api::dispatch(&host, SERVICE, "render_ui", Value::Null)).expect("render");
    assert_eq!(value["root"]["style"]["width"], json!(48));
    let tree = value.to_string();
    assert!(tree.contains("toggle_sidebar"));
    assert!(tree.contains("panel-left"));
    assert!(tree.contains("new_thread"));
    assert!(tree.contains("nav-plugins"));
    assert!(tree.contains("nav-settings"));
}

#[test]
fn render_returns_ui_surface() {
    let host = FakeHost::default();
    let value = block_on(api::dispatch(&host, SERVICE, "render_ui", Value::Null)).expect("render");
    let surface: UiSurface = serde_json::from_value(value).expect("surface");
    assert_eq!(surface.id, "nacho.ui.sidebar.left-rail");
    assert_eq!(surface.priority, 100);
}

#[test]
fn account_sign_out_is_last_and_styled_danger() {
    let host = FakeHost::default();
    *host
        .accounts
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Some(json!({
        "accounts": [{
            "id": "cloudflare",
            "plugin_id": "nacho.runtime.cloudflare",
            "service": "service.runtime.cloudflare",
            "label": "Cloudflare",
            "icon": "cloud",
            "status": "signed_in",
            "identity": "dev@nacho.sh",
            "detail": null,
            "sign_in_action": "sign_in",
            "sign_out_action": "sign_out"
        }],
        "primary_id": "cloudflare"
    }));
    let tree = render(&host);
    let settings_idx = tree.find("nav-settings").expect("settings item");
    let theme_idx = tree.find("rail-theme").expect("theme item");
    let signout_idx = tree.find("account-signout-cloudflare").expect("signout item");
    assert!(settings_idx < theme_idx);
    assert!(theme_idx < signout_idx);
    assert!(tree.contains("\"tone\":\"danger\""));
}

#[test]
fn subagents_are_hidden_from_sidebar_and_only_counted_when_running() {
    let host = FakeHost::default();
    host.seed_session("root-1", "Main orchestration thread", None);
    host.seed_subagent("sub-1", "@alice · Smoke test", "root-1");
    host.seed_subagent("sub-2", "@bob · Smoke test", "root-1");
    let idle_tree = render(&host);
    assert!(idle_tree.contains("Main orchestration thread"));
    assert!(!idle_tree.contains("+2"));
    assert!(!idle_tree.contains("+1"));
    assert!(!idle_tree.contains("@alice"));
    assert!(!idle_tree.contains("@bob"));

    host.mark_running("sub-1");
    let one_running = render(&host);
    assert!(one_running.contains("+1"));
    assert!(!one_running.contains("+2"));

    host.mark_running("sub-2");
    let two_running = render(&host);
    assert!(two_running.contains("+2"));
}

fn target(id: &str, label: &str, icon: &str, readiness: RuntimeReadiness) -> RuntimeTarget {
    RuntimeTarget {
        id: id.to_owned(),
        plugin_id: format!("nacho.runtime.{id}"),
        service: format!("service.runtime.{id}"),
        label: label.to_owned(),
        icon: icon.to_owned(),
        description: String::new(),
        priority: 0,
        readiness,
        status_detail: None,
        connect_action: None,
        connect_label: None,
        disconnect_action: None,
        deploy_plan: None,
        auth_prompt: None,
        inventory: None,
    }
}

fn runtime_list(remote_readiness: RuntimeReadiness, default_runtime_id: &str) -> ListRuntimesRes {
    ListRuntimesRes {
        runtimes: vec![
            target("local", "This machine", "laptop", RuntimeReadiness::Ready),
            target("cloudflare", "Cloudflare", "cloud", remote_readiness),
        ],
        default_runtime_id: default_runtime_id.to_owned(),
    }
}