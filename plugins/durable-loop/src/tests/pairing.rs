#![allow(clippy::unwrap_used, clippy::expect_used)]

use nacho_contracts::agent::{LoopPhase, ResumeReq};
use nacho_contracts::llm::ChatMessage;
use serde_json::json;

use super::{FakeHost, block_on, checkpoint, named_call, request, response, tool_call};
use crate::driver;
use crate::machine;
use crate::store;

pub(super) fn assert_paired(messages: &[ChatMessage]) {
    for (index, message) in messages.iter().enumerate() {
        if message.role != "assistant" || message.tool_calls.is_empty() {
            continue;
        }
        let following = &messages[index + 1..];
        for call in &message.tool_calls {
            assert!(
                following
                    .iter()
                    .take(message.tool_calls.len())
                    .any(|next| next.role == "tool"
                        && next.tool_call_id.as_deref() == Some(call.id.as_str())),
                "tool call {} has no result right after it",
                call.id
            );
        }
    }
}

#[test]
fn step_limit_with_a_second_pending_call_answers_it() {
    let mut state = checkpoint(2);
    let calls = vec![
        named_call("c1", "read_file", json!({"path": "a"})),
        named_call("c2", "read_file", json!({"path": "b"})),
    ];
    machine::accept_model(&mut state, response("", calls));
    let phase = machine::accept_tool_result(&mut state, "c1", "{}", Vec::new());
    assert!(matches!(phase, LoopPhase::Failed { .. }));
    assert_paired(&state.messages);
    let last = state.messages.last().expect("message");
    assert_eq!(last.tool_call_id.as_deref(), Some("c2"));
    assert_eq!(last.content, "not run: step limit reached");
}

#[test]
fn invalid_call_arguments_leave_no_unpaired_call() {
    let mut state = checkpoint(4);
    let calls = vec![tool_call("c1", "{invalid"), tool_call("c2", "{}")];
    let advance = machine::accept_model(&mut state, response("", calls));
    assert!(matches!(advance, machine::Advance::Failed(_)));
    assert_paired(&state.messages);
}

#[test]
fn invalid_second_call_after_the_first_result_leaves_no_unpaired_call() {
    let mut state = checkpoint(8);
    let calls = vec![
        tool_call("c1", r#"{"code": "x"}"#),
        tool_call("c2", "{invalid"),
    ];
    let advance = machine::accept_model(&mut state, response("", calls));
    assert!(matches!(advance, machine::Advance::Exec(_)));
    let phase = machine::accept_tool_result(&mut state, "c1", "{}", Vec::new());
    assert!(matches!(phase, LoopPhase::Failed { .. }));
    assert_paired(&state.messages);
    let last = state.messages.last().expect("message");
    assert_eq!(last.tool_call_id.as_deref(), Some("c2"));
}

#[test]
fn next_turn_after_step_limit_sends_paired_history() {
    let host = FakeHost {
        tools: true,
        ..FakeHost::default()
    };
    host.completions.lock().unwrap().push_back(response(
        "",
        vec![
            named_call("c1", "read_file", json!({"path": "a.rs"})),
            named_call("c2", "write_file", json!({"path": "b.rs", "content": "x"})),
        ],
    ));
    host.completions
        .lock()
        .unwrap()
        .push_back(response("fine", Vec::new()));
    let first = block_on(driver::run_turn(&host, request(2, None))).expect("first turn");
    assert!(matches!(first.phase, LoopPhase::Failed { .. }));
    let second = block_on(driver::run_turn(&host, request(8, None))).expect("second turn");
    assert!(matches!(second.phase, LoopPhase::Completed { .. }));
    let requests = host.requests.lock().unwrap();
    let sent = requests.last().expect("request");
    assert_paired(&sent.messages);
}

#[test]
fn stop_during_a_tool_call_leaves_no_unpaired_call() {
    let host = FakeHost::default();
    let mut state = checkpoint(8);
    machine::accept_model(
        &mut state,
        response("", vec![tool_call("c1", r#"{"code": "x"}"#)]),
    );
    *host.checkpoint.lock().unwrap() = Some(state);
    block_on(store::cancel(&host, "session")).expect("cancel");
    let turn = block_on(driver::resume(
        &host,
        ResumeReq {
            session_id: "session".to_owned(),
            step_budget: None,
            expected_runtime_id: None,
        },
    ))
    .expect("resume");
    assert!(matches!(turn.phase, LoopPhase::Completed { .. }));
    let saved = host.checkpoint.lock().unwrap().clone().expect("checkpoint");
    assert_paired(&saved.messages);
}
