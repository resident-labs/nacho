use std::collections::HashSet;
use std::convert::Infallible;

use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::{StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::stream;
use nacho_contracts::agent::{ResumeReq, RunTurnReq};
use nacho_contracts::protocol::RpcNotification;
use nacho_contracts::services;
use nacho_contracts::session::{GetEventsReq, ListSessionsRes, SessionMeta};
use nacho_contracts::topics;
use nacho_contracts::workspace::{SnapshotReq, WriteFileReq};
use nacho_kernel::{KernelError, Payload};
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc};

use crate::server::AppState;

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/ui", get(ui_snapshot))
        .route("/ui/action", post(ui_action))
        .route("/sessions/{session_id}/status", get(session_status))
        .route("/sessions/{session_id}/turn", post(run_turn))
        .route("/sessions/{session_id}/turn/stream", post(run_turn_stream))
        .route("/sessions/{session_id}/resume", post(resume_turn))
        .route("/sessions/{session_id}/events", get(get_events))
        .route(
            "/sessions/{session_id}/workspace",
            get(get_workspace).post(sync_workspace),
        )
        .route(
            "/sessions/{session_id}/service/{service}/{method}",
            post(call_service),
        )
        .merge(crate::files::routes())
}

async fn session_status(State(state): State<AppState>) -> Response {
    Json(state.kernel.status()).into_response()
}

async fn ui_snapshot(State(state): State<AppState>) -> Response {
    let req = Payload::json(&json!({ "include_surfaces": false }))
        .unwrap_or_else(|_| Payload::empty());
    let result = state
        .kernel
        .call_service(services::UI, "get_snapshot", req)
        .await;
    payload_or_error(result)
}

async fn ui_action(State(state): State<AppState>, body: Bytes) -> Response {
    let payload = match body_payload(&body) {
        Ok(payload) => payload,
        Err((status, msg)) => return (status, Json(json!({ "error": msg }))).into_response(),
    };
    let result = state
        .kernel
        .call_service(services::UI, "dispatch_action", payload)
        .await;
    payload_or_error(result)
}

async fn run_turn(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    Json(mut turn): Json<RunTurnReq>,
) -> Response {
    turn.session_id = session_id;
    let input = match Payload::json(&turn) {
        Ok(payload) => payload,
        Err(error) => return kernel_error_response(&error),
    };
    payload_or_error(state.kernel.call_service(services::LOOP, "run_turn", input).await)
}

async fn run_turn_stream(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    Json(mut turn): Json<RunTurnReq>,
) -> Response {
    turn.session_id = session_id.clone();
    let input = match Payload::json(&turn) {
        Ok(payload) => payload,
        Err(error) => return kernel_error_response(&error),
    };
    let notifications = state.rpc.subscribe_notifications();
    let (tx, rx) = mpsc::unbounded_channel::<Result<Bytes, Infallible>>();
    let kernel = state.kernel.clone();
    tokio::spawn(stream_turn_task(kernel, session_id, input, notifications, tx));
    let body_stream = stream::unfold(rx, |mut receiver| async move {
        receiver.recv().await.map(|chunk| (chunk, receiver))
    });
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from_stream(body_stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn stream_turn_task(
    kernel: nacho_kernel::Kernel,
    session_id: String,
    input: Payload,
    mut notifications: broadcast::Receiver<RpcNotification>,
    tx: mpsc::UnboundedSender<Result<Bytes, Infallible>>,
) {
    let mut scope = StreamScope::new(kernel.clone(), &session_id);
    let turn_fut = kernel.call_service(services::LOOP, "run_turn", input);
    tokio::pin!(turn_fut);
    let mut open = true;
    let result = loop {
        tokio::select! {
            res = &mut turn_fut => break res,
            msg = notifications.recv(), if open => match msg {
                Ok(notif) => forward_notification(&notif, &mut scope, &tx).await,
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => open = false,
            }
        }
    };
    while let Ok(notif) = notifications.try_recv() {
        forward_notification(&notif, &mut scope, &tx).await;
    }
    let terminal = match result {
        Ok(out) => match out.parse_json::<Value>() {
            Ok(val) => json!({ "type": "done", "turn": val }),
            Err(err) => json!({ "type": "error", "message": err.to_string() }),
        },
        Err(err) => json!({ "type": "error", "message": err.to_string() }),
    };
    let _ = tx.send(Ok(sse_bytes(&terminal)));
}

struct StreamScope {
    kernel: nacho_kernel::Kernel,
    root: String,
    members: HashSet<String>,
    outsiders: HashSet<String>,
}

impl StreamScope {
    fn new(kernel: nacho_kernel::Kernel, root: &str) -> Self {
        Self {
            kernel,
            root: root.to_owned(),
            members: HashSet::from([root.to_owned()]),
            outsiders: HashSet::new(),
        }
    }

    async fn includes(&mut self, session_id: &str) -> bool {
        if !self.members.contains(session_id) && !self.outsiders.contains(session_id) {
            self.learn(session_id).await;
        }
        self.members.contains(session_id)
    }

    async fn learn(&mut self, session_id: &str) {
        let Ok(sessions) = list_sessions(&self.kernel).await else {
            return;
        };
        self.outsiders.insert(session_id.to_owned());
        for meta in sessions.iter().filter(|meta| meta.id != self.root) {
            if descends_from(&sessions, &meta.id, &self.root) {
                self.outsiders.remove(&meta.id);
                self.members.insert(meta.id.clone());
            } else {
                self.outsiders.insert(meta.id.clone());
            }
        }
    }
}

async fn list_sessions(kernel: &nacho_kernel::Kernel) -> Result<Vec<SessionMeta>, KernelError> {
    let out = kernel
        .call_service(services::SESSION, "list_sessions", Payload::empty())
        .await?;
    Ok(out.parse_json::<ListSessionsRes>()?.sessions)
}

fn descends_from(sessions: &[SessionMeta], session_id: &str, root: &str) -> bool {
    let mut current = session_id;
    for _ in 0..sessions.len() {
        let Some(meta) = sessions.iter().find(|meta| meta.id == current) else {
            return false;
        };
        let parent = meta.parent_session_id.as_deref().filter(|_| meta.is_subagent());
        let Some(parent) = parent else {
            return false;
        };
        if parent == root {
            return true;
        }
        current = parent;
    }
    false
}

async fn forward_notification(
    notification: &RpcNotification,
    scope: &mut StreamScope,
    tx: &mpsc::UnboundedSender<Result<Bytes, Infallible>>,
) {
    let Some(topic) = notification.params.get("topic").and_then(Value::as_str) else {
        return;
    };
    let Some(data) = notification.params.get("data") else {
        return;
    };
    let Some(sid) = data.get("session_id").and_then(Value::as_str) else {
        return;
    };
    if !scope.includes(sid).await {
        return;
    }
    if topic == topics::AGENT_DELTA {
        if let Some(delta) = data.get("delta").and_then(Value::as_str) {
            let frame = json!({ "type": "delta", "session_id": sid, "delta": delta });
            let _ = tx.send(Ok(sse_bytes(&frame)));
        }
    } else if topic == topics::SESSION_EVENT {
        let kind = data.get("kind").and_then(Value::as_str);
        if !(kind == Some("user_message") && sid == scope.root) {
            let frame = json!({ "type": "event", "event": data });
            let _ = tx.send(Ok(sse_bytes(&frame)));
        }
    }
}

async fn resume_turn(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    Json(mut resume): Json<ResumeReq>,
) -> Response {
    resume.session_id = session_id;
    let input = match Payload::json(&resume) {
        Ok(payload) => payload,
        Err(error) => return kernel_error_response(&error),
    };
    payload_or_error(state.kernel.call_service(services::LOOP, "resume", input).await)
}

async fn get_events(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    uri: Uri,
) -> Response {
    let query = uri.query().unwrap_or_default();
    let req = GetEventsReq {
        session_id,
        after_seq: parse_query_u64(query, "after_seq").unwrap_or_default(),
        limit: parse_query_usize(query, "limit"),
    };
    let input = match Payload::json(&req) {
        Ok(payload) => payload,
        Err(error) => return kernel_error_response(&error),
    };
    payload_or_error(
        state
            .kernel
            .call_service(services::SESSION, "get_events", input)
            .await,
    )
}

async fn get_workspace(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
) -> Response {
    let req = SnapshotReq { session_id };
    let input = match Payload::json(&req) {
        Ok(payload) => payload,
        Err(error) => return kernel_error_response(&error),
    };
    payload_or_error(
        state
            .kernel
            .call_service(services::WORKSPACE, "snapshot", input)
            .await,
    )
}

async fn sync_workspace(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let mut count = 0_usize;
    if let Some(files) = body.get("files").and_then(Value::as_object) {
        for (path, content) in files {
            let Some(text) = content.as_str() else {
                continue;
            };
            let req = WriteFileReq {
                session_id: session_id.clone(),
                path: path.clone(),
                content: text.to_owned(),
            };
            let input = match Payload::json(&req) {
                Ok(payload) => payload,
                Err(error) => return kernel_error_response(&error),
            };
            if let Err(error) = state
                .kernel
                .call_service(services::WORKSPACE, "write_file", input)
                .await
            {
                return kernel_error_response(&error);
            }
            count += 1;
        }
    }
    Json(json!({ "synced": count })).into_response()
}

async fn call_service(
    State(state): State<AppState>,
    Path((_session_id, service, method)): Path<(String, String, String)>,
    body: Bytes,
) -> Response {
    let payload = match body_payload(&body) {
        Ok(payload) => payload,
        Err((status, msg)) => return (status, Json(json!({ "error": msg }))).into_response(),
    };
    payload_or_error(state.kernel.call_service(&service, &method, payload).await)
}

fn body_payload(bytes: &Bytes) -> Result<Payload, (StatusCode, String)> {
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Payload::json(&Value::Null)
            .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()));
    }
    let value: Value = serde_json::from_slice(bytes)
        .map_err(|error| (StatusCode::BAD_REQUEST, error.to_string()))?;
    Payload::json(&value).map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))
}

fn payload_or_error(result: Result<Payload, KernelError>) -> Response {
    match result {
        Ok(payload) => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, payload.content_type)
            .body(Body::from(payload.body))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
        Err(error) => kernel_error_response(&error),
    }
}

fn kernel_error_response(error: &KernelError) -> Response {
    let status = match error {
        KernelError::ServiceNotFound(_) | KernelError::PluginNotFound(_) => StatusCode::NOT_FOUND,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (status, Json(json!({ "error": error.to_string() }))).into_response()
}

fn sse_bytes(value: &Value) -> Bytes {
    Bytes::from(format!("data: {value}\n\n"))
}

fn parse_query_u64(query: &str, key: &str) -> Option<u64> {
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(name, _)| *name == key)
        .and_then(|(_, val)| val.parse().ok())
}

fn parse_query_usize(query: &str, key: &str) -> Option<usize> {
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(name, _)| *name == key)
        .and_then(|(_, val)| val.parse().ok())
}

#[cfg(test)]
mod tests {
    use nacho_contracts::session::{SessionKind, SessionMeta};

    use super::descends_from;

    fn meta(id: &str, parent: Option<&str>, kind: SessionKind, forked: Option<u64>) -> SessionMeta {
        SessionMeta {
            id: id.to_owned(),
            title: String::new(),
            parent_session_id: parent.map(str::to_owned),
            forked_from_seq: forked,
            kind,
        }
    }

    #[test]
    fn a_stream_takes_its_subagents_and_no_other_thread() {
        let sessions = vec![
            meta("root", None, SessionKind::Thread, None),
            meta("child", Some("root"), SessionKind::Subagent, None),
            meta("grandchild", Some("child"), SessionKind::Subagent, None),
            meta("legacy-child", Some("root"), SessionKind::Thread, None),
            meta("fork", Some("root"), SessionKind::Fork, Some(3)),
            meta("other", None, SessionKind::Thread, None),
            meta("other-child", Some("other"), SessionKind::Subagent, None),
        ];
        assert!(descends_from(&sessions, "child", "root"));
        assert!(descends_from(&sessions, "grandchild", "root"));
        assert!(descends_from(&sessions, "legacy-child", "root"));
        assert!(!descends_from(&sessions, "fork", "root"));
        assert!(!descends_from(&sessions, "other", "root"));
        assert!(!descends_from(&sessions, "other-child", "root"));
        assert!(!descends_from(&sessions, "unknown", "root"));
    }

    #[test]
    fn a_parent_loop_ends() {
        let sessions = vec![
            meta("a", Some("b"), SessionKind::Subagent, None),
            meta("b", Some("a"), SessionKind::Subagent, None),
        ];
        assert!(!descends_from(&sessions, "a", "root"));
    }
}
