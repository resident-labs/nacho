use nacho_contracts::llm::{ChatMessage, CompleteReq, ImageAttachment, ModelConfig, ToolCall};
use serde_json::{Value, json};

use crate::{anthropic, gemini, openai};

const PNG_1X1_B64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=";
const JPEG_1X1_B64: &str = "/9j/4AAQSkZJRgABAQEASABIAAD/2wBDAAMCAgMCAgMDAwMEAwMEBQgFBQQEBQoHBwYIDAoMDAsKCwsNDhIQDQ4RDgsLEBYQERMUFRUVDA8XGBYUGBIUFRT/wAALCAABAAEBAREA/8QAFAABAAAAAAAAAAAAAAAAAAAACf/EABQQAQAAAAAAAAAAAAAAAAAAAAD/2gAIAQEAAD8AKp//2Q==";

fn sample_request(
    provider: &str,
    model: &str,
    mime_type: &str,
    size_bytes: u64,
    data_base64: &str,
) -> CompleteReq {
    CompleteReq {
        config: ModelConfig {
            provider: provider.to_owned(),
            model: model.to_owned(),
            base_url: None,
            api_key: Some("test-key".to_owned()),
            max_tokens: Some(256),
            reasoning_effort: None,
            account_id: None,
        },
        messages: vec![
            ChatMessage {
                role: "user".to_owned(),
                content: "take a screenshot".to_owned(),
                images: Vec::new(),
                tool_calls: Vec::new(),
                tool_call_id: None,
            },
            ChatMessage {
                role: "assistant".to_owned(),
                content: String::new(),
                images: Vec::new(),
                tool_calls: vec![ToolCall {
                    id: "call_img_1".to_owned(),
                    name: "code_exec".to_owned(),
                    arguments: r#"{"code":"snap()"}"#.to_owned(),
                }],
                tool_call_id: None,
            },
            ChatMessage {
                role: "tool".to_owned(),
                content: r#"{"ok":true,"summary":"captured"}"#.to_owned(),
                images: vec![ImageAttachment {
                    id: "img_1".to_owned(),
                    name: "shot.img".to_owned(),
                    mime_type: mime_type.to_owned(),
                    size_bytes,
                    data_base64: data_base64.to_owned(),
                }],
                tool_calls: Vec::new(),
                tool_call_id: Some("call_img_1".to_owned()),
            },
        ],
        tools: Vec::new(),
        stream_session_id: None,
        headers: Default::default(),
    }
}

fn parsed_body(raw: Option<&str>) -> Value {
    serde_json::from_str(raw.unwrap_or_default()).unwrap_or(Value::Null)
}

#[test]
fn anthropic_emits_nested_tool_result_image_blocks_and_normalizes_jpg() {
    let req = sample_request("anthropic", "claude-sonnet-4-5", "image/jpg", 160, JPEG_1X1_B64);
    let built = anthropic::build_request(&req);
    let body = parsed_body(built.body.as_deref());
    let tool_block = &body["messages"][2]["content"][0];
    assert_eq!(tool_block["type"], json!("tool_result"));
    assert_eq!(tool_block["tool_use_id"], json!("call_img_1"));
    let parts = tool_block["content"].as_array().expect("content array");
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0]["type"], json!("text"));
    assert_eq!(parts[0]["text"], json!(r#"{"ok":true,"summary":"captured"}"#));
    assert_eq!(parts[1]["type"], json!("image"));
    assert_eq!(parts[1]["source"]["type"], json!("base64"));
    assert_eq!(parts[1]["source"]["media_type"], json!("image/jpeg"));
    assert_eq!(parts[1]["source"]["data"], json!(JPEG_1X1_B64));
}

#[test]
fn openai_keeps_tool_role_text_only_with_omission_note_and_zero_image_url() {
    let req = sample_request("openai", "gpt-4o", "image/png", 68, PNG_1X1_B64);
    let built = openai::build_request(&req);
    let raw = built.body.as_deref().unwrap_or_default();
    assert!(!raw.contains("image_url"));
    assert!(!raw.contains(PNG_1X1_B64));
    let body = parsed_body(Some(raw));
    let tool_msg = &body["messages"][2];
    assert_eq!(tool_msg["role"], json!("tool"));
    let content = tool_msg["content"].as_str().expect("string content");
    assert!(content.contains(r#"{"ok":true,"summary":"captured"}"#));
    assert!(content.contains("omitted"));
}

#[test]
fn gemini_keeps_function_response_text_only_with_omission_note() {
    let req = sample_request("gemini", "gemini-2.5-pro", "image/png", 68, PNG_1X1_B64);
    let built = gemini::build_request(&req);
    let raw = built.body.as_deref().unwrap_or_default();
    assert!(!raw.contains("inlineData"));
    assert!(!raw.contains(PNG_1X1_B64));
    let body = parsed_body(Some(raw));
    let parts = body["contents"][2]["parts"].as_array().expect("parts array");
    assert_eq!(parts.len(), 1);
    let resp = &parts[0]["functionResponse"];
    assert_eq!(resp["name"], json!("code_exec"));
    let content = resp["response"]["content"].as_str().expect("string content");
    assert!(content.contains(r#"{"ok":true,"summary":"captured"}"#));
    assert!(content.contains("omitted"));
}
