use std::sync::Mutex;

use nacho_contracts::ui::UiActionReq;
use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};
use serde_json::Value;

use crate::api;
use crate::host::{Host, HostError, HostFuture};
use crate::login_proc::LoginManager;
use crate::manifest::{ID, PROVIDES, REQUIRES, SERVICE, VERSION};

pub struct RuntimeCloudflareNativePlugin {
    ctx: Mutex<Option<Context>>,
    login: LoginManager,
}

impl RuntimeCloudflareNativePlugin {
    pub fn new() -> Self {
        Self {
            ctx: Mutex::new(None),
            login: LoginManager::default(),
        }
    }

    fn context(&self) -> Result<Context, KernelError> {
        self.ctx
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
            .ok_or_else(|| {
                KernelError::plugin("not_mounted", "runtime-cloudflare plugin is not mounted")
            })
    }
}

impl Default for RuntimeCloudflareNativePlugin {
    fn default() -> Self {
        Self::new()
    }
}

pub(crate) struct ContextHost {
    ctx: Context,
}

impl ContextHost {
    pub(crate) fn new(ctx: Context) -> Self {
        Self { ctx }
    }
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
}

impl PluginInstance for RuntimeCloudflareNativePlugin {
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
            for service in PROVIDES {
                let _ = ctx.provide_service(service)?;
            }
            let host = ContextHost::new(ctx.clone());
            api::mount(&host).await.map_err(kernel_error)?;
            *self.ctx.lock().unwrap_or_else(|error| error.into_inner()) = Some(ctx);
            Ok(())
        })
    }

    fn unmount<'a>(&'a self) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            self.login.shutdown();
            let ctx = self
                .ctx
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take();
            if let Some(ctx) = ctx {
                let host = ContextHost::new(ctx);
                let _ = api::unmount(&host).await;
            }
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
            if service == SERVICE
                && let Some(login_out) = self.try_login_action(ctx.clone(), method, &value).await?
            {
                return Ok(login_out);
            }
            let host = ContextHost::new(ctx);
            let output = api::dispatch(&host, service, method, value)
                .await
                .map_err(kernel_error)?;
            Payload::json(&output)
        })
    }
}

impl RuntimeCloudflareNativePlugin {
    async fn try_login_action(
        &self,
        ctx: Context,
        method: &str,
        value: &Value,
    ) -> Result<Option<Payload>, KernelError> {
        let (action, payload) = if method == "ui_action" {
            let req: UiActionReq = serde_json::from_value(value.clone())
                .map_err(|e| KernelError::Serialization(e.to_string()))?;
            (req.action_id, req.payload)
        } else {
            (method.to_owned(), value.clone())
        };
        if action == "sign_out" {
            self.login.shutdown_and_wait().await;
            return Ok(None);
        }
        let res = match action.as_str() {
            "sign_in" | "confirm_deploy" => self.login.start(ctx).await,
            "submit_auth_callback" => self.login.submit_callback(ctx, payload).await,
            "cancel_auth" => self.login.cancel(ctx).await,
            _ => return Ok(None),
        };
        let out = res.map_err(kernel_error)?;
        Ok(Some(Payload::json(&out)?))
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
