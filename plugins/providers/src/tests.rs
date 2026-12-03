mod account_config_tests;
mod account_tests;

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Mutex;

use nacho_contracts::llm::{CompleteReq, CompleteRes};
use nacho_contracts::providers::{
    KeySource, ProviderPreset, ProviderStateRes, ResolveModelRes, TestProviderRes,
};
use nacho_contracts::services;
use nacho_contracts::storage::{KvDeleteReq, KvGetReq, KvListReq, KvPutReq};
use nacho_contracts::topics;
use serde_json::{Value, json};

use crate::api;
use crate::host::{Host, HostError, HostFuture};
use crate::manifest::SERVICE;

#[derive(Default)]
struct FakeHost {
    store: Mutex<BTreeMap<(String, String), Value>>,
    status_override: Mutex<Option<Value>>,
    llm_reply: Mutex<Option<Result<CompleteRes, HostError>>>,
    llm_requests: Mutex<Vec<CompleteReq>>,
    catalog_vision: Mutex<BTreeMap<(String, String), bool>>,
    catalog_windows: Mutex<BTreeMap<(String, String), u32>>,
    catalog_request: Mutex<Option<Value>>,
    emitted: Mutex<Vec<String>>,
}

impl FakeHost {
    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match (service, method) {
            (services::STORAGE, "kv_get") => self.kv_get(input),
            (services::STORAGE, "kv_put") => self.kv_put(input),
            (services::STORAGE, "kv_delete") => self.kv_delete(input),
            (services::STORAGE, "kv_list") => self.kv_list(input),
            (services::KERNEL_CONTROL, "status") => Ok(self.status()),
            (services::LLM, "complete") => self.complete(input),
            (services::MODEL_CATALOG, "lookup") => self.catalog_lookup(input),
            _ => Err(HostError::new("unknown", "unknown call")),
        }
    }

    fn catalog_lookup(&self, input: Value) -> Result<Value, HostError> {
        *self.catalog_request.lock().unwrap_or_else(|e| e.into_inner()) = Some(input.clone());
        let provider_id = input
            .get("provider_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let model = input
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let map = self
            .catalog_vision
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let key = (provider_id, model);
        let window = self
            .catalog_windows
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .copied();
        let capabilities = (map.contains_key(&key) || window.is_some())
            .then(|| json!({ "vision": map.get(&key), "context_window": window }));
        Ok(json!({ "capabilities": capabilities }))
    }

    fn kv_get(&self, input: Value) -> Result<Value, HostError> {
        let request: KvGetReq = decode(input)?;
        let store = self.store.lock().unwrap_or_else(|error| error.into_inner());
        let value = store.get(&(request.namespace, request.key)).cloned();
        Ok(json!({ "value": value }))
    }

    fn kv_put(&self, input: Value) -> Result<Value, HostError> {
        let request: KvPutReq = decode(input)?;
        self.store
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert((request.namespace, request.key), request.value);
        Ok(Value::Null)
    }

    fn kv_delete(&self, input: Value) -> Result<Value, HostError> {
        let request: KvDeleteReq = decode(input)?;
        self.store
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&(request.namespace, request.key));
        Ok(Value::Null)
    }

    fn kv_list(&self, input: Value) -> Result<Value, HostError> {
        let request: KvListReq = decode(input)?;
        let store = self.store.lock().unwrap_or_else(|error| error.into_inner());
        let entries: Vec<Value> = store
            .iter()
            .filter(|((namespace, key), _)| {
                namespace == &request.namespace && key.starts_with(&request.prefix)
            })
            .map(|((_, key), value)| json!({ "key": key, "value": value }))
            .collect();
        Ok(json!({ "entries": entries }))
    }

    fn status(&self) -> Value {
        if let Some(status) = self
            .status_override
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
        {
            return status;
        }
        let store = self.store.lock().unwrap_or_else(|error| error.into_inner());
        let mut plugins = Vec::new();
        let mut services = Vec::new();
        for ((namespace, _), value) in store.iter() {
            if namespace != "providers_reg" {
                continue;
            }
            if let Ok(preset) = serde_json::from_value::<ProviderPreset>(value.clone()) {
                if !preset.plugin_id.is_empty() {
                    plugins.push(json!({ "id": preset.plugin_id }));
                }
                if !preset.service.is_empty() {
                    services.push(preset.service);
                }
            }
        }
        json!({ "plugins": plugins, "active_services": services })
    }

    fn complete(&self, input: Value) -> Result<Value, HostError> {
        let request: CompleteReq = decode(input)?;
        self.llm_requests
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(request);
        let reply = self
            .llm_reply
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        match reply {
            Some(Ok(response)) => Ok(encode(&response)?),
            Some(Err(error)) => Err(error),
            None => Err(HostError::new("llm", "no reply configured")),
        }
    }

    fn emitted(&self) -> Vec<String> {
        self.emitted
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn requests(&self) -> Vec<CompleteReq> {
        self.llm_requests
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn set_reply(&self, reply: Result<CompleteRes, String>) {
        *self
            .llm_reply
            .lock()
            .unwrap_or_else(|error| error.into_inner()) =
            Some(reply.map_err(|message| HostError::new("llm", message)));
    }

    fn set_error(&self, code: &str, message: &str) {
        *self
            .llm_reply
            .lock()
            .unwrap_or_else(|error| error.into_inner()) =
            Some(Err(HostError::new(code, message)));
    }

    fn set_status(&self, status: Value) {
        *self
            .status_override
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(status);
    }
}

impl Host for FakeHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        let result = self.handle(service, method, input);
        Box::pin(async move { result })
    }

    fn emit<'a>(&'a self, topic: &'a str, _data: Value) -> HostFuture<'a, Result<(), HostError>> {
        self.emitted
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(topic.to_owned());
        Box::pin(async { Ok(()) })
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

fn decode<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, HostError> {
    serde_json::from_value(value).map_err(|error| HostError::new("decode", error.to_string()))
}

fn encode<T: serde::Serialize>(value: &T) -> Result<Value, HostError> {
    serde_json::to_value(value).map_err(|error| HostError::new("encode", error.to_string()))
}

fn preset(id: &str, requires_key: bool) -> ProviderPreset {
    ProviderPreset {
        id: id.to_owned(),
        plugin_id: format!("nacho.provider.{id}"),
        service: format!("service.provider.{id}"),
        label: format!("{id} label"),
        icon: None,
        protocol: "openai-compatible".to_owned(),
        default_base_url: format!("https://{id}.test/v1"),
        requires_key,
        env_var: None,
        models: vec!["m-one".to_owned(), "m-two".to_owned()],
        key_source: if requires_key {
            KeySource::Missing
        } else {
            KeySource::NotRequired
        },
        base_url_override: None,
        masked_key: None,
        model_reasoning_levels: Default::default(),
        model_vision: Default::default(),
    }
}

#[allow(clippy::expect_used)]
fn dispatch(host: &FakeHost, method: &str, input: Value) -> Value {
    block_on(api::dispatch(host, SERVICE, method, input)).expect("dispatch")
}

fn register(host: &FakeHost, preset: ProviderPreset) {
    let _ = dispatch(host, "register_provider", json!({ "preset": preset }));
}

#[allow(clippy::expect_used)]
fn state(host: &FakeHost) -> ProviderStateRes {
    serde_json::from_value(dispatch(host, "get_state", Value::Null)).expect("state")
}

#[allow(clippy::expect_used)]
fn find<'a>(state: &'a ProviderStateRes, id: &str) -> &'a ProviderPreset {
    state
        .providers
        .iter()
        .find(|preset| preset.id == id)
        .expect("preset")
}

#[allow(clippy::expect_used)]
fn save(
    host: &FakeHost,
    provider_id: &str,
    api_key: Option<&str>,
    base_url: Option<&str>,
    model: Option<&str>,
) -> ProviderStateRes {
    let request = json!({
        "provider_id": provider_id,
        "api_key": api_key,
        "base_url": base_url,
        "model": model
    });
    serde_json::from_value(dispatch(host, "save_provider", request)).expect("saved state")
}

fn reply() -> CompleteRes {
    CompleteRes {
        content: "OK".to_owned(),
        tool_calls: Vec::new(),
        finish_reason: "stop".to_owned(),
        usage: None,
    }
}

#[test]
fn starts_empty_and_lists_registered_providers() {
    let host = FakeHost::default();
    let empty = state(&host);
    assert!(empty.providers.is_empty());
    assert_eq!(empty.active_provider_id, "");
    assert!(!empty.ready);
    register(&host, preset("alpha", true));
    register(&host, preset("local", false));
    let state = state(&host);
    assert_eq!(state.providers.len(), 2);
    assert_eq!(find(&state, "alpha").service, "service.provider.alpha");
    assert_eq!(find(&state, "alpha").plugin_id, "nacho.provider.alpha");
    assert!(
        state
            .providers
            .iter()
            .all(|preset| preset.id != "mock")
    );
    assert_eq!(host.emitted(), vec![topics::UI_UPDATED, topics::UI_UPDATED]);
}

#[test]
fn hides_providers_whose_plugins_are_not_active() {
    let host = FakeHost::default();
    register(&host, preset("alpha", true));
    host.set_status(json!({ "plugins": [], "active_services": [] }));
    assert!(state(&host).providers.is_empty());
    host.set_status(json!({
        "plugins": [{ "id": "nacho.provider.alpha" }],
        "active_services": []
    }));
    assert_eq!(state(&host).providers.len(), 1);
}

#[test]
fn save_provider_persists_masks_and_emits() {
    let host = FakeHost::default();
    register(&host, preset("alpha", true));
    let state = save(
        &host,
        "alpha",
        Some("sk-test-1234567890"),
        Some("https://proxy.test/v1"),
        Some("m-two"),
    );
    let preset = find(&state, "alpha");
    assert_eq!(preset.key_source, KeySource::Stored);
    assert_eq!(preset.masked_key.as_deref(), Some("sk-••••7890"));
    assert_eq!(preset.base_url_override.as_deref(), Some("https://proxy.test/v1"));
    assert_eq!(state.active_provider_id, "alpha");
    assert_eq!(state.active_model, "m-two");
    assert!(state.ready);
    assert_eq!(
        host.emitted().last().map(String::as_str),
        Some(topics::UI_UPDATED)
    );
}

#[test]
fn save_provider_adds_custom_models_to_the_catalog() {
    let host = FakeHost::default();
    register(&host, preset("alpha", true));
    let state = save(&host, "alpha", Some("sk-test-1234"), None, Some("custom-x"));
    assert!(find(&state, "alpha").models.iter().any(|m| m == "custom-x"));
    assert_eq!(state.active_model, "custom-x");
}

#[test]
fn unconfigured_providers_hide_models_until_connected() {
    let host = FakeHost::default();
    register(&host, preset("alpha", true));
    let before = state(&host);
    assert_eq!(find(&before, "alpha").key_source, KeySource::Missing);
    assert!(find(&before, "alpha").models.is_empty());
    assert!(!before.ready);
    assert_eq!(before.active_provider_id, "");
    let after = save(&host, "alpha", Some("sk-test-1234"), None, None);
    assert_eq!(find(&after, "alpha").key_source, KeySource::Stored);
    assert!(!find(&after, "alpha").models.is_empty());
    assert!(after.ready);
}

#[test]
fn unconfigured_keyless_provider_stays_disconnected_on_refresh() {
    let host = FakeHost::default();
    let mut offline = preset("local-offline", false);
    offline.key_source = KeySource::Missing;
    offline.models = Vec::new();
    register(&host, offline);
    let _ = dispatch(
        &host,
        "refresh_models",
        json!({ "provider_id": "local-offline" }),
    );
    let current = state(&host);
    assert_eq!(find(&current, "local-offline").key_source, KeySource::Missing);
    assert!(find(&current, "local-offline").models.is_empty());
    assert!(!current.ready);
    let err = block_on(api::dispatch(
        &host,
        SERVICE,
        "save_provider",
        json!({ "provider_id": "local-offline" }),
    ));
    assert!(err.is_err());
}

#[test]
fn select_model_updates_active_model() {
    let host = FakeHost::default();
    register(&host, preset("alpha", true));
    register(&host, preset("beta", true));
    save(&host, "beta", Some("sk-beta-1234"), None, None);
    let request = json!({ "provider_id": "beta", "model": "m-two" });
    let state: ProviderStateRes =
        serde_json::from_value(dispatch(&host, "select_model", request)).expect("state");
    assert_eq!(state.active_provider_id, "beta");
    assert_eq!(state.active_model, "m-two");
}

#[test]
fn resolve_model_uses_stored_credentials() {
    let host = FakeHost::default();
    register(&host, preset("alpha", true));
    save(&host, "alpha", Some("sk-test-abcd"), None, None);
    let resolved: ResolveModelRes =
        serde_json::from_value(dispatch(&host, "resolve_model", Value::Null)).expect("resolved");
    assert_eq!(resolved.config.provider, "openai-compatible");
    assert_eq!(resolved.config.model, "m-one");
    assert_eq!(resolved.config.base_url.as_deref(), Some("https://alpha.test/v1"));
    assert_eq!(resolved.config.api_key.as_deref(), Some("sk-test-abcd"));
    assert!(resolved.ready);
    assert_eq!(resolved.provider_label, "alpha label");
}

#[test]
fn local_provider_resolves_without_a_key() {
    let host = FakeHost::default();
    register(&host, preset("local", false));
    let state = state(&host);
    assert_eq!(find(&state, "local").key_source, KeySource::NotRequired);
    assert!(state.ready);
    let resolved: ResolveModelRes =
        serde_json::from_value(dispatch(&host, "resolve_model", Value::Null)).expect("resolved");
    assert!(resolved.config.api_key.is_none());
}

#[test]
fn test_provider_probes_the_model() {
    let host = FakeHost::default();
    register(&host, preset("alpha", true));
    save(&host, "alpha", Some("sk-test-abcd"), None, None);
    host.set_reply(Ok(reply()));
    let request = json!({ "provider_id": "alpha" });
    let result: TestProviderRes =
        serde_json::from_value(dispatch(&host, "test_provider", request)).expect("result");
    assert!(result.ok);
    assert_eq!(result.message, "Connected — m-one");
    let requests = host.requests();
    let request = requests.first().expect("llm request");
    assert_eq!(request.messages[0].content, "Say OK");
    assert_eq!(request.config.max_tokens, Some(8));
    assert_eq!(request.config.api_key.as_deref(), Some("sk-test-abcd"));
}

#[test]
fn test_provider_reports_clean_errors() {
    let host = FakeHost::default();
    register(&host, preset("alpha", true));
    let request = json!({ "provider_id": "alpha" });
    let missing: TestProviderRes =
        serde_json::from_value(dispatch(&host, "test_provider", request.clone())).expect("result");
    assert!(!missing.ok);
    assert!(missing.message.contains("Missing API key"));
    save(&host, "alpha", Some("sk-test-abcd"), None, None);
    host.set_reply(Err("boom".to_owned()));
    let failed: TestProviderRes =
        serde_json::from_value(dispatch(&host, "test_provider", request)).expect("result");
    assert!(!failed.ok);
    assert_eq!(failed.message, "boom");
}

#[test]
fn clear_key_and_unregister_remove_persisted_state() {
    let host = FakeHost::default();
    register(&host, preset("alpha", true));
    save(&host, "alpha", Some("sk-test-abcd"), None, None);
    let action = json!({
        "surface_id": "providers",
        "plugin_id": "nacho.providers",
        "service": "service.providers",
        "action_id": "clear_key",
        "payload": { "provider_id": "alpha" }
    });
    let response = dispatch(&host, "ui_action", action);
    assert_eq!(response["ok"], json!(true));
    assert_eq!(find(&state(&host), "alpha").key_source, KeySource::Missing);
    let _ = dispatch(&host, "unregister_provider", json!({ "id": "alpha" }));
    assert!(state(&host).providers.is_empty());
}

fn reasoning_preset() -> ProviderPreset {
    use nacho_contracts::llm::ReasoningEffort;
    let mut alpha = preset("alpha", true);
    alpha.model_reasoning_levels.insert(
        "pro-reasoning".to_owned(),
        vec![
            ReasoningEffort::Off,
            ReasoningEffort::Low,
            ReasoningEffort::Medium,
            ReasoningEffort::High,
            ReasoningEffort::Extra,
        ],
    );
    alpha.model_reasoning_levels.insert(
        "std-reasoning".to_owned(),
        vec![
            ReasoningEffort::Low,
            ReasoningEffort::Medium,
            ReasoningEffort::High,
        ],
    );
    alpha
        .model_reasoning_levels
        .insert("plain-chat".to_owned(), Vec::new());
    alpha
}

#[test]
fn set_reasoning_filters_and_clamps_by_model_capabilities() {
    use nacho_contracts::llm::ReasoningEffort;

    let host = FakeHost::default();
    register(&host, reasoning_preset());
    save(&host, "alpha", Some("sk-alpha"), None, Some("pro-reasoning"));
    let updated: ProviderStateRes = serde_json::from_value(dispatch(
        &host,
        "set_reasoning",
        json!({ "reasoning_effort": "extra" }),
    ))
    .expect("state");
    assert_eq!(updated.active_reasoning_levels.len(), 5);
    assert_eq!(updated.active_reasoning_effort, Some(ReasoningEffort::Extra));
    let switched: ProviderStateRes = serde_json::from_value(dispatch(
        &host,
        "select_model",
        json!({ "provider_id": "alpha", "model": "std-reasoning" }),
    ))
    .expect("switched to std-reasoning");
    assert_eq!(
        switched.active_reasoning_levels,
        vec![
            ReasoningEffort::Low,
            ReasoningEffort::Medium,
            ReasoningEffort::High,
        ]
    );
    assert_eq!(switched.active_reasoning_effort, Some(ReasoningEffort::High));
    let resolved: ResolveModelRes =
        serde_json::from_value(dispatch(&host, "resolve_model", Value::Null)).expect("resolve");
    assert_eq!(resolved.config.reasoning_effort, Some(ReasoningEffort::High));
    let non_reasoning: ProviderStateRes = serde_json::from_value(dispatch(
        &host,
        "select_model",
        json!({ "provider_id": "alpha", "model": "plain-chat" }),
    ))
    .expect("switched to plain-chat");
    assert!(non_reasoning.active_reasoning_levels.is_empty());
    assert_eq!(non_reasoning.active_reasoning_effort, None);
    let resolved_plain: ResolveModelRes =
        serde_json::from_value(dispatch(&host, "resolve_model", Value::Null)).expect("resolve");
    assert_eq!(resolved_plain.config.reasoning_effort, None);
    assert!(
        block_on(api::dispatch(
            &host,
            SERVICE,
            "set_reasoning",
            json!({ "reasoning_effort": "high" }),
        ))
        .is_err()
    );
}

#[test]
fn vision_support_tracks_active_model() {
    let host = FakeHost::default();
    let mut alpha = preset("alpha", true);
    alpha.model_vision.insert("multimodal-pro".to_owned(), true);
    alpha.model_vision.insert("text-only-fast".to_owned(), false);
    register(&host, alpha);
    save(&host, "alpha", Some("sk-alpha"), None, Some("multimodal-pro"));
    let vision_state = state(&host);
    assert!(vision_state.active_supports_vision);
    let resolved: ResolveModelRes =
        serde_json::from_value(dispatch(&host, "resolve_model", Value::Null)).expect("resolve");
    assert!(resolved.supports_vision);

    let text_only: ProviderStateRes = serde_json::from_value(dispatch(
        &host,
        "select_model",
        json!({ "provider_id": "alpha", "model": "text-only-fast" }),
    ))
    .expect("select text-only");
    assert!(!text_only.active_supports_vision);
    let resolved_text: ResolveModelRes =
        serde_json::from_value(dispatch(&host, "resolve_model", Value::Null)).expect("resolve");
    assert!(!resolved_text.supports_vision);
}

#[test]
fn model_catalog_service_drives_per_model_vision_support() {
    let host = FakeHost::default();
    {
        let mut map = host.catalog_vision.lock().expect("catalog_vision");
        map.insert(
            (
                "custom-provider".to_owned(),
                "opaque-vision-model".to_owned(),
            ),
            true,
        );
        map.insert(
            (
                "custom-provider".to_owned(),
                "opaque-text-model".to_owned(),
            ),
            false,
        );
    }
    register(&host, preset("custom-provider", true));
    save(
        &host,
        "custom-provider",
        Some("sk-custom"),
        None,
        Some("opaque-vision-model"),
    );
    assert!(state(&host).active_supports_vision);

    let text_only: ProviderStateRes = serde_json::from_value(dispatch(
        &host,
        "select_model",
        json!({ "provider_id": "custom-provider", "model": "opaque-text-model" }),
    ))
    .expect("select text model");
    assert!(!text_only.active_supports_vision);
}
#[test]
fn resolve_model_reports_the_catalog_context_window() {
    let host = FakeHost::default();
    host.catalog_windows
        .lock()
        .expect("catalog_windows")
        .insert(
            ("custom-provider".to_owned(), "windowed-model".to_owned()),
            200_000,
        );
    register(&host, preset("custom-provider", true));
    save(
        &host,
        "custom-provider",
        Some("sk-custom"),
        None,
        Some("windowed-model"),
    );
    let resolved: ResolveModelRes =
        serde_json::from_value(dispatch(&host, "resolve_model", Value::Null)).expect("resolve");
    assert_eq!(resolved.context_window, Some(200_000));

    let _unknown: ProviderStateRes = serde_json::from_value(dispatch(
        &host,
        "select_model",
        json!({ "provider_id": "custom-provider", "model": "other-model" }),
    ))
    .expect("select other model");
    let resolved: ResolveModelRes =
        serde_json::from_value(dispatch(&host, "resolve_model", Value::Null)).expect("resolve");
    assert_eq!(resolved.context_window, None);
}
