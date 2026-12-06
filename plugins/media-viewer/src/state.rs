use nacho_contracts::media_viewer::MediaItem;
use nacho_contracts::services;
use nacho_contracts::storage::{KvDeleteReq, KvGetReq, KvGetRes, KvPutReq};
use nacho_kernel::{Context, KernelError, Payload};
use serde::{Deserialize, Serialize};

const NAMESPACE: &str = "media_viewer";
const STATE_KEY: &str = "state";
const PREVIEWERS_KEY: &str = "previewers";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ViewerState {
    #[serde(default)]
    pub items: Vec<MediaItem>,
    #[serde(default)]
    pub index: usize,
    #[serde(default = "default_true")]
    pub rendered: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PreviewerEntry {
    pub plugin_id: String,
    #[serde(default)]
    pub extensions: Vec<String>,
    #[serde(default)]
    pub mime_types: Vec<String>,
    pub preview_url: String,
}

pub(crate) async fn load_viewer(ctx: &Context) -> Result<Option<ViewerState>, KernelError> {
    let req = KvGetReq {
        namespace: NAMESPACE.to_owned(),
        key: STATE_KEY.to_owned(),
    };
    let input = Payload::json(&req).map_err(|e| KernelError::plugin("encode", e.to_string()))?;
    let output = ctx.call_service(services::STORAGE, "kv_get", input).await?;
    let res: KvGetRes = output
        .parse_json()
        .map_err(|e| KernelError::plugin("decode", e.to_string()))?;
    let Some(val) = res.value else {
        return Ok(None);
    };
    let parsed: ViewerState = serde_json::from_value(val)
        .map_err(|e| KernelError::plugin("decode", e.to_string()))?;
    if parsed.items.is_empty() {
        Ok(None)
    } else {
        Ok(Some(parsed))
    }
}

pub(crate) async fn save_viewer(ctx: &Context, state: &ViewerState) -> Result<(), KernelError> {
    let value = serde_json::to_value(state)
        .map_err(|e| KernelError::plugin("encode", e.to_string()))?;
    let req = KvPutReq {
        namespace: NAMESPACE.to_owned(),
        key: STATE_KEY.to_owned(),
        value,
    };
    let input = Payload::json(&req).map_err(|e| KernelError::plugin("encode", e.to_string()))?;
    let _ = ctx.call_service(services::STORAGE, "kv_put", input).await?;
    Ok(())
}

pub(crate) async fn clear_viewer(ctx: &Context) -> Result<(), KernelError> {
    let req = KvDeleteReq {
        namespace: NAMESPACE.to_owned(),
        key: STATE_KEY.to_owned(),
    };
    let input = Payload::json(&req).map_err(|e| KernelError::plugin("encode", e.to_string()))?;
    let _ = ctx
        .call_service(services::STORAGE, "kv_delete", input)
        .await?;
    Ok(())
}

pub(crate) async fn load_previewers(ctx: &Context) -> Result<Vec<PreviewerEntry>, KernelError> {
    let req = KvGetReq {
        namespace: NAMESPACE.to_owned(),
        key: PREVIEWERS_KEY.to_owned(),
    };
    let input = Payload::json(&req).map_err(|e| KernelError::plugin("encode", e.to_string()))?;
    let output = ctx.call_service(services::STORAGE, "kv_get", input).await?;
    let res: KvGetRes = output
        .parse_json()
        .map_err(|e| KernelError::plugin("decode", e.to_string()))?;
    let Some(val) = res.value else {
        return Ok(Vec::new());
    };
    Ok(serde_json::from_value(val).unwrap_or_default())
}

pub(crate) async fn save_previewers(
    ctx: &Context,
    entries: &[PreviewerEntry],
) -> Result<(), KernelError> {
    let value = serde_json::to_value(entries)
        .map_err(|e| KernelError::plugin("encode", e.to_string()))?;
    let req = KvPutReq {
        namespace: NAMESPACE.to_owned(),
        key: PREVIEWERS_KEY.to_owned(),
        value,
    };
    let input = Payload::json(&req).map_err(|e| KernelError::plugin("encode", e.to_string()))?;
    let _ = ctx.call_service(services::STORAGE, "kv_put", input).await?;
    Ok(())
}
