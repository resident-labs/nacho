use nacho_contracts::topics;
use nacho_sdk::{InterceptOutcome, Manifest, NachoPlugin, Payload, PluginCtx, PluginError};
use serde_json::Value;

use crate::handler;
use crate::host::{Host, HostError, HostFuture, block_on};
use crate::manifest::{ID, PROVIDES, REQUIRES, VERSION};

#[derive(Clone, Copy)]
struct WasmHost {
    ctx: PluginCtx,
}

#[derive(Default)]
struct PromptDiffPlugin;

impl Host for WasmHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        let ctx = self.ctx;
        Box::pin(async move {
            let payload = Payload::json(&input).map_err(host_error)?;
            let response = ctx
                .call_service(service, method, payload)
                .map_err(host_error)?;
            response_json(&response)
        })
    }
}

impl NachoPlugin for PromptDiffPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: ID.to_owned(),
            version: VERSION.to_owned(),
            provides: PROVIDES.map(str::to_owned).to_vec(),
            requires: REQUIRES.map(str::to_owned).to_vec(),
        }
    }

    fn mount(&self, ctx: PluginCtx, _config: Payload) -> Result<(), PluginError> {
        let _ = ctx.intercept(topics::AGENT_PRE_MODEL, handler::PRIORITY)?;
        Ok(())
    }

    fn on_intercept(
        &self,
        ctx: PluginCtx,
        topic: &str,
        data: Payload,
    ) -> Result<InterceptOutcome, PluginError> {
        if topic != topics::AGENT_PRE_MODEL {
            return Ok(InterceptOutcome::Pass(data));
        }
        let value = request_json(&data)?;
        let host = WasmHost { ctx };
        let output = block_on(handler::on_pre_model(&host, value)).map_err(plugin_error)?;
        Ok(InterceptOutcome::Pass(Payload::json(&output)?))
    }
}

fn request_json(payload: &Payload) -> Result<Value, PluginError> {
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

fn host_error(error: PluginError) -> HostError {
    HostError::new(error.code, error.message)
}

fn plugin_error(error: HostError) -> PluginError {
    PluginError::new(error.code, error.message)
}

nacho_sdk::export_plugin!(PromptDiffPlugin);
