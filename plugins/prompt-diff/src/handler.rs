use nacho_contracts::agent::{PreModelMessage, PreModelPayload};
use nacho_contracts::services;
use nacho_contracts::storage::{KvBatchOp, KvBatchReq, KvBatchRes, KvGetReq, KvGetRes};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::diff;
use crate::host::{Host, HostError, call_json, decode, encode};

pub(crate) const PRIORITY: i32 = 50;
const NAMESPACE: &str = "prompt_diff";
const MAX_CAS_ATTEMPTS: usize = 4;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LastSent {
    prompt: String,
}

pub(crate) async fn on_pre_model<H: Host>(host: &H, data: Value) -> Result<Value, HostError> {
    let mut payload: PreModelPayload = decode(data)?;
    let Some(current) = payload.current_system_prompt.clone() else {
        return encode(&payload);
    };
    if let Some(diff_text) = compute_and_persist(host, &payload, &current).await? {
        payload.append.push(PreModelMessage {
            content: diff_text,
            images: Vec::new(),
        });
    }
    encode(&payload)
}

async fn compute_and_persist<H: Host>(
    host: &H,
    payload: &PreModelPayload,
    current: &str,
) -> Result<Option<String>, HostError> {
    let key = format!("last/{}", payload.session_id);
    for _ in 0..MAX_CAS_ATTEMPTS {
        let (stored, version) = load_last(host, &key).await?;
        let baseline = stored.or_else(|| payload.head_system_prompt.clone());
        if baseline.as_deref() == Some(current) {
            return Ok(None);
        }
        let Some(diff_text) = diff::format_update(baseline.as_deref().unwrap_or(""), current)
        else {
            return Ok(None);
        };
        if save_last(host, &key, current, version).await? {
            return Ok(Some(diff_text));
        }
    }
    Ok(None)
}

async fn load_last<H: Host>(host: &H, key: &str) -> Result<(Option<String>, u64), HostError> {
    let req = KvGetReq {
        namespace: NAMESPACE.to_owned(),
        key: key.to_owned(),
    };
    let res: KvGetRes = call_json(host, services::STORAGE, "kv_get", &req).await?;
    let prompt = res
        .value
        .and_then(|value| serde_json::from_value::<LastSent>(value).ok())
        .map(|state| state.prompt);
    Ok((prompt, res.version))
}

async fn save_last<H: Host>(
    host: &H,
    key: &str,
    prompt: &str,
    expected_version: u64,
) -> Result<bool, HostError> {
    let value = encode(&LastSent {
        prompt: prompt.to_owned(),
    })?;
    let req = KvBatchReq {
        ops: vec![KvBatchOp::Put {
            namespace: NAMESPACE.to_owned(),
            key: key.to_owned(),
            value,
            expected_version: Some(expected_version),
        }],
    };
    let res: KvBatchRes = call_json(host, services::STORAGE, "kv_batch", &req).await?;
    Ok(res.applied)
}
