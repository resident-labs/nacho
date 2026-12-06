#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Mutex;

use nacho_contracts::projects::{
    AddProjectReq, GetSessionProjectReq, GitChangedFile, GitStatusRes, ListProjectsRes,
    ListSessionProjectsRes, LocalFsListRes, LocalFsReadRes, ProjectSessionReq, SelectProjectReq,
    SessionProjectRes,
};
use nacho_contracts::providers::DetectEnvRes;
use nacho_contracts::services;
use nacho_contracts::storage::{KvDeleteReq, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq};
use nacho_contracts::topics;
use nacho_contracts::ui::UiActionReq;
use nacho_kernel::PluginInstance;
use serde_json::{Value, json};

use crate::api;
use crate::host::{Host, HostError, HostFuture, decode, encode};
use crate::manifest::{ID, PROVIDES, REQUIRES};
use crate::native::ProjectsNativePlugin;

#[derive(Default)]
struct FakeHost {
    storage: Mutex<BTreeMap<(String, String), Value>>,
    emitted: Mutex<Vec<String>>,
    cwd: Option<String>,
    git: bool,
}

impl FakeHost {
    fn new() -> Self {
        Self {
            storage: Mutex::new(BTreeMap::new()),
            emitted: Mutex::new(Vec::new()),
            cwd: Some("/work/nacho".to_owned()),
            git: true,
        }
    }

    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match (service, method) {
            (services::STORAGE, "kv_get") => self.get(input),
            (services::STORAGE, "kv_put") => self.put(input),
            (services::STORAGE, "kv_delete") => self.delete(input),
            (services::STORAGE, "kv_list") => self.list(input),
            (services::ENV, "detect_providers") => self.detect(),
            (services::GIT_LOCAL, "status") => self.status(),
            (services::FS_LOCAL, "list") => self.fs_list(),
            (services::FS_LOCAL, "read") => self.fs_read(),
            _ => Err(HostError::new("unknown", "unknown call")),
        }
    }

    fn get(&self, input: Value) -> Result<Value, HostError> {
        let request: KvGetReq = decode(input)?;
        let value = self
            .storage
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&(request.namespace, request.key))
            .cloned();
        encode(&KvGetRes { value })
    }

    fn put(&self, input: Value) -> Result<Value, HostError> {
        let request: KvPutReq = decode(input)?;
        self.storage
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert((request.namespace, request.key), request.value);
        Ok(Value::Null)
    }

    fn delete(&self, input: Value) -> Result<Value, HostError> {
        let request: KvDeleteReq = decode(input)?;
        self.storage
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&(request.namespace, request.key));
        Ok(Value::Null)
    }

    fn list(&self, input: Value) -> Result<Value, HostError> {
        let request: KvListReq = decode(input)?;
        let entries = self
            .storage
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .filter(|((namespace, key), _)| {
                namespace == &request.namespace && key.starts_with(&request.prefix)
            })
            .map(|((_, key), value)| nacho_contracts::storage::KvEntry {
                key: key.clone(),
                value: value.clone(),
            })
            .collect();
        encode(&KvListRes { entries })
    }

    fn detect(&self) -> Result<Value, HostError> {
        encode(&DetectEnvRes {
            detected: Vec::new(),
            cwd: self.cwd.clone(),
        })
    }

    fn status(&self) -> Result<Value, HostError> {
        if !self.git {
            return Err(HostError::new("unavailable", "git service unavailable"));
        }
        encode(&GitStatusRes {
            is_repo: true,
            branch: Some("main".to_owned()),
            files: vec![GitChangedFile {
                path: "src/lib.rs".to_owned(),
                status: "M".to_owned(),
                additions: 3,
                deletions: 1,
            }],
            total_additions: 3,
            total_deletions: 1,
        })
    }

    fn fs_list(&self) -> Result<Value, HostError> {
        encode(&LocalFsListRes {
            entries: Vec::new(),
        })
    }

    fn fs_read(&self) -> Result<Value, HostError> {
        encode(&LocalFsReadRes {
            content: "contents".to_owned(),
            total_lines: 1,
        })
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

fn call(host: &FakeHost, method: &str, input: Value) -> Result<Value, HostError> {
    block_on(api::dispatch(host, services::PROJECTS, method, input))
}

fn list(host: &FakeHost) -> ListProjectsRes {
    decode(call(host, "list", Value::Null).unwrap()).unwrap()
}

fn add(host: &FakeHost, path: &str, name: Option<&str>) -> Value {
    call(
        host,
        "add",
        encode(&AddProjectReq {
            path: path.to_owned(),
            name: name.map(str::to_owned),
        })
        .unwrap(),
    )
    .unwrap()
}

#[test]
fn manifest_is_stable() {
    let plugin = ProjectsNativePlugin::default();
    let manifest = plugin.describe();
    assert_eq!(manifest.id, ID);
    assert_eq!(manifest.version, "0.1.0");
    assert_eq!(manifest.provides, PROVIDES.to_vec());
    assert_eq!(manifest.requires, REQUIRES.to_vec());
}

#[test]
fn mount_autoregisters_cwd() {
    let host = FakeHost::new();
    block_on(api::mount(&host)).unwrap();
    let projects = list(&host);
    assert_eq!(projects.projects.len(), 1);
    let project = &projects.projects[0];
    assert_eq!(project.name, "nacho");
    assert_eq!(project.root_path, "/work/nacho");
    assert_eq!(
        projects.active_project_id.as_deref(),
        Some(project.id.as_str())
    );
    assert!(
        host.emitted()
            .iter()
            .any(|topic| topic == topics::UI_UPDATED)
    );
}

#[test]
fn mount_without_cwd_leaves_registry_empty() {
    let mut host = FakeHost::new();
    host.cwd = None;
    block_on(api::mount(&host)).unwrap();
    let projects = list(&host);
    assert!(projects.projects.is_empty());
}

#[test]
fn add_deduplicates_by_root_path() {
    let host = FakeHost::new();
    let first = add(&host, "/work/nacho", Some("Nacho"));
    let second = add(&host, "/work/nacho/", Some("Other"));
    assert_eq!(first["id"], second["id"]);
    assert_eq!(second["name"], "Nacho");
    assert_eq!(list(&host).projects.len(), 1);
    assert_eq!(
        list(&host).active_project_id,
        Some(first["id"].as_str().unwrap().to_owned())
    );
}

#[test]
fn add_normalizes_relative_segments() {
    let host = FakeHost::new();
    let info = add(&host, "/work/./nacho/../nacho", None);
    assert_eq!(info["root_path"], "/work/nacho");
}

#[test]
fn select_and_remove_project() {
    let host = FakeHost::new();
    let first = add(&host, "/work/one", None);
    add(&host, "/work/two", None);
    let select = SelectProjectReq {
        project_id: first["id"].as_str().unwrap().to_owned(),
    };
    call(&host, "select", encode(&select).unwrap()).unwrap();
    let projects = list(&host);
    assert_eq!(projects.active_project_id, Some(select.project_id.clone()));
    call(&host, "remove", encode(&select).unwrap()).unwrap();
    let projects = list(&host);
    assert_eq!(projects.projects.len(), 1);
    assert_eq!(projects.active_project_id, None);
}

#[test]
fn bind_session_and_resolve_project() {
    let host = FakeHost::new();
    let info = add(&host, "/work/one", None);
    let project_id = info["id"].as_str().unwrap().to_owned();
    let bind = ProjectSessionReq {
        session_id: "s1".to_owned(),
        project_id: project_id.clone(),
    };
    call(&host, "bind_session", encode(&bind).unwrap()).unwrap();
    let response: SessionProjectRes = decode(
        call(
            &host,
            "get_session_project",
            encode(&GetSessionProjectReq {
                session_id: "s1".to_owned(),
                explicit_only: false,
            })
            .unwrap(),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(response.project.unwrap().id, project_id);
    let assignments: ListSessionProjectsRes =
        decode(call(&host, "list_session_projects", Value::Null).unwrap()).unwrap();
    assert_eq!(assignments.assignments.get("s1"), Some(&project_id));
}

#[test]
fn intercept_system_prompt_injects_stable_project_without_git_state() {
    let host = FakeHost::new();
    let info = add(&host, "/work/nacho", Some("Nacho"));
    let project_id = info["id"].as_str().unwrap().to_owned();
    let bind = ProjectSessionReq {
        session_id: "s-prompt".to_owned(),
        project_id,
    };
    call(&host, "bind_session", encode(&bind).unwrap()).unwrap();
    let payload = json!({
        "session_id": "s-prompt",
        "base": "Base prompt.",
        "sections": []
    });
    let updated = block_on(api::intercept_system_prompt(&host, payload)).unwrap();
    let sections = updated["sections"].as_array().unwrap();
    assert_eq!(sections.len(), 1);
    let content = sections[0]["content"].as_str().unwrap();
    assert!(content.contains("Active project: Nacho at /work/nacho."));
    assert!(!content.contains("Git branch"));
}

#[test]
fn get_session_project_falls_back_to_active() {
    let host = FakeHost::new();
    block_on(api::mount(&host)).unwrap();
    let response: SessionProjectRes = decode(
        call(
            &host,
            "get_session_project",
            encode(&GetSessionProjectReq {
                session_id: "unknown".to_owned(),
                explicit_only: false,
            })
            .unwrap(),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(response.project.unwrap().root_path, "/work/nacho");
}

fn explicit_session_project(host: &FakeHost, session_id: &str) -> SessionProjectRes {
    decode(
        call(
            host,
            "get_session_project",
            encode(&GetSessionProjectReq {
                session_id: session_id.to_owned(),
                explicit_only: true,
            })
            .unwrap(),
        )
        .unwrap(),
    )
    .unwrap()
}

#[test]
fn explicit_only_returns_bound_or_worktree_and_skips_unrelated_active() {
    let host = FakeHost::new();
    let proj_a = add(&host, "/work/alpha", Some("Alpha"));
    let proj_b = add(&host, "/work/beta", Some("Beta"));
    let id_a = proj_a["id"].as_str().unwrap().to_owned();
    let id_b = proj_b["id"].as_str().unwrap().to_owned();
    call(
        &host,
        "select",
        encode(&SelectProjectReq { project_id: id_a }).unwrap(),
    )
    .unwrap();
    call(
        &host,
        "bind_session",
        encode(&ProjectSessionReq {
            session_id: "s-bound".to_owned(),
            project_id: id_b.clone(),
        })
        .unwrap(),
    )
    .unwrap();
    call(
        &host,
        "set_session_root",
        json!({ "session_id": "s-wt", "root_path": "/work/wt-only" }),
    )
    .unwrap();

    assert!(explicit_session_project(&host, "s-unbound").project.is_none());
    assert_eq!(
        explicit_session_project(&host, "s-bound").project.unwrap().id,
        id_b
    );
    assert_eq!(
        explicit_session_project(&host, "s-wt")
            .project
            .unwrap()
            .root_path,
        "/work/wt-only"
    );
}

#[test]
fn project_info_is_enriched_with_git_status() {
    let host = FakeHost::new();
    let projects = list(&host);
    let project = &projects.projects[0];
    assert_eq!(project.git_branch.as_deref(), Some("main"));
    assert_eq!(project.changed_count, 1);
}

#[test]
fn absent_git_service_is_best_effort() {
    let mut host = FakeHost::new();
    host.git = false;
    let projects = list(&host);
    let project = &projects.projects[0];
    assert_eq!(project.git_branch, None);
    assert_eq!(project.changed_count, 0);
}

#[test]
fn read_and_list_forward_to_local_fs() {
    let host = FakeHost::new();
    block_on(api::mount(&host)).unwrap();
    let response: LocalFsReadRes =
        decode(call(&host, "read_file", json!({"path": "src/lib.rs"})).unwrap()).unwrap();
    assert_eq!(response.content, "contents");
    let listing: LocalFsListRes =
        decode(call(&host, "list_files", json!({"path": "src"})).unwrap()).unwrap();
    assert!(listing.entries.is_empty());
}

#[test]
fn ui_actions_cover_project_lifecycle() {
    let host = FakeHost::new();
    let add = UiActionReq {
        surface_id: "sidebar".to_owned(),
        plugin_id: ID.to_owned(),
        service: services::PROJECTS.to_owned(),
        action_id: "add_project".to_owned(),
        payload: json!({"path": "/work/two", "name": "Two"}),
    };
    let response = call(&host, "ui_action", encode(&add).unwrap()).unwrap();
    assert_eq!(response["ok"], true);
    let project_id = response["data"]["id"].as_str().unwrap().to_owned();
    let select = UiActionReq {
        action_id: "select_project".to_owned(),
        payload: json!({"project_id": project_id}),
        ..add.clone()
    };
    let response = call(&host, "ui_action", encode(&select).unwrap()).unwrap();
    assert_eq!(response["ok"], true);
    let remove = UiActionReq {
        action_id: "remove_project".to_owned(),
        payload: json!({"project_id": project_id}),
        ..select
    };
    let response = call(&host, "ui_action", encode(&remove).unwrap()).unwrap();
    assert_eq!(response["ok"], true);
    assert_eq!(list(&host).projects.len(), 1);
}

#[test]
fn ui_action_reports_unknown_action() {
    let host = FakeHost::new();
    let request = UiActionReq {
        surface_id: "sidebar".to_owned(),
        plugin_id: ID.to_owned(),
        service: services::PROJECTS.to_owned(),
        action_id: "explode".to_owned(),
        payload: Value::Null,
    };
    let response = call(&host, "ui_action", encode(&request).unwrap()).unwrap();
    assert_eq!(response["ok"], false);
}

#[test]
fn unknown_method_is_rejected() {
    let host = FakeHost::new();
    let error = call(&host, "missing", Value::Null).expect_err("error");
    assert_eq!(error.code, "unknown_method");
}
