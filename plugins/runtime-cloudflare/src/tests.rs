#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::sync::Mutex;

use nacho_contracts::agent::TurnRes;
use nacho_contracts::projects::{
    ListProjectsRes, ListSessionProjectsRes, LocalFileEntry, LocalFsListRes, LocalFsReadRes,
    ProjectInfo, SessionProjectRes, ShellRunReq,
};
use nacho_contracts::runtime::{RegisterRuntimeReq, RuntimeReadiness, SetDefaultRuntimeReq};
use nacho_contracts::services;
use nacho_contracts::storage::{KvDeleteReq, KvGetReq, KvPutReq};
use nacho_contracts::topics;
use nacho_contracts::ui::UiActionRes;
use serde_json::{Value, json};

use crate::api::{self, CloudflareConfig};
use crate::host::{Host, HostError, HostFuture};
use crate::manifest::{COMPUTE_SERVICE, ID, RUNTIME_ID, SERVICE};
use crate::native::RuntimeCloudflareNativePlugin;
use crate::provision;

#[derive(Default)]
struct FakeHost {
    store: Mutex<BTreeMap<(String, String), Value>>,
    calls: Mutex<Vec<String>>,
    emitted: Mutex<Vec<String>>,
    registered: Mutex<Vec<Value>>,
    compute_registered: Mutex<Vec<Value>>,
    compute_unregistered: Mutex<Vec<String>>,
    session_pins: Mutex<BTreeMap<String, Value>>,
    fail_compute_read: Mutex<bool>,
    shell_responses: Mutex<VecDeque<Value>>,
    shell_requests: Mutex<Vec<ShellRunReq>>,
    http: Mutex<Option<Value>>,
    http_responses: Mutex<VecDeque<Value>>,
    http_requests: Mutex<Vec<Value>>,
    appended_events: Mutex<Vec<Value>>,
    projects: Mutex<Vec<ProjectInfo>>,
    session_projects: Mutex<BTreeMap<String, String>>,
    local_files: Mutex<BTreeMap<String, String>>,
}

impl FakeHost {
    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match (service, method) {
            (services::STORAGE, "kv_get") => self.kv_get(input),
            (services::STORAGE, "kv_put") => self.kv_put(input),
            (services::STORAGE, "kv_delete") => self.kv_delete(input),
            (services::SESSION, "append_event") => {
                self.appended_events
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .push(input);
                Ok(Value::Null)
            }
            (services::RUNTIMES, "register") => self.register(input),
            (services::RUNTIMES, "set_default") => self.set_default(input),
            (services::RUNTIMES, "list") => Ok(self.runtimes_list()),
            (services::COMPUTE, "register") => {
                self.compute_registered
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .push(input);
                Ok(Value::Null)
            }
            (services::COMPUTE, "unregister") => {
                if let Some(id) = input.get("id").and_then(Value::as_str) {
                    self.compute_unregistered
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .push(id.to_owned());
                }
                Ok(Value::Null)
            }
            (services::COMPUTE, "get_session_compute") => self.get_session_compute(input),
            (services::PROJECTS, "list_session_projects") => self.list_session_projects(),
            (services::PROJECTS, "get_session_project") => self.get_session_project(input),
            (services::PROJECTS, "list") => self.list_projects(),
            (services::FS_LOCAL, "list") => self.fs_local_list(),
            (services::FS_LOCAL, "read") => self.fs_local_read(input),
            (services::ACCOUNTS, "register") => Ok(Value::Null),
            (services::SHELL_LOCAL, "run") => self.shell_run(input),
            (services::HTTP, "request") => self.http_request(input),
            (services::HTTP, "request_stream") => self.http_stream(input),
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

    fn register(&self, input: Value) -> Result<Value, HostError> {
        self.registered
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(input);
        Ok(Value::Null)
    }

    fn set_default(&self, input: Value) -> Result<Value, HostError> {
        let request: SetDefaultRuntimeReq = decode(input)?;
        self.put_state("default", json!(request.runtime_id));
        Ok(Value::Null)
    }

    fn get_session_compute(&self, input: Value) -> Result<Value, HostError> {
        if *self
            .fail_compute_read
            .lock()
            .unwrap_or_else(|error| error.into_inner())
        {
            return Err(HostError::new("storage_error", "compute store unavailable"));
        }
        let session_id = input
            .get("session_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let pin = self
            .session_pins
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&session_id)
            .cloned();
        Ok(json!({
            "session_id": session_id,
            "override_provider_id": Value::Null,
            "pin": pin,
        }))
    }

    fn shell_run(&self, input: Value) -> Result<Value, HostError> {
        let request: ShellRunReq = decode(input)?;
        self.shell_requests
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(request);
        self.shell_responses
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .pop_front()
            .ok_or_else(|| HostError::new("missing", "missing shell response"))
    }

    fn list_session_projects(&self) -> Result<Value, HostError> {
        let assignments = self
            .session_projects
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        Ok(serde_json::to_value(ListSessionProjectsRes { assignments }).expect("assignments"))
    }

    fn get_session_project(&self, input: Value) -> Result<Value, HostError> {
        let session_id = input
            .get("session_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let explicit_only = input
            .get("explicit_only")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let projects = self
            .projects
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        let assigned_id = self
            .session_projects
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&session_id)
            .cloned();
        let project = assigned_id
            .and_then(|id| projects.iter().find(|p| p.id == id).cloned())
            .or_else(|| (!explicit_only).then(|| projects.first().cloned()).flatten());
        Ok(serde_json::to_value(SessionProjectRes {
            session_id,
            project,
        })
        .expect("session project"))
    }

    fn list_projects(&self) -> Result<Value, HostError> {
        let projects = self
            .projects
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        let active_project_id = projects.first().map(|p| p.id.clone());
        Ok(serde_json::to_value(ListProjectsRes {
            projects,
            active_project_id,
        })
        .expect("projects list"))
    }

    fn fs_local_list(&self) -> Result<Value, HostError> {
        let entries = self
            .local_files
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .map(|(path, content)| LocalFileEntry {
                path: path.clone(),
                is_dir: false,
                size_bytes: content.len() as u64,
            })
            .collect();
        Ok(serde_json::to_value(LocalFsListRes { entries }).expect("fs list"))
    }

    fn fs_local_read(&self, input: Value) -> Result<Value, HostError> {
        let path = input
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let content = self
            .local_files
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(path)
            .cloned()
            .ok_or_else(|| HostError::new("not_found", "missing file"))?;
        let total_lines = u32::try_from(content.lines().count()).unwrap_or(u32::MAX);
        Ok(serde_json::to_value(LocalFsReadRes {
            content,
            total_lines,
        })
        .expect("fs read"))
    }

    fn http_request(&self, input: Value) -> Result<Value, HostError> {
        self.http_requests
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(input);
        if let Some(next) = self
            .http_responses
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .pop_front()
        {
            return Ok(next);
        }
        take(&self.http)
    }

    fn http_stream(&self, input: Value) -> Result<Value, HostError> {
        if let Some(next) = self
            .http_responses
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .pop_front()
        {
            self.http_requests
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(input);
            return Ok(next);
        }
        Err(HostError::new("unknown", "unknown call"))
    }

    fn runtimes_list(&self) -> Value {
        let default = self
            .stored("service.runtimes", "default")
            .unwrap_or(json!("local"));
        let targets: Vec<Value> = self
            .registered()
            .iter()
            .map(|input| input["target"].clone())
            .collect();
        json!({
            "runtimes": targets,
            "default_runtime_id": default
        })
    }

    fn put_state(&self, key: &str, value: Value) {
        self.store
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(("service.runtimes".to_owned(), key.to_owned()), value);
    }

    fn stored(&self, namespace: &str, key: &str) -> Option<Value> {
        self.store
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&(namespace.to_owned(), key.to_owned()))
            .cloned()
    }

    fn config(&self) -> Option<CloudflareConfig> {
        self.stored("runtime_cf", "config")
            .and_then(|value| serde_json::from_value(value).ok())
    }

    fn default_runtime(&self) -> Option<String> {
        self.stored("service.runtimes", "default")
            .and_then(|value| serde_json::from_value(value).ok())
    }

    fn registered(&self) -> Vec<Value> {
        self.registered
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn last_registered(&self) -> RegisterRuntimeReq {
        let last = self.registered().pop().expect("registered");
        decode(last).expect("request")
    }

    fn shell_requests(&self) -> Vec<ShellRunReq> {
        self.shell_requests
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn http_requests(&self) -> Vec<Value> {
        self.http_requests
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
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

fn take(slot: &Mutex<Option<Value>>) -> Result<Value, HostError> {
    slot.lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone()
        .ok_or_else(|| HostError::new("missing", "missing canned response"))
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

fn worker_url() -> String {
    ["https:", "/", "/nacho.acct.workers.dev"].concat()
}

fn shell_ok(stdout: &str) -> Value {
    json!({
        "exit_code": 0,
        "stdout": stdout,
        "stderr": "",
        "timed_out": false
    })
}

fn shell_err(stderr: &str) -> Value {
    json!({
        "exit_code": 1,
        "stdout": "",
        "stderr": stderr,
        "timed_out": false
    })
}

fn config() -> CloudflareConfig {
    CloudflareConfig {
        account: "acct".to_owned(),
        worker_url: worker_url(),
        api_token: Some("tok-secret".to_owned()),
    }
}

fn with_config() -> FakeHost {
    let host = FakeHost::default();
    let value = serde_json::to_value(config()).expect("config");
    host.store
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(("runtime_cf".to_owned(), "config".to_owned()), value);
    host
}

fn with_shell(responses: Vec<Value>) -> FakeHost {
    FakeHost {
        shell_responses: Mutex::new(responses.into()),
        ..FakeHost::default()
    }
}

fn with_http(body: Value) -> FakeHost {
    let host = with_config();
    *host.http.lock().unwrap_or_else(|error| error.into_inner()) =
        Some(json!({ "status": 200, "headers": {}, "body": body.to_string() }));
    host
}

fn dispatch(host: &FakeHost, method: &str, input: Value) -> Result<Value, HostError> {
    block_on(api::dispatch(host, SERVICE, method, input))
}

fn ui_action(host: &FakeHost, action_id: &str) -> UiActionRes {
    let request = json!({
        "surface_id": "runtime",
        "plugin_id": ID,
        "service": SERVICE,
        "action_id": action_id,
        "payload": Value::Null,
    });
    let value = dispatch(host, "ui_action", request).expect("action");
    serde_json::from_value(value).expect("response")
}

fn run_input(session_id: &str) -> Value {
    json!({
        "session_id": session_id,
        "prompt": "push",
        "model_config": { "provider": "p", "model": "m" }
    })
}

fn turn_body(session_id: &str) -> Value {
    json!({
        "session_id": session_id,
        "turn_id": 5,
        "step": 1,
        "phase": { "phase": "completed", "answer": "ok" },
        "steps_executed": 1
    })
}

#[test]
fn mount_without_config_needs_auth() {
    let host = FakeHost::default();
    block_on(api::mount(&host)).expect("mount");
    let request = host.last_registered();
    assert_eq!(request.target.id, RUNTIME_ID);
    assert_eq!(request.target.plugin_id, ID);
    assert_eq!(request.target.service, SERVICE);
    assert_eq!(request.target.label, "Cloudflare");
    assert_eq!(request.target.icon, "cloud");
    assert_eq!(request.target.priority, 100);
    assert_eq!(request.target.readiness, RuntimeReadiness::NeedsAuth);
    assert_eq!(request.target.status_detail, None);
    assert_eq!(
        request.target.connect_action.as_deref(),
        Some("preview_deploy")
    );
    assert_eq!(
        request.target.disconnect_action.as_deref(),
        Some("sign_out")
    );
}

#[test]
fn mount_with_config_registers_ready() {
    let host = with_config();
    block_on(api::mount(&host)).expect("mount");
    let request = host.last_registered();
    assert_eq!(request.target.readiness, RuntimeReadiness::Ready);
    assert_eq!(
        request.target.status_detail,
        Some("Connected (acct)".to_owned())
    );
    assert!(request.target.inventory.is_some());
}

#[test]
fn preview_deploy_shows_consent_plan_and_cancel_clears_it() {
    let host = FakeHost::default();
    let res = ui_action(&host, "preview_deploy");
    assert!(res.ok);
    let target = host.last_registered().target;
    let plan = target.deploy_plan.expect("deploy plan");
    assert_eq!(plan.confirm_action, "confirm_deploy");
    assert_eq!(plan.resources.len(), 5);
    assert!(plan.resources.iter().any(|r| r.name == "nacho-storage"));
    assert!(!plan.cost_notes.is_empty());
    let cancel = ui_action(&host, "cancel_deploy");
    assert!(cancel.ok);
    assert!(host.last_registered().target.deploy_plan.is_none());
}

#[test]
fn refresh_deployments_filters_only_nacho_resources() {
    let list_table = "\
│ ID                                   │ NAME                           │ STATE │ LIVE INSTANCES │ LAST MODIFIED │
│ a03c7795-eb16-4e3e-ae58-c0a9f7e1007f │ nacho-host-cf-sandboxcontainer │ ready │ 1              │ 2026-11-29    │
│ 8ea3fe242d704a33808740d156bf8227     │ sbx-sandbox                    │ ready │ 3              │ 2026-10-30    │";
    let info_json = r#"{"version":4,"max_instances":10,"configuration":{"vcpu":2,"memory":"8GiB","disk":{"size":"16GB"}},"health":{"instances":{"active":1,"assigned":1,"healthy":4,"starting":0}}}"#;
    let instances_table = "\
│ INSTANCE │ NAME        │ STATE    │ LOCATION │ VERSION │ CREATED │
│ abc      │ thread-123  │ running  │ arn09    │ 4       │ 2026-11 │
│ def      │ thread-456  │ inactive │ -        │ -       │ 2026-11 │";
    let r2_list = "name:           bot-data\ncreation_date:  2026-01-01\n\nname:           nacho-storage\ncreation_date:  2026-11-29\n";
    let host = with_config();
    *host
        .shell_responses
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = vec![
        shell_ok(list_table),
        shell_ok(info_json),
        shell_ok(instances_table),
        shell_ok(r2_list),
    ]
    .into();
    let res = ui_action(&host, "refresh_deployments");
    assert!(res.ok);
    let inv = host.last_registered().target.inventory.expect("inventory");
    assert_eq!(inv.active_instances, 1);
    assert_eq!(inv.standby_instances, 4);
    assert_eq!(inv.total_instances, 2);
    assert!(inv.resources.iter().any(|r| r.name == "nacho-host-cf-sandboxcontainer"));
    assert!(inv.resources.iter().any(|r| r.name == "thread-123" && r.status == "running"));
    assert!(inv.resources.iter().any(|r| r.name == "nacho-storage"));
    assert!(!inv.resources.iter().any(|r| r.name == "bot-data"));
    assert!(!inv.resources.iter().any(|r| r.name == "sbx-sandbox"));
}

#[test]
fn skip_selects_local_runtime() {
    let host = FakeHost::default();
    let response = ui_action(&host, "skip");
    assert!(response.ok);
    assert_eq!(host.default_runtime(), Some("local".to_owned()));
    assert_eq!(host.emitted(), vec![topics::UI_UPDATED.to_owned()]);
}

#[test]
fn reset_onboarding_marks_needs_auth() {
    let host = with_config();
    let response = ui_action(&host, "reset_onboarding");
    assert!(response.ok);
    assert_eq!(host.last_registered().target.readiness, RuntimeReadiness::NeedsAuth);
    assert_eq!(host.emitted(), vec![topics::UI_UPDATED.to_owned()]);
}

#[test]
fn sign_in_provisions_via_shell_and_persists_config() {
    let token = "a".repeat(64);
    let host = with_shell(vec![
        shell_ok("You are logged in with an OAuth Token, associated with the email user@example.com."),
        shell_ok("plugins/runtime-cloudflare/worker"),
        shell_ok("Created bucket nacho-storage"),
        shell_ok(&format!("Published nacho-host-cf\n  {}", worker_url())),
        shell_ok(&token),
        shell_ok("Success! Uploaded secret NACHO_API_TOKEN"),
        shell_ok("│ user@example.com │ 1234 │"),
    ]);
    let response = ui_action(&host, "sign_in");
    assert!(response.ok);
    assert_eq!(response.message.as_deref(), Some("Connected to Cloudflare"));
    let saved = host.config().expect("saved config");
    assert_eq!(saved.worker_url, worker_url());
    assert_eq!(saved.api_token.as_deref(), Some(token.as_str()));
    assert_eq!(saved.account, "user@example.com");
    let request = host.last_registered();
    assert_eq!(request.target.readiness, RuntimeReadiness::Ready);
    assert_eq!(
        request.target.status_detail,
        Some("Connected (user@example.com)".to_owned())
    );
    let shell_calls = host.shell_requests();
    assert!(shell_calls[2].command.contains("nacho-storage"));
    assert!(shell_calls[2].command.contains("--expire-days 7"));
    assert!(shell_calls[2].command.contains("--expire-days 14"));
    assert_eq!(shell_calls[5].stdin.as_deref(), Some(token.as_str()));
    assert!(host.emitted().contains(&topics::UI_UPDATED.to_owned()));
    assert!(host.calls().contains(&"service.shell_local.run".to_owned()));
}

#[test]
fn sign_in_failure_marks_runtime_error() {
    let host = with_shell(vec![
        shell_err("not authenticated"),
        shell_err("[ERROR] denied"),
    ]);
    let response = ui_action(&host, "sign_in");
    assert!(!response.ok);
    assert_eq!(response.message.as_deref(), Some("denied"));
    let request = host.last_registered();
    assert_eq!(request.target.readiness, RuntimeReadiness::Error);
    assert_eq!(request.target.status_detail.as_deref(), Some("denied"));
    assert!(host.config().is_none());
}

#[test]
fn provisioning_failure_marks_runtime_error() {
    let host = with_shell(vec![
        shell_ok("│ acct │ 1234 │"),
        shell_ok("plugins/runtime-cloudflare/worker"),
        shell_ok("Created bucket nacho-storage"),
        shell_err("[ERROR] quota exceeded"),
    ]);
    let response = ui_action(&host, "sign_in");
    assert!(!response.ok);
    assert_eq!(response.message.as_deref(), Some("quota exceeded"));
    let request = host.last_registered();
    assert_eq!(request.target.readiness, RuntimeReadiness::Error);
    assert_eq!(
        request.target.status_detail.as_deref(),
        Some("quota exceeded")
    );
    assert!(host.config().is_none());
}

#[test]
fn sign_out_clears_config_and_resets_default() {
    let host = with_config();
    let response = ui_action(&host, "sign_out");
    assert!(response.ok);
    assert!(host.config().is_none());
    assert_eq!(host.default_runtime(), Some("local".to_owned()));
    assert_eq!(
        host.last_registered().target.readiness,
        RuntimeReadiness::NeedsAuth
    );
}

#[test]
fn extracts_workers_url_and_account_name() {
    let url = "Deployed to https://nacho-host-cf.demo.workers.dev/ successfully.";
    assert_eq!(
        provision::extract_workers_url(url).as_deref(),
        Some("https://nacho-host-cf.demo.workers.dev")
    );
    let table = "│ Account Name │ Account ID │\n│ ──────────── │ ────────── │\n│ Team Nacho   │ abc123     │";
    assert_eq!(
        provision::extract_account_name(table).as_deref(),
        Some("Team Nacho")
    );
}

#[test]
fn run_turn_without_config_requires_sign_in() {
    let host = FakeHost::default();
    let error = dispatch(&host, "run_turn", run_input("s1")).expect_err("error");
    assert_eq!(error.code, "cloudflare_unconfigured");
    assert_eq!(
        error.message,
        "Sign in with Cloudflare or switch this thread to This machine"
    );
}

#[test]
fn run_turn_posts_to_worker_and_parses_turn() {
    let host = with_http(turn_body("s9"));
    let value = dispatch(&host, "run_turn", run_input("s9")).expect("turn");
    let response: TurnRes = decode(value).expect("turn");
    assert_eq!(response.session_id, "s9");
    let requests = host.http_requests();
    let request = &requests[0];
    assert_eq!(request["method"], "POST");
    let expected = format!("{}/sessions/s9/turn", worker_url());
    assert_eq!(request["url"].as_str(), Some(expected.as_str()));
    assert_eq!(request["headers"]["content-type"], "application/json");
    assert!(request["body"].as_str().expect("body").contains("push"));
    assert!(host.emitted().contains(&topics::UI_UPDATED.to_owned()));
}

#[test]
fn cancel_turn_posts_to_the_worker_loop_service() {
    let host = with_http(Value::Null);
    let value = dispatch(&host, "cancel_turn", json!({ "session_id": "s5" })).expect("cancel");
    assert_eq!(value, Value::Null);
    let requests = host.http_requests();
    assert_eq!(requests[0]["method"], "POST");
    let expected = format!(
        "{}/sessions/s5/service/service.loop/cancel_turn",
        worker_url()
    );
    assert_eq!(requests[0]["url"].as_str(), Some(expected.as_str()));
    assert!(requests[0]["body"].as_str().expect("body").contains("s5"));
}

#[test]
fn cancel_turn_without_config_requires_sign_in() {
    let host = FakeHost::default();
    let error = dispatch(&host, "cancel_turn", json!({ "session_id": "s5" })).expect_err("error");
    assert_eq!(error.code, "cloudflare_unconfigured");
}

#[test]
fn resume_posts_to_resume_endpoint() {
    let host = with_http(turn_body("s2"));
    let input = json!({ "session_id": "s2", "step_budget": 3 });
    let value = dispatch(&host, "resume", input).expect("turn");
    let response: TurnRes = decode(value).expect("turn");
    assert_eq!(response.session_id, "s2");
    let requests = host.http_requests();
    let expected = format!("{}/sessions/s2/resume", worker_url());
    assert_eq!(requests[0]["url"].as_str(), Some(expected.as_str()));
}

#[test]
fn run_turn_auto_resumes_after_durable_object_reset() {
    let host = with_config();
    let reset_sse = format!(
        "data: {}\n\n",
        json!({
            "type": "error",
            "message": "plugin error [storage]: Error: Durable Object reset because its code was updated."
        })
    );
    let done_sse = format!(
        "data: {}\n\n",
        json!({
            "type": "done",
            "turn": turn_body("s-reset")
        })
    );
    *host
        .http_responses
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = vec![
        json!({ "status": 200, "headers": {}, "body": reset_sse }),
        json!({ "status": 200, "headers": {}, "body": "{\"events\":[]}" }),
        json!({ "status": 200, "headers": {}, "body": done_sse }),
        json!({ "status": 200, "headers": {}, "body": "{\"events\":[]}" }),
    ]
    .into();
    let value = dispatch(&host, "run_turn", run_input("s-reset")).expect("recovered turn");
    let response: TurnRes = decode(value).expect("turn");
    assert_eq!(response.session_id, "s-reset");
    let requests = host.http_requests();
    let urls: Vec<&str> = requests
        .iter()
        .filter_map(|req| req["url"].as_str())
        .collect();
    assert!(urls.iter().any(|url| url.ends_with("/sessions/s-reset/turn/stream")));
    assert!(urls.iter().any(|url| url.ends_with("/sessions/s-reset/resume/stream")));
}

#[test]
fn run_turn_persists_user_images_in_local_session_event() {
    let host = with_http(turn_body("s-img"));
    let input = json!({
        "session_id": "s-img",
        "prompt": "sorry! continue [Image: image.png; ref=img_1]",
        "images": [{
            "id": "img_1",
            "name": "image.png",
            "mime_type": "image/png",
            "size_bytes": 123,
            "data_base64": "AAAA"
        }],
        "model_config": { "provider": "p", "model": "m" }
    });
    let _ = dispatch(&host, "run_turn", input).expect("turn");
    let events = host
        .appended_events
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let user_msg = events
        .iter()
        .find(|ev| ev["kind"] == "user_message")
        .expect("user_message event");
    assert_eq!(user_msg["payload"]["images"][0]["id"], "img_1");
    assert_eq!(user_msg["payload"]["images"][0]["name"], "image.png");
    assert_eq!(user_msg["payload"]["images"][0]["data_base64"], "AAAA");
}

#[test]
fn native_manifest_matches_cloudflare_contract() {
    use nacho_kernel::PluginInstance;
    let plugin = RuntimeCloudflareNativePlugin::new();
    let manifest = plugin.describe();
    assert_eq!(manifest.id, ID);
    assert_eq!(
        manifest.provides,
        vec![SERVICE.to_owned(), COMPUTE_SERVICE.to_owned()]
    );
    assert_eq!(
        manifest.requires,
        vec![
            services::STORAGE.to_owned(),
            services::RUNTIMES.to_owned(),
            services::COMPUTE.to_owned(),
            services::HTTP.to_owned()
        ]
    );
}

#[path = "tests_auth.rs"]
mod tests_auth;

#[path = "tests_compute.rs"]
mod tests_compute;

#[cfg(not(target_arch = "wasm32"))]
#[path = "tests_stream_exec.rs"]
mod tests_stream_exec;

#[cfg(not(target_arch = "wasm32"))]
#[path = "tests_export_changes.rs"]
mod tests_export_changes;

#[path = "tests_hydrate_repo.rs"]
mod tests_hydrate_repo;

#[cfg(not(target_arch = "wasm32"))]
#[path = "tests_import_file.rs"]
mod tests_import_file;
