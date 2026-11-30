use nacho_contracts::agent::{LoopCheckpoint, PreModelMessage, PreModelPayload};
use nacho_contracts::llm::ChatMessage;
use nacho_contracts::topics;
use serde_json::{Value, json};

use crate::host::{Host, HostError, encode};
use crate::store;

const CONTEXT_EVENT_KIND: &str = "context_message";

pub(crate) async fn apply_hook<H: Host>(
    host: &H,
    checkpoint: &mut LoopCheckpoint,
) -> Result<(), HostError> {
    let appended = run_hook(host, checkpoint).await;
    if appended.is_empty() {
        return Ok(());
    }
    let mut events = Vec::with_capacity(appended.len());
    for item in appended {
        events.push(context_event_payload(&item));
        checkpoint.messages.push(ChatMessage {
            role: "user".to_owned(),
            content: item.content,
            images: item.images,
            tool_calls: Vec::new(),
            tool_call_id: None,
        });
    }
    store::save(host, checkpoint).await?;
    for payload in events {
        store::append(host, &checkpoint.session_id, CONTEXT_EVENT_KIND, payload).await?;
    }
    Ok(())
}

async fn run_hook<H: Host>(host: &H, checkpoint: &LoopCheckpoint) -> Vec<PreModelMessage> {
    let payload = PreModelPayload {
        session_id: checkpoint.session_id.clone(),
        turn_id: checkpoint.turn_id,
        step: checkpoint.step,
        append: Vec::new(),
    };
    let Ok(encoded) = encode(&payload) else {
        return Vec::new();
    };
    let Ok(Some(value)) = host.emit_intercept(topics::AGENT_PRE_MODEL, encoded).await else {
        return Vec::new();
    };
    serde_json::from_value::<PreModelPayload>(value)
        .map(|res| res.append)
        .unwrap_or_default()
}

fn context_event_payload(item: &PreModelMessage) -> Value {
    if item.images.is_empty() {
        json!({"role": "user", "content": &item.content})
    } else {
        json!({"role": "user", "content": &item.content, "images": &item.images})
    }
}
