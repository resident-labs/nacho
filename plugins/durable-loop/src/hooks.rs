use nacho_contracts::agent::{
    LoopCheckpoint, PreModelMessage, PreModelPayload, PreTurnPayload, RunTurnReq,
    SystemPromptPayload,
};
use nacho_contracts::llm::{ChatMessage, ModelConfig};
use nacho_contracts::topics;
use serde_json::json;

use crate::attachments;
use crate::host::{Host, HostError, decode, encode};
use crate::store;

pub(crate) async fn build_system_prompt<H: Host>(
    host: &H,
    session_id: &str,
) -> Result<String, HostError> {
    let initial = SystemPromptPayload::initial(session_id);
    let resolved = emit_system_prompt(host, initial).await?;
    Ok(resolved.render())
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

pub(crate) enum TurnAdmission {
    Admit {
        model_config: ModelConfig,
        external_service: Option<String>,
    },
    Deny(String),
}

pub(crate) async fn emit_pre_turn<H: Host>(
    host: &H,
    request: &RunTurnReq,
    turn_id: u64,
) -> Result<TurnAdmission, HostError> {
    let initial = PreTurnPayload {
        session_id: request.session_id.clone(),
        turn_id,
        model_config: request.model_config.clone(),
        external_loop_service: None,
        abort_reason: None,
    };
    let value = host.emit(topics::AGENT_PRE_TURN, encode(&initial)?).await?;
    let resolved: PreTurnPayload = decode(value)?;
    if let Some(reason) = non_empty(resolved.abort_reason) {
        return Ok(TurnAdmission::Deny(reason));
    }
    Ok(TurnAdmission::Admit {
        model_config: resolved.model_config,
        external_service: non_empty(resolved.external_loop_service),
    })
}

fn non_empty(value: Option<String>) -> Option<String> {
    value
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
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
        if !msg.visible && msg.expire_on_compact {
            checkpoint
                .drop_on_compaction_indices
                .push(checkpoint.messages.len());
        }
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
