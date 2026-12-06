#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Mutex;

use nacho_contracts::agent::{RunTurnReq, TurnRes};
use nacho_contracts::runtime::{
    ListRuntimesRes, ListThreadRuntimesRes, RuntimeReadiness, RuntimeTarget, ThreadRuntimeRes,
};
use nacho_contracts::services;
use nacho_contracts::storage::{KvDeleteReq, KvGetReq, KvListReq, KvPutReq};
use nacho_contracts::topics;
use serde_json::{Value, json};

use crate::api;
use crate::host::{Host, HostError, HostFuture};
use crate::manifest::ID;
use crate::native::RuntimeRegistryNativePlugin;

mod allowlist;
mod lifecycle;
mod strict_dispatch;
mod switch_guard;
mod unpin_compute;

#[derive(Default)]
struct FakeHost {
    store: Mutex<BTreeMap<(String, String), Value>>,
    calls: Mutex<Vec<String>>,
    emitted: Mutex<Vec<String>>,
    kernel: Mutex<Option<Value>>,
    bindings: Mutex<Vec<Option<Value>>>,
    compute_pins: Mutex<BTreeMap<String, Value>>,
    compute_error: Mutex<Option<HostError>>,
    remote_compute: Mutex<BTreeMap<String, Result<Value, HostError>>>,
}

impl FakeHost {
    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match (service, method) {
            (services::STORAGE, "kv_get") => self.kv_get(input),
            (services::STORAGE, "kv_put") => self.kv_put(input),
            (services::STORAGE, "kv_delete") => self.kv_delete(input),
            (services::STORAGE, "kv_list") => self.kv_list(input),
            (services::KERNEL_CONTROL, "status") => self.kernel_status(),
            (services::COMPUTE, "get_session_compute") => self.get_session_compute(input),
            ("service.runtime.local", "run_turn") => {
                self.record_binding(&input);
                Ok(turn_response(input))
            }
            ("service.runtime.remote" | "service.runtime.cloudflare", "run_turn") => {
                Ok(turn_response(input))
            }
            ("service.runtime.local" | "service.runtime.remote" | "service.runtime.cloudflare", "resume") => {
                Ok(turn_response(input))
            }
            ("service.runtime.remote" | "service.runtime.cloudflare", "get_session_compute") => {
                self.remote_session_compute(service, input)
            }
            ("service.runtime.local" | "service.runtime.remote" | "service.runtime.cloudflare", "unpin_compute") => {
                if let Some(error) = self
                    .compute_error
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .clone()
                {
                    return Err(error);
                }
                Ok(Value::Null)
            }
            ("service.runtime.local" | "service.runtime.remote", "steer") => {
                Ok(json!({ "queued": 1 }))
            }
            ("service.runtime.local" | "service.runtime.remote", "cancel_turn") => Ok(Value::Null),
            ("service.runtime.local" | "service.runtime.remote", "turn_status") => Ok(json!({
                "session_id": input["session_id"],
                "running": service == "service.runtime.remote",
                "step": 0
            })),
            ("service.runtime.bare", "steer" | "cancel_turn" | "turn_status") => {
                Err(HostError::new("unknown_method", "unsupported call"))
            }
            (services::LOOP, "steer") => Ok(json!({ "queued": 2 })),
            (services::LOOP, "cancel_turn") => Ok(Value::Null),
            (services::LOOP, "turn_status") => Ok(json!({
                "session_id": input["session_id"],
                "running": true,
                "step": 0
            })),
            _ => Err(HostError::new("unknown", "unknown call")),
        }
    }

    fn get_session_compute(&self, input: Value) -> Result<Value, HostError> {
        if let Some(error) = self
            .compute_error
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
        {
            return Err(error);
        }
        let session_id = input["session_id"].as_str().unwrap_or_default().to_owned();
        let pin = self
            .compute_pins
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&session_id)
            .cloned();
        Ok(json!({
            "session_id": session_id,
            "override_provider_id": null,
            "pin": pin
        }))
    }

    fn remote_session_compute(&self, service: &str, input: Value) -> Result<Value, HostError> {
        if let Some(result) = self
            .remote_compute
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(service)
            .cloned()
        {
            return result;
        }
        Ok(json!({
            "session_id": input["session_id"],
            "override_provider_id": null,
            "pin": null
        }))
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

    fn kernel_status(&self) -> Result<Value, HostError> {
        self.kernel
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
            .ok_or_else(|| HostError::new("missing", "kernel control is absent"))
    }

    fn stored(&self, namespace: &str, key: &str) -> Option<Value> {
        self.store
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&(namespace.to_owned(), key.to_owned()))
            .cloned()
    }

    fn record_binding(&self, input: &Value) {
        let session = input
            .get("session_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let assigned = self
            .store
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&("runtime_threads".to_owned(), session.to_owned()))
            .cloned();
        self.bindings
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(assigned);
    }

    fn bindings(&self) -> Vec<Option<Value>> {
        self.bindings
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn calls(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn emitted(&self) -> Vec<String> {
        self.emitted
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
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
            .push(format!("{service}.{method}"));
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

fn call(host: &FakeHost, method: &str, input: Value) -> Result<Value, HostError> {
    block_on(api::dispatch(host, services::RUNTIMES, method, input))
}

fn ok(host: &FakeHost, method: &str, input: Value) -> Value {
    call(host, method, input).expect("dispatch")
}

fn with_kernel(status: Option<Value>) -> FakeHost {
    FakeHost {
        kernel: Mutex::new(status),
        ..FakeHost::default()
    }
}

fn target(
    id: &str,
    plugin_id: &str,
    service: &str,
    priority: i32,
    readiness: RuntimeReadiness,
) -> RuntimeTarget {
    RuntimeTarget {
        id: id.to_owned(),
        plugin_id: plugin_id.to_owned(),
        service: service.to_owned(),
        label: id.to_owned(),
        icon: "icon".to_owned(),
        description: "description".to_owned(),
        priority,
        readiness,
        status_detail: None,
        connect_action: None,
        connect_label: None,
        disconnect_action: None,
        deploy_plan: None,
        auth_prompt: None,
        inventory: None,
    }
}

fn register(host: &FakeHost, target: RuntimeTarget) {
    let _ = ok(host, "register", json!({ "target": target }));
}

#[test]
fn register_persists_and_lists_sorted_targets() {
    let host = FakeHost::default();
    register(
        &host,
        target(
            "local",
            "nacho.runtime.local",
            "service.runtime.local",
            50,
            RuntimeReadiness::Ready,
        ),
    );
    register(
        &host,
        target(
            "cloudflare",
            "nacho.runtime.cloudflare",
            "service.runtime.cloudflare",
            100,
            RuntimeReadiness::Ready,
        ),
    );
    let listed: ListRuntimesRes = decode(ok(&host, "list", Value::Null)).expect("list");
    let ids: Vec<String> = listed.runtimes.iter().map(|item| item.id.clone()).collect();
    assert_eq!(ids, vec!["cloudflare".to_owned(), "local".to_owned()]);
    assert_eq!(listed.default_runtime_id, "local");
    assert_eq!(host.emitted(), vec![topics::UI_UPDATED.to_owned(); 2]);
}

#[test]
fn unregister_removes_target_and_emits() {
    let host = FakeHost::default();
    register(
        &host,
        target(
            "local",
            "nacho.runtime.local",
            "service.runtime.local",
            50,
            RuntimeReadiness::Ready,
        ),
    );
    let _ = ok(&host, "unregister", json!({ "id": "local" }));
    let listed: ListRuntimesRes = decode(ok(&host, "list", Value::Null)).expect("list");
    assert!(listed.runtimes.is_empty());
    assert_eq!(listed.default_runtime_id, "local");
    assert_eq!(host.emitted().len(), 2);
}

#[test]
fn list_keeps_only_active_plugins() {
    let host = with_kernel(Some(json!({
        "plugins": [
            { "id": "nacho.runtime.local", "state": "Active" },
            { "id": "nacho.runtime.cloudflare", "state": "Loaded" }
        ]
    })));
    register(
        &host,
        target(
            "local",
            "nacho.runtime.local",
            "service.runtime.local",
            50,
            RuntimeReadiness::Ready,
        ),
    );
    register(
        &host,
        target(
            "cloudflare",
            "nacho.runtime.cloudflare",
            "service.runtime.cloudflare",
            100,
            RuntimeReadiness::Ready,
        ),
    );
    let listed: ListRuntimesRes = decode(ok(&host, "list", Value::Null)).expect("list");
    let ids: Vec<String> = listed.runtimes.iter().map(|item| item.id.clone()).collect();
    assert_eq!(ids, vec!["local".to_owned()]);
    assert_eq!(listed.default_runtime_id, "local");
}

#[test]
fn list_keeps_targets_when_kernel_control_is_absent() {
    let host = FakeHost::default();
    register(
        &host,
        target(
            "local",
            "nacho.runtime.local",
            "service.runtime.local",
            50,
            RuntimeReadiness::NeedsAuth,
        ),
    );
    let listed: ListRuntimesRes = decode(ok(&host, "list", Value::Null)).expect("list");
    assert_eq!(listed.runtimes.len(), 1);
}

#[test]
fn run_turn_pins_thread_to_first_ready_runtime() {
    let host = FakeHost::default();
    register(
        &host,
        target(
            "cloudflare",
            "nacho.runtime.cloudflare",
            "service.runtime.cloudflare",
            100,
            RuntimeReadiness::NeedsAuth,
        ),
    );
    register(
        &host,
        target(
            "local",
            "nacho.runtime.local",
            "service.runtime.local",
            50,
            RuntimeReadiness::Ready,
        ),
    );
    let input = json!({
        "session_id": "s1",
        "prompt": "hi",
        "model_config": { "provider": "p", "model": "m" }
    });
    let _: TurnRes = decode(ok(&host, "run_turn", input)).expect("turn");
    assert!(
        host.calls()
            .contains(&"service.runtime.local.run_turn".to_owned())
    );
    assert_eq!(host.stored("runtime_threads", "s1"), Some(json!("local")));
    let listed: ListThreadRuntimesRes =
        decode(ok(&host, "list_thread_runtimes", Value::Null)).expect("assignments");
    assert_eq!(listed.assignments.get("s1"), Some(&"local".to_owned()));
}

#[test]
fn get_thread_runtime_prefers_assignment_then_default() {
    let host = FakeHost::default();
    register(
        &host,
        target(
            "local",
            "nacho.runtime.local",
            "service.runtime.local",
            50,
            RuntimeReadiness::Ready,
        ),
    );
    register(
        &host,
        target(
            "cloudflare",
            "nacho.runtime.cloudflare",
            "service.runtime.cloudflare",
            100,
            RuntimeReadiness::Ready,
        ),
    );
    let defaulted: ThreadRuntimeRes = decode(ok(
        &host,
        "get_thread_runtime",
        json!({ "session_id": "s1" }),
    ))
    .expect("runtime");
    assert_eq!(defaulted.runtime_id, "local");
    let _ = ok(
        &host,
        "set_thread_runtime",
        json!({ "session_id": "s1", "runtime_id": "cloudflare" }),
    );
    let assigned: ThreadRuntimeRes = decode(ok(
        &host,
        "get_thread_runtime",
        json!({ "session_id": "s1" }),
    ))
    .expect("runtime");
    assert_eq!(assigned.runtime_id, "cloudflare");
}

#[test]
fn set_default_persists() {
    let host = FakeHost::default();
    register(
        &host,
        target(
            "local",
            "nacho.runtime.local",
            "service.runtime.local",
            50,
            RuntimeReadiness::Ready,
        ),
    );
    let _ = ok(&host, "set_default", json!({ "runtime_id": "local" }));
    let listed: ListRuntimesRes = decode(ok(&host, "list", Value::Null)).expect("list");
    assert_eq!(listed.default_runtime_id, "local");
    assert_eq!(host.emitted().len(), 2);
}

#[test]
fn resume_forwards_to_resolved_runtime() {
    let host = FakeHost::default();
    register(
        &host,
        target(
            "local",
            "nacho.runtime.local",
            "service.runtime.local",
            50,
            RuntimeReadiness::Ready,
        ),
    );
    let _ = ok(
        &host,
        "resume",
        json!({ "session_id": "s2", "step_budget": 2 }),
    );
    assert!(
        host.calls()
            .contains(&"service.runtime.local.resume".to_owned())
    );
}

#[test]
fn unknown_method_is_rejected() {
    let host = FakeHost::default();
    let error = call(&host, "missing", Value::Null).expect_err("error");
    assert_eq!(error.code, "unknown_method");
}

#[test]
fn native_manifest_matches_registry_contract() {
    use nacho_kernel::PluginInstance;
    let plugin = RuntimeRegistryNativePlugin::new();
    let manifest = plugin.describe();
    assert_eq!(manifest.id, ID);
    assert_eq!(manifest.provides, vec![services::RUNTIMES.to_owned()]);
    assert_eq!(manifest.requires, vec![services::STORAGE.to_owned()]);
    let request: RunTurnReq = serde_json::from_value(json!({
        "session_id": "s",
        "prompt": "p",
        "model_config": { "provider": "p", "model": "m" }
    }))
    .expect("request");
    assert_eq!(request.session_id, "s");
}

#[test]
fn effective_default_uses_local_until_explicitly_switched() {
    let host = FakeHost::default();
    register_standard_pair(&host);
    let listed: ListRuntimesRes = decode(ok(&host, "list", Value::Null)).expect("list");
    assert_eq!(listed.default_runtime_id, "local");
    let thread: ThreadRuntimeRes = decode(ok(
        &host,
        "get_thread_runtime",
        json!({ "session_id": "unassigned" }),
    ))
    .expect("runtime");
    assert_eq!(thread.runtime_id, "local");

    let _ = ok(&host, "set_default", json!({ "runtime_id": "cloudflare" }));
    let listed: ListRuntimesRes = decode(ok(&host, "list", Value::Null)).expect("list");
    assert_eq!(listed.default_runtime_id, "cloudflare");
    let thread: ThreadRuntimeRes = decode(ok(
        &host,
        "get_thread_runtime",
        json!({ "session_id": "unassigned" }),
    ))
    .expect("runtime");
    assert_eq!(thread.runtime_id, "cloudflare");
}

#[test]
fn run_turn_binds_thread_before_forwarding_and_emits() {
    let host = FakeHost::default();
    register(
        &host,
        target(
            "local",
            "nacho.runtime.local",
            "service.runtime.local",
            50,
            RuntimeReadiness::Ready,
        ),
    );
    let input = json!({
        "session_id": "s1",
        "prompt": "hi",
        "model_config": { "provider": "p", "model": "m" }
    });
    let _: TurnRes = decode(ok(&host, "run_turn", input)).expect("turn");
    assert_eq!(host.bindings(), vec![Some(json!("local"))]);
    assert_eq!(host.stored("runtime_threads", "s1"), Some(json!("local")));
    assert!(host.emitted().contains(&topics::UI_UPDATED.to_owned()));
}

#[test]
fn set_thread_runtime_persists_and_emits_for_assignment() {
    let host = FakeHost::default();
    register(
        &host,
        target(
            "local",
            "nacho.runtime.local",
            "service.runtime.local",
            50,
            RuntimeReadiness::Ready,
        ),
    );
    let before = host.emitted().len();
    let _ = ok(
        &host,
        "set_thread_runtime",
        json!({ "session_id": "s1", "runtime_id": "local" }),
    );
    assert_eq!(host.stored("runtime_threads", "s1"), Some(json!("local")));
    assert_eq!(host.emitted().len(), before + 1);
    assert_eq!(host.emitted().last(), Some(&topics::UI_UPDATED.to_owned()));
}

#[test]
fn list_thread_runtimes_keeps_only_registered_assignments() {
    let host = FakeHost::default();
    register(
        &host,
        target(
            "local",
            "nacho.runtime.local",
            "service.runtime.local",
            50,
            RuntimeReadiness::Ready,
        ),
    );
    let _ = ok(
        &host,
        "set_thread_runtime",
        json!({ "session_id": "s1", "runtime_id": "local" }),
    );
    let _ = ok(
        &host,
        "set_thread_runtime",
        json!({ "session_id": "s2", "runtime_id": "ghost" }),
    );
    let listed: ListThreadRuntimesRes =
        decode(ok(&host, "list_thread_runtimes", Value::Null)).expect("assignments");
    assert_eq!(listed.assignments.get("s1"), Some(&"local".to_owned()));
    assert!(!listed.assignments.contains_key("s2"));
}

#[test]
fn get_thread_runtime_preserves_assigned_runtime_id_when_bound_runtime_is_disabled() {
    let host = with_kernel(Some(json!({
        "plugins": [
            { "id": "nacho.runtime.local", "state": "Active" },
            { "id": "nacho.runtime.cloudflare", "state": "Active" }
        ]
    })));
    register_standard_pair(&host);

    let unbound: ThreadRuntimeRes = decode(ok(
        &host,
        "get_thread_runtime",
        json!({ "session_id": "s-unbound" }),
    ))
    .expect("unbound");
    assert_eq!(unbound.runtime_id, "local");
    assert_eq!(unbound.assigned_runtime_id, None);

    let _ = ok(
        &host,
        "set_thread_runtime",
        json!({ "session_id": "s-cf", "runtime_id": "cloudflare" }),
    );
    let active: ThreadRuntimeRes = decode(ok(
        &host,
        "get_thread_runtime",
        json!({ "session_id": "s-cf" }),
    ))
    .expect("active");
    assert_eq!(active.runtime_id, "cloudflare");
    assert_eq!(active.assigned_runtime_id.as_deref(), Some("cloudflare"));

    *host.kernel.lock().unwrap() = Some(json!({
        "plugins": [
            { "id": "nacho.runtime.local", "state": "Active" },
            { "id": "nacho.runtime.cloudflare", "state": "Disabled" }
        ]
    }));
    let disabled: ThreadRuntimeRes = decode(ok(
        &host,
        "get_thread_runtime",
        json!({ "session_id": "s-cf" }),
    ))
    .expect("disabled");
    assert_eq!(disabled.runtime_id, "local");
    assert_eq!(disabled.assigned_runtime_id.as_deref(), Some("cloudflare"));
}

fn register_neutral_pair(host: &FakeHost) {
    register(
        host,
        target(
            "local",
            "nacho.runtime.local",
            "service.runtime.local",
            50,
            RuntimeReadiness::Ready,
        ),
    );
    register(
        host,
        target(
            "remote-a",
            "nacho.runtime.remote",
            "service.runtime.remote",
            100,
            RuntimeReadiness::Ready,
        ),
    );
}

fn register_standard_pair(host: &FakeHost) {
    register(
        host,
        target(
            "local",
            "nacho.runtime.local",
            "service.runtime.local",
            50,
            RuntimeReadiness::Ready,
        ),
    );
    register(
        host,
        target(
            "cloudflare",
            "nacho.runtime.cloudflare",
            "service.runtime.cloudflare",
            100,
            RuntimeReadiness::Ready,
        ),
    );
}

fn turn_response(input: Value) -> Value {
    let session_id = input
        .get("session_id")
        .and_then(Value::as_str)
        .unwrap_or("session")
        .to_owned();
    json!({
        "session_id": session_id,
        "turn_id": 7,
        "step": 1,
        "phase": { "phase": "completed", "answer": "done" },
        "steps_executed": 1
    })
}
