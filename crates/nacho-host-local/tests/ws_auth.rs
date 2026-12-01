#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::net::SocketAddr;

use axum::http::StatusCode;
use nacho_host_local::{boot_full_kernel, build_router_with_token};
use serde_json::Value;
use tokio::net::TcpListener;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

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

async fn mint_ticket(client: &reqwest::Client, addr: SocketAddr, bearer: Option<&str>) -> String {
    let mut request = client.post(format!("http://{addr}/auth/ws-ticket"));
    if let Some(token) = bearer {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    let response = request.send().await.expect("mint");
    assert_eq!(response.status(), StatusCode::OK);
    response_json(response).await["ticket"]
        .as_str()
        .expect("ticket")
        .to_owned()
}

#[tokio::test]
async fn bogus_ticket_is_rejected() {
    let (kernel, rpc) = boot_full_kernel(None).await.expect("boot");
    let router = build_router_with_token(kernel, rpc, Some("secret-token".to_owned()));
    let addr = spawn_router(router).await;
    assert!(
        connect_async(format!("ws://{addr}/ws?ticket=bogus"))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn ticket_on_other_path_or_method_is_rejected_and_not_consumed() {
    let (kernel, rpc) = boot_full_kernel(None).await.expect("boot");
    let router = build_router_with_token(kernel, rpc, Some("secret-token".to_owned()));
    let addr = spawn_router(router).await;
    let client = reqwest::Client::new();
    let ticket = mint_ticket(&client, addr, Some("secret-token")).await;

    let other_path = client
        .get(format!("http://{addr}/status?ticket={ticket}"))
        .send()
        .await
        .expect("status");
    assert_eq!(other_path.status(), StatusCode::UNAUTHORIZED);

    let other_method = client
        .post(format!("http://{addr}/ws?ticket={ticket}"))
        .send()
        .await
        .expect("post ws");
    assert_eq!(other_method.status(), StatusCode::UNAUTHORIZED);

    let (mut socket, _) = connect_async(format!("ws://{addr}/ws?ticket={ticket}"))
        .await
        .expect("ticket still valid");
    let _ = socket.close(None).await;
}

#[tokio::test]
async fn host_without_token_mints_and_allows_without_auth() {
    let (kernel, rpc) = boot_full_kernel(None).await.expect("boot");
    let router = build_router_with_token(kernel, rpc, None);
    let addr = spawn_router(router).await;
    let client = reqwest::Client::new();
    let ticket = mint_ticket(&client, addr, None).await;
    assert!(!ticket.is_empty());
    let (mut socket, _) = connect_async(format!("ws://{addr}/ws"))
        .await
        .expect("ws without auth");
    let _ = socket.close(None).await;
}
