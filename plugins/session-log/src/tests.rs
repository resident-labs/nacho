use std::collections::BTreeMap;
use std::sync::Mutex;

use nacho_contracts::session::{GetEventsRes, ListSessionsRes, SessionKind, SessionMeta};
use nacho_contracts::storage::{KvEntry, LogEntry};
use serde_json::{Value, json};

use crate::api;
use crate::fault::Fault;
use crate::rt::block_on;
use crate::store::Store;

#[derive(Default)]
struct Fake {
    entries: BTreeMap<(String, String), Value>,
    logs: BTreeMap<String, Vec<Value>>,
    emitted: Vec<(String, Value)>,
}

#[derive(Default)]
struct FakeStore {
    state: Mutex<Fake>,
}

impl FakeStore {
    fn with<R>(&self, action: impl FnOnce(&mut Fake) -> R) -> R {
        action(
            &mut self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        )
    }
}

impl Store for FakeStore {
    async fn kv_get(&self, namespace: &str, key: &str) -> Result<Option<Value>, Fault> {
        let lookup = (namespace.to_owned(), key.to_owned());
        Ok(self.with(|state| state.entries.get(&lookup).cloned()))
    }

    async fn kv_put(&self, namespace: &str, key: &str, value: Value) -> Result<(), Fault> {
        let lookup = (namespace.to_owned(), key.to_owned());
        self.with(|state| state.entries.insert(lookup, value));
        Ok(())
    }

    async fn kv_delete(&self, namespace: &str, key: &str) -> Result<(), Fault> {
        let lookup = (namespace.to_owned(), key.to_owned());
        self.with(|state| state.entries.remove(&lookup));
        Ok(())
    }

    async fn kv_list(&self, namespace: &str, prefix: &str) -> Result<Vec<KvEntry>, Fault> {
        let entries = self.with(|state| {
            state
                .entries
                .iter()
                .filter(|((space, key), _)| space == namespace && key.starts_with(prefix))
                .map(|((_, key), value)| KvEntry {
                    key: key.clone(),
                    value: value.clone(),
                })
                .collect()
        });
        Ok(entries)
    }

    async fn log_append(&self, stream: &str, data: Value) -> Result<u64, Fault> {
        Ok(self.with(|state| {
            let log = state.logs.entry(stream.to_owned()).or_default();
            log.push(data);
            log.len() as u64
        }))
    }

    async fn log_read(
        &self,
        stream: &str,
        after_seq: u64,
        limit: Option<usize>,
    ) -> Result<Vec<LogEntry>, Fault> {
        let entries = self.with(|state| state.logs.get(stream).cloned().unwrap_or_default());
        Ok(entries
            .into_iter()
            .enumerate()
            .map(|(index, data)| LogEntry {
                seq: index as u64 + 1,
                data,
            })
            .filter(|entry| entry.seq > after_seq)
            .take(limit.unwrap_or(usize::MAX))
            .collect())
    }

    async fn emit(&self, topic: &str, data: Value) -> Result<(), Fault> {
        self.with(|state| state.emitted.push((topic.to_owned(), data)));
        Ok(())
    }
}

fn call(store: &FakeStore, method: &str, body: &Value) -> Value {
    let bytes = serde_json::to_vec(body).expect("encode request");
    block_on(api::handle(store, method, &bytes)).expect("dispatch succeeds")
}

fn session(id: &str, title: &str) -> Value {
    json!({ "id": id, "title": title })
}

#[test]
fn declares_session_capability() {
    let manifest = crate::manifest();
    assert_eq!(manifest.id, "nacho.session-log");
    assert_eq!(manifest.version, "0.1.0");
    assert!(manifest.provides.iter().any(|key| key == "service.session"));
    assert!(manifest.requires.iter().any(|key| key == "service.storage"));
}

#[test]
fn creates_and_lists_sessions_sorted_by_id() {
    let store = FakeStore::default();
    call(&store, "create_session", &session("beta", "Beta"));
    call(&store, "create_session", &session("alpha", "Alpha"));
    let listed: ListSessionsRes =
        serde_json::from_value(call(&store, "list_sessions", &Value::Null)).expect("list");
    let ids: Vec<&str> = listed.sessions.iter().map(|meta| meta.id.as_str()).collect();
    assert_eq!(ids, vec!["alpha", "beta"]);
}

#[test]
fn appends_emits_and_reads_events() {
    let store = FakeStore::default();
    call(&store, "create_session", &session("s1", "Session"));
    call(
        &store,
        "append_event",
        &json!({ "session_id": "s1", "kind": "user", "payload": { "text": "hi" } }),
    );
    let event = call(
        &store,
        "append_event",
        &json!({ "session_id": "s1", "kind": "assistant", "payload": { "text": "hello" } }),
    );
    assert_eq!(event["seq"], json!(2));
    let response: GetEventsRes = serde_json::from_value(call(
        &store,
        "get_events",
        &json!({ "session_id": "s1", "after_seq": 1 }),
    ))
    .expect("events");
    assert_eq!(response.events.len(), 1);
    assert_eq!(response.events[0].kind, "assistant");
    assert_eq!(store.with(|state| state.emitted.len()), 2);
}

#[test]
fn forks_source_events_up_to_sequence() {
    let store = FakeStore::default();
    call(&store, "create_session", &session("source", "Source"));
    for kind in ["a", "b", "c"] {
        call(
            &store,
            "append_event",
            &json!({ "session_id": "source", "kind": kind, "payload": {} }),
        );
    }
    let meta: SessionMeta = serde_json::from_value(call(
        &store,
        "fork_session",
        &json!({
            "source_session_id": "source",
            "new_session_id": "fork",
            "title": "Fork",
            "up_to_seq": 2
        }),
    ))
    .expect("fork");
    assert_eq!(meta.parent_session_id.as_deref(), Some("source"));
    assert_eq!(meta.forked_from_seq, Some(2));
    let response: GetEventsRes = serde_json::from_value(call(
        &store,
        "get_events",
        &json!({ "session_id": "fork" }),
    ))
    .expect("events");
    assert_eq!(response.events.len(), 2);
    assert_eq!(response.events[1].seq, 2);
    assert_eq!(response.events[1].kind, "b");
}

#[test]
fn saves_and_loads_checkpoints() {
    let store = FakeStore::default();
    call(
        &store,
        "save_checkpoint",
        &json!({ "session_id": "s1", "checkpoint": { "step": 3 } }),
    );
    let saved = call(&store, "get_checkpoint", &json!({ "session_id": "s1" }));
    assert_eq!(saved["checkpoint"]["step"], json!(3));
    let missing = call(&store, "get_checkpoint", &json!({ "session_id": "absent" }));
    assert!(missing["checkpoint"].is_null());
}

#[test]
fn deletes_session_and_checkpoint() {
    let store = FakeStore::default();
    call(&store, "create_session", &session("s1", "First"));
    call(&store, "create_session", &session("s2", "Second"));
    call(
        &store,
        "save_checkpoint",
        &json!({ "session_id": "s1", "checkpoint": { "step": 2 } }),
    );
    call(&store, "delete_session", &json!({ "id": "s1" }));
    let listed: ListSessionsRes =
        serde_json::from_value(call(&store, "list_sessions", &Value::Null)).expect("list");
    assert_eq!(listed.sessions.len(), 1);
    assert_eq!(listed.sessions[0].id, "s2");
    let cp = call(&store, "get_checkpoint", &json!({ "session_id": "s1" }));
    assert!(cp["checkpoint"].is_null());
}

#[test]
fn gets_session_meta_and_rejects_missing() {
    let store = FakeStore::default();
    call(&store, "create_session", &session("root", "Root"));
    call(
        &store,
        "create_child_session",
        &json!({ "id": "child", "title": "Child", "parent_session_id": "root" }),
    );
    let root: SessionMeta =
        serde_json::from_value(call(&store, "get_session", &json!({ "id": "root" })))
            .expect("root meta");
    assert_eq!(root.id, "root");
    assert_eq!(root.title, "Root");
    assert_eq!(root.kind, SessionKind::Thread);
    assert_eq!(root.parent_session_id, None);
    let child: SessionMeta =
        serde_json::from_value(call(&store, "get_session", &json!({ "id": "child" })))
            .expect("child meta");
    assert_eq!(child.id, "child");
    assert_eq!(child.title, "Child");
    assert_eq!(child.kind, SessionKind::Subagent);
    assert_eq!(child.parent_session_id.as_deref(), Some("root"));
    let bytes = serde_json::to_vec(&json!({ "id": "missing" })).expect("encode");
    let error = block_on(api::handle(&store, "get_session", &bytes)).expect_err("must fail");
    assert_eq!(error.code, "not_found");
}

#[test]
fn rejects_unknown_methods() {
    let store = FakeStore::default();
    let bytes = serde_json::to_vec(&Value::Null).expect("encode");
    let error = block_on(api::handle(&store, "nope", &bytes)).expect_err("must fail");
    assert_eq!(error.code, "unknown_method");
}