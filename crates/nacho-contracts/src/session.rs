use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionKind {
    #[default]
    Thread,
    Fork,
    Subagent,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionMeta {
    pub id: String,
    pub title: String,
    pub parent_session_id: Option<String>,
    pub forked_from_seq: Option<u64>,
    #[serde(default)]
    pub kind: SessionKind,
}

impl SessionMeta {
    pub fn is_subagent(&self) -> bool {
        self.kind == SessionKind::Subagent
            || (self.parent_session_id.is_some()
                && self.forked_from_seq.is_none()
                && self.kind == SessionKind::Thread)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionEvent {
    pub seq: u64,
    pub session_id: String,
    pub kind: String,
    pub payload: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateSessionReq {
    pub id: String,
    #[serde(default)]
    pub title: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateChildSessionReq {
    pub id: String,
    #[serde(default)]
    pub title: String,
    pub parent_session_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeleteSessionReq {
    pub id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GetSessionReq {
    pub id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppendEventReq {
    pub session_id: String,
    pub kind: String,
    pub payload: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GetEventsReq {
    pub session_id: String,
    #[serde(default)]
    pub after_seq: u64,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GetEventsRes {
    pub events: Vec<SessionEvent>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForkSessionReq {
    pub source_session_id: String,
    pub new_session_id: String,
    #[serde(default)]
    pub title: String,
    pub up_to_seq: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListSessionsRes {
    pub sessions: Vec<SessionMeta>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckpointGetReq {
    pub session_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckpointGetRes {
    pub checkpoint: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckpointSaveReq {
    pub session_id: String,
    pub checkpoint: serde_json::Value,
}
