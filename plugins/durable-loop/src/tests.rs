use std::collections::VecDeque;
use std::future::Future;
use std::sync::Mutex;

use nacho_contracts::agent::{
    LoopCheckpoint, LoopPhase, PreModelMessage, PreModelPayload, PreTurnPayload, ResumeReq,
    RunTurnReq, SteerRes, SystemPromptPayload, SystemPromptSection, TurnRes,
};
use nacho_contracts::exec::{CodeModeRunRes, ExecBackendHint};
use nacho_contracts::file_store::{
    ReadBytesReq, ReadBytesRes, ResolveForSessionReq, ResolveForSessionRes,
};
use nacho_contracts::llm::{
    CompleteReq, CompleteRes, ImageAttachment, ModelConfig, ToolCall, ToolDef,
};
use nacho_contracts::services;
use nacho_contracts::session::{
    AppendEventReq, CheckpointGetReq, CheckpointGetRes, CheckpointSaveReq,
};
use nacho_contracts::storage::{
    KvDeleteReq, KvEntry, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq,
};
use nacho_contracts::tools::{
    InvokeToolReq, InvokeToolRes, ListToolsReq, ListToolsRes, TurnStatusRes,
};
use nacho_contracts::topics;
use serde_json::{Value, json};

mod attachments_tests;
mod auto_compact_tests;
mod clear_tests;
mod command_tests;
mod compact_tests;
mod compaction_expiry;
mod empty_response;
mod external_turn;

use crate::api;
use crate::driver;
use crate::host::{Host, HostError, HostFuture, decode, encode};
use crate::machine;
use crate::store;

mod healing;
mod interrupted;
mod midstream_stop;
mod run_id;
mod pairing;
mod pre_model_continuation;
mod prompt_hook;
mod resume;
mod stop_before_dispatch;
mod turn_hooks;

fn model_config() -> ModelConfig {
    ModelConfig {
        provider: "provider".to_owned(),
        model: "model".to_owned(),
        base_url: None,
        api_key: None,
        max_tokens: None,
        reasoning_effort: None,
        account_id: None,
    }
}

fn request(max_steps: u32, step_budget: Option<u32>) -> RunTurnReq {
    RunTurnReq {
        session_id: "session".to_owned(),
        prompt: "hello".to_owned(),
        images: Vec::new(),
        attachments: Vec::new(),
        model_config: model_config(),
        max_steps,
        step_budget,
        supports_vision: None,
        context_window: None,
        expected_runtime_id: None,
    }
}

fn checkpoint(max_steps: u32) -> LoopCheckpoint {
    LoopCheckpoint {
        session_id: "session".to_owned(),
        turn_id: 1,
        step: 0,
        max_steps,
        phase: LoopPhase::Idle,
        messages: Vec::new(),
        drop_on_compaction_indices: Vec::new(),
        model_config: model_config(),
        supports_vision: None,
        context_window: None,
        prompt_usage: None,
    }
}

fn response(content: &str, tool_calls: Vec<ToolCall>) -> CompleteRes {
    CompleteRes {
        content: content.to_owned(),
        tool_calls,
        finish_reason: "stop".to_owned(),
        usage: None,
    }
}

fn tool_call(id: &str, arguments: &str) -> ToolCall {
    ToolCall {
        id: id.to_owned(),
        name: "code_exec".to_owned(),
        arguments: arguments.to_owned(),
    }
}

fn exec_result() -> CodeModeRunRes {
    CodeModeRunRes {
        stdout: "ok".to_owned(),
        stderr: String::new(),
        exit_code: 0,
        files_modified: vec!["out.txt".to_owned()],
        files_deleted: Vec::new(),
        backend_used: "isolate".to_owned(),
    }
}

#[test]
fn new_turn_starts_at_one() {
    let started = machine::new_turn(None, &request(4, None));
    assert_eq!(started.turn_id, 1);
    assert_eq!(started.step, 0);
    assert_eq!(started.max_steps, 4);
    assert_eq!(started.phase, LoopPhase::PendingModel);
    assert_eq!(started.messages.len(), 1);
    assert_eq!(started.messages[0].role, "user");
}

#[test]
fn new_turn_preserves_history() {
    let mut previous = checkpoint(4);
    previous.turn_id = 2;
    previous.messages.push(json_message("user", "old"));
    let started = machine::new_turn(Some(previous), &request(6, None));
    assert_eq!(started.turn_id, 3);
    assert_eq!(started.messages.len(), 2);
    assert_eq!(started.messages[0].content, "old");
}

#[test]
fn model_response_without_tool_completes() {
    let mut state = checkpoint(4);
    let advance = machine::accept_model(&mut state, response("done", Vec::new()));
    assert!(matches!(advance, machine::Advance::Done(ref answer) if answer == "done"));
    assert_eq!(state.step, 1);
    assert_eq!(
        state.phase,
        LoopPhase::Completed {
            answer: "done".to_owned()
        }
    );
}

#[test]
fn model_response_with_tool_enters_exec() {
    let mut state = checkpoint(4);
    let call = tool_call("call-1", r#"{"code": "print(1)"}"#);
    let advance = machine::accept_model(&mut state, response("", vec![call]));
    assert!(matches!(advance, machine::Advance::Exec(_)));
    assert_eq!(
        state.phase,
        LoopPhase::PendingExec {
            call_id: "call-1".to_owned(),
            code: "print(1)".to_owned(),
            language: "nacho-script".to_owned(),
            backend: ExecBackendHint::Auto,
        }
    );
}

#[test]
fn model_response_honors_language_and_backend() {
    let mut state = checkpoint(4);
    let args = r#"{"code": "x", "language": "js", "backend": "container"}"#;
    let advance = machine::accept_model(&mut state, response("", vec![tool_call("c", args)]));
    assert!(matches!(advance, machine::Advance::Exec(_)));
    let LoopPhase::PendingExec {
        language, backend, ..
    } = state.phase
    else {
        return;
    };
    assert_eq!(language, "js");
    assert_eq!(backend, ExecBackendHint::Container);
}

#[test]
fn model_response_invalid_args_fails() {
    let mut state = checkpoint(4);
    let advance = machine::accept_model(&mut state, response("", vec![tool_call("c", "{invalid")]));
    assert!(matches!(advance, machine::Advance::Failed(_)));
    assert!(matches!(state.phase, LoopPhase::Failed { .. }));
}

#[test]
fn code_exec_missing_code_stays_recoverable_for_tool_error() {
    let mut state = checkpoint(4);
    let advance = machine::accept_model(&mut state, response("", vec![tool_call("c", "{}")]));
    assert!(matches!(advance, machine::Advance::Exec(_)));
    assert!(matches!(state.phase, LoopPhase::PendingExec { .. }));
}

#[test]
fn exec_result_moves_back_to_model() {
    let mut state = checkpoint(5);
    let phase = machine::accept_exec(&mut state, "call-1", &exec_result());
    assert_eq!(phase, LoopPhase::PendingModel);
    assert_eq!(state.step, 1);
    let message = state.messages.last().map(|item| item.role.clone());
    assert_eq!(message, Some("tool".to_owned()));
}

#[test]
fn exec_result_at_limit_fails() {
    let mut state = checkpoint(1);
    let phase = machine::accept_exec(&mut state, "call-1", &exec_result());
    assert_eq!(
        phase,
        LoopPhase::Failed {
            error: "max steps exceeded".to_owned()
        }
    );
}

#[test]
fn tool_result_images_land_on_the_tool_message() {
    let mut state = checkpoint(5);
    let image = ImageAttachment {
        id: "img-1".to_owned(),
        name: "shot.png".to_owned(),
        mime_type: "image/png".to_owned(),
        size_bytes: 68,
        data_base64: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8Xw8AAwMCAO+ip1sAAAAASUVORK5CYII="
            .to_owned(),
    };
    let phase = machine::accept_tool_result(
        &mut state,
        "call-1",
        "{\"ok\":true,\"summary\":\"shot\",\"output\":\"screenshot taken\"}",
        vec![image],
    );
    assert_eq!(phase, LoopPhase::PendingModel);
    let message = state.messages.last().expect("tool message");
    assert_eq!(message.role, "tool");
    assert_eq!(message.images.len(), 1);
    assert_eq!(message.images[0].mime_type, "image/png");
    assert_eq!(message.images[0].size_bytes, 68);
    assert_eq!(message.tool_call_id.as_deref(), Some("call-1"));
}

#[test]
fn tool_result_images_are_stripped_from_serialized_content() {
    let mut host = FakeHost {
        tools: true,
        ..FakeHost::default()
    };
    host.extra_tools.push("screenshot".to_owned());
    host.completions
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push_back(response(
            "",
            vec![named_call(
                "call-1",
                "screenshot",
                json!({"path": "a.png"}),
            )],
        ));
    host.completions
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push_back(response("done", Vec::new()));
    let turn = block_on(driver::run_turn(&host, request(4, None))).expect("turn");
    assert!(matches!(turn.phase, LoopPhase::Completed { .. }));
    let saved = host
        .checkpoint
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone()
        .expect("saved checkpoint");
    let message = saved
        .messages
        .iter()
        .find(|item| item.role == "tool")
        .expect("tool message");
    assert_eq!(message.images.len(), 1);
    assert_eq!(message.images[0].mime_type, "image/png");
    let content: Value = serde_json::from_str(&message.content).expect("tool json");
    assert!(content.get("images").is_none());
    assert_eq!(content["output"], json!("tool-ok"));
    let event = host
        .events
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .iter()
        .find(|(kind, _)| kind == "tool_result")
        .expect("tool_result event")
        .1
        .clone();
    assert_eq!(
        event["result"]["images"].as_array().map(Vec::len),
        Some(1)
    );
}

#[test]
fn failed_tool_result_preserves_code_in_checkpoint_and_event() {
    let host = FakeHost {
        tools: true,
        ..FakeHost::default()
    };
    host.completions
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push_back(response(
            "",
            vec![named_call("call-1", "missing_tool", json!({}))],
        ));
    host.completions
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push_back(response("done", Vec::new()));
    let turn = block_on(driver::run_turn(&host, request(4, None))).expect("turn");
    assert!(matches!(turn.phase, LoopPhase::Completed { .. }));
    let saved = host
        .checkpoint
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone()
        .expect("saved checkpoint");
    let message = saved
        .messages
        .iter()
        .find(|item| item.role == "tool")
        .expect("tool message");
    let content: Value = serde_json::from_str(&message.content).expect("tool json");
    assert_eq!(content["ok"], json!(false));
    assert_eq!(content["code"], json!("tool_unavailable"));
    let event = host
        .events
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .iter()
        .find(|(kind, _)| kind == "tool_result")
        .expect("tool_result event")
        .1
        .clone();
    assert_eq!(event["result"]["code"], json!("tool_unavailable"));
}

#[test]
fn terminal_phases() {
    assert!(machine::terminal(&LoopPhase::Completed {
        answer: String::new()
    }));
    assert!(machine::terminal(&LoopPhase::Failed {
        error: String::new()
    }));
    assert!(!machine::terminal(&LoopPhase::PendingModel));
    assert!(!machine::terminal(&LoopPhase::Idle));
}

#[derive(Default)]
struct FakeHost {
    checkpoint: Mutex<Option<LoopCheckpoint>>,
    checkpoint_save_fails: Mutex<bool>,
    events: Mutex<Vec<(String, Value)>>,
    emitted: Mutex<Vec<String>>,
    completions: Mutex<VecDeque<CompleteRes>>,
    complete_errors: Mutex<VecDeque<HostError>>,
    requests: Mutex<Vec<CompleteReq>>,
    execs: Mutex<VecDeque<CodeModeRunRes>>,
    storage: Mutex<std::collections::BTreeMap<(String, String), Value>>,
    invocations: Mutex<Vec<String>>,
    tools: bool,
    empty_tools: Mutex<bool>,
    codemode_calls: Mutex<usize>,
    list_defs_sessions: Mutex<Vec<Option<String>>>,
    extra_tools: Vec<String>,
    prompt_sections: Vec<SystemPromptSection>,
    pre_model_inject: Mutex<VecDeque<Vec<PreModelMessage>>>,
    user_append_fails: Mutex<bool>,
    later_pre_turn_interceptor_fails: Mutex<bool>,
    pre_turn_override: Mutex<Option<(ModelConfig, Option<String>)>>,
    done_events: Mutex<Vec<Value>>,
    command_calls: Mutex<Vec<(String, Value)>>,
    commands_fail: bool,
    cancel_in_complete: Mutex<bool>,
    steer_in_complete: Mutex<Option<nacho_contracts::agent::SteerReq>>,
    prompt_fails: Mutex<bool>,
    prompt_garbage: Mutex<bool>,
    file_store_resolved: Mutex<std::collections::HashMap<String, ResolveForSessionRes>>,
    file_store_bytes: Mutex<std::collections::HashMap<String, ReadBytesRes>>,
    file_store_calls: Mutex<Vec<(String, String)>>,
}

impl FakeHost {
    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match (service, method) {
            (services::SESSION, "get_checkpoint") => self.get_checkpoint(input),
            (services::SESSION, "save_checkpoint") => self.save_checkpoint(input),
            (services::SESSION, "append_event") => self.append_event(input),
            (services::LLM, "complete") => self.complete(input),
            (services::CODEMODE, "tool_def") => {
                *self
                    .codemode_calls
                    .lock()
                    .unwrap_or_else(|error| error.into_inner()) += 1;
                tool_definition()
            }
            (services::CODEMODE, "run") => {
                *self
                    .codemode_calls
                    .lock()
                    .unwrap_or_else(|error| error.into_inner()) += 1;
                self.run_code()
            }
            (services::TOOLS, "list_defs") => self.list_defs(input),
            (services::TOOLS, "invoke") => self.invoke_tool(input),
            (services::STORAGE, "kv_get") => self.kv_get(input),
            (services::STORAGE, "kv_list") => self.kv_list(input),
            (services::STORAGE, "kv_put") => self.kv_put(input),
            (services::STORAGE, "kv_delete") => self.kv_delete(input),
            (services::COMMANDS, _) => self.record_command(method, input),
            (services::FILE_STORE, "resolve_for_session") => self.file_resolve(input),
            (services::FILE_STORE, "read_bytes") => self.file_read_bytes(input),
            _ => Err(HostError::new("unknown", "unknown method")),
        }
    }

    fn file_resolve(&self, input: Value) -> Result<Value, HostError> {
        let req: ResolveForSessionReq = decode(input)?;
        self.file_store_calls
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(("resolve_for_session".to_owned(), req.id.clone()));
        let resolved = self
            .file_store_resolved
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&req.id)
            .cloned()
            .ok_or_else(|| HostError::new("not_found", "unknown file"))?;
        encode(&resolved)
    }

    fn file_read_bytes(&self, input: Value) -> Result<Value, HostError> {
        let req: ReadBytesReq = decode(input)?;
        self.file_store_calls
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(("read_bytes".to_owned(), req.id.clone()));
        let bytes = self
            .file_store_bytes
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&req.id)
            .cloned()
            .ok_or_else(|| HostError::new("not_found", "unknown file"))?;
        if bytes.size_bytes > req.max_bytes {
            return Err(HostError::new(
                "payload_too_large",
                "file exceeds max_bytes",
            ));
        }
        encode(&bytes)
    }

    fn record_command(&self, method: &str, input: Value) -> Result<Value, HostError> {
        self.command_calls
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push((method.to_owned(), input));
        if self.commands_fail {
            return Err(HostError::new(
                "kernel",
                "service 'service.commands' not found",
            ));
        }
        Ok(Value::Null)
    }

    fn get_checkpoint(&self, input: Value) -> Result<Value, HostError> {
        let _request: CheckpointGetReq = decode(input)?;
        let checkpoint = self
            .checkpoint
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
            .and_then(|state| serde_json::to_value(state).ok());
        encode(&CheckpointGetRes { checkpoint })
    }

    fn save_checkpoint(&self, input: Value) -> Result<Value, HostError> {
        if *self
            .checkpoint_save_fails
            .lock()
            .unwrap_or_else(|error| error.into_inner())
        {
            return Err(HostError::new("save_failed", "could not save checkpoint"));
        }
        let request: CheckpointSaveReq = decode(input)?;
        let state = serde_json::from_value(request.checkpoint)
            .map_err(|error| HostError::new("decode", error.to_string()))?;
        *self
            .checkpoint
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(state);
        Ok(Value::Null)
    }

    fn append_event(&self, input: Value) -> Result<Value, HostError> {
        let request: AppendEventReq = decode(input)?;
        if request.kind == "user_message"
            && *self.user_append_fails.lock().unwrap_or_else(|error| error.into_inner())
        {
            return Err(HostError::new("append_failed", "could not append user event"));
        }
        self.events
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push((request.kind, request.payload));
        Ok(Value::Null)
    }

    fn complete(&self, input: Value) -> Result<Value, HostError> {
        let request: CompleteReq = decode(input)?;
        self.requests
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(request);
        if let Some(steer) = self
            .steer_in_complete
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
        {
            block_on(store::enqueue_steer(self, &steer))?;
        }
        if *self
            .cancel_in_complete
            .lock()
            .unwrap_or_else(|error| error.into_inner())
        {
            self.storage
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .insert(
                    ("loop_cancel".to_owned(), "session".to_owned()),
                    Value::Bool(true),
                );
        }
        if let Some(error) = self
            .complete_errors
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .pop_front()
        {
            return Err(error);
        }
        let response = self
            .completions
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .pop_front()
            .ok_or_else(|| HostError::new("no_completion", "no queued completion"))?;
        encode(&response)
    }

    fn run_code(&self) -> Result<Value, HostError> {
        let result = self
            .execs
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .pop_front()
            .ok_or_else(|| HostError::new("no_exec", "no queued exec"))?;
        encode(&result)
    }

    fn list_defs(&self, input: Value) -> Result<Value, HostError> {
        let req: ListToolsReq = if input.is_null() {
            ListToolsReq::default()
        } else {
            decode(input)?
        };
        self.list_defs_sessions
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(req.session_id);
        if !self.tools {
            return Err(HostError::new(
                "service_not_found",
                "service 'service.tools' not found",
            ));
        }
        if *self
            .empty_tools
            .lock()
            .unwrap_or_else(|error| error.into_inner())
        {
            return encode(&ListToolsRes { tools: Vec::new() });
        }
        let mut tools = vec![
            named_tool("read_file"),
            named_tool("write_file"),
            named_tool("run_command"),
            named_tool("code_exec"),
        ];
        for name in &self.extra_tools {
            tools.push(named_tool(name));
        }
        encode(&ListToolsRes { tools })
    }

    fn invoke_tool(&self, input: Value) -> Result<Value, HostError> {
        let request: InvokeToolReq = decode(input)?;
        self.invocations
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(request.tool_name.clone());
        let ok = request.tool_name != "run_command";
        let run_id = (request.tool_name == "code_exec").then(|| "run_99".to_owned());
        let images = if request.tool_name == "screenshot" {
            vec![ImageAttachment {
                id: "img-1".to_owned(),
                name: "shot.png".to_owned(),
                mime_type: "image/png".to_owned(),
                size_bytes: 68,
                data_base64: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8Xw8AAwMCAO+ip1sAAAAASUVORK5CYII="
                    .to_owned(),
            }]
        } else {
            Vec::new()
        };
        encode(&InvokeToolRes {
            ok,
            summary: format!("invoked {}", request.tool_name),
            output: if ok {
                "tool-ok".to_owned()
            } else {
                "command failed".to_owned()
            },
            file_path: None,
            additions: 0,
            deletions: 0,
            backend_used: None,
            exit_code: None,
            run_id,
            images,
        })
    }

    fn kv_get(&self, input: Value) -> Result<Value, HostError> {
        let request: KvGetReq = decode(input)?;
        let value = self
            .storage
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&(request.namespace, request.key))
            .cloned();
        encode(&KvGetRes { value })
    }

    fn kv_list(&self, input: Value) -> Result<Value, HostError> {
        let request: KvListReq = decode(input)?;
        let entries = self
            .storage
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .filter(|((ns, key), _)| *ns == request.namespace && key.starts_with(&request.prefix))
            .map(|((_, key), value)| KvEntry {
                key: key.clone(),
                value: value.clone(),
            })
            .collect();
        encode(&KvListRes { entries })
    }

    fn kv_delete(&self, input: Value) -> Result<Value, HostError> {
        let request: KvDeleteReq = decode(input)?;
        self.storage
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&(request.namespace, request.key));
        Ok(Value::Null)
    }

    fn kv_put(&self, input: Value) -> Result<Value, HostError> {
        let request: KvPutReq = decode(input)?;
        self.storage
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert((request.namespace, request.key), request.value);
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
        let result = self.handle(service, method, input);
        Box::pin(async move { result })
    }

    fn emit<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<Value, HostError>> {
        self.emitted
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(topic.to_owned());
        if topic == topics::AGENT_SYSTEM_PROMPT
            && *self
                .prompt_fails
                .lock()
                .unwrap_or_else(|error| error.into_inner())
        {
            return Box::pin(async {
                Err(HostError::new(
                    "prompt_hook",
                    "a system prompt section failed",
                ))
            });
        }
        if topic == topics::AGENT_SYSTEM_PROMPT
            && *self
                .prompt_garbage
                .lock()
                .unwrap_or_else(|error| error.into_inner())
        {
            return Box::pin(async { Ok(json!("not a payload")) });
        }
        let out = self.intercept_event(topic, data);
        if topic == topics::AGENT_PRE_TURN
            && *self.later_pre_turn_interceptor_fails.lock().unwrap_or_else(|error| error.into_inner())
        {
            return Box::pin(async { Err(HostError::new("pre_turn_hook", "later interceptor failed")) });
        }
        Box::pin(async move { Ok(out) })
    }
}

impl FakeHost {
    fn intercept_event(&self, topic: &str, data: Value) -> Value {
        if topic == topics::AGENT_DONE {
            self.done_events
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(data.clone());
        }
        if topic == topics::AGENT_PRE_TURN
            && let Some((model_config, abort_reason)) = self
                .pre_turn_override
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take()
            && let Ok(mut payload) = serde_json::from_value::<PreTurnPayload>(data.clone())
        {
            payload.model_config = model_config;
            payload.abort_reason = abort_reason;
            return serde_json::to_value(payload).unwrap_or(data);
        }
        if topic == topics::AGENT_SYSTEM_PROMPT
            && !self.prompt_sections.is_empty()
            && let Ok(mut payload) = serde_json::from_value::<SystemPromptPayload>(data.clone())
        {
            payload.sections.extend(self.prompt_sections.clone());
            return serde_json::to_value(payload).unwrap_or(data);
        }
        if topic == topics::AGENT_PRE_MODEL
            && let Some(extra) = self
                .pre_model_inject
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .pop_front()
            && let Ok(mut payload) = serde_json::from_value::<PreModelPayload>(data.clone())
        {
            payload.messages.extend(extra);
            return serde_json::to_value(payload).unwrap_or(data);
        }
        data
    }
}

fn tool_definition() -> Result<Value, HostError> {
    encode(&ToolDef {
        name: "code_exec".to_owned(),
        description: String::new(),
        parameters: json!({}),
    })
}

fn named_tool(name: &str) -> ToolDef {
    ToolDef {
        name: name.to_owned(),
        description: String::new(),
        parameters: json!({}),
    }
}

fn named_call(id: &str, name: &str, arguments: Value) -> ToolCall {
    ToolCall {
        id: id.to_owned(),
        name: name.to_owned(),
        arguments: arguments.to_string(),
    }
}

pub(super) fn json_message(role: &str, content: &str) -> nacho_contracts::llm::ChatMessage {
    nacho_contracts::llm::ChatMessage {
        role: role.to_owned(),
        content: content.to_owned(),
        images: Vec::new(),
        tool_calls: Vec::new(),
        tool_call_id: None,
    }
}

fn scripted_host() -> FakeHost {
    let host = FakeHost {
        tools: true,
        ..FakeHost::default()
    };
    host.completions
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push_back(response("", vec![tool_call("call-1", r#"{"code": "x"}"#)]));
    host.completions
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push_back(response("finished", Vec::new()));
    host.execs
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push_back(exec_result());
    host
}

pub(crate) fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    loop {
        if let std::task::Poll::Ready(value) = future.as_mut().poll(&mut context) {
            return value;
        }
    }
}

fn event_kinds(host: &FakeHost) -> Vec<String> {
    host.events
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .iter()
        .map(|(kind, _)| kind.clone())
        .collect()
}

fn emitted_topics(host: &FakeHost) -> Vec<String> {
    host.emitted
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone()
}

#[test]
fn run_turn_completes_after_tool_call() {
    let host = scripted_host();
    let result = block_on(driver::run_turn(&host, request(4, None))).ok();
    let Some(turn) = result else {
        return;
    };
    assert_eq!(turn.turn_id, 1);
    assert_eq!(turn.step, 3);
    assert_eq!(turn.steps_executed, 3);
    assert_eq!(
        turn.phase,
        LoopPhase::Completed {
            answer: "finished".to_owned()
        }
    );
    let events = event_kinds(&host);
    for kind in [
        "user_message",
        "tool_call",
        "tool_result",
        "assistant_message",
    ] {
        assert!(
            events.iter().any(|item| item == kind),
            "missing event {kind}"
        );
    }
    let topics = emitted_topics(&host);
    for topic in [
        topics::AGENT_TOOL_CALL,
        topics::AGENT_TOOL_RESULT,
        topics::AGENT_DONE,
    ] {
        assert!(
            topics.iter().any(|item| item == topic),
            "missing topic {topic}"
        );
    }
}

#[test]
fn assistant_prelude_is_preserved_before_tool_call() {
    let host = FakeHost {
        tools: true,
        ..FakeHost::default()
    };
    host.completions
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push_back(response(
            "Let me check the workspace first.",
            vec![tool_call("call-1", r#"{"code": "x"}"#)],
        ));
    host.completions
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push_back(response("All done!", Vec::new()));
    host.execs
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push_back(exec_result());
    let turn = block_on(driver::run_turn(&host, request(4, None))).ok();
    assert!(matches!(
        turn.map(|item| item.phase),
        Some(LoopPhase::Completed { .. })
    ));
    let kinds = event_kinds(&host);
    let first_assistant = kinds.iter().position(|k| k == "assistant_message");
    let first_tool = kinds.iter().position(|k| k == "tool_call");
    assert!(first_assistant.is_some() && first_tool.is_some() && first_assistant < first_tool);
    let assistant_count = kinds
        .iter()
        .filter(|k| k.as_str() == "assistant_message")
        .count();
    assert_eq!(assistant_count, 2);
}

#[test]
fn max_steps_after_tool_result_appends_error_event() {
    let host = FakeHost {
        tools: true,
        ..FakeHost::default()
    };
    host.completions
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push_back(response(
            "Probing environment.",
            vec![tool_call("call-1", r#"{"code": "x"}"#)],
        ));
    host.execs
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push_back(exec_result());
    let turn = block_on(driver::run_turn(&host, request(2, None))).ok();
    assert!(matches!(
        turn.map(|item| item.phase),
        Some(LoopPhase::Failed { .. })
    ));
    let kinds = event_kinds(&host);
    assert!(kinds.iter().any(|k| k == "error"));
}

#[test]
fn run_turn_respects_budget() {
    let host = scripted_host();
    let result = block_on(driver::run_turn(&host, request(4, Some(1)))).ok();
    let Some(turn) = result else {
        return;
    };
    assert_eq!(turn.steps_executed, 1);
    assert_eq!(turn.step, 1);
    assert!(matches!(turn.phase, LoopPhase::PendingExec { .. }));
}

#[test]
fn resume_continues_from_saved_phase() {
    let host = scripted_host();
    let first = block_on(driver::run_turn(&host, request(4, Some(1)))).ok();
    assert!(first.is_some());
    let second = block_on(driver::resume(
        &host,
        ResumeReq {
            session_id: "session".to_owned(),
            step_budget: Some(1),
            expected_runtime_id: None,
        },
    ))
    .ok();
    let Some(second) = second else {
        return;
    };
    assert_eq!(second.step, 2);
    assert_eq!(second.phase, LoopPhase::PendingModel);
    let third = block_on(driver::resume(
        &host,
        ResumeReq {
            session_id: "session".to_owned(),
            step_budget: None,
            expected_runtime_id: None,
        },
    ))
    .ok();
    let Some(third) = third else {
        return;
    };
    assert_eq!(
        third.phase,
        LoopPhase::Completed {
            answer: "finished".to_owned()
        }
    );
    assert_eq!(third.turn_id, 1);
}

#[test]
fn resume_without_checkpoint_errors() {
    let host = FakeHost::default();
    let result = block_on(driver::resume(
        &host,
        ResumeReq {
            session_id: "session".to_owned(),
            step_budget: None,
            expected_runtime_id: None,
        },
    ));
    assert!(result.is_err());
}

#[test]
fn resume_terminal_returns_zero_steps() {
    let host = FakeHost::default();
    let mut state = checkpoint(4);
    state.phase = LoopPhase::Completed {
        answer: "done".to_owned(),
    };
    state.step = 3;
    *host
        .checkpoint
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Some(state);
    let result = block_on(driver::resume(
        &host,
        ResumeReq {
            session_id: "session".to_owned(),
            step_budget: None,
            expected_runtime_id: None,
        },
    ))
    .ok();
    let Some(turn) = result else {
        return;
    };
    assert_eq!(turn.steps_executed, 0);
    assert_eq!(turn.step, 3);
}

#[test]
fn run_turn_increments_turn_id() {
    let host = FakeHost::default();
    host.completions
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push_back(response("again", Vec::new()));
    let mut previous = checkpoint(4);
    previous.turn_id = 1;
    previous.messages.push(json_message("user", "old"));
    *host
        .checkpoint
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Some(previous);
    let result = block_on(driver::run_turn(&host, request(4, None))).ok();
    let Some(turn) = result else {
        return;
    };
    assert_eq!(turn.turn_id, 2);
    let saved = host
        .checkpoint
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    let Some(saved) = saved else {
        return;
    };
    assert_eq!(saved.turn_id, 2);
    assert_eq!(saved.messages.len(), 3);
}

#[test]
fn turn_response_reflects_checkpoint() {
    let mut state = checkpoint(4);
    state.turn_id = 7;
    state.step = 2;
    let turn: TurnRes = machine::turn_response(&state, 2);
    assert_eq!(turn.turn_id, 7);
    assert_eq!(turn.steps_executed, 2);
    assert_eq!(turn.session_id, "session");
}

fn requests(host: &FakeHost) -> Vec<CompleteReq> {
    host.requests
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone()
}

fn invocations(host: &FakeHost) -> Vec<String> {
    host.invocations
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone()
}

#[test]
fn multiple_tool_calls_execute_in_one_turn() {
    let host = FakeHost {
        tools: true,
        ..FakeHost::default()
    };
    host.completions
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push_back(response(
            "",
            vec![
                named_call("c1", "read_file", json!({"path": "a.rs"})),
                named_call("c2", "write_file", json!({"path": "b.rs", "content": "x"})),
            ],
        ));
    host.completions
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push_back(response("finished", Vec::new()));
    let turn = block_on(driver::run_turn(&host, request(8, None))).ok();
    let Some(turn) = turn else {
        return;
    };
    assert_eq!(
        turn.phase,
        LoopPhase::Completed {
            answer: "finished".to_owned()
        }
    );
    assert_eq!(turn.steps_executed, 4);
    assert_eq!(invocations(&host), vec!["read_file", "write_file"]);
    let results = event_kinds(&host)
        .iter()
        .filter(|kind| kind.as_str() == "tool_result")
        .count();
    assert_eq!(results, 2);
    let calls = emitted_topics(&host)
        .iter()
        .filter(|topic| topic.as_str() == topics::AGENT_TOOL_CALL)
        .count();
    assert_eq!(calls, 2);
}

#[test]
fn tool_failure_is_fed_back_to_the_model() {
    let host = FakeHost {
        tools: true,
        ..FakeHost::default()
    };
    host.completions
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push_back(response(
            "",
            vec![named_call("c1", "run_command", json!({"command": "false"}))],
        ));
    host.completions
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push_back(response("recovered", Vec::new()));
    let turn = block_on(driver::run_turn(&host, request(8, None))).ok();
    let Some(turn) = turn else {
        return;
    };
    assert_eq!(
        turn.phase,
        LoopPhase::Completed {
            answer: "recovered".to_owned()
        }
    );
    assert!(event_kinds(&host).iter().any(|kind| kind == "tool_result"));
    assert!(
        emitted_topics(&host)
            .iter()
            .any(|topic| topic == topics::AGENT_TOOL_RESULT)
    );
}

#[test]
fn model_transport_error_fails_turn_cleanly() {
    let host = FakeHost::default();
    host.complete_errors
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push_back(HostError::new("http_401", "unauthorized"));
    let turn = block_on(driver::run_turn(&host, request(4, None))).ok();
    let Some(turn) = turn else {
        return;
    };
    assert!(matches!(
        turn.phase,
        LoopPhase::Failed { ref error } if error.contains("unauthorized")
    ));
    assert!(event_kinds(&host).iter().any(|kind| kind == "error"));
    let topics_seen = emitted_topics(&host);
    assert!(topics_seen.iter().any(|topic| topic == topics::AGENT_DONE));
    assert!(topics_seen.iter().any(|topic| topic == topics::UI_UPDATED));
}

#[test]
fn cancel_before_resume_stops_cleanly() {
    let host = FakeHost::default();
    let mut state = checkpoint(4);
    state.phase = LoopPhase::PendingModel;
    *host
        .checkpoint
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Some(state);
    block_on(store::cancel(&host, "session")).unwrap();
    let turn = block_on(driver::resume(
        &host,
        ResumeReq {
            session_id: "session".to_owned(),
            step_budget: None,
            expected_runtime_id: None,
        },
    ))
    .ok();
    let Some(turn) = turn else {
        return;
    };
    assert_eq!(
        turn.phase,
        LoopPhase::Completed {
            answer: "Stopped.".to_owned()
        }
    );
    assert!(event_kinds(&host).iter().any(|kind| kind == "cancelled"));
    assert!(
        emitted_topics(&host)
            .iter()
            .any(|topic| topic == topics::AGENT_CANCELLED)
    );
}

#[test]
fn cancel_turn_and_turn_status_methods() {
    let host = FakeHost::default();
    let cancel = block_on(api::dispatch(
        &host,
        services::LOOP,
        "cancel_turn",
        json!({"session_id": "session"}),
    ));
    assert!(cancel.is_ok());
    let status = block_on(api::dispatch(
        &host,
        services::LOOP,
        "turn_status",
        json!({"session_id": "session"}),
    ))
    .ok();
    let Some(status) = status else {
        return;
    };
    let status: TurnStatusRes = decode(status).unwrap();
    assert_eq!(status.session_id, "session");
    assert!(!status.running);
    assert!(status.detail.is_some());
}

#[test]
fn cancel_survives_a_status_update_and_clears_with_the_turn() {
    let host = FakeHost::default();
    block_on(store::start_turn(&host, "session"));
    block_on(store::cancel(&host, "session")).unwrap();
    block_on(store::touch(&host, &checkpoint(2)));
    assert!(block_on(store::is_cancelled(&host, "session")));
    block_on(store::finish_turn(&host, "session"));
    assert!(!block_on(store::is_cancelled(&host, "session")));
    block_on(store::cancel(&host, "session")).unwrap();
    block_on(store::start_turn(&host, "session"));
    assert!(!block_on(store::is_cancelled(&host, "session")));
}

#[test]
fn new_conversation_composes_system_prompt_via_hook_sorted_by_priority() {
    let host = FakeHost {
        prompt_sections: vec![
            SystemPromptSection {
                id: "late".to_owned(),
                priority: 50,
                content: "Second section.".to_owned(),
            },
            SystemPromptSection {
                id: "early".to_owned(),
                priority: 10,
                content: "First section.".to_owned(),
            },
        ],
        ..FakeHost::default()
    };
    host.completions
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push_back(response("ok", Vec::new()));
    let mut req = request(4, None);
    req.model_config.provider = "openai-compatible".to_owned();
    let _ = block_on(driver::run_turn(&host, req));
    let reqs = requests(&host);
    let content = &reqs[0].messages[0].content;
    assert_eq!(reqs[0].messages[0].role, "system");
    let first_idx = content.find("First section.").unwrap();
    let second_idx = content.find("Second section.").unwrap();
    assert!(first_idx < second_idx);
}

#[test]
fn mock_provider_keeps_history_deterministic() {
    let host = FakeHost::default();
    host.completions
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push_back(response("ok", Vec::new()));
    let mut req = request(4, None);
    req.model_config.provider = "mock".to_owned();
    let _ = block_on(driver::run_turn(&host, req));
    let reqs = requests(&host);
    let Some(first) = reqs.first() else {
        return;
    };
    assert_eq!(first.messages[0].role, "user");
    assert_eq!(first.messages.len(), 1);
    assert_eq!(first.stream_session_id, None);
}

#[test]
fn real_provider_requests_stream_for_session() {
    let host = scripted_host();
    let _ = block_on(driver::run_turn(&host, request(4, Some(1))));
    let reqs = requests(&host);
    let Some(first) = reqs.first() else {
        return;
    };
    assert_eq!(first.stream_session_id.as_deref(), Some("session"));
}

#[test]
fn steer_queues_and_drains_into_pre_model_and_pre_done_continues_turn() {
    let host = FakeHost::default();
    let steer_val = block_on(api::dispatch(
        &host,
        services::LOOP,
        "steer",
        json!({ "session_id": "session", "content": "actually use rust" }),
    ))
    .unwrap();
    let steer_res: SteerRes = decode(steer_val).unwrap();
    assert_eq!(steer_res.queued, 1);

    host.pre_model_inject
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push_back(vec![PreModelMessage {
            content: "internal note".to_owned(),
            images: Vec::new(),
            attachments: Vec::new(),
            visible: false,
            expire_on_compact: false,
            continuation: Default::default(),
        }]);
    host.pre_model_inject
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push_back(vec![PreModelMessage {
            content: "one more thing".to_owned(),
            images: Vec::new(),
            attachments: Vec::new(),
            visible: true,
            expire_on_compact: false,
            continuation: Default::default(),
        }]);
    host.completions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .extend([
            response("first answer", Vec::new()),
            response("final answer", Vec::new()),
        ]);

    let turn = block_on(driver::run_turn(&host, request(6, None))).unwrap();
    assert_eq!(
        turn.phase,
        LoopPhase::Completed {
            answer: "final answer".to_owned()
        }
    );
    let reqs = requests(&host);
    assert_eq!(reqs.len(), 2);
    assert!(reqs[0].messages.iter().any(|m| m.content == "actually use rust"));
    assert!(reqs[0].messages.iter().any(|m| m.content == "internal note"));
    assert!(reqs[1].messages.iter().any(|m| m.content == "one more thing"));
    assert!(event_kinds(&host).iter().any(|k| k == "context_message"));
}

#[test]
fn non_vision_model_strips_historical_images_in_request_copy() {
    let host = FakeHost::default();
    let mut prev = checkpoint(4);
    prev.messages.push(nacho_contracts::llm::ChatMessage {
        role: "user".to_owned(),
        content: "see screenshot".to_owned(),
        images: vec![ImageAttachment {
            id: "img-1".to_owned(),
            name: "shot.png".to_owned(),
            mime_type: "image/png".to_owned(),
            data_base64: "AAAA".to_owned(),
            size_bytes: 3,
        }],
        tool_calls: Vec::new(),
        tool_call_id: None,
    });
    *host.checkpoint.lock().unwrap_or_else(|e| e.into_inner()) = Some(prev);
    host.completions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push_back(response("ok", Vec::new()));

    let mut req = request(4, None);
    req.supports_vision = Some(false);
    let _ = block_on(driver::run_turn(&host, req)).unwrap();
    let reqs = requests(&host);
    let first_user = &reqs[0].messages[0];
    assert!(first_user.images.is_empty());
    assert!(first_user.content.contains("[image omitted]"));
}

#[test]
fn manifest_does_not_require_codemode() {
    assert_eq!(
        crate::manifest::REQUIRES,
        [services::SESSION, services::LLM]
    );
}

#[test]
fn missing_or_empty_tools_offers_zero_tools_and_refuses_with_tool_unavailable() {
    for empty_list in [false, true] {
        let host = FakeHost {
            tools: empty_list,
            empty_tools: Mutex::new(empty_list),
            ..FakeHost::default()
        };
        host.completions
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .extend([
                response("", vec![tool_call("call-1", r#"{"code": "1+1"}"#)]),
                response("done", Vec::new()),
            ]);
        let turn = block_on(driver::run_turn(&host, request(4, None))).unwrap();
        assert_eq!(
            turn.phase,
            LoopPhase::Completed {
                answer: "done".to_owned()
            }
        );
        let reqs = requests(&host);
        assert!(reqs[0].tools.is_empty());
        assert_eq!(
            *host
                .codemode_calls
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
            0
        );
        assert!(invocations(&host).is_empty());
        let sessions = host
            .list_defs_sessions
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        assert!(sessions.iter().all(|sid| sid.as_deref() == Some("session")));
        let tool_results: Vec<Value> = host
            .events
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .filter(|(kind, _)| kind == "tool_result")
            .map(|(_, payload)| payload.clone())
            .collect();
        assert_eq!(tool_results.len(), 1);
        assert_eq!(tool_results[0]["ok"], json!(false));
        assert_eq!(tool_results[0]["result"]["code"], json!("tool_unavailable"));
    }
}
