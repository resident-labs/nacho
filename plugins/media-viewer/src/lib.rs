mod ops;
mod render;
mod state;
#[cfg(test)]
mod tests;

use std::sync::{Mutex, MutexGuard};

use nacho_contracts::{services, topics};
use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};
use serde_json::json;

pub const ID: &str = "nacho.media-viewer";
pub const VERSION: &str = "0.1.0";
pub const OVERLAY_SLOT: &str = "overlay";
pub const OVERLAY_PRIORITY: i32 = 100;

pub struct MediaViewerNativePlugin {
    context: Mutex<Option<Context>>,
}

impl Default for MediaViewerNativePlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl MediaViewerNativePlugin {
    pub fn new() -> Self {
        Self {
            context: Mutex::new(None),
        }
    }

    fn recovered(&self) -> MutexGuard<'_, Option<Context>> {
        self.context
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn mounted(&self) -> Result<Context, KernelError> {
        self.recovered().clone().ok_or_else(|| {
            KernelError::plugin("not_mounted", "media-viewer plugin is not mounted")
        })
    }
}

impl PluginInstance for MediaViewerNativePlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: ID.to_owned(),
            version: VERSION.to_owned(),
            provides: vec![services::MEDIA_VIEWER.to_owned()],
            requires: vec![services::STORAGE.to_owned()],
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(services::MEDIA_VIEWER)?;
            ctx.subscribe(topics::PLUGIN_DEACTIVATED)?;
            let register = json!({
                "id": "nacho.media-viewer.overlay",
                "plugin_id": ID,
                "service": services::MEDIA_VIEWER,
                "slot": OVERLAY_SLOT,
                "priority": OVERLAY_PRIORITY
            });
            if let Ok(payload) = Payload::json(&register) {
                let _ = ctx
                    .call_service("service.ui.shell", "register_slot_provider", payload)
                    .await;
            }
            *self.recovered() = Some(ctx);
            Ok(())
        })
    }

    fn unmount<'a>(&'a self) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            self.recovered().take();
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
            if service != services::MEDIA_VIEWER {
                return Err(KernelError::plugin(
                    "unknown_service",
                    format!("unsupported service {service}"),
                ));
            }
            let ctx = self.mounted()?;
            ops::dispatch(&ctx, method, input).await
        })
    }

    fn on_event<'a>(
        &'a self,
        topic: &'a str,
        payload: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            if topic != topics::PLUGIN_DEACTIVATED {
                return Ok(());
            }
            let Ok(ctx) = self.mounted() else {
                return Ok(());
            };
            if let Ok(val) = payload.parse_json::<serde_json::Value>()
                && let Some(plugin_id) = val.get("plugin_id").and_then(serde_json::Value::as_str)
            {
                let _ = ops::unregister_plugin(&ctx, plugin_id).await;
            }
            Ok(())
        })
    }
}
