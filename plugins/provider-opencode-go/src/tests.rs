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
pub(crate) struct FakeHost {
    calls: Mutex<Vec<(String, String, Value)>>,
}

impl FakeHost {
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

    pub(crate) fn llm_requests(&self) -> Vec<CompleteReq> {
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
        let result = match (service, method) {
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

pub(crate) fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    loop {
        if let std::task::Poll::Ready(value) = future.as_mut().poll(&mut context) {
            return value;
        }
    }
}

pub(crate) fn request(model: &str, base_url: Option<&str>) -> CompleteReq {
    CompleteReq {
        config: ModelConfig {
            provider: SERVICE.to_owned(),
            model: model.to_owned(),
            base_url: base_url.map(str::to_owned),
            api_key: Some("oc-test".to_owned()),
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
    assert_eq!(preset.id, "opencode-go");
    assert_eq!(preset.plugin_id, ID);
    assert_eq!(preset.service, SERVICE);
    assert_eq!(preset.label, "OpenCode Go");
    assert_eq!(preset.protocol, SERVICE);
    assert_eq!(
        preset.default_base_url,
        "https://opencode.ai/inference/go/openai/v1"
    );
    assert!(preset.requires_key);
    assert_eq!(preset.key_source, KeySource::Missing);
    assert!(preset.models.contains(&"qwen4-max".to_owned()));
    assert!(preset.models.contains(&"glm-5.3".to_owned()));
    assert!(preset.models.contains(&"gemini-4-argon".to_owned()));
}

#[test]
fn complete_routes_each_model_to_its_native_protocol_and_endpoint() {
    let host = FakeHost::default();
    for (model, expected_proto, expected_url) in [
        (
            "glm-5.3",
            "openai-compatible",
            "https://opencode.ai/inference/go/openai/v1",
        ),
        (
            "qwen4-max",
            "anthropic",
            "https://opencode.ai/inference/go/anthropic/v1",
        ),
        (
            "minimax-m3",
            "anthropic",
            "https://opencode.ai/inference/go/anthropic/v1",
        ),
        (
            "minimax-m3.1-flash",
            "openai-compatible",
            "https://opencode.ai/inference/go/openai/v1",
        ),
        (
            "gemini-4-argon",
            "gemini",
            "https://opencode.ai/inference/go/google/v1beta",
        ),
    ] {
        let input = serde_json::to_value(request(
            model,
            Some("https://opencode.ai/inference/go/openai/v1"),
        ))
        .expect("encode");
        let value = block_on(api::dispatch(&host, SERVICE, "complete", input)).expect("complete");
        assert_eq!(value["content"], json!("ok"));
        let forwarded = host.llm_requests();
        let last = forwarded.last().expect("forwarded");
        assert_eq!(last.config.provider, expected_proto, "model {model}");
        assert_eq!(
            last.config.base_url.as_deref(),
            Some(expected_url),
            "model {model}"
        );
    }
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
    assert_eq!(call.2["id"], json!("opencode-go"));
}
