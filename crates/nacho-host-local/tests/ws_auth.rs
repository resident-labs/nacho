#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::net::SocketAddr;
use std::sync::Arc;

use axum::http::{HeaderMap, Method, StatusCode, Uri};
use nacho_host_local::{
    AuthDecision, RequestAuthorizer, boot_full_kernel, build_router_with_authorizer,
    build_router_with_token,
};
use nacho_kernel::BoxFuture;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

struct HeaderAuthorizer {
    expected: String,
}

impl RequestAuthorizer for HeaderAuthorizer {
    fn authorize<'a>(
        &'a self,
        _method: &'a Method,
        headers: &'a HeaderMap,
        _uri: &'a Uri,
    ) -> BoxFuture<'a, AuthDecision> {
        let allowed = headers
            .get("x-test-auth")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v == self.expected);
        let decision = if allowed {
            AuthDecision::Allow
        } else {
            AuthDecision::Deny {
                status: StatusCode::FORBIDDEN,
                body: json!({ "error": "custom_denied" }),
            }
        };
        Box::pin(async move { decision })
    }
}

async fn response_json(response: reqwest::Response) -> Value {
    let bytes = response.bytes().await.expect("response bytes");
    serde_json::from_slice(&bytes).expect("response json")
}

async fn spawn_router(router: axum::Router) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    addr
}

#[tokio::test]
async fn ws_ticket_authorizes_websocket_once_and_preserves_bearer_auth() {
    let (kernel, rpc) = boot_full_kernel(None).await.expect("boot");
    let router = build_router_with_token(kernel, rpc, Some("secret-token".to_owned()));
    let addr = spawn_router(router).await;
    let client = reqwest::Client::new();

    let unauth_ticket = client
        .post(format!("http://{addr}/auth/ws-ticket"))
        .send()
        .await
        .expect("unauth ticket");
    assert_eq!(unauth_ticket.status(), StatusCode::UNAUTHORIZED);

    let ticket_res = client
        .post(format!("http://{addr}/auth/ws-ticket"))
        .header("authorization", "Bearer secret-token")
        .send()
        .await
        .expect("auth ticket");
    assert_eq!(ticket_res.status(), StatusCode::OK);
    assert_eq!(
        ticket_res
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let body = response_json(ticket_res).await;
    let ticket = body["ticket"].as_str().expect("ticket string").to_owned();
    assert_eq!(body["expires_in"].as_u64(), Some(30));

    let ws_url = format!("ws://{addr}/ws?ticket={ticket}");
    let (mut socket, _) = connect_async(&ws_url).await.expect("ws with ticket");
    let _ = socket.close(None).await;

    let replay = connect_async(&ws_url).await;
    assert!(replay.is_err());

    let mut bearer_req = format!("ws://{addr}/ws")
        .into_client_request()
        .expect("ws req");
    bearer_req.headers_mut().insert(
        "authorization",
        "Bearer secret-token".parse().expect("header"),
    );
    let (mut bearer_socket, _) = connect_async(bearer_req).await.expect("ws with bearer");
    let _ = bearer_socket.close(None).await;
}

#[tokio::test]
async fn custom_request_authorizer_gates_http_and_ws_tickets() {
    let (kernel, rpc) = boot_full_kernel(None).await.expect("boot");
    let authorizer: Arc<dyn RequestAuthorizer> = Arc::new(HeaderAuthorizer {
        expected: "let-me-in".to_owned(),
    });
    let router = build_router_with_authorizer(kernel, rpc, authorizer);
    let addr = spawn_router(router).await;
    let client = reqwest::Client::new();

    let denied = client
        .get(format!("http://{addr}/status"))
        .send()
        .await
        .expect("denied status");
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    let denied_body = response_json(denied).await;
    assert_eq!(denied_body["error"].as_str(), Some("custom_denied"));

    let allowed = client
        .get(format!("http://{addr}/status"))
        .header("x-test-auth", "let-me-in")
        .send()
        .await
        .expect("allowed status");
    assert_eq!(allowed.status(), StatusCode::OK);

    let ticket_res = client
        .post(format!("http://{addr}/auth/ws-ticket"))
        .header("x-test-auth", "let-me-in")
        .send()
        .await
        .expect("custom ticket");
    assert_eq!(ticket_res.status(), StatusCode::OK);
    let body = response_json(ticket_res).await;
    let ticket = body["ticket"].as_str().expect("ticket").to_owned();

    let (mut socket, _) = connect_async(format!("ws://{addr}/ws?ticket={ticket}"))
        .await
        .expect("ws via custom ticket");
    let _ = socket.close(None).await;
}
