use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use nacho_contracts::compute::ComputeSessionReq;
use nacho_contracts::runtime::{
    ListRuntimesRes, METHOD_UNPIN_COMPUTE, RegisterRuntimeReq, RuntimeReadiness, RuntimeTarget,
};
use nacho_contracts::services;
use nacho_contracts::tools::CancelTurnReq;
use nacho_contracts::topics;
use nacho_kernel::{BoxFuture, Context, Kernel, KernelError, Manifest, Payload, PluginInstance};
use serde_json::{Value, json};

use super::{block_on, target};
use crate::native::RuntimeRegistryNativePlugin;

#[derive(Default)]
struct MemoryStorage {
    kv: Mutex<BTreeMap<(String, String), Value>>,
    events: Arc<Mutex<Vec<Value>>>,
}

impl PluginInstance for MemoryStorage {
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
            let _ = ctx.subscribe(topics::UI_UPDATED)?;
            Ok(())
        })
    }

    fn on_event<'a>(
        &'a self,
        _topic: &'a str,
        payload: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            if let Ok(val) = payload.parse_json::<Value>() {
                self.events.lock().unwrap().push(val);
            }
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
                    self.kv
                        .lock()
                        .unwrap()
                        .insert((ns, key), val["value"].clone());
                    Payload::json(&Value::Null)
                }
                "kv_delete" => {
                    let ns = val["namespace"].as_str().unwrap_or_default().to_owned();
                    let key = val["key"].as_str().unwrap_or_default().to_owned();
                    self.kv.lock().unwrap().remove(&(ns, key));
                    Payload::json(&Value::Null)
                }
                other => Err(KernelError::plugin("unknown_method", other)),
            }
        })
    }
}

async fn boot_kernel(registry: RuntimeRegistryNativePlugin) -> (Kernel, Arc<Mutex<Vec<Value>>>) {
    let kernel = Kernel::new();
    let storage = Arc::new(MemoryStorage::default());
    let events = Arc::clone(&storage.events);
    kernel
        .register_plugin(storage, Payload::empty())
        .await
        .unwrap();
    kernel
        .register_plugin(Arc::new(registry), Payload::empty())
        .await
        .unwrap();
    (kernel, events)
}

async fn register_native(kernel: &Kernel, item: RuntimeTarget) -> Value {
    let req = RegisterRuntimeReq { target: item };
    kernel
        .call_service(services::RUNTIMES, "register", Payload::json(&req).unwrap())
        .await
        .unwrap()
        .parse_json()
        .unwrap()
}

async fn list_ids(kernel: &Kernel) -> Vec<String> {
    let res: ListRuntimesRes = kernel
        .call_service(services::RUNTIMES, "list", Payload::empty())
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    res.runtimes.into_iter().map(|rt| rt.id).collect()
}

#[test]
fn default_registry_allows_any_runtime_id() {
    block_on(async {
        let (kernel, events) = boot_kernel(RuntimeRegistryNativePlugin::new()).await;
        register_native(
            &kernel,
            target(
                "local",
                "nacho.runtime.local",
                "service.runtime.local",
                50,
                RuntimeReadiness::Ready,
            ),
        )
        .await;
        register_native(
            &kernel,
            target(
                "remote-a",
                "nacho.runtime.remote_a",
                "service.runtime.remote_a",
                60,
                RuntimeReadiness::Ready,
            ),
        )
        .await;
        register_native(
            &kernel,
            target(
                "remote-b",
                "nacho.runtime.remote_b",
                "service.runtime.remote_b",
                70,
                RuntimeReadiness::Ready,
            ),
        )
        .await;
        let ids = list_ids(&kernel).await;
        assert_eq!(ids, vec!["remote-b", "remote-a", "local"]);
        assert_eq!(events.lock().unwrap().len(), 3);
    });
}

#[test]
fn allowlist_refuses_disallowed_runtime_without_storing_or_emitting() {
    block_on(async {
        let registry = RuntimeRegistryNativePlugin::new().with_allowed_runtime_ids(["local"]);
        let (kernel, events) = boot_kernel(registry).await;

        register_native(
            &kernel,
            target(
                "local",
                "nacho.runtime.local",
                "service.runtime.local",
                50,
                RuntimeReadiness::Ready,
            ),
        )
        .await;
        assert_eq!(events.lock().unwrap().len(), 1);
        events.lock().unwrap().clear();

        let refused = register_native(
            &kernel,
            target(
                "remote-a",
                "nacho.runtime.remote_a",
                "service.runtime.remote_a",
                60,
                RuntimeReadiness::Ready,
            ),
        )
        .await;
        assert_eq!(refused, json!({ "registered": false }));
        assert_eq!(list_ids(&kernel).await, vec!["local"]);
        assert!(events.lock().unwrap().is_empty());

        let refused_again = register_native(
            &kernel,
            target(
                "remote-a",
                "nacho.runtime.remote_a",
                "service.runtime.remote_a",
                60,
                RuntimeReadiness::Ready,
            ),
        )
        .await;
        assert_eq!(refused_again, json!({ "registered": false }));
        assert_eq!(list_ids(&kernel).await, vec!["local"]);
        assert!(events.lock().unwrap().is_empty());
    });
}

struct ActiveRemoteReceiver {
    calls: Arc<Mutex<Vec<String>>>,
}

impl PluginInstance for ActiveRemoteReceiver {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "nacho.runtime.remote_a".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec!["service.runtime.remote_a".to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service("service.runtime.remote_a")?;
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        _service: &'a str,
        method: &'a str,
        _input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            self.calls.lock().unwrap().push(method.to_owned());
            Payload::json(&Value::Null)
        })
    }
}

struct FakeKernelControl;

impl PluginInstance for FakeKernelControl {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.kernel.control".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![services::KERNEL_CONTROL.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service(services::KERNEL_CONTROL)?;
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        _service: &'a str,
        _method: &'a str,
        _input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            Payload::json(&json!({
                "plugins": [
                    { "id": "nacho.runtime.local", "state": "Active" },
                    { "id": "nacho.runtime.remote_a", "state": "Active" }
                ]
            }))
        })
    }
}

async fn boot_reloaded_allowlist_kernel() -> (
    Kernel,
    Arc<MemoryStorage>,
    Arc<Mutex<Vec<String>>>,
) {
    let storage = Arc::new(MemoryStorage::default());
    storage.kv.lock().unwrap().insert(
        ("runtimes".to_owned(), "targets".to_owned()),
        json!({
            "local": target("local", "nacho.runtime.local", "service.runtime.local", 50, RuntimeReadiness::Ready),
            "remote-a": target("remote-a", "nacho.runtime.remote_a", "service.runtime.remote_a", 60, RuntimeReadiness::Ready),
        }),
    );
    storage.kv.lock().unwrap().insert(
        ("runtime_threads".to_owned(), "s-old".to_owned()),
        json!("remote-a"),
    );

    let calls = Arc::new(Mutex::new(Vec::new()));
    let kernel = Kernel::new();
    kernel
        .register_plugin(Arc::clone(&storage) as Arc<dyn PluginInstance>, Payload::empty())
        .await
        .unwrap();
    kernel
        .register_plugin(Arc::new(FakeKernelControl), Payload::empty())
        .await
        .unwrap();
    kernel
        .register_plugin(
            Arc::new(ActiveRemoteReceiver {
                calls: Arc::clone(&calls),
            }),
            Payload::empty(),
        )
        .await
        .unwrap();
    kernel
        .register_plugin(
            Arc::new(RuntimeRegistryNativePlugin::new().with_allowed_runtime_ids(["local"])),
            Payload::empty(),
        )
        .await
        .unwrap();
    (kernel, storage, calls)
}

async fn assert_refused(kernel: &Kernel, method: &str, body: Value) {
    let err = kernel
        .call_service(services::RUNTIMES, method, Payload::json(&body).unwrap())
        .await
        .unwrap_err();
    assert!(
        matches!(err, KernelError::Plugin { ref code, .. } if code == "runtime_not_allowed"),
        "expected runtime_not_allowed for {method}, got {err:?}"
    );
}

#[test]
fn allowlist_blocks_strict_turns_and_writes_while_allowing_cancel_and_unpin_cleanup() {
    block_on(async {
        let (kernel, storage, calls) = boot_reloaded_allowlist_kernel().await;

        assert_refused(
            &kernel,
            "run_turn",
            json!({
                "session_id": "s-old",
                "prompt": "hi",
                "model_config": { "provider": "p", "model": "m" },
                "expected_runtime_id": "remote-a"
            }),
        )
        .await;
        assert_refused(
            &kernel,
            "resume",
            json!({ "session_id": "s-old", "expected_runtime_id": "remote-a" }),
        )
        .await;
        assert_refused(&kernel, "set_default", json!({ "runtime_id": "remote-a" })).await;
        assert_refused(
            &kernel,
            "set_thread_runtime",
            json!({ "session_id": "s-new", "runtime_id": "remote-a" }),
        )
        .await;

        assert!(calls.lock().unwrap().is_empty());
        assert!(storage.events.lock().unwrap().is_empty());
        {
            let kv = storage.kv.lock().unwrap();
            assert!(!kv.contains_key(&("runtimes".to_owned(), "default".to_owned())));
            assert!(!kv.contains_key(&("runtime_threads".to_owned(), "s-new".to_owned())));
        }

        let cancel_body = Payload::json(&CancelTurnReq {
            session_id: "s-old".to_owned(),
        })
        .unwrap();
        kernel
            .call_service(services::RUNTIMES, "cancel_turn", cancel_body)
            .await
            .unwrap();
        let unpin_body = Payload::json(&ComputeSessionReq {
            session_id: "s-old".to_owned(),
        })
        .unwrap();
        kernel
            .call_service(services::RUNTIMES, METHOD_UNPIN_COMPUTE, unpin_body)
            .await
            .unwrap();
        assert_eq!(
            *calls.lock().unwrap(),
            vec!["cancel_turn".to_owned(), METHOD_UNPIN_COMPUTE.to_owned()]
        );
    });
}

struct LocalReceiver {
    calls: Arc<Mutex<Vec<String>>>,
}

impl PluginInstance for LocalReceiver {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "nacho.runtime.local".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec!["service.runtime.local".to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service("service.runtime.local")?;
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        _service: &'a str,
        method: &'a str,
        _input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            self.calls.lock().unwrap().push(method.to_owned());
            Payload::json(&Value::Null)
        })
    }
}

struct OnlyLocalActiveKernelControl;

impl PluginInstance for OnlyLocalActiveKernelControl {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.kernel.control".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![services::KERNEL_CONTROL.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service(services::KERNEL_CONTROL)?;
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        _service: &'a str,
        _method: &'a str,
        _input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            Payload::json(&json!({
                "plugins": [
                    { "id": "nacho.runtime.local", "state": "Active" },
                    { "id": "nacho.runtime.remote_a", "state": "Disabled" }
                ]
            }))
        })
    }
}

#[test]
fn cancel_turn_on_disabled_denied_owner_fails_without_falling_back_to_local() {
    block_on(async {
        let storage = Arc::new(MemoryStorage::default());
        storage.kv.lock().unwrap().insert(
            ("runtimes".to_owned(), "targets".to_owned()),
            json!({
                "local": target("local", "nacho.runtime.local", "service.runtime.local", 50, RuntimeReadiness::Ready),
                "remote-a": target("remote-a", "nacho.runtime.remote_a", "service.runtime.remote_a", 60, RuntimeReadiness::Ready),
            }),
        );
        storage.kv.lock().unwrap().insert(
            ("runtime_threads".to_owned(), "s-old".to_owned()),
            json!("remote-a"),
        );

        let local_calls = Arc::new(Mutex::new(Vec::new()));
        let kernel = Kernel::new();
        kernel
            .register_plugin(storage, Payload::empty())
            .await
            .unwrap();
        kernel
            .register_plugin(Arc::new(OnlyLocalActiveKernelControl), Payload::empty())
            .await
            .unwrap();
        kernel
            .register_plugin(
                Arc::new(LocalReceiver {
                    calls: Arc::clone(&local_calls),
                }),
                Payload::empty(),
            )
            .await
            .unwrap();
        kernel
            .register_plugin(
                Arc::new(RuntimeRegistryNativePlugin::new().with_allowed_runtime_ids(["local"])),
                Payload::empty(),
            )
            .await
            .unwrap();

        for (method, body) in [
            ("cancel_turn", json!({ "session_id": "s-old" })),
            ("turn_status", json!({ "session_id": "s-old" })),
            ("steer", json!({ "session_id": "s-old", "content": "nudge" })),
        ] {
            let err = kernel
                .call_service(services::RUNTIMES, method, Payload::json(&body).unwrap())
                .await
                .unwrap_err();
            assert!(
                matches!(err, KernelError::Plugin { ref code, .. } if code == "runtime_unavailable"),
                "expected runtime_unavailable for {method}, got {err:?}"
            );
        }
        assert!(local_calls.lock().unwrap().is_empty());
    });
}
