use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use nacho_contracts::runtime::{
    ListRuntimesRes, RegisterRuntimeReq, RuntimeReadiness, RuntimeTarget,
};
use nacho_contracts::services;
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
