use nacho_contracts::agent::{LoopCheckpoint, RunTurnReq, TurnRes};
use nacho_contracts::llm::ModelConfig;
use nacho_contracts::projects::{
    GetSessionProjectReq, GitWorktreeAddReq, GitWorktreeAddRes, GitWorktreeRemoveReq,
    SessionProjectRes, SetSessionRootReq,
};
use nacho_contracts::providers::ResolveModelRes;
use nacho_contracts::runtime::{GetThreadRuntimeReq, SetThreadRuntimeReq, ThreadRuntimeRes};
use nacho_contracts::services;
use nacho_contracts::session::{
    CheckpointGetReq, CheckpointGetRes, GetEventsReq, GetEventsRes,
};
use nacho_contracts::tools::{CancelTurnReq, TurnStatusReq, TurnStatusRes};
use serde_json::{Value, json};

use crate::host::{Host, HostError, call_json, service_unavailable};

const DEFAULT_MAX_STEPS: u32 = 128;

pub(crate) async fn resolve_model<H: Host>(
    host: &H,
    fallback_session_id: Option<&str>,
    provider_id: Option<&str>,
    model: Option<&str>,
) -> Result<ModelConfig, HostError> {
    if provider_id == Some("mock") {
        return Ok(mock_model_config(Some("mock"), model));
    }
    let request = json!({
        "provider_id": provider_id,
        "model": model
    });
    match call_json::<_, _, ResolveModelRes>(host, services::PROVIDERS, "resolve_model", &request)
        .await
    {
        Ok(res) if res.ready && !res.config.provider.is_empty() && !res.config.model.is_empty() => {
            Ok(res.config)
        }
        Ok(_) => {
            if let Some(inherited) =
                inherit_session_model(host, fallback_session_id, provider_id, model).await
            {
                return Ok(inherited);
            }
            Err(HostError::new(
                "provider_not_ready",
                "No ready model provider is configured for the requested target.",
            ))
        }
        Err(error) if service_unavailable(&error) => {
            if let Some(inherited) =
                inherit_session_model(host, fallback_session_id, provider_id, model).await
            {
                return Ok(inherited);
            }
            Ok(mock_model_config(provider_id, model))
        }
        Err(error) => Err(error),
    }
}

pub(crate) async fn resolve_model_for_session<H: Host>(
    host: &H,
    session_id: &str,
    provider_id: Option<&str>,
    model: Option<&str>,
) -> Result<ModelConfig, HostError> {
    if provider_id.is_none()
        && model.is_none()
        && let Some(existing) = session_model_config(host, session_id).await
    {
        return Ok(existing);
    }
    resolve_model(host, Some(session_id), provider_id, model).await
}

async fn inherit_session_model<H: Host>(
    host: &H,
    fallback_session_id: Option<&str>,
    provider_id: Option<&str>,
    model: Option<&str>,
) -> Option<ModelConfig> {
    let session_id = fallback_session_id?.trim();
    if session_id.is_empty() {
        return None;
    }
    let mut cfg = session_model_config(host, session_id).await?;
    if let Some(wanted) = provider_id.map(str::trim).filter(|id| !id.is_empty())
        && !wanted.eq_ignore_ascii_case(&cfg.provider)
    {
        return None;
    }
    if let Some(wanted_model) = model.map(str::trim).filter(|m| !m.is_empty()) {
        cfg.model = wanted_model.to_owned();
    }
    Some(cfg)
}

async fn session_model_config<H: Host>(host: &H, session_id: &str) -> Option<ModelConfig> {
    let req = CheckpointGetReq {
        session_id: session_id.to_owned(),
    };
    let res: CheckpointGetRes =
        call_json(host, services::SESSION, "get_checkpoint", &req)
            .await
            .ok()?;
    let checkpoint = serde_json::from_value::<LoopCheckpoint>(res.checkpoint?).ok()?;
    if checkpoint.model_config.provider.is_empty() || checkpoint.model_config.model.is_empty() {
        return None;
    }
    Some(checkpoint.model_config)
}

fn mock_model_config(provider_id: Option<&str>, model: Option<&str>) -> ModelConfig {
    ModelConfig {
        provider: provider_id.unwrap_or("mock").to_owned(),
        model: model.unwrap_or("mock-model").to_owned(),
        base_url: None,
        api_key: None,
        max_tokens: None,
        reasoning_effort: None,
        account_id: None,
    }
}

pub(crate) async fn bind_project<H: Host>(
    host: &H,
    parent_session_id: Option<&str>,
    target_session_id: &str,
    explicit_project_id: Option<&str>,
) {
    let project_id = match explicit_project_id.map(str::trim).filter(|id| !id.is_empty()) {
        Some(id) => Some(id.to_owned()),
        None => parent_project_id(host, parent_session_id).await,
    };
    let Some(project_id) = project_id else {
        return;
    };
    let req = json!({ "session_id": target_session_id, "project_id": project_id });
    let _ = host.call(services::PROJECTS, "bind_session", req).await;
}

async fn parent_project_id<H: Host>(host: &H, parent_session_id: Option<&str>) -> Option<String> {
    let parent = parent_session_id?;
    let req = GetSessionProjectReq {
        session_id: parent.to_owned(),
        explicit_only: false,
    };
    let res: SessionProjectRes =
        call_json(host, services::PROJECTS, "get_session_project", &req)
            .await
            .ok()?;
    res.project.map(|project| project.id)
}

pub(crate) async fn create_worktree<H: Host>(
    host: &H,
    parent_session_id: &str,
    task_id: &str,
    child_session_id: &str,
) -> Result<Option<(String, String)>, HostError> {
    let req = GetSessionProjectReq {
        session_id: parent_session_id.to_owned(),
        explicit_only: false,
    };
    let Ok(res) =
        call_json::<_, _, SessionProjectRes>(host, services::PROJECTS, "get_session_project", &req)
            .await
    else {
        return Ok(None);
    };
    let Some(project) = res.project else {
        return Ok(None);
    };
    let branch = format!("nacho/{task_id}");
    let path = format!("/tmp/nacho-worktrees/{task_id}");
    let add = GitWorktreeAddReq {
        root: project.root_path,
        branch: branch.clone(),
        path: path.clone(),
    };
    let created: GitWorktreeAddRes =
        call_json(host, services::GIT_LOCAL, "worktree_add", &add).await?;
    let set_root = SetSessionRootReq {
        session_id: child_session_id.to_owned(),
        root_path: Some(created.path.clone()),
    };
    let _ = call_json::<_, _, Value>(host, services::PROJECTS, "set_session_root", &set_root).await;
    Ok(Some((created.path, created.branch)))
}

pub(crate) async fn cleanup_worktree<H: Host>(
    host: &H,
    parent_session_id: &str,
    child_session_id: &str,
    worktree_path: Option<&str>,
    worktree_branch: Option<&str>,
) {
    let Some(path) = worktree_path.filter(|p| !p.trim().is_empty()) else {
        return;
    };
    let clear = SetSessionRootReq {
        session_id: child_session_id.to_owned(),
        root_path: None,
    };
    let _ = call_json::<_, _, Value>(host, services::PROJECTS, "set_session_root", &clear).await;
    let req = GetSessionProjectReq {
        session_id: parent_session_id.to_owned(),
        explicit_only: false,
    };
    let Ok(res) =
        call_json::<_, _, SessionProjectRes>(host, services::PROJECTS, "get_session_project", &req)
            .await
    else {
        return;
    };
    let Some(project) = res.project else {
        return;
    };
    let remove = GitWorktreeRemoveReq {
        root: project.root_path,
        path: path.to_owned(),
        branch: worktree_branch.map(str::to_owned),
    };
    let _ = call_json::<_, _, Value>(host, services::GIT_LOCAL, "worktree_remove", &remove).await;
}

pub(crate) async fn bind_runtime<H: Host>(
    host: &H,
    parent_session_id: Option<&str>,
    target_session_id: &str,
    explicit_runtime_id: Option<&str>,
) {
    let runtime_id = match explicit_runtime_id.map(str::trim).filter(|id| !id.is_empty()) {
        Some(id) => Some(id.to_owned()),
        None => parent_runtime_id(host, parent_session_id).await,
    };
    let Some(runtime_id) = runtime_id else {
        return;
    };
    let req = SetThreadRuntimeReq {
        session_id: target_session_id.to_owned(),
        runtime_id,
    };
    let _ = call_json::<_, _, Value>(host, services::RUNTIMES, "set_thread_runtime", &req).await;
}

async fn parent_runtime_id<H: Host>(host: &H, parent_session_id: Option<&str>) -> Option<String> {
    let parent = parent_session_id?;
    let req = GetThreadRuntimeReq {
        session_id: parent.to_owned(),
    };
    let res: ThreadRuntimeRes =
        call_json(host, services::RUNTIMES, "get_thread_runtime", &req)
            .await
            .ok()?;
    (!res.runtime_id.is_empty()).then_some(res.runtime_id)
}

pub(crate) async fn run_session_turn<H: Host>(
    host: &H,
    session_id: &str,
    prompt: String,
    model_config: ModelConfig,
) -> Result<TurnRes, HostError> {
    let request = RunTurnReq {
        session_id: session_id.to_owned(),
        prompt,
        images: Vec::new(),
        attachments: Vec::new(),
        model_config,
        max_steps: DEFAULT_MAX_STEPS,
        step_budget: None,
        supports_vision: None,
        context_window: None,
        expected_runtime_id: None,
    };
    match call_json::<_, _, TurnRes>(host, services::RUNTIMES, "run_turn", &request).await {
        Ok(turn) => Ok(turn),
        Err(error) if service_unavailable(&error) => {
            call_json(host, services::LOOP, "run_turn", &request).await
        }
        Err(error) => Err(error),
    }
}

pub(crate) async fn cancel_session_turn<H: Host>(host: &H, session_id: &str) {
    let req = CancelTurnReq {
        session_id: session_id.to_owned(),
    };
    if let Err(error) =
        call_json::<_, _, Value>(host, services::RUNTIMES, "cancel_turn", &req).await
        && service_unavailable(&error)
    {
        let _ = call_json::<_, _, Value>(host, services::LOOP, "cancel_turn", &req).await;
    }
}

pub(crate) async fn is_session_running<H: Host>(host: &H, session_id: &str) -> bool {
    let req = TurnStatusReq {
        session_id: session_id.to_owned(),
    };
    match call_json::<_, _, TurnStatusRes>(host, services::RUNTIMES, "turn_status", &req).await {
        Ok(res) => res.running,
        Err(error) if service_unavailable(&error) => {
            call_json::<_, _, TurnStatusRes>(host, services::LOOP, "turn_status", &req)
                .await
                .is_ok_and(|res| res.running)
        }
        Err(_) => false,
    }
}

pub(crate) async fn latest_summary<H: Host>(host: &H, session_id: &str) -> Option<String> {
    let req = GetEventsReq {
        session_id: session_id.to_owned(),
        after_seq: 0,
        limit: None,
    };
    let res: GetEventsRes = call_json(host, services::SESSION, "get_events", &req)
        .await
        .ok()?;
    res.events
        .iter()
        .rev()
        .find(|event| {
            matches!(
                event.kind.as_str(),
                "assistant_message" | "empty_response" | "error"
            )
        })
        .and_then(|event| event.payload.get("content").and_then(Value::as_str))
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}
