use std::collections::BTreeMap;

use nacho_contracts::http::{HttpRequest, HttpResponse, HttpStreamReq, SseDeltaExtractor};
use nacho_contracts::llm::{
    ChatMessage, CompleteReq, CompleteRes, ReasoningEffort, TokenUsage, ToolCall, ToolDef,
};
use serde_json::{Map, Value, json};

use crate::fault::Fault;
use crate::multimodal::{self, MessagePart};
use crate::sse;
use crate::transport::Transport;

pub const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";
pub const PROTOCOL: &str = "openai-compatible";
const PATH: &str = "/chat/completions";

pub async fn complete<T: Transport + Sync>(
    transport: &T,
    request: &CompleteReq,
) -> Result<CompleteRes, Fault> {
    if request.stream_session_id.is_some() {
        return complete_stream(transport, request).await;
    }
    let response = transport.request(&build_request(request)).await?;
    check_status(&response)?;
    parse_response(&response.body)
}

async fn complete_stream<T: Transport + Sync>(
    transport: &T,
    request: &CompleteReq,
) -> Result<CompleteRes, Fault> {
    let plain = build_request(request);
    let stream = HttpStreamReq {
        method: plain.method,
        url: plain.url,
        headers: plain.headers,
        body: plain.body,
        session_id: request.stream_session_id.clone().unwrap_or_default(),
        protocol: PROTOCOL.to_owned(),
        delta_extractor: Some(SseDeltaExtractor::Pointer {
            matches: Vec::new(),
            pointer: "/choices/0/delta/content".to_owned(),
        }),
    };
    let response = transport.request_stream(&stream).await?;
    check_status(&response)?;
    if sse::is_sse(&response.body) {
        parse_stream(&response.body)
    } else {
        parse_response(&response.body)
    }
}

fn check_status(response: &HttpResponse) -> Result<(), Fault> {
    if (200..300).contains(&response.status) {
        return Ok(());
    }
    Err(Fault::new(
        format!("http_{}", response.status),
        sse::extract_error_message(response.status, &response.body),
    ))
}

pub fn build_request(request: &CompleteReq) -> HttpRequest {
    HttpRequest {
        method: "POST".to_owned(),
        url: format!("{}{PATH}", base_url(&request.config.base_url)),
        headers: headers(request),
        body: Some(body(request).to_string()),
    }
}

fn base_url(configured: &Option<String>) -> String {
    configured
        .as_deref()
        .unwrap_or(DEFAULT_BASE_URL)
        .trim_end_matches('/')
        .to_owned()
}

fn headers(request: &CompleteReq) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    headers.insert("Content-Type".to_owned(), "application/json".to_owned());
    if let Some(api_key) = &request.config.api_key {
        headers.insert("Authorization".to_owned(), format!("Bearer {api_key}"));
    }
    headers.extend(request.headers.clone());
    headers
}

fn body(request: &CompleteReq) -> Value {
    let mut body = Map::new();
    body.insert("model".to_owned(), Value::from(request.config.model.clone()));
    body.insert(
        "messages".to_owned(),
        Value::Array(request.messages.iter().map(message).collect()),
    );
    if !request.tools.is_empty() {
        body.insert(
            "tools".to_owned(),
            Value::Array(request.tools.iter().map(tool).collect()),
        );
    }
    if let Some(max_tokens) = request.config.max_tokens {
        body.insert("max_tokens".to_owned(), Value::from(max_tokens));
    }
    if let Some(effort) = request.config.reasoning_effort {
        body.insert("reasoning_effort".to_owned(), Value::from(effort_str(effort)));
    }
    if request.stream_session_id.is_some() {
        body.insert("stream".to_owned(), Value::Bool(true));
    }
    Value::Object(body)
}

fn effort_str(effort: ReasoningEffort) -> &'static str {
    match effort {
        ReasoningEffort::Off => "none",
        ReasoningEffort::Low => "low",
        ReasoningEffort::Medium => "medium",
        ReasoningEffort::High => "high",
        ReasoningEffort::Extra => "xhigh",
    }
}

fn message(message: &ChatMessage) -> Value {
    let mut body = Map::new();
    body.insert("role".to_owned(), Value::from(message.role.clone()));
    body.insert("content".to_owned(), message_content(message));
    if !message.tool_calls.is_empty() {
        body.insert(
            "tool_calls".to_owned(),
            Value::Array(message.tool_calls.iter().map(call).collect()),
        );
    }
    if let Some(call_id) = &message.tool_call_id {
        body.insert("tool_call_id".to_owned(), Value::from(call_id.clone()));
    }
    Value::Object(body)
}

fn message_content(message: &ChatMessage) -> Value {
    if message.role == "tool" {
        return Value::from(multimodal::tool_result_text(message));
    }
    if message.images.is_empty() {
        return Value::from(message.content.clone());
    }
    let parts = multimodal::parts(message)
        .into_iter()
        .map(|part| match part {
            MessagePart::Text(text) => json!({ "type": "text", "text": text }),
            MessagePart::Image(img) => json!({
                "type": "image_url",
                "image_url": {
                    "url": format!("data:{};base64,{}", img.mime_type, img.data_base64)
                }
            }),
        })
        .collect();
    Value::Array(parts)
}

fn call(call: &ToolCall) -> Value {
    json!({
        "id": call.id,
        "type": "function",
        "function": { "name": call.name, "arguments": call.arguments }
    })
}

fn tool(tool: &ToolDef) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": tool.name,
            "description": tool.description,
            "parameters": tool.parameters
        }
    })
}

pub fn parse_response(raw: &str) -> Result<CompleteRes, Fault> {
    let value: Value = serde_json::from_str(raw)?;
    let choice = value
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .ok_or_else(|| Fault::new("provider_response", "response contains no choices"))?;
    Ok(CompleteRes {
        content: content(choice),
        tool_calls: tool_calls(choice),
        finish_reason: choice
            .get("finish_reason")
            .and_then(Value::as_str)
            .unwrap_or("stop")
            .to_owned(),
        usage: usage(&value),
    })
}

fn content(choice: &Value) -> String {
    choice
        .get("message")
        .and_then(|message| message.get("content"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn tool_calls(choice: &Value) -> Vec<ToolCall> {
    choice
        .get("message")
        .and_then(|message| message.get("tool_calls"))
        .and_then(Value::as_array)
        .map(|calls| calls.iter().filter_map(parse_call).collect())
        .unwrap_or_default()
}

fn parse_call(call: &Value) -> Option<ToolCall> {
    let function = call.get("function")?;
    Some(ToolCall {
        id: call.get("id").and_then(Value::as_str).unwrap_or_default().to_owned(),
        name: function.get("name").and_then(Value::as_str)?.to_owned(),
        arguments: function
            .get("arguments")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
    })
}

fn usage(value: &Value) -> Option<TokenUsage> {
    let usage = value.get("usage")?;
    let cache_read = usage
        .pointer("/prompt_tokens_details/cached_tokens")
        .or_else(|| usage.get("prompt_cache_hit_tokens"));
    let cache_write = usage.pointer("/prompt_tokens_details/cache_write_tokens");
    Some(TokenUsage {
        prompt_tokens: tokens(usage.get("prompt_tokens")),
        completion_tokens: tokens(usage.get("completion_tokens")),
        cache_read: tokens(cache_read),
        cache_write: tokens(cache_write),
    })
}

fn tokens(value: Option<&Value>) -> u32 {
    value
        .and_then(Value::as_u64)
        .and_then(|count| u32::try_from(count).ok())
        .unwrap_or(0)
}

#[derive(Default)]
struct StreamState {
    content: String,
    calls: BTreeMap<u64, StreamCall>,
    finish_reason: Option<String>,
    usage: Option<TokenUsage>,
}

#[derive(Default)]
struct StreamCall {
    id: String,
    name: String,
    arguments: String,
}

impl StreamState {
    fn finish(self) -> CompleteRes {
        CompleteRes {
            content: self.content,
            tool_calls: self
                .calls
                .into_iter()
                .map(|(index, call)| call.into_tool_call(index))
                .collect(),
            finish_reason: self.finish_reason.unwrap_or_else(|| "stop".to_owned()),
            usage: self.usage,
        }
    }
}

impl StreamCall {
    fn into_tool_call(self, index: u64) -> ToolCall {
        let id = if self.id.is_empty() {
            format!("call_{index}")
        } else {
            self.id
        };
        ToolCall {
            id,
            name: self.name,
            arguments: self.arguments,
        }
    }
}

pub fn parse_stream(body: &str) -> Result<CompleteRes, Fault> {
    let mut state = StreamState::default();
    for data in sse::iter_sse_data(body) {
        let chunk: Value = serde_json::from_str(data)?;
        apply_chunk(&mut state, &chunk);
    }
    Ok(state.finish())
}

fn apply_chunk(state: &mut StreamState, chunk: &Value) {
    let choice = chunk
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first());
    if let Some(choice) = choice {
        if let Some(delta) = choice.get("delta") {
            append_text(state, delta);
            append_calls(state, delta);
        }
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
            state.finish_reason = Some(reason.to_owned());
        }
    }
    if let Some(parsed) = usage(chunk) {
        state.usage = Some(parsed);
    }
}

fn append_text(state: &mut StreamState, delta: &Value) {
    if let Some(text) = delta.get("content").and_then(Value::as_str) {
        state.content.push_str(text);
    }
}

fn append_calls(state: &mut StreamState, delta: &Value) {
    let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) else {
        return;
    };
    for call in calls {
        let index = call.get("index").and_then(Value::as_u64).unwrap_or(0);
        let entry = state.calls.entry(index).or_default();
        if let Some(id) = call.get("id").and_then(Value::as_str) {
            entry.id = id.to_owned();
        }
        let Some(function) = call.get("function") else {
            continue;
        };
        if let Some(name) = function.get("name").and_then(Value::as_str) {
            entry.name = name.to_owned();
        }
        if let Some(arguments) = function.get("arguments").and_then(Value::as_str) {
            entry.arguments.push_str(arguments);
        }
    }
}

#[cfg(test)]
mod tests {
    use nacho_contracts::llm::{
        ChatMessage, CompleteReq, ImageAttachment, ModelConfig, ToolCall, ToolDef,
    };
    use serde_json::{Value, json};

    use super::{build_request, parse_response};

    fn request() -> CompleteReq {
        CompleteReq {
            config: ModelConfig {
                provider: "openai".to_owned(),
                model: "gpt-5".to_owned(),
                base_url: None,
                api_key: Some("sk-test".to_owned()),
                max_tokens: None,
                reasoning_effort: None,
                account_id: None,
            },
            messages: vec![
                ChatMessage {
                    role: "user".to_owned(),
                    content: "hello".to_owned(),
                    images: Vec::new(),
                    tool_calls: Vec::new(),
                    tool_call_id: None,
                },
                ChatMessage {
                    role: "assistant".to_owned(),
                    content: String::new(),
                    images: Vec::new(),
                    tool_calls: vec![ToolCall {
                        id: "call_1".to_owned(),
                        name: "code_exec".to_owned(),
                        arguments: "{\"code\":\"ls\"}".to_owned(),
                    }],
                    tool_call_id: None,
                },
            ],
            tools: vec![ToolDef {
                name: "code_exec".to_owned(),
                description: "run code".to_owned(),
                parameters: json!({ "type": "object" }),
            }],
            stream_session_id: None,
            headers: Default::default(),
        }
    }

    fn body(raw: &str) -> Value {
        serde_json::from_str(raw).unwrap_or(Value::Null)
    }

    #[test]
    fn tool_message_with_images_stays_text_only() {
        let mut request = request();
        request.messages.push(ChatMessage {
            role: "tool".to_owned(),
            content: "a.txt".to_owned(),
            images: vec![ImageAttachment {
                id: "img-1".to_owned(),
                name: "shot.png".to_owned(),
                mime_type: "image/png".to_owned(),
                size_bytes: 68,
                data_base64: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8Xw8AAwMCAO+ip1sAAAAASUVORK5CYII="
                    .to_owned(),
            }],
            tool_calls: Vec::new(),
            tool_call_id: Some("call_1".to_owned()),
        });
        let built = build_request(&request);
        let body = body(built.body.as_deref().unwrap_or_default());
        let tool_message = &body["messages"][2];
        assert_eq!(tool_message["role"], json!("tool"));
        assert_eq!(tool_message["tool_call_id"], json!("call_1"));
        assert_eq!(
            tool_message["content"],
            json!("a.txt\n[image omitted: tool result images are not sent to this model]")
        );
        assert!(!built.body.as_deref().unwrap_or_default().contains("image_url"));
    }

    #[test]
    fn parses_openai_and_deepseek_cached_token_fields() {
        let openai = r#"{"choices":[{"message":{"content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":120,"completion_tokens":10,"prompt_tokens_details":{"cached_tokens":96,"cache_write_tokens":8}}}"#;
        let usage = parse_response(openai).expect("openai").usage.expect("usage");
        assert_eq!(usage.prompt_tokens, 120);
        assert_eq!(usage.completion_tokens, 10);
        assert_eq!(usage.cache_read, 96);
        assert_eq!(usage.cache_write, 8);

        let deepseek = r#"{"choices":[{"message":{"content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":80,"completion_tokens":5,"prompt_cache_hit_tokens":64}}"#;
        let ds_usage = parse_response(deepseek)
            .expect("deepseek")
            .usage
            .expect("usage");
        assert_eq!(ds_usage.prompt_tokens, 80);
        assert_eq!(ds_usage.cache_read, 64);
        assert_eq!(ds_usage.cache_write, 0);
    }
}