use nacho_contracts::compute::{ComputeSessionReq, UnpinSessionReq};
use nacho_contracts::runtime::{
    METHOD_UNPIN_COMPUTE, RegisterRuntimeReq, RuntimeReadiness, RuntimeTarget,
    UnregisterRuntimeReq,
};
use nacho_contracts::services;
use serde_json::Value;

use crate::host::{Host, HostError, call_void};
use crate::manifest::{ID, RUNTIME_ID, SERVICE};

pub(crate) async fn mount<H: Host>(host: &H) -> Result<(), HostError> {
    let request = RegisterRuntimeReq { target: target() };
    let _ = call_void(host, services::RUNTIMES, "register", &request).await;
    Ok(())
}

pub(crate) async fn unmount<H: Host>(host: &H) -> Result<(), HostError> {
    let request = UnregisterRuntimeReq {
        id: RUNTIME_ID.to_owned(),
    };
    let _ = call_void(host, services::RUNTIMES, "unregister", &request).await;
    Ok(())
}

pub(crate) async fn dispatch<H: Host>(
    host: &H,
    service: &str,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    if service != SERVICE {
        return Err(unknown(service, method));
    }
    match method {
        "run_turn" => forward(host, "run_turn", input).await,
        "resume" => forward(host, "resume", input).await,
        "steer" => forward(host, "steer", input).await,
        "cancel_turn" => forward(host, "cancel_turn", input).await,
        "turn_status" => forward(host, "turn_status", input).await,
        METHOD_UNPIN_COMPUTE => unpin_compute(host, input).await,
        _ => Err(unknown(service, method)),
    }
}

async fn unpin_compute<H: Host>(host: &H, input: Value) -> Result<Value, HostError> {
    let request: ComputeSessionReq = serde_json::from_value(input)
        .map_err(|error| HostError::new("decode", error.to_string()))?;
    let unpin = UnpinSessionReq {
        session_id: request.session_id,
    };
    call_void(host, services::COMPUTE, "unpin_session", &unpin).await?;
    Ok(Value::Null)
}

async fn forward<H: Host>(host: &H, method: &str, input: Value) -> Result<Value, HostError> {
    host.call(services::LOOP, method, input).await
}

fn target() -> RuntimeTarget {
    RuntimeTarget {
        id: RUNTIME_ID.to_owned(),
        plugin_id: ID.to_owned(),
        service: SERVICE.to_owned(),
        label: "This machine".to_owned(),
        icon: "laptop".to_owned(),
        description: "Run directly on this machine with direct files, shell, and Git".to_owned(),
        priority: 50,
        readiness: RuntimeReadiness::Ready,
        status_detail: None,
        connect_action: None,
        connect_label: None,
        disconnect_action: None,
        deploy_plan: None,
        auth_prompt: None,
        inventory: None,
    }
}

fn unknown(service: &str, method: &str) -> HostError {
    HostError::new(
        "unknown_method",
        format!("unsupported call {service}.{method}"),
    )
}