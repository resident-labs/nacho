#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Mutex;

use nacho_contracts::agent::{LoopPhase, RunTurnReq, TurnRes};
use nacho_contracts::services;
use nacho_contracts::session::{CreateChildSessionReq, SessionKind, SessionMeta};
use nacho_contracts::storage::{
    KvEntry, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq, LogAppendReq, LogAppendRes,
    LogEntry, LogReadReq, LogReadRes,
};
use nacho_contracts::swarm::{
    SwarmAddReq, SwarmAddRes, SwarmKillReq, SwarmKillRes, SwarmMemberState, SwarmPostReq,
    SwarmPostRes, SwarmReadReq, SwarmReadRes, SwarmStatusReq, SwarmStatusRes, SwarmTitleReq,
};
use serde_json::Value;

use crate::api;
use crate::board;
use crate::host::{Host, HostError, HostFuture};

mod remote;

#[derive(Default)]
struct FakeHost {
    kv: Mutex<BTreeMap<(String, String), Value>>,
    logs: Mutex<BTreeMap<String, Vec<LogEntry>>>,
    sessions: Mutex<BTreeMap<String, SessionMeta>>,
    checkpoints: Mutex<BTreeMap<String, Value>>,
    providers_unready: Mutex<bool>,
    registered_tools: Mutex<Vec<String>>,
    registered_commands: Mutex<Vec<String>>,
    turns_run: Mutex<Vec<String>>,
    running_sessions: Mutex<Vec<String>>,
    mid_turn_posts: Mutex<Vec<(String, String, String)>>,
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
            "log_append" => {
                let req: LogAppendReq = serde_json::from_value(input).unwrap();
                let mut logs = self.logs.lock().unwrap();
                let stream = logs.entry(req.stream).or_default();
                let seq = stream.len() as u64 + 1;
                stream.push(LogEntry {
                    seq,
                    data: req.data,
                });
                Ok(serde_json::to_value(LogAppendRes { seq }).unwrap())
            }
            "log_read" => {
                let req: LogReadReq = serde_json::from_value(input).unwrap();
                let entries = self
                    .logs
                    .lock()
                    .unwrap()
                    .get(&req.stream)
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|entry| entry.seq > req.after_seq)
                    .take(req.limit.unwrap_or(usize::MAX))
                    .collect();
                Ok(serde_json::to_value(LogReadRes { entries }).unwrap())
            }
            _ => Err(HostError::new("unknown_method", method)),
        }
    }

    fn handle_session(&self, method: &str, input: Value) -> Result<Value, HostError> {
        match method {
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
            "get_checkpoint" => {
                let sid = input["session_id"].as_str().unwrap_or_default();
                let checkpoint = self.checkpoints.lock().unwrap().get(sid).cloned();
                Ok(serde_json::json!({ "checkpoint": checkpoint }))
            }
            _ => Err(HostError::new("unknown_method", method)),
        }
    }

    fn handle_remote(&self, method: &str, input: Value) -> Result<Value, HostError> {
        let sid = input["session_id"].as_str().unwrap_or_default().to_owned();
        match method {
            "turn_status" => {
                let running = self
                    .remote_running
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|sessions| sessions.contains(&sid));
                Ok(serde_json::json!({ "session_id": sid, "running": running, "step": 0 }))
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
                self.turns_run.lock().unwrap().push(req.session_id.clone());
                let pending = {
                    let mut queue = self.mid_turn_posts.lock().unwrap();
                    queue
                        .iter()
                        .position(|(sid, _, _)| sid == &req.session_id)
                        .map(|pos| queue.remove(pos))
                };
                if let Some((_, board_id, body)) = pending {
                    let stream = format!("swarm:{board_id}");
                    let mut logs = self.logs.lock().unwrap();
                    let entries = logs.entry(stream).or_default();
                    let seq = entries.len() as u64 + 1;
                    let mentions = board::parse_mentions(&body);
                    entries.push(LogEntry {
                        seq,
                        data: serde_json::json!({
                            "board_id": board_id,
                            "author": "peer",
                            "body": body,
                            "mentions": mentions,
                        }),
                    });
                }
                let answer = format!("Private reply from {}", req.session_id);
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
                let sid = input["session_id"].as_str().unwrap_or_default();
                let running = self
                    .running_sessions
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|item| item == sid);
                Ok(serde_json::json!({ "session_id": sid, "running": running, "step": 0 }))
            }
            "cancel_turn" => Ok(Value::Null),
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
                Ok(serde_json::json!({
                    "config": { "provider": "", "model": "" },
                    "provider_label": "",
                    "ready": false
                }))
            }
            services::RUNTIMES if self.remote_running.lock().unwrap().is_some() => {
                self.handle_remote(method, input)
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
            services::COMMANDS if method == "register_command" => {
                if let Some(name) = input["def"]["name"].as_str() {
                    self.registered_commands
                        .lock()
                        .unwrap()
                        .push(name.to_owned());
                }
                Ok(Value::Null)
            }
            services::COMMANDS if method == "unregister_plugin" => {
                self.registered_commands.lock().unwrap().clear();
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

mod commands;

#[test]
fn parse_mentions_extracts_unique_lowercase_handles() {
    let parsed = board::parse_mentions("Hey @Backend_1 and @ALL, check with @backend_1 + @qa-2!");
    assert_eq!(parsed, vec!["backend_1", "all", "qa-2"]);
}

#[test]
fn mount_registers_six_swarm_tools() {
    let host = FakeHost::default();
    run(api::mount(&host)).unwrap();
    let tools = host.registered_tools.lock().unwrap().clone();
    assert_eq!(tools.len(), 6);
    assert!(tools.contains(&"swarm_add".to_owned()));
    assert!(tools.contains(&"swarm_post".to_owned()));
    run(api::unmount(&host)).unwrap();
    assert!(host.registered_tools.lock().unwrap().is_empty());
}

fn call_swarm<T: serde::de::DeserializeOwned>(host: &FakeHost, method: &str, body: Value) -> T {
    let out = run(api::dispatch(host, services::SWARM, method, body)).unwrap();
    serde_json::from_value(out).unwrap()
}

fn setup_sharded_board(host: &FakeHost) -> SwarmAddRes {
    let _: nacho_contracts::swarm::SwarmBoard = call_swarm(
        host,
        "title",
        serde_json::to_value(SwarmTitleReq {
            session_id: "coord-1".to_owned(),
            title: "Build Auth".to_owned(),
        })
        .unwrap(),
    );
    call_swarm(
        host,
        "add",
        serde_json::to_value(SwarmAddReq {
            session_id: "coord-1".to_owned(),
            name: "dev".to_owned(),
            brief: "Implement slice".to_owned(),
            n: None,
            tasks: vec!["login".to_owned(), "tokens".to_owned()],
            provider_id: None,
            model: None,
            runtime_id: None,
        })
        .unwrap(),
    )
}

#[test]
fn swarm_sharded_add_group_mentions_and_explicit_posting_only() {
    let host = FakeHost::default();
    let added = setup_sharded_board(&host);
    assert_eq!(added.spawned.len(), 2);
    assert_eq!(added.spawned[0].name, "dev-1");
    assert_eq!(added.spawned[1].name, "dev-2");
    let post: SwarmPostRes = call_swarm(
        &host,
        "post",
        serde_json::to_value(SwarmPostReq {
            session_id: Some("coord-1".to_owned()),
            board_id: None,
            author: None,
            body: "@dev please sync (prose @mentions and user@example.com ignored)".to_owned(),
        })
        .unwrap(),
    );
    assert_eq!(post.message.mentions, vec!["dev"]);
    assert_eq!(post.woken, vec!["dev-1", "dev-2"]);
    let read: SwarmReadRes = call_swarm(
        &host,
        "read",
        serde_json::to_value(SwarmReadReq {
            session_id: Some("coord-1".to_owned()),
            board_id: None,
            after_seq: 0,
            limit: Some(50),
            advance_cursor: false,
        })
        .unwrap(),
    );
    assert_eq!(read.messages.len(), 3);
    assert!(read.messages.iter().all(|m| !m.body.contains("Private reply")));
}

fn read_coord_member(host: &FakeHost, advance_cursor: bool) -> nacho_contracts::swarm::SwarmMember {
    let res: SwarmReadRes = call_swarm(
        host,
        "read",
        serde_json::to_value(SwarmReadReq {
            session_id: Some("coord-1".to_owned()),
            board_id: None,
            after_seq: 0,
            limit: Some(50),
            advance_cursor,
        })
        .unwrap(),
    );
    res.board
        .unwrap()
        .members
        .into_iter()
        .find(|m| m.is_coordinator)
        .unwrap()
}

#[test]
fn advance_cursor_updates_member_read_seq_and_mid_turn_mentions_rewake() {
    let host = FakeHost::default();
    let added = setup_sharded_board(&host);
    let dev1_sid = added.spawned[0].session_id.clone();
    let initial_turns = host.turns_run.lock().unwrap().len();
    host.mid_turn_posts.lock().unwrap().push((
        dev1_sid.clone(),
        added.board_id.clone(),
        "@dev-1 urgent follow-up while working".to_owned(),
    ));
    let _: SwarmPostRes = call_swarm(
        &host,
        "post",
        serde_json::to_value(SwarmPostReq {
            session_id: Some("coord-1".to_owned()),
            board_id: None,
            author: None,
            body: "@dev-1 start pass".to_owned(),
        })
        .unwrap(),
    );
    let turns = host.turns_run.lock().unwrap().clone();
    let dev1_extra = turns[initial_turns..]
        .iter()
        .filter(|sid| **sid == dev1_sid)
        .count();
    assert_eq!(dev1_extra, 2);
    assert_eq!(read_coord_member(&host, false).last_read_seq, 3);
    let coord_after = read_coord_member(&host, true);
    assert_eq!(coord_after.last_read_seq, 4);
    assert_eq!(coord_after.last_post_seq, Some(3));
}

#[test]
fn swarm_kill_marks_worker_killed_in_status() {
    let host = FakeHost::default();
    let _ = setup_sharded_board(&host);
    let killed: SwarmKillRes = call_swarm(
        &host,
        "kill",
        serde_json::to_value(SwarmKillReq {
            session_id: "coord-1".to_owned(),
            name: "dev-2".to_owned(),
        })
        .unwrap(),
    );
    assert!(killed.killed);
    let status: SwarmStatusRes = call_swarm(
        &host,
        "status",
        serde_json::to_value(SwarmStatusReq {
            session_id: Some("coord-1".to_owned()),
            board_id: None,
        })
        .unwrap(),
    );
    let dev2 = status
        .board
        .unwrap()
        .members
        .into_iter()
        .find(|m| m.name == "dev-2")
        .unwrap();
    assert_eq!(dev2.state, SwarmMemberState::Killed);
}

#[test]
fn unready_providers_inherits_coordinator_checkpoint_for_workers() {
    let host = FakeHost::default();
    *host.providers_unready.lock().unwrap() = true;
    let checkpoint = nacho_contracts::agent::LoopCheckpoint {
        session_id: "cf-coord".to_owned(),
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
            account_id: None,
        },
        messages: Vec::new(),
        drop_on_compaction_indices: Vec::new(),
        supports_vision: None,
        context_window: None,
        prompt_usage: None,
        external_service: None,
    };
    host.checkpoints
        .lock()
        .unwrap()
        .insert("cf-coord".to_owned(), serde_json::to_value(checkpoint).unwrap());
    let board: nacho_contracts::swarm::SwarmBoard = call_swarm(
        &host,
        "title",
        serde_json::to_value(SwarmTitleReq {
            session_id: "cf-coord".to_owned(),
            title: "Remote Swarm".to_owned(),
        })
        .unwrap(),
    );
    assert_eq!(board.members[0].model.as_deref(), Some("claude-sonnet-4"));
    let added: SwarmAddRes = call_swarm(
        &host,
        "add",
        serde_json::to_value(SwarmAddReq {
            session_id: "cf-coord".to_owned(),
            name: "alpha".to_owned(),
            brief: "Say hello".to_owned(),
            n: None,
            tasks: Vec::new(),
            provider_id: None,
            model: Some("claude-haiku-4".to_owned()),
            runtime_id: None,
        })
        .unwrap(),
    );
    assert_eq!(added.spawned[0].model.as_deref(), Some("claude-haiku-4"));
    assert_eq!(host.turns_run.lock().unwrap().len(), 1);
}
