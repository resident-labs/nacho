use nacho_contracts::llm::{
    ChatMessage, CompleteReq, ImageAttachment, ModelConfig, ToolCall, ToolDef,
};
use serde_json::{Value, json};

use crate::anthropic;
use crate::tests::{ANTHROPIC_SSE, FakeTransport, body_of, call};

fn ephemeral() -> Value {
    json!({ "type": "ephemeral" })
}

fn config() -> ModelConfig {
    ModelConfig {
        provider: "anthropic".to_owned(),
        model: "claude-sonnet-4-5".to_owned(),
        base_url: None,
        api_key: Some("sk-ant-test".to_owned()),
        max_tokens: None,
        reasoning_effort: None,
        account_id: None,
    }
}

fn message(role: &str, content: &str) -> ChatMessage {
    ChatMessage {
        role: role.to_owned(),
        content: content.to_owned(),
        images: Vec::new(),
        tool_calls: Vec::new(),
        tool_call_id: None,
    }
}

fn tool_def(name: &str, description: &str) -> ToolDef {
    ToolDef {
        name: name.to_owned(),
        description: description.to_owned(),
        parameters: json!({ "type": "object" }),
    }
}

fn built_body(request: &CompleteReq) -> Value {
    let built = anthropic::build_request(request);
    serde_json::from_str(built.body.as_deref().unwrap_or_default()).expect("request body json")
}

fn count_cache_control(value: &Value) -> usize {
    match value {
        Value::Array(items) => items.iter().map(count_cache_control).sum(),
        Value::Object(map) => {
            let here = usize::from(map.contains_key("cache_control"));
            here + map.values().map(count_cache_control).sum::<usize>()
        }
        _ => 0,
    }
}

#[test]
fn marks_last_tool_system_and_last_message_block() {
    let request = CompleteReq {
        config: config(),
        messages: vec![
            message("system", "be terse"),
            message("user", "inspect"),
            ChatMessage {
                role: "assistant".to_owned(),
                content: "checking".to_owned(),
                images: Vec::new(),
                tool_calls: vec![ToolCall {
                    id: "call_1".to_owned(),
                    name: "code_exec".to_owned(),
                    arguments: "{\"code\":\"ls\"}".to_owned(),
                }],
                tool_call_id: None,
            },
            ChatMessage {
                role: "tool".to_owned(),
                content: "a.txt".to_owned(),
                images: Vec::new(),
                tool_calls: Vec::new(),
                tool_call_id: Some("call_1".to_owned()),
            },
            message("user", "summarize"),
        ],
        tools: vec![
            tool_def("read_file", "read a file"),
            tool_def("code_exec", "run code"),
        ],
        stream_session_id: None,
        headers: Default::default(),
    };
    let body = built_body(&request);
    assert!(body["tools"][0].get("cache_control").is_none());
    assert_eq!(body["tools"][1]["cache_control"], ephemeral());
    assert_eq!(
        body["system"],
        json!([{
            "type": "text",
            "text": "be terse",
            "cache_control": ephemeral()
        }])
    );
    assert!(body["messages"][0]["content"][0].get("cache_control").is_none());
    assert!(body["messages"][1]["content"][0].get("cache_control").is_none());
    assert!(body["messages"][1]["content"][1].get("cache_control").is_none());
    assert!(body["messages"][2]["content"][0].get("cache_control").is_none());
    assert_eq!(body["messages"][2]["content"][1]["cache_control"], ephemeral());
    assert_eq!(count_cache_control(&body), 3);
}

#[test]
fn marks_only_last_message_when_tools_and_system_are_absent() {
    let request = CompleteReq {
        config: config(),
        messages: vec![message("user", "hello"), message("assistant", "hi there")],
        tools: Vec::new(),
        stream_session_id: None,
        headers: Default::default(),
    };
    let body = built_body(&request);
    assert!(body.get("tools").is_none());
    assert!(body.get("system").is_none());
    assert!(body["messages"][0]["content"][0].get("cache_control").is_none());
    assert_eq!(body["messages"][1]["content"][0]["cache_control"], ephemeral());
    assert_eq!(count_cache_control(&body), 1);
}

#[test]
fn skips_trailing_empty_and_whitespace_text_blocks() {
    let request = CompleteReq {
        config: config(),
        messages: vec![
            message("user", "run ls"),
            ChatMessage {
                role: "assistant".to_owned(),
                content: String::new(),
                images: Vec::new(),
                tool_calls: vec![ToolCall {
                    id: "call_1".to_owned(),
                    name: "code_exec".to_owned(),
                    arguments: "{}".to_owned(),
                }],
                tool_call_id: None,
            },
            ChatMessage {
                role: "tool".to_owned(),
                content: "a.txt".to_owned(),
                images: Vec::new(),
                tool_calls: Vec::new(),
                tool_call_id: Some("call_1".to_owned()),
            },
            message("user", "   \n\t "),
            message("assistant", ""),
        ],
        tools: Vec::new(),
        stream_session_id: None,
        headers: Default::default(),
    };
    let body = built_body(&request);
    assert!(body["messages"][3]["content"][0].get("cache_control").is_none());
    assert!(body["messages"][2]["content"][1].get("cache_control").is_none());
    assert_eq!(body["messages"][2]["content"][0]["type"], json!("tool_result"));
    assert_eq!(body["messages"][2]["content"][0]["cache_control"], ephemeral());
    assert_eq!(count_cache_control(&body), 1);
}

#[test]
fn marks_image_block_when_trailing_text_is_whitespace() {
    let request = CompleteReq {
        config: config(),
        messages: vec![
            ChatMessage {
                role: "user".to_owned(),
                content: "   ".to_owned(),
                images: vec![ImageAttachment {
                    id: "img_1".to_owned(),
                    name: "a.png".to_owned(),
                    mime_type: "image/png".to_owned(),
                    size_bytes: 4,
                    data_base64: "AAAA".to_owned(),
                }],
                tool_calls: Vec::new(),
                tool_call_id: None,
            },
            message("assistant", ""),
        ],
        tools: Vec::new(),
        stream_session_id: None,
        headers: Default::default(),
    };
    let body = built_body(&request);
    assert_eq!(body["messages"][0]["content"][0]["type"], json!("image"));
    assert_eq!(body["messages"][0]["content"][0]["cache_control"], ephemeral());
    assert!(body["messages"][0]["content"][1].get("cache_control").is_none());
    assert!(body["messages"][1]["content"][0].get("cache_control").is_none());
    assert_eq!(count_cache_control(&body), 1);
}

#[test]
fn skips_message_breakpoint_when_all_messages_are_empty_text() {
    let request = CompleteReq {
        config: config(),
        messages: vec![message("user", ""), message("assistant", "   \n")],
        tools: Vec::new(),
        stream_session_id: None,
        headers: Default::default(),
    };
    let body = built_body(&request);
    assert_eq!(count_cache_control(&body), 0);
}

#[test]
fn streaming_request_includes_cache_breakpoints() {
    let transport = FakeTransport::new(200, ANTHROPIC_SSE);
    let request = json!({
        "config": {
            "provider": "anthropic",
            "model": "claude-sonnet-4-5",
            "api_key": "sk-test"
        },
        "messages": [
            { "role": "system", "content": "be terse" },
            { "role": "user", "content": "hello" }
        ],
        "tools": [
            { "name": "read_file", "description": "read a file", "parameters": { "type": "object" } },
            { "name": "code_exec", "description": "run code", "parameters": { "type": "object" } }
        ],
        "stream_session_id": "sess-cache"
    });
    let _ = call(&transport, &request);
    let streamed = transport
        .streamed()
        .into_iter()
        .next()
        .expect("streamed request");
    let body = body_of(&streamed);
    assert_eq!(body["stream"], json!(true));
    assert!(body["tools"][0].get("cache_control").is_none());
    assert_eq!(body["tools"][1]["cache_control"], ephemeral());
    assert_eq!(
        body["system"],
        json!([{
            "type": "text",
            "text": "be terse",
            "cache_control": ephemeral()
        }])
    );
    assert_eq!(body["messages"][0]["content"][0]["cache_control"], ephemeral());
    assert_eq!(count_cache_control(&body), 3);
}
