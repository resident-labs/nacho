use std::collections::{BTreeMap, BTreeSet};

use nacho_contracts::services;
use nacho_contracts::storage::{KvDeleteReq, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq};
use serde_json::Value;

use crate::host::{Host, HostError, call_json, call_void};

pub(crate) struct CommitReport {
    pub modified: Vec<String>,
    pub deleted: Vec<String>,
}

pub(crate) fn namespace(session_id: &str) -> String {
    format!("vfs:{session_id}")
}

pub(crate) fn validate_path(path: &str) -> Result<(), HostError> {
    let unsafe_path = path.is_empty()
        || path.starts_with('/')
        || path.starts_with('\\')
        || path.split(['/', '\\']).any(|segment| segment == "..");
    if unsafe_path {
        return Err(HostError::new(
            "invalid_path",
            format!("unsafe workspace path: {path}"),
        ));
    }
    Ok(())
}

pub(crate) async fn read<H: Host>(
    host: &H,
    session_id: &str,
    path: &str,
) -> Result<Option<String>, HostError> {
    validate_path(path)?;
    let request = KvGetReq {
        namespace: namespace(session_id),
        key: path.to_owned(),
    };
    let response: KvGetRes = call_json(host, services::STORAGE, "kv_get", &request).await?;
    Ok(response.value.and_then(string_value))
}

pub(crate) async fn write<H: Host>(
    host: &H,
    session_id: &str,
    path: &str,
    content: &str,
) -> Result<(), HostError> {
    validate_path(path)?;
    let request = KvPutReq {
        namespace: namespace(session_id),
        key: path.to_owned(),
        value: Value::String(content.to_owned()),
    };
    call_void(host, services::STORAGE, "kv_put", &request).await
}

pub(crate) async fn remove<H: Host>(
    host: &H,
    session_id: &str,
    path: &str,
) -> Result<(), HostError> {
    validate_path(path)?;
    let request = KvDeleteReq {
        namespace: namespace(session_id),
        key: path.to_owned(),
    };
    call_void(host, services::STORAGE, "kv_delete", &request).await
}

pub(crate) async fn list<H: Host>(
    host: &H,
    session_id: &str,
    prefix: &str,
) -> Result<Vec<String>, HostError> {
    let request = KvListReq {
        namespace: namespace(session_id),
        prefix: prefix.to_owned(),
    };
    let response: KvListRes = call_json(host, services::STORAGE, "kv_list", &request).await?;
    let paths = response
        .entries
        .into_iter()
        .map(|entry| entry.key)
        .collect::<BTreeSet<_>>();
    Ok(paths.into_iter().collect())
}

pub(crate) async fn snapshot<H: Host>(
    host: &H,
    session_id: &str,
) -> Result<BTreeMap<String, String>, HostError> {
    let request = KvListReq {
        namespace: namespace(session_id),
        prefix: String::new(),
    };
    let response: KvListRes = call_json(host, services::STORAGE, "kv_list", &request).await?;
    Ok(response
        .entries
        .into_iter()
        .filter_map(|entry| string_value(entry.value).map(|content| (entry.key, content)))
        .collect())
}

pub(crate) async fn file_sizes<H: Host>(
    host: &H,
    session_id: &str,
) -> Result<BTreeMap<String, u64>, HostError> {
    let request = KvListReq {
        namespace: namespace(session_id),
        prefix: String::new(),
    };
    let response: KvListRes = call_json(host, services::STORAGE, "kv_list", &request).await?;
    Ok(response
        .entries
        .into_iter()
        .filter_map(|entry| entry.value.as_str().map(|s| (entry.key, s.len() as u64)))
        .collect())
}

pub(crate) async fn commit<H: Host>(
    host: &H,
    session_id: &str,
    changes: BTreeMap<String, String>,
    deleted: Vec<String>,
) -> Result<CommitReport, HostError> {
    let mut modified = Vec::with_capacity(changes.len());
    for (path, content) in &changes {
        write(host, session_id, path, content).await?;
        modified.push(path.clone());
    }
    let deleted = deleted.into_iter().collect::<BTreeSet<_>>();
    for path in &deleted {
        remove(host, session_id, path).await?;
    }
    Ok(CommitReport {
        modified,
        deleted: deleted.into_iter().collect(),
    })
}

fn string_value(value: Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}
