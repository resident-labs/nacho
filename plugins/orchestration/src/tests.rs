#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Mutex;

use nacho_contracts::agent::{LoopPhase, RunTurnReq, TurnRes};
use nacho_contracts::orchestration::{
    DelegateTaskReq, LaunchThreadReq, ReadThreadReq, SendThreadReq, TaskCancelReq, TaskMode,
    TaskRole, TaskStatusReq, ThreadSendMode, WaitThreadReq, WorkState, WorkspaceIsolation,
};
use nacho_contracts::services;
use nacho_contracts::session::{
    CreateChildSessionReq, CreateSessionReq, GetEventsReq, GetEventsRes, GetSessionReq,
    ListSessionsRes, SessionEvent, SessionKind, SessionMeta,
};
use nacho_contracts::storage::{KvEntry, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq};
use nacho_contracts::tools::{InvokeToolReq, TurnStatusRes};
use serde_json::{Value, json};

use crate::api;
use crate::host::{Host, HostError, HostFuture};

mod remote;

#[derive(Default)]
struct FakeHost {
    kv: Mutex<BTreeMap<(String, String), Value>>,
    sessions: Mutex<BTreeMap<String, SessionMeta>>,
    events: Mutex<BTreeMap<String, Vec<SessionEvent>>>,
    checkpoints: Mutex<BTreeMap<String, Value>>,
    providers_unready: Mutex<bool>,
    registered_tools: Mutex<Vec<String>>,
    cancelled: Mutex<Vec<String>>,
    running_sessions: Mutex<Vec<String>>,
    remote_running: Mutex<Option<Vec<String>>>,
    remote_cancelled: Mutex<Vec<String>>,
}

impl FakeHost {
    fn handle_storage(&self, method: &str, input: Value) -> Result<Value, HostError> {
        match method {
            "kv_get" => {
                let req: KvGetReq = serde_json::from_value(input).unwrap();
                let value = self.kv.lock().unwrap().get(&(req.namespace, req.key)).cloned();
                Ok(serde_json::to_value(KvGetRes { value }).unwrap())
            }
            "kv_put" => {
                let req: KvPutReq = serde_json::from_value(input).unwrap();
                self.kv
                    .lock()
                    .unwrap()
                    .insert((req.namespace, req.key), req.value);
                Ok(Value::Null)
            }
            "kv_list" => {
                let req: KvListReq = serde_json::from_value(input).unwrap();
                let entries = self
                    .kv
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|((ns, key), _)| ns == &req.namespace && key.starts_with(&req.prefix))
                    .map(|((_, key), value)| KvEntry {
                        key: key.clone(),
                        value: value.clone(),
                    })
                    .collect();
                Ok(serde_json::to_value(KvListRes { entries }).unwrap())
            }
            _ => Err(HostError::new("unknown_method", method)),
        }
    }

    fn handle_session(&self, method: &str, input: Value) -> Result<Value, HostError> {
        match method {
            "create_session" => {
                let req: CreateSessionReq = serde_json::from_value(input).unwrap();
                let meta = SessionMeta {
                    id: req.id.clone(),
                    title: req.title,
                    parent_session_id: None,
                    forked_from_seq: None,
                    kind: SessionKind::Thread,
                };
                self.sessions.lock().unwrap().insert(req.id, meta.clone());
                Ok(serde_json::to_value(meta).unwrap())
            }
            "create_child_session" => {
                let req: CreateChildSessionReq = serde_json::from_value(input).unwrap();
                let meta = SessionMeta {
                    id: req.id.clone(),
                    title: req.title,
                    parent_session_id: Some(req.parent_session_id),
                    forked_from_seq: None,
                    kind: SessionKind::Subagent,
                };
                self.sessions.lock().unwrap().insert(req.id, meta.clone());
                Ok(serde_json::to_value(meta).unwrap())
            }
            "get_session" => {
                let req: GetSessionReq = serde_json::from_value(input).unwrap();
                let meta = self
                    .sessions
                    .lock()
                    .unwrap()
                    .get(&req.id)
                    .cloned()
                    .ok_or_else(|| {
                        HostError::new("not_found", format!("session '{}' not found", req.id))
                    })?;
                Ok(serde_json::to_value(meta).unwrap())
            }
            "list_sessions" => {
                let sessions = self.sessions.lock().unwrap().values().cloned().collect();
                Ok(serde_json::to_value(ListSessionsRes { sessions }).unwrap())
            }
            "get_events" => {
                let req: GetEventsReq = serde_json::from_value(input).unwrap();
                let events = self
                    .events
                    .lock()
                    .unwrap()
                    .get(&req.session_id)
                    .cloned()
                    .unwrap_or_default();
                Ok(serde_json::to_value(GetEventsRes { events }).unwrap())
            }
            "get_checkpoint" => {
                let sid = input["session_id"].as_str().unwrap_or_default();
                let checkpoint = self.checkpoints.lock().unwrap().get(sid).cloned();
                Ok(json!({ "checkpoint": checkpoint }))
            }
            _ => Err(HostError::new("unknown_method", method)),
        }
    }

    fn handle_remote(&self, method: &str, input: &Value) -> Result<Value, HostError> {
        let sid = input["session_id"].as_str().unwrap_or_default().to_owned();
        match method {
            "turn_status" => {
                let running = self
                    .remote_running
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|sessions| sessions.contains(&sid));
                Ok(json!({ "session_id": sid, "running": running, "step": 0 }))
            }
            "cancel_turn" => {
                self.remote_cancelled.lock().unwrap().push(sid);
                Ok(Value::Null)
            }
            _ => Err(HostError::new("unknown_method", method)),
        }
    }

    fn handle_loop(&self, method: &str, input: Value) -> Result<Value, HostError> {
        match method {
            "run_turn" => {
                let req: RunTurnReq = serde_json::from_value(input).unwrap();
                let answer = format!("Handled: {}", req.prompt.lines().last().unwrap_or(""));
                let mut map = self.events.lock().unwrap();
                let list = map.entry(req.session_id.clone()).or_default();
                let seq = list.len() as u64 + 1;
                list.push(SessionEvent {
                    seq,
                    session_id: req.session_id.clone(),
                    kind: "assistant_message".to_owned(),
                    payload: json!({ "role": "assistant", "content": &answer }),
                });
                let res = TurnRes {
                    session_id: req.session_id,
                    turn_id: 1,
                    step: 1,
                    steps_executed: 1,
                    phase: LoopPhase::Completed { answer },
                };
                Ok(serde_json::to_value(res).unwrap())
            }
            "turn_status" => {
                let session_id = input["session_id"].as_str().unwrap_or_default().to_owned();
                let running = self.running_sessions.lock().unwrap().contains(&session_id);
                Ok(serde_json::to_value(TurnStatusRes {
                    session_id,
                    running,
                    step: 0,
                    detail: None,
                })
                .unwrap())
            }
            "cancel_turn" => {
                if let Some(id) = input["session_id"].as_str() {
                    self.cancelled.lock().unwrap().push(id.to_owned());
                }
                Ok(Value::Null)
            }
            _ => Err(HostError::new("unknown_method", method)),
        }
    }
}

impl Host for FakeHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        let out = match service {
            services::STORAGE => self.handle_storage(method, input),
            services::SESSION => self.handle_session(method, input),
            services::LOOP => self.handle_loop(method, input),
            services::PROVIDERS if method == "resolve_model" && *self.providers_unready.lock().unwrap() => {
                Ok(json!({
                    "config": { "provider": "", "model": "" },
                    "provider_label": "",
                    "ready": false
                }))
            }
            services::RUNTIMES if self.remote_running.lock().unwrap().is_some() => {
                self.handle_remote(method, &input)
            }
            services::TOOLS if method == "register_tool" => {
                if let Some(name) = input["def"]["name"].as_str() {
                    self.registered_tools.lock().unwrap().push(name.to_owned());
                }
                Ok(Value::Null)
            }
            services::TOOLS if method == "unregister_plugin" => {
                self.registered_tools.lock().unwrap().clear();
                Ok(Value::Null)
            }
            _ => Err(HostError::new("service_not_found", format!("not found: {service}"))),
        };
        Box::pin(async move { out })
    }

    fn emit<'a>(&'a self, _topic: &'a str, _data: Value) -> HostFuture<'a, Result<(), HostError>> {
        Box::pin(async { Ok(()) })
    }
}

fn run<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(future)
}

#[test]
fn mount_registers_all_eight_tools_and_unmount_clears_them() {
    let host = FakeHost::default();
    run(api::mount(&host)).unwrap();
    let tools = host.registered_tools.lock().unwrap().clone();
    assert_eq!(tools.len(), 8);
    assert!(tools.contains(&"delegate_task".to_owned()));
    assert!(tools.contains(&"launch_thread".to_owned()));
    assert!(tools.contains(&"send_to_thread".to_owned()));
    run(api::unmount(&host)).unwrap();
    assert!(host.registered_tools.lock().unwrap().is_empty());
}

#[test]
fn delegate_task_creates_child_session_and_returns_summary() {
    let host = FakeHost::default();
    let req = DelegateTaskReq {
        parent_session_id: "root-1".to_owned(),
        task: "Audit crate dependencies".to_owned(),
        title: Some("Dep audit".to_owned()),
        role: TaskRole::Review,
        mode: TaskMode::Wait,
        isolation: WorkspaceIsolation::Shared,
        provider_id: None,
        model: None,
        runtime_id: None,
    };
    let out = run(api::dispatch(
        &host,
        services::ORCHESTRATION,
        "delegate_task",
        serde_json::to_value(req).unwrap(),
    ))
    .unwrap();
    let res: nacho_contracts::orchestration::DelegateTaskRes = serde_json::from_value(out).unwrap();
    assert_eq!(res.task.work_state, WorkState::ResultAvailable);
    assert_eq!(res.task.depth, 1);
    assert!(res.task.summary.unwrap().contains("Audit crate dependencies"));
    let child = host
        .sessions
        .lock()
        .unwrap()
        .get(&res.task.child_session_id)
        .cloned()
        .unwrap();
    assert_eq!(child.parent_session_id.as_deref(), Some("root-1"));
}

fn sample_task(
    task_id: &str,
    parent_session_id: &str,
    child_session_id: &str,
    depth: u32,
) -> nacho_contracts::orchestration::DelegatedTask {
    nacho_contracts::orchestration::DelegatedTask {
        task_id: task_id.to_owned(),
        parent_session_id: parent_session_id.to_owned(),
        child_session_id: child_session_id.to_owned(),
        title: task_id.to_owned(),
        role: TaskRole::Implementation,
        task: "Do work".to_owned(),
        depth,
        work_state: WorkState::Working,
        summary: None,
        error: None,
        provider_id: None,
        model: None,
        runtime_id: None,
        isolation: WorkspaceIsolation::Shared,
        worktree_path: None,
        worktree_branch: None,
        delivered: false,
        created_seq: u64::from(depth),
        updated_seq: u64::from(depth),
    }
}

fn call_orch<T: serde::de::DeserializeOwned>(host: &FakeHost, method: &str, body: Value) -> T {
    let out = run(api::dispatch(host, services::ORCHESTRATION, method, body)).unwrap();
    serde_json::from_value(out).unwrap()
}

#[test]
fn recursive_cancel_stops_parent_and_descendant_tasks() {
    let host = FakeHost::default();
    run(crate::store::save_task(&host, &sample_task("task-1", "root", "sub-1", 1))).unwrap();
    run(crate::store::save_task(&host, &sample_task("task-2", "sub-1", "sub-2", 2))).unwrap();
    let cancelled: nacho_contracts::orchestration::TaskCancelRes = call_orch(
        &host,
        "task_cancel",
        serde_json::to_value(TaskCancelReq {
            task_id: "task-1".to_owned(),
            reason: Some("Stop".to_owned()),
        })
        .unwrap(),
    );
    assert_eq!(cancelled.task.work_state, WorkState::Cancelled);
    assert_eq!(cancelled.cancelled_descendants, 1);
    let child_status: nacho_contracts::orchestration::TaskStatusRes = call_orch(
        &host,
        "task_status",
        serde_json::to_value(TaskStatusReq {
            task_id: "task-2".to_owned(),
        })
        .unwrap(),
    );
    assert_eq!(child_status.task.work_state, WorkState::Cancelled);
}

#[test]
fn top_level_thread_launch_send_read_and_wait_work_end_to_end() {
    let host = FakeHost::default();
    let launched: nacho_contracts::orchestration::LaunchThreadRes = call_orch(
        &host,
        "launch_thread",
        serde_json::to_value(LaunchThreadReq {
            title: "Refactor auth".to_owned(),
            caller_session_id: None,
            message: Some("Start plan".to_owned()),
            provider_id: None,
            model: None,
            runtime_id: None,
            project_id: None,
            mode: TaskMode::Wait,
        })
        .unwrap(),
    );
    assert!(launched.started);
    let sent: nacho_contracts::orchestration::SendThreadRes = call_orch(
        &host,
        "send_to_thread",
        serde_json::to_value(SendThreadReq {
            thread_id: launched.session.id.clone(),
            message: "Proceed to step 2".to_owned(),
            mode: ThreadSendMode::Auto,
            wait: true,
        })
        .unwrap(),
    );
    assert!(sent.dispatched);
    let read: nacho_contracts::orchestration::ReadThreadRes = call_orch(
        &host,
        "read_thread",
        serde_json::to_value(ReadThreadReq {
            thread_id: launched.session.id.clone(),
            after_seq: 0,
            limit: Some(10),
        })
        .unwrap(),
    );
    assert_eq!(read.events.len(), 2);
    let waited: nacho_contracts::orchestration::WaitThreadRes = call_orch(
        &host,
        "wait_thread",
        serde_json::to_value(WaitThreadReq {
            thread_id: launched.session.id,
            until_delegated_work_settled: true,
            timeout_ms: Some(100),
        })
        .unwrap(),
    );
    assert!(waited.settled);
    assert!(waited.summary.unwrap().contains("Proceed to step 2"));
}

#[test]
fn invoke_tool_routes_delegate_task_cleanly() {
    let host = FakeHost::default();
    let req = InvokeToolReq {
        session_id: "sess-a".to_owned(),
        tool_name: "delegate_task".to_owned(),
        arguments: json!({
            "task": "Write unit tests",
            "role": "test",
            "mode": "wait"
        }),
    };
    let out = run(api::dispatch(
        &host,
        services::ORCHESTRATION,
        "invoke_tool",
        serde_json::to_value(req).unwrap(),
    ))
    .unwrap();
    let res: nacho_contracts::tools::InvokeToolRes = serde_json::from_value(out).unwrap();
    assert!(res.ok);
    assert!(res.summary.contains("test"));
}

#[test]
fn unready_providers_inherits_caller_checkpoint_for_delegate_and_launch() {
    let host = FakeHost::default();
    *host.providers_unready.lock().unwrap() = true;
    let checkpoint = nacho_contracts::agent::LoopCheckpoint {
        session_id: "cf-parent".to_owned(),
        turn_id: 1,
        step: 1,
        max_steps: 32,
        phase: LoopPhase::PendingModel,
        model_config: nacho_contracts::llm::ModelConfig {
            provider: "anthropic".to_owned(),
            model: "claude-sonnet-4".to_owned(),
            base_url: None,
            api_key: Some("sk-remote".to_owned()),
            max_tokens: None,
            reasoning_effort: None,
        },
        messages: Vec::new(),
        supports_vision: None,
        context_window: None,
        prompt_usage: None,
    };
    host.checkpoints
        .lock()
        .unwrap()
        .insert("cf-parent".to_owned(), serde_json::to_value(checkpoint).unwrap());
    let del: nacho_contracts::tools::InvokeToolRes = call_orch(
        &host,
        "invoke_tool",
        serde_json::to_value(InvokeToolReq {
            session_id: "cf-parent".to_owned(),
            tool_name: "delegate_task".to_owned(),
            arguments: json!({ "task": "Say hi", "mode": "wait" }),
        })
        .unwrap(),
    );
    assert!(del.ok);
    let launched: nacho_contracts::tools::InvokeToolRes = call_orch(
        &host,
        "invoke_tool",
        serde_json::to_value(InvokeToolReq {
            session_id: "cf-parent".to_owned(),
            tool_name: "launch_thread".to_owned(),
            arguments: json!({ "title": "Peer", "message": "Hi", "mode": "wait" }),
        })
        .unwrap(),
    );
    assert!(launched.ok);
}

#[test]
fn send_to_finished_subagent_refreshes_task_status_and_list_threads_hides_subagents_by_default() {
    let host = FakeHost::default();
    let del: nacho_contracts::orchestration::DelegateTaskRes = call_orch(
        &host,
        "delegate_task",
        serde_json::to_value(DelegateTaskReq {
            parent_session_id: "root-2".to_owned(),
            task: "Initial work".to_owned(),
            title: Some("Worker".to_owned()),
            role: TaskRole::Research,
            mode: TaskMode::Wait,
            isolation: WorkspaceIsolation::Shared,
            provider_id: None,
            model: None,
            runtime_id: None,
        })
        .unwrap(),
    );
    let _: nacho_contracts::orchestration::SendThreadRes = call_orch(
        &host,
        "send_to_thread",
        serde_json::to_value(SendThreadReq {
            thread_id: del.task.child_session_id.clone(),
            message: "Follow-up summary".to_owned(),
            mode: ThreadSendMode::Auto,
            wait: true,
        })
        .unwrap(),
    );
    let status: nacho_contracts::orchestration::TaskStatusRes = call_orch(
        &host,
        "task_status",
        serde_json::to_value(TaskStatusReq {
            task_id: del.task.task_id,
        })
        .unwrap(),
    );
    assert!(status.task.summary.unwrap().contains("Follow-up summary"));
    let listed_default: Value = call_orch(&host, "list_threads", json!({}));
    assert_eq!(listed_default["threads"].as_array().unwrap().len(), 0);
    let listed_all: Value = call_orch(&host, "list_threads", json!({ "include_subagents": true }));
    assert_eq!(listed_all["threads"].as_array().unwrap().len(), 1);
}
