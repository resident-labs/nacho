use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use nacho_contracts::agent::{
    LoopCheckpoint, LoopPhase, PreModelPayload, RunTurnReq, SystemPromptPayload,
    SystemPromptSection,
};
use nacho_contracts::exec::CodeModeRunRes;
use nacho_contracts::llm::{CompleteReq, CompleteRes, ModelConfig, ToolCall};
use nacho_contracts::services;
use nacho_contracts::session::{
    AppendEventReq, CheckpointGetReq, CheckpointGetRes, CheckpointSaveReq,
};
use nacho_contracts::storage::{KvGetReq, KvGetRes, KvPutReq};
use nacho_contracts::topics;
use serde_json::Value;

use crate::driver;
use crate::host::{Host, HostError, HostFuture, decode, encode};
use crate::system_prompt;

type InterceptFn = Box<dyn Fn(&str, Value) -> Option<Value> + Send + Sync>;

#[derive(Default)]
struct HookHost {
    checkpoint: Mutex<Option<LoopCheckpoint>>,
    completions: Mutex<VecDeque<CompleteRes>>,
    requests: Mutex<Vec<CompleteReq>>,
    execs: Mutex<VecDeque<CodeModeRunRes>>,
    storage: Mutex<BTreeMap<(String, String), Value>>,
    hook: Option<InterceptFn>,
}

impl HookHost {
    fn with_hook(hook: InterceptFn) -> Self {
        Self {
            hook: Some(hook),
            ..Self::default()
        }
    }

    fn push_completion(&self, res: CompleteRes) {
        self.completions
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push_back(res);
    }

    fn push_exec(&self, res: CodeModeRunRes) {
        self.execs
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push_back(res);
    }

    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match (service, method) {
            (services::SESSION, "get_checkpoint") => self.get_checkpoint(input),
            (services::SESSION, "save_checkpoint") => self.save_checkpoint(input),
            (services::SESSION, "append_event") => {
                let _req: AppendEventReq = decode(input)?;
                Ok(Value::Null)
            }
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

impl Host for HookHost {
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

fn turn_req(provider: &str) -> RunTurnReq {
    RunTurnReq {
        session_id: "sess-1".to_owned(),
        prompt: "hello".to_owned(),
        images: Vec::new(),
        model_config: ModelConfig {
            provider: provider.to_owned(),
            model: "test-model".to_owned(),
            base_url: None,
            api_key: None,
            max_tokens: None,
            reasoning_effort: None,
        },
        max_steps: 6,
        step_budget: None,
    }
}

#[test]
fn assembles_base_prompt_and_plugin_sections_in_order() {
    let host = HookHost::with_hook(Box::new(|topic, data| {
        if topic != topics::AGENT_SYSTEM_PROMPT {
            return Some(data);
        }
        let mut payload: SystemPromptPayload = serde_json::from_value(data).ok()?;
        assert_eq!(payload.session_id, "sess-1");
        payload.sections.push(SystemPromptSection {
            plugin_id: "nacho.projects".to_owned(),
            text: "  Active project: demo at /work/demo.  ".to_owned(),
        });
        payload.sections.push(SystemPromptSection {
            plugin_id: "nacho.empty".to_owned(),
            text: "   \n\t ".to_owned(),
        });
        payload.sections.push(SystemPromptSection {
            plugin_id: "nacho.extra".to_owned(),
            text: "Extra context.".to_owned(),
        });
        serde_json::to_value(payload).ok()
    }));

    let assembled = block_on(system_prompt::build(&host, "sess-1", &[]));
    assert_eq!(
        assembled,
        format!(
            "{}\nActive project: demo at /work/demo.\nExtra context.",
            system_prompt::base_prompt(&[])
        )
    );
}

fn push_two_step_script(host: &HookHost) {
    host.push_completion(CompleteRes {
        content: String::new(),
        tool_calls: vec![ToolCall {
            id: "call-1".to_owned(),
            name: "code_exec".to_owned(),
            arguments: r#"{"code":"x"}"#.to_owned(),
        }],
        finish_reason: "tool_calls".to_owned(),
        usage: None,
    });
    host.push_completion(CompleteRes {
        content: "done".to_owned(),
        tool_calls: Vec::new(),
        finish_reason: "stop".to_owned(),
        usage: None,
    });
    host.push_exec(CodeModeRunRes {
        stdout: "ok".to_owned(),
        stderr: String::new(),
        exit_code: 0,
        files_modified: Vec::new(),
        files_deleted: Vec::new(),
        backend_used: "isolate".to_owned(),
    });
}

#[test]
fn pre_model_passes_head_and_current_system_prompt_without_mutating_head() {
    let prompt_calls = Arc::new(AtomicUsize::new(0));
    let seen_pre_model = Arc::new(Mutex::new(Vec::<PreModelPayload>::new()));
    let calls_ref = Arc::clone(&prompt_calls);
    let seen_ref = Arc::clone(&seen_pre_model);

    let host = HookHost::with_hook(Box::new(move |topic, data| {
        if topic == topics::AGENT_SYSTEM_PROMPT {
            let call_num = calls_ref.fetch_add(1, Ordering::SeqCst);
            let mut payload: SystemPromptPayload = serde_json::from_value(data).ok()?;
            let branch = if call_num < 2 { "main" } else { "feat" };
            payload.sections.push(SystemPromptSection {
                plugin_id: "nacho.projects".to_owned(),
                text: format!("Git branch: {branch}."),
            });
            return serde_json::to_value(payload).ok();
        }
        if topic == topics::AGENT_PRE_MODEL {
            let payload: PreModelPayload = serde_json::from_value(data.clone()).ok()?;
            seen_ref
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(payload);
        }
        Some(data)
    }));
    push_two_step_script(&host);

    let res = block_on(driver::run_turn(&host, turn_req("openai-compatible"))).unwrap();
    assert_eq!(
        res.phase,
        LoopPhase::Completed {
            answer: "done".to_owned()
        }
    );

    let base = system_prompt::base_prompt(&[]);
    let initial = format!("{base}\nGit branch: main.");
    let updated = format!("{base}\nGit branch: feat.");
    let requests = host
        .requests
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].messages[0].content, initial);
    assert_eq!(requests[1].messages[0].content, initial);

    let seen = seen_pre_model
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].head_system_prompt.as_deref(), Some(initial.as_str()));
    assert_eq!(seen[0].current_system_prompt.as_deref(), Some(initial.as_str()));
    assert_eq!(seen[1].head_system_prompt.as_deref(), Some(initial.as_str()));
    assert_eq!(seen[1].current_system_prompt.as_deref(), Some(updated.as_str()));
}

#[test]
fn mock_provider_without_system_message_omits_pre_model_system_prompts() {
    let prompt_calls = Arc::new(AtomicUsize::new(0));
    let seen_pre_model = Arc::new(Mutex::new(Vec::<PreModelPayload>::new()));
    let calls_ref = Arc::clone(&prompt_calls);
    let seen_ref = Arc::clone(&seen_pre_model);

    let host = HookHost::with_hook(Box::new(move |topic, data| {
        if topic == topics::AGENT_SYSTEM_PROMPT {
            calls_ref.fetch_add(1, Ordering::SeqCst);
        }
        if topic == topics::AGENT_PRE_MODEL {
            let payload: PreModelPayload = serde_json::from_value(data.clone()).ok()?;
            seen_ref
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(payload);
        }
        Some(data)
    }));

    host.push_completion(CompleteRes {
        content: "ok".to_owned(),
        tool_calls: Vec::new(),
        finish_reason: "stop".to_owned(),
        usage: None,
    });

    let res = block_on(driver::run_turn(&host, turn_req("mock"))).unwrap();
    assert_eq!(
        res.phase,
        LoopPhase::Completed {
            answer: "ok".to_owned()
        }
    );
    assert_eq!(prompt_calls.load(Ordering::SeqCst), 0);
    let seen = seen_pre_model
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].head_system_prompt, None);
    assert_eq!(seen[0].current_system_prompt, None);
}
