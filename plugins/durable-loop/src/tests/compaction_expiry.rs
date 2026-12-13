use nacho_contracts::agent::{ClearReq, CompactRes, PromptUsage};

use super::compact_tests::{
    compact_request, long_conversation, queue_completions, seeded, stored_checkpoint,
};
use super::*;
use crate::{clear, compact};

fn input(content: &str, visible: bool) -> PreModelMessage {
    PreModelMessage {
        content: content.to_owned(),
        images: Vec::new(),
        attachments: Vec::new(),
        visible,
        expire_on_compact: true,
        continuation: Default::default(),
    }
}

fn run_with_inputs(
    host: &FakeHost,
    prompt: &str,
    inputs: Vec<PreModelMessage>,
) -> Result<(), HostError> {
    host.pre_model_inject
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push_back(inputs);
    queue_completions(host, &["done"]);
    let mut req = request(4, None);
    req.prompt = prompt.to_owned();
    let turn = block_on(driver::run_turn(host, req))?;
    assert!(matches!(turn.phase, LoopPhase::Completed { .. }));
    Ok(())
}

#[test]
fn manual_compaction_expires_only_marked_hidden_inputs_in_summary_retry_and_tail() {
    let host = FakeHost::default();
    let repeated = "same input";
    run_with_inputs(
        &host,
        "early prompt",
        vec![
            input("ordinary visible input", true),
            input("older marked input", false),
        ],
    )
    .unwrap();
    run_with_inputs(&host, &"x".repeat(68_000), vec![]).unwrap();
    let ordinary_hidden: PreModelMessage =
        decode(json!({"content": repeated, "visible": false})).unwrap();
    assert!(!ordinary_hidden.expire_on_compact);
    assert!(
        encode(&ordinary_hidden)
            .unwrap()
            .get("expire_on_compact")
            .is_none()
    );
    run_with_inputs(
        &host,
        repeated,
        vec![
            ordinary_hidden,
            input("visible tail", true),
            input(repeated, false),
        ],
    )
    .unwrap();
    let before = stored_checkpoint(&host);
    assert_eq!(before.drop_on_compaction_indices, [3, 10]);
    let events_before = host.events.lock().unwrap().clone();
    host.complete_errors
        .lock()
        .unwrap()
        .push_back(HostError::new("provider", "context length exceeded"));
    queue_completions(&host, &["summary"]);

    let result = block_on(compact::compact(&host, compact_request())).unwrap();
    assert!(result.compacted);

    let calls = requests(&host);
    assert_eq!(calls.len(), 5);
    let first_transcript = &calls[3].messages[1].content;
    assert!(first_transcript.contains("ordinary visible input"));
    for call in &calls[3..] {
        assert!(!call.messages[1].content.contains("older marked input"));
    }
    let after = stored_checkpoint(&host);
    assert!(after.drop_on_compaction_indices.is_empty());
    let tail: Vec<_> = after.messages[after.messages.len() - 4..]
        .iter()
        .map(|message| message.content.as_str())
        .collect();
    assert_eq!(tail, [repeated, repeated, "visible tail", "done"]);
    assert_eq!(
        host.events.lock().unwrap()[..events_before.len()],
        events_before
    );
}

#[test]
fn automatic_compaction_expires_inputs_loaded_from_a_previous_host() {
    let old_host = FakeHost::default();
    let expired = format!("expired input {}", "x".repeat(30_000));
    run_with_inputs(&old_host, "previous prompt", vec![input(&expired, false)]).unwrap();
    let saved = old_host
        .get_checkpoint(json!({"session_id": "session"}))
        .unwrap();
    let checkpoint = &saved["checkpoint"];
    assert_eq!(checkpoint["drop_on_compaction_indices"], json!([2]));
    let first_request = &requests(&old_host)[0];
    assert!(first_request.messages.iter().any(|m| m.content == expired));

    let host = FakeHost::default();
    host.save_checkpoint(json!({"session_id": "session", "checkpoint": checkpoint}))
        .unwrap();
    queue_completions(&host, &["summary", "done"]);
    let mut req = request(4, None);
    req.context_window = Some(8_000);
    block_on(driver::run_turn(&host, req)).unwrap();

    let calls = requests(&host);
    assert_eq!(calls.len(), 2);
    assert!(calls[0].messages[1].content.contains("previous prompt"));
    let mut sent = calls.iter().flat_map(|call| &call.messages);
    assert!(!sent.any(|m| m.content.contains("expired input")));
    let next_request = &calls[1];
    assert!(
        next_request
            .messages
            .iter()
            .any(|m| m.content.contains("summary"))
    );
    let state = serde_json::to_value(stored_checkpoint(&host)).unwrap();
    assert!(state.get("drop_on_compaction_indices").is_none());
}

#[test]
fn compaction_skips_when_all_older_inputs_expire() {
    let host = FakeHost::default();
    let expired = "x".repeat(68_000);
    let mut state = checkpoint(4);
    state.messages = vec![
        json_message("system", "old head"),
        json_message("user", &expired),
        json_message("user", &expired),
        json_message("assistant", "recent answer"),
        json_message("user", "marked tail update"),
    ];
    state.drop_on_compaction_indices = vec![1, 2, 4];
    state.prompt_usage = Some(PromptUsage {
        prompt_tokens: 34_000,
        message_count: 3,
    });
    block_on(store::save(&host, &state)).unwrap();
    let before = serde_json::to_value(&state).unwrap();
    *host.checkpoint_save_fails.lock().unwrap() = true;

    let result = block_on(compact::compact(&host, compact_request())).unwrap();

    assert_eq!(
        result,
        CompactRes {
            session_id: state.session_id,
            compacted: false,
            messages_before: 5,
            messages_after: 5,
        }
    );
    assert_eq!(
        serde_json::to_value(stored_checkpoint(&host)).unwrap(),
        before
    );
    assert!(requests(&host).is_empty());
    assert!(emitted_topics(&host).is_empty());
    assert!(event_kinds(&host).is_empty());
}

#[test]
fn failed_compaction_save_leaves_history_and_expiry_marks_unchanged() {
    let host = FakeHost::default();
    seeded(&host, long_conversation(), LoopPhase::Idle);
    run_with_inputs(&host, "recent prompt", vec![input("marked input", false)]).unwrap();
    let before = serde_json::to_value(stored_checkpoint(&host)).unwrap();
    *host.checkpoint_save_fails.lock().unwrap() = true;
    queue_completions(&host, &["summary"]);

    let error = block_on(compact::compact(&host, compact_request())).unwrap_err();

    assert_eq!(error.code, "save_failed");
    assert_eq!(
        serde_json::to_value(stored_checkpoint(&host)).unwrap(),
        before
    );
    assert!(!emitted_topics(&host).contains(&topics::AGENT_POST_COMPACT.to_owned()));
}

#[test]
fn compaction_without_a_split_preserves_expiry_marks_until_clear() {
    let host = FakeHost::default();
    run_with_inputs(&host, "short prompt", vec![input("marked input", false)]).unwrap();
    let before = serde_json::to_value(stored_checkpoint(&host)).unwrap();

    let result = block_on(compact::compact(&host, compact_request())).unwrap();
    assert!(!result.compacted);
    assert_eq!(
        serde_json::to_value(stored_checkpoint(&host)).unwrap(),
        before
    );

    block_on(clear::clear(
        &host,
        ClearReq {
            session_id: "session".to_owned(),
        },
    ))
    .unwrap();
    let after = stored_checkpoint(&host);
    assert!(after.messages.is_empty());
    assert!(after.drop_on_compaction_indices.is_empty());
}

#[test]
fn summary_overflow_does_not_retry_when_only_one_older_input_survives_filtering() {
    let host = FakeHost::default();
    let mut state = checkpoint(4);
    let large = "x".repeat(68_000);
    state.messages = vec![
        json_message("system", "head"),
        json_message("user", &large),
        json_message("user", &format!("expiring {large}")),
        json_message("assistant", "recent answer"),
    ];
    state.drop_on_compaction_indices = vec![2];
    block_on(store::save(&host, &state)).unwrap();
    let before = serde_json::to_value(&state).unwrap();
    host.complete_errors
        .lock()
        .unwrap()
        .push_back(HostError::new("provider", "context length exceeded"));

    let error = block_on(compact::compact(&host, compact_request())).unwrap_err();

    assert_eq!(error.message, "context length exceeded");
    let calls = requests(&host);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].messages[1].content, format!("[user] {large}"));
    assert_eq!(
        serde_json::to_value(stored_checkpoint(&host)).unwrap(),
        before
    );
}

#[test]
fn new_turn_appends_tool_repair_and_marks_without_shifting_positions() {
    let host = FakeHost::default();
    let mut state = checkpoint(4);
    state.messages = vec![
        json_message("system", "head"),
        json_message("user", "early prompt"),
        json_message("assistant", &"x".repeat(68_000)),
    ];
    block_on(crate::hooks::commit_pre_model(
        &host,
        &mut state,
        vec![input("old marked input", false)],
    ))
    .unwrap();
    let call = tool_call("unanswered", r#"{"code":"x"}"#);
    let advance = machine::accept_model(&mut state, response("", vec![call.clone()]));
    assert!(matches!(advance, machine::Advance::Exec(_)));
    block_on(store::save(&host, &state)).unwrap();

    run_with_inputs(&host, "new prompt", vec![input("new marked input", false)]).unwrap();

    let before = stored_checkpoint(&host);
    assert_eq!(before.drop_on_compaction_indices, [3, 7]);
    assert_eq!(before.messages[3].content, "old marked input");
    assert_eq!(before.messages[7].content, "new marked input");
    let repair = &before.messages[5];
    assert_eq!(repair.role, "tool");
    assert_eq!(repair.tool_call_id.as_deref(), Some(call.id.as_str()));
    assert_eq!(repair.content, "no result: previous turn was interrupted");
    queue_completions(&host, &["summary"]);

    let result = block_on(compact::compact(&host, compact_request())).unwrap();
    assert!(result.compacted);
    let after = stored_checkpoint(&host);
    assert!(after.drop_on_compaction_indices.is_empty());
    assert_eq!(after.messages[2].tool_calls[0].id, call.id);
    assert_eq!(after.messages[3].tool_call_id, repair.tool_call_id);
    assert_eq!(after.messages[3].content, repair.content);
    let contents: Vec<_> = after.messages[4..]
        .iter()
        .map(|m| m.content.as_str())
        .collect();
    assert_eq!(contents, ["new prompt", "done"]);
}
