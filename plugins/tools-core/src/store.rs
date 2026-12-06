use std::collections::BTreeSet;

use nacho_contracts::llm::ToolDef;
use nacho_contracts::services;
use nacho_contracts::storage::{KvDeleteReq, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq};
use nacho_contracts::tools::ToolMode;
use serde::{Deserialize, Serialize};

use crate::host::{Host, HostError, call_json, call_void, encode};

pub(crate) const TOOLS_NS: &str = "tools_ext";
const CONFIG_NS: &str = "tools_config";
const DISABLED_KEY: &str = "disabled_builtins";
const DISABLED_PLUGIN_TOOLS_PREFIX: &str = "disabled_plugin_tools:";
const SESSION_MODE_PREFIX: &str = "session_tool_mode:";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct StoredTool {
    pub plugin_id: String,
    pub service: String,
    pub def: ToolDef,
}

pub(crate) async fn list_tools<H: Host>(host: &H) -> Vec<StoredTool> {
    let request = KvListReq {
        namespace: TOOLS_NS.to_owned(),
        prefix: String::new(),
    };
    let response: Option<KvListRes> = call_json(host, services::STORAGE, "kv_list", &request)
        .await
        .ok();
    let Some(response) = response else {
        return Vec::new();
    };
    response
        .entries
        .into_iter()
        .filter_map(|entry| serde_json::from_value(entry.value).ok())
        .collect()
}

pub(crate) async fn put_tool<H: Host>(host: &H, tool: &StoredTool) -> Result<(), HostError> {
    let request = KvPutReq {
        namespace: TOOLS_NS.to_owned(),
        key: tool_key(&tool.plugin_id, &tool.def.name),
        value: encode(tool)?,
    };
    call_void(host, services::STORAGE, "kv_put", &request).await
}

pub(crate) async fn delete_plugin<H: Host>(host: &H, plugin_id: &str) -> Result<(), HostError> {
    let request = KvListReq {
        namespace: TOOLS_NS.to_owned(),
        prefix: format!("{plugin_id}::"),
    };
    let response: KvListRes = call_json(host, services::STORAGE, "kv_list", &request).await?;
    for entry in response.entries {
        delete_key(host, &entry.key).await?;
    }
    Ok(())
}

async fn delete_key<H: Host>(host: &H, key: &str) -> Result<(), HostError> {
    let request = KvDeleteReq {
        namespace: TOOLS_NS.to_owned(),
        key: key.to_owned(),
    };
    call_void(host, services::STORAGE, "kv_delete", &request).await
}

fn tool_key(plugin_id: &str, name: &str) -> String {
    format!("{plugin_id}::{name}")
}

pub(crate) async fn disabled_builtins<H: Host>(host: &H) -> Vec<String> {
    let request = KvGetReq {
        namespace: CONFIG_NS.to_owned(),
        key: DISABLED_KEY.to_owned(),
    };
    let response: Option<KvGetRes> = call_json(host, services::STORAGE, "kv_get", &request)
        .await
        .ok();
    response
        .and_then(|response| response.value)
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or_default()
}

pub(crate) async fn set_disabled_builtins<H: Host>(
    host: &H,
    names: &[String],
) -> Result<(), HostError> {
    let request = KvPutReq {
        namespace: CONFIG_NS.to_owned(),
        key: DISABLED_KEY.to_owned(),
        value: encode(&names)?,
    };
    call_void(host, services::STORAGE, "kv_put", &request).await
}

fn disabled_plugin_tools_key(plugin_id: &str) -> String {
    format!("{DISABLED_PLUGIN_TOOLS_PREFIX}{plugin_id}")
}

pub(crate) async fn disabled_plugin_tools<H: Host>(host: &H, plugin_id: &str) -> BTreeSet<String> {
    let trimmed = plugin_id.trim();
    if trimmed.is_empty() {
        return BTreeSet::new();
    }
    let request = KvGetReq {
        namespace: CONFIG_NS.to_owned(),
        key: disabled_plugin_tools_key(trimmed),
    };
    let response: Option<KvGetRes> = call_json(host, services::STORAGE, "kv_get", &request)
        .await
        .ok();
    response
        .and_then(|response| response.value)
        .and_then(|value| serde_json::from_value::<Vec<String>>(value).ok())
        .map(|names| names.into_iter().collect())
        .unwrap_or_default()
}

pub(crate) async fn is_plugin_tool_disabled<H: Host>(
    host: &H,
    plugin_id: &str,
    tool_name: &str,
) -> bool {
    disabled_plugin_tools(host, plugin_id)
        .await
        .contains(tool_name)
}

pub(crate) async fn set_disabled_plugin_tools<H: Host>(
    host: &H,
    plugin_id: &str,
    names: &[String],
) -> Result<(), HostError> {
    let key = disabled_plugin_tools_key(plugin_id);
    if names.is_empty() {
        let request = KvDeleteReq {
            namespace: CONFIG_NS.to_owned(),
            key,
        };
        return call_void(host, services::STORAGE, "kv_delete", &request).await;
    }
    let request = KvPutReq {
        namespace: CONFIG_NS.to_owned(),
        key,
        value: encode(&names)?,
    };
    call_void(host, services::STORAGE, "kv_put", &request).await
}

fn session_mode_key(session_id: &str) -> String {
    format!("{SESSION_MODE_PREFIX}{session_id}")
}

pub(crate) async fn session_tool_mode<H: Host>(host: &H, session_id: &str) -> ToolMode {
    let trimmed = session_id.trim();
    if trimmed.is_empty() {
        return ToolMode::All;
    }
    let request = KvGetReq {
        namespace: CONFIG_NS.to_owned(),
        key: session_mode_key(trimmed),
    };
    let response: Option<KvGetRes> = call_json(host, services::STORAGE, "kv_get", &request)
        .await
        .ok();
    response
        .and_then(|response| response.value)
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or(ToolMode::All)
}

pub(crate) async fn set_session_tool_mode<H: Host>(
    host: &H,
    session_id: &str,
    mode: ToolMode,
) -> Result<(), HostError> {
    let key = session_mode_key(session_id);
    if mode == ToolMode::All {
        let request = KvDeleteReq {
            namespace: CONFIG_NS.to_owned(),
            key,
        };
        return call_void(host, services::STORAGE, "kv_delete", &request).await;
    }
    let request = KvPutReq {
        namespace: CONFIG_NS.to_owned(),
        key,
        value: encode(&mode)?,
    };
    call_void(host, services::STORAGE, "kv_put", &request).await
}
