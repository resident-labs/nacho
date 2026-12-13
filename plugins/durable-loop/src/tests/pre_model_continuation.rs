use nacho_contracts::agent::PreModelContinuation;

use super::compact_tests::{
    compact_request, long_conversation, queue_completions, seeded, stored_checkpoint,
};
use super::*;
use crate::compact;

fn refresh() -> PreModelMessage {
    PreModelMessage {
        content: "updated context".to_owned(),
        images: Vec::new(),
        attachments: Vec::new(),
        visible: false,
        expire_on_compact: true,
        continuation: PreModelContinuation::ContextOnly,
    }
}

fn inject_before_done(messages: Vec<PreModelMessage>) -> FakeHost {
    FakeHost {
        pre_model_inject: Mutex::new(VecDeque::from([vec![], messages])),
        ..FakeHost::default()
    }
}

#[test]
fn context_only_preserves_the_answer_and_reaches_the_next_turn_until_compaction() {
    let host = inject_before_done(vec![refresh()]);
    seeded(&host, long_conversation(), LoopPhase::Idle);
    queue_completions(&host, &["answer", "next answer", "summary"]);

    let turn = block_on(driver::run_turn(&host, request(4, None))).unwrap();
    assert_eq!(
        turn.phase,
        LoopPhase::Completed {
            answer: "answer".to_owned()
        }
    );
    let saved = stored_checkpoint(&host);
    assert_eq!(saved.phase, turn.phase);
    assert_eq!(saved.drop_on_compaction_indices, [saved.messages.len() - 1]);
    assert_eq!(requests(&host).len(), 1);
    assert_eq!(
        event_kinds(&host),
        ["user_message", "assistant_message", "context_message"]
    );
    {
        let done = host.done_events.lock().unwrap();
        assert_eq!(done.len(), 1);
        assert_eq!(done[0]["answer"], "answer");
    }

    block_on(driver::run_turn(&host, request(4, None))).unwrap();
    let sent = &requests(&host)[1].messages;
    let tail: Vec<_> = sent[sent.len() - 3..]
        .iter()
        .map(|m| m.content.as_str())
        .collect();
    assert_eq!(tail, ["answer", "updated context", "hello"]);
    assert!(
        block_on(compact::compact(&host, compact_request()))
            .unwrap()
            .compacted
    );
    let compacted = stored_checkpoint(&host);
    assert!(compacted.drop_on_compaction_indices.is_empty());
    assert!(
        !compacted
            .messages
            .iter()
            .any(|m| m.content == "updated context")
    );
}

#[test]
fn context_only_does_not_suppress_an_empty_response_note() {
    let host = inject_before_done(vec![refresh()]);
    queue_completions(&host, &["", "unexpected"]);
    block_on(driver::run_turn(&host, request(4, None))).unwrap();
    assert_eq!(
        event_kinds(&host),
        ["user_message", "context_message", "empty_response"]
    );
    assert_eq!(host.done_events.lock().unwrap()[0]["answer"], "");
}

#[test]
fn hidden_steer_still_continues_alone_or_with_a_context_refresh() {
    for extra in [vec![], vec![refresh()]] {
        let mixed = !extra.is_empty();
        let host = inject_before_done(extra);
        *host.steer_in_complete.lock().unwrap() = Some(
            decode(json!({
                "session_id": "session", "content": "follow up", "visible": false
            }))
            .unwrap(),
        );
        queue_completions(&host, &["first", "final"]);
        let turn = block_on(driver::run_turn(&host, request(4, None))).unwrap();
        assert!(matches!(turn.phase, LoopPhase::Completed { answer } if answer == "final"));
        let calls = requests(&host);
        assert_eq!(calls.len(), 2);
        let sent = &calls[1].messages;
        assert!(sent.iter().any(|m| m.content == "follow up"));
        assert_eq!(sent.iter().any(|m| m.content == "updated context"), mixed);
        assert_eq!(host.done_events.lock().unwrap().len(), 1);
    }
}

#[test]
fn visible_input_always_requests_an_answer_even_if_marked_context_only() {
    let visible = PreModelMessage {
        content: "one more question".to_owned(),
        visible: true,
        ..refresh()
    };
    let host = inject_before_done(vec![refresh(), visible]);
    queue_completions(&host, &["first", "final"]);
    let turn = block_on(driver::run_turn(&host, request(4, None))).unwrap();
    assert!(matches!(turn.phase, LoopPhase::Completed { answer } if answer == "final"));
    assert_eq!(
        &event_kinds(&host)[2..],
        ["context_message", "user_message", "assistant_message"]
    );
    assert_eq!(stored_checkpoint(&host).drop_on_compaction_indices, [3]);
}

#[test]
fn legacy_hidden_message_round_trips_as_a_follow_up() {
    let legacy = json!({"content": "follow up", "visible": false});
    let message: PreModelMessage = decode(legacy.clone()).unwrap();
    assert_eq!(message.continuation, PreModelContinuation::FollowUp);
    assert_eq!(encode(&message).unwrap(), legacy);
    assert_eq!(encode(&refresh()).unwrap()["continuation"], "context_only");
}
