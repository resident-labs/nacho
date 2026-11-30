mod batch;
mod cache;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Mutex, MutexGuard, RwLock};

use nacho_contracts::services;
use nacho_contracts::storage::{
    KvBatchReq, KvBatchRes, KvDeleteReq, KvEntry, KvGetReq, KvGetRes, KvListReq, KvListRes,
    KvPutReq, LogAppendReq, LogAppendRes, LogEntry, LogReadReq, LogReadRes,
};
use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};
use rusqlite::{Connection, TransactionBehavior, params};

use batch::{apply_batch_to_cache, execute_kv_batch_tx};
use cache::{CachedKv, MemoryCache};

const PLUGIN_ID: &str = "nacho.host.storage-sqlite";
const DEFAULT_LOG_LIMIT: usize = 1_000;
const JSON_CT: &str = "application/json";

pub struct SqliteStoragePlugin {
    connection: Mutex<Connection>,
    cache: RwLock<MemoryCache>,
}

impl SqliteStoragePlugin {
    pub fn in_memory() -> Result<Self, KernelError> {
        let connection = Connection::open_in_memory().map_err(storage_err)?;
        Self::from_connection(connection)
    }

    pub fn open(path: impl AsRef<Path>) -> Result<Self, KernelError> {
        let connection = Connection::open(path).map_err(storage_err)?;
        Self::from_connection(connection)
    }

    fn from_connection(connection: Connection) -> Result<Self, KernelError> {
        connection
            .execute_batch(
                "PRAGMA journal_mode = WAL;
                 PRAGMA synchronous = NORMAL;
                 PRAGMA temp_store = MEMORY;
                 PRAGMA mmap_size = 268435456;
                 PRAGMA cache_size = -32000;
                 PRAGMA busy_timeout = 5000;
                 CREATE TABLE IF NOT EXISTS kv (
                    namespace TEXT NOT NULL,
                    key TEXT NOT NULL,
                    value TEXT NOT NULL,
                    version INTEGER NOT NULL DEFAULT 1,
                    PRIMARY KEY(namespace, key)
                );
                CREATE TABLE IF NOT EXISTS logs (
                    stream TEXT NOT NULL,
                    seq INTEGER NOT NULL,
                    data TEXT NOT NULL,
                    PRIMARY KEY(stream, seq)
                );",
            )
            .map_err(storage_err)?;
        ensure_kv_version_column(&connection)?;
        Ok(Self {
            connection: Mutex::new(connection),
            cache: RwLock::new(MemoryCache::default()),
        })
    }

    fn connection(&self) -> Result<MutexGuard<'_, Connection>, KernelError> {
        self.connection
            .lock()
            .map_err(|_| KernelError::plugin("storage", "sqlite mutex is poisoned"))
    }

    fn ensure_namespace(&self, namespace: &str) -> Result<(), KernelError> {
        {
            let guard = self.cache.read().unwrap_or_else(|e| e.into_inner());
            if guard.kv.contains_key(namespace) {
                return Ok(());
            }
        }
        let connection = self.connection()?;
        let mut stmt = connection
            .prepare_cached("SELECT key, value, version FROM kv WHERE namespace = ?1 ORDER BY key")
            .map_err(storage_err)?;
        let rows = stmt
            .query_map(params![namespace], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })
            .map_err(storage_err)?;
        let mut loaded = BTreeMap::new();
        for row in rows {
            let (key, text, version) = row.map_err(storage_err)?;
            loaded.insert(
                key,
                CachedKv {
                    value: serde_json::from_str(&text).map_err(json_err)?,
                    version: version as u64,
                },
            );
        }
        let mut guard = self.cache.write().unwrap_or_else(|e| e.into_inner());
        guard.kv.entry(namespace.to_owned()).or_insert(loaded);
        Ok(())
    }

    fn ensure_stream(&self, stream: &str) -> Result<(), KernelError> {
        {
            let guard = self.cache.read().unwrap_or_else(|e| e.into_inner());
            if guard.logs.contains_key(stream) {
                return Ok(());
            }
        }
        let connection = self.connection()?;
        let mut stmt = connection
            .prepare_cached("SELECT seq, data FROM logs WHERE stream = ?1 ORDER BY seq")
            .map_err(storage_err)?;
        let rows = stmt
            .query_map(params![stream], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(storage_err)?;
        let mut loaded = Vec::new();
        for row in rows {
            let (seq, data) = row.map_err(storage_err)?;
            loaded.push(LogEntry {
                seq: seq as u64,
                data: serde_json::from_str(&data).map_err(json_err)?,
            });
        }
        let mut guard = self.cache.write().unwrap_or_else(|e| e.into_inner());
        guard.logs.entry(stream.to_owned()).or_insert(loaded);
        Ok(())
    }

    fn kv_get(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: KvGetReq = input.parse_json()?;
        let cache_key = (req.namespace.clone(), req.key.clone());
        {
            let guard = self.cache.read().unwrap_or_else(|e| e.into_inner());
            if let Some(bytes) = guard.kv_get_bytes.get(&cache_key) {
                return Ok(json_payload(bytes));
            }
        }
        self.ensure_namespace(&req.namespace)?;
        let (value, version, observed_gen) = {
            let guard = self.cache.read().unwrap_or_else(|e| e.into_inner());
            let (val, ver) = match guard.kv.get(&req.namespace).and_then(|ns| ns.get(&req.key)) {
                Some(entry) => (Some(entry.value.clone()), entry.version),
                None => (None, 0),
            };
            (val, ver, guard.generation)
        };
        let payload = Payload::json(&KvGetRes { value, version })?;
        let mut guard = self.cache.write().unwrap_or_else(|e| e.into_inner());
        guard.cache_kv_get_bytes(cache_key, observed_gen, payload.body.as_slice());
        Ok(payload)
    }

    fn kv_put(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: KvPutReq = input.parse_json()?;
        let text = serde_json::to_string(&req.value).map_err(json_err)?;
        let connection = self.connection()?;
        let version: u64 = {
            let mut stmt = connection
                .prepare_cached(
                    "INSERT INTO kv (namespace, key, value, version) VALUES (?1, ?2, ?3, 1)
                     ON CONFLICT(namespace, key) DO UPDATE SET value = excluded.value, version = kv.version + 1
                     RETURNING version",
                )
                .map_err(storage_err)?;
            let next: i64 = stmt
                .query_row(params![req.namespace, req.key, text], |row| row.get(0))
                .map_err(storage_err)?;
            next as u64
        };
        let mut guard = self.cache.write().unwrap_or_else(|e| e.into_inner());
        guard.bump_generation();
        if let Some(ns) = guard.kv.get_mut(&req.namespace) {
            ns.insert(
                req.key.clone(),
                CachedKv {
                    value: req.value,
                    version,
                },
            );
        }
        guard.kv_get_bytes.remove(&(req.namespace.clone(), req.key));
        guard.invalidate_namespace_lists(&req.namespace);
        ok_payload()
    }

    fn kv_delete(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: KvDeleteReq = input.parse_json()?;
        let connection = self.connection()?;
        {
            let mut stmt = connection
                .prepare_cached("DELETE FROM kv WHERE namespace = ?1 AND key = ?2")
                .map_err(storage_err)?;
            stmt.execute(params![req.namespace, req.key])
                .map_err(storage_err)?;
        }
        let mut guard = self.cache.write().unwrap_or_else(|e| e.into_inner());
        guard.bump_generation();
        if let Some(ns) = guard.kv.get_mut(&req.namespace) {
            ns.remove(&req.key);
        }
        guard.kv_get_bytes.remove(&(req.namespace.clone(), req.key));
        guard.invalidate_namespace_lists(&req.namespace);
        ok_payload()
    }

    fn kv_list(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: KvListReq = input.parse_json()?;
        let cache_key = (req.namespace.clone(), req.prefix.clone());
        {
            let guard = self.cache.read().unwrap_or_else(|e| e.into_inner());
            if let Some(bytes) = guard.kv_list_bytes.get(&cache_key) {
                return Ok(json_payload(bytes));
            }
        }
        self.ensure_namespace(&req.namespace)?;
        let (entries, observed_gen): (Vec<KvEntry>, u64) = {
            let guard = self.cache.read().unwrap_or_else(|e| e.into_inner());
            let items = guard
                .kv
                .get(&req.namespace)
                .map(|ns| {
                    ns.iter()
                        .filter(|(k, _)| k.starts_with(&req.prefix))
                        .map(|(k, v)| KvEntry {
                            key: k.clone(),
                            value: v.value.clone(),
                        })
                        .collect()
                })
                .unwrap_or_default();
            (items, guard.generation)
        };
        let payload = Payload::json(&KvListRes { entries })?;
        let mut guard = self.cache.write().unwrap_or_else(|e| e.into_inner());
        guard.cache_kv_list_bytes(cache_key, observed_gen, payload.body.as_slice());
        Ok(payload)
    }

    fn kv_batch(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: KvBatchReq = input.parse_json()?;
        if req.ops.is_empty() {
            return Payload::json(&KvBatchRes {
                applied: true,
                versions: Vec::new(),
                conflicts: Vec::new(),
            });
        }
        let mut connection = self.connection()?;
        let res = execute_kv_batch_tx(&mut connection, &req.ops)?;
        if res.applied {
            let mut guard = self.cache.write().unwrap_or_else(|e| e.into_inner());
            apply_batch_to_cache(&mut guard, req.ops, &res.versions);
        }
        Payload::json(&res)
    }

    fn log_append(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: LogAppendReq = input.parse_json()?;
        let data_text = serde_json::to_string(&req.data).map_err(json_err)?;
        let mut connection = self.connection()?;
        let seq = append_log_tx(&mut connection, &req.stream, &data_text, req.expected_seq)?;
        let mut guard = self.cache.write().unwrap_or_else(|e| e.into_inner());
        guard.bump_generation();
        if let Some(entries) = guard.logs.get_mut(&req.stream) {
            entries.push(LogEntry {
                seq,
                data: req.data,
            });
        }
        guard.log_full_bytes.remove(&req.stream);
        Payload::json(&LogAppendRes { seq })
    }

    fn log_read(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: LogReadReq = input.parse_json()?;
        let cacheable = req.after_seq == 0 && req.limit.is_none();
        if cacheable {
            let guard = self.cache.read().unwrap_or_else(|e| e.into_inner());
            if let Some(bytes) = guard.log_full_bytes.get(&req.stream) {
                return Ok(json_payload(bytes));
            }
        }
        self.ensure_stream(&req.stream)?;
        let limit = req.limit.unwrap_or(DEFAULT_LOG_LIMIT);
        let (entries, observed_gen): (Vec<LogEntry>, u64) = {
            let guard = self.cache.read().unwrap_or_else(|e| e.into_inner());
            let items = match guard.logs.get(&req.stream) {
                Some(all) => {
                    let start = all.partition_point(|entry| entry.seq <= req.after_seq);
                    all[start..].iter().take(limit).cloned().collect()
                }
                None => Vec::new(),
            };
            (items, guard.generation)
        };
        let payload = Payload::json(&LogReadRes { entries })?;
        if cacheable {
            let mut guard = self.cache.write().unwrap_or_else(|e| e.into_inner());
            guard.cache_log_full_bytes(req.stream, observed_gen, payload.body.as_slice());
        }
        Ok(payload)
    }

    fn dispatch(&self, method: &str, input: Payload) -> Result<Payload, KernelError> {
        match method {
            "kv_get" => self.kv_get(input),
            "kv_put" => self.kv_put(input),
            "kv_delete" => self.kv_delete(input),
            "kv_list" => self.kv_list(input),
            "kv_batch" => self.kv_batch(input),
            "log_append" => self.log_append(input),
            "log_read" => self.log_read(input),
            other => Err(KernelError::plugin(
                "unknown_method",
                format!("unknown storage method: {other}"),
            )),
        }
    }
}

impl PluginInstance for SqliteStoragePlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: PLUGIN_ID.to_owned(),
            version: "0.1.0".to_owned(),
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
            for service in self.describe().provides {
                ctx.provide_service(service)?;
            }
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            if service != services::STORAGE {
                return Err(KernelError::ServiceNotFound(service.to_owned()));
            }
            self.dispatch(method, input)
        })
    }
}

fn ensure_kv_version_column(connection: &Connection) -> Result<(), KernelError> {
    let has_version = {
        let mut stmt = connection
            .prepare("PRAGMA table_info(kv)")
            .map_err(storage_err)?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(1))
            .map_err(storage_err)?;
        let mut found = false;
        for row in rows {
            if row.map_err(storage_err)? == "version" {
                found = true;
            }
        }
        found
    };
    if !has_version {
        connection
            .execute(
                "ALTER TABLE kv ADD COLUMN version INTEGER NOT NULL DEFAULT 1",
                [],
            )
            .map_err(storage_err)?;
    }
    Ok(())
}

fn append_log_tx(
    connection: &mut Connection,
    stream: &str,
    data_text: &str,
    expected_seq: Option<u64>,
) -> Result<u64, KernelError> {
    let tx = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(storage_err)?;
    let current_seq: u64 = {
        let mut max_stmt = tx
            .prepare_cached("SELECT COALESCE(MAX(seq), 0) FROM logs WHERE stream = ?1")
            .map_err(storage_err)?;
        let current: i64 = max_stmt
            .query_row(params![stream], |row| row.get(0))
            .map_err(storage_err)?;
        current as u64
    };
    match expected_seq {
        Some(expected) if expected != current_seq => {
            tx.rollback().map_err(storage_err)?;
            return Err(KernelError::plugin(
                "conflict",
                format!(
                    "log_append conflict on stream {stream}: expected_seq {expected}, current_seq {current_seq}"
                ),
            ));
        }
        _ => {}
    }
    let next_seq = current_seq + 1;
    {
        let mut ins_stmt = tx
            .prepare_cached("INSERT INTO logs (stream, seq, data) VALUES (?1, ?2, ?3)")
            .map_err(storage_err)?;
        ins_stmt
            .execute(params![stream, next_seq as i64, data_text])
            .map_err(storage_err)?;
    }
    tx.commit().map_err(storage_err)?;
    Ok(next_seq)
}

fn json_payload(bytes: &[u8]) -> Payload {
    Payload {
        content_type: JSON_CT.to_owned(),
        body: bytes.to_vec(),
    }
}

fn ok_payload() -> Result<Payload, KernelError> {
    Payload::json(&serde_json::json!({ "ok": true }))
}

fn storage_err(error: rusqlite::Error) -> KernelError {
    KernelError::plugin("storage", error.to_string())
}

fn json_err(error: serde_json::Error) -> KernelError {
    KernelError::Serialization(error.to_string())
}
