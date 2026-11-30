use std::collections::HashMap;

use nacho_contracts::{services, storage};
use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::json;
use wasm_bindgen::prelude::wasm_bindgen;
use wasm_bindgen::{JsCast, JsValue};
use worker::{SqlStorage, SqlStorageValue, Storage};

use crate::stream_cf::StreamHub;

const PLUGIN_ID: &str = "nacho.cf.storage-do";
const VERSION: &str = "0.1.0";
const DEFAULT_LOG_LIMIT: usize = 512;
const MAX_LOG_LIMIT: usize = 4096;
const CREATE_KV: &str = "CREATE TABLE IF NOT EXISTS kv (namespace TEXT NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL, version INTEGER NOT NULL DEFAULT 1, PRIMARY KEY (namespace, key))";
const CREATE_LOGS: &str = "CREATE TABLE IF NOT EXISTS logs (stream TEXT NOT NULL, seq INTEGER NOT NULL, data TEXT NOT NULL, PRIMARY KEY (stream, seq))";

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(extends = js_sys::Object)]
    type TransactionSyncStorage;

    #[wasm_bindgen(method, catch, js_name = transactionSync)]
    fn transaction_sync(
        this: &TransactionSyncStorage,
        closure: &mut dyn FnMut() -> Result<(), JsValue>,
    ) -> Result<(), JsValue>;
}

struct SyncStorage(Storage);

unsafe impl Send for SyncStorage {}
unsafe impl Sync for SyncStorage {}

pub struct DoSqliteStoragePlugin {
    storage: SyncStorage,
    sql: SqlStorage,
    hub: StreamHub,
}

#[derive(Deserialize)]
struct TableInfoRow {
    name: String,
}

#[derive(Deserialize)]
struct ValueVersionRow {
    value: String,
    version: i64,
}

#[derive(Deserialize)]
struct VersionRow {
    version: i64,
}

#[derive(Deserialize)]
struct KvRow {
    key: String,
    value: String,
}

#[derive(Deserialize)]
struct SeqRow {
    seq: i64,
}

#[derive(Deserialize)]
struct LogRow {
    seq: i64,
    data: String,
}

enum PreparedBatchOp {
    Put {
        namespace: String,
        key: String,
        value: serde_json::Value,
        encoded: String,
    },
    Delete {
        namespace: String,
        key: String,
    },
}

fn storage_failure(error: worker::Error) -> KernelError {
    KernelError::plugin("storage", error.to_string())
}

fn json_failure(error: serde_json::Error) -> KernelError {
    KernelError::Serialization(error.to_string())
}

fn decode<T: DeserializeOwned>(raw: &str) -> Result<T, KernelError> {
    serde_json::from_str(raw).map_err(json_failure)
}

fn encode<T: serde::Serialize>(value: &T) -> Result<String, KernelError> {
    serde_json::to_string(value).map_err(json_failure)
}

fn char_count(text: &str) -> i64 {
    text.chars().count() as i64
}

impl DoSqliteStoragePlugin {
    pub fn new(storage: Storage, hub: StreamHub) -> Self {
        let sql = storage.sql();
        Self {
            storage: SyncStorage(storage),
            sql,
            hub,
        }
    }

    fn run_transaction_sync<T, F>(&self, body: F) -> Result<T, KernelError>
    where
        F: FnOnce() -> Result<T, KernelError>,
    {
        let mut body = Some(body);
        let mut outcome: Option<Result<T, KernelError>> = None;
        let mut cb = || -> Result<(), JsValue> {
            let result = match body.take() {
                Some(run) => run(),
                None => Err(KernelError::plugin("storage", "transaction already ran")),
            };
            match result {
                Ok(value) => {
                    outcome = Some(Ok(value));
                    Ok(())
                }
                Err(error) => {
                    let js_err = JsValue::from_str(&error.to_string());
                    outcome = Some(Err(error));
                    Err(js_err)
                }
            }
        };
        let target: &TransactionSyncStorage = self.storage.0.as_raw().unchecked_ref();
        let tx_res = target.transaction_sync(&mut cb);
        match (tx_res, outcome) {
            (Ok(()), Some(Ok(value))) => Ok(value),
            (_, Some(Err(error))) => Err(error),
            (Err(js_err), _) => Err(KernelError::plugin(
                "storage",
                js_err
                    .as_string()
                    .unwrap_or_else(|| format!("{js_err:?}")),
            )),
            (Ok(()), None) => Err(KernelError::plugin(
                "storage",
                "transactionSync completed without executing callback",
            )),
        }
    }

    fn exec(
        &self,
        query: &str,
        bindings: Vec<SqlStorageValue>,
    ) -> Result<worker::SqlCursor, KernelError> {
        self.sql.exec(query, bindings).map_err(storage_failure)
    }

    fn rows<T: DeserializeOwned>(
        &self,
        query: &str,
        bindings: Vec<SqlStorageValue>,
    ) -> Result<Vec<T>, KernelError> {
        self.exec(query, bindings)?
            .to_array()
            .map_err(storage_failure)
    }

    fn ensure_kv_version_column(&self) -> Result<(), KernelError> {
        let cols: Vec<TableInfoRow> = self.rows("PRAGMA table_info(kv)", Vec::new())?;
        if !cols.iter().any(|col| col.name == "version") {
            self.exec(
                "ALTER TABLE kv ADD COLUMN version INTEGER NOT NULL DEFAULT 1",
                Vec::new(),
            )?;
        }
        Ok(())
    }

    fn kv_version(&self, namespace: &str, key: &str) -> Result<u64, KernelError> {
        let rows: Vec<VersionRow> = self.rows(
            "SELECT version FROM kv WHERE namespace = ? AND key = ? LIMIT 1",
            vec![namespace.to_owned().into(), key.to_owned().into()],
        )?;
        Ok(rows.first().map_or(0, |row| row.version as u64))
    }

    fn kv_get(&self, req: storage::KvGetReq) -> Result<storage::KvGetRes, KernelError> {
        let rows: Vec<ValueVersionRow> = self.rows(
            "SELECT value, version FROM kv WHERE namespace = ? AND key = ? LIMIT 1",
            vec![req.namespace.into(), req.key.into()],
        )?;
        let (value, version) = match rows.first() {
            Some(row) => (Some(decode(&row.value)?), row.version as u64),
            None => (None, 0),
        };
        Ok(storage::KvGetRes { value, version })
    }

    fn kv_put(&self, req: storage::KvPutReq) -> Result<serde_json::Value, KernelError> {
        let value = encode(&req.value)?;
        self.exec(
            "INSERT INTO kv (namespace, key, value, version) VALUES (?, ?, ?, 1) ON CONFLICT (namespace, key) DO UPDATE SET value = excluded.value, version = kv.version + 1",
            vec![req.namespace.clone().into(), req.key.clone().into(), value.into()],
        )?;
        if is_syncable_kv(&req.namespace) {
            self.hub.broadcast_all(&json!({
                "type": "kv_put",
                "namespace": req.namespace,
                "key": req.key,
                "value": req.value
            }));
        }
        Ok(serde_json::json!({ "ok": true }))
    }

    fn kv_delete(&self, req: storage::KvDeleteReq) -> Result<serde_json::Value, KernelError> {
        self.exec(
            "DELETE FROM kv WHERE namespace = ? AND key = ?",
            vec![req.namespace.clone().into(), req.key.clone().into()],
        )?;
        if is_syncable_kv(&req.namespace) {
            self.hub.broadcast_all(&json!({
                "type": "kv_delete",
                "namespace": req.namespace,
                "key": req.key
            }));
        }
        Ok(serde_json::json!({ "ok": true }))
    }

    fn kv_list(&self, req: storage::KvListReq) -> Result<storage::KvListRes, KernelError> {
        let rows: Vec<KvRow> = if req.prefix.is_empty() {
            self.rows(
                "SELECT key, value FROM kv WHERE namespace = ? ORDER BY key",
                vec![req.namespace.into()],
            )?
        } else {
            self.rows(
                "SELECT key, value FROM kv WHERE namespace = ? AND substr(key, 1, ?) = ? ORDER BY key",
                vec![
                    req.namespace.into(),
                    char_count(&req.prefix).into(),
                    req.prefix.into(),
                ],
            )?
        };
        let entries = rows
            .into_iter()
            .map(|row| {
                Ok(storage::KvEntry {
                    key: row.key,
                    value: decode(&row.value)?,
                })
            })
            .collect::<Result<Vec<_>, KernelError>>()?;
        Ok(storage::KvListRes { entries })
    }

    fn validate_batch(
        &self,
        ops: &[storage::KvBatchOp],
    ) -> Result<(Vec<u64>, Vec<storage::KvConflict>), KernelError> {
        let mut working: HashMap<(String, String), u64> = HashMap::new();
        let mut versions = Vec::with_capacity(ops.len());
        let mut conflicts = Vec::new();
        for op in ops {
            let (namespace, key, expected_version, is_put) = batch_op_meta(op);
            let map_key = (namespace.to_owned(), key.to_owned());
            let actual_version = match working.get(&map_key) {
                Some(&v) => v,
                None => {
                    let v = self.kv_version(namespace, key)?;
                    working.insert(map_key.clone(), v);
                    v
                }
            };
            match expected_version {
                Some(expected) if expected != actual_version => {
                    conflicts.push(storage::KvConflict {
                        namespace: namespace.to_owned(),
                        key: key.to_owned(),
                        expected_version: expected,
                        actual_version,
                    });
                }
                _ => {
                    let next_version = if is_put { actual_version + 1 } else { 0 };
                    working.insert(map_key, next_version);
                    versions.push(next_version);
                }
            }
        }
        Ok((versions, conflicts))
    }

    fn execute_batch_sql(&self, ops: &[PreparedBatchOp]) -> Result<(), KernelError> {
        for op in ops {
            match op {
                PreparedBatchOp::Put {
                    namespace,
                    key,
                    encoded,
                    ..
                } => {
                    self.exec(
                        "INSERT INTO kv (namespace, key, value, version) VALUES (?, ?, ?, 1) ON CONFLICT (namespace, key) DO UPDATE SET value = excluded.value, version = kv.version + 1",
                        vec![
                            namespace.clone().into(),
                            key.clone().into(),
                            encoded.clone().into(),
                        ],
                    )?;
                }
                PreparedBatchOp::Delete { namespace, key } => {
                    self.exec(
                        "DELETE FROM kv WHERE namespace = ? AND key = ?",
                        vec![namespace.clone().into(), key.clone().into()],
                    )?;
                }
            }
        }
        Ok(())
    }

    fn broadcast_batch_op(&self, op: PreparedBatchOp) {
        match op {
            PreparedBatchOp::Put {
                namespace,
                key,
                value,
                ..
            } if is_syncable_kv(&namespace) => {
                self.hub.broadcast_all(&json!({
                    "type": "kv_put",
                    "namespace": namespace,
                    "key": key,
                    "value": value
                }));
            }
            PreparedBatchOp::Delete { namespace, key } if is_syncable_kv(&namespace) => {
                self.hub.broadcast_all(&json!({
                    "type": "kv_delete",
                    "namespace": namespace,
                    "key": key
                }));
            }
            _ => {}
        }
    }

    fn kv_batch(&self, req: storage::KvBatchReq) -> Result<storage::KvBatchRes, KernelError> {
        if req.ops.is_empty() {
            return Ok(storage::KvBatchRes {
                applied: true,
                versions: Vec::new(),
                conflicts: Vec::new(),
            });
        }
        let (res, applied_ops) = self.run_transaction_sync(move || {
            let (versions, conflicts) = self.validate_batch(&req.ops)?;
            if !conflicts.is_empty() {
                return Ok((
                    storage::KvBatchRes {
                        applied: false,
                        versions: Vec::new(),
                        conflicts,
                    },
                    Vec::new(),
                ));
            }
            let prepared = prepare_batch_ops(req.ops)?;
            self.execute_batch_sql(&prepared)?;
            Ok((
                storage::KvBatchRes {
                    applied: true,
                    versions,
                    conflicts: Vec::new(),
                },
                prepared,
            ))
        })?;
        for op in applied_ops {
            self.broadcast_batch_op(op);
        }
        Ok(res)
    }

    fn log_append(&self, req: storage::LogAppendReq) -> Result<storage::LogAppendRes, KernelError> {
        let data = encode(&req.data)?;
        let stream = req.stream;
        let rows: Vec<SeqRow> = self.rows(
            "SELECT COALESCE(MAX(seq), 0) AS seq FROM logs WHERE stream = ?",
            vec![stream.clone().into()],
        )?;
        let current_seq = rows.first().map_or(0, |row| row.seq) as u64;
        match req.expected_seq {
            Some(expected) if expected != current_seq => {
                return Err(KernelError::plugin(
                    "conflict",
                    format!(
                        "log_append conflict on stream {stream}: expected_seq {expected}, current_seq {current_seq}"
                    ),
                ));
            }
            _ => {}
        }
        let seq = current_seq + 1;
        self.exec(
            "INSERT INTO logs (stream, seq, data) VALUES (?, ?, ?)",
            vec![stream.clone().into(), (seq as i64).into(), data.into()],
        )?;
        if !stream.starts_with("session:") {
            self.hub.broadcast_all(&json!({
                "type": "log_append",
                "stream": stream,
                "seq": seq,
                "data": req.data
            }));
        }
        Ok(storage::LogAppendRes { seq })
    }

    fn log_read(&self, req: storage::LogReadReq) -> Result<storage::LogReadRes, KernelError> {
        let limit = req.limit.unwrap_or(DEFAULT_LOG_LIMIT).min(MAX_LOG_LIMIT);
        let rows: Vec<LogRow> = self.rows(
            "SELECT seq, data FROM logs WHERE stream = ? AND seq > ? ORDER BY seq LIMIT ?",
            vec![
                req.stream.into(),
                (req.after_seq as i64).into(),
                (limit as i64).into(),
            ],
        )?;
        let entries = rows
            .into_iter()
            .map(|row| {
                Ok(storage::LogEntry {
                    seq: row.seq as u64,
                    data: decode(&row.data)?,
                })
            })
            .collect::<Result<Vec<_>, KernelError>>()?;
        Ok(storage::LogReadRes { entries })
    }
}

fn batch_op_meta(op: &storage::KvBatchOp) -> (&str, &str, Option<u64>, bool) {
    match op {
        storage::KvBatchOp::Put {
            namespace,
            key,
            expected_version,
            ..
        } => (namespace.as_str(), key.as_str(), *expected_version, true),
        storage::KvBatchOp::Delete {
            namespace,
            key,
            expected_version,
        } => (namespace.as_str(), key.as_str(), *expected_version, false),
    }
}

fn prepare_batch_ops(ops: Vec<storage::KvBatchOp>) -> Result<Vec<PreparedBatchOp>, KernelError> {
    ops.into_iter()
        .map(|op| match op {
            storage::KvBatchOp::Put {
                namespace,
                key,
                value,
                ..
            } => {
                let encoded = encode(&value)?;
                Ok(PreparedBatchOp::Put {
                    namespace,
                    key,
                    value,
                    encoded,
                })
            }
            storage::KvBatchOp::Delete { namespace, key, .. } => {
                Ok(PreparedBatchOp::Delete { namespace, key })
            }
        })
        .collect()
}

fn is_syncable_kv(namespace: &str) -> bool {
    !matches!(
        namespace,
        "checkpoints"
            | "ui_state"
            | "loop_stream"
            | "exec_stream"
            | "repo_hydration"
            | "sandbox_meta"
            | "orchestration_meta"
            | "swarm_meta"
    ) && !namespace.starts_with("providers_")
        && !namespace.starts_with("cloud_")
        && !namespace.starts_with("runtime_")
        && !namespace.starts_with("projects_")
}

fn dispatch(
    plugin: &DoSqliteStoragePlugin,
    method: &str,
    input: Payload,
) -> Result<Payload, KernelError> {
    match method {
        "kv_get" => Payload::json(&plugin.kv_get(input.parse_json()?)?),
        "kv_put" => Payload::json(&plugin.kv_put(input.parse_json()?)?),
        "kv_delete" => Payload::json(&plugin.kv_delete(input.parse_json()?)?),
        "kv_list" => Payload::json(&plugin.kv_list(input.parse_json()?)?),
        "kv_batch" => Payload::json(&plugin.kv_batch(input.parse_json()?)?),
        "log_append" => Payload::json(&plugin.log_append(input.parse_json()?)?),
        "log_read" => Payload::json(&plugin.log_read(input.parse_json()?)?),
        other => Err(KernelError::plugin("unknown_method", other)),
    }
}

impl PluginInstance for DoSqliteStoragePlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: PLUGIN_ID.to_owned(),
            version: VERSION.to_owned(),
            provides: vec![services::STORAGE.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            self.exec(CREATE_KV, Vec::new())?;
            self.ensure_kv_version_column()?;
            self.exec(CREATE_LOGS, Vec::new())?;
            ctx.provide_service(services::STORAGE)?;
            tracing::debug!(plugin = PLUGIN_ID, "mounted");
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        _service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move { dispatch(self, method, input) })
    }
}