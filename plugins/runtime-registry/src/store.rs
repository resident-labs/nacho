use std::collections::BTreeMap;

use nacho_contracts::services;
use nacho_contracts::storage::{
    KvDeleteReq, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq,
};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::host::{Host, HostError, call_json, call_void, encode};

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

pub(crate) async fn delete<H: Host>(
    host: &H,
    namespace: &str,
    key: &str,
) -> Result<(), HostError> {
    let request = KvDeleteReq {
        namespace: namespace.to_owned(),
        key: key.to_owned(),
    };
    call_void(host, services::STORAGE, "kv_delete", &request).await
}
