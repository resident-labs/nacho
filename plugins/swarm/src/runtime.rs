use nacho_contracts::agent::{LoopCheckpoint, RunTurnReq, TurnRes};
use nacho_contracts::llm::ModelConfig;
use nacho_contracts::projects::{GetSessionProjectReq, SessionProjectRes};
use nacho_contracts::providers::ResolveModelRes;
use nacho_contracts::runtime::{GetThreadRuntimeReq, SetThreadRuntimeReq, ThreadRuntimeRes};
use nacho_contracts::services;
use nacho_contracts::session::{CheckpointGetReq, CheckpointGetRes};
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
                "No ready model provider is configured for the swarm worker.",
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

pub(crate) async fn session_model_config<H: Host>(
    host: &H,
    session_id: &str,
) -> Option<ModelConfig> {
    let req = CheckpointGetReq {
        session_id: session_id.to_owned(),
    };
    let res: CheckpointGetRes = call_json(host, services::SESSION, "get_checkpoint", &req)
        .await
        .ok()?;
    let checkpoint = serde_json::from_value::<LoopCheckpoint>(res.checkpoint?).ok()?;
    if checkpoint.model_config.provider.is_empty() || checkpoint.model_config.model.is_empty() {
        return None;
    }
    Some(checkpoint.model_config)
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

pub(crate) async fn inherit_project<H: Host>(
    host: &H,
    parent_session_id: &str,
    child_session_id: &str,
) {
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
    let bind = json!({ "session_id": child_session_id, "project_id": project.id });
    let _ = host.call(services::PROJECTS, "bind_session", bind).await;
}

pub(crate) async fn inherit_runtime<H: Host>(
    host: &H,
    parent_session_id: &str,
    child_session_id: &str,
    explicit_runtime_id: Option<&str>,
) {
    let runtime_id = match explicit_runtime_id.map(str::trim).filter(|id| !id.is_empty()) {
        Some(id) => Some(id.to_owned()),
        None => parent_runtime(host, parent_session_id).await,
    };
    let Some(runtime_id) = runtime_id else {
        return;
    };
    let req = SetThreadRuntimeReq {
        session_id: child_session_id.to_owned(),
        runtime_id,
    };
    let _ = call_json::<_, _, Value>(host, services::RUNTIMES, "set_thread_runtime", &req).await;
}

async fn parent_runtime<H: Host>(host: &H, parent_session_id: &str) -> Option<String> {
    let req = GetThreadRuntimeReq {
        session_id: parent_session_id.to_owned(),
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
