use nacho_contracts::compute::{ComputeInvokeReq, ComputeTier};
use nacho_contracts::services;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes, PreInvokePayload};
use nacho_contracts::topics;
use serde_json::{Value, json};

use crate::builtin;
use crate::host::{Host, HostError, call_json, decode, encode};
use crate::store;

pub(crate) async fn dispatch_tool<H: Host>(
    host: &H,
    request: &InvokeToolReq,
) -> Result<InvokeToolRes, HostError> {
    let mode = store::session_tool_mode(host, &request.session_id).await;
    if !mode.allows_tool(&request.tool_name) {
        return Err(HostError::new(
            "tool_disabled",
            format!(
                "tool '{}' is disabled in {} tool mode",
                request.tool_name,
                mode.as_str()
            ),
        ));
    }
    if let Some(result) = run_pre_invoke(host, request).await? {
        return Ok(result);
    }
    if is_replaced_builtin(host, &request.tool_name).await {
        return external_tool(host, request).await;
    }
    if builtin::is_builtin(&request.tool_name) {
        return compute_tool(host, request).await;
    }
    external_tool(host, request).await
}

async fn run_pre_invoke<H: Host>(
    host: &H,
    request: &InvokeToolReq,
) -> Result<Option<InvokeToolRes>, HostError> {
    let initial = PreInvokePayload {
        session_id: request.session_id.clone(),
        tool_name: request.tool_name.clone(),
        arguments: request.arguments.clone(),
        result: None,
    };
    let value = host
        .emit(topics::TOOLS_PRE_INVOKE, encode(&initial)?)
        .await?;
    let resolved: PreInvokePayload = decode(value)?;
    if resolved.session_id != request.session_id
        || resolved.tool_name != request.tool_name
        || resolved.arguments != request.arguments
    {
        return Err(HostError::new(
            "invalid_pre_invoke_payload",
            "tools.pre_invoke interceptor must not mutate the invocation tuple",
        ));
    }
    Ok(resolved.result)
}

async fn is_replaced_builtin<H: Host>(host: &H, tool_name: &str) -> bool {
    if !store::disabled_builtins(host)
        .await
        .iter()
        .any(|name| name == tool_name)
    {
        return false;
    }
    for tool in store::list_tools(host).await {
        if tool.def.name == tool_name
            && !store::is_plugin_tool_disabled(host, &tool.plugin_id, &tool.def.name).await
        {
            return true;
        }
    }
    false
}

async fn compute_tool<H: Host>(
    host: &H,
    request: &InvokeToolReq,
) -> Result<InvokeToolRes, HostError> {
    let invoke_req = ComputeInvokeReq {
        request: request.clone(),
        min_tier: requested_min_tier(&request.arguments),
        required_capabilities: builtin::required_capability(&request.tool_name)
            .into_iter()
            .collect(),
    };
    match call_json(host, services::COMPUTE, "invoke_tool", &invoke_req).await {
        Ok(response) => Ok(response),
        Err(error) if is_compute_unavailable(&error) => Err(compute_unavailable(error)),
        Err(error) => Err(error),
    }
}

fn requested_min_tier(arguments: &Value) -> Option<ComputeTier> {
    match arguments.get("backend").and_then(Value::as_str) {
        Some("container") => Some(ComputeTier::Container),
        _ => None,
    }
}

fn is_compute_unavailable(error: &HostError) -> bool {
    error.code == "compute_unavailable"
        || error.code == "unknown_service"
        || error.code == "service_not_found"
        || (error.message.contains("not found") && error.message.contains(services::COMPUTE))
}

fn compute_unavailable(error: HostError) -> HostError {
    let message = if error.message.contains("compute_unavailable") {
        error.message
    } else {
        format!("compute_unavailable: {}", error.message)
    };
    HostError::new("compute_unavailable", message)
}

async fn external_tool<H: Host>(
    host: &H,
    request: &InvokeToolReq,
) -> Result<InvokeToolRes, HostError> {
    let matching: Vec<_> = store::list_tools(host)
        .await
        .into_iter()
        .filter(|tool| tool.def.name == request.tool_name)
        .collect();
    if matching.is_empty() {
        return Err(HostError::new(
            "unknown_tool",
            format!("tool {} is not registered", request.tool_name),
        ));
    }
    let mut selected = None;
    for tool in matching {
        if !store::is_plugin_tool_disabled(host, &tool.plugin_id, &tool.def.name).await {
            selected = Some(tool);
            break;
        }
    }
    let Some(tool) = selected else {
        return Err(HostError::new(
            "tool_disabled",
            format!("tool '{}' is disabled", request.tool_name),
        ));
    };
    let input = json!({
        "session_id": request.session_id,
        "tool_name": request.tool_name,
        "arguments": request.arguments
    });
    let value = host.call(&tool.service, "invoke_tool", input).await?;
    Ok(
        match serde_json::from_value::<InvokeToolRes>(value.clone()) {
            Ok(response) => response,
            Err(_) => InvokeToolRes {
                ok: true,
                summary: format!("{} completed", request.tool_name),
                output: value.to_string(),
                file_path: None,
                additions: 0,
                deletions: 0,
                backend_used: None,
                exit_code: None,
            },
        },
    )
}

pub(crate) fn failure(message: impl Into<String>) -> InvokeToolRes {
    InvokeToolRes {
        ok: false,
        summary: "tool failed".to_owned(),
        output: message.into(),
        file_path: None,
        additions: 0,
        deletions: 0,
        backend_used: None,
        exit_code: None,
    }
}
