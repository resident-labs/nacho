use nacho_contracts::agent::{
    CompactReq, CompactRes, LoopCheckpoint, LoopPhase, PostCompactPayload,
};
use nacho_contracts::llm::{ChatMessage, CompleteReq, CompleteRes, ModelConfig};
use nacho_contracts::{services, topics};
use serde_json::json;

use crate::hooks;
use crate::host::{Host, HostError, call_json, encode};
use crate::store;

const TAIL_TOKENS: u32 = 16_000;
const IMAGE_TOKENS: u32 = 8_192;
const SUMMARY_MAX_TOKENS: u32 = 4_096;
const OVERFLOW_PHRASES: [&str; 5] = [
    "context",
    "too long",
    "maximum number of tokens",
    "token limit",
    "too many tokens",
];

const SUMMARY_PROMPT: &str = "Summarize the earlier conversation into a concise, factual \
     handoff covering: (1) user goal and constraints, (2) completed work and files changed, \
     (3) key findings and decisions, (4) unresolved errors or open items, and (5) exact next steps.";

pub(crate) async fn compact<H: Host>(
    host: &H,
    request: CompactReq,
) -> Result<CompactRes, HostError> {
    let session_id = request.session_id;
    let status = store::status(host, &session_id).await?;
    if status.running {
        return Err(busy(&session_id));
    }
    let mut checkpoint = store::load(host, &session_id).await?.ok_or_else(|| {
        HostError::new(
            "no_checkpoint",
            format!("no checkpoint for session {session_id}"),
        )
    })?;
    if matches!(
        checkpoint.phase,
        LoopPhase::PendingModel | LoopPhase::PendingExec { .. }
    ) {
        return Err(busy(&session_id));
    }
    compact_checkpoint(host, &mut checkpoint).await
}

pub(crate) async fn compact_if_needed<H: Host>(
    host: &H,
    checkpoint: &mut LoopCheckpoint,
    failed: &mut bool,
) {
    if *failed {
        return;
    }
    let Some(window) = checkpoint.context_window.filter(|&window| window > 0) else {
        return;
    };
    if u64::from(estimate(checkpoint)) < u64::from(window) * 75 / 100 {
        return;
    }
    let mut candidate = checkpoint.clone();
    match compact_checkpoint(host, &mut candidate).await {
        Ok(_) => *checkpoint = candidate,
        Err(_) => *failed = true,
    }
}

pub(crate) fn estimate(checkpoint: &LoopCheckpoint) -> u32 {
    let (known, seen) = checkpoint.prompt_usage.map_or((0, 0), |usage| {
        (
            usage.prompt_tokens,
            usize::try_from(usage.message_count).unwrap_or(usize::MAX),
        )
    });
    checkpoint
        .messages
        .iter()
        .skip(seen)
        .fold(known, |total, message| {
            total.saturating_add(estimate_tokens(message))
        })
}

async fn compact_checkpoint<H: Host>(
    host: &H,
    checkpoint: &mut LoopCheckpoint,
) -> Result<CompactRes, HostError> {
    let session_id = checkpoint.session_id.clone();
    let messages_before = count(&checkpoint.messages);
    let tail_budget = checkpoint
        .context_window
        .filter(|&window| window > 0)
        .map_or(TAIL_TOKENS, |window| TAIL_TOKENS.min(window / 4));
    let Some(split) = split_messages(&checkpoint.messages, tail_budget) else {
        return Ok(CompactRes {
            session_id,
            compacted: false,
            messages_before,
            messages_after: messages_before,
        });
    };
    let expiring = &checkpoint.drop_on_compaction_indices;
    let keep = |index: usize| expiring.binary_search(&index).is_err();
    let older: Vec<_> = (split.head_end..split.tail_start)
        .filter(|&index| keep(index))
        .map(|index| &checkpoint.messages[index])
        .collect();
    let summary = summarize(host, &checkpoint.model_config, &older).await?;
    let head = if split.head_end > 0 {
        Some(hooks::build_system_prompt(host, &session_id).await?)
    } else {
        None
    };
    let tail = checkpoint
        .messages
        .split_off(split.tail_start)
        .into_iter()
        .enumerate()
        .filter_map(|(offset, message)| keep(split.tail_start + offset).then_some(message))
        .collect();
    checkpoint.messages = assemble(head, summary.as_deref(), tail);
    checkpoint.drop_on_compaction_indices.clear();
    checkpoint.prompt_usage = None;
    store::save(host, checkpoint).await?;
    let messages_after = count(&checkpoint.messages);
    announce(host, checkpoint, messages_before, messages_after, summary).await;
    Ok(CompactRes {
        session_id,
        compacted: true,
        messages_before,
        messages_after,
    })
}

pub(crate) fn busy(session_id: &str) -> HostError {
    HostError::new(
        "session_busy",
        format!("session {session_id} has a turn in progress"),
    )
}

pub(crate) fn count(messages: &[ChatMessage]) -> u32 {
    u32::try_from(messages.len()).unwrap_or(u32::MAX)
}

struct Split {
    head_end: usize,
    tail_start: usize,
}

fn split_messages(messages: &[ChatMessage], tail_budget: u32) -> Option<Split> {
    let head_end = messages.iter().take_while(|m| m.role == "system").count();
    let mut tail_start = messages.len();
    let mut tail_tokens = 0u32;
    while tail_start > head_end {
        let next = estimate_tokens(&messages[tail_start - 1]);
        if tail_start < messages.len() && tail_tokens.saturating_add(next) > tail_budget {
            break;
        }
        tail_start -= 1;
        tail_tokens = tail_tokens.saturating_add(next);
    }
    while tail_start > head_end && messages[tail_start].role == "tool" {
        tail_start -= 1;
    }
    if tail_start - head_end < 2 {
        return None;
    }
    Some(Split {
        head_end,
        tail_start,
    })
}

fn estimate_tokens(message: &ChatMessage) -> u32 {
    let mut bytes = message.content.len();
    for call in &message.tool_calls {
        bytes = bytes.saturating_add(call.name.len() + call.arguments.len());
    }
    let text = u32::try_from(bytes / 4).unwrap_or(u32::MAX);
    let images = u32::try_from(message.images.len())
        .unwrap_or(u32::MAX)
        .saturating_mul(IMAGE_TOKENS);
    text.saturating_add(images)
}

async fn summarize<H: Host>(
    host: &H,
    model: &ModelConfig,
    older: &[&ChatMessage],
) -> Result<Option<String>, HostError> {
    if older.is_empty() {
        return Ok(None);
    }
    let summary = match request_summary(host, model, older).await {
        Err(error) if is_context_overflow(&error) => {
            let trimmed = drop_oldest_half(older);
            if trimmed.is_empty() || trimmed.len() >= older.len() {
                return Err(error);
            }
            request_summary(host, model, trimmed).await
        }
        other => other,
    }?;
    Ok(Some(summary))
}

async fn request_summary<H: Host>(
    host: &H,
    model: &ModelConfig,
    older: &[&ChatMessage],
) -> Result<String, HostError> {
    let mut config = model.clone();
    config.max_tokens = Some(SUMMARY_MAX_TOKENS);
    config.reasoning_effort = None;
    let request = CompleteReq {
        config,
        messages: vec![
            text_message("system", SUMMARY_PROMPT.to_owned()),
            text_message("user", transcript(older)),
        ],
        tools: Vec::new(),
        stream_session_id: None,
        headers: Default::default(),
    };
    let response: CompleteRes = call_json(host, services::LLM, "complete", &request).await?;
    let summary = response.content.trim();
    if summary.is_empty() {
        return Err(HostError::new(
            "empty_summary",
            "the model returned an empty summary",
        ));
    }
    Ok(summary.to_owned())
}

fn transcript(messages: &[&ChatMessage]) -> String {
    let mut lines = Vec::with_capacity(messages.len());
    for message in messages {
        if message.tool_calls.is_empty() {
            lines.push(format!("[{}] {}", message.role, message.content));
        } else {
            let calls: Vec<String> = message
                .tool_calls
                .iter()
                .map(|call| format!("{}({})", call.name, call.arguments))
                .collect();
            lines.push(format!(
                "[{}] {} [tools: {}]",
                message.role,
                message.content,
                calls.join(", ")
            ));
        }
    }
    lines.join("\n")
}

fn is_context_overflow(error: &HostError) -> bool {
    let message = error.message.to_ascii_lowercase();
    OVERFLOW_PHRASES
        .iter()
        .any(|phrase| message.contains(phrase))
}

fn drop_oldest_half<'a, 'm>(older: &'a [&'m ChatMessage]) -> &'a [&'m ChatMessage] {
    let mut cut = older.len() / 2;
    while cut < older.len() && older[cut].role == "tool" {
        cut += 1;
    }
    &older[cut..]
}

fn assemble(
    head: Option<String>,
    summary: Option<&str>,
    tail: Vec<ChatMessage>,
) -> Vec<ChatMessage> {
    let mut messages = Vec::with_capacity(2 + tail.len());
    if let Some(content) = head {
        messages.push(text_message("system", content));
    }
    if let Some(summary) = summary {
        messages.push(text_message(
            "user",
            format!("[Conversation compacted: summary of earlier turns]\n\n{summary}"),
        ));
    }
    messages.extend(tail);
    messages
}

fn text_message(role: &str, content: String) -> ChatMessage {
    ChatMessage {
        role: role.to_owned(),
        content,
        images: Vec::new(),
        tool_calls: Vec::new(),
        tool_call_id: None,
    }
}

async fn announce<H: Host>(
    host: &H,
    checkpoint: &LoopCheckpoint,
    messages_before: u32,
    messages_after: u32,
    summary: Option<String>,
) {
    let event = json!({
        "turn_id": checkpoint.turn_id,
        "messages_before": messages_before,
        "messages_after": messages_after,
    });
    let _ = store::append(host, &checkpoint.session_id, "compacted", event).await;
    let payload = PostCompactPayload {
        session_id: checkpoint.session_id.clone(),
        turn_id: checkpoint.turn_id,
        messages_before,
        messages_after,
        summary: summary.unwrap_or_default(),
    };
    if let Ok(value) = encode(&payload) {
        let _ = host.emit(topics::AGENT_POST_COMPACT, value).await;
    }
    let ui = json!({
        "session_id": &checkpoint.session_id,
        "turn_id": checkpoint.turn_id,
        "step": checkpoint.step,
        "phase": &checkpoint.phase,
    });
    let _ = host.emit(topics::UI_UPDATED, ui).await;
}
