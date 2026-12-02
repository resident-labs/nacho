use nacho_contracts::providers::{
    DEFAULT_ACCOUNT_ID, ProviderErrorKind, ProviderStateRes, ResolveModelRes, TestProviderRes,
    normalize_account_id,
};
use serde_json::{Value, json};

use super::{FakeHost, dispatch, preset, register, reply, save};

#[test]
fn normalize_account_id_defaults_empty_and_none() {
    assert_eq!(normalize_account_id(None), DEFAULT_ACCOUNT_ID);
    assert_eq!(normalize_account_id(Some("")), DEFAULT_ACCOUNT_ID);
    assert_eq!(normalize_account_id(Some("   ")), DEFAULT_ACCOUNT_ID);
    assert_eq!(normalize_account_id(Some("default")), DEFAULT_ACCOUNT_ID);
    assert_eq!(normalize_account_id(Some("  work  ")), "work");
}

#[test]
fn non_default_account_stores_and_resolves_independently() {
    let host = FakeHost::default();
    register(&host, preset("alpha", true));
    save(&host, "alpha", Some("sk-default-1111"), None, None);
    let saved: ProviderStateRes = serde_json::from_value(dispatch(
        &host,
        "save_provider",
        json!({
            "provider_id": "alpha",
            "api_key": "sk-work-2222",
            "base_url": "https://work.example.com/v1",
            "account_id": "work"
        }),
    ))
    .expect("save work account");
    assert_eq!(saved.active_account_id.as_deref(), Some("work"));

    let active_resolved: ResolveModelRes =
        serde_json::from_value(dispatch(&host, "resolve_model", Value::Null)).expect("active");
    assert_eq!(active_resolved.config.effective_account_id(), "work");
    assert_eq!(active_resolved.config.account_id.as_deref(), Some("work"));
    assert_eq!(
        active_resolved.config.api_key.as_deref(),
        Some("sk-work-2222")
    );
    assert_eq!(
        active_resolved.config.base_url.as_deref(),
        Some("https://work.example.com/v1")
    );
    assert!(active_resolved.ready);

    let default_resolved: ResolveModelRes = serde_json::from_value(dispatch(
        &host,
        "resolve_model",
        json!({ "provider_id": "alpha", "account_id": "default" }),
    ))
    .expect("default");
    assert_eq!(
        default_resolved.config.effective_account_id(),
        DEFAULT_ACCOUNT_ID
    );
    assert!(default_resolved.config.account_id.is_none());
    assert_eq!(
        default_resolved.config.api_key.as_deref(),
        Some("sk-default-1111")
    );
    assert_eq!(
        default_resolved.config.base_url.as_deref(),
        Some(preset("alpha", true).default_base_url.as_str())
    );
}

#[test]
fn clear_key_for_non_default_account_preserves_default_account() {
    let host = FakeHost::default();
    register(&host, preset("alpha", true));
    save(&host, "alpha", Some("sk-default-1111"), None, None);
    let _ = dispatch(
        &host,
        "save_provider",
        json!({
            "provider_id": "alpha",
            "api_key": "sk-work-2222",
            "account_id": "work"
        }),
    );
    let _ = dispatch(
        &host,
        "clear_key",
        json!({ "provider_id": "alpha", "account_id": "work" }),
    );
    let work: ResolveModelRes = serde_json::from_value(dispatch(
        &host,
        "resolve_model",
        json!({ "provider_id": "alpha", "account_id": "work" }),
    ))
    .expect("work cleared");
    assert!(!work.ready);
    assert!(work.config.api_key.is_none());

    let default_acc: ResolveModelRes = serde_json::from_value(dispatch(
        &host,
        "resolve_model",
        json!({ "provider_id": "alpha" }),
    ))
    .expect("default intact");
    assert!(default_acc.ready);
    assert_eq!(
        default_acc.config.api_key.as_deref(),
        Some("sk-default-1111")
    );
}

#[test]
fn test_provider_forwards_account_id_and_classifies_rate_limit_and_auth_errors() {
    let host = FakeHost::default();
    register(&host, preset("alpha", true));
    let _ = dispatch(
        &host,
        "save_provider",
        json!({
            "provider_id": "alpha",
            "api_key": "sk-work-2222",
            "account_id": "work"
        }),
    );

    host.set_reply(Ok(reply()));
    let ok: TestProviderRes = serde_json::from_value(dispatch(
        &host,
        "test_provider",
        json!({ "provider_id": "alpha", "account_id": "work" }),
    ))
    .expect("ok");
    assert!(ok.ok);
    assert!(ok.error_kind.is_none());
    let probed = host.requests();
    assert_eq!(probed[0].config.account_id.as_deref(), Some("work"));
    assert_eq!(probed[0].config.api_key.as_deref(), Some("sk-work-2222"));

    host.set_error("http_429", "too many requests");
    let limited: TestProviderRes = serde_json::from_value(dispatch(
        &host,
        "test_provider",
        json!({ "provider_id": "alpha", "account_id": "work" }),
    ))
    .expect("rate limited");
    assert!(!limited.ok);
    assert_eq!(limited.error_kind, Some(ProviderErrorKind::RateLimited));

    host.set_error("http_401", "invalid api key");
    let auth: TestProviderRes = serde_json::from_value(dispatch(
        &host,
        "test_provider",
        json!({ "provider_id": "alpha", "account_id": "work" }),
    ))
    .expect("auth expired");
    assert!(!auth.ok);
    assert_eq!(auth.error_kind, Some(ProviderErrorKind::AuthExpired));

    host.set_error("http_500", "internal error");
    let other: TestProviderRes = serde_json::from_value(dispatch(
        &host,
        "test_provider",
        json!({ "provider_id": "alpha", "account_id": "work" }),
    ))
    .expect("other");
    assert!(!other.ok);
    assert!(other.error_kind.is_none());
}

#[test]
fn provider_error_kind_maps_statuses_and_codes() {
    assert_eq!(
        ProviderErrorKind::from_status(429),
        Some(ProviderErrorKind::RateLimited)
    );
    assert_eq!(
        ProviderErrorKind::from_status(401),
        Some(ProviderErrorKind::AuthExpired)
    );
    assert_eq!(
        ProviderErrorKind::from_status(403),
        Some(ProviderErrorKind::AuthExpired)
    );
    assert_eq!(ProviderErrorKind::from_status(500), None);
    assert_eq!(
        ProviderErrorKind::from_error_code(ProviderErrorKind::RateLimited.code()),
        Some(ProviderErrorKind::RateLimited)
    );
    assert_eq!(
        ProviderErrorKind::from_error_code(ProviderErrorKind::AuthExpired.code()),
        Some(ProviderErrorKind::AuthExpired)
    );
}
