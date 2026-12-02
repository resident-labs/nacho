use nacho_contracts::agent::{
    ExternalTurnReq, ExternalTurnRes, LoopCheckpoint, RunTurnReq, TurnRes,
};
use nacho_contracts::llm::ChatMessage;
use nacho_contracts::topics;
use serde_json::{Map, Value, json};

use crate::host::{Host, HostError, call_json};
use crate::machine;
use crate::store;

pub(crate) struct ExternalRun<'a> {
    pub service: &'a str,
    pub request: &'a RunTurnReq,
    pub account_id: Option<&'a str>,
}

pub(crate) async fn run<H: Host>(
    host: &H,
    checkpoint: &mut LoopCheckpoint,
    params: ExternalRun<'_>,
) -> Result<TurnRes, HostError> {
    emit_thinking(host, checkpoint).await;
    store::clear_stream(host, &checkpoint.session_id).await;
    let ext_req = ExternalTurnReq {
        session_id: checkpoint.session_id.clone(),
        turn_id: checkpoint.turn_id,
        prompt: params.request.prompt.clone(),
        images: params.request.images.clone(),
        system_prompt: system_prompt(checkpoint),
        model_config: checkpoint.model_config.clone(),
        account_id: params.account_id.map(str::to_owned),
    };
    let result =
        call_json::<_, _, ExternalTurnRes>(host, params.service, "run_external_turn", &ext_req)
            .await;
    store::clear_stream(host, &checkpoint.session_id).await;
    if store::is_cancelled(host, &checkpoint.session_id).await {
        cancel_completed(host, checkpoint).await?;
        return Ok(machine::turn_response(checkpoint, 1));
    }
    checkpoint.step += 1;
    match result {
        Ok(res) => match res.error {
            Some(error) => {
                fail(
                    host,
                    checkpoint,
                    error,
                    res.error_code.as_deref(),
                    params.account_id,
                )
                .await?;
            }
            None => complete(host, checkpoint, res.answer).await?,
        },
        Err(error) => {
            fail(
                host,
                checkpoint,
                error.message,
                Some(&error.code),
                params.account_id,
            )
            .await?;
        }
    }
    Ok(machine::turn_response(checkpoint, 1))
}

pub(crate) async fn abort<H: Host>(
    host: &H,
    checkpoint: &mut LoopCheckpoint,
    reason: String,
    account_id: Option<&str>,
) -> Result<TurnRes, HostError> {
    fail(host, checkpoint, reason, Some("turn_aborted"), account_id).await?;
    Ok(machine::turn_response(checkpoint, 0))
}

pub(crate) async fn cancel<H: Host>(host: &H, session_id: &str) {
    let Some(service) = store::active_external_service(host, session_id).await else {
        return;
    };
    let _ = host
        .call(
            &service,
            "cancel_external_turn",
            json!({ "session_id": session_id }),
        )
        .await;
}

pub(crate) fn done_error_payload(
    checkpoint: &LoopCheckpoint,
    error: &str,
    error_code: Option<&str>,
    account_id: Option<&str>,
) -> Value {
    let mut map = Map::new();
    map.insert("session_id".to_owned(), json!(&checkpoint.session_id));
    map.insert("turn_id".to_owned(), json!(checkpoint.turn_id));
    map.insert("error".to_owned(), json!(error));
    if let Some(code) = error_code.map(str::trim).filter(|code| !code.is_empty()) {
        map.insert("error_code".to_owned(), json!(code));
    }
    if let Some(id) = account_id.map(str::trim).filter(|id| !id.is_empty()) {
        map.insert("account_id".to_owned(), json!(id));
    }
    Value::Object(map)
}

async fn complete<H: Host>(
    host: &H,
    checkpoint: &mut LoopCheckpoint,
    answer: String,
) -> Result<(), HostError> {
    checkpoint.messages.push(ChatMessage {
        role: "assistant".to_owned(),
        content: answer.clone(),
        images: Vec::new(),
        tool_calls: Vec::new(),
        tool_call_id: None,
    });
    machine::set_completed(checkpoint, &answer);
    store::save(host, checkpoint).await?;
    if !answer.trim().is_empty() {
        let event = json!({ "role": "assistant", "content": &answer });
        store::append(host, &checkpoint.session_id, "assistant_message", event).await?;
    }
    let payload = json!({
        "session_id": &checkpoint.session_id,
        "turn_id": checkpoint.turn_id,
        "answer": answer
    });
    let _ = host.emit(topics::AGENT_DONE, payload).await;
    emit_ui(host, checkpoint).await;
    Ok(())
}

async fn fail<H: Host>(
    host: &H,
    checkpoint: &mut LoopCheckpoint,
    error: String,
    error_code: Option<&str>,
    account_id: Option<&str>,
) -> Result<(), HostError> {
    machine::set_failed(checkpoint, &error);
    store::save(host, checkpoint).await?;
    let event = json!({ "role": "system", "content": &error });
    store::append(host, &checkpoint.session_id, "error", event).await?;
    let payload = done_error_payload(checkpoint, &error, error_code, account_id);
    let _ = host.emit(topics::AGENT_DONE, payload).await;
    emit_ui(host, checkpoint).await;
    Ok(())
}

async fn cancel_completed<H: Host>(
    host: &H,
    checkpoint: &mut LoopCheckpoint,
) -> Result<(), HostError> {
    machine::set_completed(checkpoint, "Stopped.");
    store::save(host, checkpoint).await?;
    store::clear_steer(host, &checkpoint.session_id).await;
    let payload = json!({
        "session_id": &checkpoint.session_id,
        "turn_id": checkpoint.turn_id,
        "answer": "Stopped."
    });
    store::append(host, &checkpoint.session_id, "cancelled", payload.clone()).await?;
    let _ = host.emit(topics::AGENT_CANCELLED, payload.clone()).await;
    let _ = host.emit(topics::AGENT_DONE, payload).await;
    emit_ui(host, checkpoint).await;
    Ok(())
}

fn system_prompt(checkpoint: &LoopCheckpoint) -> Option<String> {
    checkpoint
        .messages
        .first()
        .filter(|message| message.role == "system" && !message.content.trim().is_empty())
        .map(|message| message.content.clone())
}

async fn emit_thinking<H: Host>(host: &H, checkpoint: &LoopCheckpoint) {
    let payload = json!({
        "session_id": &checkpoint.session_id,
        "turn_id": checkpoint.turn_id,
        "step": checkpoint.step
    });
    let _ = host.emit(topics::AGENT_THINKING, payload).await;
}

async fn emit_ui<H: Host>(host: &H, checkpoint: &LoopCheckpoint) {
    let payload = json!({
        "session_id": &checkpoint.session_id,
        "turn_id": checkpoint.turn_id,
        "step": checkpoint.step,
        "phase": &checkpoint.phase
    });
    let _ = host.emit(topics::UI_UPDATED, payload).await;
}
