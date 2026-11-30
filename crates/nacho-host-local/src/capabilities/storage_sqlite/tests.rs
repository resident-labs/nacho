use std::sync::Arc;

use super::*;
use serde_json::json;

fn put(plugin: &SqliteStoragePlugin, namespace: &str, key: &str, value: serde_json::Value) {
    let req = KvPutReq {
        namespace: namespace.to_owned(),
        key: key.to_owned(),
        value,
    };
    plugin.kv_put(Payload::json(&req).unwrap()).unwrap();
}

fn get(plugin: &SqliteStoragePlugin, namespace: &str, key: &str) -> Option<serde_json::Value> {
    let req = KvGetReq {
        namespace: namespace.to_owned(),
        key: key.to_owned(),
    };
    plugin
        .kv_get(Payload::json(&req).unwrap())
        .unwrap()
        .parse_json::<KvGetRes>()
        .unwrap()
        .value
}

fn list_keys(plugin: &SqliteStoragePlugin, namespace: &str, prefix: &str) -> Vec<KvEntry> {
    let req = KvListReq {
        namespace: namespace.to_owned(),
        prefix: prefix.to_owned(),
    };
    plugin
        .kv_list(Payload::json(&req).unwrap())
        .unwrap()
        .parse_json::<KvListRes>()
        .unwrap()
        .entries
}

fn delete(plugin: &SqliteStoragePlugin, namespace: &str, key: &str) {
    let req = KvDeleteReq {
        namespace: namespace.to_owned(),
        key: key.to_owned(),
    };
    plugin.kv_delete(Payload::json(&req).unwrap()).unwrap();
}

fn append_log(plugin: &SqliteStoragePlugin, stream: &str, data: serde_json::Value) -> u64 {
    let req = LogAppendReq {
        stream: stream.to_owned(),
        data,
    };
    plugin
        .log_append(Payload::json(&req).unwrap())
        .unwrap()
        .parse_json::<LogAppendRes>()
        .unwrap()
        .seq
}

fn read_log(
    plugin: &SqliteStoragePlugin,
    stream: &str,
    after_seq: u64,
    limit: Option<usize>,
) -> Vec<LogEntry> {
    let req = LogReadReq {
        stream: stream.to_owned(),
        after_seq,
        limit,
    };
    plugin
        .log_read(Payload::json(&req).unwrap())
        .unwrap()
        .parse_json::<LogReadRes>()
        .unwrap()
        .entries
}

fn log_pairs(entries: &[LogEntry]) -> Vec<(u64, serde_json::Value)> {
    entries.iter().map(|e| (e.seq, e.data.clone())).collect()
}

fn read_log_from_sqlite(
    plugin: &SqliteStoragePlugin,
    stream: &str,
) -> Vec<(u64, serde_json::Value)> {
    let conn = plugin.connection().unwrap();
    let mut stmt = conn
        .prepare("SELECT seq, data FROM logs WHERE stream = ?1 ORDER BY seq")
        .unwrap();
    let mut out = Vec::new();
    for row in stmt
        .query_map(params![stream], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })
        .unwrap()
    {
        let (seq, data) = row.unwrap();
        out.push((seq as u64, serde_json::from_str(&data).unwrap()));
    }
    out
}

#[test]
fn kv_survives_put_get_delete_and_prefix_listing() {
    let plugin = SqliteStoragePlugin::in_memory().unwrap();
    put(&plugin, "sessions", "a", json!({"n": 1}));
    put(&plugin, "sessions", "ab", json!("two"));
    put(&plugin, "sessions", "b", json!(3));
    assert_eq!(get(&plugin, "sessions", "a"), Some(json!({"n": 1})));
    put(&plugin, "sessions", "a", json!({"n": 2}));
    assert_eq!(get(&plugin, "sessions", "a"), Some(json!({"n": 2})));

    let listed = list_keys(&plugin, "sessions", "a");
    let keys: Vec<&str> = listed.iter().map(|e| e.key.as_str()).collect();
    assert_eq!(keys, vec!["a", "ab"]);

    delete(&plugin, "sessions", "a");
    assert_eq!(get(&plugin, "sessions", "a"), None);
}

#[test]
fn logs_append_and_read_after_sequence() {
    let plugin = SqliteStoragePlugin::in_memory().unwrap();
    for (index, value) in [10, 20, 30].into_iter().enumerate() {
        let seq = append_log(&plugin, "main", json!({ "index": index, "value": value }));
        assert_eq!(seq, index as u64 + 1);
    }

    let entries = read_log(&plugin, "main", 1, Some(10));
    let seqs: Vec<u64> = entries.iter().map(|e| e.seq).collect();
    assert_eq!(seqs, vec![2, 3]);
    assert_eq!(entries[1].data, json!({ "index": 2, "value": 30 }));
}

#[test]
fn files_are_persisted_across_reopen() {
    let dir = std::env::temp_dir().join(format!("nacho-storage-{}", std::process::id()));
    let path = dir.join("store.sqlite");
    std::fs::create_dir_all(&dir).unwrap();
    let _ = std::fs::remove_file(&path);
    {
        let plugin = SqliteStoragePlugin::open(&path).unwrap();
        put(&plugin, "ns", "persisted", json!("yes"));
    }
    {
        let plugin = SqliteStoragePlugin::open(&path).unwrap();
        assert_eq!(get(&plugin, "ns", "persisted"), Some(json!("yes")));
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn log_append_concurrent_threads_produce_contiguous_seqs() {
    let plugin = Arc::new(SqliteStoragePlugin::in_memory().unwrap());
    let threads = 8;
    let per_thread = 20;
    let mut handles = Vec::with_capacity(threads);
    for tid in 0..threads {
        let store = Arc::clone(&plugin);
        handles.push(std::thread::spawn(move || {
            let mut seqs = Vec::with_capacity(per_thread);
            for i in 0..per_thread {
                seqs.push(append_log(
                    &store,
                    "concurrent",
                    json!({ "tid": tid, "i": i }),
                ));
            }
            seqs
        }));
    }
    let mut all_seqs = Vec::with_capacity(threads * per_thread);
    for handle in handles {
        all_seqs.extend(handle.join().unwrap());
    }
    all_seqs.sort_unstable();
    let expected: Vec<u64> = (1..=(threads * per_thread) as u64).collect();
    assert_eq!(all_seqs, expected);
}

#[test]
fn stale_kv_cache_insert_rejected_after_aba_mutation() {
    let plugin = SqliteStoragePlugin::in_memory().unwrap();
    put(&plugin, "ns", "k", json!("v1"));
    let stale_get = Payload::json(&KvGetRes {
        value: get(&plugin, "ns", "k"),
    })
    .unwrap();
    let stale_list = Payload::json(&KvListRes {
        entries: list_keys(&plugin, "ns", ""),
    })
    .unwrap();
    let observed_gen = plugin.cache.read().unwrap().generation;

    delete(&plugin, "ns", "k");
    put(&plugin, "ns", "k", json!("v2"));

    {
        let mut guard = plugin.cache.write().unwrap();
        guard.cache_kv_get_bytes(
            ("ns".to_owned(), "k".to_owned()),
            observed_gen,
            stale_get.body.as_slice(),
        );
        guard.cache_kv_list_bytes(
            ("ns".to_owned(), String::new()),
            observed_gen,
            stale_list.body.as_slice(),
        );
        assert!(
            !guard
                .kv_get_bytes
                .contains_key(&("ns".to_owned(), "k".to_owned()))
        );
        assert!(
            !guard
                .kv_list_bytes
                .contains_key(&("ns".to_owned(), String::new()))
        );
    }

    assert_eq!(get(&plugin, "ns", "k"), Some(json!("v2")));
    let listed = list_keys(&plugin, "ns", "");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].value, json!("v2"));
}

#[test]
fn concurrent_kv_readers_and_aba_writers_never_poison_cache() {
    let plugin = Arc::new(SqliteStoragePlugin::in_memory().unwrap());
    put(&plugin, "ns", "k", json!(0));
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut readers = Vec::new();
    for _ in 0..4 {
        let store = Arc::clone(&plugin);
        let flag = Arc::clone(&done);
        readers.push(std::thread::spawn(move || {
            while !flag.load(std::sync::atomic::Ordering::Relaxed) {
                get(&store, "ns", "k");
                list_keys(&store, "ns", "");
            }
        }));
    }
    for step in 1..=50_u64 {
        if step % 3 == 0 {
            delete(&plugin, "ns", "k");
        }
        put(&plugin, "ns", "k", json!(step));
    }
    done.store(true, std::sync::atomic::Ordering::Relaxed);
    for reader in readers {
        reader.join().unwrap();
    }
    assert_eq!(get(&plugin, "ns", "k"), Some(json!(50)));
    let listed = list_keys(&plugin, "ns", "");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].value, json!(50));
}

#[test]
fn stale_log_cache_insert_rejected_after_append() {
    let plugin = SqliteStoragePlugin::in_memory().unwrap();
    append_log(&plugin, "s", json!(1));
    let stale_bytes = Payload::json(&LogReadRes {
        entries: read_log(&plugin, "s", 0, None),
    })
    .unwrap();
    let observed_gen = plugin.cache.read().unwrap().generation;

    append_log(&plugin, "s", json!(2));

    {
        let mut guard = plugin.cache.write().unwrap();
        guard.cache_log_full_bytes("s".to_owned(), observed_gen, stale_bytes.body.as_slice());
        assert!(!guard.log_full_bytes.contains_key("s"));
    }

    let current = read_log(&plugin, "s", 0, None);
    let seqs: Vec<u64> = current.iter().map(|e| e.seq).collect();
    assert_eq!(seqs, vec![1, 2]);
}

#[test]
fn concurrent_log_append_cached_read_matches_sqlite_seq_order() {
    let plugin = Arc::new(SqliteStoragePlugin::in_memory().unwrap());
    assert!(read_log(&plugin, "ordered", 0, None).is_empty());

    let threads = 8;
    let per_thread = 25;
    let mut handles = Vec::with_capacity(threads);
    for tid in 0..threads {
        let store = Arc::clone(&plugin);
        handles.push(std::thread::spawn(move || {
            for i in 0..per_thread {
                append_log(&store, "ordered", json!({ "tid": tid, "i": i }));
                if i % 5 == 0 {
                    read_log(&store, "ordered", 0, None);
                }
            }
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }

    let first_read = read_log(&plugin, "ordered", 0, None);
    assert!(
        plugin
            .cache
            .read()
            .unwrap()
            .log_full_bytes
            .contains_key("ordered")
    );
    let cached_read = read_log(&plugin, "ordered", 0, None);
    let sqlite_rows = read_log_from_sqlite(&plugin, "ordered");
    assert_eq!(log_pairs(&first_read), sqlite_rows);
    assert_eq!(log_pairs(&cached_read), sqlite_rows);
    let total = (threads * per_thread) as u64;
    let seqs: Vec<u64> = cached_read.iter().map(|e| e.seq).collect();
    assert_eq!(seqs, (1..=total).collect::<Vec<u64>>());
    let tail = read_log(&plugin, "ordered", total / 2, None);
    let tail_seqs: Vec<u64> = tail.iter().map(|e| e.seq).collect();
    assert_eq!(tail_seqs, ((total / 2 + 1)..=total).collect::<Vec<u64>>());
}
