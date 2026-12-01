use std::hash::{DefaultHasher, Hash, Hasher};

use nacho_contracts::llm::CompleteReq;

pub(crate) const HEADER: &str = "x-opencode-session";

pub(crate) fn id(request: &CompleteReq) -> String {
    if let Some(session) = request
        .stream_session_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return session.to_owned();
    }
    let mut hasher = DefaultHasher::new();
    request.config.api_key.hash(&mut hasher);
    let digest = hasher.finish();
    format!("nacho-{digest:016x}")
}
