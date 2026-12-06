use std::collections::HashSet;

use nacho_contracts::agent::{LoopCheckpoint, LoopPhase, RunTurnReq, TurnRes};
#[cfg(test)]
use nacho_contracts::exec::CodeModeRunRes;
use nacho_contracts::exec::ExecBackendHint;
use nacho_contracts::llm::{ChatMessage, CompleteRes, ImageAttachment, ModelConfig, ToolCall};
use serde::Deserialize;
use serde_json::Value;

const CODE_EXEC: &str = "code_exec";
const DEFAULT_LANGUAGE: &str = "nacho-script";
const MAX_STEPS_ERROR: &str = "max steps exceeded";
const NOT_RUN_STEP_LIMIT: &str = "not run: step limit reached";
const NOT_RUN_INVALID_CALL: &str = "not run: invalid tool call";
const NO_RESULT_FAILED: &str = "no result: turn failed";
const NO_RESULT_STOPPED: &str = "no result: turn stopped";
const NO_RESULT_INTERRUPTED: &str = "no result: previous turn was interrupted";

pub(crate) struct ExecCall {
    pub call_id: String,
    pub name: String,
    pub arguments: Value,
    pub code: String,
    pub language: String,
    pub backend: ExecBackendHint,
}

pub(crate) enum Advance {
    Exec(Option<String>),
    Done(String),
    Failed(String),
}

#[derive(Deserialize)]
struct ToolArgs {
    #[serde(default, alias = "command")]
    code: Option<String>,
    #[serde(default)]
    language: Option<String>,
    #[serde(default)]
    backend: Option<ExecBackendHint>,
}

pub(crate) fn next_turn_id(previous: Option<&LoopCheckpoint>) -> u64 {
    previous.map_or(1, |checkpoint| checkpoint.turn_id + 1)
}

pub(crate) fn new_turn(previous: Option<LoopCheckpoint>, request: &RunTurnReq) -> LoopCheckpoint {
    let turn_id = next_turn_id(previous.as_ref());
    let prompt_usage = previous
        .as_ref()
        .and_then(|checkpoint| checkpoint.prompt_usage);
    let (mut messages, drop_on_compaction_indices) = previous
        .map(|checkpoint| (checkpoint.messages, checkpoint.drop_on_compaction_indices))
        .unwrap_or_default();
    answer_pending_calls(&mut messages, NO_RESULT_INTERRUPTED);
    let mut checkpoint = LoopCheckpoint {
        session_id: request.session_id.clone(),
        turn_id,
        step: 0,
        max_steps: request.max_steps,
        phase: LoopPhase::PendingModel,
        messages,
        drop_on_compaction_indices,
        model_config: request.model_config.clone(),
        supports_vision: request.supports_vision,
        context_window: request.context_window,
        prompt_usage,
    };
    checkpoint.messages.push(ChatMessage {
        role: "user".to_owned(),
        content: request.prompt.clone(),
        images: request.images.clone(),
        tool_calls: Vec::new(),
        tool_call_id: None,
    });
    checkpoint
}

pub(crate) fn denied_turn(
    previous: Option<LoopCheckpoint>,
    session_id: &str,
    turn_id: u64,
    reason: &str,
) -> LoopCheckpoint {
    LoopCheckpoint {
        turn_id,
        step: 0,
        phase: LoopPhase::Failed {
            error: reason.to_owned(),
        },
        ..previous.unwrap_or_else(|| LoopCheckpoint {
            session_id: session_id.to_owned(),
            turn_id,
            step: 0,
            max_steps: 0,
            phase: LoopPhase::Idle,
            messages: Vec::new(),
            drop_on_compaction_indices: Vec::new(),
            model_config: ModelConfig {
                provider: String::new(),
                model: String::new(),
                base_url: None,
                api_key: None,
                max_tokens: None,
                reasoning_effort: None,
                account_id: None,
            },
            supports_vision: None,
            context_window: None,
            prompt_usage: None,
        })
    }
}

pub(crate) fn terminal(phase: &LoopPhase) -> bool {
    matches!(
        phase,
        LoopPhase::Completed { .. } | LoopPhase::Failed { .. }
    )
}

pub(crate) fn turn_response(checkpoint: &LoopCheckpoint, steps_executed: u32) -> TurnRes {
    TurnRes {
        session_id: checkpoint.session_id.clone(),
        turn_id: checkpoint.turn_id,
        step: checkpoint.step,
        phase: checkpoint.phase.clone(),
        steps_executed,
    }
}

pub(crate) fn accept_model(checkpoint: &mut LoopCheckpoint, response: CompleteRes) -> Advance {
    checkpoint.messages.push(assistant_message(&response));
    checkpoint.step += 1;
    let prelude = (!response.content.trim().is_empty()).then_some(response.content.clone());
    match response.tool_calls.first() {
        Some(call) => start_exec(checkpoint, call, prelude),
        None => complete(checkpoint, response.content),
    }
}

pub(crate) fn accept_tool_result(
    checkpoint: &mut LoopCheckpoint,
    call_id: &str,
    output: &str,
    images: Vec<ImageAttachment>,
) -> LoopPhase {
    checkpoint
        .messages
        .push(tool_message(call_id, output, images));
    checkpoint.step += 1;
    if checkpoint.step >= checkpoint.max_steps {
        answer_pending_calls(&mut checkpoint.messages, NOT_RUN_STEP_LIMIT);
        checkpoint.phase = LoopPhase::Failed {
            error: MAX_STEPS_ERROR.to_owned(),
        };
        return checkpoint.phase.clone();
    }
    match next_pending_call(&checkpoint.messages) {
        Some(call) => match exec_call(&call) {
            Ok(exec) => {
                checkpoint.phase = pending_phase(&exec);
            }
            Err(error) => {
                answer_pending_calls(&mut checkpoint.messages, NOT_RUN_INVALID_CALL);
                checkpoint.phase = failed_phase(error);
            }
        },
        None => checkpoint.phase = LoopPhase::PendingModel,
    }
    checkpoint.phase.clone()
}

#[cfg(test)]
pub(crate) fn accept_exec(
    checkpoint: &mut LoopCheckpoint,
    call_id: &str,
    result: &CodeModeRunRes,
) -> LoopPhase {
    let output = serde_json::to_string(result).unwrap_or_default();
    accept_tool_result(checkpoint, call_id, &output, Vec::new())
}

pub(crate) fn exec_call(call: &ToolCall) -> Result<ExecCall, String> {
    let arguments: Value = serde_json::from_str(&call.arguments)
        .map_err(|error| format!("invalid {} arguments: {error}", call.name))?;
    if call.name == CODE_EXEC {
        let parsed: ToolArgs = serde_json::from_value(arguments.clone()).unwrap_or(ToolArgs {
            code: None,
            language: None,
            backend: None,
        });
        return Ok(ExecCall {
            call_id: call.id.clone(),
            name: call.name.clone(),
            arguments,
            code: parsed.code.unwrap_or_default(),
            language: parsed
                .language
                .unwrap_or_else(|| DEFAULT_LANGUAGE.to_owned()),
            backend: parsed.backend.unwrap_or_default(),
        });
    }
    Ok(ExecCall {
        call_id: call.id.clone(),
        name: call.name.clone(),
        code: arguments.to_string(),
        arguments,
        language: call.name.clone(),
        backend: ExecBackendHint::Auto,
    })
}

pub(crate) fn pending_call(checkpoint: &LoopCheckpoint, call_id: &str) -> Option<ToolCall> {
    checkpoint
        .messages
        .iter()
        .rev()
        .filter(|message| message.role == "assistant")
        .flat_map(|message| message.tool_calls.iter())
        .find(|call| call.id == call_id)
        .cloned()
}

pub(crate) fn set_failed(checkpoint: &mut LoopCheckpoint, error: &str) {
    answer_pending_calls(&mut checkpoint.messages, NO_RESULT_FAILED);
    checkpoint.phase = failed_phase(error.to_owned());
}

pub(crate) fn set_completed(checkpoint: &mut LoopCheckpoint, answer: &str) {
    answer_pending_calls(&mut checkpoint.messages, NO_RESULT_STOPPED);
    checkpoint.phase = LoopPhase::Completed {
        answer: answer.to_owned(),
    };
}

fn tool_message(call_id: &str, content: &str, images: Vec<ImageAttachment>) -> ChatMessage {
    ChatMessage {
        role: "tool".to_owned(),
        content: content.to_owned(),
        images,
        tool_calls: Vec::new(),
        tool_call_id: Some(call_id.to_owned()),
    }
}

fn answer_pending_calls(messages: &mut Vec<ChatMessage>, reason: &str) {
    while let Some(call) = next_pending_call(messages) {
        messages.push(tool_message(&call.id, reason, Vec::new()));
    }
}

fn next_pending_call(messages: &[ChatMessage]) -> Option<ToolCall> {
    let results = messages
        .iter()
        .rev()
        .take_while(|message| message.role == "tool")
        .count();
    let split = messages.len() - results;
    let assistant = messages.get(split.checked_sub(1)?)?;
    let answered: HashSet<&str> = messages[split..]
        .iter()
        .filter_map(|message| message.tool_call_id.as_deref())
        .collect();
    assistant
        .tool_calls
        .iter()
        .find(|call| !answered.contains(call.id.as_str()))
        .cloned()
}

fn assistant_message(response: &CompleteRes) -> ChatMessage {
    ChatMessage {
        role: "assistant".to_owned(),
        content: response.content.clone(),
        images: Vec::new(),
        tool_calls: response.tool_calls.clone(),
        tool_call_id: None,
    }
}

fn pending_phase(exec: &ExecCall) -> LoopPhase {
    LoopPhase::PendingExec {
        call_id: exec.call_id.clone(),
        code: exec.code.clone(),
        language: exec.language.clone(),
        backend: exec.backend,
    }
}

fn start_exec(
    checkpoint: &mut LoopCheckpoint,
    call: &ToolCall,
    prelude: Option<String>,
) -> Advance {
    match exec_call(call) {
        Ok(exec) => {
            checkpoint.phase = pending_phase(&exec);
            Advance::Exec(prelude)
        }
        Err(error) => fail(checkpoint, error),
    }
}

fn complete(checkpoint: &mut LoopCheckpoint, answer: String) -> Advance {
    checkpoint.phase = LoopPhase::Completed {
        answer: answer.clone(),
    };
    Advance::Done(answer)
}

fn fail(checkpoint: &mut LoopCheckpoint, error: String) -> Advance {
    answer_pending_calls(&mut checkpoint.messages, NOT_RUN_INVALID_CALL);
    checkpoint.phase = failed_phase(error.clone());
    Advance::Failed(error)
}

fn failed_phase(error: String) -> LoopPhase {
    LoopPhase::Failed { error }
}
