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
use crate::compact;
use crate::host::{Host, HostError, HostFuture};
use crate::manifest::{ID, PROVIDES, REQUIRES, VERSION};
use crate::store;

pub struct DurableLoopNativePlugin {
    ctx: Mutex<Option<Context>>,
    #[cfg(not(target_arch = "wasm32"))]
    session_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl DurableLoopNativePlugin {
    pub fn new() -> Self {
        Self {
            ctx: Mutex::new(None),
            #[cfg(not(target_arch = "wasm32"))]
            session_locks: Mutex::new(HashMap::new()),
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn session_lock(&self, session_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut guard = self
            .session_locks
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        Arc::clone(
            guard
                .entry(session_id.to_owned())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn session_guard(
        &self,
        method: &str,
        value: &Value,
    ) -> Result<Option<tokio::sync::OwnedMutexGuard<()>>, KernelError> {
        let Some(session_id) = value.get("session_id").and_then(Value::as_str) else {
            return Ok(None);
        };
        let lock = self.session_lock(session_id);
        match method {
            "run_turn" | "resume" => Ok(Some(lock.lock_owned().await)),
            "compact" | "clear" | "run_command" => lock
                .try_lock_owned()
                .map(Some)
                .map_err(|_| kernel_error(compact::busy(session_id))),
            _ => Ok(None),
        }
    }

    fn context(&self) -> Result<Context, KernelError> {
        self.ctx
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
            .ok_or_else(|| KernelError::plugin("not_mounted", "durable-loop plugin is not mounted"))
    }
}

impl Default for DurableLoopNativePlugin {
    fn default() -> Self {
        Self::new()
    }
}

struct ContextHost {
    ctx: Context,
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

    fn emit<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<Value, HostError>> {
        let ctx = self.ctx.clone();
        Box::pin(async move {
            let payload = Payload::json(&data).map_err(host_error)?;
            let out = ctx.emit(topic, payload).await.map_err(host_error)?;
            response_json(&out)
        })
    }
}

impl PluginInstance for DurableLoopNativePlugin {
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
            let host = ContextHost { ctx };
            store::reset_stale_running(&host).await;
            *self.ctx.lock().unwrap_or_else(|error| error.into_inner()) = Some(host.ctx.clone());
            let _ = host.ctx.provide_service(services::LOOP)?;
            api::mount(&host).await.map_err(kernel_error)
        })
    }

    fn unmount<'a>(&'a self) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            if let Ok(ctx) = self.context() {
                let host = ContextHost { ctx };
                let _ = api::unmount(&host).await;
            }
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
            let host = ContextHost { ctx };
            let value = request_json(&input)?;
            #[cfg(not(target_arch = "wasm32"))]
            let _guard = self.session_guard(method, &value).await?;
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
        other => HostError::new("kernel", other.to_string()),
    }
}

fn kernel_error(error: HostError) -> KernelError {
    KernelError::plugin(error.code, error.message)
}

#[cfg(test)]
mod lock_tests;
