use nacho_contracts::llm::ReasoningEffort;

use super::{
    FakeHost, ResolveModelRes, TestProviderRes, Value, dispatch, find, json, preset, register,
    reply, save, state,
};

fn put_config(host: &FakeHost, key: &str, value: Value) {
    assert!(
        host.kv_put(json!({"namespace": "providers", "key": key, "value": value}))
            .is_ok()
    );
}

#[test]
fn only_non_default_account_supplies_active_state_and_catalog_url() {
    let host = FakeHost::default();
    register(&host, preset("alpha", true));
    let _ = dispatch(
        &host,
        "save_provider",
        json!({
            "provider_id": "alpha", "account_id": "work", "api_key": "work-key", "model": "specific"
        }),
    );
    put_config(
        &host,
        "acct:alpha:work",
        json!({
            "api_key": "work-key", "base_url": "https://work.example.com/v1", "fetched_models": ["specific"],
            "fetched_reasoning": {"specific": ["high"]}, "fetched_vision": {"specific": true}
        }),
    );
    let state = state(&host);
    assert!(state.ready);
    assert_eq!(state.active_reasoning_levels, [ReasoningEffort::High]);
    assert!(state.active_supports_vision);
    assert_eq!(
        host.catalog_request.lock().unwrap().as_ref().unwrap()["base_url"],
        "https://work.example.com/v1"
    );
    let resolved: ResolveModelRes =
        serde_json::from_value(dispatch(&host, "resolve_model", Value::Null)).unwrap();
    assert!(resolved.ready);
    assert_eq!(resolved.config.model, state.active_model);
    assert_eq!(resolved.supports_vision, state.active_supports_vision);
}

#[test]
fn active_work_model_does_not_enter_the_default_account_row() {
    let host = FakeHost::default();
    register(&host, preset("alpha", true));
    put_config(
        &host,
        "cfg:alpha",
        json!({"api_key": "default-key", "fetched_models": ["default-model"]}),
    );
    let _ = dispatch(
        &host,
        "save_provider",
        json!({
            "provider_id": "alpha", "account_id": "work", "api_key": "work-key", "model": "work-model"
        }),
    );
    let active = state(&host);
    assert_eq!(active.active_model, "work-model");
    assert_eq!(find(&active, "alpha").models, ["default-model"]);
    let resolved: ResolveModelRes = serde_json::from_value(dispatch(
        &host,
        "resolve_model",
        json!({"provider_id": "alpha", "account_id": "default"}),
    ))
    .unwrap();
    assert!(resolved.ready);
    assert_eq!(resolved.config.account_id, None);
    assert_eq!(resolved.config.model, "default-model");
}

#[test]
fn clearing_active_non_default_account_prefers_its_providers_default() {
    let host = FakeHost::default();
    for provider in ["alpha", "beta"] {
        register(&host, preset(provider, true));
        save(&host, provider, Some("default-key"), None, None);
    }
    let _ = dispatch(
        &host,
        "save_provider",
        json!({
            "provider_id": "beta", "account_id": "work", "api_key": "work-key"
        }),
    );
    let _ = dispatch(
        &host,
        "clear_key",
        json!({"provider_id": "beta", "account_id": "work"}),
    );
    let after = state(&host);
    assert!(after.ready);
    assert_eq!(after.active_provider_id, "beta");
    assert_eq!(after.active_account_id, None);
}

#[test]
fn resolve_probe_and_refresh_use_only_the_requested_accounts_models() {
    let host = FakeHost::default();
    register(&host, preset("alpha", true));
    save(
        &host,
        "alpha",
        Some("default-key"),
        None,
        Some("default-model"),
    );
    put_config(
        &host,
        "acct:alpha:work",
        json!({
            "api_key": "work-key", "base_url": "https://work.example.com/v1", "fetched_models": ["work-model"]
        }),
    );
    let target = json!({"provider_id": "alpha", "account_id": "work"});
    let resolved: ResolveModelRes =
        serde_json::from_value(dispatch(&host, "resolve_model", target.clone())).unwrap();
    assert_eq!(resolved.config.model, "work-model");
    host.set_reply(Ok(reply()));
    let probe: TestProviderRes =
        serde_json::from_value(dispatch(&host, "test_provider", target.clone())).unwrap();
    assert!(probe.ok);
    assert_eq!(host.requests()[0].config.model, "work-model");
    let _ = dispatch(&host, "refresh_models", target);
    assert_eq!(state(&host).active_model, "default-model");
}
