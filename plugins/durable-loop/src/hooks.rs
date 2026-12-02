use nacho_contracts::agent::{
    LoopCheckpoint, PreModelMessage, PreModelPayload, PreTurnPayload, SystemPromptPayload,
};
use nacho_contracts::llm::ChatMessage;
use nacho_contracts::topics;
use serde_json::json;

use crate::attachments;
use crate::host::{Host, HostError, encode};
use crate::store;

const BASE_SYSTEM_PROMPT: &str = "You are Nacho, an autonomous coding agent. Inspect the project \
before changing it, prefer edit_file for surgical changes, and use available tools to verify your \
work.";

pub(crate) async fn build_system_prompt<H: Host>(
    host: &H,
    session_id: &str,
) -> Result<String, HostError> {
    let initial = SystemPromptPayload {
        session_id: session_id.to_owned(),
        base: BASE_SYSTEM_PROMPT.to_owned(),
        sections: Vec::new(),
    };
    let resolved = emit_system_prompt(host, initial).await?;
    Ok(compose_system_prompt(resolved))
}

pub(crate) async fn inject_system_prompt<H: Host>(
    host: &H,
    checkpoint: &mut LoopCheckpoint,
) -> Result<(), HostError> {
    let content = build_system_prompt(host, &checkpoint.session_id).await?;
    checkpoint.messages.insert(
        0,
        ChatMessage {
            role: "system".to_owned(),
            content,
            images: Vec::new(),
            tool_calls: Vec::new(),
            tool_call_id: None,
        },
    );
    Ok(())
}

async fn emit_system_prompt<H: Host>(
    host: &H,
    initial: SystemPromptPayload,
) -> Result<SystemPromptPayload, HostError> {
    let payload = encode(&initial)?;
    match host.emit(topics::AGENT_SYSTEM_PROMPT, payload).await {
        Ok(value) => serde_json::from_value(value)
            .map_err(|error| HostError::new("deserialize", error.to_string())),
        Err(error) => Err(error),
    }
}

fn compose_system_prompt(mut payload: SystemPromptPayload) -> String {
    payload.sections.sort_by_key(|section| section.priority);
    let mut parts = Vec::new();
    let base = payload.base.trim();
    if !base.is_empty() {
        parts.push(base.to_owned());
    }
    for section in payload.sections {
        let text = section.content.trim();
        if !text.is_empty() {
            parts.push(text.to_owned());
        }
    }
    parts.join("\n\n")
}

pub(crate) async fn emit_pre_turn<H: Host>(
    host: &H,
    checkpoint: &LoopCheckpoint,
) -> PreTurnPayload {
    let initial = PreTurnPayload {
        session_id: checkpoint.session_id.clone(),
        turn_id: checkpoint.turn_id,
        model_config: checkpoint.model_config.clone(),
        account_id: None,
        external_loop_service: None,
        abort_reason: None,
    };
    let Ok(payload) = encode(&initial) else {
        return initial;
    };
    match host.emit(topics::AGENT_PRE_TURN, payload).await {
        Ok(value) => serde_json::from_value(value).unwrap_or(initial),
        Err(_) => initial,
    }
}

pub(crate) async fn collect_pre_model<H: Host>(
    host: &H,
    checkpoint: &LoopCheckpoint,
) -> Result<Vec<PreModelMessage>, HostError> {
    let drained = store::drain_steer(host, &checkpoint.session_id).await?;
    let initial = PreModelPayload {
        session_id: checkpoint.session_id.clone(),
        turn_id: checkpoint.turn_id,
        step: checkpoint.step,
        messages: drained,
    };
    let resolved = emit_pre_model(host, initial).await;
    Ok(resolved
        .messages
        .into_iter()
        .filter(|msg| {
            !msg.content.trim().is_empty() || !msg.images.is_empty() || !msg.attachments.is_empty()
        })
        .collect())
}

async fn emit_pre_model<H: Host>(host: &H, initial: PreModelPayload) -> PreModelPayload {
    let Ok(payload) = encode(&initial) else {
        return initial;
    };
    match host.emit(topics::AGENT_PRE_MODEL, payload).await {
        Ok(value) => serde_json::from_value(value).unwrap_or(initial),
        Err(_) => initial,
    }
}

pub(crate) async fn commit_pre_model<H: Host>(
    host: &H,
    checkpoint: &mut LoopCheckpoint,
    messages: Vec<PreModelMessage>,
) -> Result<(), HostError> {
    if messages.is_empty() {
        return Ok(());
    }
    for mut msg in messages {
        if !msg.attachments.is_empty() {
            let taken = std::mem::take(&mut msg.attachments);
            let (suffix, extra_images) = attachments::resolve(
                host,
                &checkpoint.session_id,
                taken,
                checkpoint.supports_vision.unwrap_or(true),
                msg.images.len(),
            )
            .await;
            attachments::append(&mut msg.content, &suffix);
            msg.images.extend(extra_images);
        }
        let kind = if msg.visible {
            "user_message"
        } else {
            "context_message"
        };
        let payload = if msg.images.is_empty() {
            json!({"role": "user", "content": &msg.content})
        } else {
            json!({"role": "user", "content": &msg.content, "images": &msg.images})
        };
        store::append(host, &checkpoint.session_id, kind, payload).await?;
        checkpoint.messages.push(ChatMessage {
            role: "user".to_owned(),
            content: msg.content,
            images: msg.images,
            tool_calls: Vec::new(),
            tool_call_id: None,
        });
    }
    store::save(host, checkpoint).await
}

pub(crate) fn messages_for_model(checkpoint: &LoopCheckpoint) -> Vec<ChatMessage> {
    if checkpoint.supports_vision != Some(false) {
        return checkpoint.messages.clone();
    }
    checkpoint
        .messages
        .iter()
        .map(strip_message_images)
        .collect()
}

fn strip_message_images(message: &ChatMessage) -> ChatMessage {
    if message.images.is_empty() {
        return message.clone();
    }
    let marker = if message.images.len() == 1 {
        "[image omitted]"
    } else {
        "[images omitted]"
    };
    let content = if message.content.trim().is_empty() {
        marker.to_owned()
    } else {
        format!("{}\n{marker}", message.content)
    };
    ChatMessage {
        role: message.role.clone(),
        content,
        images: Vec::new(),
        tool_calls: message.tool_calls.clone(),
        tool_call_id: message.tool_call_id.clone(),
    }
}
