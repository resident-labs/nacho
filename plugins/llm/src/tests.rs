use std::collections::BTreeMap;
use std::sync::Mutex;

use nacho_contracts::http::{HttpRequest, HttpResponse};
use nacho_contracts::llm::CompleteReq;
use nacho_contracts::providers::{KeySource, ProviderPreset, ProviderStateRes};
use nacho_contracts::services;
use serde_json::{Value, json};

use crate::api;
use crate::fault::Fault;
use crate::rt::block_on;
use crate::transport::Transport;

pub(crate) struct FakeTransport {
    requests: Mutex<Vec<HttpRequest>>,
    calls: Mutex<Vec<(String, String)>>,
    direct: Mutex<Vec<CompleteReq>>,
    providers: Mutex<Option<ProviderStateRes>>,
    streams: Mutex<Vec<Value>>,
    stream_available: bool,
    status: u16,
    body: String,
}

impl FakeTransport {
    pub(crate) fn new(status: u16, body: &str) -> Self {
        Self {
            requests: Mutex::new(Vec::new()),
            calls: Mutex::new(Vec::new()),
            direct: Mutex::new(Vec::new()),
            providers: Mutex::new(None),
            streams: Mutex::new(Vec::new()),
            stream_available: true,
            status,
            body: body.to_owned(),
        }
    }

    fn without_stream(mut self) -> Self {
        self.stream_available = false;
        self
    }

    fn with_providers(self, state: ProviderStateRes) -> Self {
        *self
            .providers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(state);
        self
    }

    fn sent(&self) -> Vec<HttpRequest> {
        self.requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub(crate) fn streamed(&self) -> Vec<Value> {
        self.streams
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn calls(&self) -> Vec<(String, String)> {
        self.calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn direct(&self) -> Vec<CompleteReq> {
        self.direct
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl Transport for FakeTransport {
    async fn request(&self, request: &HttpRequest) -> Result<HttpResponse, Fault> {
        self.requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(request.clone());
        Ok(HttpResponse {
            status: self.status,
            headers: BTreeMap::new(),
            body: self.body.clone(),
        })
    }

    async fn call(&self, service: &str, method: &str, input: &Value) -> Result<Value, Fault> {
        self.calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push((service.to_owned(), method.to_owned()));
        if service == services::HTTP && method == "request_stream" {
            self.streams
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(input.clone());
            if !self.stream_available {
                return Err(Fault::new(
                    "unknown_method",
                    "unsupported http method request_stream",
                ));
            }
            let response = HttpResponse {
                status: self.status,
                headers: BTreeMap::new(),
                body: self.body.clone(),
            };
            return Ok(serde_json::to_value(&response)?);
        }
        if service == services::PROVIDERS && method == "get_state" {
            let state = self
                .providers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            return match state {
                Some(state) => Ok(serde_json::to_value(state)?),
                None => Err(Fault::new("unavailable", "providers unavailable")),
            };
        }
        if method == "complete" {
            let request: CompleteReq = serde_json::from_value(input.clone())?;
            self.direct
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(request);
            return Ok(json!({
                "content": "direct",
                "tool_calls": [],
                "finish_reason": "stop"
            }));
        }
        Err(Fault::new(
            "unknown_call",
            format!("unsupported {service}.{method}"),
        ))
    }
}

pub(crate) fn call(transport: &FakeTransport, body: &Value) -> Value {
    let bytes = serde_json::to_vec(body).expect("encode request");
    block_on(api::handle(transport, "complete", &bytes)).expect("complete succeeds")
}

fn openai_request() -> Value {
    json!({
        "config": {
            "provider": "openai-compatible",
            "model": "gpt-4o-mini",
            "api_key": "sk-test",
            "max_tokens": 64
        },
        "messages": [ { "role": "user", "content": "hello" } ],
        "tools": [
            { "name": "code_exec", "description": "run code", "parameters": { "type": "object" } }
        ]
    })
}

fn mock_request(messages: Value, tools: Value) -> Value {
    json!({
        "config": { "provider": "mock", "model": "mock" },
        "messages": messages,
        "tools": tools
    })
}

fn code_exec_tool() -> Value {
    json!([ { "name": "code_exec", "description": "run code", "parameters": {} } ])
}

#[test]
fn declares_llm_capability() {
    let manifest = crate::manifest();
    assert_eq!(manifest.id, "nacho.llm");
    assert_eq!(manifest.version, "0.1.0");
    assert!(manifest.provides.iter().any(|key| key == "service.llm"));
    assert!(manifest.requires.iter().any(|key| key == "service.http"));
}

#[test]
fn openai_posts_chat_completion_and_parses_reply() {
    let transport = FakeTransport::new(
        200,
        r#"{"choices":[{"message":{"content":"hi"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2}}"#,
    );
    let reply = call(&transport, &openai_request());
    assert_eq!(reply["content"], json!("hi"));
    assert_eq!(reply["finish_reason"], json!("stop"));
    assert_eq!(reply["usage"]["prompt_tokens"], json!(3));
    assert_eq!(reply["usage"]["completion_tokens"], json!(2));
    let sent = transport.sent();
    let request = sent.first().expect("request");
    assert_eq!(request.method, "POST");
    assert_eq!(request.url, "https://api.openai.com/v1/chat/completions");
    assert_eq!(
        request.headers.get("Authorization").map(String::as_str),
        Some("Bearer sk-test")
    );
    assert_eq!(
        request.headers.get("Content-Type").map(String::as_str),
        Some("application/json")
    );
    let body: Value =
        serde_json::from_str(request.body.as_deref().unwrap_or_default()).expect("body");
    assert_eq!(body["model"], json!("gpt-4o-mini"));
    assert_eq!(body["max_tokens"], json!(64));
    assert_eq!(body["messages"][0]["role"], json!("user"));
    assert_eq!(body["messages"][0]["content"], json!("hello"));
    assert_eq!(body["tools"][0]["type"], json!("function"));
    assert_eq!(body["tools"][0]["function"]["name"], json!("code_exec"));
}

#[test]
fn honors_custom_base_url_and_omits_optional_fields() {
    let transport = FakeTransport::new(200, r#"{"choices":[{"message":{"content":"ok"}}]}"#);
    let request = json!({
        "config": {
            "provider": "openai-compatible",
            "model": "m",
            "base_url": "https://gateway.local/v1/"
        },
        "messages": [ { "role": "user", "content": "hi" } ]
    });
    let reply = call(&transport, &request);
    assert_eq!(reply["finish_reason"], json!("stop"));
    let sent = transport.sent();
    let request = sent.first().expect("request");
    assert_eq!(request.url, "https://gateway.local/v1/chat/completions");
    assert!(!request.headers.contains_key("Authorization"));
    let body: Value =
        serde_json::from_str(request.body.as_deref().unwrap_or_default()).expect("body");
    assert!(body.get("tools").is_none());
    assert!(body.get("max_tokens").is_none());
}

#[test]
fn surfaces_provider_http_errors() {
    let transport = FakeTransport::new(429, "rate limited");
    let bytes = serde_json::to_vec(&openai_request()).expect("encode");
    let error = block_on(api::handle(&transport, "complete", &bytes)).expect_err("must fail");
    assert_eq!(error.code, "http_429");
    assert!(error.message.contains("429"));
}

#[test]
fn parses_tool_calls_from_provider() {
    let body = r#"{"choices":[{"message":{"content":null,"tool_calls":[{"id":"call_9","type":"function","function":{"name":"code_exec","arguments":"{\"code\":\"ls\"}"}}]},"finish_reason":"tool_calls"}]}"#;
    let transport = FakeTransport::new(200, body);
    let reply = call(&transport, &openai_request());
    assert_eq!(reply["content"], json!(""));
    assert_eq!(reply["tool_calls"][0]["id"], json!("call_9"));
    assert_eq!(reply["tool_calls"][0]["name"], json!("code_exec"));
    assert_eq!(reply["tool_calls"][0]["arguments"], json!("{\"code\":\"ls\"}"));
    assert_eq!(reply["finish_reason"], json!("tool_calls"));
}

#[test]
fn mock_requests_code_exec_with_default_arguments() {
    let transport = FakeTransport::new(200, "");
    let request = mock_request(
        json!([ { "role": "user", "content": "build it" } ]),
        code_exec_tool(),
    );
    let reply = call(&transport, &request);
    assert_eq!(reply["tool_calls"][0]["id"], json!("call_1"));
    assert_eq!(reply["tool_calls"][0]["name"], json!("code_exec"));
    assert_eq!(reply["finish_reason"], json!("tool_calls"));
    let raw = reply["tool_calls"][0]["arguments"]
        .as_str()
        .unwrap_or_default();
    let arguments: Value = serde_json::from_str(raw).expect("arguments json");
    assert_eq!(arguments["language"], json!("nacho-script"));
    assert_eq!(arguments["backend"], json!("auto"));
    assert!(
        arguments["code"]
            .as_str()
            .unwrap_or_default()
            .contains("Hello from Nacho!")
    );
    assert!(transport.sent().is_empty());
}

#[test]
fn mock_extracts_explicit_arguments() {
    let transport = FakeTransport::new(200, "");
    let request = mock_request(
        json!([ { "role": "user", "content": "mock:exec:{\"code\":\"echo hi\"}" } ]),
        code_exec_tool(),
    );
    let reply = call(&transport, &request);
    assert_eq!(
        reply["tool_calls"][0]["arguments"],
        json!("{\"code\":\"echo hi\"}")
    );
}

#[test]
fn mock_summarizes_tool_output_after_tool_reply() {
    let transport = FakeTransport::new(200, "");
    let request = mock_request(
        json!([
            { "role": "user", "content": "build it" },
            {
                "role": "assistant",
                "content": "",
                "tool_calls": [ { "id": "call_1", "name": "code_exec", "arguments": "{}" } ]
            },
            { "role": "tool", "content": "wrote hello.txt", "tool_call_id": "call_1" }
        ]),
        code_exec_tool(),
    );
    let reply = call(&transport, &request);
    assert_eq!(reply["finish_reason"], json!("stop"));
    assert_eq!(reply["content"], json!("Done. Tool output: wrote hello.txt"));
    assert!(
        reply["tool_calls"]
            .as_array()
            .map(Vec::is_empty)
            .unwrap_or(false)
    );
}

#[test]
fn mock_replies_to_user_when_no_tools_are_passed() {
    let transport = FakeTransport::new(200, "");
    let request = mock_request(json!([ { "role": "user", "content": "hello" } ]), json!([]));
    let reply = call(&transport, &request);
    assert_eq!(reply["finish_reason"], json!("stop"));
    assert_eq!(reply["content"], json!("Mock reply: hello"));
}

#[test]
fn openai_alias_routes_to_openai_compatible() {
    let transport = FakeTransport::new(200, r#"{"choices":[{"message":{"content":"ok"}}]}"#);
    let mut request = openai_request();
    request["config"]["provider"] = json!("deepseek");
    let reply = call(&transport, &request);
    assert_eq!(reply["content"], json!("ok"));
    let sent = transport.sent();
    assert_eq!(
        sent.first().expect("request").url,
        "https://api.openai.com/v1/chat/completions"
    );
}

#[test]
fn rejects_unknown_provider() {
    let transport = FakeTransport::new(200, "");
    let body = json!({
        "config": { "provider": "nope", "model": "m" },
        "messages": []
    });
    let bytes = serde_json::to_vec(&body).expect("encode");
    let error = block_on(api::handle(&transport, "complete", &bytes)).expect_err("must fail");
    assert_eq!(error.code, "unknown_provider");
}
fn acme_state() -> ProviderStateRes {
    ProviderStateRes {
        providers: vec![ProviderPreset {
            id: "acme".to_owned(),
            plugin_id: "nacho.provider.acme".to_owned(),
            service: "service.provider.acme".to_owned(),
            label: "Acme".to_owned(),
            icon: None,
            protocol: "anthropic".to_owned(),
            default_base_url: "https://acme.test/v1".to_owned(),
            requires_key: true,
            env_var: None,
            models: vec!["acme-1".to_owned()],
            key_source: KeySource::Stored,
            base_url_override: None,
            masked_key: None,
            model_reasoning_levels: Default::default(),
            model_vision: Default::default(),
        }],
        active_provider_id: "acme".to_owned(),
        active_model: "acme-1".to_owned(),
        active_account_id: None,
        active_reasoning_effort: None,
        active_reasoning_levels: Vec::new(),
        active_supports_vision: false,
        ready: true,
    }
}

#[test]
fn dispatches_registered_provider_by_id_through_its_protocol() {
    let transport = FakeTransport::new(
        200,
        r#"{"content":[{"type":"text","text":"hi"}],"stop_reason":"end_turn"}"#,
    )
    .with_providers(acme_state());
    let request = json!({
        "config": { "provider": "acme", "model": "acme-1", "api_key": "sk-acme" },
        "messages": [ { "role": "user", "content": "hello" } ]
    });
    let reply = call(&transport, &request);
    assert_eq!(reply["content"], json!("hi"));
    let sent = transport.sent();
    let sent = sent.first().expect("request");
    assert_eq!(sent.url, "https://acme.test/v1/messages");
    assert_eq!(
        sent.headers.get("x-api-key").map(String::as_str),
        Some("sk-acme")
    );
    assert_eq!(
        transport.calls(),
        vec![(services::PROVIDERS.to_owned(), "get_state".to_owned())]
    );
}

#[test]
fn dispatches_unknown_service_provider_directly() {
    let transport = FakeTransport::new(200, "");
    let request = json!({
        "config": { "provider": "service.provider.custom", "model": "m" },
        "messages": [ { "role": "user", "content": "hello" } ]
    });
    let reply = call(&transport, &request);
    assert_eq!(reply["content"], json!("direct"));
    assert_eq!(reply["finish_reason"], json!("stop"));
    assert!(transport.sent().is_empty());
    let direct = transport.direct();
    assert_eq!(direct[0].config.provider, "service.provider.custom");
}

#[test]
fn rejects_unknown_provider_after_registry_lookup() {
    let transport = FakeTransport::new(200, "");
    let request = json!({
        "config": { "provider": "nope", "model": "m" },
        "messages": []
    });
    let bytes = serde_json::to_vec(&request).expect("encode");
    let error = block_on(api::handle(&transport, "complete", &bytes)).expect_err("must fail");
    assert_eq!(error.code, "unknown_provider");
}

fn stream_request(provider: &str, model: &str) -> Value {
    json!({
        "config": { "provider": provider, "model": model, "api_key": "sk-test" },
        "messages": [ { "role": "user", "content": "hello" } ],
        "stream_session_id": "sess-1"
    })
}

fn streamed(transport: &FakeTransport) -> Value {
    transport.streamed().into_iter().next().unwrap_or(Value::Null)
}

pub(crate) fn body_of(value: &Value) -> Value {
    let raw = value.get("body").and_then(Value::as_str).unwrap_or_default();
    serde_json::from_str(raw).unwrap_or(Value::Null)
}

const OPENAI_SSE: &str = r#"data: {"choices":[{"delta":{"content":"Hel"}}]}

data: {"choices":[{"delta":{"content":"lo"}}]}

data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"code_exec","arguments":"{\"code\":"}}]}}]}

data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"ls\"}"}}]},"finish_reason":"tool_calls"}]}

data: {"choices":[],"usage":{"prompt_tokens":5,"completion_tokens":3}}

data: [DONE]
"#;

pub(crate) const ANTHROPIC_SSE: &str = r#"event: message_start
data: {"type":"message_start","message":{"usage":{"input_tokens":11,"output_tokens":1}}}

event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}

data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hi"}}

data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":" there"}}

data: {"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_1","name":"code_exec","input":{}}}

data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"code\":"}}

data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"\"ls\"}"}}

data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":9}}

data: {"type":"message_stop"}
"#;

const GEMINI_SSE: &str = r#"data: {"candidates":[{"content":{"parts":[{"text":"Hel"}]}}]}

data: {"candidates":[{"content":{"parts":[{"text":"lo"},{"functionCall":{"name":"code_exec","args":{"code":"ls"}}}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":7,"candidatesTokenCount":2}}
"#;

#[test]
fn openai_streams_text_and_chunked_tool_arguments() {
    let transport = FakeTransport::new(200, OPENAI_SSE);
    let reply = call(&transport, &stream_request("openai-compatible", "gpt-4o-mini"));
    assert_eq!(reply["content"], json!("Hello"));
    assert_eq!(reply["finish_reason"], json!("tool_calls"));
    assert_eq!(reply["tool_calls"][0]["id"], json!("call_1"));
    assert_eq!(reply["tool_calls"][0]["name"], json!("code_exec"));
    assert_eq!(
        reply["tool_calls"][0]["arguments"],
        json!("{\"code\":\"ls\"}")
    );
    assert_eq!(reply["usage"]["prompt_tokens"], json!(5));
    assert_eq!(reply["usage"]["completion_tokens"], json!(3));
    let streamed = streamed(&transport);
    assert_eq!(streamed["session_id"], json!("sess-1"));
    assert_eq!(streamed["protocol"], json!("openai-compatible"));
    assert_eq!(body_of(&streamed)["stream"], json!(true));
    assert!(transport.sent().is_empty());
}

#[test]
fn openai_stream_falls_back_to_json_payload() {
    let body = r#"{"choices":[{"message":{"content":"plain"},"finish_reason":"stop"}]}"#;
    let transport = FakeTransport::new(200, body);
    let reply = call(&transport, &stream_request("openai-compatible", "m"));
    assert_eq!(reply["content"], json!("plain"));
    assert_eq!(reply["finish_reason"], json!("stop"));
    assert!(transport.sent().is_empty());
}

#[test]
fn openai_stream_falls_back_when_host_lacks_method() {
    let transport = FakeTransport::new(200, OPENAI_SSE).without_stream();
    let reply = call(&transport, &stream_request("openai-compatible", "m"));
    assert_eq!(reply["content"], json!("Hello"));
    let sent = transport.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].url, "https://api.openai.com/v1/chat/completions");
    let body: Value =
        serde_json::from_str(sent[0].body.as_deref().unwrap_or_default()).expect("body");
    assert_eq!(body["stream"], json!(true));
}

#[test]
fn anthropic_streams_text_and_tool_use_input() {
    let transport = FakeTransport::new(200, ANTHROPIC_SSE);
    let reply = call(&transport, &stream_request("anthropic", "claude-sonnet-4-5"));
    assert_eq!(reply["content"], json!("Hi there"));
    assert_eq!(reply["finish_reason"], json!("tool_use"));
    assert_eq!(reply["tool_calls"][0]["id"], json!("toolu_1"));
    assert_eq!(reply["tool_calls"][0]["name"], json!("code_exec"));
    assert_eq!(
        reply["tool_calls"][0]["arguments"],
        json!("{\"code\":\"ls\"}")
    );
    assert_eq!(reply["usage"]["prompt_tokens"], json!(11));
    assert_eq!(reply["usage"]["completion_tokens"], json!(9));
    let streamed = streamed(&transport);
    assert_eq!(streamed["session_id"], json!("sess-1"));
    assert_eq!(streamed["protocol"], json!("anthropic"));
    assert_eq!(body_of(&streamed)["stream"], json!(true));
    assert!(transport.sent().is_empty());
}

#[test]
fn gemini_streams_text_function_calls_and_usage() {
    let transport = FakeTransport::new(200, GEMINI_SSE);
    let reply = call(&transport, &stream_request("gemini", "gemini-2.5-pro"));
    assert_eq!(reply["content"], json!("Hello"));
    assert_eq!(reply["finish_reason"], json!("STOP"));
    assert_eq!(reply["tool_calls"][0]["id"], json!("call_0"));
    assert_eq!(reply["tool_calls"][0]["name"], json!("code_exec"));
    assert_eq!(reply["tool_calls"][0]["arguments"], json!("{\"code\":\"ls\"}"));
    assert_eq!(reply["usage"]["prompt_tokens"], json!(7));
    assert_eq!(reply["usage"]["completion_tokens"], json!(2));
    let streamed = streamed(&transport);
    assert_eq!(streamed["session_id"], json!("sess-1"));
    assert_eq!(streamed["protocol"], json!("gemini"));
    assert_eq!(
        streamed["url"],
        json!(
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse&key=sk-test"
        )
    );
    assert!(transport.sent().is_empty());
}

fn sent_json(transport: &FakeTransport) -> Value {
    let sent = transport.sent();
    serde_json::from_str(sent[0].body.as_deref().unwrap_or_default()).expect("body json")
}

#[test]
fn reasoning_effort_maps_across_openai_anthropic_and_gemini() {
    let openai_req = json!({
        "config": {
            "provider": "openai-compatible",
            "model": "o3",
            "api_key": "sk-test",
            "reasoning_effort": "high"
        },
        "messages": [{ "role": "user", "content": "solve" }]
    });
    let transport = FakeTransport::new(
        200,
        r#"{"choices":[{"message":{"content":"ok"},"finish_reason":"stop"}]}"#,
    );
    let _ = call(&transport, &openai_req);
    assert_eq!(sent_json(&transport)["reasoning_effort"], json!("high"));

    let ant_req = json!({
        "config": {
            "provider": "anthropic",
            "model": "claude-sonnet-4-5",
            "api_key": "sk-ant",
            "reasoning_effort": "medium"
        },
        "messages": [{ "role": "user", "content": "solve" }]
    });
    let ant_transport = FakeTransport::new(
        200,
        r#"{"content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn"}"#,
    );
    let _ = call(&ant_transport, &ant_req);
    let ant_body = sent_json(&ant_transport);
    assert_eq!(ant_body["thinking"]["type"], json!("enabled"));
    assert_eq!(ant_body["thinking"]["budget_tokens"], json!(8192));
    assert_eq!(ant_body["max_tokens"], json!(12288));

    let gem_req = json!({
        "config": {
            "provider": "gemini",
            "model": "gemini-2.5-pro",
            "api_key": "gm-key",
            "reasoning_effort": "extra"
        },
        "messages": [{ "role": "user", "content": "solve" }]
    });
    let gem_transport = FakeTransport::new(
        200,
        r#"{"candidates":[{"content":{"parts":[{"thought":true,"text":"secret"},{"text":"answer"}]},"finishReason":"STOP"}]}"#,
    );
    let gem_reply = call(&gem_transport, &gem_req);
    assert_eq!(gem_reply["content"], json!("answer"));
    let gem_body = sent_json(&gem_transport);
    assert_eq!(
        gem_body["generationConfig"]["thinkingConfig"]["thinkingBudget"],
        json!(24576)
    );
}

fn sample_image_message() -> Value {
    json!({
        "role": "user",
        "content": "Before [Image: b.png; ref=img_2] after",
        "images": [
            { "id": "img_1", "name": "a.png", "mime_type": "image/png", "size_bytes": 4, "data_base64": "AAAA" },
            { "id": "img_2", "name": "b.png", "mime_type": "image/jpeg", "size_bytes": 4, "data_base64": "BBBB" }
        ]
    })
}

#[test]
fn encodes_multimodal_images_across_protocols() {
    let message = sample_image_message();
    let oai = FakeTransport::new(
        200,
        r#"{"choices":[{"message":{"content":"ok"},"finish_reason":"stop"}]}"#,
    );
    let _ = call(
        &oai,
        &json!({ "config": { "provider": "openai", "model": "gpt-4.1", "api_key": "sk" }, "messages": [message.clone()] }),
    );
    let oai_parts = &sent_json(&oai)["messages"][0]["content"];
    assert_eq!(oai_parts[0]["image_url"]["url"], json!("data:image/png;base64,AAAA"));
    assert_eq!(oai_parts[1]["text"], json!("Before "));
    assert_eq!(oai_parts[2]["image_url"]["url"], json!("data:image/jpeg;base64,BBBB"));
    assert_eq!(oai_parts[3]["text"], json!(" after"));

    let ant = FakeTransport::new(
        200,
        r#"{"content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn"}"#,
    );
    let _ = call(
        &ant,
        &json!({ "config": { "provider": "anthropic", "model": "claude-sonnet-4-5", "api_key": "sk" }, "messages": [message.clone()] }),
    );
    let ant_parts = &sent_json(&ant)["messages"][0]["content"];
    assert_eq!(ant_parts[0]["type"], json!("image"));
    assert_eq!(ant_parts[0]["source"]["media_type"], json!("image/png"));
    assert_eq!(ant_parts[0]["source"]["data"], json!("AAAA"));
    assert_eq!(ant_parts[2]["source"]["data"], json!("BBBB"));

    let gem = FakeTransport::new(
        200,
        r#"{"candidates":[{"content":{"parts":[{"text":"ok"}]},"finishReason":"STOP"}]}"#,
    );
    let _ = call(
        &gem,
        &json!({ "config": { "provider": "gemini", "model": "gemini-2.5-pro", "api_key": "gk" }, "messages": [message] }),
    );
    let gem_parts = &sent_json(&gem)["contents"][0]["parts"];
    assert_eq!(gem_parts[0]["inlineData"]["mimeType"], json!("image/png"));
    assert_eq!(gem_parts[0]["inlineData"]["data"], json!("AAAA"));
    assert_eq!(gem_parts[1]["text"], json!("Before "));
    assert_eq!(gem_parts[2]["inlineData"]["data"], json!("BBBB"));
}
