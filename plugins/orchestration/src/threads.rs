use nacho_contracts::orchestration::{
    LaunchThreadReq, LaunchThreadRes, ReadThreadReq, ReadThreadRes, SendThreadReq, SendThreadRes,
    TaskMode, ThreadSendMode, WaitThreadReq, WaitThreadRes,
};
use nacho_contracts::session::{
    CreateSessionReq, GetEventsReq, GetEventsRes, GetSessionReq, ListSessionsRes, SessionMeta,
};
use nacho_contracts::{services, topics};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::host::{Host, HostError, call_json};
use crate::runtime;
use crate::store;
use crate::tasks;

const DEFAULT_WAIT_TIMEOUT_MS: u64 = 30_000;
const POLL_INTERVAL_MS: u64 = 50;

#[derive(Debug, Deserialize)]
pub(crate) struct ExecuteThreadTurnReq {
    pub thread_id: String,
    pub message: String,
    #[serde(default)]
    pub caller_session_id: Option<String>,
    #[serde(default)]
    pub provider_id: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct ListThreadsReq {
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub include_subagents: bool,
}

#[derive(Debug, Serialize)]
pub(crate) struct ThreadEntry {
    pub session: SessionMeta,
    pub running: bool,
}

#[derive(Debug, Serialize)]
pub(crate) struct ListThreadsRes {
    pub threads: Vec<ThreadEntry>,
}

pub(crate) async fn launch_thread<H: Host>(
    host: &H,
    request: LaunchThreadReq,
) -> Result<LaunchThreadRes, HostError> {
    let title = request.title.trim();
    if title.is_empty() {
        return Err(HostError::new("invalid_title", "title must not be empty"));
    }
    let seq = store::next_seq(host).await?;
    let id = format!("thr-{seq}");
    let create = CreateSessionReq {
        id: id.clone(),
        title: title.to_owned(),
    };
    let session: SessionMeta =
        call_json(host, services::SESSION, "create_session", &create).await?;
    runtime::bind_project(
        host,
        request.caller_session_id.as_deref(),
        &id,
        request.project_id.as_deref(),
    )
    .await;
    runtime::bind_runtime(
        host,
        request.caller_session_id.as_deref(),
        &id,
        request.runtime_id.as_deref(),
    )
    .await;
    let _ = host
        .emit(topics::UI_UPDATED, json!({ "session_id": &id }))
        .await;
    let Some(message) = request
        .message
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
    else {
        return Ok(LaunchThreadRes {
            session,
            started: false,
            summary: None,
        });
    };
    let turn_req = ExecuteThreadTurnReq {
        thread_id: id,
        message,
        caller_session_id: request.caller_session_id,
        provider_id: request.provider_id,
        model: request.model,
    };
    let summary = dispatch_thread_message(host, turn_req, request.mode == TaskMode::Wait).await?;
    Ok(LaunchThreadRes {
        session,
        started: true,
        summary,
    })
}

pub(crate) async fn execute_thread_turn<H: Host>(
    host: &H,
    request: ExecuteThreadTurnReq,
) -> Result<Option<String>, HostError> {
    let config = resolve_thread_model(host, &request).await?;
    tasks::sync_task_on_turn_start(host, &request.thread_id).await;
    let turn = runtime::run_session_turn(host, &request.thread_id, request.message, config).await?;
    tasks::sync_task_on_turn_done(host, &request.thread_id, &turn).await;
    let _ = host
        .emit(topics::UI_UPDATED, json!({ "session_id": &request.thread_id }))
        .await;
    let answer = match turn.phase {
        nacho_contracts::agent::LoopPhase::Completed { answer } if !answer.trim().is_empty() => {
            Some(answer)
        }
        _ => runtime::latest_summary(host, &request.thread_id).await,
    };
    Ok(answer)
}

pub(crate) async fn list_threads<H: Host>(
    host: &H,
    request: ListThreadsReq,
) -> Result<ListThreadsRes, HostError> {
    let list: ListSessionsRes =
        call_json(host, services::SESSION, "list_sessions", &Value::Null).await?;
    let needle = request
        .query
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_lowercase);
    let limit = request.limit.unwrap_or(50).min(200);
    let mut threads = Vec::new();
    for session in list.sessions {
        if !request.include_subagents && session.is_subagent() {
            continue;
        }
        if let Some(ref query) = needle
            && !session.title.to_lowercase().contains(query)
            && !session.id.to_lowercase().contains(query)
        {
            continue;
        }
        let running = runtime::is_session_running(host, &session.id).await;
        threads.push(ThreadEntry { session, running });
        if threads.len() >= limit {
            break;
        }
    }
    Ok(ListThreadsRes { threads })
}

pub(crate) async fn read_thread<H: Host>(
    host: &H,
    request: ReadThreadReq,
) -> Result<ReadThreadRes, HostError> {
    let session = match call_json::<_, _, SessionMeta>(
        host,
        services::SESSION,
        "get_session",
        &GetSessionReq {
            id: request.thread_id.clone(),
        },
    )
    .await
    {
        Ok(meta) => Some(meta),
        Err(error) if error.code == "not_found" => None,
        Err(error) => return Err(error),
    };
    let events_req = GetEventsReq {
        session_id: request.thread_id.clone(),
        after_seq: request.after_seq,
        limit: Some(request.limit.unwrap_or(50).min(200)),
    };
    let events_res: GetEventsRes =
        call_json(host, services::SESSION, "get_events", &events_req).await?;
    let running = runtime::is_session_running(host, &request.thread_id).await;
    Ok(ReadThreadRes {
        session,
        events: events_res.events,
        running,
    })
}

pub(crate) async fn send_to_thread<H: Host>(
    host: &H,
    request: SendThreadReq,
    caller_session_id: Option<String>,
) -> Result<SendThreadRes, HostError> {
    let body = request.message.trim();
    if body.is_empty() {
        return Err(HostError::new("invalid_message", "message must not be empty"));
    }
    ensure_thread_exists(host, &request.thread_id).await?;
    if request.mode == ThreadSendMode::Restart {
        runtime::cancel_session_turn(host, &request.thread_id).await;
    }
    tasks::sync_task_on_turn_start(host, &request.thread_id).await;
    let turn_req = ExecuteThreadTurnReq {
        thread_id: request.thread_id.clone(),
        message: body.to_owned(),
        caller_session_id,
        provider_id: None,
        model: None,
    };
    let summary = dispatch_thread_message(host, turn_req, request.wait).await?;
    Ok(SendThreadRes {
        thread_id: request.thread_id,
        dispatched: true,
        summary,
    })
}

pub(crate) async fn wait_thread<H: Host>(
    host: &H,
    request: WaitThreadReq,
) -> Result<WaitThreadRes, HostError> {
    let max_ms = request.timeout_ms.unwrap_or(DEFAULT_WAIT_TIMEOUT_MS).min(120_000);
    let max_polls = if host.can_spawn() {
        (max_ms / POLL_INTERVAL_MS).max(1)
    } else {
        1
    };
    let mut running = false;
    let mut active_children = 0_usize;
    for _ in 0..max_polls {
        running = runtime::is_session_running(host, &request.thread_id).await
            || store::has_active_task_for_session(host, &request.thread_id).await?;
        active_children = if request.until_delegated_work_settled {
            store::active_children_of(host, &request.thread_id).await?
        } else {
            0
        };
        if !running && active_children == 0 {
            let summary = runtime::latest_summary(host, &request.thread_id).await;
            return Ok(WaitThreadRes {
                thread_id: request.thread_id,
                settled: true,
                running: false,
                active_children: 0,
                summary,
            });
        }
        host.sleep_ms(POLL_INTERVAL_MS).await;
    }
    let summary = runtime::latest_summary(host, &request.thread_id).await;
    Ok(WaitThreadRes {
        thread_id: request.thread_id,
        settled: false,
        running,
        active_children,
        summary,
    })
}

async fn ensure_thread_exists<H: Host>(host: &H, thread_id: &str) -> Result<(), HostError> {
    let req = GetSessionReq {
        id: thread_id.to_owned(),
    };
    match call_json::<_, _, SessionMeta>(host, services::SESSION, "get_session", &req).await {
        Ok(_) => Ok(()),
        Err(error) if error.code == "not_found" => Err(HostError::new(
            "thread_not_found",
            format!("thread {thread_id} not found"),
        )),
        Err(error) => Err(error),
    }
}

async fn dispatch_thread_message<H: Host>(
    host: &H,
    turn: ExecuteThreadTurnReq,
    wait: bool,
) -> Result<Option<String>, HostError> {
    if !wait && host.can_spawn() {
        let _ = resolve_thread_model(host, &turn).await?;
        let spawned = host.spawn_call(
            services::ORCHESTRATION.to_owned(),
            "_execute_thread_turn".to_owned(),
            json!({
                "thread_id": turn.thread_id,
                "message": turn.message,
                "caller_session_id": turn.caller_session_id,
                "provider_id": turn.provider_id,
                "model": turn.model
            }),
        );
        if spawned {
            return Ok(None);
        }
    }
    execute_thread_turn(host, turn).await
}

async fn resolve_thread_model<H: Host>(
    host: &H,
    turn: &ExecuteThreadTurnReq,
) -> Result<nacho_contracts::llm::ModelConfig, HostError> {
    if let Ok(cfg) = runtime::resolve_model_for_session(
        host,
        &turn.thread_id,
        turn.provider_id.as_deref(),
        turn.model.as_deref(),
    )
    .await
    {
        return Ok(cfg);
    }
    runtime::resolve_model(
        host,
        turn.caller_session_id.as_deref(),
        turn.provider_id.as_deref(),
        turn.model.as_deref(),
    )
    .await
}
