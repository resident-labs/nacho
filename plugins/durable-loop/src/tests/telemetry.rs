use nacho_contracts::llm::TokenUsage;

use super::*;

fn telemetry_host() -> FakeHost {
    let mut step_one = response("", vec![tool_call("c1", r#"{"code":"1 + 1"}"#)]);
    step_one.usage = Some(TokenUsage {
        prompt_tokens: 120,
        completion_tokens: 30,
        cache_read: 40,
        cache_write: 10,
    });
    let mut step_two = response("all done", Vec::new());
    step_two.usage = Some(TokenUsage {
        prompt_tokens: 200,
        completion_tokens: 15,
        cache_read: 150,
        cache_write: 0,
    });
    FakeHost {
        completions: Mutex::new(VecDeque::from([step_one, step_two])),
        execs: Mutex::new(VecDeque::from([exec_result()])),
        ..FakeHost::default()
    }
}

fn events_by_kind(host: &FakeHost, kind: &str) -> Vec<Value> {
    host.events
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .iter()
        .filter(|(k, _)| k == kind)
        .map(|(_, payload)| payload.clone())
        .collect()
}

#[test]
fn records_per_step_usage_on_model_usage_and_assistant_message() {
    let host = telemetry_host();
    let res = block_on(driver::run_turn(&host, request(4, None))).ok();
    assert!(matches!(
        res.as_ref().map(|turn| &turn.phase),
        Some(LoopPhase::Completed { .. })
    ));

    let usage_events = events_by_kind(&host, "model_usage");
    assert_eq!(usage_events.len(), 1);
    assert_eq!(usage_events[0]["usage"]["prompt_tokens"], 120);
    assert_eq!(usage_events[0]["usage"]["completion_tokens"], 30);
    assert_eq!(usage_events[0]["usage"]["cache_read"], 40);
    assert_eq!(usage_events[0]["usage"]["cache_write"], 10);

    let assistant_events = events_by_kind(&host, "assistant_message");
    assert_eq!(assistant_events.len(), 1);
    assert_eq!(assistant_events[0]["usage"]["prompt_tokens"], 200);
    assert_eq!(assistant_events[0]["usage"]["completion_tokens"], 15);
    assert_eq!(assistant_events[0]["usage"]["cache_read"], 150);
}

#[test]
fn records_tool_result_name_backend_and_duration() {
    let host = telemetry_host();
    let _ = block_on(driver::run_turn(&host, request(4, None)));

    let tool_results = events_by_kind(&host, "tool_result");
    assert_eq!(tool_results.len(), 1);
    assert_eq!(tool_results[0]["name"], "code_exec");
    assert_eq!(tool_results[0]["backend_used"], "isolate");
    assert!(tool_results[0]["duration_ms"].is_u64());
}
