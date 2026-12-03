use std::collections::BTreeSet;

use nacho_contracts::services;
use nacho_contracts::tools::{
    GetSessionToolModeReq, InvokeToolReq, InvokeToolRes, ListToolsReq, ListToolsRes,
    RegisterToolReq, SessionToolModeRes, SetSessionToolModeReq,
};
use nacho_contracts::topics;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::builtin;
use crate::execute;
use crate::host::{Host, HostError, decode, encode};
use crate::sandbox;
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
        "list_defs" => list_defs(host, input).await,
        "register_tool" => register_tool(host, decode(input)?).await,
        "unregister_plugin" => unregister_plugin(host, decode(input)?).await,
        "set_disabled_builtins" => set_disabled_builtins(host, decode(input)?).await,
        "set_session_tool_mode" => set_session_tool_mode(host, decode(input)?).await,
        "get_session_tool_mode" => get_session_tool_mode(host, decode(input)?).await,
        "invoke" => invoke(host, decode(input)?).await,
        _ => Err(unknown(service, method)),
    }
}

async fn list_defs<H: Host>(host: &H, input: Value) -> Result<Value, HostError> {
    let req: ListToolsReq = if input.is_null() {
        ListToolsReq::default()
    } else {
        decode(input)?
    };
    let session_id = req.session_id.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let mut listed = if !req.host_only
        && let Some(session_id) = session_id
        && sandbox::session_sandbox(host, session_id).await?.is_some()
    {
        sandbox::list_merged_defs(host, session_id).await?
    } else {
        local_list_defs(host).await
    };
    if let Some(session_id) = session_id {
        let mode = store::session_tool_mode(host, session_id).await;
        listed.tools.retain(|tool| mode.allows_tool(&tool.name));
    }
    encode(&listed)
}

async fn local_list_defs<H: Host>(host: &H) -> ListToolsRes {
    let mut tools = builtin::definitions();
    if !has_shell_service(host).await {
        tools.retain(|tool| tool.name != builtin::RUN_COMMAND);
    }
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
    ListToolsRes { tools }
}

#[derive(Deserialize)]
struct KernelServicesRes {
    #[serde(default)]
    active_services: Vec<String>,
}

async fn has_shell_service<H: Host>(host: &H) -> bool {
    let Ok(value) = host
        .call(services::KERNEL_CONTROL, "status", Value::Null)
        .await
    else {
        return true;
    };
    let Ok(status) = serde_json::from_value::<KernelServicesRes>(value) else {
        return true;
    };
    status
        .active_services
        .iter()
        .any(|service| service == services::SHELL_LOCAL || service == services::EXEC)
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
