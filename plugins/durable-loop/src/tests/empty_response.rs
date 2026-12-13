use super::compact_tests::{queue_completions, stored_checkpoint};
use super::*;

#[test]
fn blank_answer_completes_with_a_system_note() {
    for answer in ["", " \t\n"] {
        let host = FakeHost::default();
        queue_completions(&host, &[answer]);
        let turn = block_on(driver::run_turn(&host, request(4, None))).unwrap();
        assert_eq!(
            turn.phase,
            LoopPhase::Completed {
                answer: answer.to_owned()
            }
        );
        assert_eq!(stored_checkpoint(&host).phase, turn.phase);
        assert_eq!(event_kinds(&host), ["user_message", "empty_response"]);
        assert_eq!(
            host.events.lock().unwrap()[1].1,
            json!({"role": "system", "content": "Model finished without returning a response."})
        );
        let done = host.done_events.lock().unwrap();
        assert_eq!(done.len(), 1);
        assert_eq!(done[0]["answer"], answer);
        assert!(done[0].get("error").is_none());
    }
}

#[test]
fn pending_followup_skips_the_empty_response_note() {
    let host = FakeHost::default();
    let followup = decode(json!({"content": "one more thing"})).unwrap();
    host.pre_model_inject
        .lock()
        .unwrap()
        .extend([vec![], vec![followup]]);
    queue_completions(&host, &["", "done"]);
    block_on(driver::run_turn(&host, request(4, None))).unwrap();
    assert_eq!(
        event_kinds(&host),
        ["user_message", "user_message", "assistant_message"]
    );
    let done = host.done_events.lock().unwrap();
    assert_eq!(done.len(), 1);
    assert_eq!(done[0]["answer"], "done");
}
