#[cfg(not(target_arch = "wasm32"))]
use std::collections::HashMap;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::Arc;
use std::sync::Mutex;

use nacho_contracts::services;
use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};
use serde_json::Value;

use crate::api;
#[cfg(not(target_arch = "wasm32"))]
use crate::host::PlacementGuard;
use crate::host::{Host, HostError, HostFuture};
use crate::manifest::{ID, PROVIDES, REQUIRES, VERSION};

#[cfg(not(target_arch = "wasm32"))]
#[derive(Default)]
struct SessionLocks {
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

#[cfg(not(target_arch = "wasm32"))]
impl SessionLocks {
    fn lock_for(&self, session_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut guard = self
            .locks
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        Arc::clone(
            guard
                .entry(session_id.to_owned())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }
}

pub struct ComputeRegistryNativePlugin {
    ctx: Mutex<Option<Context>>,
    #[cfg(not(target_arch = "wasm32"))]
    session_locks: SessionLocks,
    #[cfg(not(target_arch = "wasm32"))]
    placement_lock: Arc<tokio::sync::Mutex<()>>,
}

impl ComputeRegistryNativePlugin {
    pub fn new() -> Self {
        Self {
            ctx: Mutex::new(None),
            #[cfg(not(target_arch = "wasm32"))]
            session_locks: SessionLocks::default(),
            #[cfg(not(target_arch = "wasm32"))]
            placement_lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    fn context(&self) -> Result<Context, KernelError> {
        self.ctx
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
            .ok_or_else(|| {
                KernelError::plugin("not_mounted", "compute-registry plugin is not mounted")
            })
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn session_guard(
        &self,
        method: &str,
        value: &Value,
    ) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        if !needs_session_lock(method) {
            return None;
        }
        let session_id = value
            .get("session_id")
            .and_then(Value::as_str)
            .or_else(|| {
                value
                    .get("request")
                    .and_then(|req| req.get("session_id"))
                    .and_then(Value::as_str)
            })?;
        Some(self.session_locks.lock_for(session_id).lock_owned().await)
    }
}

impl Default for ComputeRegistryNativePlugin {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn needs_session_lock(method: &str) -> bool {
    matches!(
        method,
        "ensure"
            | "invoke_tool"
            | "sleep"
            | "clear"
            | "unpin_session"
            | "set_session_compute"
            | "pull_changes"
    )
}

struct ContextHost {
    ctx: Context,
    #[cfg(not(target_arch = "wasm32"))]
    placement_lock: Arc<tokio::sync::Mutex<()>>,
}

impl Host for ContextHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        let ctx = self.ctx.clone();
        Box::pin(async move {
            let payload = Payload::json(&input).map_err(host_error)?;
            let response = ctx
                .call_service(service, method, payload)
                .await
                .map_err(host_error)?;
            response_json(&response)
        })
    }

    fn emit<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<(), HostError>> {
        let ctx = self.ctx.clone();
        Box::pin(async move {
            let payload = Payload::json(&data).map_err(host_error)?;
            let _ = ctx.emit(topic, payload).await.map_err(host_error)?;
            Ok(())
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn acquire_placement_lock<'a>(&'a self) -> HostFuture<'a, PlacementGuard> {
        let lock = Arc::clone(&self.placement_lock);
        Box::pin(async move { PlacementGuard::held(lock.lock_owned().await) })
    }
}

impl PluginInstance for ComputeRegistryNativePlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: ID.to_owned(),
            version: VERSION.to_owned(),
            provides: PROVIDES.map(str::to_owned).to_vec(),
            requires: REQUIRES.map(str::to_owned).to_vec(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service(services::COMPUTE)?;
            *self.ctx.lock().unwrap_or_else(|error| error.into_inner()) = Some(ctx);
            Ok(())
        })
    }

    fn unmount<'a>(&'a self) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            *self.ctx.lock().unwrap_or_else(|error| error.into_inner()) = None;
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            let ctx = self.context()?;
            let value = request_json(&input)?;
            #[cfg(not(target_arch = "wasm32"))]
            let _session_guard = self.session_guard(method, &value).await;
            let host = ContextHost {
                ctx,
                #[cfg(not(target_arch = "wasm32"))]
                placement_lock: Arc::clone(&self.placement_lock),
            };
            let output = api::dispatch(&host, service, method, value)
                .await
                .map_err(kernel_error)?;
            Payload::json(&output)
        })
    }
}

fn request_json(payload: &Payload) -> Result<Value, KernelError> {
    if payload.body.is_empty() {
        return Ok(Value::Null);
    }
    payload.parse_json()
}

fn response_json(payload: &Payload) -> Result<Value, HostError> {
    if payload.body.is_empty() {
        return Ok(Value::Null);
    }
    payload.parse_json().map_err(host_error)
}

fn host_error(error: KernelError) -> HostError {
    match error {
        KernelError::Plugin { code, message } => HostError::new(code, message),
        KernelError::ServiceNotFound(service) => {
            HostError::new("service_not_found", format!("service '{service}' not found"))
        }
        other => HostError::new("kernel", other.to_string()),
    }
}

fn kernel_error(error: HostError) -> KernelError {
    KernelError::plugin(error.code, error.message)
}
