use std::sync::atomic::{AtomicU32, Ordering};

use nacho_sdk::{Manifest, NachoPlugin, Payload, PluginCtx, PluginError};

const SERVICE: &str = "fixture.events";
const TOPIC: &str = "fixture.ping";

#[derive(Default)]
struct EmitOnMount {
    received: AtomicU32,
}

impl NachoPlugin for EmitOnMount {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.emit-on-mount".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![SERVICE.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount(&self, ctx: PluginCtx, _config: Payload) -> Result<(), PluginError> {
        let _ = ctx.provide_service(SERVICE)?;
        let _ = ctx.subscribe(TOPIC)?;
        let _ = ctx.emit(TOPIC, Payload::empty())?;
        Ok(())
    }

    fn invoke_service(
        &self,
        _ctx: PluginCtx,
        _service: &str,
        _method: &str,
        _input: Payload,
    ) -> Result<Payload, PluginError> {
        Payload::json(&self.received.load(Ordering::SeqCst))
    }

    fn on_event(&self, _ctx: PluginCtx, topic: &str, _data: Payload) -> Result<(), PluginError> {
        if topic == TOPIC {
            self.received.fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    }
}

nacho_sdk::export_plugin!(EmitOnMount);
