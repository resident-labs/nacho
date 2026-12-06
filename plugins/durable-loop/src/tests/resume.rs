#![allow(clippy::unwrap_used, clippy::expect_used)]

use nacho_contracts::agent::{LoopPhase, ResumeReq};
use nacho_contracts::exec::ExecBackendHint;
use nacho_contracts::llm::ChatMessage;

use super::pairing::assert_paired;
use super::{FakeHost, block_on, checkpoint, request, response, tool_call};
use crate::driver;

fn pending_state(call_id: &str, arguments: &str) -> nacho_contracts::agent::LoopCheckpoint {
    let mut state = checkpoint(8);
    state.messages.push(ChatMessage {
        role: "assistant".to_owned(),
        content: String::new(),
        images: Vec::new(),
        tool_calls: vec![tool_call("c1", arguments)],
        tool_call_id: None,
    });
    state.phase = LoopPhase::PendingExec {
        call_id: call_id.to_owned(),
        code: String::new(),
        language: "nacho-script".to_owned(),
        backend: ExecBackendHint::Auto,
    };
    state
}

fn resume_request() -> ResumeReq {
    ResumeReq {
        session_id: "session".to_owned(),
        step_budget: None,
        expected_runtime_id: None,
    }
}

fn assert_failed_then_paired_next_turn(call_id: &str, arguments: &str) {
    let host = FakeHost::default();
    *host.checkpoint.lock().unwrap() = Some(pending_state(call_id, arguments));
    let turn = block_on(driver::resume(&host, resume_request())).expect("resume ends the turn");
    assert!(matches!(turn.phase, LoopPhase::Failed { .. }));
    host.completions
        .lock()
        .unwrap()
        .push_back(response("fine", Vec::new()));
    let next = block_on(driver::run_turn(&host, request(8, None))).expect("next turn");
    assert!(matches!(next.phase, LoopPhase::Completed { .. }));
    let requests = host.requests.lock().unwrap();
    assert_paired(&requests.last().expect("request").messages);
}

#[test]
fn resume_with_a_missing_pending_call_fails_the_turn_and_pairs_history() {
    assert_failed_then_paired_next_turn("ghost", r#"{"code": "x"}"#);
}

#[test]
fn resume_with_an_unreadable_pending_call_fails_the_turn_and_pairs_history() {
    assert_failed_then_paired_next_turn("c1", "{invalid");
}
