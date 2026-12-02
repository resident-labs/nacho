use std::future::Future;
use std::sync::Mutex;

use nacho_contracts::llm::{ChatMessage, CompleteReq, ModelConfig};
use nacho_contracts::providers::{KeySource, ProviderPreset, RegisterProviderReq};
use nacho_contracts::services;
use serde_json::{Value, json};

use crate::api;
use crate::host::{Host, HostError, HostFuture};
use crate::manifest::{ID, SERVICE};

#[derive(Default)]
struct FakeHost {
    calls: Mutex<Vec<(String, String, Value)>>,
    http_body: Mutex<Option<String>>,
}

impl FakeHost {
    fn with_tags(body: &str) -> Self {
        let host = Self::default();
        *host
            .http_body
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(body.to_owned());
        host
    }

    fn calls(&self) -> Vec<(String, String, Value)> {
        self.calls
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    #[allow(clippy::expect_used)]
    fn registered(&self) -> ProviderPreset {
        let call = self
            .calls()
            .into_iter()
            .find(|(_, method, _)| method == "register_provider")
            .expect("register call");
        let request: RegisterProviderReq = serde_json::from_value(call.2).expect("request");
        request.preset
    }

    fn llm_requests(&self) -> Vec<CompleteReq> {
        self.calls()
            .into_iter()
            .filter(|(service, method, _)| service == services::LLM && method == "complete")
            .filter_map(|(_, _, value)| serde_json::from_value(value).ok())
            .collect()
    }
}

impl Host for FakeHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        self.calls
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push((service.to_owned(), method.to_owned(), input));
        let http_body = self
            .http_body
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        let result = match (service, method) {
            (services::HTTP, "request") => match http_body {
                Some(body) => Ok(json!({ "status": 200, "headers": {}, "body": body })),
                None => Err(HostError::new("offline", "ollama not running")),
            },
            (services::LLM, "complete") => Ok(json!({
                "content": "ok",
                "tool_calls": [],
                "finish_reason": "stop"
            })),
            _ => Ok(Value::Null),
        };
        Box::pin(async move { result })
    }
}

fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    loop {
        if let std::task::Poll::Ready(value) = future.as_mut().poll(&mut context) {
            return value;
        }
    }
}

fn request() -> CompleteReq {
    CompleteReq {
        config: ModelConfig {
            provider: SERVICE.to_owned(),
            model: "m".to_owned(),
            base_url: None,
            api_key: Some("sk-x".to_owned()),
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
        headers: Default::default(),
    }
}

#[test]
fn mount_registers_the_provider_preset() {
    let host = FakeHost::default();
    block_on(api::mount(&host)).expect("mount");
    let preset = host.registered();
    assert_eq!(preset.id, "ollama");
    assert_eq!(preset.plugin_id, ID);
    assert_eq!(preset.service, SERVICE);
    assert_eq!(preset.protocol, "openai-compatible");
    assert_eq!(preset.default_base_url, "http://127.0.0.1:11434/v1");
    assert!(!preset.requires_key);
    assert_eq!(preset.key_source, KeySource::Missing);
    assert!(preset.models.is_empty());
    let registrations = host
        .calls()
        .into_iter()
        .filter(|(_, method, _)| method == "register_provider")
        .count();
    assert_eq!(registrations, 1);
}

#[test]
fn complete_forwards_to_the_llm_service() {
    let host = FakeHost::default();
    let input = serde_json::to_value(request()).expect("encode");
    let value = block_on(api::dispatch(&host, SERVICE, "complete", input)).expect("complete");
    assert_eq!(value["content"], json!("ok"));
    let forwarded = host.llm_requests();
    assert_eq!(forwarded[0].config.provider, "openai-compatible");
    assert_eq!(
        forwarded[0].config.base_url.as_deref(),
        Some("http://127.0.0.1:11434/v1")
    );
    assert_eq!(forwarded[0].config.api_key.as_deref(), Some("sk-x"));
}

#[test]
fn unmount_unregisters_the_provider() {
    let host = FakeHost::default();
    block_on(api::unmount(&host)).expect("unmount");
    let call = host
        .calls()
        .into_iter()
        .find(|(_, method, _)| method == "unregister_provider")
        .expect("unregister call");
    assert_eq!(call.0, services::PROVIDERS);
    assert_eq!(call.2["id"], json!("ollama"));
}

#[test]
fn list_models_returns_live_ollama_models() {
    let host = FakeHost::with_tags(
        r#"{"models":[{"name":"custom-coder:7b"},{"name":"llama3.3"},{"name":"llama3.3"}]}"#,
    );
    let value = block_on(api::dispatch(
        &host,
        SERVICE,
        "list_models",
        json!({ "base_url": "http://127.0.0.1:11434/v1" }),
    ))
    .expect("list_models");
    let models = value["models"].as_array().expect("models array");
    assert_eq!(models.len(), 2);
    assert_eq!(models[0], json!("custom-coder:7b"));
    assert_eq!(models[1], json!("llama3.3"));
}
