use nacho_contracts::services;
use nacho_sdk::{Manifest, NachoPlugin, Payload, PluginCtx, PluginError};

pub mod anthropic;
pub mod anthropic_cache;
pub mod api;
pub mod codec;
pub mod fault;
pub mod gemini;
pub mod mock;
pub mod multimodal;
pub mod openai;
pub mod rt;
pub mod sse;
pub mod transport;

#[cfg(feature = "native")]
pub mod native;

#[cfg(test)]
mod anthropic_cache_tests;

#[cfg(test)]
mod request_headers_tests;

#[cfg(test)]
mod tool_images_tests;

#[cfg(test)]
mod tests;

pub const ID: &str = "nacho.llm";
pub const VERSION: &str = "0.1.0";

pub fn manifest() -> Manifest {
    Manifest {
        id: ID.to_owned(),
        version: VERSION.to_owned(),
        provides: vec![services::LLM.to_owned()],
        requires: vec![services::HTTP.to_owned()],
    }
}

#[cfg(feature = "native")]
pub fn kernel_manifest() -> nacho_kernel::Manifest {
    let manifest = manifest();
    nacho_kernel::Manifest {
        id: manifest.id,
        version: manifest.version,
        provides: manifest.provides,
        requires: manifest.requires,
    }
}

#[derive(Default)]
pub struct LlmPlugin;

impl NachoPlugin for LlmPlugin {
    fn describe(&self) -> Manifest {
        manifest()
    }

    fn mount(&self, ctx: PluginCtx, _config: Payload) -> Result<(), PluginError> {
        ctx.provide_service(services::LLM)?;
        Ok(())
    }

    fn invoke_service(
        &self,
        ctx: PluginCtx,
        service: &str,
        method: &str,
        input: Payload,
    ) -> Result<Payload, PluginError> {
        if service != services::LLM {
            return Err(PluginError::new(
                "unknown_service",
                format!("unsupported service {service}"),
            ));
        }
        let transport = transport::GuestTransport::new(ctx);
        let output = rt::block_on(api::handle(&transport, method, &input.body))?;
        Payload::json(&output)
    }
}

#[cfg(feature = "native")]
pub use native::LlmNativePlugin;

nacho_sdk::export_plugin!(LlmPlugin);