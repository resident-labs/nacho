use nacho_contracts::storage::{KvBatchOp, KvBatchRes, KvConflict};
use nacho_kernel::KernelError;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use super::cache::{CachedKv, MemoryCache};
use super::{json_err, storage_err};

enum BatchOpOutcome {
    Applied(u64),
    Conflict(KvConflict),
}

fn query_kv_version(
    tx: &Transaction<'_>,
    namespace: &str,
    key: &str,
) -> Result<u64, KernelError> {
    let mut stmt = tx
        .prepare_cached("SELECT version FROM kv WHERE namespace = ?1 AND key = ?2")
        .map_err(storage_err)?;
    let version: Option<i64> = stmt
        .query_row(params![namespace, key], |row| row.get(0))
        .optional()
        .map_err(storage_err)?;
    Ok(version.map_or(0, |v| v as u64))
}

fn apply_batch_op_tx(tx: &Transaction<'_>, op: &KvBatchOp) -> Result<BatchOpOutcome, KernelError> {
    let (namespace, key, expected_version) = match op {
        KvBatchOp::Put {
            namespace,
            key,
            expected_version,
            ..
        }
        | KvBatchOp::Delete {
            namespace,
            key,
            expected_version,
        } => (namespace.as_str(), key.as_str(), *expected_version),
    };
    let actual_version = query_kv_version(tx, namespace, key)?;
    match expected_version {
        Some(expected) if expected != actual_version => {
            return Ok(BatchOpOutcome::Conflict(KvConflict {
                namespace: namespace.to_owned(),
                key: key.to_owned(),
                expected_version: expected,
                actual_version,
            }));
        }
        _ => {}
    }
    match op {
        KvBatchOp::Put { value, .. } => {
            let text = serde_json::to_string(value).map_err(json_err)?;
            let mut stmt = tx
                .prepare_cached(
                    "INSERT INTO kv (namespace, key, value, version) VALUES (?1, ?2, ?3, 1)
                     ON CONFLICT(namespace, key) DO UPDATE SET value = excluded.value, version = kv.version + 1
                     RETURNING version",
                )
                .map_err(storage_err)?;
            let next: i64 = stmt
                .query_row(params![namespace, key, text], |row| row.get(0))
                .map_err(storage_err)?;
            Ok(BatchOpOutcome::Applied(next as u64))
        }
        KvBatchOp::Delete { .. } => {
            let mut stmt = tx
                .prepare_cached("DELETE FROM kv WHERE namespace = ?1 AND key = ?2")
                .map_err(storage_err)?;
            stmt.execute(params![namespace, key])
                .map_err(storage_err)?;
            Ok(BatchOpOutcome::Applied(0))
        }
    }
}

pub(super) fn execute_kv_batch_tx(
    connection: &mut Connection,
    ops: &[KvBatchOp],
) -> Result<KvBatchRes, KernelError> {
    let tx = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(storage_err)?;
    let mut versions = Vec::with_capacity(ops.len());
    let mut conflicts = Vec::new();
    for op in ops {
        match apply_batch_op_tx(&tx, op)? {
            BatchOpOutcome::Applied(version) => versions.push(version),
            BatchOpOutcome::Conflict(conflict) => conflicts.push(conflict),
        }
    }
    if !conflicts.is_empty() {
        tx.rollback().map_err(storage_err)?;
        return Ok(KvBatchRes {
            applied: false,
            versions: Vec::new(),
            conflicts,
        });
    }
    tx.commit().map_err(storage_err)?;
    Ok(KvBatchRes {
        applied: true,
        versions,
        conflicts: Vec::new(),
    })
}

pub(super) fn apply_batch_to_cache(
    cache: &mut MemoryCache,
    ops: Vec<KvBatchOp>,
    versions: &[u64],
) {
    cache.bump_generation();
    for (op, &version) in ops.into_iter().zip(versions.iter()) {
        match op {
            KvBatchOp::Put {
                namespace,
                key,
                value,
                ..
            } => {
                if let Some(ns) = cache.kv.get_mut(&namespace) {
                    ns.insert(key.clone(), CachedKv { value, version });
                }
                cache.kv_get_bytes.remove(&(namespace.clone(), key));
                cache.invalidate_namespace_lists(&namespace);
            }
            KvBatchOp::Delete { namespace, key, .. } => {
                if let Some(ns) = cache.kv.get_mut(&namespace) {
                    ns.remove(&key);
                }
                cache.kv_get_bytes.remove(&(namespace.clone(), key));
                cache.invalidate_namespace_lists(&namespace);
            }
        }
    }
}
