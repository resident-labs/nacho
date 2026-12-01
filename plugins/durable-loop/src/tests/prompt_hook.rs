#![allow(clippy::unwrap_used, clippy::expect_used)]

use nacho_contracts::agent::CompactReq;

use super::compact_tests::{long_conversation, queue_completions, seeded, stored_checkpoint};
use super::{FakeHost, LoopPhase, block_on, request, requests, response};
use crate::{compact, driver};

fn real_provider_request() -> super::RunTurnReq {
    let mut req = request(4, None);
    req.model_config.provider = "openai-compatible".to_owned();
    req
}

#[test]
fn a_failing_system_prompt_hook_fails_the_turn_before_anything_is_saved() {
    let host = FakeHost::default();
    *host
        .prompt_fails
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = true;
    host.completions
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push_back(response("ok", Vec::new()));
    let error =
        block_on(driver::run_turn(&host, real_provider_request())).expect_err("the turn fails");
    assert_eq!(error.code, "prompt_hook");
    assert!(requests(&host).is_empty());
    assert!(
        host.checkpoint
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .is_none()
    );
}

#[test]
fn the_next_turn_builds_the_prompt_again_once_the_hook_answers() {
    let host = FakeHost::default();
    *host
        .prompt_fails
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = true;
    assert!(block_on(driver::run_turn(&host, real_provider_request())).is_err());
    *host
        .prompt_fails
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = false;
    host.completions
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push_back(response("ok", Vec::new()));
    block_on(driver::run_turn(&host, real_provider_request())).expect("the turn runs");
    let reqs = requests(&host);
    assert_eq!(reqs[0].messages[0].role, "system");
    assert!(reqs[0].messages[0].content.starts_with("You are Nacho"));
}

#[test]
fn a_malformed_system_prompt_answer_fails_the_turn_too() {
    let host = FakeHost::default();
    *host
        .prompt_garbage
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = true;
    host.completions
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push_back(response("ok", Vec::new()));
    let error =
        block_on(driver::run_turn(&host, real_provider_request())).expect_err("the turn fails");
    assert_eq!(error.code, "deserialize");
    assert!(requests(&host).is_empty());
}

#[test]
fn a_failing_system_prompt_hook_fails_the_compaction_and_keeps_the_conversation() {
    let host = FakeHost::default();
    *host
        .prompt_fails
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = true;
    queue_completions(&host, &["the summary"]);
    seeded(&host, long_conversation(), LoopPhase::Idle);
    let before = stored_checkpoint(&host).messages.len();
    let req = CompactReq {
        session_id: "session".to_owned(),
    };
    let error = block_on(compact::compact(&host, req)).expect_err("the compaction fails");
    assert_eq!(error.code, "prompt_hook");
    assert_eq!(stored_checkpoint(&host).messages.len(), before);
}
