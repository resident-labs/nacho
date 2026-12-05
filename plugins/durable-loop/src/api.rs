use nacho_contracts::agent::{CompactReq, ResumeReq, RunTurnReq, SteerReq, SteerRes};
use nacho_contracts::services;
use nacho_contracts::tools::{CancelTurnReq, TurnStatusReq, TurnStatusRes};
use nacho_contracts::topics;
use serde_json::{Value, json};

use crate::clear;
use crate::commands;
use crate::compact;
use crate::driver;
use crate::host::{Host, HostError, decode, encode};
use crate::store;

pub(crate) async fn mount<H: Host>(host: &H) -> Result<(), HostError> {
    commands::register_commands(host).await;
    Ok(())
}

pub(crate) async fn unmount<H: Host>(host: &H) -> Result<(), HostError> {
    commands::unregister_commands(host).await;
    Ok(())
}

pub(crate) async fn dispatch<H: Host>(
    host: &H,
    service: &str,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    if service != services::LOOP {
        return Err(unknown(service, method));
    }
    match method {
        "run_turn" => run_turn(host, decode(input)?).await,
        "resume" => resume(host, decode(input)?).await,
        "steer" => steer(host, decode(input)?).await,
        "compact" => compact_session(host, decode(input)?).await,
        "clear" => encode(&clear::clear(host, decode(input)?).await?),
        "run_command" => encode(&commands::run_command(host, decode(input)?).await?),
        "cancel_turn" => cancel_turn(host, decode(input)?).await,
        "turn_status" => turn_status(host, decode(input)?).await,
        _ => Err(unknown(service, method)),
    }
}

async fn run_turn<H: Host>(host: &H, request: RunTurnReq) -> Result<Value, HostError> {
    let response = driver::run_turn(host, request).await?;
    encode(&response)
}

async fn resume<H: Host>(host: &H, request: ResumeReq) -> Result<Value, HostError> {
    let response = driver::resume(host, request).await?;
    encode(&response)
}

async fn compact_session<H: Host>(host: &H, request: CompactReq) -> Result<Value, HostError> {
    let response = compact::compact(host, request).await?;
    encode(&response)
}

async fn steer<H: Host>(host: &H, request: SteerReq) -> Result<Value, HostError> {
    if request.content.trim().is_empty()
        && request.images.is_empty()
        && request.attachments.is_empty()
    {
        return Err(HostError::new("empty_steer", "steer message is empty"));
    }
    if external_turn_running(host, &request.session_id).await? {
        return Err(HostError::new(
            "steer_unsupported",
            "steer is not supported while an external turn is running",
        ));
    }
    let queued = store::enqueue_steer(host, &request).await?;
    let payload = json!({
        "session_id": &request.session_id,
        "action": "steer",
        "queued": queued
    });
    let _ = host.emit(topics::UI_UPDATED, payload).await;
    encode(&SteerRes { queued })
}

async fn external_turn_running<H: Host>(host: &H, session_id: &str) -> Result<bool, HostError> {
    if !store::status(host, session_id).await?.running {
        return Ok(false);
    }
    Ok(store::load(host, session_id)
        .await?
        .is_some_and(|checkpoint| checkpoint.external_service.is_some()))
}

async fn cancel_turn<H: Host>(host: &H, request: CancelTurnReq) -> Result<Value, HostError> {
    store::cancel(host, &request.session_id).await?;
    let payload = encode(&request)?;
    let _ = host.emit(topics::AGENT_CANCEL_REQUESTED, payload).await;
    let payload = json!({
        "session_id": request.session_id,
        "action": "cancel"
    });
    let _ = host.emit(topics::UI_UPDATED, payload).await;
    Ok(Value::Null)
}

async fn turn_status<H: Host>(host: &H, request: TurnStatusReq) -> Result<Value, HostError> {
    let status = store::status(host, &request.session_id)
        .await
        .unwrap_or_else(|_| TurnStatusRes {
            session_id: request.session_id.clone(),
            ..TurnStatusRes::default()
        });
    encode(&status)
}

fn unknown(service: &str, method: &str) -> HostError {
    HostError::new(
        "unknown_method",
        format!("unsupported call {service}.{method}"),
    )
}
