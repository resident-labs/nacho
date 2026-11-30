use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use nacho_contracts::storage::LogEntry;
use serde_json::Value;

#[derive(Clone)]
pub(super) struct CachedKv {
    pub(super) value: Value,
    pub(super) version: u64,
}

#[derive(Default)]
pub(super) struct MemoryCache {
    pub(super) generation: u64,
    pub(super) kv: HashMap<String, BTreeMap<String, CachedKv>>,
    pub(super) kv_get_bytes: HashMap<(String, String), Arc<[u8]>>,
    pub(super) kv_list_bytes: HashMap<(String, String), Arc<[u8]>>,
    pub(super) logs: HashMap<String, Vec<LogEntry>>,
    pub(super) log_full_bytes: HashMap<String, Arc<[u8]>>,
}

impl MemoryCache {
    pub(super) fn bump_generation(&mut self) {
        self.generation = self.generation.wrapping_add(1);
    }

    pub(super) fn invalidate_namespace_lists(&mut self, namespace: &str) {
        self.kv_list_bytes.retain(|(ns, _), _| ns != namespace);
    }

    pub(super) fn cache_kv_get_bytes(
        &mut self,
        key: (String, String),
        observed_gen: u64,
        bytes: &[u8],
    ) {
        if self.generation == observed_gen {
            self.kv_get_bytes.insert(key, Arc::from(bytes));
        }
    }

    pub(super) fn cache_kv_list_bytes(
        &mut self,
        key: (String, String),
        observed_gen: u64,
        bytes: &[u8],
    ) {
        if self.generation == observed_gen {
            self.kv_list_bytes.insert(key, Arc::from(bytes));
        }
    }

    pub(super) fn cache_log_full_bytes(&mut self, stream: String, observed_gen: u64, bytes: &[u8]) {
        if self.generation == observed_gen {
            self.log_full_bytes.insert(stream, Arc::from(bytes));
        }
    }
}
