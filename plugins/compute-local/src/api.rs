use nacho_contracts::compute::{
    ComputeCapability, ComputeCapacityRes, ComputeEnsureReq, ComputeEnsureRes, ComputeProvider,
    ComputeSessionReq, ComputeState, ComputeStatus, ComputeTier, ProviderAdmission,
    RegisterComputeProviderReq, UnregisterComputeProviderReq,
};
use nacho_contracts::services;
use nacho_contracts::tools::InvokeToolReq;
use serde_json::Value;

use crate::execute;
use crate::host::{Host, HostError, call_void, decode, encode};
use crate::manifest::{ID, PROVIDER_ID, SERVICE};

pub(crate) async fn mount<H: Host>(host: &H) -> Result<(), HostError> {
    let request = RegisterComputeProviderReq {
        provider: provider(),
    };
    call_void(host, services::COMPUTE, "register", &request).await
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
        "ensure" => ensure(decode(input)?),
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

fn ensure(request: ComputeEnsureReq) -> Result<Value, HostError> {
    encode(&ComputeEnsureRes {
        session_id: request.session_id,
        provider_id: PROVIDER_ID.to_owned(),
        service: SERVICE.to_owned(),
        tier: ComputeTier::Container,
        generation: Some(PROVIDER_ID.to_owned()),
        capabilities: capabilities(),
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
        state: ComputeState::Awake,
        tier: Some("container".to_owned()),
        instance_size: None,
        detail: None,
        can_sleep: false,
        can_pull_changes: false,
    })
}

fn capabilities() -> Vec<ComputeCapability> {
    vec![
        ComputeCapability::WorkspaceFiles,
        ComputeCapability::Shell,
        ComputeCapability::CodeExec,
    ]
}

fn provider() -> ComputeProvider {
    ComputeProvider {
        id: PROVIDER_ID.to_owned(),
        plugin_id: ID.to_owned(),
        service: SERVICE.to_owned(),
        label: "Local host".to_owned(),
        description: "Run files, shell, and code execution directly on this machine".to_owned(),
        tier: ComputeTier::Container,
        priority: 50,
        admission: ProviderAdmission::Open,
        capabilities: capabilities(),
        compatible_targets: Vec::new(),
        status_detail: None,
    }
}

fn unknown(service: &str, method: &str) -> HostError {
    HostError::new(
        "unknown_method",
        format!("unsupported call {service}.{method}"),
    )
}
