use nacho_contracts::llm::ToolDef;
use nacho_contracts::orchestration::{
    DelegateTaskReq, LaunchThreadReq, ReadThreadReq, SendThreadReq, TaskCancelReq, TaskMode,
    TaskRole, TaskStatusReq, ThreadSendMode, WaitThreadReq, WorkspaceIsolation,
};
use nacho_contracts::services;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes, RegisterToolReq};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::host::{Host, HostError, call_void, decode};
use crate::manifest::ID;
use crate::tasks;
use crate::threads::{self, ListThreadsReq};

pub(crate) async fn register_tools<H: Host>(host: &H) {
    for def in tool_defs() {
        let req = RegisterToolReq {
            plugin_id: ID.to_owned(),
            service: services::ORCHESTRATION.to_owned(),
            def,
        };
        let _ = call_void(host, services::TOOLS, "register_tool", &req).await;
    }
}

pub(crate) async fn unregister_tools<H: Host>(host: &H) {
    let _ = host
        .call(
            services::TOOLS,
            "unregister_plugin",
            json!({ "plugin_id": ID }),
        )
        .await;
}

pub(crate) async fn invoke_tool<H: Host>(
    host: &H,
    request: InvokeToolReq,
) -> Result<InvokeToolRes, HostError> {
    match request.tool_name.as_str() {
        "delegate_task" => run_delegate(host, &request.session_id, request.arguments).await,
        "task_status" => run_status(host, request.arguments).await,
        "task_cancel" => run_cancel(host, request.arguments).await,
        "launch_thread" => run_launch(host, &request.session_id, request.arguments).await,
        "list_threads" => run_list_threads(host, request.arguments).await,
        "read_thread" => run_read_thread(host, request.arguments).await,
        "send_to_thread" => run_send_thread(host, &request.session_id, request.arguments).await,
        "wait_thread" => run_wait_thread(host, request.arguments).await,
        other => Err(HostError::new(
            "unknown_tool",
            format!("orchestration does not provide tool {other}"),
        )),
    }
}

#[derive(Debug, Deserialize)]
struct DelegateToolArgs {
    task: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    role: TaskRole,
    #[serde(default)]
    mode: TaskMode,
    #[serde(default)]
    isolation: WorkspaceIsolation,
    #[serde(default)]
    provider_id: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    runtime_id: Option<String>,
}

async fn run_delegate<H: Host>(
    host: &H,
    parent_session_id: &str,
    arguments: Value,
) -> Result<InvokeToolRes, HostError> {
    let args: DelegateToolArgs = decode(arguments)?;
    let res = tasks::delegate_task(
        host,
        DelegateTaskReq {
            parent_session_id: parent_session_id.to_owned(),
            task: args.task,
            title: args.title,
            role: args.role,
            mode: args.mode,
            isolation: args.isolation,
            provider_id: args.provider_id,
            model: args.model,
            runtime_id: args.runtime_id,
        },
    )
    .await?;
    let summary = format!(
        "Delegated {} ({}) -> {}",
        res.task.task_id,
        tasks::role_label(res.task.role),
        res.task.child_session_id
    );
    Ok(ok_json(summary, &res))
}

async fn run_status<H: Host>(host: &H, arguments: Value) -> Result<InvokeToolRes, HostError> {
    let req: TaskStatusReq = decode(arguments)?;
    let res = tasks::task_status(host, req).await?;
    let summary = format!("{} state: {:?}", res.task.task_id, res.task.work_state);
    Ok(ok_json(summary, &res))
}

async fn run_cancel<H: Host>(host: &H, arguments: Value) -> Result<InvokeToolRes, HostError> {
    let req: TaskCancelReq = decode(arguments)?;
    let res = tasks::task_cancel(host, req).await?;
    let summary = format!(
        "Cancelled {} (+{} descendants)",
        res.task.task_id, res.cancelled_descendants
    );
    Ok(ok_json(summary, &res))
}

async fn run_launch<H: Host>(
    host: &H,
    caller_session_id: &str,
    arguments: Value,
) -> Result<InvokeToolRes, HostError> {
    let mut req: LaunchThreadReq = decode(arguments)?;
    if req.caller_session_id.is_none() {
        req.caller_session_id = Some(caller_session_id.to_owned());
    }
    let res = threads::launch_thread(host, req).await?;
    let summary = format!("Launched thread {} ({})", res.session.title, res.session.id);
    Ok(ok_json(summary, &res))
}

async fn run_list_threads<H: Host>(host: &H, arguments: Value) -> Result<InvokeToolRes, HostError> {
    let req: ListThreadsReq = serde_json::from_value(arguments).unwrap_or_default();
    let res = threads::list_threads(host, req).await?;
    let summary = format!("Listed {} threads", res.threads.len());
    Ok(ok_json(summary, &res))
}

async fn run_read_thread<H: Host>(host: &H, arguments: Value) -> Result<InvokeToolRes, HostError> {
    let req: ReadThreadReq = decode(arguments)?;
    let res = threads::read_thread(host, req).await?;
    let summary = format!("Read {} events from thread", res.events.len());
    Ok(ok_json(summary, &res))
}

#[derive(Debug, Deserialize)]
struct SendToolArgs {
    thread_id: String,
    message: String,
    #[serde(default)]
    mode: ThreadSendMode,
    #[serde(default)]
    wait: bool,
}

async fn run_send_thread<H: Host>(
    host: &H,
    caller_session_id: &str,
    arguments: Value,
) -> Result<InvokeToolRes, HostError> {
    let args: SendToolArgs = decode(arguments)?;
    let res = threads::send_to_thread(
        host,
        SendThreadReq {
            thread_id: args.thread_id,
            message: args.message,
            mode: args.mode,
            wait: args.wait,
        },
        Some(caller_session_id.to_owned()),
    )
    .await?;
    let summary = format!("Sent message to thread {}", res.thread_id);
    Ok(ok_json(summary, &res))
}

async fn run_wait_thread<H: Host>(host: &H, arguments: Value) -> Result<InvokeToolRes, HostError> {
    let req: WaitThreadReq = decode(arguments)?;
    let res = threads::wait_thread(host, req).await?;
    let summary = if res.settled {
        format!("Thread {} settled", res.thread_id)
    } else {
        format!("Thread {} still running", res.thread_id)
    };
    Ok(ok_json(summary, &res))
}

fn ok_json<T: serde::Serialize>(summary: String, value: &T) -> InvokeToolRes {
    let output = serde_json::to_string_pretty(value).unwrap_or_default();
    InvokeToolRes {
        ok: true,
        summary,
        output,
        file_path: None,
        additions: 0,
        deletions: 0,
        backend_used: None,
        exit_code: None,
        run_id: None,
        images: Vec::new(),
    }
}

pub(crate) fn tool_defs() -> Vec<ToolDef> {
    vec![
        delegate_tool_def(),
        task_status_def(),
        task_cancel_def(),
        launch_thread_def(),
        list_threads_def(),
        read_thread_def(),
        send_thread_def(),
        wait_thread_def(),
    ]
}

fn delegate_tool_def() -> ToolDef {
    ToolDef {
        name: "delegate_task".to_owned(),
        description: "Spawn an isolated child subagent with its own context and task. Use mode 'async' to run in parallel or 'wait' to await completion. Optionally pick another provider_id, model, or runtime_id.".to_owned(),
        parameters: json!({
            "type": "object",
            "properties": {
                "task": { "type": "string", "description": "Clear, self-contained task prompt for the subagent." },
                "title": { "type": "string", "description": "Optional short label for the subagent thread." },
                "role": { "type": "string", "enum": ["implementation", "research", "review", "design", "test", "general"] },
                "mode": { "type": "string", "enum": ["async", "wait"] },
                "isolation": { "type": "string", "enum": ["shared", "worktree"], "description": "Use 'worktree' for an isolated Git worktree checkout when editing files in parallel." },
                "provider_id": { "type": "string", "description": "Optional provider id override." },
                "model": { "type": "string", "description": "Optional model override." },
                "runtime_id": { "type": "string", "description": "Optional runtime target override." }
            },
            "required": ["task"]
        }),
    }
}

fn task_status_def() -> ToolDef {
    ToolDef {
        name: "task_status".to_owned(),
        description: "Check the state and final summary of a delegated subagent by task_id.".to_owned(),
        parameters: json!({
            "type": "object",
            "properties": {
                "task_id": { "type": "string" }
            },
            "required": ["task_id"]
        }),
    }
}

fn task_cancel_def() -> ToolDef {
    ToolDef {
        name: "task_cancel".to_owned(),
        description: "Cancel a delegated subagent and recursively stop its active child subagents.".to_owned(),
        parameters: json!({
            "type": "object",
            "properties": {
                "task_id": { "type": "string" },
                "reason": { "type": "string" }
            },
            "required": ["task_id"]
        }),
    }
}

fn launch_thread_def() -> ToolDef {
    ToolDef {
        name: "launch_thread".to_owned(),
        description: "Launch a new independent top-level thread with an optional initial message.".to_owned(),
        parameters: json!({
            "type": "object",
            "properties": {
                "title": { "type": "string" },
                "message": { "type": "string" },
                "mode": { "type": "string", "enum": ["async", "wait"] },
                "provider_id": { "type": "string" },
                "model": { "type": "string" },
                "runtime_id": { "type": "string" },
                "project_id": { "type": "string" }
            },
            "required": ["title"]
        }),
    }
}

fn list_threads_def() -> ToolDef {
    ToolDef {
        name: "list_threads".to_owned(),
        description: "List top-level Nacho threads (set include_subagents=true to also include delegated subagents).".to_owned(),
        parameters: json!({
            "type": "object",
            "properties": {
                "query": { "type": "string" },
                "limit": { "type": "integer" },
                "include_subagents": { "type": "boolean" }
            }
        }),
    }
}

fn read_thread_def() -> ToolDef {
    ToolDef {
        name: "read_thread".to_owned(),
        description: "Read recent messages and tool events from another thread by thread_id.".to_owned(),
        parameters: json!({
            "type": "object",
            "properties": {
                "thread_id": { "type": "string" },
                "after_seq": { "type": "integer" },
                "limit": { "type": "integer" }
            },
            "required": ["thread_id"]
        }),
    }
}

fn send_thread_def() -> ToolDef {
    ToolDef {
        name: "send_to_thread".to_owned(),
        description: "Send a message to another top-level or child thread to start, continue, or restart it.".to_owned(),
        parameters: json!({
            "type": "object",
            "properties": {
                "thread_id": { "type": "string" },
                "message": { "type": "string" },
                "mode": { "type": "string", "enum": ["auto", "queue", "restart"] },
                "wait": { "type": "boolean" }
            },
            "required": ["thread_id", "message"]
        }),
    }
}

fn wait_thread_def() -> ToolDef {
    ToolDef {
        name: "wait_thread".to_owned(),
        description: "Wait for a thread's active turn (and optionally its delegated child tasks) to finish and return its summary.".to_owned(),
        parameters: json!({
            "type": "object",
            "properties": {
                "thread_id": { "type": "string" },
                "until_delegated_work_settled": { "type": "boolean" },
                "timeout_ms": { "type": "integer" }
            },
            "required": ["thread_id"]
        }),
    }
}
