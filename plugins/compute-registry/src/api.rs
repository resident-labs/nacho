use nacho_contracts::compute::{
    ComputeCapability, ComputeEnsureReq, ComputeInvokeReq, ComputePoolPolicy, ComputeSessionReq,
    ComputeState, ComputeStatus, ComputeTier, ListComputeProvidersRes, PinState, PullChangesRes,
    RegisterComputeProviderReq, RemoteGitDiffReq, SessionCapabilitiesRes, SessionComputeReq,
    SessionComputeRes, SetSessionComputeReq, UnpinSessionReq, UnregisterComputeProviderReq,
};
use nacho_contracts::projects::{GitDiffRes, GitStatusRes};
use nacho_contracts::services;
use nacho_contracts::tools::InvokeToolReq;
use nacho_contracts::topics;
use serde::Serialize;
use serde_json::{Value, json};

use crate::host::{Host, HostError, decode, encode};
use crate::manifest::ID;
use crate::placement;
use crate::promote;
use crate::store;

pub(crate) async fn dispatch<H: Host>(
    host: &H,
    service: &str,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    if service != services::COMPUTE {
        return Err(unknown(service, method));
    }
    match method {
        "register" => register(host, decode(input)?).await,
        "unregister" => unregister(host, decode(input)?).await,
        "list" => list(host).await,
        "configure_pool" => configure_pool(host, decode(input)?).await,
        "get_pool" => get_pool(host).await,
        "get_session_compute" => get_session_compute(host, decode(input)?).await,
        "set_session_compute" => set_session_compute(host, decode(input)?).await,
        "unpin_session" => unpin_session(host, decode(input)?).await,
        "capabilities" => capabilities(host, decode_session_compute_req(input)?).await,
        _ => dispatch_execution(host, method, input).await,
    }
}

async fn dispatch_execution<H: Host>(
    host: &H,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    match method {
        "ensure" => ensure(host, decode(input)?).await,
        "invoke_tool" => invoke_tool(host, decode_invoke_req(input)?).await,
        "status" => status(host, decode(input)?).await,
        "sleep" => sleep(host, decode(input)?).await,
        "clear" => clear(host, decode(input)?).await,
        "pull_changes" => pull_changes(host, decode(input)?).await,
        "git_status" => git_status(host, decode(input)?).await,
        "git_diff" => git_diff(host, decode(input)?).await,
        _ => Err(unknown(services::COMPUTE, method)),
    }
}

async fn register<H: Host>(
    host: &H,
    request: RegisterComputeProviderReq,
) -> Result<Value, HostError> {
    if request.provider.id.trim().is_empty() {
        return Err(HostError::new(
            "invalid_provider",
            "compute provider id must not be empty",
        ));
    }
    store::put_provider(host, &request.provider).await?;
    emit_updated(host).await?;
    Ok(Value::Null)
}

async fn unregister<H: Host>(
    host: &H,
    request: UnregisterComputeProviderReq,
) -> Result<Value, HostError> {
    store::delete_provider(host, &request.id).await?;
    emit_updated(host).await?;
    Ok(Value::Null)
}

async fn list<H: Host>(host: &H) -> Result<Value, HostError> {
    let providers = placement::active_providers(host).await?;
    let policy = store::load_policy(host).await?;
    let ordered = placement::sorted_providers(&providers, &policy, policy.isolate_first);
    encode(&ListComputeProvidersRes {
        providers: ordered,
        policy,
    })
}

async fn configure_pool<H: Host>(
    host: &H,
    policy: ComputePoolPolicy,
) -> Result<Value, HostError> {
    store::put_policy(host, &policy).await?;
    emit_updated(host).await?;
    Ok(Value::Null)
}

async fn get_pool<H: Host>(host: &H) -> Result<Value, HostError> {
    encode(&store::load_policy(host).await?)
}

async fn capabilities<H: Host>(
    host: &H,
    request: SessionComputeReq,
) -> Result<Value, HostError> {
    let caps = placement::session_capabilities(host, &request.session_id).await?;
    encode(&SessionCapabilitiesRes {
        session_id: request.session_id,
        capabilities: caps,
    })
}

fn decode_session_compute_req(input: Value) -> Result<SessionComputeReq, HostError> {
    if input.is_null() {
        Ok(SessionComputeReq {
            session_id: String::new(),
        })
    } else {
        decode(input)
    }
}

fn decode_invoke_req(input: Value) -> Result<ComputeInvokeReq, HostError> {
    if input.get("request").is_some() {
        decode(input)
    } else {
        let request: InvokeToolReq = decode(input)?;
        Ok(ComputeInvokeReq {
            request,
            min_tier: None,
            required_capabilities: Vec::new(),
        })
    }
}

async fn get_session_compute<H: Host>(
    host: &H,
    request: SessionComputeReq,
) -> Result<Value, HostError> {
    let override_provider_id = store::get_override(host, &request.session_id).await?;
    let pin = store::get_pin(host, &request.session_id).await?;
    encode(&SessionComputeRes {
        session_id: request.session_id,
        override_provider_id,
        pin,
    })
}

async fn set_session_compute<H: Host>(
    host: &H,
    request: SetSessionComputeReq,
) -> Result<Value, HostError> {
    match request.provider_id {
        Some(provider_id) => {
            let providers = placement::active_providers(host).await?;
            if !providers.contains_key(&provider_id) {
                return Err(HostError::new(
                    "unknown_provider",
                    format!("compute provider {provider_id} is not registered"),
                ));
            }
            store::put_override(host, &request.session_id, &provider_id).await?;
        }
        None => {
            store::delete_override(host, &request.session_id).await?;
        }
    }
    emit_updated(host).await?;
    Ok(Value::Null)
}

async fn unpin_session<H: Host>(
    host: &H,
    request: UnpinSessionReq,
) -> Result<Value, HostError> {
    clear_session_pin(host, &request.session_id).await
}

async fn clear<H: Host>(host: &H, request: ComputeSessionReq) -> Result<Value, HostError> {
    clear_session_pin(host, &request.session_id).await
}

async fn clear_session_pin<H: Host>(host: &H, session_id: &str) -> Result<Value, HostError> {
    let Some(pin) = store::get_pin(host, session_id).await? else {
        return Ok(Value::Null);
    };
    let clear_req = ComputeSessionReq {
        session_id: session_id.to_owned(),
    };
    match &pin.state {
        PinState::Active { service, .. } => {
            forward(host, service, "clear", &clear_req).await?;
        }
        PinState::Promoting {
            source_service,
            dest_service,
            ..
        } => {
            forward(host, dest_service, "clear", &clear_req).await?;
            forward(host, source_service, "clear", &clear_req).await?;
        }
    }
    if let Some(retired) = &pin.retired_source {
        forward(host, &retired.service, "clear", &clear_req).await?;
    }
    store::delete_pin(host, session_id).await?;
    emit_updated(host).await?;
    Ok(Value::Null)
}

async fn ensure<H: Host>(host: &H, request: ComputeEnsureReq) -> Result<Value, HostError> {
    let response = placement::ensure_for_session(host, request).await?;
    encode(&response)
}

async fn invoke_tool<H: Host>(host: &H, invoke: ComputeInvokeReq) -> Result<Value, HostError> {
    let ensure_req = ComputeEnsureReq {
        session_id: invoke.request.session_id.clone(),
        min_tier: invoke.min_tier,
        required_capabilities: invoke.required_capabilities.clone(),
    };
    let ensured = placement::ensure_for_session(host, ensure_req).await?;
    let service = pinned_active_service(host, &invoke.request.session_id).await?;
    match forward(host, &service, "invoke_tool", &invoke.request).await {
        Ok(value) => Ok(value),
        Err(error)
            if error.code == "needs_container" && ensured.tier == ComputeTier::Isolate =>
        {
            promote_and_invoke(host, &invoke.request, &invoke.required_capabilities).await
        }
        Err(error) => Err(error),
    }
}

async fn pinned_active_service<H: Host>(host: &H, session_id: &str) -> Result<String, HostError> {
    active_pin_service(host, session_id).await?.ok_or_else(|| {
        HostError::new(
            "compute_unavailable",
            format!("session {session_id} has no active compute pin"),
        )
    })
}

async fn promote_and_invoke<H: Host>(
    host: &H,
    request: &InvokeToolReq,
    required_capabilities: &[ComputeCapability],
) -> Result<Value, HostError> {
    let Some(pin) = store::get_pin(host, &request.session_id).await? else {
        return Err(HostError::new(
            "compute_unavailable",
            "session pin vanished before promotion",
        ));
    };
    let providers = placement::active_providers(host).await?;
    let source_id = match &pin.state {
        PinState::Active { provider_id, .. } => provider_id.clone(),
        PinState::Promoting {
            source_provider_id, ..
        } => source_provider_id.clone(),
    };
    let Some(source) = providers.get(&source_id) else {
        return Err(HostError::new(
            "promotion_incomplete",
            format!("source provider {source_id} is unavailable"),
        ));
    };
    let promote_req = ComputeEnsureReq {
        session_id: request.session_id.clone(),
        min_tier: Some(ComputeTier::Container),
        required_capabilities: required_capabilities.to_vec(),
    };
    let _ = promote::promote_session(host, &pin, source, &promote_req).await?;
    let service = pinned_active_service(host, &request.session_id).await?;
    forward(host, &service, "invoke_tool", request).await
}

async fn status<H: Host>(host: &H, request: ComputeSessionReq) -> Result<Value, HostError> {
    let Some(pin) = store::get_pin(host, &request.session_id).await? else {
        return encode(&ComputeStatus {
            session_id: request.session_id,
            state: ComputeState::None,
            ..ComputeStatus::default()
        });
    };
    match pin.state {
        PinState::Active {
            provider_id,
            service,
            tier,
            ..
        } => match forward(host, &service, "status", &request).await {
            Ok(value) => Ok(value),
            Err(_) => encode(&ComputeStatus {
                session_id: request.session_id,
                runtime_id: provider_id,
                state: ComputeState::None,
                tier: Some(tier_label(tier).to_owned()),
                ..ComputeStatus::default()
            }),
        },
        PinState::Promoting {
            source_provider_id,
            dest_provider_id,
            ..
        } => encode(&ComputeStatus {
            session_id: request.session_id,
            runtime_id: dest_provider_id,
            state: ComputeState::Waking,
            tier: Some("container".to_owned()),
            detail: Some(format!("promoting from {source_provider_id}")),
            ..ComputeStatus::default()
        }),
    }
}

async fn sleep<H: Host>(host: &H, request: ComputeSessionReq) -> Result<Value, HostError> {
    let Some(pin) = store::get_pin(host, &request.session_id).await? else {
        return Err(HostError::new(
            "not_pinned",
            format!("session {} has no pinned compute", request.session_id),
        ));
    };
    match pin.state {
        PinState::Active { service, .. } => forward(host, &service, "sleep", &request).await,
        PinState::Promoting { .. } => Err(HostError::new(
            "promotion_incomplete",
            "cannot sleep session while promotion is in progress",
        )),
    }
}

async fn pull_changes<H: Host>(host: &H, request: ComputeSessionReq) -> Result<Value, HostError> {
    let Some(service) = active_pin_service(host, &request.session_id).await? else {
        return encode(&PullChangesRes::default());
    };
    match forward(host, &service, "pull_changes", &request).await {
        Ok(value) => Ok(value),
        Err(error) if error.code == "unknown_method" => encode(&PullChangesRes::default()),
        Err(error) => Err(error),
    }
}

async fn git_status<H: Host>(host: &H, request: ComputeSessionReq) -> Result<Value, HostError> {
    let Some(service) = active_pin_service(host, &request.session_id).await? else {
        return encode(&GitStatusRes::default());
    };
    match forward(host, &service, "git_status", &request).await {
        Ok(value) => Ok(value),
        Err(_) => encode(&GitStatusRes::default()),
    }
}

async fn git_diff<H: Host>(host: &H, request: RemoteGitDiffReq) -> Result<Value, HostError> {
    let Some(service) = active_pin_service(host, &request.session_id).await? else {
        return encode(&GitDiffRes::default());
    };
    match forward(host, &service, "git_diff", &request).await {
        Ok(value) => Ok(value),
        Err(_) => encode(&GitDiffRes::default()),
    }
}

async fn active_pin_service<H: Host>(
    host: &H,
    session_id: &str,
) -> Result<Option<String>, HostError> {
    let Some(pin) = store::get_pin(host, session_id).await? else {
        return Ok(None);
    };
    Ok(match pin.state {
        PinState::Active { service, .. } => Some(service),
        PinState::Promoting { .. } => None,
    })
}

fn tier_label(tier: ComputeTier) -> &'static str {
    match tier {
        ComputeTier::Isolate => "isolate",
        ComputeTier::Container => "container",
    }
}

async fn forward<H, Req>(
    host: &H,
    service: &str,
    method: &str,
    request: &Req,
) -> Result<Value, HostError>
where
    H: Host,
    Req: Serialize,
{
    host.call(service, method, encode(request)?).await
}

async fn emit_updated<H: Host>(host: &H) -> Result<(), HostError> {
    host.emit(
        topics::UI_UPDATED,
        json!({ "kind": "compute", "plugin_id": ID }),
    )
    .await
}

fn unknown(service: &str, method: &str) -> HostError {
    HostError::new(
        "unknown_method",
        format!("unsupported call {service}.{method}"),
    )
}
