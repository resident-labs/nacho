#![allow(clippy::unwrap_used)]

use nacho_contracts::commands::{CommandOutcome, RunCommandReq};

use super::compact_tests::{long_conversation, queue_completions, seeded, stored_checkpoint};
use super::*;
use crate::commands;

fn run_request() -> RunCommandReq {
    RunCommandReq {
        session_id: "session".to_owned(),
        name: "compact".to_owned(),
        args: String::new(),
    }
}

fn outcome(host: &FakeHost) -> Result<CommandOutcome, HostError> {
    let value = block_on(api::dispatch(
        host,
        services::LOOP,
        "run_command",
        serde_json::to_value(run_request()).unwrap(),
    ))?;
    Ok(serde_json::from_value(value).unwrap())
}

fn command_calls(host: &FakeHost) -> Vec<(String, Value)> {
    host.command_calls
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone()
}

#[test]
fn mount_registers_compact_and_clear_and_unmount_unregisters() {
    let host = FakeHost::default();
    block_on(api::mount(&host)).unwrap();
    block_on(api::unmount(&host)).unwrap();
    let calls = command_calls(&host);
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0].0, "register_command");
    assert_eq!(calls[0].1["plugin_id"], "nacho.durable-loop");
    assert_eq!(calls[0].1["service"], "service.loop");
    assert_eq!(calls[0].1["def"]["name"], "compact");
    assert_eq!(calls[1].1["def"]["name"], "clear");
    assert_eq!(calls[2].0, "unregister_plugin");
    assert_eq!(calls[2].1["plugin_id"], "nacho.durable-loop");
}

#[test]
fn a_registry_failure_at_mount_and_unmount_is_ignored() {
    let host = FakeHost {
        commands_fail: true,
        ..FakeHost::default()
    };
    assert!(block_on(api::mount(&host)).is_ok());
    assert!(block_on(api::unmount(&host)).is_ok());
    assert_eq!(command_calls(&host).len(), 3);
}

#[test]
fn a_long_conversation_is_compacted_and_reported_as_handled() {
    let host = FakeHost::default();
    queue_completions(&host, &["the summary"]);
    seeded(&host, long_conversation(), LoopPhase::Idle);
    let result = outcome(&host).unwrap();
    assert_eq!(result.prompt, None);
    assert_eq!(result.banner.as_deref(), Some("Compacted: 11 → 5 messages"));
    assert_eq!(stored_checkpoint(&host).messages.len(), 5);
}

#[test]
fn a_short_conversation_has_nothing_to_compact() {
    let host = FakeHost::default();
    seeded(
        &host,
        vec![
            json_message("user", "hi"),
            json_message("assistant", "hello"),
        ],
        LoopPhase::Idle,
    );
    let result = outcome(&host).unwrap();
    assert_eq!(result.prompt, None);
    assert_eq!(result.banner.as_deref(), Some("Nothing to compact yet"));
    assert_eq!(stored_checkpoint(&host).messages.len(), 2);
}

#[test]
fn a_busy_session_returns_the_error_and_keeps_the_checkpoint() {
    let host = FakeHost::default();
    seeded(&host, long_conversation(), LoopPhase::Idle);
    block_on(store::start_turn(&host, "session"));
    let error = outcome(&host).unwrap_err();
    assert_eq!(error.code, "session_busy");
    assert_eq!(stored_checkpoint(&host).messages.len(), 11);
}

#[test]
fn register_and_run_use_the_same_command_name() {
    let host = FakeHost::default();
    block_on(commands::register_commands(&host));
    let calls = command_calls(&host);
    assert_eq!(calls[0].1["def"]["name"], run_request().name);
}
