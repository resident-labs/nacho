use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KvGetReq {
    pub namespace: String,
    pub key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KvGetRes {
    pub value: Option<serde_json::Value>,
    #[serde(default)]
    pub version: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KvPutReq {
    pub namespace: String,
    pub key: String,
    pub value: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KvDeleteReq {
    pub namespace: String,
    pub key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KvListReq {
    pub namespace: String,
    #[serde(default)]
    pub prefix: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KvEntry {
    pub key: String,
    pub value: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KvListRes {
    pub entries: Vec<KvEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum KvBatchOp {
    Put {
        namespace: String,
        key: String,
        value: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_version: Option<u64>,
    },
    Delete {
        namespace: String,
        key: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_version: Option<u64>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KvBatchReq {
    pub ops: Vec<KvBatchOp>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KvConflict {
    pub namespace: String,
    pub key: String,
    pub expected_version: u64,
    pub actual_version: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KvBatchRes {
    pub applied: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub versions: Vec<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflicts: Vec<KvConflict>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogAppendReq {
    pub stream: String,
    pub data: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_seq: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogAppendRes {
    pub seq: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogReadReq {
    pub stream: String,
    #[serde(default)]
    pub after_seq: u64,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogEntry {
    pub seq: u64,
    pub data: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogReadRes {
    pub entries: Vec<LogEntry>,
}
