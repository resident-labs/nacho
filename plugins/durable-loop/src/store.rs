#[cfg(not(target_arch = "wasm32"))]
use std::collections::HashMap;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::{Arc, Mutex, OnceLock};

use nacho_contracts::agent::{LoopCheckpoint, PreModelMessage, SteerReq};
use nacho_contracts::services;
use nacho_contracts::session::{
    AppendEventReq, CheckpointGetReq, CheckpointGetRes, CheckpointSaveReq,
};
use nacho_contracts::storage::{KvDeleteReq, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq};
use nacho_contracts::tools::TurnStatusRes;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::host::{Host, HostError, call_json, call_void};

const STATUS_NS: &str = "loop_status";
const CANCEL_NS: &str = "loop_cancel";
const STREAM_NS: &str = "loop_stream";
const INBOX_NS: &str = "loop_inbox";
const EXTERNAL_CONV_NS: &str = "loop_external_conv";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct LoopStatus {
    #[serde(default)]
    pub running: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub external: bool,
    #[serde(default)]
    pub step: u32,
    #[serde(default)]
    pub detail: Option<String>,
}

pub(crate) async fn load<H: Host>(
    host: &H,
    session_id: &str,
) -> Result<Option<LoopCheckpoint>, HostError> {
    let request = CheckpointGetReq {
        session_id: session_id.to_owned(),
    };
    let response: CheckpointGetRes =
        call_json(host, services::SESSION, "get_checkpoint", &request).await?;
    match response.checkpoint {
        Some(value) => serde_json::from_value(value)
            .map(Some)
            .map_err(|error| HostError::new("checkpoint_decode", error.to_string())),
        None => Ok(None),
    }
}

pub(crate) async fn save<H: Host>(host: &H, checkpoint: &LoopCheckpoint) -> Result<(), HostError> {
    let value = serde_json::to_value(checkpoint)
        .map_err(|error| HostError::new("checkpoint_encode", error.to_string()))?;
    let request = CheckpointSaveReq {
        session_id: checkpoint.session_id.clone(),
        checkpoint: value,
    };
    call_void(host, services::SESSION, "save_checkpoint", &request).await
}

pub(crate) async fn append<H: Host>(
    host: &H,
    session_id: &str,
    kind: &str,
    payload: Value,
) -> Result<(), HostError> {
    let request = AppendEventReq {
        session_id: session_id.to_owned(),
        kind: kind.to_owned(),
        payload,
    };
    call_void(host, services::SESSION, "append_event", &request).await
}

#[cfg(test)]
pub(crate) async fn start_turn<H: Host>(host: &H, session_id: &str) {
    start_turn_with(host, session_id, false).await;
}

pub(crate) async fn start_turn_with<H: Host>(host: &H, session_id: &str, external: bool) {
    clear_cancel(host, session_id).await;
    let status = LoopStatus {
        running: true,
        external,
        step: 0,
        detail: None,
    };
    let _ = put_status(host, session_id, &status).await;
}

pub(crate) async fn resume_turn<H: Host>(host: &H, session_id: &str, step: u32) {
    let mut status = load_status(host, session_id).await;
    status.running = true;
    status.step = step;
    let _ = put_status(host, session_id, &status).await;
}

pub(crate) async fn touch<H: Host>(host: &H, checkpoint: &LoopCheckpoint) {
    let mut status = load_status(host, &checkpoint.session_id).await;
    status.running = true;
    status.step = checkpoint.step;
    let _ = put_status(host, &checkpoint.session_id, &status).await;
}

pub(crate) async fn finish_turn<H: Host>(host: &H, session_id: &str) {
    clear_stream(host, session_id).await;
    clear_cancel(host, session_id).await;
    let mut status = load_status(host, session_id).await;
    status.running = false;
    status.external = false;
    let _ = put_status(host, session_id, &status).await;
}

pub(crate) async fn is_external_running<H: Host>(
    host: &H,
    session_id: &str,
) -> Result<bool, HostError> {
    Ok(get_status(host, session_id)
        .await?
        .is_some_and(|status| status.running && status.external))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ExternalReceipt {
    pub service: String,
    pub turn_id: u64,
}

pub(crate) async fn external_receipt<H: Host>(
    host: &H,
    session_id: &str,
) -> Option<ExternalReceipt> {
    let request = KvGetReq {
        namespace: EXTERNAL_CONV_NS.to_owned(),
        key: session_id.to_owned(),
    };
    call_json::<_, _, KvGetRes>(host, services::STORAGE, "kv_get", &request)
        .await
        .ok()
        .and_then(|response| response.value)
        .and_then(|value| serde_json::from_value(value).ok())
}

pub(crate) async fn save_external_receipt<H: Host>(
    host: &H,
    session_id: &str,
    receipt: &ExternalReceipt,
) {
    let Ok(value) = serde_json::to_value(receipt) else {
        return;
    };
    let request = KvPutReq {
        namespace: EXTERNAL_CONV_NS.to_owned(),
        key: session_id.to_owned(),
        value,
    };
    let _ = call_void(host, services::STORAGE, "kv_put", &request).await;
}

pub(crate) async fn clear_stream<H: Host>(host: &H, session_id: &str) {
    let request = KvDeleteReq {
        namespace: STREAM_NS.to_owned(),
        key: session_id.to_owned(),
    };
    let _ = call_void(host, services::STORAGE, "kv_delete", &request).await;
}

pub(crate) async fn clear_cancel<H: Host>(host: &H, session_id: &str) {
    let request = KvDeleteReq {
        namespace: CANCEL_NS.to_owned(),
        key: session_id.to_owned(),
    };
    let _ = call_void(host, services::STORAGE, "kv_delete", &request).await;
}

async fn cancel_requested<H: Host>(host: &H, session_id: &str) -> bool {
    let request = KvGetReq {
        namespace: CANCEL_NS.to_owned(),
        key: session_id.to_owned(),
    };
    call_json::<_, _, KvGetRes>(host, services::STORAGE, "kv_get", &request)
        .await
        .is_ok_and(|response| response.value.is_some())
}

pub(crate) async fn is_cancelled<H: Host>(host: &H, session_id: &str) -> bool {
    cancel_requested(host, session_id).await
}

pub(crate) async fn cancel<H: Host>(host: &H, session_id: &str) -> Result<(), HostError> {
    let request = KvPutReq {
        namespace: CANCEL_NS.to_owned(),
        key: session_id.to_owned(),
        value: Value::Bool(true),
    };
    call_void(host, services::STORAGE, "kv_put", &request).await
}

pub(crate) async fn status<H: Host>(
    host: &H,
    session_id: &str,
) -> Result<TurnStatusRes, HostError> {
    let status = get_status(host, session_id).await?.unwrap_or_default();
    let detail = if cancel_requested(host, session_id).await {
        Some("cancel requested".to_owned())
    } else {
        status.detail
    };
    Ok(TurnStatusRes {
        session_id: session_id.to_owned(),
        running: status.running,
        step: status.step,
        detail,
    })
}

async fn get_status<H: Host>(host: &H, session_id: &str) -> Result<Option<LoopStatus>, HostError> {
    let request = KvGetReq {
        namespace: STATUS_NS.to_owned(),
        key: session_id.to_owned(),
    };
    let response: KvGetRes = call_json(host, services::STORAGE, "kv_get", &request).await?;
    match response.value {
        Some(value) => serde_json::from_value(value)
            .map(Some)
            .map_err(|error| HostError::new("status_decode", error.to_string())),
        None => Ok(None),
    }
}

async fn load_status<H: Host>(host: &H, session_id: &str) -> LoopStatus {
    get_status(host, session_id)
        .await
        .ok()
        .flatten()
        .unwrap_or_default()
}

async fn put_status<H: Host>(
    host: &H,
    session_id: &str,
    status: &LoopStatus,
) -> Result<(), HostError> {
    let value = serde_json::to_value(status)
        .map_err(|error| HostError::new("status_encode", error.to_string()))?;
    let request = KvPutReq {
        namespace: STATUS_NS.to_owned(),
        key: session_id.to_owned(),
        value,
    };
    call_void(host, services::STORAGE, "kv_put", &request).await
}

pub(crate) async fn reset_stale_running<H: Host>(host: &H) {
    let request = KvListReq {
        namespace: STATUS_NS.to_owned(),
        prefix: String::new(),
    };
    let Ok(response): Result<KvListRes, _> =
        call_json(host, services::STORAGE, "kv_list", &request).await
    else {
        return;
    };
    for entry in response.entries {
        if let Ok(mut status) = serde_json::from_value::<LoopStatus>(entry.value)
            && status.running
            && status.detail.is_none()
        {
            status.running = false;
            status.external = false;
            let _ = put_status(host, &entry.key, &status).await;
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn inbox_lock(session_id: &str) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> = OnceLock::new();
    let map = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|error| error.into_inner());
    Arc::clone(
        guard
            .entry(session_id.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
    )
}

pub(crate) async fn enqueue_steer<H: Host>(
    host: &H,
    request: &SteerReq,
) -> Result<usize, HostError> {
    #[cfg(not(target_arch = "wasm32"))]
    let _guard = inbox_lock(&request.session_id).lock_owned().await;
    let mut items = load_inbox(host, &request.session_id).await?;
    items.push(PreModelMessage {
        content: request.content.clone(),
        images: request.images.clone(),
        attachments: request.attachments.clone(),
        visible: request.visible,
        expire_on_compact: false,
        continuation: Default::default(),
    });
    let count = items.len();
    save_inbox(host, &request.session_id, &items).await?;
    Ok(count)
}

pub(crate) async fn drain_steer<H: Host>(
    host: &H,
    session_id: &str,
) -> Result<Vec<PreModelMessage>, HostError> {
    #[cfg(not(target_arch = "wasm32"))]
    let _guard = inbox_lock(session_id).lock_owned().await;
    let items = load_inbox(host, session_id).await?;
    if !items.is_empty() {
        let req = KvDeleteReq {
            namespace: INBOX_NS.to_owned(),
            key: session_id.to_owned(),
        };
        let _ = call_void(host, services::STORAGE, "kv_delete", &req).await;
    }
    Ok(items)
}

pub(crate) async fn clear_steer<H: Host>(host: &H, session_id: &str) {
    #[cfg(not(target_arch = "wasm32"))]
    let _guard = inbox_lock(session_id).lock_owned().await;
    let req = KvDeleteReq {
        namespace: INBOX_NS.to_owned(),
        key: session_id.to_owned(),
    };
    let _ = call_void(host, services::STORAGE, "kv_delete", &req).await;
}

async fn load_inbox<H: Host>(
    host: &H,
    session_id: &str,
) -> Result<Vec<PreModelMessage>, HostError> {
    let req = KvGetReq {
        namespace: INBOX_NS.to_owned(),
        key: session_id.to_owned(),
    };
    let res: KvGetRes = call_json(host, services::STORAGE, "kv_get", &req).await?;
    match res.value {
        Some(value) => serde_json::from_value(value)
            .map_err(|error| HostError::new("inbox_decode", error.to_string())),
        None => Ok(Vec::new()),
    }
}

async fn save_inbox<H: Host>(
    host: &H,
    session_id: &str,
    items: &[PreModelMessage],
) -> Result<(), HostError> {
    let value = serde_json::to_value(items)
        .map_err(|error| HostError::new("inbox_encode", error.to_string()))?;
    let req = KvPutReq {
        namespace: INBOX_NS.to_owned(),
        key: session_id.to_owned(),
        value,
    };
    call_void(host, services::STORAGE, "kv_put", &req).await
}
