use std::collections::BTreeSet;

use nacho_contracts::compute::{
    ComputeCapability, ComputePin, ComputePoolPolicy, ComputeProvider, ListComputeProvidersRes,
    PinState, ProviderAdmission, SessionComputeReq, SessionComputeRes,
};
use nacho_contracts::services;
use nacho_contracts::tools::{
    GetSessionToolModeReq, InvokeToolReq, InvokeToolRes, ListToolsReq, ListToolsRes,
    RegisterToolReq, SessionToolModeRes, SetSessionToolModeReq, ToolMode,
};
use nacho_contracts::topics;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::builtin;
use crate::execute;
use crate::host::{Host, HostError, call_json, decode, encode};
use crate::store::{self, StoredTool};

pub(crate) async fn dispatch<H: Host>(
    host: &H,
    service: &str,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    if service != services::TOOLS {
        return Err(unknown(service, method));
    }
    match method {
        "list_defs" => list_defs(host, decode_list_req(input)?).await,
        "register_tool" => register_tool(host, decode(input)?).await,
        "unregister_plugin" => unregister_plugin(host, decode(input)?).await,
        "set_disabled_builtins" => set_disabled_builtins(host, decode(input)?).await,
        "set_session_tool_mode" => set_session_tool_mode(host, decode(input)?).await,
        "get_session_tool_mode" => get_session_tool_mode(host, decode(input)?).await,
        "invoke" => invoke(host, decode(input)?).await,
        _ => Err(unknown(service, method)),
    }
}

fn decode_list_req(input: Value) -> Result<ListToolsReq, HostError> {
    if input.is_null() {
        Ok(ListToolsReq::default())
    } else {
        decode(input)
    }
}

async fn list_defs<H: Host>(host: &H, request: ListToolsReq) -> Result<Value, HostError> {
    let capabilities = available_capabilities(host, request.session_id.as_deref()).await;
    let mut tools = builtin::definitions();
    tools.retain(|tool| {
        builtin::required_capability(&tool.name)
            .is_none_or(|capability| capabilities.contains(&capability))
    });
    let registered = store::list_tools(host).await;
    let disabled = store::disabled_builtins(host).await;
    tools.retain(|tool| {
        !(disabled.contains(&tool.name) && registered.iter().any(|r| r.def.name == tool.name))
    });
    let mut names: BTreeSet<String> = tools.iter().map(|tool| tool.name.clone()).collect();
    for stored in registered {
        if names.insert(stored.def.name.clone()) {
            tools.push(stored.def);
        }
    }
    if let Some(session_id) = request.session_id.as_deref() {
        let mode = store::session_tool_mode(host, session_id).await;
        if mode != ToolMode::All {
            tools.retain(|tool| mode.allows_tool(&tool.name));
        }
    }
    encode(&ListToolsRes { tools })
}

async fn available_capabilities<H: Host>(
    host: &H,
    session_id: Option<&str>,
) -> Vec<ComputeCapability> {
    let Ok(listed) = call_json::<_, _, ListComputeProvidersRes>(
        host,
        services::COMPUTE,
        "list",
        &Value::Null,
    )
    .await
    else {
        return Vec::new();
    };
    if let Some(session_id) = session_id.map(str::trim).filter(|id| !id.is_empty()) {
        let req = SessionComputeReq {
            session_id: session_id.to_owned(),
        };
        let Ok(session) = call_json::<_, _, SessionComputeRes>(
            host,
            services::COMPUTE,
            "get_session_compute",
            &req,
        )
        .await
        else {
            return Vec::new();
        };
        if let Some(pin) = session.pin {
            return pinned_capabilities(&listed.providers, &pin);
        }
        if let Some(override_id) = session.override_provider_id {
            return override_capabilities(&listed, &override_id);
        }
    }
    pool_capabilities(&listed)
}

fn pinned_capabilities(providers: &[ComputeProvider], pin: &ComputePin) -> Vec<ComputeCapability> {
    let provider = match &pin.state {
        PinState::Active { provider_id, .. } => find_provider(providers, provider_id),
        PinState::Promoting {
            dest_provider_id,
            source_provider_id,
            ..
        } => find_provider(providers, dest_provider_id)
            .or_else(|| find_provider(providers, source_provider_id)),
    };
    match provider {
        Some(provider) if provider.admission != ProviderAdmission::Unavailable => {
            provider.capabilities.clone()
        }
        _ => Vec::new(),
    }
}

fn override_capabilities(
    listed: &ListComputeProvidersRes,
    provider_id: &str,
) -> Vec<ComputeCapability> {
    match find_provider(&listed.providers, provider_id) {
        Some(provider) if is_pool_eligible(provider, &listed.policy) => {
            provider.capabilities.clone()
        }
        _ => Vec::new(),
    }
}

fn pool_capabilities(listed: &ListComputeProvidersRes) -> Vec<ComputeCapability> {
    let mut capabilities = Vec::new();
    for provider in &listed.providers {
        if !is_pool_eligible(provider, &listed.policy) {
            continue;
        }
        for capability in &provider.capabilities {
            if !capabilities.contains(capability) {
                capabilities.push(*capability);
            }
        }
    }
    capabilities
}

fn find_provider<'a>(
    providers: &'a [ComputeProvider],
    provider_id: &str,
) -> Option<&'a ComputeProvider> {
    providers.iter().find(|provider| provider.id == provider_id)
}

fn is_pool_eligible(provider: &ComputeProvider, policy: &ComputePoolPolicy) -> bool {
    if provider.admission != ProviderAdmission::Open {
        return false;
    }
    policy
        .tiers
        .iter()
        .find(|tier| tier.provider_id == provider.id)
        .is_none_or(|tier| tier.enabled)
}

async fn register_tool<H: Host>(host: &H, request: RegisterToolReq) -> Result<Value, HostError> {
    let stored = StoredTool {
        plugin_id: request.plugin_id.clone(),
        service: request.service,
        def: request.def,
    };
    store::put_tool(host, &stored).await?;
    emit_ui(host, "register_tool", Some(&request.plugin_id)).await;
    Ok(Value::Null)
}

#[derive(Debug, Deserialize)]
struct DisabledBuiltinsReq {
    names: Vec<String>,
}

async fn set_disabled_builtins<H: Host>(
    host: &H,
    request: DisabledBuiltinsReq,
) -> Result<Value, HostError> {
    let known = builtin::definitions();
    if let Some(unknown) = request
        .names
        .iter()
        .find(|name| !known.iter().any(|tool| &tool.name == *name))
    {
        return Err(HostError::new(
            "invalid_input",
            format!("'{unknown}' is not a built-in tool"),
        ));
    }
    store::set_disabled_builtins(host, &request.names).await?;
    Ok(Value::Null)
}

async fn set_session_tool_mode<H: Host>(
    host: &H,
    request: SetSessionToolModeReq,
) -> Result<Value, HostError> {
    let session_id = request.session_id.trim();
    if session_id.is_empty() {
        return Err(HostError::new("invalid_input", "session_id is required"));
    }
    store::set_session_tool_mode(host, session_id, request.mode).await?;
    encode(&SessionToolModeRes {
        session_id: session_id.to_owned(),
        mode: request.mode,
    })
}

async fn get_session_tool_mode<H: Host>(
    host: &H,
    request: GetSessionToolModeReq,
) -> Result<Value, HostError> {
    let session_id = request.session_id.trim();
    if session_id.is_empty() {
        return Err(HostError::new("invalid_input", "session_id is required"));
    }
    let mode = store::session_tool_mode(host, session_id).await;
    encode(&SessionToolModeRes {
        session_id: session_id.to_owned(),
        mode,
    })
}

#[derive(Debug, Deserialize)]
struct UnregisterReq {
    plugin_id: String,
}

async fn unregister_plugin<H: Host>(host: &H, request: UnregisterReq) -> Result<Value, HostError> {
    store::delete_plugin(host, &request.plugin_id).await?;
    emit_ui(host, "unregister_plugin", Some(&request.plugin_id)).await;
    Ok(Value::Null)
}

async fn invoke<H: Host>(host: &H, request: InvokeToolReq) -> Result<Value, HostError> {
    let result: InvokeToolRes = match execute::dispatch_tool(host, &request).await {
        Ok(response) => response,
        Err(error) => execute::failure(error.message),
    };
    encode(&result)
}

async fn emit_ui<H: Host>(host: &H, action: &str, plugin_id: Option<&str>) {
    let payload = json!({
        "area": "tools",
        "action": action,
        "plugin_id": plugin_id
    });
    let _ = host.emit(topics::UI_UPDATED, payload).await;
}

fn unknown(service: &str, method: &str) -> HostError {
    HostError::new(
        "unknown_method",
        format!("unsupported call {service}.{method}"),
    )
}
