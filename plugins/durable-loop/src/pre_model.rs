use nacho_contracts::agent::{LoopCheckpoint, PreModelPayload};
use nacho_contracts::llm::ChatMessage;
use nacho_contracts::topics;
use serde_json::{Value, json};

use crate::host::{Host, HostError, encode};
use crate::store;

pub(crate) async fn apply_hook<H: Host>(
    host: &H,
    checkpoint: &mut LoopCheckpoint,
) -> Result<(), HostError> {
    let appended = run_hook(host, checkpoint).await;
    if appended.is_empty() {
        return Ok(());
    }
    let mut events = Vec::with_capacity(appended.len());
    for message in appended {
        events.push(message_event_payload(&message));
        checkpoint.messages.push(message);
    }
    store::save(host, checkpoint).await?;
    for payload in events {
        store::append(host, &checkpoint.session_id, "user_message", payload).await?;
    }
    Ok(())
}

async fn run_hook<H: Host>(host: &H, checkpoint: &LoopCheckpoint) -> Vec<ChatMessage> {
    let payload = PreModelPayload {
        session_id: checkpoint.session_id.clone(),
        turn_id: checkpoint.turn_id,
        step: checkpoint.step,
        append_messages: Vec::new(),
    };
    let Ok(encoded) = encode(&payload) else {
        return Vec::new();
    };
    let Ok(Some(value)) = host.emit_intercept(topics::AGENT_PRE_MODEL, encoded).await else {
        return Vec::new();
    };
    serde_json::from_value::<PreModelPayload>(value)
        .map(|res| res.append_messages)
        .unwrap_or_default()
}

fn message_event_payload(message: &ChatMessage) -> Value {
    if message.images.is_empty() {
        json!({"role": &message.role, "content": &message.content})
    } else {
        json!({"role": &message.role, "content": &message.content, "images": &message.images})
    }
}
