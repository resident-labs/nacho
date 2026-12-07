use std::collections::BTreeMap;

use nacho_contracts::http::{
    HttpRequest, HttpResponse, HttpStreamReq, SseDeltaExtractor, SseMatchClause,
};
use nacho_contracts::llm::{
    ChatMessage, CompleteReq, CompleteRes, ReasoningEffort, TokenUsage, ToolCall, ToolDef,
};
use serde_json::{Map, Value, json};

use crate::anthropic_cache;
use crate::fault::Fault;
use crate::multimodal::{self, MessagePart};
use crate::sse;
use crate::transport::Transport;

pub const PROVIDER: &str = "anthropic";
pub const DEFAULT_BASE_URL: &str = "https://api.anthropic.com/v1";
pub const API_VERSION: &str = "2023-06-01";
const PATH: &str = "/messages";
const DEFAULT_MAX_TOKENS: u32 = 4096;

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
        protocol: PROVIDER.to_owned(),
        delta_extractor: Some(SseDeltaExtractor::Pointer {
            matches: vec![
                SseMatchClause {
                    pointer: "/type".to_owned(),
                    equals: "content_block_delta".to_owned(),
                },
                SseMatchClause {
                    pointer: "/delta/type".to_owned(),
                    equals: "text_delta".to_owned(),
                },
            ],
            pointer: "/delta/text".to_owned(),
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
    headers.insert("anthropic-version".to_owned(), API_VERSION.to_owned());
    if let Some(api_key) = &request.config.api_key {
        headers.insert("x-api-key".to_owned(), api_key.clone());
    }
    headers.extend(request.headers.clone());
    headers
}

fn body(request: &CompleteReq) -> Value {
    let mut body = Map::new();
    body.insert("model".to_owned(), Value::from(request.config.model.clone()));
    let mut max_tokens = request.config.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS);
    if let Some(effort) = request.config.reasoning_effort {
        apply_thinking(&mut body, effort, &mut max_tokens);
    }
    body.insert("max_tokens".to_owned(), Value::from(max_tokens));
    if let Some(system) = system_text(request) {
        body.insert("system".to_owned(), anthropic_cache::cached_system(&system));
    }
    let mut built_messages = messages(&request.messages);
    anthropic_cache::mark_last_message_block(&mut built_messages);
    body.insert("messages".to_owned(), Value::Array(built_messages));
    if !request.tools.is_empty() {
        let mut tools: Vec<Value> = request.tools.iter().map(tool).collect();
        anthropic_cache::mark_last_tool(&mut tools);
        body.insert("tools".to_owned(), Value::Array(tools));
    }
    if request.stream_session_id.is_some() {
        body.insert("stream".to_owned(), Value::Bool(true));
    }
    Value::Object(body)
}

fn apply_thinking(body: &mut Map<String, Value>, effort: ReasoningEffort, max_tokens: &mut u32) {
    let budget = match effort {
        ReasoningEffort::Off => {
            body.insert("thinking".to_owned(), json!({ "type": "disabled" }));
            return;
        }
        ReasoningEffort::Low => 2048_u32,
        ReasoningEffort::Medium => 8192_u32,
        ReasoningEffort::High => 16384_u32,
        ReasoningEffort::Extra => 32768_u32,
    };
    *max_tokens = (*max_tokens).max(budget + DEFAULT_MAX_TOKENS);
    body.insert(
        "thinking".to_owned(),
        json!({ "type": "enabled", "budget_tokens": budget }),
    );
}

fn system_text(request: &CompleteReq) -> Option<String> {
    let parts: Vec<String> = request
        .messages
        .iter()
        .filter(|message| message.role == "system")
        .map(|message| message.content.trim().to_owned())
        .filter(|content| !content.is_empty())
        .collect();
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

fn messages(messages: &[ChatMessage]) -> Vec<Value> {
    let mut output = Vec::new();
    for message in messages {
        match message.role.as_str() {
            "system" => continue,
            "assistant" => merge(&mut output, "assistant", assistant_blocks(message)),
            "tool" => merge(&mut output, "user", tool_blocks(message)),
            _ => merge(&mut output, "user", user_blocks(message)),
        }
    }
    output
}

fn user_blocks(message: &ChatMessage) -> Vec<Value> {
    if message.images.is_empty() {
        return vec![json!({ "type": "text", "text": message.content })];
    }
    multimodal::parts(message)
        .into_iter()
        .map(|part| match part {
            MessagePart::Text(text) => json!({ "type": "text", "text": text }),
            MessagePart::Image(img) => json!({
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": img.mime_type,
                    "data": img.data_base64
                }
            }),
        })
        .collect()
}

fn assistant_blocks(message: &ChatMessage) -> Vec<Value> {
    let mut blocks = Vec::new();
    if !message.content.is_empty() {
        blocks.push(json!({ "type": "text", "text": message.content }));
    }
    for call in &message.tool_calls {
        blocks.push(tool_use(call));
    }
    if blocks.is_empty() {
        blocks.push(json!({ "type": "text", "text": "" }));
    }
    blocks
}

fn tool_blocks(message: &ChatMessage) -> Vec<Value> {
    if message.images.is_empty() {
        return vec![json!({
            "type": "tool_result",
            "tool_use_id": message.tool_call_id.clone().unwrap_or_default(),
            "content": message.content
        })];
    }
    let mut content = Vec::new();
    if !message.content.is_empty() {
        content.push(json!({ "type": "text", "text": message.content }));
    }
    for image in &message.images {
        content.push(json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": image.mime_type,
                "data": image.data_base64
            }
        }));
    }
    vec![json!({
        "type": "tool_result",
        "tool_use_id": message.tool_call_id.clone().unwrap_or_default(),
        "content": content
    })]
}

fn tool_use(call: &ToolCall) -> Value {
    json!({
        "type": "tool_use",
        "id": call.id,
        "name": call.name,
        "input": arguments(&call.arguments)
    })
}

fn arguments(raw: &str) -> Value {
    serde_json::from_str(raw).unwrap_or_else(|_| json!({}))
}

fn merge(output: &mut Vec<Value>, role: &str, blocks: Vec<Value>) {
    if let Some(last) = output.last_mut() {
        let same_role = last.get("role").and_then(Value::as_str) == Some(role);
        if same_role
            && let Some(content) = last.get_mut("content").and_then(Value::as_array_mut)
        {
            content.extend(blocks);
            return;
        }
    }
    output.push(json!({ "role": role, "content": blocks }));
}

fn tool(tool: &ToolDef) -> Value {
    json!({
        "name": tool.name,
        "description": tool.description,
        "input_schema": tool.parameters
    })
}

pub fn parse_response(raw: &str) -> Result<CompleteRes, Fault> {
    let value: Value = serde_json::from_str(raw)?;
    let blocks = value
        .get("content")
        .and_then(Value::as_array)
        .ok_or_else(|| Fault::new("provider_response", "response contains no content"))?;
    Ok(CompleteRes {
        content: text(blocks),
        tool_calls: tool_calls(blocks),
        finish_reason: value
            .get("stop_reason")
            .and_then(Value::as_str)
            .unwrap_or("stop")
            .to_owned(),
        usage: usage(&value),
    })
}

fn text(blocks: &[Value]) -> String {
    blocks
        .iter()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|block| block.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("")
}

fn tool_calls(blocks: &[Value]) -> Vec<ToolCall> {
    blocks
        .iter()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("tool_use"))
        .filter_map(parse_call)
        .collect()
}

fn parse_call(block: &Value) -> Option<ToolCall> {
    Some(ToolCall {
        id: block.get("id").and_then(Value::as_str)?.to_owned(),
        name: block.get("name").and_then(Value::as_str)?.to_owned(),
        arguments: block
            .get("input")
            .map(Value::to_string)
            .unwrap_or_else(|| "{}".to_owned()),
    })
}

fn usage(value: &Value) -> Option<TokenUsage> {
    let usage = value.get("usage")?;
    let input = tokens(usage.get("input_tokens"));
    let cache_read = tokens(usage.get("cache_read_input_tokens"));
    let cache_write = tokens(usage.get("cache_creation_input_tokens"));
    Some(TokenUsage {
        prompt_tokens: input.saturating_add(cache_read).saturating_add(cache_write),
        completion_tokens: tokens(usage.get("output_tokens")),
        cache_read,
        cache_write,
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
    blocks: BTreeMap<u64, StreamBlock>,
    finish_reason: Option<String>,
    input_tokens: Option<u32>,
    output_tokens: Option<u32>,
    cache_read: Option<u32>,
    cache_write: Option<u32>,
}

#[derive(Default)]
struct StreamBlock {
    id: String,
    name: String,
    arguments: String,
}

impl StreamState {
    fn finish(self) -> CompleteRes {
        let has_usage = self.input_tokens.is_some()
            || self.output_tokens.is_some()
            || self.cache_read.is_some()
            || self.cache_write.is_some();
        let usage = has_usage.then(|| {
            let cache_read = self.cache_read.unwrap_or(0);
            let cache_write = self.cache_write.unwrap_or(0);
            let prompt_tokens = self
                .input_tokens
                .unwrap_or(0)
                .saturating_add(cache_read)
                .saturating_add(cache_write);
            TokenUsage {
                prompt_tokens,
                completion_tokens: self.output_tokens.unwrap_or(0),
                cache_read,
                cache_write,
            }
        });
        CompleteRes {
            content: self.content,
            tool_calls: self.blocks.into_values().map(tool_call).collect(),
            finish_reason: self.finish_reason.unwrap_or_else(|| "stop".to_owned()),
            usage,
        }
    }
}

fn tool_call(block: StreamBlock) -> ToolCall {
    ToolCall {
        id: block.id,
        name: block.name,
        arguments: block.arguments,
    }
}

fn count(value: Option<&Value>) -> Option<u32> {
    value
        .and_then(Value::as_u64)
        .and_then(|tokens| u32::try_from(tokens).ok())
}

pub fn parse_stream(body: &str) -> Result<CompleteRes, Fault> {
    let mut state = StreamState::default();
    for data in sse::iter_sse_data(body) {
        let event: Value = serde_json::from_str(data)?;
        apply_event(&mut state, &event);
    }
    Ok(state.finish())
}

fn apply_event(state: &mut StreamState, event: &Value) {
    match event.get("type").and_then(Value::as_str).unwrap_or_default() {
        "message_start" => start_message(state, event),
        "content_block_start" => start_block(state, event),
        "content_block_delta" => block_delta(state, event),
        "message_delta" => message_delta(state, event),
        _ => {}
    }
}

fn start_message(state: &mut StreamState, event: &Value) {
    state.input_tokens = count(event.pointer("/message/usage/input_tokens"));
    state.cache_read = count(event.pointer("/message/usage/cache_read_input_tokens"));
    state.cache_write = count(event.pointer("/message/usage/cache_creation_input_tokens"));
}

fn start_block(state: &mut StreamState, event: &Value) {
    let Some(block) = event.get("content_block") else {
        return;
    };
    if block.get("type").and_then(Value::as_str) != Some("tool_use") {
        return;
    }
    let index = event.get("index").and_then(Value::as_u64).unwrap_or(0);
    let entry = state.blocks.entry(index).or_default();
    entry.id = block
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    entry.name = block
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
}

fn block_delta(state: &mut StreamState, event: &Value) {
    let Some(delta) = event.get("delta") else {
        return;
    };
    match delta.get("type").and_then(Value::as_str) {
        Some("text_delta") => append_text(state, delta),
        Some("input_json_delta") => append_json(state, event, delta),
        _ => {}
    }
}

fn append_text(state: &mut StreamState, delta: &Value) {
    if let Some(text) = delta.get("text").and_then(Value::as_str) {
        state.content.push_str(text);
    }
}

fn append_json(state: &mut StreamState, event: &Value, delta: &Value) {
    let index = event.get("index").and_then(Value::as_u64).unwrap_or(0);
    if let Some(partial) = delta.get("partial_json").and_then(Value::as_str) {
        state
            .blocks
            .entry(index)
            .or_default()
            .arguments
            .push_str(partial);
    }
}

fn message_delta(state: &mut StreamState, event: &Value) {
    if let Some(reason) = event.pointer("/delta/stop_reason").and_then(Value::as_str) {
        state.finish_reason = Some(reason.to_owned());
    }
    if let Some(output) = count(event.pointer("/usage/output_tokens")) {
        state.output_tokens = Some(output);
    }
    if let Some(read) = count(event.pointer("/usage/cache_read_input_tokens")) {
        state.cache_read = Some(read);
    }
    if let Some(write) = count(event.pointer("/usage/cache_creation_input_tokens")) {
        state.cache_write = Some(write);
    }
}

#[cfg(test)]
mod tests {
    use nacho_contracts::llm::{
        ChatMessage, CompleteReq, ImageAttachment, ModelConfig, ToolCall, ToolDef,
    };
    use serde_json::{Value, json};

    use super::{build_request, parse_response};

    fn request(max_tokens: Option<u32>) -> CompleteReq {
        CompleteReq {
            config: ModelConfig {
                provider: "anthropic".to_owned(),
                model: "claude-sonnet-4-5".to_owned(),
                base_url: None,
                api_key: Some("sk-ant-test".to_owned()),
                max_tokens,
                reasoning_effort: None,
                account_id: None,
            },
            messages: vec![
                ChatMessage {
                    role: "system".to_owned(),
                    content: "be terse".to_owned(),
                    images: Vec::new(),
                    tool_calls: Vec::new(),
                    tool_call_id: None,
                },
                ChatMessage {
                    role: "user".to_owned(),
                    content: "hello".to_owned(),
                    images: Vec::new(),
                    tool_calls: Vec::new(),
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
    fn builds_messages_request_with_system_and_tools() {
        let request = request(None);
        let built = build_request(&request);
        assert_eq!(built.method, "POST");
        assert_eq!(built.url, "https://api.anthropic.com/v1/messages");
        assert_eq!(
            built.headers.get("anthropic-version").map(String::as_str),
            Some("2023-06-01")
        );
        assert_eq!(
            built.headers.get("x-api-key").map(String::as_str),
            Some("sk-ant-test")
        );
        let body = body(built.body.as_deref().unwrap_or_default());
        assert_eq!(body["model"], json!("claude-sonnet-4-5"));
        assert_eq!(body["max_tokens"], json!(4096));
        assert_eq!(
            body["system"],
            json!([{
                "type": "text",
                "text": "be terse",
                "cache_control": { "type": "ephemeral" }
            }])
        );
        assert_eq!(body["messages"][0]["role"], json!("user"));
        assert_eq!(body["messages"][0]["content"][0]["type"], json!("text"));
        assert_eq!(body["tools"][0]["name"], json!("code_exec"));
        assert_eq!(body["tools"][0]["input_schema"]["type"], json!("object"));
    }

    #[test]
    fn maps_assistant_tool_use_and_tool_results() {
        let mut request = request(Some(256));
        request.messages.push(ChatMessage {
            role: "assistant".to_owned(),
            content: String::new(),
            images: Vec::new(),
            tool_calls: vec![ToolCall {
                id: "call_1".to_owned(),
                name: "code_exec".to_owned(),
                arguments: "{\"code\":\"ls\"}".to_owned(),
            }],
            tool_call_id: None,
        });
        request.messages.push(ChatMessage {
            role: "tool".to_owned(),
            content: "a.txt".to_owned(),
            images: Vec::new(),
            tool_calls: Vec::new(),
            tool_call_id: Some("call_1".to_owned()),
        });
        let built = build_request(&request);
        let body = body(built.body.as_deref().unwrap_or_default());
        assert_eq!(body["max_tokens"], json!(256));
        assert_eq!(body["messages"][1]["role"], json!("assistant"));
        assert_eq!(body["messages"][1]["content"][0]["type"], json!("tool_use"));
        assert_eq!(body["messages"][1]["content"][0]["input"]["code"], json!("ls"));
        assert_eq!(body["messages"][2]["role"], json!("user"));
        assert_eq!(
            body["messages"][2]["content"][0]["type"],
            json!("tool_result")
        );
        assert_eq!(
            body["messages"][2]["content"][0]["tool_use_id"],
            json!("call_1")
        );
    }

    #[test]
    fn tool_result_with_images_uses_image_blocks_directly() {
        let mut request = request(Some(256));
        request.messages.push(ChatMessage {
            role: "assistant".to_owned(),
            content: String::new(),
            images: Vec::new(),
            tool_calls: vec![ToolCall {
                id: "call_1".to_owned(),
                name: "code_exec".to_owned(),
                arguments: "{\"code\":\"ls\"}".to_owned(),
            }],
            tool_call_id: None,
        });
        request.messages.push(ChatMessage {
            role: "tool".to_owned(),
            content: "[Image: shot ref=img-1]".to_owned(),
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
        let content = &body["messages"][2]["content"];
        assert_eq!(content[0]["type"], json!("tool_result"));
        assert_eq!(content[0]["tool_use_id"], json!("call_1"));
        assert_eq!(content[0]["content"][0]["type"], json!("text"));
        assert_eq!(
            content[0]["content"][0]["text"],
            json!("[Image: shot ref=img-1]")
        );
        assert_eq!(content[0]["content"][1]["type"], json!("image"));
        assert_eq!(
            content[0]["content"][1]["source"]["media_type"],
            json!("image/png")
        );
        assert_eq!(
            content[0]["content"][1]["source"]["data"],
            json!("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8Xw8AAwMCAO+ip1sAAAAASUVORK5CYII=")
        );
    }

    #[test]
    fn parses_text_tool_calls_and_usage() {
        let raw = r#"{"content":[{"type":"text","text":"Hi"},{"type":"text","text":" there"},{"type":"tool_use","id":"toolu_1","name":"code_exec","input":{"code":"ls"}}],"stop_reason":"tool_use","usage":{"input_tokens":12,"cache_read_input_tokens":100,"cache_creation_input_tokens":25,"output_tokens":7}}"#;
        let reply = parse_response(raw).expect("parse reply");
        assert_eq!(reply.content, "Hi there");
        assert_eq!(reply.finish_reason, "tool_use");
        assert_eq!(reply.tool_calls.len(), 1);
        assert_eq!(reply.tool_calls[0].id, "toolu_1");
        assert_eq!(reply.tool_calls[0].name, "code_exec");
        assert_eq!(reply.tool_calls[0].arguments, "{\"code\":\"ls\"}");
        let usage = reply.usage.expect("usage");
        assert_eq!(usage.prompt_tokens, 137);
        assert_eq!(usage.completion_tokens, 7);
        assert_eq!(usage.cache_read, 100);
        assert_eq!(usage.cache_write, 25);
    }

    #[test]
    fn parses_stream_cache_usage() {
        let body = concat!(
            "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":10,\"cache_read_input_tokens\":80,\"cache_creation_input_tokens\":15}}}\n\n",
            "data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":4}}\n\n"
        );
        let reply = super::parse_stream(body).expect("parse stream");
        let usage = reply.usage.expect("usage");
        assert_eq!(usage.prompt_tokens, 105);
        assert_eq!(usage.completion_tokens, 4);
        assert_eq!(usage.cache_read, 80);
        assert_eq!(usage.cache_write, 15);
    }

    #[test]
    fn rejects_response_without_content() {
        let error = parse_response(r#"{"stop_reason":"end_turn"}"#).expect_err("must fail");
        assert_eq!(error.code, "provider_response");
    }
}