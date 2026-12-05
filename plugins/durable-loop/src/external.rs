use nacho_contracts::agent::{
    ExternalTurnReq, ExternalTurnRes, LoopCheckpoint, RunTurnReq, TurnRes,
};
use nacho_contracts::llm::ChatMessage;
use nacho_contracts::topics;
use serde_json::json;

use crate::driver::{cancelled, emit_thinking, emit_ui, on_failure};
use crate::host::{Host, HostError, call_json};
use crate::machine;
use crate::store;

pub(crate) struct ExternalRun<'a> {
    pub service: &'a str,
    pub request: &'a RunTurnReq,
    pub fresh: bool,
}

pub(crate) async fn run<H: Host>(
    host: &H,
    checkpoint: &mut LoopCheckpoint,
    params: ExternalRun<'_>,
) -> Result<TurnRes, HostError> {
    emit_thinking(host, checkpoint).await;
    store::clear_stream(host, &checkpoint.session_id).await;
    if store::is_cancelled(host, &checkpoint.session_id).await {
        cancelled(host, checkpoint).await?;
        return Ok(machine::turn_response(checkpoint, 0));
    }
    let ext_req = ExternalTurnReq {
        session_id: checkpoint.session_id.clone(),
        turn_id: checkpoint.turn_id,
        prompt: params.request.prompt.clone(),
        images: params.request.images.clone(),
        system_prompt: system_prompt(checkpoint),
        fresh: params.fresh,
        model_config: checkpoint.model_config.clone(),
    };
    let result =
        call_json::<_, _, ExternalTurnRes>(host, params.service, "run_external_turn", &ext_req)
            .await;
    store::clear_stream(host, &checkpoint.session_id).await;
    if store::is_cancelled(host, &checkpoint.session_id).await {
        cancelled(host, checkpoint).await?;
        return Ok(machine::turn_response(checkpoint, 1));
    }
    checkpoint.step += 1;
    match result {
        Ok(res) => complete(host, checkpoint, res.answer).await?,
        Err(error) => fail(host, checkpoint, error.message, Some(&error.code)).await?,
    }
    Ok(machine::turn_response(checkpoint, 1))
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
) -> Result<(), HostError> {
    machine::set_failed(checkpoint, &error);
    store::save(host, checkpoint).await?;
    on_failure(host, checkpoint, &error, error_code).await
}

fn system_prompt(checkpoint: &LoopCheckpoint) -> Option<String> {
    checkpoint
        .messages
        .first()
        .filter(|message| message.role == "system" && !message.content.trim().is_empty())
        .map(|message| message.content.clone())
}
