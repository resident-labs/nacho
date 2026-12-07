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

pub const PROVIDER: &str = "gemini";
pub const DEFAULT_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";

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
        url: endpoint_stream(request),
        headers: plain.headers,
        body: plain.body,
        session_id: request.stream_session_id.clone().unwrap_or_default(),
        protocol: PROVIDER.to_owned(),
        delta_extractor: Some(SseDeltaExtractor::ArrayConcat {
            array_pointer: "/candidates/0/content/parts".to_owned(),
            text_field: "text".to_owned(),
            skip_true_field: Some("thought".to_owned()),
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
        url: endpoint(request),
        headers: headers(request),
        body: Some(body(request).to_string()),
    }
}

fn endpoint(request: &CompleteReq) -> String {
    format!(
        "{}/models/{}:generateContent{}",
        base_url(&request.config.base_url),
        request.config.model.trim(),
        key_query(&request.config.api_key)
    )
}

fn endpoint_stream(request: &CompleteReq) -> String {
    format!(
        "{}/models/{}:streamGenerateContent{}",
        base_url(&request.config.base_url),
        request.config.model.trim(),
        stream_query(&request.config.api_key)
    )
}

fn base_url(configured: &Option<String>) -> String {
    configured
        .as_deref()
        .unwrap_or(DEFAULT_BASE_URL)
        .trim_end_matches('/')
        .to_owned()
}

fn key_query(api_key: &Option<String>) -> String {
    match api_key.as_deref().map(str::trim) {
        Some(key) if !key.is_empty() => format!("?key={key}"),
        _ => String::new(),
    }
}

fn stream_query(api_key: &Option<String>) -> String {
    match api_key.as_deref().map(str::trim) {
        Some(key) if !key.is_empty() => format!("?alt=sse&key={key}"),
        _ => "?alt=sse".to_owned(),
    }
}

fn headers(request: &CompleteReq) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    headers.insert("Content-Type".to_owned(), "application/json".to_owned());
    if let Some(key) = request
        .config
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        headers.insert("x-goog-api-key".to_owned(), key.to_owned());
    }
    headers.extend(request.headers.clone());
    headers
}

fn body(request: &CompleteReq) -> Value {
    let mut body = Map::new();
    if let Some(system) = system_text(&request.messages) {
        body.insert(
            "systemInstruction".to_owned(),
            json!({ "parts": [{ "text": system }] }),
        );
    }
    body.insert(
        "contents".to_owned(),
        Value::Array(contents(&request.messages)),
    );
    if !request.tools.is_empty() {
        body.insert(
            "tools".to_owned(),
            json!([{ "functionDeclarations": declarations(&request.tools) }]),
        );
    }
    let mut gen_cfg = Map::new();
    if let Some(max_tokens) = request.config.max_tokens {
        gen_cfg.insert("maxOutputTokens".to_owned(), Value::from(max_tokens));
    }
    if let Some(effort) = request.config.reasoning_effort {
        gen_cfg.insert(
            "thinkingConfig".to_owned(),
            json!({ "thinkingBudget": thinking_budget(effort) }),
        );
    }
    if !gen_cfg.is_empty() {
        body.insert("generationConfig".to_owned(), Value::Object(gen_cfg));
    }
    Value::Object(body)
}

fn thinking_budget(effort: ReasoningEffort) -> u32 {
    match effort {
        ReasoningEffort::Off => 0,
        ReasoningEffort::Low => 1024,
        ReasoningEffort::Medium => 8192,
        ReasoningEffort::High => 16384,
        ReasoningEffort::Extra => 24576,
    }
}

fn system_text(messages: &[ChatMessage]) -> Option<String> {
    let parts: Vec<String> = messages
        .iter()
        .filter(|message| message.role == "system")
        .map(|message| message.content.trim().to_owned())
        .filter(|content| !content.is_empty())
        .collect();
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

fn contents(messages: &[ChatMessage]) -> Vec<Value> {
    let mut output = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        let (role, parts) = match message.role.as_str() {
            "system" => continue,
            "assistant" => ("model", assistant_parts(message)),
            "tool" => ("user", tool_parts(message, messages, index)),
            _ => ("user", user_parts(message)),
        };
        merge(&mut output, role, parts);
    }
    output
}

fn user_parts(message: &ChatMessage) -> Vec<Value> {
    if message.images.is_empty() {
        return vec![json!({ "text": message.content })];
    }
    multimodal::parts(message)
        .into_iter()
        .map(|part| match part {
            MessagePart::Text(text) => json!({ "text": text }),
            MessagePart::Image(img) => json!({
                "inlineData": {
                    "mimeType": img.mime_type,
                    "data": img.data_base64
                }
            }),
        })
        .collect()
}

fn assistant_parts(message: &ChatMessage) -> Vec<Value> {
    let mut parts = Vec::new();
    if !message.content.is_empty() {
        parts.push(json!({ "text": message.content }));
    }
    for call in &message.tool_calls {
        parts.push(function_call(call));
    }
    if parts.is_empty() {
        parts.push(json!({ "text": "" }));
    }
    parts
}

fn tool_parts(message: &ChatMessage, messages: &[ChatMessage], index: usize) -> Vec<Value> {
    let name = tool_name(messages, index, message.tool_call_id.as_deref());
    let content = multimodal::tool_result_text(message);
    vec![json!({
        "functionResponse": {
            "name": name,
            "response": { "content": content }
        }
    })]
}

fn tool_name(messages: &[ChatMessage], index: usize, call_id: Option<&str>) -> String {
    let call_id = call_id.unwrap_or_default();
    messages[..index]
        .iter()
        .rev()
        .flat_map(|message| message.tool_calls.iter())
        .find(|call| call.id == call_id)
        .map(|call| call.name.clone())
        .unwrap_or_else(|| call_id.to_owned())
}

fn function_call(call: &ToolCall) -> Value {
    json!({
        "functionCall": {
            "name": call.name,
            "args": arguments(&call.arguments)
        }
    })
}

fn arguments(raw: &str) -> Value {
    serde_json::from_str(raw).unwrap_or_else(|_| json!({}))
}

fn merge(output: &mut Vec<Value>, role: &str, parts: Vec<Value>) {
    if let Some(last) = output.last_mut() {
        let same_role = last.get("role").and_then(Value::as_str) == Some(role);
        if same_role
            && let Some(existing) = last.get_mut("parts").and_then(Value::as_array_mut)
        {
            existing.extend(parts);
            return;
        }
    }
    output.push(json!({ "role": role, "parts": parts }));
}

fn declarations(tools: &[ToolDef]) -> Vec<Value> {
    tools
        .iter()
        .map(|tool| {
            json!({
                "name": tool.name,
                "description": tool.description,
                "parameters": tool.parameters
            })
        })
        .collect()
}

pub fn parse_response(raw: &str) -> Result<CompleteRes, Fault> {
    let value: Value = serde_json::from_str(raw)?;
    let candidate = value
        .get("candidates")
        .and_then(Value::as_array)
        .and_then(|candidates| candidates.first())
        .ok_or_else(|| Fault::new("provider_response", "response contains no candidates"))?;
    let parts = candidate
        .get("content")
        .and_then(|content| content.get("parts"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok(CompleteRes {
        content: text(&parts),
        tool_calls: tool_calls(&parts),
        finish_reason: candidate
            .get("finishReason")
            .and_then(Value::as_str)
            .unwrap_or("stop")
            .to_owned(),
        usage: usage(&value),
    })
}

fn is_thought(part: &Value) -> bool {
    part.get("thought").and_then(Value::as_bool) == Some(true)
}

fn text(parts: &[Value]) -> String {
    parts
        .iter()
        .filter(|part| !is_thought(part))
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("")
}

fn tool_calls(parts: &[Value]) -> Vec<ToolCall> {
    parts
        .iter()
        .enumerate()
        .filter_map(|(index, part)| parse_call(index, part))
        .collect()
}

fn parse_call(index: usize, part: &Value) -> Option<ToolCall> {
    let call = part.get("functionCall")?;
    Some(ToolCall {
        id: format!("call_{index}"),
        name: call.get("name").and_then(Value::as_str)?.to_owned(),
        arguments: call
            .get("args")
            .map(Value::to_string)
            .unwrap_or_else(|| "{}".to_owned()),
    })
}

fn usage(value: &Value) -> Option<TokenUsage> {
    let usage = value.get("usageMetadata")?;
    Some(TokenUsage {
        prompt_tokens: tokens(usage.get("promptTokenCount")),
        completion_tokens: tokens(usage.get("candidatesTokenCount")),
        cache_read: tokens(usage.get("cachedContentTokenCount")),
        cache_write: 0,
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
    tool_calls: Vec<ToolCall>,
    finish_reason: Option<String>,
    usage: Option<TokenUsage>,
}

impl StreamState {
    fn finish(self) -> CompleteRes {
        CompleteRes {
            content: self.content,
            tool_calls: self.tool_calls,
            finish_reason: self.finish_reason.unwrap_or_else(|| "stop".to_owned()),
            usage: self.usage,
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
    let candidate = chunk
        .get("candidates")
        .and_then(Value::as_array)
        .and_then(|candidates| candidates.first());
    if let Some(candidate) = candidate {
        append_parts(state, candidate);
    }
    if let Some(reason) = candidate
        .and_then(|candidate| candidate.get("finishReason"))
        .and_then(Value::as_str)
    {
        state.finish_reason = Some(reason.to_owned());
    }
    if let Some(parsed) = usage(chunk) {
        state.usage = Some(parsed);
    }
}

fn append_parts(state: &mut StreamState, candidate: &Value) {
    let parts = candidate
        .get("content")
        .and_then(|content| content.get("parts"))
        .and_then(Value::as_array);
    let Some(parts) = parts else {
        return;
    };
    for part in parts {
        if !is_thought(part)
            && let Some(text) = part.get("text").and_then(Value::as_str)
        {
            state.content.push_str(text);
        }
        let index = state.tool_calls.len();
        if let Some(call) = parse_call(index, part) {
            state.tool_calls.push(call);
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

    fn request(max_tokens: Option<u32>) -> CompleteReq {
        CompleteReq {
            config: ModelConfig {
                provider: "gemini".to_owned(),
                model: "gemini-2.5-pro".to_owned(),
                base_url: None,
                api_key: Some("gm-test".to_owned()),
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
    fn builds_generate_content_request_with_key() {
        let request = request(None);
        let built = build_request(&request);
        assert_eq!(built.method, "POST");
        assert_eq!(
            built.url,
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-pro:generateContent?key=gm-test"
        );
        let body = body(built.body.as_deref().unwrap_or_default());
        assert_eq!(body["systemInstruction"]["parts"][0]["text"], json!("be terse"));
        assert_eq!(body["contents"][0]["role"], json!("user"));
        assert_eq!(body["contents"][0]["parts"][0]["text"], json!("hello"));
        assert_eq!(
            body["tools"][0]["functionDeclarations"][0]["name"],
            json!("code_exec")
        );
        assert!(body.get("generationConfig").is_none());
    }

    #[test]
    fn maps_assistant_function_calls_and_tool_responses() {
        let mut request = request(Some(128));
        request.messages.push(ChatMessage {
            role: "assistant".to_owned(),
            content: String::new(),
            images: Vec::new(),
            tool_calls: vec![ToolCall {
                id: "call_2".to_owned(),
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
            tool_call_id: Some("call_2".to_owned()),
        });
        let built = build_request(&request);
        let body = body(built.body.as_deref().unwrap_or_default());
        assert_eq!(body["generationConfig"]["maxOutputTokens"], json!(128));
        assert_eq!(body["contents"][1]["role"], json!("model"));
        assert_eq!(
            body["contents"][1]["parts"][0]["functionCall"]["name"],
            json!("code_exec")
        );
        assert_eq!(
            body["contents"][1]["parts"][0]["functionCall"]["args"]["code"],
            json!("ls")
        );
        assert_eq!(body["contents"][2]["role"], json!("user"));
        assert_eq!(
            body["contents"][2]["parts"][0]["functionResponse"]["name"],
            json!("code_exec")
        );
        assert_eq!(
            body["contents"][2]["parts"][0]["functionResponse"]["response"]["content"],
            json!("a.txt")
        );
    }

    #[test]
    fn tool_result_with_images_stays_text_only_with_note() {
        let mut request = request(Some(128));
        request.messages.push(ChatMessage {
            role: "assistant".to_owned(),
            content: String::new(),
            images: Vec::new(),
            tool_calls: vec![ToolCall {
                id: "call_2".to_owned(),
                name: "code_exec".to_owned(),
                arguments: "{\"code\":\"ls\"}".to_owned(),
            }],
            tool_call_id: None,
        });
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
            tool_call_id: Some("call_2".to_owned()),
        });
        let built = build_request(&request);
        let body = body(built.body.as_deref().unwrap_or_default());
        let response = &body["contents"][2]["parts"][0]["functionResponse"]["response"];
        assert_eq!(
            response["content"],
            json!("a.txt\n[image omitted: tool result images are not sent to this model]")
        );
        assert!(response.get("inlineData").is_none());
    }

    #[test]
    fn honors_custom_base_url_without_key() {
        let mut request = request(None);
        request.config.base_url = Some("http://localhost:9000/v1beta/".to_owned());
        request.config.api_key = None;
        let built = build_request(&request);
        assert_eq!(
            built.url,
            "http://localhost:9000/v1beta/models/gemini-2.5-pro:generateContent"
        );
        assert!(!built.headers.contains_key("x-api-key"));
    }

    #[test]
    fn parses_text_function_calls_and_usage() {
        let raw = r#"{"candidates":[{"content":{"parts":[{"text":"Hi"},{"functionCall":{"name":"code_exec","args":{"code":"ls"}}}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":9,"candidatesTokenCount":4,"cachedContentTokenCount":6}}"#;
        let reply = parse_response(raw).expect("parse reply");
        assert_eq!(reply.content, "Hi");
        assert_eq!(reply.finish_reason, "STOP");
        assert_eq!(reply.tool_calls.len(), 1);
        assert_eq!(reply.tool_calls[0].id, "call_1");
        assert_eq!(reply.tool_calls[0].name, "code_exec");
        assert_eq!(reply.tool_calls[0].arguments, "{\"code\":\"ls\"}");
        let usage = reply.usage.expect("usage");
        assert_eq!(usage.prompt_tokens, 9);
        assert_eq!(usage.completion_tokens, 4);
        assert_eq!(usage.cache_read, 6);
        assert_eq!(usage.cache_write, 0);
    }

    #[test]
    fn rejects_response_without_candidates() {
        let error = parse_response("{}").expect_err("must fail");
        assert_eq!(error.code, "provider_response");
    }
}