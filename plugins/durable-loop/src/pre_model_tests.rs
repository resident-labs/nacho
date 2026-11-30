use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::sync::Mutex;

use nacho_contracts::agent::{LoopCheckpoint, LoopPhase, PreModelPayload, RunTurnReq};
use nacho_contracts::exec::CodeModeRunRes;
use nacho_contracts::llm::{ChatMessage, CompleteReq, CompleteRes, ModelConfig, ToolCall};
use nacho_contracts::services;
use nacho_contracts::session::{
    AppendEventReq, CheckpointGetReq, CheckpointGetRes, CheckpointSaveReq,
};
use nacho_contracts::storage::{KvGetReq, KvGetRes, KvPutReq};
use nacho_contracts::topics;
use serde_json::{Value, json};

use crate::driver;
use crate::host::{Host, HostError, HostFuture, decode, encode};

type HookFn = Box<dyn Fn(&str, Value) -> Option<Value> + Send + Sync>;

#[derive(Default)]
struct PreModelHost {
    checkpoint: Mutex<Option<LoopCheckpoint>>,
    events: Mutex<Vec<String>>,
    completions: Mutex<VecDeque<CompleteRes>>,
    requests: Mutex<Vec<CompleteReq>>,
    execs: Mutex<VecDeque<CodeModeRunRes>>,
    storage: Mutex<BTreeMap<(String, String), Value>>,
    hook: Option<HookFn>,
}

impl PreModelHost {
    fn two_step(hook: Option<HookFn>) -> Self {
        let host = Self {
            hook,
            ..Self::default()
        };
        let call = ToolCall {
            id: "call-1".to_owned(),
            name: "code_exec".to_owned(),
            arguments: r#"{"code":"x"}"#.to_owned(),
        };
        let mut completions = host
            .completions
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        completions.push_back(CompleteRes {
            content: String::new(),
            tool_calls: vec![call],
            finish_reason: "tool_calls".to_owned(),
            usage: None,
        });
        completions.push_back(CompleteRes {
            content: "done".to_owned(),
            tool_calls: Vec::new(),
            finish_reason: "stop".to_owned(),
            usage: None,
        });
        drop(completions);
        host.execs
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push_back(CodeModeRunRes {
                stdout: "ok".to_owned(),
                stderr: String::new(),
                exit_code: 0,
                files_modified: Vec::new(),
                files_deleted: Vec::new(),
                backend_used: "isolate".to_owned(),
            });
        host
    }

    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match (service, method) {
            (services::SESSION, "get_checkpoint") => self.get_checkpoint(input),
            (services::SESSION, "save_checkpoint") => self.save_checkpoint(input),
            (services::SESSION, "append_event") => self.append_event(input),
            (services::LLM, "complete") => self.complete(input),
            (services::CODEMODE, "run") => self.run_code(),
            (services::STORAGE, "kv_get") => self.kv_get(input),
            (services::STORAGE, "kv_put") => self.kv_put(input),
            (services::STORAGE, "kv_delete") => Ok(Value::Null),
            _ => Err(HostError::new("unknown", "unknown method")),
        }
    }

    fn get_checkpoint(&self, input: Value) -> Result<Value, HostError> {
        let _req: CheckpointGetReq = decode(input)?;
        let checkpoint = self
            .checkpoint
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
            .and_then(|cp| serde_json::to_value(cp).ok());
        encode(&CheckpointGetRes { checkpoint })
    }

    fn save_checkpoint(&self, input: Value) -> Result<Value, HostError> {
        let req: CheckpointSaveReq = decode(input)?;
        let state: LoopCheckpoint = serde_json::from_value(req.checkpoint)
            .map_err(|error| HostError::new("decode", error.to_string()))?;
        *self
            .checkpoint
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(state);
        Ok(Value::Null)
    }

    fn append_event(&self, input: Value) -> Result<Value, HostError> {
        let req: AppendEventReq = decode(input)?;
        self.events
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(req.kind);
        Ok(Value::Null)
    }

    fn complete(&self, input: Value) -> Result<Value, HostError> {
        let req: CompleteReq = decode(input)?;
        self.requests
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(req);
        let res = self
            .completions
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .pop_front()
            .ok_or_else(|| HostError::new("no_completion", "none"))?;
        encode(&res)
    }

    fn run_code(&self) -> Result<Value, HostError> {
        let res = self
            .execs
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .pop_front()
            .ok_or_else(|| HostError::new("no_exec", "none"))?;
        encode(&res)
    }

    fn kv_get(&self, input: Value) -> Result<Value, HostError> {
        let req: KvGetReq = decode(input)?;
        let value = self
            .storage
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&(req.namespace, req.key))
            .cloned();
        let version = u64::from(value.is_some());
        encode(&KvGetRes { value, version })
    }

    fn kv_put(&self, input: Value) -> Result<Value, HostError> {
        let req: KvPutReq = decode(input)?;
        self.storage
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert((req.namespace, req.key), req.value);
        Ok(Value::Null)
    }
}

impl Host for PreModelHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        let result = self.handle(service, method, input);
        Box::pin(async move { result })
    }

    fn emit<'a>(&'a self, _topic: &'a str, _data: Value) -> HostFuture<'a, Result<(), HostError>> {
        Box::pin(async { Ok(()) })
    }

    fn emit_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Value,
    ) -> HostFuture<'a, Result<Option<Value>, HostError>> {
        let result = match &self.hook {
            Some(hook) => hook(topic, data),
            None => Some(data),
        };
        Box::pin(async move { Ok(result) })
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

fn turn_req() -> RunTurnReq {
    RunTurnReq {
        session_id: "session".to_owned(),
        prompt: "hello".to_owned(),
        images: Vec::new(),
        model_config: ModelConfig {
            provider: "mock".to_owned(),
            model: "mock".to_owned(),
            base_url: None,
            api_key: None,
            max_tokens: None,
            reasoning_effort: None,
        },
        max_steps: 6,
        step_budget: None,
    }
}

fn seed_system_checkpoint(host: &PreModelHost) {
    *host
        .checkpoint
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Some(LoopCheckpoint {
        session_id: "session".to_owned(),
        turn_id: 0,
        step: 0,
        max_steps: 6,
        phase: LoopPhase::Idle,
        messages: vec![ChatMessage {
            role: "system".to_owned(),
            content: "static system prompt".to_owned(),
            images: Vec::new(),
            tool_calls: Vec::new(),
            tool_call_id: None,
        }],
        model_config: turn_req().model_config,
    });
}

#[test]
fn pre_model_appends_user_messages_preserves_prefix_and_cannot_change_system() {
    let hook: HookFn = Box::new(|topic, data| {
        if topic != topics::AGENT_PRE_MODEL {
            return Some(data);
        }
        let payload: PreModelPayload = serde_json::from_value(data).ok()?;
        Some(json!({
            "session_id": payload.session_id,
            "turn_id": payload.turn_id,
            "step": payload.step,
            "append": [{
                "role": "system",
                "content": format!("context step {}", payload.step)
            }]
        }))
    });
    let host = PreModelHost::two_step(Some(hook));
    seed_system_checkpoint(&host);

    let res = block_on(driver::run_turn(&host, turn_req())).unwrap();
    assert_eq!(res.phase, LoopPhase::Completed { answer: "done".to_owned() });

    let requests = host
        .requests
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    assert_eq!(requests.len(), 2);
    let prefix_len = requests[0].messages.len();
    assert_eq!(
        serde_json::to_value(&requests[1].messages[..prefix_len]).unwrap(),
        serde_json::to_value(&requests[0].messages).unwrap()
    );
    let system_msgs: Vec<&str> = requests[1]
        .messages
        .iter()
        .filter(|m| m.role == "system")
        .map(|m| m.content.as_str())
        .collect();
    assert_eq!(system_msgs, vec!["static system prompt"]);
    let last = requests[1].messages.last().unwrap();
    assert_eq!((last.role.as_str(), last.content.as_str()), ("user", "context step 2"));

    let events = host
        .events
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    assert_eq!(events.iter().filter(|k| k.as_str() == "context_message").count(), 2);
    assert_eq!(events.iter().filter(|k| k.as_str() == "user_message").count(), 1);
}

#[test]
fn pre_model_without_interceptor_is_noop() {
    let host = PreModelHost::two_step(None);
    let res = block_on(driver::run_turn(&host, turn_req())).unwrap();
    assert_eq!(res.phase, LoopPhase::Completed { answer: "done".to_owned() });
    let requests = host
        .requests
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    assert_eq!(requests[0].messages.len(), 1);
    assert_eq!(requests[0].messages[0].role, "user");
}
