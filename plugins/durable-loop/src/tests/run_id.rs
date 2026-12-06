use nacho_contracts::agent::LoopPhase;
use nacho_contracts::llm::ToolCall;
use serde_json::{Value, json};

use crate::driver;

use super::{FakeHost, block_on, request, response, tool_call};

#[test]
fn tool_result_event_preserves_run_id_and_omits_when_none() {
    let host = FakeHost {
        tools: true,
        ..FakeHost::default()
    };
    host.completions
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .extend([
            response(
                "",
                vec![
                    tool_call("call-run", r#"{"code": "1+1"}"#),
                    ToolCall {
                        id: "call-plain".to_owned(),
                        name: "read_file".to_owned(),
                        arguments: r#"{"path":"a.rs"}"#.to_owned(),
                    },
                ],
            ),
            response("done", Vec::new()),
        ]);
    let turn = block_on(driver::run_turn(&host, request(4, None))).unwrap();
    assert_eq!(
        turn.phase,
        LoopPhase::Completed {
            answer: "done".to_owned()
        }
    );
    let results: Vec<Value> = host
        .events
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .iter()
        .filter(|(kind, _)| kind == "tool_result")
        .map(|(_, payload)| payload.clone())
        .collect();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["call_id"], json!("call-run"));
    assert_eq!(results[0]["result"]["run_id"], json!("run_99"));
    assert_eq!(results[1]["call_id"], json!("call-plain"));
    assert!(results[1]["result"].get("run_id").is_none());
}
