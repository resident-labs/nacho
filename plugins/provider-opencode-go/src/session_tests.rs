use serde_json::json;

use crate::api;
use crate::manifest::SERVICE;
use crate::tests::{FakeHost, block_on, request};

fn forwarded_session(model: &str, stream_session_id: Option<&str>, api_key: &str) -> String {
    let host = FakeHost::default();
    let mut input = request(model, None);
    input.stream_session_id = stream_session_id.map(str::to_owned);
    input.config.api_key = Some(api_key.to_owned());
    let value = serde_json::to_value(input).unwrap_or_default();
    let result = block_on(api::dispatch(&host, SERVICE, "complete", value));
    assert_eq!(
        result.ok().map(|value| value["content"].clone()),
        Some(json!("ok"))
    );
    host.llm_requests()
        .last()
        .and_then(|forwarded| forwarded.headers.get("x-opencode-session").cloned())
        .unwrap_or_default()
}

#[test]
fn every_route_carries_the_turn_session() {
    for model in ["glm-5.3", "qwen4-max", "gemini-4-argon"] {
        assert_eq!(
            forwarded_session(model, Some("session-7"), "oc-test"),
            "session-7",
            "model {model}"
        );
    }
}

#[test]
fn requests_without_a_session_share_one_stable_id_per_key() {
    let first = forwarded_session("qwen4-max", None, "oc-test");
    assert!(first.starts_with("nacho-"));
    assert_eq!(forwarded_session("glm-5.3", Some(" "), "oc-test"), first);
    assert_ne!(forwarded_session("qwen4-max", None, "oc-other"), first);
    assert!(!first.contains("oc-test"));
}
