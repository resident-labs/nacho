use std::collections::BTreeSet;
use std::sync::Mutex;

use nacho_contracts::services;
use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};
use serde_json::Value;

use crate::api;
use crate::host::{Host, HostError, HostFuture};
use crate::manifest::{ID, PROVIDES, REQUIRES, VERSION};

pub struct RuntimeRegistryNativePlugin {
    ctx: Mutex<Option<Context>>,
    allowed_runtime_ids: Option<BTreeSet<String>>,
    logged_refused: Mutex<BTreeSet<String>>,
}

impl RuntimeRegistryNativePlugin {
    pub fn new() -> Self {
        Self {
            ctx: Mutex::new(None),
            allowed_runtime_ids: None,
            logged_refused: Mutex::new(BTreeSet::new()),
        }
    }

    pub fn with_allowed_runtime_ids(
        mut self,
        ids: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.allowed_runtime_ids = Some(ids.into_iter().map(Into::into).collect());
        self
    }

    fn context(&self) -> Result<Context, KernelError> {
        self.ctx
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
            .ok_or_else(|| {
                KernelError::plugin("not_mounted", "runtime-registry plugin is not mounted")
            })
    }
}

impl Default for RuntimeRegistryNativePlugin {
    fn default() -> Self {
        Self::new()
    }
}

struct ContextHost<'a> {
    ctx: Context,
    allowed_runtime_ids: Option<&'a BTreeSet<String>>,
    logged_refused: &'a Mutex<BTreeSet<String>>,
}

impl Host for ContextHost<'_> {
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

    fn runtime_allowed(&self, runtime_id: &str) -> bool {
        self.allowed_runtime_ids
            .is_none_or(|allowed| allowed.contains(runtime_id))
    }

    fn note_refused_runtime(&self, runtime_id: &str) {
        let mut logged = self
            .logged_refused
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if logged.insert(runtime_id.to_owned()) {
            tracing::info!(runtime_id, "refused disallowed runtime registration");
        }
    }
}

impl PluginInstance for RuntimeRegistryNativePlugin {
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
            let _ = ctx.provide_service(services::RUNTIMES)?;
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
            let host = ContextHost {
                ctx,
                allowed_runtime_ids: self.allowed_runtime_ids.as_ref(),
                logged_refused: &self.logged_refused,
            };
            let value = request_json(&input)?;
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
    HostError::new("kernel", error.to_string())
}

fn kernel_error(error: HostError) -> KernelError {
    KernelError::plugin(error.code, error.message)
}
