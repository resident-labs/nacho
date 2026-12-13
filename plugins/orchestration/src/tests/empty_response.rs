use super::{FakeHost, SessionEvent, json, run};
use crate::runtime::latest_summary;

#[test]
fn empty_response_supersedes_an_earlier_answer() {
    let host = FakeHost::default();
    let events = vec![
        SessionEvent {
            session_id: "child".to_owned(),
            seq: 1,
            kind: "assistant_message".to_owned(),
            payload: json!({"content": "old answer"}),
        },
        SessionEvent {
            session_id: "child".to_owned(),
            seq: 2,
            kind: "empty_response".to_owned(),
            payload: json!({"content": "No reply."}),
        },
    ];
    host.events
        .lock()
        .unwrap()
        .insert("child".to_owned(), events);
    assert_eq!(
        run(latest_summary(&host, "child")).as_deref(),
        Some("No reply.")
    );
}
