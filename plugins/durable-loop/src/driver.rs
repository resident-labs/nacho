use nacho_contracts::agent::{LoopCheckpoint, LoopPhase, ResumeReq, RunTurnReq, TurnRes};
use nacho_contracts::exec::{CodeModeRunReq, CodeModeRunRes};
use nacho_contracts::llm::{ChatMessage, CompleteReq, CompleteRes, ToolDef};
use nacho_contracts::projects::{GetSessionProjectReq, ProjectInfo, SessionProjectRes};
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes, ListToolsRes};
use nacho_contracts::{services, topics};
use serde_json::{Value, json};

use crate::host::{Host, HostError, call_json};
use crate::machine::{self, Advance, ExecCall};
use crate::pre_model;
use crate::store;

const CODE_EXEC: &str = "code_exec";
const MOCK_PROVIDER: &str = "mock";

pub(crate) async fn run_turn<H: Host>(host: &H, request: RunTurnReq) -> Result<TurnRes, HostError> {
    let previous = store::load(host, &request.session_id).await?;
    let fresh = previous.is_none();
    let mut checkpoint = machine::new_turn(previous, &request);
    if fresh && request.model_config.provider != MOCK_PROVIDER {
        inject_system_prompt(host, &mut checkpoint).await;
    }
    store::save(host, &checkpoint).await?;
    store::start_turn(host, &checkpoint.session_id).await;
    let payload = if request.images.is_empty() {
        json!({"role": "user", "content": request.prompt})
    } else {
        json!({"role": "user", "content": request.prompt, "images": request.images})
    };
    store::append(host, &checkpoint.session_id, "user_message", payload).await?;
    emit_ui(host, &checkpoint).await;
    let result = drive(host, checkpoint, request.step_budget).await;
    store::finish_turn(host, &request.session_id).await;
    result
}

pub(crate) async fn resume<H: Host>(host: &H, request: ResumeReq) -> Result<TurnRes, HostError> {
    let checkpoint = store::load(host, &request.session_id)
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
    store::resume_turn(host, &checkpoint.session_id, checkpoint.step).await;
    emit_ui(host, &checkpoint).await;
    let result = drive(host, checkpoint, request.step_budget).await;
    store::finish_turn(host, &request.session_id).await;
    result
}

async fn drive<H: Host>(
    host: &H,
    mut checkpoint: LoopCheckpoint,
    budget: Option<u32>,
) -> Result<TurnRes, HostError> {
    let mut steps = 0;
    while !machine::terminal(&checkpoint.phase) && within_budget(budget, steps) {
        if store::is_cancelled(host, &checkpoint.session_id).await {
            cancelled(host, &mut checkpoint).await?;
            break;
        }
        if !step_once(host, &mut checkpoint).await? {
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

async fn step_once<H: Host>(host: &H, checkpoint: &mut LoopCheckpoint) -> Result<bool, HostError> {
    match checkpoint.phase.clone() {
        LoopPhase::PendingModel => model_step(host, checkpoint).await?,
        LoopPhase::PendingExec { call_id, .. } => {
            let call = pending_exec(checkpoint, &call_id)?;
            exec_step(host, checkpoint, call).await?;
        }
        _ => return Ok(false),
    }
    Ok(true)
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

async fn model_step<H: Host>(host: &H, checkpoint: &mut LoopCheckpoint) -> Result<(), HostError> {
    emit_thinking(host, checkpoint).await;
    store::clear_stream(host, &checkpoint.session_id).await;
    pre_model::apply_hook(host, checkpoint).await?;
    let request = CompleteReq {
        config: checkpoint.model_config.clone(),
        messages: checkpoint.messages.clone(),
        tools: tool_definitions(host).await,
        stream_session_id: stream_session(checkpoint),
    };
    let result = call_json::<_, _, CompleteRes>(host, services::LLM, "complete", &request).await;
    store::clear_stream(host, &checkpoint.session_id).await;
    match result {
        Ok(response) => {
            let advance = machine::accept_model(checkpoint, response);
            persist_model(host, checkpoint, advance).await
        }
        Err(error) => recover_model_error(host, checkpoint, error.message).await,
    }
}

fn stream_session(checkpoint: &LoopCheckpoint) -> Option<String> {
    if checkpoint.model_config.provider == MOCK_PROVIDER {
        None
    } else {
        Some(checkpoint.session_id.clone())
    }
}

async fn tool_definitions<H: Host>(host: &H) -> Vec<ToolDef> {
    let tools = call_json::<_, _, ListToolsRes>(host, services::TOOLS, "list_defs", &Value::Null)
        .await
        .ok()
        .map(|response| response.tools)
        .unwrap_or_default();
    if !tools.is_empty() {
        return tools;
    }
    call_json::<_, _, ToolDef>(host, services::CODEMODE, "tool_def", &Value::Null)
        .await
        .map(|tool| vec![tool])
        .unwrap_or_default()
}

async fn persist_model<H: Host>(
    host: &H,
    checkpoint: &LoopCheckpoint,
    advance: Advance,
) -> Result<(), HostError> {
    store::save(host, checkpoint).await?;
    match advance {
        Advance::Exec(Some(text)) => on_assistant_prelude(host, checkpoint, text).await,
        Advance::Exec(None) => Ok(()),
        Advance::Done(answer) => on_done(host, checkpoint, answer).await,
        Advance::Failed(error) => on_failure(host, checkpoint, error).await,
    }
}

async fn on_assistant_prelude<H: Host>(
    host: &H,
    checkpoint: &LoopCheckpoint,
    content: String,
) -> Result<(), HostError> {
    let event = json!({"role": "assistant", "content": &content});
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
    checkpoint: &LoopCheckpoint,
    answer: String,
) -> Result<(), HostError> {
    if !answer.trim().is_empty() {
        let event = json!({"role": "assistant", "content": &answer});
        store::append(host, &checkpoint.session_id, "assistant_message", event).await?;
    } else {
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

async fn on_failure<H: Host>(
    host: &H,
    checkpoint: &LoopCheckpoint,
    error: String,
) -> Result<(), HostError> {
    let event = json!({"role": "system", "content": &error});
    store::append(host, &checkpoint.session_id, "error", event).await?;
    let payload = json!({
        "session_id": &checkpoint.session_id,
        "turn_id": checkpoint.turn_id,
        "error": error
    });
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
    let (result, ok) = match execute_call(host, checkpoint, &call).await {
        Ok(value) => {
            let ok = value.get("ok").and_then(Value::as_bool).unwrap_or(true);
            (value, ok)
        }
        Err(error) => (failure_value(&error.message), false),
    };
    if store::is_cancelled(host, &checkpoint.session_id).await {
        return cancelled(host, checkpoint).await;
    }
    let serialized = serde_json::to_string(&result).unwrap_or_default();
    let next_phase = machine::accept_tool_result(checkpoint, &call.call_id, &serialized);
    store::save(host, checkpoint).await?;
    let payload = json!({"call_id": call.call_id, "ok": ok, "result": result});
    store::append(host, &checkpoint.session_id, "tool_result", payload.clone()).await?;
    let _ = host.emit(topics::AGENT_TOOL_RESULT, payload).await;
    let _ = host
        .emit(topics::AGENT_STEP, step_payload(checkpoint))
        .await;
    if let LoopPhase::Failed { error } = next_phase {
        return on_failure(host, checkpoint, error).await;
    }
    emit_ui(host, checkpoint).await;
    Ok(())
}

fn failure_value(message: &str) -> Value {
    json!({"ok": false, "summary": "tool failed", "output": message})
}

async fn execute_call<H: Host>(
    host: &H,
    checkpoint: &LoopCheckpoint,
    call: &ExecCall,
) -> Result<Value, HostError> {
    if tools_expose(host, &call.name).await {
        return invoke_tool(host, checkpoint, call).await;
    }
    if call.name == CODE_EXEC {
        return run_code(host, checkpoint, call).await;
    }
    Err(HostError::new(
        "tool_unavailable",
        format!("tool {} is not available", call.name),
    ))
}

async fn tools_expose<H: Host>(host: &H, name: &str) -> bool {
    call_json::<_, _, ListToolsRes>(host, services::TOOLS, "list_defs", &Value::Null)
        .await
        .map(|response| response.tools.iter().any(|tool| tool.name == name))
        .unwrap_or(false)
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
    message: String,
) -> Result<(), HostError> {
    let error = format!("model error: {message}");
    machine::set_failed(checkpoint, &error);
    store::save(host, checkpoint).await?;
    store::clear_stream(host, &checkpoint.session_id).await;
    let event = json!({"role": "system", "content": &error});
    store::append(host, &checkpoint.session_id, "error", event).await?;
    let payload = json!({
        "session_id": &checkpoint.session_id,
        "turn_id": checkpoint.turn_id,
        "error": error
    });
    let _ = host.emit(topics::AGENT_DONE, payload).await;
    emit_ui(host, checkpoint).await;
    store::finish_turn(host, &checkpoint.session_id).await;
    Ok(())
}

async fn cancelled<H: Host>(host: &H, checkpoint: &mut LoopCheckpoint) -> Result<(), HostError> {
    machine::set_completed(checkpoint, "Stopped.");
    store::save(host, checkpoint).await?;
    store::clear_stream(host, &checkpoint.session_id).await;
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

async fn inject_system_prompt<H: Host>(host: &H, checkpoint: &mut LoopCheckpoint) {
    let project = session_project(host, &checkpoint.session_id).await;
    let tools = tool_definitions(host).await;
    checkpoint.messages.insert(
        0,
        ChatMessage {
            role: "system".to_owned(),
            content: system_prompt(project.as_ref(), &tools),
            images: Vec::new(),
            tool_calls: Vec::new(),
            tool_call_id: None,
        },
    );
}

async fn session_project<H: Host>(host: &H, session_id: &str) -> Option<ProjectInfo> {
    let request = GetSessionProjectReq {
        session_id: session_id.to_owned(),
    };
    let response: SessionProjectRes =
        call_json(host, services::PROJECTS, "get_session_project", &request)
            .await
            .ok()?;
    response.project
}

fn system_prompt(project: Option<&ProjectInfo>, tools: &[ToolDef]) -> String {
    let names: Vec<&str> = tools.iter().map(|tool| tool.name.as_str()).collect();
    let has_shell = names.contains(&"run_command");
    let verify = if has_shell {
        "and use run_command to verify your work."
    } else {
        "and use code_exec when you need to run code."
    };
    let tool_list = if names.is_empty() {
        "read_file, write_file, edit_file, list_files, search_files, code_exec".to_owned()
    } else {
        names.join(", ")
    };
    let mut prompt = format!(
        "You are Nacho, an autonomous coding agent. Inspect the project before changing it, \
         prefer edit_file for surgical changes, {verify} Available tools: {tool_list}. \
         On remote runtimes, fast file and POSIX shell commands run instantly in a lightweight \
         isolate; compilers, test suites, and native toolchains (cargo, npm, pytest, git) \
         escalate automatically to an on-demand Linux container (or pass backend: \"container\" \
         with an optional timeout_ms)."
    );
    if let Some(project) = project {
        prompt.push_str(&format!(
            "\nActive project: {} at {}.",
            project.name, project.root_path
        ));
        if let Some(branch) = &project.git_branch {
            prompt.push_str(&format!(" Git branch: {branch}."));
        }
        if project.changed_count > 0 {
            prompt.push_str(&format!(" {} files changed.", project.changed_count));
        }
    }
    append_orchestration_hints(&mut prompt, &names);
    prompt
}

fn append_orchestration_hints(prompt: &mut String, names: &[&str]) {
    if names.contains(&"delegate_task") {
        prompt.push_str(
            "\nOrchestration: use delegate_task (with role and async/wait mode) to spawn \
             isolated subagents, task_status/task_cancel to manage them, and launch_thread, \
             list_threads, read_thread, send_to_thread, and wait_thread to coordinate across \
             top-level threads.",
        );
    }
    if names.contains(&"swarm_add") {
        prompt.push_str(
            "\nSwarm: when coordinating a multi-agent swarm, use swarm_title to name the goal, \
             swarm_add to spawn named workers (or n copies / sharded tasks), swarm_post with \
             @mentions or @all to communicate on the shared board, swarm_read and swarm_status \
             to check progress, and swarm_kill to retire finished workers.",
        );
    }
    if names.contains(&"nacho_docs")
        || names.contains(&"plugin_list")
        || names.contains(&"ui_set_theme")
    {
        prompt.push_str(
            "\nSelf-extensibility: you are running inside Nacho, a live hot-swappable Cordis \
             microkernel where UI surfaces, themes, layouts, tools, and integrations are equal \
             plugins (docs: https://github.com/OlaHulleberg/nacho/tree/main/docs). When asked \
             to customize Nacho, live-edit the UI/theme, or build/load/toggle/install plugins, \
             call nacho_docs first for exact contracts and recipes, use ui_* tools for instant \
             live edits, or plugin_scaffold + wasm32-wasip2 build + plugin_load_file/wasm for \
             stateful WASM plugins.",
        );
    }
}

async fn emit_thinking<H: Host>(host: &H, checkpoint: &LoopCheckpoint) {
    let payload = json!({
        "session_id": &checkpoint.session_id,
        "turn_id": checkpoint.turn_id,
        "step": checkpoint.step
    });
    let _ = host.emit(topics::AGENT_THINKING, payload).await;
}

async fn emit_ui<H: Host>(host: &H, checkpoint: &LoopCheckpoint) {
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
