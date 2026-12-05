use nacho_contracts::compute::{
    ComputeSessionReq, ComputeState, ComputeStatus, SessionComputeReq, SessionComputeRes,
};
use nacho_contracts::runtime::RuntimeTarget;
use nacho_contracts::services;

use crate::host::{Host, HostError, call_json, decode, encode};
use crate::manifest::LOCAL;

pub(crate) async fn ensure_switch_allowed<H: Host>(
    host: &H,
    runtimes: &[RuntimeTarget],
    session_id: &str,
    from_runtime_id: &str,
    to_runtime_id: &str,
) -> Result<(), HostError> {
    if from_runtime_id == to_runtime_id {
        return Ok(());
    }
    if from_runtime_id == LOCAL {
        return check_local_authority(host, session_id, to_runtime_id).await;
    }
    check_remote_authority(host, runtimes, session_id, from_runtime_id, to_runtime_id).await
}

async fn check_local_authority<H: Host>(
    host: &H,
    session_id: &str,
    to_runtime_id: &str,
) -> Result<(), HostError> {
    let req = SessionComputeReq {
        session_id: session_id.to_owned(),
    };
    let response: SessionComputeRes =
        call_json(host, services::COMPUTE, "get_session_compute", &req)
            .await
            .map_err(|error| {
                authority_error(LOCAL, &error.message)
            })?;
    if response.pin.is_some() {
        return Err(incompatible_pin(session_id, LOCAL, to_runtime_id));
    }
    Ok(())
}

async fn check_remote_authority<H: Host>(
    host: &H,
    runtimes: &[RuntimeTarget],
    session_id: &str,
    from_runtime_id: &str,
    to_runtime_id: &str,
) -> Result<(), HostError> {
    let Some(source) = runtimes.iter().find(|target| target.id == from_runtime_id) else {
        return Err(authority_error(
            from_runtime_id,
            "source runtime target is not active",
        ));
    };
    let req = ComputeSessionReq {
        session_id: session_id.to_owned(),
    };
    match host.call(&source.service, "status", encode(&req)?).await {
        Ok(value) => {
            let status: ComputeStatus =
                decode(value).map_err(|error| authority_error(from_runtime_id, &error.message))?;
            if status.state != ComputeState::None {
                return Err(incompatible_pin(session_id, from_runtime_id, to_runtime_id));
            }
            Ok(())
        }
        Err(error) if error.code == "unknown_method" => {
            check_compute_service_pin(host, session_id, from_runtime_id, to_runtime_id).await
        }
        Err(error) => Err(authority_error(from_runtime_id, &error.message)),
    }
}

async fn check_compute_service_pin<H: Host>(
    host: &H,
    session_id: &str,
    from_runtime_id: &str,
    to_runtime_id: &str,
) -> Result<(), HostError> {
    let req = SessionComputeReq {
        session_id: session_id.to_owned(),
    };
    let response: SessionComputeRes =
        call_json(host, services::COMPUTE, "get_session_compute", &req)
            .await
            .map_err(|error| authority_error(from_runtime_id, &error.message))?;
    if response.pin.is_some() {
        return Err(incompatible_pin(session_id, from_runtime_id, to_runtime_id));
    }
    Ok(())
}

fn incompatible_pin(session_id: &str, from_runtime_id: &str, to_runtime_id: &str) -> HostError {
    HostError::new(
        "incompatible_compute_pin",
        format!(
            "session {session_id} has a live compute pin on runtime {from_runtime_id}; clear it before switching to runtime {to_runtime_id}"
        ),
    )
}

fn authority_error(from_runtime_id: &str, detail: &str) -> HostError {
    HostError::new(
        "compute_authority_unreachable",
        format!("cannot verify compute pin on runtime {from_runtime_id}: {detail}"),
    )
}
