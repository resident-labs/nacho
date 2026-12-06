use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Mutex;

use nacho_contracts::projects::{GetSessionProjectReq, SessionProjectRes};
use nacho_contracts::services;
use nacho_contracts::storage::{KvGetReq, KvPutReq};
use nacho_contracts::ui::{UiActionRes, UiSurface};
use serde_json::{Value, json};

use crate::api;
use crate::host::{Host, HostError, HostFuture};
use crate::manifest::SERVICE;

mod remote;

#[derive(Default)]
struct FakeHost {
    store: Mutex<BTreeMap<(String, String), Value>>,
    projects: Mutex<Value>,
    status: Mutex<Value>,
    diff: Mutex<Value>,
    files: Mutex<Value>,
    contents: Mutex<BTreeMap<String, String>>,
    snapshot: Mutex<Value>,
    compute: Mutex<Value>,
    remote_status: Mutex<Value>,
    remote_running: Mutex<Vec<String>>,
    thread_runtimes: Mutex<BTreeMap<String, String>>,
    remote_compute_error: Mutex<Option<HostError>>,
    calls: Mutex<Vec<String>>,
}

impl FakeHost {
    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match (service, method) {
            (services::STORAGE, "kv_get") => self.kv_get(input),
            (services::STORAGE, "kv_put") => self.kv_put(input),
            (services::PROJECTS, "list") => Ok(self.get(&self.projects)),
            (services::PROJECTS, "get_session_project") => self.session_project(input),
            (services::PROJECTS, "git_status") => self.git_status(input),
            (services::PROJECTS, "git_diff") => self.git_diff(input),
            (services::PROJECTS, "list_files") => self.list_files(input),
            (services::PROJECTS, "read_file") => self.read_file(input),
            (services::WORKSPACE, "snapshot") => Ok(self.get(&self.snapshot)),
            (services::SESSION, "list_sessions") => Ok(json!({
                "sessions": [
                    { "id": "sess-1", "title": "Root thread", "parent_session_id": null, "forked_from_seq": null },
                    { "id": "sess-2", "title": "Running worker", "parent_session_id": "sess-1", "forked_from_seq": 4, "kind": "subagent" },
                    { "id": "sess-4", "title": "Finished worker", "parent_session_id": "sess-1", "forked_from_seq": 5, "kind": "subagent" },
                    { "id": "sess-3", "title": "Earlier run", "parent_session_id": null, "forked_from_seq": null }
                ]
            })),
            (services::RUNTIMES, "get_thread_runtime") => self.thread_runtime(input),
            (services::RUNTIMES, "list") => Ok(runtimes_list()),
            (services::RUNTIMES, "turn_status") if self.remote_mounted() => {
                let running = self
                    .remote_running
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .contains(&input["session_id"].as_str().unwrap_or_default().to_owned());
                Ok(json!({ "session_id": input["session_id"], "running": running, "step": 0 }))
            }
            (services::RUNTIMES, "turn_status") => Err(HostError::new(
                "service_not_found",
                "service 'service.runtimes' not found",
            )),
            (services::LOOP, "turn_status") => {
                let running = input["session_id"] == "sess-2";
                Ok(json!({ "session_id": input["session_id"], "running": running, "step": 1 }))
            }
            ("service.ui.shell", "register_slot_provider") => Ok(Value::Null),
            ("service.ui.shell", "list_extensions") => Ok(json!({ "drawer_tabs": [] })),
            ("service.ui.shell", "render_slot") => Ok(json!({ "nodes": [] })),
            (services::COMPUTE, _) => self.handle_local_compute(method, input),
            ("service.runtime.cloudflare", _) => self.handle_remote_compute(method, input),
            _ => Err(HostError::new("unknown", "unknown call")),
        }
    }

    fn thread_runtime(&self, input: Value) -> Result<Value, HostError> {
        let sid = input["session_id"].as_str().unwrap_or_default().to_owned();
        let runtime_id = self
            .thread_runtimes
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&sid)
            .cloned()
            .unwrap_or_else(|| "local".to_owned());
        Ok(json!({ "session_id": sid, "runtime_id": runtime_id }))
    }

    fn handle_local_compute(&self, method: &str, input: Value) -> Result<Value, HostError> {
        match method {
            "status" => Ok(self.get(&self.compute)),
            "sleep" => Ok(json!({
                "session_id": input["session_id"],
                "runtime_id": "local",
                "state": "sleeping",
                "can_sleep": false,
                "can_pull_changes": true
            })),
            "git_status" => Ok(self.get(&self.remote_status)),
            "git_diff" => Ok(self.get(&self.diff)),
            "pull_changes" => Ok(json!({
                "applied_files": ["src/main.rs"],
                "deleted_files": [],
                "message": "Pulled 1 modified file"
            })),
            _ => Err(HostError::new("unknown_method", method)),
        }
    }

    fn handle_remote_compute(&self, method: &str, input: Value) -> Result<Value, HostError> {
        if let Some(error) = self
            .remote_compute_error
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
        {
            return Err(error);
        }
        match method {
            "compute_status" => Ok(self.get(&self.compute)),
            "sleep_compute" => Ok(json!({
                "session_id": input["session_id"],
                "runtime_id": "cloudflare",
                "state": "sleeping",
                "can_sleep": false,
                "can_pull_changes": true
            })),
            "remote_git_status" => Ok(self.get(&self.remote_status)),
            "remote_git_diff" => Ok(self.get(&self.diff)),
            "pull_changes" => Ok(json!({
                "applied_files": ["src/main.rs"],
                "deleted_files": [],
                "message": "Pulled 1 remote file"
            })),
            _ => Err(HostError::new("unknown_method", method)),
        }
    }

    fn remote_mounted(&self) -> bool {
        !self
            .remote_running
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .is_empty()
    }

    fn get(&self, cell: &Mutex<Value>) -> Value {
        cell.lock().unwrap_or_else(|error| error.into_inner()).clone()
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

    fn session_project(&self, input: Value) -> Result<Value, HostError> {
        let request: GetSessionProjectReq = decode(input)?;
        let list = self.get(&self.projects);
        let project = list["projects"]
            .as_array()
            .and_then(|projects| projects.first())
            .cloned();
        Ok(json!(SessionProjectRes {
            session_id: request.session_id,
            project: project.and_then(|value| serde_json::from_value(value).ok()),
        }))
    }

    fn git_status(&self, _input: Value) -> Result<Value, HostError> {
        Ok(self.get(&self.status))
    }

    fn git_diff(&self, _input: Value) -> Result<Value, HostError> {
        Ok(self.get(&self.diff))
    }

    fn list_files(&self, _input: Value) -> Result<Value, HostError> {
        Ok(self.get(&self.files))
    }

    fn read_file(&self, input: Value) -> Result<Value, HostError> {
        let path = input["path"].as_str().unwrap_or_default();
        let content = self
            .contents
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(path)
            .cloned()
            .unwrap_or_default();
        Ok(json!({
            "content": content,
            "total_lines": content.lines().count()
        }))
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
        "surface_id": "right-drawer",
        "plugin_id": "nacho.ui.workbench",
        "service": SERVICE,
        "action_id": action_id,
        "payload": payload,
    });
    let value = block_on(api::dispatch(host, SERVICE, "ui_action", request)).unwrap();
    serde_json::from_value(value).unwrap()
}

fn project() -> Value {
    json!({
        "id": "nacho",
        "name": "nacho",
        "root_path": "/workspace/nacho",
        "git_branch": "main",
        "changed_count": 1
    })
}

fn projects() -> Value {
    json!({ "projects": [project()], "active_project_id": "nacho" })
}

fn status() -> Value {
    json!({
        "is_repo": true,
        "branch": "main",
        "files": [{
            "path": "src/main.rs",
            "status": "M",
            "additions": 12,
            "deletions": 3
        }],
        "total_additions": 12,
        "total_deletions": 3
    })
}

fn runtimes_list() -> Value {
    json!({
        "runtimes": [
            {
                "id": "local",
                "plugin_id": "nacho.runtime.local",
                "service": "service.runtime.local",
                "label": "Local",
                "icon": "laptop",
                "description": "Local"
            },
            {
                "id": "cloudflare",
                "plugin_id": "nacho.runtime.cloudflare",
                "service": "service.runtime.cloudflare",
                "label": "Cloudflare",
                "icon": "cloud",
                "description": "Cloudflare"
            }
        ],
        "default_runtime_id": "local"
    })
}

fn diff() -> Value {
    json!({
        "path": "src/main.rs",
        "additions": 1,
        "deletions": 1,
        "lines": [
            {"kind": "context", "line_no": 1, "text": "fn main() {"},
            {"kind": "add", "line_no": 2, "text": "    println!(\"hi\");"},
            {"kind": "remove", "line_no": 3, "text": "    old();"}
        ]
    })
}

fn file_entries() -> Value {
    json!({
        "entries": [
            {"path": "src/main.rs", "size_bytes": 120, "is_dir": false},
            {"path": "src", "size_bytes": 0, "is_dir": true}
        ]
    })
}

fn host() -> FakeHost {
    FakeHost {
        projects: Mutex::new(projects()),
        status: Mutex::new(status()),
        diff: Mutex::new(diff()),
        files: Mutex::new(file_entries()),
        contents: Mutex::new(BTreeMap::from([(
            "src/main.rs".to_owned(),
            "fn main() {\n    println!(\"hi\");\n}".to_owned(),
        )])),
        snapshot: Mutex::new(json!({"files": {}})),
        ..FakeHost::default()
    }
}

#[test]
fn mount_registers_right_drawer() {
    let host = host();
    block_on(api::mount(&host)).expect("mount");
    assert_eq!(
        host.calls
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone(),
        vec!["service.ui.shell.register_slot_provider".to_owned()]
    );
}

#[test]
fn changes_drawer_renders_branch_summary_and_real_diff() {
    let host = host();
    host.seed_studio(json!({
        "selected_session_id": "sess-1",
        "drawer": "changes",
        "selected_file": "src/main.rs"
    }));
    let tree = render(&host);
    for needle in [
        "\"width\":312",
        "\"max_height_pct\":100",
        "slide_left",
        "Changes 1",
        "main",
        "+12",
        "-3",
        "src/main.rs",
        "diff_view",
        "\"kind\":\"add\"",
        "\"kind\":\"remove\"",
    ] {
        assert!(tree.contains(needle), "missing {needle}");
    }
}

#[test]
fn subagents_section_shows_only_running_and_collapses_previous_agents() {
    let host = host();
    host.seed_studio(json!({
        "selected_session_id": "sess-1",
        "drawer": "changes"
    }));
    let tree = render(&host);
    assert!(tree.contains("Subagents · 1 running"));
    assert!(tree.contains("Running worker"));
    assert!(tree.contains("Previous agents"));
    assert!(!tree.contains("lineage-sess-1"));
    assert!(!tree.contains("Root thread"));
    assert!(!tree.contains("Finished worker"));
    assert!(!tree.contains("Earlier run"));

    let expanded = action(&host, "toggle_previous_agents", json!({}));
    assert!(expanded.ok);
    let open_tree = render(&host);
    assert!(open_tree.contains("Finished worker"));
    assert!(!open_tree.contains("\"Done\""));
    assert!(!open_tree.contains("sparkles"));
    assert!(!open_tree.contains("status_dot"));
}

#[test]
fn selecting_change_persists_file_and_emits() {
    let host = host();
    host.seed_studio(json!({"drawer": "changes"}));
    let response = action(&host, "select_file", json!({"path": "src/main.rs"}));
    assert!(response.ok);
    assert_eq!(host.studio()["selected_file"], "src/main.rs");
}

#[test]
fn files_drawer_lists_real_project_files_and_content() {
    let host = host();
    host.seed_studio(json!({"drawer": "files", "selected_file": "src/main.rs"}));
    let tree = render(&host);
    assert!(tree.contains("1 files"));
    assert!(tree.contains("src/main.rs"));
    assert!(tree.contains("println!"));
    assert!(!tree.contains("\"path\":\"src\","));
}

#[test]
fn files_drawer_falls_back_to_cloud_snapshot() {
    let host = FakeHost {
        projects: Mutex::new(json!({"projects": [], "active_project_id": null})),
        snapshot: Mutex::new(json!({"files": {"notes.md": "hello cloud"}})),
        ..FakeHost::default()
    };
    host.seed_studio(json!({
        "drawer": "files",
        "selected_session_id": "sess-1",
        "selected_file": "notes.md"
    }));
    let tree = render(&host);
    assert!(tree.contains("cloud files"));
    assert!(tree.contains("notes.md"));
    assert!(tree.contains("hello cloud"));
}

#[test]
fn switching_tabs_updates_drawer_and_keeps_chat_view() {
    let host = host();
    host.seed_studio(json!({"drawer": "changes", "active_view": "plugins"}));
    let response = action(&host, "set_drawer", json!({"drawer": "files"}));
    assert!(response.ok);
    assert_eq!(host.studio()["drawer"], "files");
    assert_eq!(host.studio()["active_view"], "chat");
}

#[test]
fn changes_drawer_is_collapsed_by_default_and_toggles_open() {
    let host = host();
    host.seed_studio(json!({
        "selected_session_id": "sess-1",
        "drawer": "changes"
    }));
    let collapsed = render(&host);
    assert!(collapsed.contains("changes-collapse-toggle"));
    assert!(collapsed.contains("+12"));
    assert!(!collapsed.contains("change-src/main.rs"));
    let toggled = action(&host, "toggle_changes", json!({}));
    assert!(toggled.ok);
    let expanded = render(&host);
    assert!(expanded.contains("change-src/main.rs"));
}

#[test]
fn right_drawer_hides_empty_lineage_and_hugs_content_height() {
    let host = host();
    host.seed_studio(json!({
        "selected_session_id": "sess-3",
        "drawer": "changes"
    }));
    let tree = render(&host);
    assert!(tree.contains("\"max_height_pct\":100"));
    assert!(!tree.contains("No subagents or forks"));
}

#[test]
fn render_returns_right_drawer_surface() {
    let host = host();
    let value = block_on(api::dispatch(&host, SERVICE, "render_ui", Value::Null)).expect("render");
    let surface: UiSurface = serde_json::from_value(value).expect("surface");
    assert_eq!(surface.id, "nacho.ui.workbench.right-drawer");
    assert_eq!(surface.priority, 100);
}

#[test]
fn compute_section_renders_awake_container_with_sleep_and_pull_actions() {
    let host = FakeHost {
        projects: Mutex::new(projects()),
        status: Mutex::new(json!({"is_repo": true, "branch": "main", "files": [], "total_additions": 0, "total_deletions": 0})),
        compute: Mutex::new(json!({
            "session_id": "sess-1",
            "runtime_id": "remote",
            "state": "awake",
            "tier": "container",
            "instance_size": "standard-3",
            "can_sleep": true,
            "can_pull_changes": true
        })),
        remote_status: Mutex::new(status()),
        ..FakeHost::default()
    };
    host.seed_studio(json!({
        "selected_session_id": "sess-1",
        "drawer": "changes"
    }));
    let tree = render(&host);
    assert!(tree.contains("Container · Awake"));
    assert!(tree.contains("standard-3"));
    assert!(tree.contains("compute-sleep"));
    assert!(tree.contains("compute-pull-changes"));
    let slept = action(&host, "sleep_compute", json!({"session_id": "sess-1"}));
    assert!(slept.ok);
    let pulled = action(&host, "pull_changes", json!({"session_id": "sess-1"}));
    assert!(pulled.ok);
    let calls = host
        .calls
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    assert!(calls.contains(&"service.compute.status".to_owned()));
    assert!(calls.contains(&"service.compute.git_status".to_owned()));
    assert!(calls.contains(&"service.compute.sleep".to_owned()));
    assert!(calls.contains(&"service.compute.pull_changes".to_owned()));
}

#[test]
fn remote_runtime_thread_routes_compute_to_remote_authority_and_surfaces_errors() {
    let host = FakeHost {
        projects: Mutex::new(projects()),
        status: Mutex::new(json!({"is_repo": true, "branch": "main", "files": [], "total_additions": 0, "total_deletions": 0})),
        compute: Mutex::new(json!({
            "session_id": "sess-1",
            "runtime_id": "cloudflare",
            "state": "awake",
            "tier": "container",
            "instance_size": "standard-3",
            "can_sleep": true,
            "can_pull_changes": true
        })),
        remote_status: Mutex::new(status()),
        diff: Mutex::new(diff()),
        ..FakeHost::default()
    };
    host.thread_runtimes
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert("sess-1".to_owned(), "cloudflare".to_owned());
    host.seed_studio(json!({
        "selected_session_id": "sess-1",
        "selected_file": "src/main.rs",
        "drawer": "changes"
    }));
    let tree = render(&host);
    assert!(tree.contains("Container · Awake"));
    assert!(action(&host, "sleep_compute", json!({"session_id": "sess-1"})).ok);
    assert!(action(&host, "pull_changes", json!({"session_id": "sess-1"})).ok);

    let calls = host
        .calls
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    assert!(calls.contains(&"service.runtime.cloudflare.compute_status".to_owned()));
    assert!(calls.contains(&"service.runtime.cloudflare.remote_git_status".to_owned()));
    assert!(calls.contains(&"service.runtime.cloudflare.remote_git_diff".to_owned()));
    assert!(calls.contains(&"service.runtime.cloudflare.sleep_compute".to_owned()));
    assert!(calls.contains(&"service.runtime.cloudflare.pull_changes".to_owned()));
    assert!(!calls.iter().any(|call| call.starts_with("service.compute.")));

    *host
        .remote_compute_error
        .lock()
        .unwrap_or_else(|error| error.into_inner()) =
        Some(HostError::new("remote_error", "do unreachable"));
    let failed_sleep = action(&host, "sleep_compute", json!({"session_id": "sess-1"}));
    assert!(!failed_sleep.ok);
    assert_eq!(failed_sleep.message.as_deref(), Some("do unreachable"));
    let failed_pull = action(&host, "pull_changes", json!({"session_id": "sess-1"}));
    assert!(!failed_pull.ok);
    assert_eq!(failed_pull.message.as_deref(), Some("do unreachable"));
}