use nacho_contracts::agent::{
    LoopCheckpoint, LoopPhase, PromptUsage, ResumeReq, RunTurnReq, TurnRes,
};
use nacho_contracts::exec::{CodeModeRunReq, CodeModeRunRes};
use nacho_contracts::llm::{CompleteReq, CompleteRes, TokenUsage, ToolDef};
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes, ListToolsReq, ListToolsRes};
use nacho_contracts::{services, topics};
use serde_json::{Value, json};

use crate::attachments;
use crate::compact;
use crate::external::{self, ExternalRun};
use crate::hooks::{self, TurnAdmission};
use crate::host::{Host, HostError, call_json};
use crate::machine::{self, Advance, ExecCall};
use crate::store;

const CODE_EXEC: &str = "code_exec";
const MOCK_PROVIDER: &str = "mock";

struct DriveState {
    last_pre_model_step: Option<u32>,
    compact_failed: bool,
}

pub(crate) async fn run_turn<H: Host>(
    host: &H,
    mut request: RunTurnReq,
) -> Result<TurnRes, HostError> {
    resolve_turn_attachments(host, &mut request).await;
    let previous = store::load(host, &request.session_id).await?;
    let turn_id = machine::next_turn_id(previous.as_ref());
    let external_service = match hooks::emit_pre_turn(host, &request, turn_id).await? {
        TurnAdmission::Admit {
            model_config,
            external_service,
        } => {
            request.model_config = model_config;
            external_service
        }
        TurnAdmission::Deny(reason) => {
            return deny_turn(host, previous, &request, turn_id, reason).await;
        }
    };
    if external_service.is_some() && request.step_budget == Some(0) {
        return Err(HostError::new(
            "unsupported_step_budget",
            "external turns require a nonzero step budget",
        ));
    }
    let fresh = previous
        .as_ref()
        .is_none_or(|checkpoint| checkpoint.messages.is_empty());
    let external_fresh = is_external_fresh(previous.as_ref(), external_service.as_deref(), fresh);
    let mut checkpoint = machine::new_turn(previous, &request);
    checkpoint.external_service = external_service;
    if fresh && checkpoint.model_config.provider != MOCK_PROVIDER {
        hooks::inject_system_prompt(host, &mut checkpoint).await?;
    }
    store::save(host, &checkpoint).await?;
    store::start_turn(host, &checkpoint.session_id).await;
    let result = run_admitted_turn(host, checkpoint, &request, external_fresh).await;
    store::finish_turn(host, &request.session_id).await;
    result
}

async fn run_admitted_turn<H: Host>(
    host: &H,
    checkpoint: LoopCheckpoint,
    request: &RunTurnReq,
    external_fresh: bool,
) -> Result<TurnRes, HostError> {
    append_user_turn(host, &checkpoint.session_id, request).await?;
    emit_ui(host, &checkpoint).await;
    execute_turn(host, checkpoint, request, external_fresh).await
}

fn is_external_fresh(
    previous: Option<&LoopCheckpoint>,
    external_service: Option<&str>,
    fresh: bool,
) -> bool {
    fresh
        || previous.is_none_or(|checkpoint| {
            !matches!(checkpoint.phase, LoopPhase::Completed { .. })
                || checkpoint.external_service.as_deref() != external_service
                || checkpoint
                    .messages
                    .last()
                    .is_none_or(|message| message.role != "assistant")
        })
}

async fn deny_turn<H: Host>(
    host: &H,
    previous: Option<LoopCheckpoint>,
    request: &RunTurnReq,
    turn_id: u64,
    reason: String,
) -> Result<TurnRes, HostError> {
    let checkpoint = machine::denied_turn(previous, &request.session_id, turn_id, &reason);
    store::save(host, &checkpoint).await?;
    append_user_turn(host, &checkpoint.session_id, request).await?;
    on_failure(host, &checkpoint, &reason, Some("turn_aborted")).await?;
    Ok(machine::turn_response(&checkpoint, 0))
}

async fn execute_turn<H: Host>(
    host: &H,
    mut checkpoint: LoopCheckpoint,
    request: &RunTurnReq,
    fresh: bool,
) -> Result<TurnRes, HostError> {
    if let Some(service) = checkpoint.external_service.clone() {
        let params = ExternalRun {
            service: &service,
            request,
            fresh,
        };
        return external::run(host, &mut checkpoint, params).await;
    }
    drive(host, checkpoint, request.step_budget).await
}

async fn resolve_turn_attachments<H: Host>(host: &H, request: &mut RunTurnReq) {
    if request.attachments.is_empty() {
        return;
    }
    let taken = std::mem::take(&mut request.attachments);
    let (suffix, extra_images) = attachments::resolve(
        host,
        &request.session_id,
        taken,
        request.supports_vision.unwrap_or(true),
        request.images.len(),
    )
    .await;
    attachments::append(&mut request.prompt, &suffix);
    request.images.extend(extra_images);
}

async fn append_user_turn<H: Host>(
    host: &H,
    session_id: &str,
    request: &RunTurnReq,
) -> Result<(), HostError> {
    let payload = if request.images.is_empty() {
        json!({"role": "user", "content": request.prompt})
    } else {
        json!({"role": "user", "content": request.prompt, "images": request.images})
    };
    store::append(host, session_id, "user_message", payload).await
}

pub(crate) async fn resume<H: Host>(host: &H, request: ResumeReq) -> Result<TurnRes, HostError> {
    let mut checkpoint = store::load(host, &request.session_id)
        .await?
        .ok_or_else(|| {
            HostError::new(
                "no_checkpoint",
                format!("no checkpoint for session {}", request.session_id),
            )
        })?;
    if machine::terminal(&checkpoint.phase) {
        return Ok(machine::turn_response(&checkpoint, 0));
    }
    if checkpoint.external_service.is_some() {
        return fail_interrupted_external(host, &mut checkpoint).await;
    }
    store::resume_turn(host, &checkpoint.session_id, checkpoint.step).await;
    emit_ui(host, &checkpoint).await;
    let result = drive(host, checkpoint, request.step_budget).await;
    store::finish_turn(host, &request.session_id).await;
    result
}

async fn fail_interrupted_external<H: Host>(
    host: &H,
    checkpoint: &mut LoopCheckpoint,
) -> Result<TurnRes, HostError> {
    if store::status(host, &checkpoint.session_id).await?.running {
        return Err(compact::busy(&checkpoint.session_id));
    }
    let error = "external turn interrupted and cannot be resumed";
    machine::set_failed(checkpoint, error);
    store::save(host, checkpoint).await?;
    on_failure(host, checkpoint, error, Some("external_turn_interrupted")).await?;
    store::finish_turn(host, &checkpoint.session_id).await;
    Ok(machine::turn_response(checkpoint, 0))
}

async fn drive<H: Host>(
    host: &H,
    mut checkpoint: LoopCheckpoint,
    budget: Option<u32>,
) -> Result<TurnRes, HostError> {
    let mut steps = 0;
    let mut state = DriveState {
        last_pre_model_step: None,
        compact_failed: false,
    };
    while !machine::terminal(&checkpoint.phase) && within_budget(budget, steps) {
        if store::is_cancelled(host, &checkpoint.session_id).await {
            cancelled(host, &mut checkpoint).await?;
            break;
        }
        if !step_once(host, &mut checkpoint, &mut state).await? {
            break;
        }
        steps += 1;
        if machine::terminal(&checkpoint.phase) {
            break;
        }
        store::touch(host, &checkpoint).await;
        emit_ui(host, &checkpoint).await;
    }
    Ok(machine::turn_response(&checkpoint, steps))
}

fn within_budget(budget: Option<u32>, steps: u32) -> bool {
    budget.is_none_or(|limit| steps < limit)
}

async fn step_once<H: Host>(
    host: &H,
    checkpoint: &mut LoopCheckpoint,
    state: &mut DriveState,
) -> Result<bool, HostError> {
    match checkpoint.phase.clone() {
        LoopPhase::PendingModel => model_step(host, checkpoint, state).await?,
        LoopPhase::PendingExec { call_id, .. } => match pending_exec(checkpoint, &call_id) {
            Ok(call) => exec_step(host, checkpoint, call).await?,
            Err(error) => abandon_call(host, checkpoint, error).await?,
        },
        _ => return Ok(false),
    }
    Ok(true)
}

async fn abandon_call<H: Host>(
    host: &H,
    checkpoint: &mut LoopCheckpoint,
    error: HostError,
) -> Result<(), HostError> {
    machine::set_failed(checkpoint, &error.message);
    store::save(host, checkpoint).await?;
    on_failure(host, checkpoint, &error.message, None).await
}

fn pending_exec(checkpoint: &LoopCheckpoint, call_id: &str) -> Result<ExecCall, HostError> {
    let call = machine::pending_call(checkpoint, call_id).ok_or_else(|| {
        HostError::new(
            "missing_tool_call",
            format!("missing pending tool call {call_id}"),
        )
    })?;
    machine::exec_call(&call).map_err(|error| HostError::new("invalid_tool_call", error))
}

fn prompt_usage(request: &CompleteReq, response: &CompleteRes) -> Option<PromptUsage> {
    response.usage.as_ref().map(|usage| PromptUsage {
        prompt_tokens: usage.prompt_tokens,
        message_count: compact::count(&request.messages),
    })
}

async fn prepare_pre_model<H: Host>(
    host: &H,
    checkpoint: &mut LoopCheckpoint,
    state: &mut DriveState,
) -> Result<(), HostError> {
    if state.last_pre_model_step == Some(checkpoint.step) {
        return Ok(());
    }
    state.last_pre_model_step = Some(checkpoint.step);
    let pending = hooks::collect_pre_model(host, checkpoint).await?;
    if !pending.is_empty() {
        hooks::commit_pre_model(host, checkpoint, pending).await?;
        emit_ui(host, checkpoint).await;
    }
    Ok(())
}

async fn model_step<H: Host>(
    host: &H,
    checkpoint: &mut LoopCheckpoint,
    state: &mut DriveState,
) -> Result<(), HostError> {
    compact::compact_if_needed(host, checkpoint, &mut state.compact_failed).await;
    prepare_pre_model(host, checkpoint, state).await?;
    emit_thinking(host, checkpoint).await;
    store::clear_stream(host, &checkpoint.session_id).await;
    let tools = match tool_definitions(host, &checkpoint.session_id).await {
        Ok(tools) => tools,
        Err(error) => return abandon_call(host, checkpoint, error).await,
    };
    let request = CompleteReq {
        config: checkpoint.model_config.clone(),
        messages: hooks::messages_for_model(checkpoint),
        tools,
        stream_session_id: stream_session(checkpoint),
        headers: Default::default(),
    };
    if store::is_cancelled(host, &checkpoint.session_id).await {
        return cancelled(host, checkpoint).await;
    }
    let result = call_json::<_, _, CompleteRes>(host, services::LLM, "complete", &request).await;
    store::clear_stream(host, &checkpoint.session_id).await;
    finish_model_step(
        host,
        checkpoint,
        &request,
        result,
        &mut state.last_pre_model_step,
    )
    .await
}

async fn finish_model_step<H: Host>(
    host: &H,
    checkpoint: &mut LoopCheckpoint,
    request: &CompleteReq,
    result: Result<CompleteRes, HostError>,
    last_pre_model_step: &mut Option<u32>,
) -> Result<(), HostError> {
    match result {
        Ok(response) => {
            let token_usage = response.usage.clone();
            let usage = prompt_usage(request, &response);
            let advance = machine::accept_model(checkpoint, response);
            checkpoint.prompt_usage = usage.or(checkpoint.prompt_usage);
            persist_model(host, checkpoint, advance, token_usage, last_pre_model_step).await
        }
        Err(error) => recover_model_error(host, checkpoint, error).await,
    }
}

fn stream_session(checkpoint: &LoopCheckpoint) -> Option<String> {
    if checkpoint.model_config.provider == MOCK_PROVIDER {
        None
    } else {
        Some(checkpoint.session_id.clone())
    }
}

async fn tool_definitions<H: Host>(host: &H, session_id: &str) -> Result<Vec<ToolDef>, HostError> {
    let req = ListToolsReq {
        session_id: Some(session_id.to_owned()),
        host_only: false,
    };
    let tools = match call_json::<_, _, ListToolsRes>(host, services::TOOLS, "list_defs", &req).await
    {
        Ok(response) => response.tools,
        Err(error) if service_unavailable(&error, services::TOOLS) => Vec::new(),
        Err(error) => return Err(error),
    };
    if !tools.is_empty() {
        return Ok(tools);
    }
    Ok(
        call_json::<_, _, ToolDef>(host, services::CODEMODE, "tool_def", &Value::Null)
            .await
            .map(|tool| vec![tool])
            .unwrap_or_default(),
    )
}

fn service_unavailable(error: &HostError, service: &str) -> bool {
    matches!(error.code.as_str(), "service_not_found" | "unknown_service")
        || (error.message.contains("not found") && error.message.contains(service))
}

async fn persist_model<H: Host>(
    host: &H,
    checkpoint: &mut LoopCheckpoint,
    advance: Advance,
    token_usage: Option<TokenUsage>,
    last_pre_model_step: &mut Option<u32>,
) -> Result<(), HostError> {
    if store::is_cancelled(host, &checkpoint.session_id).await {
        return stop_after_model(host, checkpoint, advance, token_usage).await;
    }
    store::save(host, checkpoint).await?;
    match advance {
        Advance::Exec(Some(text)) => {
            on_assistant_prelude(host, checkpoint, text, token_usage).await
        }
        Advance::Exec(None) => append_step_usage(host, checkpoint, token_usage).await,
        Advance::Done(answer) => {
            on_done(host, checkpoint, answer, token_usage, last_pre_model_step).await
        }
        Advance::Failed(error) => {
            append_step_usage(host, checkpoint, token_usage).await?;
            on_failure(host, checkpoint, &error, None).await
        }
    }
}

async fn stop_after_model<H: Host>(
    host: &H,
    checkpoint: &mut LoopCheckpoint,
    advance: Advance,
    token_usage: Option<TokenUsage>,
) -> Result<(), HostError> {
    if let Advance::Done(text) | Advance::Exec(Some(text)) = advance
        && !text.trim().is_empty()
    {
        on_assistant_prelude(host, checkpoint, text, token_usage).await?;
    } else {
        append_step_usage(host, checkpoint, token_usage).await?;
    }
    cancelled(host, checkpoint).await
}

fn assistant_event(content: &str, token_usage: Option<TokenUsage>) -> Value {
    let mut event = json!({"role": "assistant", "content": content});
    if let Some(usage) = token_usage
        && let Some(obj) = event.as_object_mut()
    {
        obj.insert("usage".to_owned(), json!(usage));
    }
    event
}

async fn append_step_usage<H: Host>(
    host: &H,
    checkpoint: &LoopCheckpoint,
    token_usage: Option<TokenUsage>,
) -> Result<(), HostError> {
    let Some(usage) = token_usage else {
        return Ok(());
    };
    let event = json!({
        "turn_id": checkpoint.turn_id,
        "step": checkpoint.step,
        "usage": usage,
    });
    store::append(host, &checkpoint.session_id, "model_usage", event).await
}

async fn on_assistant_prelude<H: Host>(
    host: &H,
    checkpoint: &LoopCheckpoint,
    content: String,
    token_usage: Option<TokenUsage>,
) -> Result<(), HostError> {
    let event = assistant_event(&content, token_usage);
    store::append(host, &checkpoint.session_id, "assistant_message", event).await?;
    emit_ui(host, checkpoint).await;
    Ok(())
}

async fn emit_tool_call<H: Host>(
    host: &H,
    checkpoint: &LoopCheckpoint,
    call: &ExecCall,
) -> Result<(), HostError> {
    let payload = json!({
        "call_id": &call.call_id,
        "name": &call.name,
        "arguments": &call.arguments,
        "code": &call.code,
        "language": &call.language,
        "backend": call.backend
    });
    store::append(host, &checkpoint.session_id, "tool_call", payload.clone()).await?;
    let _ = host.emit(topics::AGENT_TOOL_CALL, payload).await;
    let _ = host
        .emit(topics::AGENT_STEP, step_payload(checkpoint))
        .await;
    emit_ui(host, checkpoint).await;
    Ok(())
}

async fn on_done<H: Host>(
    host: &H,
    checkpoint: &mut LoopCheckpoint,
    answer: String,
    token_usage: Option<TokenUsage>,
    last_pre_model_step: &mut Option<u32>,
) -> Result<(), HostError> {
    if !answer.trim().is_empty() {
        let event = assistant_event(&answer, token_usage);
        store::append(host, &checkpoint.session_id, "assistant_message", event).await?;
    } else {
        append_step_usage(host, checkpoint, token_usage).await?;
    }
    if !store::is_cancelled(host, &checkpoint.session_id).await
        && checkpoint.step < checkpoint.max_steps
        && *last_pre_model_step != Some(checkpoint.step)
    {
        *last_pre_model_step = Some(checkpoint.step);
        let pending = hooks::collect_pre_model(host, checkpoint).await?;
        if !pending.is_empty() {
            checkpoint.phase = LoopPhase::PendingModel;
            hooks::commit_pre_model(host, checkpoint, pending).await?;
            emit_ui(host, checkpoint).await;
            return Ok(());
        }
    }
    if answer.trim().is_empty() {
        let event = json!({
            "role": "system",
            "content": "Model finished without returning a response."
        });
        store::append(host, &checkpoint.session_id, "error", event).await?;
    }
    let payload = json!({
        "session_id": &checkpoint.session_id,
        "turn_id": checkpoint.turn_id,
        "answer": answer
    });
    let _ = host.emit(topics::AGENT_DONE, payload).await;
    emit_ui(host, checkpoint).await;
    Ok(())
}

pub(crate) async fn on_failure<H: Host>(
    host: &H,
    checkpoint: &LoopCheckpoint,
    error: &str,
    error_code: Option<&str>,
) -> Result<(), HostError> {
    let event = json!({"role": "system", "content": error});
    store::append(host, &checkpoint.session_id, "error", event).await?;
    let mut payload = json!({
        "session_id": &checkpoint.session_id,
        "turn_id": checkpoint.turn_id,
        "error": error
    });
    if let Some(code) = error_code.map(str::trim).filter(|code| !code.is_empty()) {
        payload["error_code"] = json!(code);
    }
    if let Some(id) = checkpoint
        .model_config
        .account_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        payload["account_id"] = json!(id);
    }
    let _ = host.emit(topics::AGENT_DONE, payload).await;
    emit_ui(host, checkpoint).await;
    Ok(())
}

async fn exec_step<H: Host>(
    host: &H,
    checkpoint: &mut LoopCheckpoint,
    call: ExecCall,
) -> Result<(), HostError> {
    emit_tool_call(host, checkpoint, &call).await?;
    let started_ms = host.now_ms();
    let lookup = lookup_tool(host, &checkpoint.session_id, &call.name).await;
    if store::is_cancelled(host, &checkpoint.session_id).await {
        return cancelled(host, checkpoint).await;
    }
    let (result, ok) = match execute_call(host, checkpoint, &call, lookup).await {
        Ok(value) => {
            let ok = value.get("ok").and_then(Value::as_bool).unwrap_or(true);
            (value, ok)
        }
        Err(error) => (failure_value(&error.message), false),
    };
    let duration_ms = started_ms
        .zip(host.now_ms())
        .map(|(start, end)| end.saturating_sub(start));
    if store::is_cancelled(host, &checkpoint.session_id).await {
        return cancelled(host, checkpoint).await;
    }
    let serialized = serde_json::to_string(&result).unwrap_or_default();
    let next_phase = machine::accept_tool_result(checkpoint, &call.call_id, &serialized);
    store::save(host, checkpoint).await?;
    let payload = tool_result_payload(&call, ok, duration_ms, result);
    store::append(host, &checkpoint.session_id, "tool_result", payload.clone()).await?;
    let _ = host.emit(topics::AGENT_TOOL_RESULT, payload).await;
    let _ = host
        .emit(topics::AGENT_STEP, step_payload(checkpoint))
        .await;
    if let LoopPhase::Failed { error } = next_phase {
        return on_failure(host, checkpoint, &error, None).await;
    }
    emit_ui(host, checkpoint).await;
    Ok(())
}

fn tool_result_payload(
    call: &ExecCall,
    ok: bool,
    duration_ms: Option<u64>,
    result: Value,
) -> Value {
    let backend = result
        .get("backend_used")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let mut payload = json!({
        "call_id": call.call_id,
        "name": call.name,
        "ok": ok,
        "result": result,
    });
    if let Some(obj) = payload.as_object_mut() {
        if let Some(ms) = duration_ms {
            obj.insert("duration_ms".to_owned(), json!(ms));
        }
        if let Some(backend_used) = backend {
            obj.insert("backend_used".to_owned(), json!(backend_used));
        }
    }
    payload
}

fn failure_value(message: &str) -> Value {
    json!({"ok": false, "summary": "tool failed", "output": message})
}

enum ToolLookup {
    Exposed,
    FallbackCodemode,
    Unavailable,
}

async fn execute_call<H: Host>(
    host: &H,
    checkpoint: &LoopCheckpoint,
    call: &ExecCall,
    lookup: Result<ToolLookup, HostError>,
) -> Result<Value, HostError> {
    match lookup? {
        ToolLookup::Exposed => invoke_tool(host, checkpoint, call).await,
        ToolLookup::FallbackCodemode if call.name == CODE_EXEC => {
            run_code(host, checkpoint, call).await
        }
        ToolLookup::FallbackCodemode | ToolLookup::Unavailable => Err(HostError::new(
            "tool_unavailable",
            format!("tool {} is not available", call.name),
        )),
    }
}

async fn lookup_tool<H: Host>(
    host: &H,
    session_id: &str,
    name: &str,
) -> Result<ToolLookup, HostError> {
    let req = ListToolsReq {
        session_id: Some(session_id.to_owned()),
        host_only: false,
    };
    let tools =
        match call_json::<_, _, ListToolsRes>(host, services::TOOLS, "list_defs", &req).await {
            Ok(response) => response.tools,
            Err(error) if service_unavailable(&error, services::TOOLS) => {
                return Ok(ToolLookup::FallbackCodemode);
            }
            Err(error) => return Err(error),
        };
    if tools.iter().any(|tool| tool.name == name) {
        Ok(ToolLookup::Exposed)
    } else if tools.is_empty() {
        Ok(ToolLookup::FallbackCodemode)
    } else {
        Ok(ToolLookup::Unavailable)
    }
}

async fn invoke_tool<H: Host>(
    host: &H,
    checkpoint: &LoopCheckpoint,
    call: &ExecCall,
) -> Result<Value, HostError> {
    let request = InvokeToolReq {
        session_id: checkpoint.session_id.clone(),
        tool_name: call.name.clone(),
        arguments: call.arguments.clone(),
        host_only: false,
    };
    let response: InvokeToolRes = call_json(host, services::TOOLS, "invoke", &request).await?;
    serde_json::to_value(&response)
        .map_err(|error| HostError::new("tool_encode", error.to_string()))
}

async fn run_code<H: Host>(
    host: &H,
    checkpoint: &LoopCheckpoint,
    call: &ExecCall,
) -> Result<Value, HostError> {
    let request = CodeModeRunReq {
        session_id: checkpoint.session_id.clone(),
        code: call.code.clone(),
        language: call.language.clone(),
        backend: call.backend,
        timeout_ms: None,
    };
    let response: CodeModeRunRes = call_json(host, services::CODEMODE, "run", &request).await?;
    let ok = response.exit_code == 0;
    let mut value = serde_json::to_value(&response)
        .map_err(|error| HostError::new("exec_encode", error.to_string()))?;
    if let Value::Object(map) = &mut value {
        map.insert("ok".to_owned(), json!(ok));
    }
    Ok(value)
}

async fn recover_model_error<H: Host>(
    host: &H,
    checkpoint: &mut LoopCheckpoint,
    host_error: HostError,
) -> Result<(), HostError> {
    let error = format!("model error: {}", host_error.message);
    machine::set_failed(checkpoint, &error);
    store::save(host, checkpoint).await?;
    store::clear_stream(host, &checkpoint.session_id).await;
    on_failure(host, checkpoint, &error, Some(&host_error.code)).await?;
    store::finish_turn(host, &checkpoint.session_id).await;
    Ok(())
}

pub(crate) async fn cancelled<H: Host>(
    host: &H,
    checkpoint: &mut LoopCheckpoint,
) -> Result<(), HostError> {
    machine::set_completed(checkpoint, "Stopped.");
    store::save(host, checkpoint).await?;
    store::clear_stream(host, &checkpoint.session_id).await;
    store::clear_steer(host, &checkpoint.session_id).await;
    let payload = json!({
        "session_id": &checkpoint.session_id,
        "turn_id": checkpoint.turn_id,
        "answer": "Stopped."
    });
    store::append(host, &checkpoint.session_id, "cancelled", payload.clone()).await?;
    let _ = host.emit(topics::AGENT_CANCELLED, payload.clone()).await;
    let _ = host.emit(topics::AGENT_DONE, payload).await;
    emit_ui(host, checkpoint).await;
    Ok(())
}

pub(crate) async fn emit_thinking<H: Host>(host: &H, checkpoint: &LoopCheckpoint) {
    let payload = json!({
        "session_id": &checkpoint.session_id,
        "turn_id": checkpoint.turn_id,
        "step": checkpoint.step
    });
    let _ = host.emit(topics::AGENT_THINKING, payload).await;
}

pub(crate) async fn emit_ui<H: Host>(host: &H, checkpoint: &LoopCheckpoint) {
    let _ = host
        .emit(topics::UI_UPDATED, step_payload(checkpoint))
        .await;
}

fn step_payload(checkpoint: &LoopCheckpoint) -> Value {
    json!({
        "session_id": &checkpoint.session_id,
        "turn_id": checkpoint.turn_id,
        "step": checkpoint.step,
        "phase": &checkpoint.phase
    })
}
