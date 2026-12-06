use nacho_contracts::compute::{
    ComputeCapability, ComputeCapacityRes, ComputeEnsureReq, ComputeEnsureRes, ComputeProvider,
    ComputeSessionReq, ComputeState, ComputeStatus, ComputeTier, ProviderAdmission,
    RegisterComputeProviderReq, UnregisterComputeProviderReq,
};
use nacho_contracts::services;
use nacho_contracts::tools::InvokeToolReq;
use nacho_contracts::topics;
use serde_json::Value;

use crate::execute;
use crate::host::{Host, HostError, call_void, decode, encode};
use crate::manifest::{ID, PROVIDER_ID, SERVICE};

pub(crate) async fn mount<H: Host>(host: &H) -> Result<(), HostError> {
    let request = RegisterComputeProviderReq {
        provider: provider(host).await,
    };
    call_void(host, services::COMPUTE, "register", &request).await
}

pub(crate) async fn on_event<H: Host>(host: &H, topic: &str) -> Result<(), HostError> {
    if topic != topics::PLUGIN_DEACTIVATED {
        return Ok(());
    }
    let request = RegisterComputeProviderReq {
        provider: provider(host).await,
    };
    let _ = call_void(host, services::COMPUTE, "register", &request).await;
    Ok(())
}

pub(crate) async fn unmount<H: Host>(host: &H) -> Result<(), HostError> {
    let request = UnregisterComputeProviderReq {
        id: PROVIDER_ID.to_owned(),
    };
    let _ = call_void(host, services::COMPUTE, "unregister", &request).await;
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
        "ensure" => ensure(host, decode(input)?).await,
        "invoke_tool" => invoke_tool(host, decode(input)?).await,
        "capacity" => capacity(),
        "status" => status(decode(input)?),
        "clear" => {
            let _: ComputeSessionReq = decode(input)?;
            Ok(Value::Null)
        }
        _ => Err(unknown(service, method)),
    }
}

async fn ensure<H: Host>(host: &H, request: ComputeEnsureReq) -> Result<Value, HostError> {
    encode(&ComputeEnsureRes {
        session_id: request.session_id,
        provider_id: PROVIDER_ID.to_owned(),
        service: SERVICE.to_owned(),
        tier: ComputeTier::Container,
        generation: Some(PROVIDER_ID.to_owned()),
        workspace_id: None,
        capabilities: capabilities(host).await,
        detail: None,
    })
}

async fn invoke_tool<H: Host>(host: &H, request: InvokeToolReq) -> Result<Value, HostError> {
    let result = execute::dispatch_tool(host, &request).await?;
    encode(&result)
}

fn capacity() -> Result<Value, HostError> {
    encode(&ComputeCapacityRes {
        admission: ProviderAdmission::Open,
        available_slots: None,
        active_sessions: 0,
    })
}

fn status(request: ComputeSessionReq) -> Result<Value, HostError> {
    encode(&ComputeStatus {
        session_id: request.session_id,
        runtime_id: PROVIDER_ID.to_owned(),
        state: ComputeState::None,
        tier: None,
        instance_size: None,
        detail: None,
        can_sleep: false,
        can_pull_changes: false,
    })
}

async fn capabilities<H: Host>(_host: &H) -> Vec<ComputeCapability> {
    vec![
        ComputeCapability::WorkspaceFiles,
        ComputeCapability::Shell,
        ComputeCapability::CodeExec,
        ComputeCapability::CodeExecJs,
    ]
}

async fn provider<H: Host>(host: &H) -> ComputeProvider {
    ComputeProvider {
        id: PROVIDER_ID.to_owned(),
        plugin_id: ID.to_owned(),
        service: SERVICE.to_owned(),
        label: "Local host".to_owned(),
        description: "Run files, shell, and code execution directly on this machine".to_owned(),
        tier: ComputeTier::Container,
        priority: 100,
        admission: ProviderAdmission::Open,
        capabilities: capabilities(host).await,
        container_capabilities: None,
        status_detail: None,
    }
}

fn unknown(service: &str, method: &str) -> HostError {
    HostError::new(
        "unknown_method",
        format!("unsupported call {service}.{method}"),
    )
}
