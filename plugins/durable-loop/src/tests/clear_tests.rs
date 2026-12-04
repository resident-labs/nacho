#![allow(clippy::unwrap_used)]

use nacho_contracts::agent::{ClearReq, ClearRes, SteerReq};
use nacho_contracts::commands::RunCommandReq;

use super::compact_tests::{long_conversation, seeded, stored_checkpoint};
use super::*;
use crate::{clear, commands};

fn clear_request() -> ClearReq {
    ClearReq {
        session_id: "session".to_owned(),
    }
}

fn steer_request() -> SteerReq {
    serde_json::from_value(json!({ "session_id": "session", "content": "keep me" })).unwrap()
}

#[test]
fn clear_empties_the_conversation_and_the_next_turn_starts_fresh() {
    let mut host = FakeHost::default();
    host.prompt_sections.push(SystemPromptSection {
        id: "test".to_owned(),
        priority: 0,
        content: "fresh section".to_owned(),
    });
    seeded(&host, long_conversation(), LoopPhase::Idle);
    let turn_before = stored_checkpoint(&host).turn_id;
    let result = block_on(clear::clear(&host, clear_request())).unwrap();
    assert_eq!(
        result,
        ClearRes {
            session_id: "session".to_owned(),
            cleared: true,
        }
    );
    assert!(stored_checkpoint(&host).messages.is_empty());
    host.completions
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push_back(response("ok", Vec::new()));
    let mut req = request(4, None);
    req.model_config.provider = "openai-compatible".to_owned();
    let _ = block_on(driver::run_turn(&host, req));
    let sent = &requests(&host)[0].messages;
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].role, "system");
    assert!(sent[0].content.contains("fresh section"));
    assert!(!sent.iter().any(|message| message.content.contains("m0-")));
    assert_eq!(stored_checkpoint(&host).turn_id, turn_before + 1);
}

#[test]
fn clear_refuses_while_status_is_running() {
    let host = FakeHost::default();
    seeded(&host, long_conversation(), LoopPhase::Idle);
    block_on(store::start_turn(&host, "session"));
    let running = block_on(clear::clear(&host, clear_request())).unwrap_err();
    assert_eq!(running.code, "session_busy");
    assert_eq!(stored_checkpoint(&host).messages.len(), 11);
}

#[test]
fn clearing_an_empty_pending_checkpoint_counts_as_cleared() {
    let host = FakeHost::default();
    seeded(&host, Vec::new(), LoopPhase::PendingModel);
    let result = block_on(clear::clear(&host, clear_request())).unwrap();
    assert!(result.cleared);
    assert_eq!(stored_checkpoint(&host).phase, LoopPhase::Idle);
}

#[test]
fn clear_without_a_conversation_reports_nothing_cleared() {
    let host = FakeHost::default();
    let result = block_on(clear::clear(&host, clear_request())).unwrap();
    assert!(!result.cleared);
}

#[test]
fn clear_keeps_queued_steers_and_drops_a_stale_cancel() {
    let host = FakeHost::default();
    seeded(&host, long_conversation(), LoopPhase::Idle);
    block_on(store::enqueue_steer(&host, &steer_request())).unwrap();
    block_on(store::cancel(&host, "session")).unwrap();
    block_on(clear::clear(&host, clear_request())).unwrap();
    assert!(!block_on(store::is_cancelled(&host, "session")));
    let steers = block_on(store::drain_steer(&host, "session")).unwrap();
    assert_eq!(steers.len(), 1);
    assert_eq!(steers[0].content, "keep me");
}

#[test]
fn the_clear_command_reports_a_new_conversation() {
    let host = FakeHost::default();
    seeded(&host, long_conversation(), LoopPhase::Idle);
    let request = RunCommandReq {
        session_id: "session".to_owned(),
        name: "clear".to_owned(),
        args: String::new(),
    };
    let outcome = block_on(commands::run_command(&host, request.clone())).unwrap();
    assert_eq!(
        outcome.banner.as_deref(),
        Some("Started a new conversation")
    );
    let again = block_on(commands::run_command(&host, request)).unwrap();
    assert_eq!(again.banner.as_deref(), Some("Nothing to clear yet"));
}
