use nacho_contracts::compute::{ComputeInvokeReq, ComputeTier};
use nacho_contracts::services;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes, PreInvokePayload};
use nacho_contracts::topics;
use serde_json::{Value, json};

use crate::builtin;
use crate::host::{Host, HostError, encode};
use crate::store;
use crate::tool_images::validate_tool_images;

pub(crate) fn normalized_parent_call_id(parent_call_id: Option<&str>) -> Option<&str> {
    parent_call_id.map(str::trim).filter(|id| !id.is_empty())
}

pub(crate) async fn dispatch_tool<H: Host>(
    host: &H,
    request: &InvokeToolReq,
) -> Result<InvokeToolRes, HostError> {
    if normalized_parent_call_id(request.parent_call_id.as_deref()).is_some() {
        if request.tool_name == "code_exec" {
            return Err(HostError::new(
                "nested_code_exec_forbidden",
                "nested tool call cannot invoke 'code_exec'",
            ));
        }
    } else {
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
    }
    let mut response = if let Some(result) = run_pre_invoke(host, request).await? {
        result
    } else if is_replaced_builtin(host, &request.tool_name).await? {
        external_tool(host, request).await?
    } else if builtin::is_builtin(&request.tool_name) {
        compute_tool(host, request).await?
    } else {
        external_tool(host, request).await?
    };
    validate_tool_images(&mut response.images)
        .map_err(|reason| HostError::new("invalid_tool_images", format!("invalid_tool_images: {reason}")))?;
    Ok(response)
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
    let resolved: PreInvokePayload = serde_json::from_value(value).map_err(|_| {
        HostError::new(
            "invalid_tool_images",
            "invalid_tool_images: invalid tools.pre_invoke response payload",
        )
    })?;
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

async fn is_replaced_builtin<H: Host>(host: &H, tool_name: &str) -> Result<bool, HostError> {
    if !store::disabled_builtins(host)
        .await
        .iter()
        .any(|name| name == tool_name)
    {
        return Ok(false);
    }
    let enabled = store::load_enabled_registered_tools(host).await?;
    Ok(enabled.iter().any(|tool| tool.def.name == tool_name))
}

async fn compute_tool<H: Host>(
    host: &H,
    request: &InvokeToolReq,
) -> Result<InvokeToolRes, HostError> {
    let invoke_req = ComputeInvokeReq {
        request: request.clone(),
        min_tier: requested_min_tier(&request.arguments),
        required_capabilities: builtin::required_capabilities_for_invoke(
            &request.tool_name,
            &request.arguments,
        ),
    };
    let value = match host
        .call(services::COMPUTE, "invoke_tool", encode(&invoke_req)?)
        .await
    {
        Ok(value) => value,
        Err(error) if is_compute_unavailable(&error) => return Err(compute_unavailable(error)),
        Err(error) => return Err(error),
    };
    serde_json::from_value(value).map_err(|_| {
        HostError::new(
            "invalid_tool_images",
            "invalid_tool_images: tool returned a malformed response payload",
        )
    })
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
    let hidden = store::load_hidden_plugins(host).await?;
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
    let selected = matching
        .into_iter()
        .find(|tool| !hidden.contains(&tool.plugin_id));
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
    let has_images = value.as_object().is_some_and(|obj| obj.contains_key("images"));
    match serde_json::from_value::<InvokeToolRes>(value.clone()) {
        Ok(response) => Ok(response),
        Err(_) if has_images => Err(HostError::new(
            "invalid_tool_images",
            "invalid_tool_images: tool returned a malformed images payload",
        )),
        Err(_) => Ok(InvokeToolRes {
            ok: true,
            summary: format!("{} completed", request.tool_name),
            output: value.to_string(),
            file_path: None,
            additions: 0,
            deletions: 0,
            backend_used: None,
            exit_code: None,
            run_id: None,
            images: Vec::new(),
        }),
    }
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
        run_id: None,
        images: Vec::new(),
    }
}
