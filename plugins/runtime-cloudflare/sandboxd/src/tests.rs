use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::router;
use crate::state::AppState;

async fn call_json(app: &axum::Router, method: Method, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let req_body = match body {
        Some(v) => Body::from(v.to_string()),
        None => Body::empty(),
    };
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(req_body)
        .unwrap_or_else(|_| unreachable!());
    let resp = app.clone().oneshot(req).await.unwrap_or_else(|_| unreachable!());
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 4 * 1024 * 1024)
        .await
        .unwrap_or_default();
    let parsed = serde_json::from_slice(&bytes).unwrap_or(Value::String(
        String::from_utf8_lossy(&bytes).into_owned(),
    ));
    (status, parsed)
}

fn new_test_app() -> (tempfile::TempDir, axum::Router) {
    let dir = tempfile::tempdir().unwrap_or_else(|_| unreachable!());
    let ws = dir.path().join("workspace");
    let cargo_home = dir.path().join("cargo");
    let persist_dir = dir.path().join("persist");
    std::fs::create_dir_all(&ws).unwrap_or_else(|_| unreachable!());
    std::fs::create_dir_all(&cargo_home).unwrap_or_else(|_| unreachable!());
    std::fs::create_dir_all(&persist_dir).unwrap_or_else(|_| unreachable!());
    let app = router(AppState::new(ws, cargo_home, persist_dir));
    (dir, app)
}

#[tokio::test]
async fn hydrates_execs_streams_and_reports_changes() {
    let (_dir, app) = new_test_app();
    let (status, health) = call_json(&app, Method::GET, "/health", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(health["hydrated"], json!(false));

    let (status, hydrated) = call_json(
        &app,
        Method::POST,
        "/hydrate",
        Some(json!({
            "files": {
                "Cargo.toml": "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
                "src/lib.rs": "pub fn add(a: i32, b: i32) -> i32 { a + b }\n#[test]\nfn works() { assert_eq!(add(2, 3), 5); }\n"
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(hydrated["hydrated"], json!(true));
    assert_eq!(hydrated["files_written"], json!(2));

    let (status, exec_res) = call_json(
        &app,
        Method::POST,
        "/exec",
        Some(json!({
            "command": "echo 'pub fn mul(a: i32, b: i32) -> i32 { a * b }' >> src/lib.rs && cargo test --offline"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(exec_res["exit_code"], json!(0), "stderr: {}", exec_res["stderr"]);
    assert!(exec_res["stdout"].as_str().unwrap_or_default().contains("test works ... ok"));
    assert!(exec_res["file_changes"]["src/lib.rs"].as_str().unwrap_or_default().contains("pub fn mul"));

    let (status, changes) = call_json(&app, Method::GET, "/changes", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(changes["source"], json!("container_git"));
    assert_eq!(changes["status"]["files"][0]["path"], json!("src/lib.rs"));

    let (status, stream_val) = call_json(
        &app,
        Method::POST,
        "/exec/stream",
        Some(json!({ "command": "echo streamed-ok" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let raw = stream_val.as_str().unwrap_or_default();
    assert!(raw.contains("streamed-ok"));
    assert!(raw.contains("\"type\":\"done\""));
}

#[tokio::test]
async fn sync_skips_unchanged_files() {
    let (_dir, app) = new_test_app();
    let manifest = "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
    let _ = call_json(
        &app,
        Method::POST,
        "/hydrate",
        Some(json!({ "files": { "Cargo.toml": manifest } })),
    )
    .await;
    let (status, sync_res) = call_json(
        &app,
        Method::POST,
        "/sync",
        Some(json!({ "files": { "Cargo.toml": manifest }, "deleted_files": [] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(sync_res["files_written"], json!(0));
}

#[tokio::test]
async fn failed_remote_hydrate_without_files_does_not_mark_hydrated() {
    let (_dir, app) = new_test_app();

    let (status, res) = call_json(
        &app,
        Method::POST,
        "/hydrate",
        Some(json!({
            "remote_url": "file:///definitely-does-not-exist-repo",
            "files": {},
            "deleted_files": []
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(res["ok"], json!(false));
    assert_eq!(res["hydrated"], json!(false));

    let (status, health) = call_json(&app, Method::GET, "/health", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(health["hydrated"], json!(false));
}

#[tokio::test]
async fn storage_export_and_import_roundtrips_persist_scope() {
    let (dir, app) = new_test_app();
    let (empty_status, _) = call_json(&app, Method::GET, "/storage/export?scope=persist", None).await;
    assert_eq!(empty_status, StatusCode::NO_CONTENT);

    let (bad_status, _) = call_json(&app, Method::GET, "/storage/export?scope=unknown", None).await;
    assert_eq!(bad_status, StatusCode::BAD_REQUEST);

    let persist_file = dir.path().join("persist").join("notes.txt");
    std::fs::write(&persist_file, "survives-sleep-via-r2").unwrap_or_else(|_| unreachable!());

    let export_req = Request::builder()
        .method(Method::GET)
        .uri("/storage/export?scope=persist")
        .body(Body::empty())
        .unwrap_or_else(|_| unreachable!());
    let export_resp = app
        .clone()
        .oneshot(export_req)
        .await
        .unwrap_or_else(|_| unreachable!());
    assert_eq!(export_resp.status(), StatusCode::OK);
    assert!(export_resp.headers().contains_key("content-length"));
    let archive = to_bytes(export_resp.into_body(), 4 * 1024 * 1024)
        .await
        .unwrap_or_default();
    assert!(!archive.is_empty());

    let (dir2, app2) = new_test_app();
    let import_req = Request::builder()
        .method(Method::POST)
        .uri("/storage/import?scope=persist")
        .header("content-type", "application/zstd")
        .body(Body::from(archive))
        .unwrap_or_else(|_| unreachable!());
    let import_resp = app2
        .clone()
        .oneshot(import_req)
        .await
        .unwrap_or_else(|_| unreachable!());
    assert_eq!(import_resp.status(), StatusCode::OK);
    let restored = std::fs::read_to_string(dir2.path().join("persist").join("notes.txt"))
        .unwrap_or_default();
    assert_eq!(restored, "survives-sleep-via-r2");
}

#[tokio::test]
async fn health_returns_unique_per_boot_generation() {
    let (_dir1, app1) = new_test_app();
    let (_dir2, app2) = new_test_app();
    let (status1, health1) = call_json(&app1, Method::GET, "/health", None).await;
    let (status2, health2) = call_json(&app2, Method::GET, "/health", None).await;
    assert_eq!(status1, StatusCode::OK);
    assert_eq!(status2, StatusCode::OK);
    let gen1 = health1["generation"].as_str().unwrap_or_default();
    let gen2 = health2["generation"].as_str().unwrap_or_default();
    assert!(!gen1.is_empty());
    assert!(!gen2.is_empty());
    assert_ne!(gen1, gen2);
}

#[tokio::test]
async fn storage_export_and_import_roundtrips_workspace_scope() {
    let (dir, app) = new_test_app();
    let ws_file = dir.path().join("workspace").join("src").join("main.rs");
    std::fs::create_dir_all(dir.path().join("workspace").join("src"))
        .unwrap_or_else(|_| unreachable!());
    std::fs::write(&ws_file, "fn main() {}\n").unwrap_or_else(|_| unreachable!());

    let export_req = Request::builder()
        .method(Method::GET)
        .uri("/storage/export?scope=workspace")
        .body(Body::empty())
        .unwrap_or_else(|_| unreachable!());
    let export_resp = app
        .clone()
        .oneshot(export_req)
        .await
        .unwrap_or_else(|_| unreachable!());
    assert_eq!(export_resp.status(), StatusCode::OK);
    let archive = to_bytes(export_resp.into_body(), 4 * 1024 * 1024)
        .await
        .unwrap_or_default();
    assert!(!archive.is_empty());

    let (dir2, app2) = new_test_app();
    let import_req = Request::builder()
        .method(Method::POST)
        .uri("/storage/import?scope=workspace")
        .header("content-type", "application/zstd")
        .body(Body::from(archive))
        .unwrap_or_else(|_| unreachable!());
    let import_resp = app2
        .clone()
        .oneshot(import_req)
        .await
        .unwrap_or_else(|_| unreachable!());
    assert_eq!(import_resp.status(), StatusCode::OK);
    let restored = std::fs::read_to_string(dir2.path().join("workspace").join("src").join("main.rs"))
        .unwrap_or_default();
    assert_eq!(restored, "fn main() {}\n");

    let (status, health) = call_json(&app2, Method::GET, "/health", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(health["hydrated"], json!(true));
}
