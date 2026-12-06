#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{Arc, Mutex};

use nacho_contracts::services;
use nacho_kernel::{BoxFuture, Context, Kernel, KernelError, Manifest, Payload, PluginInstance};
use serde_json::{Value, json};

use crate::compute_ops::{unpin_session, validate_session_segment};

fn run<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    loop {
        if let std::task::Poll::Ready(out) = future.as_mut().poll(&mut cx) {
            return out;
        }
    }
}

#[derive(Default)]
struct FakeStorage {
    kv: Mutex<BTreeMap<(String, String), Value>>,
}

impl PluginInstance for FakeStorage {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.storage".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![services::STORAGE.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service(services::STORAGE)?;
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        _service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            let val: Value = input.parse_json()?;
            match method {
                "kv_get" => {
                    let ns = val["namespace"].as_str().unwrap_or_default().to_owned();
                    let key = val["key"].as_str().unwrap_or_default().to_owned();
                    let found = self.kv.lock().unwrap().get(&(ns, key)).cloned();
                    Payload::json(&json!({ "value": found }))
                }
                "kv_put" => {
                    let ns = val["namespace"].as_str().unwrap_or_default().to_owned();
                    let key = val["key"].as_str().unwrap_or_default().to_owned();
                    self.kv.lock().unwrap().insert((ns, key), val["value"].clone());
                    Payload::json(&Value::Null)
                }
                "kv_delete" => {
                    let ns = val["namespace"].as_str().unwrap_or_default().to_owned();
                    let key = val["key"].as_str().unwrap_or_default().to_owned();
                    self.kv.lock().unwrap().remove(&(ns, key));
                    Payload::json(&Value::Null)
                }
                "kv_list" => {
                    let ns = val["namespace"].as_str().unwrap_or_default();
                    let prefix = val["prefix"].as_str().unwrap_or_default();
                    let entries: Vec<Value> = self
                        .kv
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|((n, k), _)| n == ns && k.starts_with(prefix))
                        .map(|((_, k), v)| json!({ "key": k, "value": v }))
                        .collect();
                    Payload::json(&json!({ "entries": entries }))
                }
                other => Err(KernelError::plugin("unknown_method", other)),
            }
        })
    }
}

#[derive(Default)]
struct FakeCfProvider {
    fail_clear: Mutex<bool>,
    clear_calls: Mutex<Vec<String>>,
}

impl PluginInstance for FakeCfProvider {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.cf.provider".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec!["service.compute.cloudflare".to_owned()],
            requires: vec![services::COMPUTE.to_owned()],
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service("service.compute.cloudflare")?;
            let reg = json!({
                "provider": {
                    "id": "cloudflare",
                    "plugin_id": "test.cf.provider",
                    "service": "service.compute.cloudflare",
                    "label": "CF",
                    "description": "CF",
                    "tier": "container",
                    "priority": 60,
                    "admission": "open",
                    "capabilities": ["workspace_files", "shell"]
                }
            });
            let _ = ctx
                .call_service(services::COMPUTE, "register", Payload::json(&reg)?)
                .await?;
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        _service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            let val: Value = input.parse_json()?;
            let sid = val["session_id"].as_str().unwrap_or_default().to_owned();
            match method {
                "capacity" => Payload::json(&json!({
                    "admission": "open",
                    "available_slots": null,
                    "active_sessions": 0
                })),
                "ensure" => Payload::json(&json!({
                    "session_id": sid,
                    "provider_id": "cloudflare",
                    "service": "service.compute.cloudflare",
                    "tier": "container",
                    "generation": "gen-1",
                    "capabilities": ["workspace_files", "shell"]
                })),
                "clear" => {
                    self.clear_calls.lock().unwrap().push(sid);
                    if *self.fail_clear.lock().unwrap() {
                        return Err(KernelError::plugin("clear_failed", "r2 error"));
                    }
                    Payload::json(&Value::Null)
                }
                other => Err(KernelError::plugin("unknown_method", other)),
            }
        })
    }
}

#[test]
fn unpin_session_clears_pin_on_success_and_retains_pin_on_provider_clear_failure() {
    let kernel = Kernel::new();
    let storage = Arc::new(FakeStorage::default());
    let registry = Arc::new(nacho_compute_registry::ComputeRegistryNativePlugin::new());
    let provider = Arc::new(FakeCfProvider::default());
    run(kernel.register_plugin(storage, Payload::empty())).unwrap();
    run(kernel.register_plugin(registry, Payload::empty())).unwrap();
    run(kernel.register_plugin(provider.clone(), Payload::empty())).unwrap();

    let ensure_req = json!({ "session_id": "s-do", "required_capabilities": ["shell"] });
    let _ = run(kernel.call_service(
        services::COMPUTE,
        "ensure",
        Payload::json(&ensure_req).unwrap(),
    ))
    .unwrap();

    *provider.fail_clear.lock().unwrap() = true;
    let err = run(unpin_session(&kernel, "s-do")).unwrap_err();
    assert!(matches!(err, KernelError::Plugin { ref code, .. } if code == "clear_failed"));
    let still_pinned: Value = run(kernel.call_service(
        services::COMPUTE,
        "get_session_compute",
        Payload::json(&json!({ "session_id": "s-do" })).unwrap(),
    ))
    .unwrap()
    .parse_json()
    .unwrap();
    assert_eq!(still_pinned["pin"]["provider_id"], json!("cloudflare"));

    *provider.fail_clear.lock().unwrap() = false;
    let _ = run(unpin_session(&kernel, "s-do")).unwrap();
    let after_unpin: Value = run(kernel.call_service(
        services::COMPUTE,
        "get_session_compute",
        Payload::json(&json!({ "session_id": "s-do" })).unwrap(),
    ))
    .unwrap()
    .parse_json()
    .unwrap();
    assert!(after_unpin["pin"].is_null());
    assert_eq!(provider.clear_calls.lock().unwrap().len(), 2);
}

#[test]
fn validate_session_segment_rejects_non_unreserved_session_ids() {
    for bad in [
        "",
        ".",
        "..",
        "a/b",
        "a\\b",
        "a?x=1",
        "a#frag",
        "a%2fb",
        "has space",
        "ses-é",
    ] {
        let err = validate_session_segment(bad).unwrap_err();
        assert!(
            matches!(err, KernelError::Plugin { ref code, .. } if code == "invalid_session_id"),
            "case {bad:?}: {err:?}"
        );
    }
    assert!(validate_session_segment("ses_01M94HS9V0B33B7TGSA79NJ1VX.v1~a-b").is_ok());
}
