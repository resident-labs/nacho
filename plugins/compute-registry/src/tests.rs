#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Mutex;

use nacho_contracts::compute::{
    ComputeCapability, ComputeEnsureReq, ComputeEnsureRes, ComputeInvokeReq, ComputePin,
    ComputePoolPolicy, ComputePoolTier, ComputeProvider, ComputeSessionReq, ComputeState,
    ComputeStatus, ComputeTier, ListComputeProvidersRes, ProviderAdmission,
    RegisterComputeProviderReq, SessionCapabilitiesRes, SessionComputeReq, SessionComputeRes,
    SetSessionComputeReq, UnpinSessionReq,
};
use nacho_contracts::services;
use nacho_contracts::storage::{KvDeleteReq, KvGetReq, KvListReq, KvPutReq};
use nacho_contracts::tools::InvokeToolReq;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::api;
use crate::host::{Host, HostError, HostFuture, encode};

#[derive(Default, PartialEq, Eq)]
enum FailMode {
    #[default]
    None,
    Ensure,
    Clear,
}

struct FakeProviderBehavior {
    tier: ComputeTier,
    capacity_response: Option<Value>,
    fail_mode: FailMode,
    generation: Option<String>,
    ensure_service_override: Option<String>,
}

impl Default for FakeProviderBehavior {
    fn default() -> Self {
        Self {
            tier: ComputeTier::Container,
            capacity_response: None,
            fail_mode: FailMode::None,
            generation: None,
            ensure_service_override: None,
        }
    }
}

#[derive(Default)]
struct FakeHost {
    store: Mutex<BTreeMap<(String, String), Value>>,
    calls: Mutex<Vec<String>>,
    kernel: Mutex<Option<Value>>,
    providers: Mutex<BTreeMap<String, FakeProviderBehavior>>,
}

impl FakeHost {
    fn set_provider(&self, service: &str, behavior: FakeProviderBehavior) {
        self.providers
            .lock()
            .unwrap()
            .insert(service.to_owned(), behavior);
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match (service, method) {
            (services::STORAGE, "kv_get") => self.kv_get(input),
            (services::STORAGE, "kv_put") => self.kv_put(input),
            (services::STORAGE, "kv_delete") => self.kv_delete(input),
            (services::STORAGE, "kv_list") => self.kv_list(input),
            (services::KERNEL_CONTROL, "status") => self.kernel_status(),
            _ => self.handle_provider(service, method, input),
        }
    }

    fn handle_provider(
        &self,
        service: &str,
        method: &str,
        input: Value,
    ) -> Result<Value, HostError> {
        let providers = self.providers.lock().unwrap();
        let Some(behavior) = providers.get(service) else {
            return Err(HostError::new("service_not_found", format!("{service} missing")));
        };
        match method {
            "capacity" => Ok(behavior
                .capacity_response
                .clone()
                .unwrap_or_else(|| json!({ "admission": "open", "active_sessions": 0 }))),
            "ensure" => provider_ensure(service, behavior, input),
            "invoke_tool" => provider_invoke(service),
            "sleep" => Ok(Value::Null),
            "clear" => {
                if behavior.fail_mode == FailMode::Clear {
                    return Err(HostError::new("clear_failed", "disposal failed"));
                }
                Ok(Value::Null)
            }
            "status" => Ok(json!({
                "session_id": input["session_id"],
                "runtime_id": service,
                "state": "awake",
                "can_sleep": true,
                "can_pull_changes": false
            })),
            _ => Err(HostError::new("unknown_method", format!("{service}.{method}"))),
        }
    }

    fn kv_get(&self, input: Value) -> Result<Value, HostError> {
        let req: KvGetReq = decode_test(input)?;
        let value = self
            .store
            .lock()
            .unwrap()
            .get(&(req.namespace, req.key))
            .cloned();
        Ok(json!({ "value": value }))
    }

    fn kv_put(&self, input: Value) -> Result<Value, HostError> {
        let req: KvPutReq = decode_test(input)?;
        self.store
            .lock()
            .unwrap()
            .insert((req.namespace, req.key), req.value);
        Ok(Value::Null)
    }

    fn kv_delete(&self, input: Value) -> Result<Value, HostError> {
        let req: KvDeleteReq = decode_test(input)?;
        self.store
            .lock()
            .unwrap()
            .remove(&(req.namespace, req.key));
        Ok(Value::Null)
    }

    fn kv_list(&self, input: Value) -> Result<Value, HostError> {
        let req: KvListReq = decode_test(input)?;
        let entries: Vec<Value> = self
            .store
            .lock()
            .unwrap()
            .iter()
            .filter(|((ns, key), _)| ns == &req.namespace && key.starts_with(&req.prefix))
            .map(|((_, key), value)| json!({ "key": key, "value": value }))
            .collect();
        Ok(json!({ "entries": entries }))
    }

    fn kernel_status(&self) -> Result<Value, HostError> {
        self.kernel
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| HostError::new("missing", "kernel control absent"))
    }
}

fn provider_ensure(
    service: &str,
    behavior: &FakeProviderBehavior,
    input: Value,
) -> Result<Value, HostError> {
    if behavior.fail_mode == FailMode::Ensure {
        return Err(HostError::new("ensure_failed", "provider ensure error"));
    }
    let req: ComputeEnsureReq = decode_test(input)?;
    encode(&ComputeEnsureRes {
        session_id: req.session_id,
        provider_id: service.trim_start_matches("service.compute.").to_owned(),
        service: behavior
            .ensure_service_override
            .clone()
            .unwrap_or_else(|| service.to_owned()),
        tier: behavior.tier,
        generation: behavior.generation.clone(),
        workspace_id: None,
        capabilities: vec![
            ComputeCapability::WorkspaceFiles,
            ComputeCapability::Shell,
            ComputeCapability::CodeExec,
            ComputeCapability::ExecStream,
        ],
        detail: None,
    })
}

fn provider_invoke(service: &str) -> Result<Value, HostError> {
    Ok(json!({
        "ok": true,
        "summary": format!("ran on {service}"),
        "output": service
    }))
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
            .unwrap()
            .push(format!("{service}.{method}"));
        let result = self.handle(service, method, input);
        Box::pin(async move { result })
    }

    fn emit<'a>(&'a self, _topic: &'a str, _data: Value) -> HostFuture<'a, Result<(), HostError>> {
        Box::pin(async { Ok(()) })
    }
}

fn decode_test<T: DeserializeOwned>(value: Value) -> Result<T, HostError> {
    serde_json::from_value(value).map_err(|error| HostError::new("decode", error.to_string()))
}

fn run<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    loop {
        if let std::task::Poll::Ready(value) = future.as_mut().poll(&mut context) {
            return value;
        }
    }
}

fn make_provider(id: &str, tier: ComputeTier, caps: Vec<ComputeCapability>) -> ComputeProvider {
    ComputeProvider {
        id: id.to_owned(),
        plugin_id: format!("plugin.{id}"),
        service: format!("service.compute.{id}"),
        label: id.to_owned(),
        description: id.to_owned(),
        tier,
        priority: 10,
        admission: ProviderAdmission::Open,
        capabilities: caps,
        container_capabilities: None,
        status_detail: None,
    }
}

fn register_provider(host: &FakeHost, provider: ComputeProvider) {
    let req = RegisterComputeProviderReq { provider };
    run(api::dispatch(host, services::COMPUTE, "register", encode(&req).unwrap())).unwrap();
}

fn session_compute(host: &FakeHost, session_id: &str) -> SessionComputeRes {
    let req = SessionComputeReq {
        session_id: session_id.to_owned(),
    };
    let val = run(api::dispatch(
        host,
        services::COMPUTE,
        "get_session_compute",
        encode(&req).unwrap(),
    ))
    .unwrap();
    serde_json::from_value(val).unwrap()
}

fn ensure_req(session_id: &str, caps: Vec<ComputeCapability>) -> Value {
    encode(&ComputeEnsureReq {
        session_id: session_id.to_owned(),
        min_tier: Some(ComputeTier::Container),
        required_capabilities: caps,
    })
    .unwrap()
}

#[test]
fn malformed_empty_capacity_fails_closed() {
    let host = FakeHost::default();
    let provider = make_provider("alpha", ComputeTier::Container, vec![ComputeCapability::Shell]);
    host.set_provider(
        &provider.service,
        FakeProviderBehavior {
            capacity_response: Some(json!({})),
            ..Default::default()
        },
    );
    register_provider(&host, provider);

    let err = run(api::dispatch(
        &host,
        services::COMPUTE,
        "ensure",
        ensure_req("s1", vec![ComputeCapability::Shell]),
    ))
    .unwrap_err();
    assert_eq!(err.code, "compute_unavailable");
}

#[test]
fn write_ahead_pin_retained_on_ensure_error_without_retry() {
    let host = FakeHost::default();
    let mut primary = make_provider("alpha", ComputeTier::Container, vec![ComputeCapability::Shell]);
    primary.priority = 100;
    let mut secondary =
        make_provider("beta", ComputeTier::Container, vec![ComputeCapability::Shell]);
    secondary.priority = 50;
    host.set_provider(
        &primary.service,
        FakeProviderBehavior {
            fail_mode: FailMode::Ensure,
            ..Default::default()
        },
    );
    host.set_provider(&secondary.service, FakeProviderBehavior::default());
    register_provider(&host, primary);
    register_provider(&host, secondary);

    let err = run(api::dispatch(
        &host,
        services::COMPUTE,
        "ensure",
        ensure_req("s1", vec![ComputeCapability::Shell]),
    ))
    .unwrap_err();
    assert_eq!(err.code, "ensure_failed");

    let state = session_compute(&host, "s1");
    assert!(matches!(
        state.pin,
        Some(ComputePin { ref provider_id, .. }) if provider_id == "alpha"
    ));
    assert!(!host.calls().iter().any(|call| call == "service.compute.beta.ensure"));
}

#[test]
fn draining_blocks_new_placements_but_keeps_existing_pin_addressable() {
    let host = FakeHost::default();
    let mut provider = make_provider("alpha", ComputeTier::Container, vec![ComputeCapability::Shell]);
    host.set_provider(&provider.service, FakeProviderBehavior::default());
    register_provider(&host, provider.clone());

    run(api::dispatch(
        &host,
        services::COMPUTE,
        "ensure",
        ensure_req("s1", vec![ComputeCapability::Shell]),
    ))
    .unwrap();

    provider.admission = ProviderAdmission::Draining;
    register_provider(&host, provider);

    let err = run(api::dispatch(
        &host,
        services::COMPUTE,
        "ensure",
        ensure_req("s2", vec![ComputeCapability::Shell]),
    ))
    .unwrap_err();
    assert_eq!(err.code, "compute_unavailable");

    let existing: ComputeEnsureRes = serde_json::from_value(
        run(api::dispatch(
            &host,
            services::COMPUTE,
            "ensure",
            ensure_req("s1", vec![ComputeCapability::Shell]),
        ))
        .unwrap(),
    )
    .unwrap();
    assert_eq!(existing.provider_id, "alpha");
}

#[test]
fn required_capabilities_filters_out_ineligible_providers() {
    let host = FakeHost::default();
    let mut basic = make_provider("basic", ComputeTier::Container, vec![ComputeCapability::Shell]);
    basic.priority = 100;
    let mut streaming = make_provider(
        "stream",
        ComputeTier::Container,
        vec![ComputeCapability::Shell, ComputeCapability::ExecStream],
    );
    streaming.priority = 10;
    host.set_provider(&basic.service, FakeProviderBehavior::default());
    host.set_provider(&streaming.service, FakeProviderBehavior::default());
    register_provider(&host, basic);
    register_provider(&host, streaming);

    let res: ComputeEnsureRes = serde_json::from_value(
        run(api::dispatch(
            &host,
            services::COMPUTE,
            "ensure",
            ensure_req("s1", vec![ComputeCapability::ExecStream]),
        ))
        .unwrap(),
    )
    .unwrap();
    assert_eq!(res.provider_id, "stream");
}

#[test]
fn sleep_retains_pin_and_unpin_requires_verified_clear() {
    let host = FakeHost::default();
    let provider = make_provider("alpha", ComputeTier::Container, vec![ComputeCapability::Sleep]);
    host.set_provider(
        &provider.service,
        FakeProviderBehavior {
            fail_mode: FailMode::Clear,
            ..Default::default()
        },
    );
    register_provider(&host, provider.clone());

    run(api::dispatch(&host, services::COMPUTE, "ensure", ensure_req("s1", vec![]))).unwrap();

    let sleep_req = encode(&ComputeSessionReq {
        session_id: "s1".to_owned(),
    })
    .unwrap();
    run(api::dispatch(&host, services::COMPUTE, "sleep", sleep_req)).unwrap();
    assert!(session_compute(&host, "s1").pin.is_some());

    let unpin_req = encode(&UnpinSessionReq {
        session_id: "s1".to_owned(),
    })
    .unwrap();
    let err = run(api::dispatch(
        &host,
        services::COMPUTE,
        "unpin_session",
        unpin_req.clone(),
    ))
    .unwrap_err();
    assert_eq!(err.code, "clear_failed");
    assert!(session_compute(&host, "s1").pin.is_some());

    host.set_provider(&provider.service, FakeProviderBehavior::default());
    run(api::dispatch(&host, services::COMPUTE, "unpin_session", unpin_req)).unwrap();
    assert!(session_compute(&host, "s1").pin.is_none());
}

#[test]
fn read_only_queries_never_allocate_and_unknown_override_rejected() {
    let host = FakeHost::default();
    let provider = make_provider("alpha", ComputeTier::Container, vec![ComputeCapability::Shell]);
    host.set_provider(&provider.service, FakeProviderBehavior::default());
    register_provider(&host, provider);

    let status_req = encode(&ComputeSessionReq {
        session_id: "s1".to_owned(),
    })
    .unwrap();
    let status: ComputeStatus = serde_json::from_value(
        run(api::dispatch(&host, services::COMPUTE, "status", status_req)).unwrap(),
    )
    .unwrap();
    assert_eq!(status.state, ComputeState::None);
    assert!(!host.calls().iter().any(|call| call.ends_with(".ensure")));

    let override_req = encode(&SetSessionComputeReq {
        session_id: "s1".to_owned(),
        provider_id: Some("local".to_owned()),
    })
    .unwrap();
    let err = run(api::dispatch(
        &host,
        services::COMPUTE,
        "set_session_compute",
        override_req,
    ))
    .unwrap_err();
    assert_eq!(err.code, "unknown_provider");
}

#[test]
fn list_filters_inactive_plugins_and_max_concurrent_enforced() {
    let host = FakeHost::default();
    let active = make_provider("alpha", ComputeTier::Container, vec![ComputeCapability::Shell]);
    let inactive = make_provider("beta", ComputeTier::Container, vec![ComputeCapability::Shell]);
    host.set_provider(&active.service, FakeProviderBehavior::default());
    host.set_provider(&inactive.service, FakeProviderBehavior::default());
    register_provider(&host, active);
    register_provider(&host, inactive);
    *host.kernel.lock().unwrap() = Some(json!({
        "plugins": [
            { "id": "plugin.alpha", "state": "Active" },
            { "id": "plugin.beta", "state": "Disabled" }
        ]
    }));

    let listed: ListComputeProvidersRes = serde_json::from_value(
        run(api::dispatch(&host, services::COMPUTE, "list", Value::Null)).unwrap(),
    )
    .unwrap();
    assert_eq!(listed.providers.len(), 1);
    assert_eq!(listed.providers[0].id, "alpha");

    let policy = ComputePoolPolicy {
        isolate_first: false,
        tiers: vec![ComputePoolTier {
            provider_id: "alpha".to_owned(),
            priority: 10,
            enabled: true,
            max_concurrent: Some(1),
        }],
    };
    run(api::dispatch(
        &host,
        services::COMPUTE,
        "configure_pool",
        encode(&policy).unwrap(),
    ))
    .unwrap();

    run(api::dispatch(&host, services::COMPUTE, "ensure", ensure_req("s1", vec![]))).unwrap();
    let err = run(api::dispatch(&host, services::COMPUTE, "ensure", ensure_req("s2", vec![])))
        .unwrap_err();
    assert_eq!(err.code, "compute_unavailable");
}

fn full_capacity_behavior() -> FakeProviderBehavior {
    FakeProviderBehavior {
        capacity_response: Some(json!({
            "admission": "open",
            "available_slots": 0,
            "active_sessions": 1
        })),
        ..Default::default()
    }
}

#[test]
fn capabilities_returns_coherent_candidate_without_unioning_or_allocating() {
    let host = FakeHost::default();
    let mut files = make_provider(
        "files",
        ComputeTier::Container,
        vec![ComputeCapability::WorkspaceFiles],
    );
    files.priority = 100;
    let mut shell = make_provider("shell", ComputeTier::Container, vec![ComputeCapability::Shell]);
    shell.priority = 50;
    host.set_provider(&files.service, FakeProviderBehavior::default());
    host.set_provider(&shell.service, FakeProviderBehavior::default());
    register_provider(&host, files.clone());
    register_provider(&host, shell.clone());

    let req = encode(&SessionComputeReq {
        session_id: "s1".to_owned(),
    })
    .unwrap();
    let res: SessionCapabilitiesRes = serde_json::from_value(
        run(api::dispatch(&host, services::COMPUTE, "capabilities", req.clone())).unwrap(),
    )
    .unwrap();
    assert_eq!(res.capabilities, vec![ComputeCapability::WorkspaceFiles]);
    assert!(!host.calls().iter().any(|call| call.ends_with(".ensure")));

    host.set_provider(&files.service, full_capacity_behavior());
    let fallback: SessionCapabilitiesRes = serde_json::from_value(
        run(api::dispatch(&host, services::COMPUTE, "capabilities", req.clone())).unwrap(),
    )
    .unwrap();
    assert_eq!(fallback.capabilities, vec![ComputeCapability::Shell]);
    assert!(!host.calls().iter().any(|call| call.ends_with(".ensure")));

    host.set_provider(&shell.service, full_capacity_behavior());
    let empty: SessionCapabilitiesRes = serde_json::from_value(
        run(api::dispatch(&host, services::COMPUTE, "capabilities", req)).unwrap(),
    )
    .unwrap();
    assert!(empty.capabilities.is_empty());
}

#[test]
fn invoke_tool_dispatches_only_to_persisted_pin_service() {
    let host = FakeHost::default();
    let provider = make_provider("alpha", ComputeTier::Container, vec![ComputeCapability::Shell]);
    host.set_provider(
        &provider.service,
        FakeProviderBehavior {
            ensure_service_override: Some("service.compute.spoofed".to_owned()),
            ..Default::default()
        },
    );
    register_provider(&host, provider);

    let req = ComputeInvokeReq {
        request: InvokeToolReq {
            session_id: "s1".to_owned(),
            tool_name: "run_command".to_owned(),
            arguments: json!({ "command": "echo hi" }),
            parent_call_id: None,
        },
        min_tier: Some(ComputeTier::Container),
        required_capabilities: vec![ComputeCapability::Shell],
    };
    let output = run(api::dispatch(
        &host,
        services::COMPUTE,
        "invoke_tool",
        encode(&req).unwrap(),
    ))
    .unwrap();
    assert_eq!(output["output"], "service.compute.alpha");
    assert!(
        !host
            .calls()
            .iter()
            .any(|call| call.starts_with("service.compute.spoofed"))
    );
}

#[test]
fn same_session_isolate_pin_promotes_when_same_provider_reregisters_as_container() {
    let host = FakeHost::default();
    let isolate_provider = make_provider(
        "remote-a",
        ComputeTier::Isolate,
        vec![ComputeCapability::WorkspaceFiles],
    );
    host.set_provider(
        &isolate_provider.service,
        FakeProviderBehavior {
            tier: ComputeTier::Isolate,
            ..Default::default()
        },
    );
    register_provider(&host, isolate_provider);

    let first_req = encode(&ComputeEnsureReq {
        session_id: "s-promote".to_owned(),
        min_tier: Some(ComputeTier::Isolate),
        required_capabilities: vec![ComputeCapability::WorkspaceFiles],
    })
    .unwrap();
    let first: ComputeEnsureRes = serde_json::from_value(
        run(api::dispatch(&host, services::COMPUTE, "ensure", first_req)).unwrap(),
    )
    .unwrap();
    assert_eq!(
        (first.provider_id.as_str(), first.tier),
        ("remote-a", ComputeTier::Isolate)
    );

    let container_provider = make_provider(
        "remote-a",
        ComputeTier::Container,
        vec![
            ComputeCapability::WorkspaceFiles,
            ComputeCapability::ExecStream,
        ],
    );
    host.set_provider(
        &container_provider.service,
        FakeProviderBehavior {
            tier: ComputeTier::Container,
            generation: Some("gen-promoted".to_owned()),
            ..Default::default()
        },
    );
    register_provider(&host, container_provider);

    let promote_req = ensure_req("s-promote", vec![ComputeCapability::ExecStream]);
    let promoted: ComputeEnsureRes = serde_json::from_value(
        run(api::dispatch(&host, services::COMPUTE, "ensure", promote_req)).unwrap(),
    )
    .unwrap();
    assert_eq!(
        (promoted.provider_id.as_str(), promoted.tier),
        ("remote-a", ComputeTier::Container)
    );
    assert_eq!(promoted.generation.as_deref(), Some("gen-promoted"));

    let pin = session_compute(&host, "s-promote").pin.expect("promoted pin");
    assert_eq!((pin.provider_id.as_str(), pin.tier), ("remote-a", ComputeTier::Container));
    assert_eq!(pin.generation.as_deref(), Some("gen-promoted"));
}
