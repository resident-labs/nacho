use std::collections::BTreeMap;

use nacho_contracts::compute::{ComputePin, ComputePoolPolicy, ComputeProvider};
use nacho_contracts::services;
use nacho_contracts::storage::{KvDeleteReq, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::host::{Host, HostError, call_json, call_void, encode};
use crate::manifest::{
    OVERRIDES_NAMESPACE, PINS_NAMESPACE, POOL_NAMESPACE, POOL_POLICY_KEY, PROVIDERS_NAMESPACE,
};

pub(crate) async fn get<H, T>(host: &H, namespace: &str, key: &str) -> Result<Option<T>, HostError>
where
    H: Host,
    T: DeserializeOwned,
{
    let request = KvGetReq {
        namespace: namespace.to_owned(),
        key: key.to_owned(),
    };
    let response: KvGetRes = call_json(host, services::STORAGE, "kv_get", &request).await?;
    response
        .value
        .map(|value| {
            serde_json::from_value(value)
                .map_err(|error| HostError::new("decode", error.to_string()))
        })
        .transpose()
}

pub(crate) async fn list_map<H, T>(
    host: &H,
    namespace: &str,
) -> Result<BTreeMap<String, T>, HostError>
where
    H: Host,
    T: DeserializeOwned,
{
    let request = KvListReq {
        namespace: namespace.to_owned(),
        prefix: String::new(),
    };
    let response: KvListRes = call_json(host, services::STORAGE, "kv_list", &request).await?;
    let mut entries = BTreeMap::new();
    for entry in response.entries {
        let value = serde_json::from_value(entry.value)
            .map_err(|error| HostError::new("decode", error.to_string()))?;
        entries.insert(entry.key, value);
    }
    Ok(entries)
}

pub(crate) async fn put<H, T>(
    host: &H,
    namespace: &str,
    key: &str,
    value: &T,
) -> Result<(), HostError>
where
    H: Host,
    T: Serialize,
{
    let request = KvPutReq {
        namespace: namespace.to_owned(),
        key: key.to_owned(),
        value: encode(value)?,
    };
    call_void(host, services::STORAGE, "kv_put", &request).await
}

pub(crate) async fn delete<H: Host>(host: &H, namespace: &str, key: &str) -> Result<(), HostError> {
    let request = KvDeleteReq {
        namespace: namespace.to_owned(),
        key: key.to_owned(),
    };
    call_void(host, services::STORAGE, "kv_delete", &request).await
}

pub(crate) async fn load_providers<H: Host>(
    host: &H,
) -> Result<BTreeMap<String, ComputeProvider>, HostError> {
    list_map(host, PROVIDERS_NAMESPACE).await
}

pub(crate) async fn put_provider<H: Host>(
    host: &H,
    provider: &ComputeProvider,
) -> Result<(), HostError> {
    put(host, PROVIDERS_NAMESPACE, &provider.id, provider).await
}

pub(crate) async fn delete_provider<H: Host>(host: &H, id: &str) -> Result<(), HostError> {
    delete(host, PROVIDERS_NAMESPACE, id).await
}

pub(crate) async fn load_policy<H: Host>(host: &H) -> Result<ComputePoolPolicy, HostError> {
    Ok(get(host, POOL_NAMESPACE, POOL_POLICY_KEY)
        .await?
        .unwrap_or_default())
}

pub(crate) async fn put_policy<H: Host>(
    host: &H,
    policy: &ComputePoolPolicy,
) -> Result<(), HostError> {
    put(host, POOL_NAMESPACE, POOL_POLICY_KEY, policy).await
}

pub(crate) async fn get_pin<H: Host>(
    host: &H,
    session_id: &str,
) -> Result<Option<ComputePin>, HostError> {
    get(host, PINS_NAMESPACE, session_id).await
}

pub(crate) async fn put_pin<H: Host>(host: &H, pin: &ComputePin) -> Result<(), HostError> {
    put(host, PINS_NAMESPACE, &pin.session_id, pin).await
}

pub(crate) async fn delete_pin<H: Host>(host: &H, session_id: &str) -> Result<(), HostError> {
    delete(host, PINS_NAMESPACE, session_id).await
}

pub(crate) async fn list_pins<H: Host>(
    host: &H,
) -> Result<BTreeMap<String, ComputePin>, HostError> {
    list_map(host, PINS_NAMESPACE).await
}

pub(crate) async fn get_override<H: Host>(
    host: &H,
    session_id: &str,
) -> Result<Option<String>, HostError> {
    get(host, OVERRIDES_NAMESPACE, session_id).await
}

pub(crate) async fn put_override<H: Host>(
    host: &H,
    session_id: &str,
    provider_id: &str,
) -> Result<(), HostError> {
    put(host, OVERRIDES_NAMESPACE, session_id, &provider_id).await
}

pub(crate) async fn delete_override<H: Host>(host: &H, session_id: &str) -> Result<(), HostError> {
    delete(host, OVERRIDES_NAMESPACE, session_id).await
}
