use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use crate::context::Context;
use crate::types::{InterceptOutcome, KernelError, Manifest, Payload};

#[cfg(not(target_arch = "wasm32"))]
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[cfg(target_arch = "wasm32")]
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

pub trait PluginInstance: Send + Sync {
    fn describe(&self) -> Manifest;

    fn mount<'a>(
        &'a self,
        ctx: Context,
        config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>>;

    fn unmount<'a>(&'a self) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async { Ok(()) })
    }

    fn invoke_service<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        let _ = (service, method, input);
        Box::pin(async {
            Err(KernelError::plugin(
                "unimplemented",
                "plugin does not implement invoke_service",
            ))
        })
    }

    fn invoke_service_from<'a>(
        &'a self,
        caller: Option<&'a str>,
        service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        let _ = caller;
        self.invoke_service(service, method, input)
    }

    fn on_event<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        let _ = (topic, data);
        Box::pin(async { Ok(()) })
    }

    fn on_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<InterceptOutcome, KernelError>> {
        let _ = topic;
        Box::pin(async move { Ok(InterceptOutcome::Pass(data)) })
    }
}

pub trait PluginLoader: Send + Sync {
    fn load(&self, bytes: &[u8]) -> Result<Arc<dyn PluginInstance>, KernelError>;
}
