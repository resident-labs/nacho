use nacho_contracts::agent::{LoopCheckpoint, PreModelMessage, PreModelPayload};
use nacho_contracts::llm::{ChatMessage, ToolDef};
use nacho_contracts::topics;
use serde_json::{Value, json};

use crate::host::{Host, HostError, encode};
use crate::store;
use crate::system_prompt;

const CONTEXT_EVENT_KIND: &str = "context_message";
const MOCK_PROVIDER: &str = "mock";

pub(crate) async fn apply_hook<H: Host>(
    host: &H,
    checkpoint: &mut LoopCheckpoint,
    tools: &[ToolDef],
) -> Result<(), HostError> {
    let appended = run_hook(host, checkpoint, tools).await;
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

async fn run_hook<H: Host>(
    host: &H,
    checkpoint: &LoopCheckpoint,
    tools: &[ToolDef],
) -> Vec<PreModelMessage> {
    let head_system_prompt = checkpoint
        .messages
        .first()
        .filter(|message| message.role == "system")
        .map(|message| message.content.clone());
    let current_system_prompt =
        if checkpoint.model_config.provider != MOCK_PROVIDER || head_system_prompt.is_some() {
            Some(system_prompt::build(host, &checkpoint.session_id, tools).await)
        } else {
            None
        };
    let payload = PreModelPayload {
        session_id: checkpoint.session_id.clone(),
        turn_id: checkpoint.turn_id,
        step: checkpoint.step,
        head_system_prompt,
        current_system_prompt,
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
