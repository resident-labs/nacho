use nacho_contracts::agent::{SystemPromptPayload, SystemPromptSection};
use serde_json::Value;

use crate::host::{HostError, decode, encode};
use crate::manifest::ID;

pub(crate) const PRIORITY: i32 = 40;

const HINT: &str = "Self-extensibility: you are running inside Nacho, a live hot-swappable Cordis \
                    microkernel where UI surfaces, themes, layouts, tools, and integrations are equal \
                    plugins (docs: https://github.com/OlaHulleberg/nacho/tree/main/docs). When asked \
                    to customize Nacho, live-edit the UI/theme, or build/load/toggle/install plugins, \
                    call nacho_docs first for exact contracts and recipes, use ui_* tools for instant \
                    live edits, or plugin_scaffold + wasm32-wasip2 build + plugin_load_file/wasm for \
                    stateful WASM plugins.";

pub(crate) fn on_intercept(data: Value) -> Result<Value, HostError> {
    let mut payload: SystemPromptPayload = decode(data)?;
    payload.sections.push(SystemPromptSection {
        plugin_id: ID.to_owned(),
        text: HINT.to_owned(),
    });
    encode(&payload)
}
