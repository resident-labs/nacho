use std::error::Error;
use std::net::SocketAddr;

use nacho_contracts::ui::{UiNode, UiSnapshot};
use nacho_host_local::{boot_full_kernel, build_router_with_token};

const FIXTURE: &str = include_str!("../../nacho-web/web/tests/fixtures/snapshot.json");

async fn spawn_with_token() -> Result<SocketAddr, Box<dyn Error>> {
    let (kernel, rpc) = boot_full_kernel(None).await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let router = build_router_with_token(kernel, rpc, Some("secret-token".to_owned()));
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    Ok(addr)
}

fn header(response: &reqwest::Response, name: &str) -> String {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn static_shell_is_public_while_api_stays_behind_the_token() -> Result<(), Box<dyn Error>> {
    let addr = spawn_with_token().await?;
    let client = reqwest::Client::new();

    let index = client.get(format!("http://{addr}/")).send().await?;
    assert_eq!(index.status().as_u16(), 200);
    assert_eq!(header(&index, "content-type"), "text/html; charset=utf-8");
    assert!(index.text().await?.contains("nacho-root"));

    let app = client
        .get(format!("http://{addr}/web/app.js"))
        .send()
        .await?;
    assert_eq!(app.status().as_u16(), 200);
    assert_eq!(
        header(&app, "content-type"),
        "text/javascript; charset=utf-8"
    );
    assert_eq!(header(&app, "cache-control"), "public, max-age=60");
    let etag = header(&app, "etag");
    assert!(etag.starts_with('"'));

    let cached = client
        .get(format!("http://{addr}/web/app.js"))
        .header("if-none-match", &etag)
        .send()
        .await?;
    assert_eq!(cached.status().as_u16(), 304);

    let logo = client
        .get(format!("http://{addr}/web/assets/nacho-logo.png"))
        .send()
        .await?;
    assert_eq!(logo.status().as_u16(), 200);
    assert_eq!(header(&logo, "content-type"), "image/png");

    let missing = client
        .get(format!("http://{addr}/web/missing.js"))
        .send()
        .await?;
    assert_eq!(missing.status().as_u16(), 404);

    let ui = client.get(format!("http://{addr}/ui")).send().await?;
    assert_eq!(ui.status().as_u16(), 401);
    let ws = client.get(format!("http://{addr}/ws")).send().await?;
    assert_eq!(ws.status().as_u16(), 401);

    let authed = client
        .get(format!("http://{addr}/ui"))
        .header("authorization", "Bearer secret-token")
        .send()
        .await?;
    assert_eq!(authed.status().as_u16(), 200);
    Ok(())
}

#[test]
fn renderer_fixture_matches_the_snapshot_contract() -> Result<(), Box<dyn Error>> {
    let snapshot: UiSnapshot = serde_json::from_str(FIXTURE)?;
    assert!(matches!(snapshot.root, Some(UiNode::Box { .. })));
    assert_eq!(snapshot.keybindings.len(), 2);
    let round_trip: UiSnapshot = serde_json::from_value(serde_json::to_value(&snapshot)?)?;
    assert_eq!(round_trip, snapshot);
    Ok(())
}
