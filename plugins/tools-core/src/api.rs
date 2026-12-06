use std::collections::BTreeSet;

use nacho_contracts::compute::{
    ComputeCapability, SessionCapabilitiesRes, SessionComputeReq,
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
        "hide_plugin_tools" => set_plugin_tools_hidden(host, decode(input)?, true).await,
        "show_plugin_tools" => set_plugin_tools_hidden(host, decode(input)?, false).await,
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
    let is_nested = execute::normalized_parent_call_id(request.parent_call_id.as_deref()).is_some();
    if is_nested
        && request
            .session_id
            .as_deref()
            .map(str::trim)
            .is_none_or(str::is_empty)
    {
        return Err(HostError::new(
            "invalid_argument",
            "session_id is required for nested list_defs",
        ));
    }
    let capabilities = available_capabilities(host, request.session_id.as_deref()).await;
    let mut tools = builtin::definitions();
    tools.retain(|tool| {
        builtin::required_capability(&tool.name)
            .is_none_or(|capability| capabilities.contains(&capability))
    });
    let registered = store::load_enabled_registered_tools(host).await?;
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
    if is_nested {
        tools.retain(|tool| tool.name != "code_exec");
    } else if let Some(session_id) = request.session_id.as_deref() {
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
    let req = SessionComputeReq {
        session_id: session_id.map(str::trim).unwrap_or_default().to_owned(),
    };
    call_json::<_, _, SessionCapabilitiesRes>(host, services::COMPUTE, "capabilities", &req)
        .await
        .map_or_else(|_| Vec::new(), |res| res.capabilities)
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

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PluginToolsVisibilityReq {
    plugin_id: String,
}

async fn set_plugin_tools_hidden<H: Host>(
    host: &H,
    request: PluginToolsVisibilityReq,
    hidden: bool,
) -> Result<Value, HostError> {
    let plugin_id = request.plugin_id.trim();
    if plugin_id.is_empty() {
        return Err(HostError::new("invalid_input", "plugin_id is required"));
    }
    store::set_plugin_tools_hidden(host, plugin_id, hidden).await?;
    let reason = if hidden {
        "hide_plugin_tools"
    } else {
        "show_plugin_tools"
    };
    emit_ui(host, reason, Some(plugin_id)).await;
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
