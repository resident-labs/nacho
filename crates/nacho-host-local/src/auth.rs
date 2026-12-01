use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use nacho_kernel::BoxFuture;
use serde_json::{Value, json};

use crate::server::AppState;

const WS_TICKET_TTL: Duration = Duration::from_secs(30);
const WS_TICKET_MAX_ENTRIES: usize = 256;
const WS_TICKET_BYTES: usize = 32;

pub enum AuthDecision {
    Allow,
    Deny { status: StatusCode, body: Value },
}

pub trait RequestAuthorizer: Send + Sync + 'static {
    fn authorize<'a>(
        &'a self,
        method: &'a Method,
        headers: &'a HeaderMap,
        uri: &'a Uri,
    ) -> BoxFuture<'a, AuthDecision>;
}

pub struct StaticTokenAuthorizer {
    token: Option<Arc<String>>,
}

impl StaticTokenAuthorizer {
    pub fn new(token: Option<String>) -> Self {
        let token = token
            .filter(|value| !value.trim().is_empty())
            .map(Arc::new);
        Self { token }
    }
}

impl RequestAuthorizer for StaticTokenAuthorizer {
    fn authorize<'a>(
        &'a self,
        _method: &'a Method,
        headers: &'a HeaderMap,
        _uri: &'a Uri,
    ) -> BoxFuture<'a, AuthDecision> {
        let decision = match self.token.as_deref() {
            None => AuthDecision::Allow,
            Some(expected) if is_bearer_authorized(headers, expected) => AuthDecision::Allow,
            Some(_) => AuthDecision::Deny {
                status: StatusCode::UNAUTHORIZED,
                body: json!({ "error": "unauthorized" }),
            },
        };
        Box::pin(async move { decision })
    }
}

pub(crate) struct WsTicketStore {
    ttl: Duration,
    max_entries: usize,
    entries: Mutex<HashMap<String, Instant>>,
}

impl WsTicketStore {
    pub(crate) fn new() -> Self {
        Self::with_limits(WS_TICKET_TTL, WS_TICKET_MAX_ENTRIES)
    }

    fn with_limits(ttl: Duration, max_entries: usize) -> Self {
        Self {
            ttl,
            max_entries,
            entries: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn issue(&self) -> Result<String, StatusCode> {
        let now = Instant::now();
        let mut entries = self.entries.lock().unwrap_or_else(|err| err.into_inner());
        entries.retain(|_, expires| *expires > now);
        if entries.len() >= self.max_entries {
            return Err(StatusCode::TOO_MANY_REQUESTS);
        }
        let ticket = generate_ticket()?;
        entries.insert(ticket.clone(), now + self.ttl);
        Ok(ticket)
    }

    pub(crate) fn consume(&self, ticket: &str) -> bool {
        let now = Instant::now();
        let mut entries = self.entries.lock().unwrap_or_else(|err| err.into_inner());
        entries
            .remove(ticket)
            .is_some_and(|expires| expires > now)
    }

    pub(crate) fn ttl_secs(&self) -> u64 {
        self.ttl.as_secs()
    }
}

pub(crate) async fn require_auth(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    if *request.method() == Method::GET
        && request.uri().path() == "/ws"
        && let Some(ticket) = extract_ticket(request.uri())
        && state.ws_tickets.consume(ticket)
    {
        return next.run(request).await;
    }
    match state
        .authorizer
        .authorize(request.method(), request.headers(), request.uri())
        .await
    {
        AuthDecision::Allow => next.run(request).await,
        AuthDecision::Deny { status, body } => (status, Json(body)).into_response(),
    }
}

pub(crate) async fn issue_ws_ticket(State(state): State<AppState>) -> Response {
    match state.ws_tickets.issue() {
        Ok(ticket) => (
            StatusCode::OK,
            [(header::CACHE_CONTROL, "no-store")],
            Json(json!({
                "ticket": ticket,
                "expires_in": state.ws_tickets.ttl_secs(),
            })),
        )
            .into_response(),
        Err(StatusCode::TOO_MANY_REQUESTS) => (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({ "error": "too_many_tickets" })),
        )
            .into_response(),
        Err(status) => (
            status,
            Json(json!({ "error": "ticket_generation_failed" })),
        )
            .into_response(),
    }
}

fn generate_ticket() -> Result<String, StatusCode> {
    let mut bytes = [0_u8; WS_TICKET_BYTES];
    getrandom::fill(&mut bytes).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn extract_ticket(uri: &Uri) -> Option<&str> {
    uri.query()?
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(name, value)| *name == "ticket" && !value.is_empty())
        .map(|(_, value)| value)
}

fn is_bearer_authorized(headers: &HeaderMap, expected: &str) -> bool {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|header| header.strip_prefix("Bearer "))
        .is_some_and(|provided| constant_time_eq(provided.as_bytes(), expected.as_bytes()))
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0_u8;
    for (a, b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use axum::http::StatusCode;

    use super::{WsTicketStore, extract_ticket};

    #[test]
    fn ticket_is_single_use() {
        let store = WsTicketStore::new();
        let ticket = store.issue().expect("issue ticket");
        assert!(store.consume(&ticket));
        assert!(!store.consume(&ticket));
    }

    #[test]
    fn expired_ticket_is_rejected_and_pruned_on_insert() {
        let store = WsTicketStore::with_limits(Duration::ZERO, 1);
        let first = store.issue().expect("first ticket");
        assert!(!store.consume(&first));
        let second = store.issue().expect("pruned expired slot");
        assert!(!second.is_empty());
    }

    #[test]
    fn store_enforces_capacity_limit() {
        let store = WsTicketStore::with_limits(Duration::from_secs(30), 2);
        let first = store.issue().expect("first");
        let _second = store.issue().expect("second");
        assert_eq!(store.issue(), Err(StatusCode::TOO_MANY_REQUESTS));
        assert!(store.consume(&first));
        assert!(store.issue().is_ok());
    }

    #[test]
    fn extracts_ticket_query_param() {
        let uri: axum::http::Uri = "/ws?foo=1&ticket=abc123&bar=2".parse().expect("uri");
        assert_eq!(extract_ticket(&uri), Some("abc123"));
        let empty: axum::http::Uri = "/ws?ticket=".parse().expect("uri");
        assert_eq!(extract_ticket(&empty), None);
    }
}
