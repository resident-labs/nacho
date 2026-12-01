use nacho_contracts::llm::ToolDef;
use nacho_contracts::services;
use nacho_contracts::storage::{KvDeleteReq, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq};
use serde::{Deserialize, Serialize};

use crate::host::{Host, HostError, call_json, call_void, encode};

pub(crate) const TOOLS_NS: &str = "tools_ext";
const CONFIG_NS: &str = "tools_config";
const DISABLED_KEY: &str = "disabled_builtins";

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
