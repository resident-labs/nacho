use nacho_contracts::llm::{ChatMessage, CompleteReq, ModelConfig};

use crate::{anthropic, gemini, openai};

fn request(provider: &str) -> CompleteReq {
    CompleteReq {
        config: ModelConfig {
            provider: provider.to_owned(),
            model: "model".to_owned(),
            base_url: Some("https://example.test/v1".to_owned()),
            api_key: Some("key".to_owned()),
            max_tokens: None,
            reasoning_effort: None,
            account_id: None,
        },
        messages: vec![ChatMessage {
            role: "user".to_owned(),
            content: "hi".to_owned(),
            images: Vec::new(),
            tool_calls: Vec::new(),
            tool_call_id: None,
        }],
        tools: Vec::new(),
        stream_session_id: None,
        headers: [("x-extra".to_owned(), "value".to_owned())].into(),
    }
}

#[test]
fn every_protocol_sends_the_request_headers() {
    for http in [
        openai::build_request(&request("openai-compatible")),
        anthropic::build_request(&request("anthropic")),
        gemini::build_request(&request("gemini")),
    ] {
        assert_eq!(
            http.headers.get("x-extra").map(String::as_str),
            Some("value")
        );
        assert_eq!(
            http.headers.get("Content-Type").map(String::as_str),
            Some("application/json")
        );
    }
}
