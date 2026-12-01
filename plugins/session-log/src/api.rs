use nacho_contracts::session::{
    AppendEventReq, CheckpointGetReq, CheckpointGetRes, CheckpointSaveReq, CreateChildSessionReq,
    CreateSessionReq, DeleteSessionReq, ForkSessionReq, GetEventsReq, GetEventsRes, GetSessionReq,
    ListSessionsRes, SessionEvent, SessionKind, SessionMeta,
};
use nacho_contracts::topics;
use nacho_contracts::storage::LogEntry;
use serde_json::Value;

use crate::codec::{self, CHECKPOINTS, SESSIONS};
use crate::fault::Fault;
use crate::store::Store;

pub async fn handle<S: Store + Sync>(
    store: &S,
    method: &str,
    body: &[u8],
) -> Result<Value, Fault> {
    match method {
        "create_session" => create_session(store, codec::decode(body)?).await,
        "create_child_session" => create_child_session(store, codec::decode(body)?).await,
        "get_session" => get_session(store, codec::decode(body)?).await,
        "delete_session" => delete_session(store, codec::decode(body)?).await,
        "append_event" => append_event(store, codec::decode(body)?).await,
        "get_events" => get_events(store, codec::decode(body)?).await,
        "fork_session" => fork_session(store, codec::decode(body)?).await,
        "list_sessions" => list_sessions(store).await,
        "get_checkpoint" => get_checkpoint(store, codec::decode(body)?).await,
        "save_checkpoint" => save_checkpoint(store, codec::decode(body)?).await,
        other => Err(Fault::new(
            "unknown_method",
            format!("unsupported method session.{other}"),
        )),
    }
}

async fn create_session<S: Store + Sync>(
    store: &S,
    request: CreateSessionReq,
) -> Result<Value, Fault> {
    let meta = SessionMeta {
        id: request.id,
        title: request.title,
        parent_session_id: None,
        forked_from_seq: None,
        kind: SessionKind::Thread,
    };
    save_meta(store, &meta).await?;
    codec::encode(&meta)
}

async fn create_child_session<S: Store + Sync>(
    store: &S,
    request: CreateChildSessionReq,
) -> Result<Value, Fault> {
    let meta = SessionMeta {
        id: request.id,
        title: request.title,
        parent_session_id: Some(request.parent_session_id),
        forked_from_seq: None,
        kind: SessionKind::Subagent,
    };
    save_meta(store, &meta).await?;
    codec::encode(&meta)
}

async fn get_session<S: Store + Sync>(
    store: &S,
    request: GetSessionReq,
) -> Result<Value, Fault> {
    let value = store.kv_get(SESSIONS, &request.id).await?.ok_or_else(|| {
        Fault::new("not_found", format!("session '{}' not found", request.id))
    })?;
    let meta: SessionMeta = serde_json::from_value(value)?;
    codec::encode(&meta)
}

async fn delete_session<S: Store + Sync>(
    store: &S,
    request: DeleteSessionReq,
) -> Result<Value, Fault> {
    store.kv_delete(SESSIONS, &request.id).await?;
    store.kv_delete(CHECKPOINTS, &request.id).await?;
    Ok(Value::Null)
}

async fn append_event<S: Store + Sync>(
    store: &S,
    request: AppendEventReq,
) -> Result<Value, Fault> {
    let event = push_event(store, &request).await?;
    store.emit(topics::SESSION_EVENT, codec::encode(&event)?).await?;
    codec::encode(&event)
}

async fn get_events<S: Store + Sync>(
    store: &S,
    request: GetEventsReq,
) -> Result<Value, Fault> {
    let entries = store
        .log_read(&codec::stream(&request.session_id), request.after_seq, request.limit)
        .await?;
    let events = entries
        .iter()
        .map(|entry| codec::event_from_record(entry.seq, &request.session_id, &entry.data))
        .collect();
    codec::encode(&GetEventsRes { events })
}

async fn fork_session<S: Store + Sync>(
    store: &S,
    request: ForkSessionReq,
) -> Result<Value, Fault> {
    let entries = read_up_to(store, &request.source_session_id, request.up_to_seq).await?;
    let meta = SessionMeta {
        id: request.new_session_id.clone(),
        title: request.title,
        parent_session_id: Some(request.source_session_id),
        forked_from_seq: entries.iter().map(|entry| entry.seq).max(),
        kind: SessionKind::Fork,
    };
    save_meta(store, &meta).await?;
    copy_events(store, &request.new_session_id, entries).await?;
    codec::encode(&meta)
}

async fn list_sessions<S: Store + Sync>(store: &S) -> Result<Value, Fault> {
    let entries = store.kv_list(SESSIONS, "").await?;
    let sessions = entries
        .into_iter()
        .map(|entry| serde_json::from_value::<SessionMeta>(entry.value))
        .collect::<Result<Vec<_>, _>>()?;
    codec::encode(&ListSessionsRes {
        sessions: codec::sorted(sessions),
    })
}

async fn get_checkpoint<S: Store + Sync>(
    store: &S,
    request: CheckpointGetReq,
) -> Result<Value, Fault> {
    let checkpoint = store.kv_get(CHECKPOINTS, &request.session_id).await?;
    codec::encode(&CheckpointGetRes { checkpoint })
}

async fn save_checkpoint<S: Store + Sync>(
    store: &S,
    request: CheckpointSaveReq,
) -> Result<Value, Fault> {
    store
        .kv_put(CHECKPOINTS, &request.session_id, request.checkpoint)
        .await?;
    Ok(Value::Null)
}

async fn save_meta<S: Store + Sync>(store: &S, meta: &SessionMeta) -> Result<(), Fault> {
    store.kv_put(SESSIONS, &meta.id, codec::encode(meta)?).await
}

async fn push_event<S: Store + Sync>(store: &S, request: &AppendEventReq) -> Result<SessionEvent, Fault> {
    let record = codec::event_record(&request.kind, &request.payload);
    let seq = store
        .log_append(&codec::stream(&request.session_id), record)
        .await?;
    Ok(SessionEvent {
        seq,
        session_id: request.session_id.clone(),
        kind: request.kind.clone(),
        payload: request.payload.clone(),
    })
}

async fn read_up_to<S: Store + Sync>(
    store: &S,
    session_id: &str,
    up_to_seq: Option<u64>,
) -> Result<Vec<LogEntry>, Fault> {
    let entries = store.log_read(&codec::stream(session_id), 0, None).await?;
    Ok(entries
        .into_iter()
        .filter(|entry| up_to_seq.is_none_or(|limit| entry.seq <= limit))
        .collect())
}

async fn copy_events<S: Store + Sync>(
    store: &S,
    session_id: &str,
    entries: Vec<LogEntry>,
) -> Result<(), Fault> {
    for entry in entries {
        store
            .log_append(&codec::stream(session_id), entry.data)
            .await?;
    }
    Ok(())
}