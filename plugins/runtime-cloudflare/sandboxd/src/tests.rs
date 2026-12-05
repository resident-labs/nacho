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
async fn failed_bundle_hydrate_without_files_does_not_mark_hydrated() {
    let (_dir, app) = new_test_app();

    let (status, res) = call_json(
        &app,
        Method::POST,
        "/hydrate",
        Some(json!({
            "bundle_base64": "not-valid-base64!!!",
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

fn git_ok(dir: &std::path::Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap_or_else(|_| unreachable!());
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

#[tokio::test]
async fn hydrate_checks_out_detached_commit_from_bundle() {
    use base64::Engine as _;
    let origin = tempfile::tempdir().unwrap_or_else(|_| unreachable!());
    git_ok(origin.path(), &["init", "-b", "main"]);
    git_ok(origin.path(), &["config", "user.name", "Test"]);
    git_ok(origin.path(), &["config", "user.email", "test@local"]);
    std::fs::write(origin.path().join("app.py"), "VERSION = 1\n").unwrap_or_else(|_| unreachable!());
    git_ok(origin.path(), &["add", "."]);
    git_ok(origin.path(), &["commit", "-m", "first"]);
    let first_sha = git_ok(origin.path(), &["rev-parse", "HEAD"]);
    std::fs::write(origin.path().join("app.py"), "VERSION = 2\n").unwrap_or_else(|_| unreachable!());
    git_ok(origin.path(), &["add", "."]);
    git_ok(origin.path(), &["commit", "-m", "second"]);

    let bundle_file = origin.path().join("repo.bundle");
    let bundle_str = bundle_file.to_string_lossy().into_owned();
    git_ok(origin.path(), &["bundle", "create", &bundle_str, "refs/heads/main"]);
    let bundle_b64 = base64::engine::general_purpose::STANDARD
        .encode(std::fs::read(&bundle_file).unwrap_or_else(|_| unreachable!()));

    let (dir, app) = new_test_app();
    let (status, hydrated) = call_json(
        &app,
        Method::POST,
        "/hydrate",
        Some(json!({
            "bundle_base64": bundle_b64,
            "branch": "HEAD",
            "commit": first_sha,
            "files": {}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(hydrated["hydrated"], json!(true));
    let content = std::fs::read_to_string(dir.path().join("workspace").join("app.py"))
        .unwrap_or_default();
    assert_eq!(content, "VERSION = 1\n");
}

#[tokio::test]
async fn hydrate_fallback_after_failed_bundle_supports_chunked_sync_and_changes() {
    let (dir, app) = new_test_app();
    let (status, _) = call_json(
        &app,
        Method::POST,
        "/hydrate",
        Some(json!({
            "bundle_base64": "!!!invalid!!!",
            "files": {}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let (status, fallback) = call_json(
        &app,
        Method::POST,
        "/hydrate",
        Some(json!({ "files": {}, "deleted_files": [] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(fallback["hydrated"], json!(true));

    let (status, synced) = call_json(
        &app,
        Method::POST,
        "/sync",
        Some(json!({ "files": { "a.py": "x = 1\n" }, "deleted_files": [] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(synced["files_written"], json!(1));

    let (status, before) = call_json(&app, Method::GET, "/changes", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(before["files"].as_object().is_some_and(serde_json::Map::is_empty));

    std::fs::write(dir.path().join("workspace").join("a.py"), "x = 2\n")
        .unwrap_or_else(|_| unreachable!());
    let (status, after) = call_json(&app, Method::GET, "/changes", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(after["files"]["a.py"], json!("x = 2\n"));
}

#[path = "tests_export.rs"]
mod tests_export;

#[path = "tests_hydrate.rs"]
mod tests_hydrate;

#[path = "tests_ws_exec.rs"]
mod tests_ws_exec;
