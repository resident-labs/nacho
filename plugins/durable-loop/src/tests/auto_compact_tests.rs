use nacho_contracts::agent::PromptUsage;
use nacho_contracts::llm::{ChatMessage, TokenUsage};

use super::*;
use crate::compact;

const WINDOW: u32 = 60_000;

fn big(role: &str, label: &str) -> ChatMessage {
    json_message(role, &format!("{label}{}", "x".repeat(20_000)))
}

fn conversation() -> Vec<ChatMessage> {
    let mut messages = vec![json_message("system", "old head")];
    for index in 0..10 {
        let role = if index % 2 == 0 { "user" } else { "assistant" };
        messages.push(big(role, &format!("m{index}-")));
    }
    messages
}

fn seeded(host: &FakeHost, usage: Option<PromptUsage>) {
    let mut state = checkpoint(4);
    state.messages = conversation();
    state.prompt_usage = usage;
    *host
        .checkpoint
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Some(state);
}

fn queue(host: &FakeHost, completions: Vec<CompleteRes>) {
    host.completions
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .extend(completions);
}

fn windowed(window: Option<u32>) -> RunTurnReq {
    let mut req = request(4, None);
    req.context_window = window;
    req
}

#[allow(clippy::unwrap_used)]
fn stored(host: &FakeHost) -> LoopCheckpoint {
    host.checkpoint
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone()
        .unwrap()
}

fn request_count(host: &FakeHost) -> usize {
    host.requests
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .len()
}

fn sent_messages(host: &FakeHost, index: usize) -> Vec<ChatMessage> {
    host.requests
        .lock()
        .unwrap_or_else(|error| error.into_inner())[index]
        .messages
        .clone()
}

#[test]
fn a_conversation_below_the_threshold_is_not_compacted() {
    let host = FakeHost::default();
    seeded(&host, None);
    queue(&host, vec![response("final", Vec::new())]);
    block_on(driver::run_turn(&host, windowed(Some(100_000)))).unwrap();
    assert_eq!(request_count(&host), 1);
    assert_eq!(sent_messages(&host, 0).len(), 12);
    assert!(!emitted_topics(&host).contains(&topics::AGENT_POST_COMPACT.to_owned()));
}

#[test]
fn a_conversation_at_the_threshold_is_compacted_once_before_the_step() {
    let host = FakeHost::default();
    seeded(&host, None);
    queue(
        &host,
        vec![
            response("the summary", Vec::new()),
            response("final", Vec::new()),
        ],
    );
    block_on(driver::run_turn(&host, windowed(Some(WINDOW)))).unwrap();
    assert_eq!(request_count(&host), 2);
    let sent = sent_messages(&host, 1);
    assert!(sent.len() < 12);
    assert!(sent.iter().any(|m| m.content.contains("the summary")));
    assert!(sent.iter().all(|m| !m.content.starts_with("m0-")));
    assert_eq!(sent.last().map(|m| m.content.as_str()), Some("hello"));
    let compactions = emitted_topics(&host)
        .iter()
        .filter(|topic| *topic == topics::AGENT_POST_COMPACT)
        .count();
    assert_eq!(compactions, 1);
    assert_eq!(stored(&host).messages.last().unwrap().content, "final");
}

#[test]
fn an_unknown_window_never_compacts() {
    let host = FakeHost::default();
    seeded(
        &host,
        Some(PromptUsage {
            prompt_tokens: u32::MAX,
            message_count: 0,
        }),
    );
    queue(&host, vec![response("final", Vec::new())]);
    block_on(driver::run_turn(&host, windowed(None))).unwrap();
    assert_eq!(request_count(&host), 1);
    assert_eq!(sent_messages(&host, 0).len(), 12);
}

#[test]
fn a_failing_summary_lets_the_step_run_on_the_untouched_messages() {
    let host = FakeHost::default();
    seeded(&host, None);
    let mut previous = stored(&host);
    previous.drop_on_compaction_indices = vec![9];
    block_on(store::save(&host, &previous)).unwrap();
    host.complete_errors
        .lock()
        .unwrap()
        .push_back(HostError::new("provider", "boom"));
    queue(&host, vec![response("final", Vec::new())]);
    let turn = block_on(driver::run_turn(&host, windowed(Some(WINDOW)))).unwrap();
    assert_eq!(
        turn.phase,
        LoopPhase::Completed {
            answer: "final".to_owned()
        }
    );
    assert_eq!(request_count(&host), 2);
    let sent = sent_messages(&host, 1);
    assert_eq!(sent.len(), 12);
    assert!(sent[9].content.starts_with("m8-"));
    let after = stored(&host);
    assert_eq!(after.messages.len(), 13);
    assert_eq!(after.drop_on_compaction_indices, [9]);
}

#[test]
fn prompt_usage_is_recorded_from_the_response() {
    let host = FakeHost::default();
    let mut reply = response("final", Vec::new());
    reply.usage = Some(TokenUsage {
        prompt_tokens: 123,
        completion_tokens: 4,
        cache_read: 0,
        cache_write: 0,
    });
    queue(&host, vec![reply]);
    block_on(driver::run_turn(&host, windowed(None))).unwrap();
    let sent = u32::try_from(sent_messages(&host, 0).len()).unwrap();
    assert_eq!(
        stored(&host).prompt_usage,
        Some(PromptUsage {
            prompt_tokens: 123,
            message_count: sent,
        })
    );
}

#[test]
fn compaction_clears_the_recorded_usage() {
    let host = FakeHost::default();
    seeded(
        &host,
        Some(PromptUsage {
            prompt_tokens: 50_000,
            message_count: 11,
        }),
    );
    queue(
        &host,
        vec![
            response("the summary", Vec::new()),
            response("final", Vec::new()),
        ],
    );
    block_on(driver::run_turn(&host, windowed(Some(WINDOW)))).unwrap();
    assert_eq!(request_count(&host), 2);
    assert_eq!(stored(&host).prompt_usage, None);
}

#[test]
fn the_estimate_adds_messages_after_the_recorded_count() {
    let mut state = checkpoint(4);
    state.messages = (0..3)
        .map(|_| json_message("user", &"x".repeat(4_000)))
        .collect();
    assert_eq!(compact::estimate(&state), 3_000);
    state.prompt_usage = Some(PromptUsage {
        prompt_tokens: 100,
        message_count: 2,
    });
    assert_eq!(compact::estimate(&state), 1_100);
    state.prompt_usage = Some(PromptUsage {
        prompt_tokens: 100,
        message_count: 9,
    });
    assert_eq!(compact::estimate(&state), 100);
}

#[test]
fn a_new_turn_keeps_the_last_reported_prompt_size() {
    let mut previous = checkpoint(4);
    previous.prompt_usage = Some(PromptUsage {
        prompt_tokens: 900,
        message_count: 3,
    });
    let started = machine::new_turn(Some(previous), &request(4, None));
    assert_eq!(
        started.prompt_usage,
        Some(PromptUsage {
            prompt_tokens: 900,
            message_count: 3,
        })
    );
}

#[test]
fn a_failed_attempt_is_not_repeated_in_the_same_turn() {
    let host = FakeHost {
        tools: true,
        ..FakeHost::default()
    };
    seeded(&host, None);
    host.complete_errors
        .lock()
        .unwrap()
        .push_back(HostError::new("provider", "boom"));
    queue(
        &host,
        vec![
            response("", vec![tool_call("call-1", r#"{"code": "x"}"#)]),
            response("final", Vec::new()),
        ],
    );
    host.execs
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push_back(exec_result());
    let turn = block_on(driver::run_turn(&host, windowed(Some(WINDOW)))).unwrap();
    assert!(matches!(turn.phase, LoopPhase::Completed { .. }));
    assert_eq!(request_count(&host), 3);
}

#[test]
fn a_small_window_caps_the_recent_tail() {
    let host = FakeHost::default();
    seeded(&host, None);
    queue(
        &host,
        vec![
            response("the summary", Vec::new()),
            response("final", Vec::new()),
        ],
    );
    block_on(driver::run_turn(&host, windowed(Some(20_000)))).unwrap();
    let sent = sent_messages(&host, 1);
    assert_eq!(sent.len(), 3);
    assert_eq!(sent[0].role, "system");
    assert!(sent[1].content.contains("the summary"));
    assert_eq!(sent[2].content, "hello");
}

#[test]
fn a_zero_window_never_compacts() {
    let host = FakeHost::default();
    seeded(
        &host,
        Some(PromptUsage {
            prompt_tokens: u32::MAX,
            message_count: 0,
        }),
    );
    queue(&host, vec![response("final", Vec::new())]);
    block_on(driver::run_turn(&host, windowed(Some(0)))).unwrap();
    assert_eq!(request_count(&host), 1);
    assert_eq!(sent_messages(&host, 0).len(), 12);
}

#[test]
fn a_small_window_is_not_rounded_down_to_nothing() {
    let host = FakeHost::default();
    let mut state = checkpoint(4);
    state.messages = vec![
        json_message("system", "head"),
        json_message("user", &"a".repeat(40)),
        json_message("assistant", &"b".repeat(40)),
        json_message("user", &"c".repeat(40)),
        json_message("assistant", &"d".repeat(40)),
    ];
    *host
        .checkpoint
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Some(state);
    queue(&host, vec![response("final", Vec::new())]);
    block_on(driver::run_turn(&host, windowed(Some(99)))).unwrap();
    assert_eq!(request_count(&host), 1);
}
