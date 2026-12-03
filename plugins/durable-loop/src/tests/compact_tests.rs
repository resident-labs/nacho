use nacho_contracts::agent::{CompactReq, CompactRes};
use nacho_contracts::llm::{ChatMessage, ReasoningEffort};

use super::*;
use crate::compact;

pub(super) fn queue_completions(host: &FakeHost, contents: &[&str]) {
    let mut queue = host
        .completions
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    for content in contents {
        queue.push_back(response(content, Vec::new()));
    }
}

fn big(role: &str, label: &str) -> ChatMessage {
    json_message(role, &format!("{label}{}", "x".repeat(20_000)))
}

pub(super) fn seeded(host: &FakeHost, messages: Vec<ChatMessage>, phase: LoopPhase) {
    let mut state = checkpoint(4);
    state.messages = messages;
    state.phase = phase;
    *host
        .checkpoint
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Some(state);
}

#[allow(clippy::unwrap_used)]
pub(super) fn stored_checkpoint(host: &FakeHost) -> LoopCheckpoint {
    host.checkpoint
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone()
        .unwrap()
}

pub(super) fn compact_request() -> CompactReq {
    CompactReq {
        session_id: "session".to_owned(),
    }
}

pub(super) fn long_conversation() -> Vec<ChatMessage> {
    let mut messages = vec![json_message("system", "old head")];
    for index in 0..10 {
        let role = if index % 2 == 0 { "user" } else { "assistant" };
        messages.push(big(role, &format!("m{index}-")));
    }
    messages
}

#[test]
fn compaction_replaces_older_turns_with_a_summary_and_keeps_the_tail() {
    let mut host = FakeHost::default();
    host.prompt_sections.push(SystemPromptSection {
        id: "test".to_owned(),
        priority: 0,
        content: "fresh section".to_owned(),
    });
    queue_completions(&host, &["the summary"]);
    seeded(&host, long_conversation(), LoopPhase::Idle);
    let result = block_on(compact::compact(&host, compact_request())).unwrap();
    assert_eq!(
        result,
        CompactRes {
            session_id: "session".to_owned(),
            compacted: true,
            messages_before: 11,
            messages_after: 5,
        }
    );
    let stored = stored_checkpoint(&host);
    assert_eq!(stored.messages.len(), 5);
    assert_eq!(stored.messages[0].role, "system");
    assert!(stored.messages[0].content.contains("fresh section"));
    assert!(!stored.messages[0].content.contains("old head"));
    assert_eq!(stored.messages[1].role, "user");
    assert!(stored.messages[1].content.contains("the summary"));
    assert!(stored.messages[2].content.starts_with("m7-"));
    assert!(stored.messages[4].content.starts_with("m9-"));
    assert!(event_kinds(&host).contains(&"compacted".to_owned()));
    let topics = emitted_topics(&host);
    assert!(topics.contains(&topics::AGENT_POST_COMPACT.to_owned()));
}

#[test]
fn the_summary_request_carries_only_the_older_turns() {
    let host = FakeHost::default();
    queue_completions(&host, &["s"]);
    seeded(&host, long_conversation(), LoopPhase::Idle);
    block_on(compact::compact(&host, compact_request())).unwrap();
    let requests = host.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let transcript = &requests[0].messages[1].content;
    assert!(transcript.contains("m0-"));
    assert!(transcript.contains("m6-"));
    assert!(!transcript.contains("m7-"));
}

#[test]
fn a_tool_call_is_never_separated_from_its_result() {
    let host = FakeHost::default();
    queue_completions(&host, &["s"]);
    let mut messages = vec![big("user", "a-"), big("assistant", "b-"), big("user", "c-")];
    let mut caller = big("assistant", "call-");
    caller.tool_calls = vec![tool_call("c1", "{}")];
    messages.push(caller);
    let mut result = json_message("tool", &"r".repeat(40_000));
    result.tool_call_id = Some("c1".to_owned());
    messages.push(result);
    messages.push(json_message("user", "q"));
    seeded(&host, messages, LoopPhase::Idle);
    let result = block_on(compact::compact(&host, compact_request())).unwrap();
    assert!(result.compacted);
    let stored = stored_checkpoint(&host);
    assert_eq!(stored.messages.len(), 4);
    assert_eq!(stored.messages[1].tool_calls.len(), 1);
    assert_eq!(stored.messages[2].role, "tool");
    assert_eq!(stored.messages[3].content, "q");
}

#[test]
fn a_short_conversation_is_left_alone() {
    let host = FakeHost::default();
    seeded(
        &host,
        vec![json_message("user", "hi"), json_message("assistant", "yo")],
        LoopPhase::Idle,
    );
    let result = block_on(compact::compact(&host, compact_request())).unwrap();
    assert!(!result.compacted);
    assert_eq!(result.messages_before, result.messages_after);
    assert!(host.requests.lock().unwrap().is_empty());
    assert!(!emitted_topics(&host).contains(&topics::AGENT_POST_COMPACT.to_owned()));
}

#[test]
fn a_running_session_is_refused() {
    let host = FakeHost::default();
    seeded(&host, long_conversation(), LoopPhase::Idle);
    block_on(store::start_turn(&host, "session"));
    let error = block_on(compact::compact(&host, compact_request())).unwrap_err();
    assert_eq!(error.code, "session_busy");
    assert_eq!(stored_checkpoint(&host).messages.len(), 11);
}

#[test]
fn a_checkpoint_in_flight_is_refused() {
    let host = FakeHost::default();
    seeded(&host, long_conversation(), LoopPhase::PendingModel);
    let error = block_on(compact::compact(&host, compact_request())).unwrap_err();
    assert_eq!(error.code, "session_busy");
    assert!(host.requests.lock().unwrap().is_empty());
    assert_eq!(stored_checkpoint(&host).messages.len(), 11);
}

#[test]
fn a_session_without_a_checkpoint_is_an_error() {
    let host = FakeHost::default();
    let error = block_on(compact::compact(&host, compact_request())).unwrap_err();
    assert_eq!(error.code, "no_checkpoint");
}

#[test]
fn a_failed_summary_leaves_the_checkpoint_as_it_was() {
    let host = FakeHost::default();
    host.complete_errors
        .lock()
        .unwrap()
        .push_back(HostError::new("provider", "boom"));
    seeded(&host, long_conversation(), LoopPhase::Idle);
    let error = block_on(compact::compact(&host, compact_request())).unwrap_err();
    assert_eq!(error.code, "provider");
    assert_eq!(stored_checkpoint(&host).messages.len(), 11);
    assert!(!emitted_topics(&host).contains(&topics::AGENT_POST_COMPACT.to_owned()));
}

#[test]
fn a_context_overflow_retries_with_half_the_older_turns() {
    let host = FakeHost::default();
    host.complete_errors
        .lock()
        .unwrap()
        .push_back(HostError::new("provider", "context length exceeded"));
    queue_completions(&host, &["short summary"]);
    seeded(&host, long_conversation(), LoopPhase::Idle);
    let result = block_on(compact::compact(&host, compact_request())).unwrap();
    assert!(result.compacted);
    let requests = host.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests[1].messages[1].content.len() < requests[0].messages[1].content.len());
    assert!(!requests[1].messages[1].content.contains("m0-"));
}

#[test]
fn the_service_method_returns_the_result() {
    let host = FakeHost::default();
    queue_completions(&host, &["s"]);
    seeded(&host, long_conversation(), LoopPhase::Idle);
    let value = block_on(api::dispatch(
        &host,
        services::LOOP,
        "compact",
        json!({ "session_id": "session" }),
    ))
    .unwrap();
    assert_eq!(value["compacted"], json!(true));
    assert_eq!(value["messages_before"], json!(11));
}

#[test]
fn an_empty_summary_leaves_the_checkpoint_as_it_was() {
    let host = FakeHost::default();
    queue_completions(&host, &["  "]);
    seeded(&host, long_conversation(), LoopPhase::Idle);
    let error = block_on(compact::compact(&host, compact_request())).unwrap_err();
    assert_eq!(error.code, "empty_summary");
    assert_eq!(stored_checkpoint(&host).messages.len(), 11);
    assert!(!emitted_topics(&host).contains(&topics::AGENT_POST_COMPACT.to_owned()));
}

#[test]
fn a_tail_that_starts_with_a_user_message_follows_the_summary_unchanged() {
    let host = FakeHost::default();
    queue_completions(&host, &["s"]);
    let mut messages = vec![json_message("system", "head")];
    for index in 0..9 {
        let role = if index % 2 == 0 { "user" } else { "assistant" };
        messages.push(big(role, &format!("m{index}-")));
    }
    seeded(&host, messages, LoopPhase::Idle);
    block_on(compact::compact(&host, compact_request())).unwrap();
    let stored = stored_checkpoint(&host);
    assert_eq!(stored.messages[1].role, "user");
    assert!(stored.messages[1].content.contains("compacted"));
    assert_eq!(stored.messages[2].role, "user");
    assert!(stored.messages[2].content.starts_with("m6-"));
}

#[test]
fn each_providers_overflow_wording_triggers_the_retry() {
    let phrases = [
        "This model's maximum context length is 128000 tokens",
        "prompt is too long: 250000 tokens > 200000 maximum",
        "The input exceeds the maximum number of tokens allowed",
        "request exceeds the token limit",
        "too many tokens in the prompt",
    ];
    for phrase in phrases {
        let host = FakeHost::default();
        host.complete_errors
            .lock()
            .unwrap()
            .push_back(HostError::new("provider", phrase));
        queue_completions(&host, &["short summary"]);
        seeded(&host, long_conversation(), LoopPhase::Idle);
        let result = block_on(compact::compact(&host, compact_request())).unwrap();
        assert!(result.compacted, "{phrase}");
        assert_eq!(host.requests.lock().unwrap().len(), 2, "{phrase}");
    }
}

#[test]
fn an_unrelated_error_is_not_retried() {
    let host = FakeHost::default();
    host.complete_errors
        .lock()
        .unwrap()
        .push_back(HostError::new("provider", "invalid api key"));
    seeded(&host, long_conversation(), LoopPhase::Idle);
    let error = block_on(compact::compact(&host, compact_request())).unwrap_err();
    assert_eq!(error.message, "invalid api key");
    assert_eq!(host.requests.lock().unwrap().len(), 1);
}

#[test]
fn the_summary_request_turns_reasoning_off() {
    let host = FakeHost::default();
    queue_completions(&host, &["s"]);
    seeded(&host, long_conversation(), LoopPhase::Idle);
    host.checkpoint
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .model_config
        .reasoning_effort = Some(ReasoningEffort::High);
    block_on(compact::compact(&host, compact_request())).unwrap();
    let requests = host.requests.lock().unwrap();
    assert_eq!(requests[0].config.reasoning_effort, None);
}

#[test]
fn a_zero_window_does_not_shrink_the_tail_to_nothing() {
    let host = FakeHost::default();
    queue_completions(&host, &["s"]);
    seeded(&host, long_conversation(), LoopPhase::Idle);
    host.checkpoint
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .context_window = Some(0);
    let result = block_on(compact::compact(&host, compact_request())).unwrap();
    assert_eq!(result.messages_after, 5);
}
