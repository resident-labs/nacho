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
async fn concurrent_hydrate_with_different_seeds_initializes_once_with_same_identity() {
    let (dir, app) = new_test_app();
    let (_, health) = call_json(&app, Method::GET, "/health", None).await;
    let expected_gen = health["generation"].as_str().unwrap_or_default().to_owned();
    assert!(!expected_gen.is_empty());

    let app_a = app.clone();
    let app_b = app.clone();
    let req_a = json!({ "files": { "seed.txt": "from-a", "only-a.txt": "a" } });
    let req_b = json!({ "files": { "seed.txt": "from-b", "only-b.txt": "b" } });

    let ((st_a, res_a), (st_b, res_b)) = tokio::join!(
        call_json(&app_a, Method::POST, "/hydrate", Some(req_a)),
        call_json(&app_b, Method::POST, "/hydrate", Some(req_b)),
    );
    assert_eq!(st_a, StatusCode::OK);
    assert_eq!(st_b, StatusCode::OK);
    assert_eq!(res_a["ok"], json!(true));
    assert_eq!(res_b["ok"], json!(true));
    assert_eq!(res_a["hydrated"], json!(true));
    assert_eq!(res_b["hydrated"], json!(true));
    assert_eq!(res_a["generation"], json!(expected_gen));
    assert_eq!(res_b["generation"], json!(expected_gen));
    let ws_a = res_a["workspace_id"].as_str().unwrap_or_default();
    let ws_b = res_b["workspace_id"].as_str().unwrap_or_default();
    assert!(!ws_a.is_empty());
    assert_eq!(ws_a, ws_b);

    let written_a = res_a["files_written"].as_u64().unwrap_or(99);
    let written_b = res_b["files_written"].as_u64().unwrap_or(99);
    assert_eq!(written_a + written_b, 2);
    assert!(written_a == 0 || written_b == 0);

    let ws = dir.path().join("workspace");
    let seed = std::fs::read_to_string(ws.join("seed.txt")).unwrap_or_default();
    if written_a == 2 {
        assert_eq!(seed, "from-a");
        assert!(ws.join("only-a.txt").exists());
        assert!(!ws.join("only-b.txt").exists());
    } else {
        assert_eq!(seed, "from-b");
        assert!(ws.join("only-b.txt").exists());
        assert!(!ws.join("only-a.txt").exists());
    }
}

#[tokio::test]
async fn hydrate_after_edit_preserves_workspace_and_identity() {
    let (dir, app) = new_test_app();
    let (_, health) = call_json(&app, Method::GET, "/health", None).await;
    let expected_gen = health["generation"].as_str().unwrap_or_default().to_owned();
    let (st1, first) = call_json(
        &app,
        Method::POST,
        "/hydrate",
        Some(json!({ "files": { "prep.txt": "from-vfs" } })),
    )
    .await;
    assert_eq!(st1, StatusCode::OK);
    assert_eq!(first["generation"], json!(expected_gen));
    let ws_id = first["workspace_id"].as_str().unwrap_or_default().to_owned();
    assert!(!ws_id.is_empty());

    let ws = dir.path().join("workspace");
    std::fs::write(ws.join("prep.txt"), "edited-in-container").unwrap_or_else(|_| unreachable!());

    let (st2, second) = call_json(
        &app,
        Method::POST,
        "/hydrate",
        Some(json!({ "files": { "prep.txt": "stale-vfs", "extra.txt": "nope" } })),
    )
    .await;
    assert_eq!(st2, StatusCode::OK);
    assert_eq!(second["hydrated"], json!(true));
    assert_eq!(second["files_written"], json!(0));
    assert_eq!(second["generation"], json!(expected_gen));
    assert_eq!(second["workspace_id"], json!(ws_id));
    assert_eq!(
        std::fs::read_to_string(ws.join("prep.txt")).unwrap_or_default(),
        "edited-in-container"
    );
    assert!(!ws.join("extra.txt").exists());
}

#[tokio::test]
async fn hydrate_after_empty_restore_with_meta_preserves_workspace_and_identity() {
    let (dir_empty, app_empty) = new_test_app();
    let (_, health_empty) = call_json(&app_empty, Method::GET, "/health", None).await;
    let expected_empty_gen = health_empty["generation"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let (st_imp, imp_res) = call_json(
        &app_empty,
        Method::POST,
        "/storage/import?scope=workspace&empty=1",
        None,
    )
    .await;
    assert_eq!(st_imp, StatusCode::OK);
    let restored_ws_id = imp_res["workspace_id"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert!(!restored_ws_id.is_empty());

    let (st_meta, meta_res) = call_json(
        &app_empty,
        Method::POST,
        "/storage/meta?scope=workspace",
        Some(json!({ "version": 1, "hydrated": true, "baseline_hashes": {} })),
    )
    .await;
    assert_eq!(st_meta, StatusCode::OK);
    assert_eq!(meta_res["hydrated"], json!(true));
    assert_eq!(meta_res["workspace_id"], json!(restored_ws_id));

    let (st_h, after_empty) = call_json(
        &app_empty,
        Method::POST,
        "/hydrate",
        Some(json!({ "files": { "stale.txt": "should-not-write" } })),
    )
    .await;
    assert_eq!(st_h, StatusCode::OK);
    assert_eq!(after_empty["hydrated"], json!(true));
    assert_eq!(after_empty["files_written"], json!(0));
    assert_eq!(after_empty["generation"], json!(expected_empty_gen));
    assert_eq!(after_empty["workspace_id"], json!(restored_ws_id));
    assert!(!dir_empty.path().join("workspace/stale.txt").exists());
}

#[tokio::test]
async fn uninitialized_meta_restore_stays_retryable_on_next_hydrate() {
    let (dir, app) = new_test_app();
    let (st_imp, _) = call_json(
        &app,
        Method::POST,
        "/storage/import?scope=workspace&empty=1",
        None,
    )
    .await;
    assert_eq!(st_imp, StatusCode::OK);
    let (st_meta, meta_res) = call_json(
        &app,
        Method::POST,
        "/storage/meta?scope=workspace",
        Some(json!({ "version": 1, "hydrated": false, "baseline_hashes": {} })),
    )
    .await;
    assert_eq!(st_meta, StatusCode::OK);
    assert_eq!(meta_res["hydrated"], json!(false));
    assert!(meta_res["workspace_id"].is_null());

    let (st_retry, retry_res) = call_json(
        &app,
        Method::POST,
        "/hydrate",
        Some(json!({ "files": { "recovered.txt": "retry-ok" } })),
    )
    .await;
    assert_eq!(st_retry, StatusCode::OK);
    assert_eq!(retry_res["hydrated"], json!(true));
    assert_eq!(retry_res["files_written"], json!(1));
    assert!(
        retry_res["workspace_id"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("workspace/recovered.txt")).unwrap_or_default(),
        "retry-ok"
    );
}

#[tokio::test]
async fn losing_exec_pending_delete_sync_preserves_direct_workspace_edits() {
    let (dir, app) = new_test_app();
    let (st1, _) = call_json(
        &app,
        Method::POST,
        "/hydrate",
        Some(json!({ "files": { "keep.txt": "v1", "remove.txt": "old" } })),
    )
    .await;
    assert_eq!(st1, StatusCode::OK);

    let ws = dir.path().join("workspace");
    std::fs::write(ws.join("keep.txt"), "direct-edit").unwrap_or_else(|_| unreachable!());

    let (st2, noop_hydrate) = call_json(
        &app,
        Method::POST,
        "/hydrate",
        Some(json!({ "files": { "keep.txt": "v1" }, "deleted_files": ["remove.txt"] })),
    )
    .await;
    assert_eq!(st2, StatusCode::OK);
    assert_eq!(noop_hydrate["files_written"], json!(0));
    assert_eq!(noop_hydrate["files_deleted"], json!(0));

    let (st_sync, sync_res) = call_json(
        &app,
        Method::POST,
        "/sync",
        Some(json!({ "files": {}, "deleted_files": ["remove.txt"] })),
    )
    .await;
    assert_eq!(st_sync, StatusCode::OK);
    assert_eq!(sync_res["files_written"], json!(0));
    assert_eq!(sync_res["files_deleted"], json!(1));
    assert!(!ws.join("remove.txt").exists());
    assert_eq!(
        std::fs::read_to_string(ws.join("keep.txt")).unwrap_or_default(),
        "direct-edit"
    );
}

#[tokio::test]
async fn exec_endpoints_refuse_uninitialized_checkout_until_hydrated() {
    let (_dir, app) = new_test_app();
    let (st_sync, res_sync) = call_json(
        &app,
        Method::POST,
        "/exec",
        Some(json!({ "command": "echo hi" })),
    )
    .await;
    assert_eq!(st_sync, StatusCode::CONFLICT);
    assert_eq!(res_sync["code"], json!("checkout_uninitialized"));

    let (st_stream, res_stream) = call_json(
        &app,
        Method::POST,
        "/exec/stream",
        Some(json!({ "command": "echo hi" })),
    )
    .await;
    assert_eq!(st_stream, StatusCode::CONFLICT);
    assert_eq!(res_stream["code"], json!("checkout_uninitialized"));

    let (st_hyd, _) = call_json(
        &app,
        Method::POST,
        "/hydrate",
        Some(json!({ "files": { "ok.txt": "ready" } })),
    )
    .await;
    assert_eq!(st_hyd, StatusCode::OK);

    let (st_after, res_after) = call_json(
        &app,
        Method::POST,
        "/exec",
        Some(json!({ "command": "cat ok.txt" })),
    )
    .await;
    assert_eq!(st_after, StatusCode::OK);
    assert_eq!(res_after["exit_code"], json!(0));
    assert_eq!(res_after["stdout"], json!("ready"));
}

#[tokio::test]
async fn file_tools_write_and_shell_edits_coexist_without_clobber() {
    let (_dir, app) = new_test_app();
    let (st_uninit, res_uninit) = call_json(
        &app,
        Method::POST,
        "/files/read",
        Some(json!({ "path": "app.txt" })),
    )
    .await;
    assert_eq!(st_uninit, StatusCode::CONFLICT);
    assert_eq!(res_uninit["code"], json!("checkout_uninitialized"));

    assert_eq!(
        call_json(&app, Method::POST, "/hydrate", Some(json!({ "files": {} })))
            .await
            .0,
        StatusCode::OK
    );

    let (st_w, _) = call_json(
        &app,
        Method::POST,
        "/files/write",
        Some(json!({ "path": "app.txt", "content": "hello\nworld" })),
    )
    .await;
    assert_eq!(st_w, StatusCode::OK);

    let (_, exec1) = call_json(
        &app,
        Method::POST,
        "/exec",
        Some(json!({ "command": "cat app.txt && printf 'shell-edit' > shell.txt" })),
    )
    .await;
    assert_eq!(exec1["exit_code"], json!(0));
    assert_eq!(exec1["stdout"], json!("hello\nworld"));

    assert_eq!(
        call_json(
            &app,
            Method::POST,
            "/files/write",
            Some(json!({ "path": "other.txt", "content": "other-data" })),
        )
        .await
        .0,
        StatusCode::OK
    );
    let (_, read_shell) = call_json(
        &app,
        Method::POST,
        "/files/read",
        Some(json!({ "path": "shell.txt" })),
    )
    .await;
    assert_eq!(read_shell["content"], json!("shell-edit"));
}

#[tokio::test]
async fn file_tools_list_snapshot_and_delete_work_on_live_checkout() {
    let (_dir, app) = new_test_app();
    assert_eq!(
        call_json(
            &app,
            Method::POST,
            "/hydrate",
            Some(json!({ "files": { "app.txt": "hello\nworld", "other.txt": "remove-me" } })),
        )
        .await
        .0,
        StatusCode::OK
    );

    let (_, list_res) = call_json(&app, Method::POST, "/files/list", Some(json!({}))).await;
    assert_eq!(list_res["files"], json!(["app.txt", "other.txt"]));

    let (st_snap, snap_res) = call_json(&app, Method::POST, "/files/snapshot", None).await;
    assert_eq!(st_snap, StatusCode::OK);
    assert_eq!(snap_res["files"]["app.txt"], json!("hello\nworld"));
    assert_eq!(snap_res["files"]["other.txt"], json!("remove-me"));

    assert_eq!(
        call_json(
            &app,
            Method::POST,
            "/files/edit",
            Some(json!({ "path": "app.txt", "old_text": "world", "new_text": "nacho" })),
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        call_json(
            &app,
            Method::POST,
            "/files/search",
            Some(json!({ "query": "hello" })),
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );

    assert_eq!(
        call_json(
            &app,
            Method::POST,
            "/files/delete",
            Some(json!({ "path": "other.txt" })),
        )
        .await
        .0,
        StatusCode::OK
    );
    let (_, exec3) = call_json(
        &app,
        Method::POST,
        "/exec",
        Some(json!({ "command": "[ ! -e other.txt ] && echo gone" })),
    )
    .await;
    assert_eq!(exec3["stdout"], json!("gone\n"));
}

#[tokio::test]
async fn file_read_preserves_trailing_newline_and_crlf_across_writes() {
    let (_dir, app) = new_test_app();
    assert_eq!(
        call_json(
            &app,
            Method::POST,
            "/hydrate",
            Some(json!({ "files": { "lf.txt": "old\n", "crlf.txt": "a\r\nb\r\n" } })),
        )
        .await
        .0,
        StatusCode::OK
    );

    let (_, read_lf) = call_json(
        &app,
        Method::POST,
        "/files/read",
        Some(json!({ "path": "lf.txt" })),
    )
    .await;
    assert_eq!(read_lf["content"], json!("old\n"));

    assert_eq!(
        call_json(
            &app,
            Method::POST,
            "/files/write",
            Some(json!({ "path": "lf.txt", "content": "new\n" })),
        )
        .await
        .0,
        StatusCode::OK
    );
    let (_, read_written) = call_json(
        &app,
        Method::POST,
        "/files/read",
        Some(json!({ "path": "lf.txt" })),
    )
    .await;
    assert_eq!(read_written["content"], json!("new\n"));

    let (_, read_crlf) = call_json(
        &app,
        Method::POST,
        "/files/read",
        Some(json!({ "path": "crlf.txt" })),
    )
    .await;
    assert_eq!(read_crlf["content"], json!("a\r\nb\r\n"));
}

#[tokio::test]
async fn file_sizes_returns_metadata_lengths_without_reading_and_refuses_uninitialized() {
    let (dir, app) = new_test_app();
    let (st_uninit, res_uninit) = call_json(&app, Method::POST, "/files/sizes", None).await;
    assert_eq!(st_uninit, StatusCode::CONFLICT);
    assert_eq!(res_uninit["code"], json!("checkout_uninitialized"));

    assert_eq!(
        call_json(
            &app,
            Method::POST,
            "/hydrate",
            Some(json!({ "files": { "nested/a.txt": "hello" } })),
        )
        .await
        .0,
        StatusCode::OK
    );

    let ws = dir.path().join("workspace");
    let big_len = crate::files::MAX_SNAPSHOT_FILE_BYTES as usize + 8192;
    std::fs::write(ws.join("big.bin"), vec![0xffu8; big_len]).unwrap_or_else(|_| unreachable!());
    std::fs::create_dir_all(ws.join("target")).unwrap_or_else(|_| unreachable!());
    std::fs::write(ws.join("target/ignored.txt"), "skip").unwrap_or_else(|_| unreachable!());
    #[cfg(unix)]
    std::os::unix::fs::symlink(ws.join("nested/a.txt"), ws.join("link.txt"))
        .unwrap_or_else(|_| unreachable!());

    let (st, res) = call_json(&app, Method::POST, "/files/sizes", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(res["ok"], json!(true));
    assert_eq!(res["sizes"]["nested/a.txt"], json!(5));
    assert_eq!(res["sizes"]["big.bin"], json!(big_len));
    assert!(res["sizes"].get("target/ignored.txt").is_none());
    assert!(res["sizes"].get("link.txt").is_none());
}

#[tokio::test]
async fn snapshot_returns_413_when_file_or_total_exceeds_limits() {
    let (dir, app) = new_test_app();
    assert_eq!(
        call_json(&app, Method::POST, "/hydrate", Some(json!({ "files": {} })))
            .await
            .0,
        StatusCode::OK
    );
    let oversized_len = crate::files::MAX_SNAPSHOT_FILE_BYTES as usize + 1;
    std::fs::write(
        dir.path().join("workspace/huge.txt"),
        "a".repeat(oversized_len),
    )
    .unwrap_or_else(|_| unreachable!());

    let (st_file, res_file) = call_json(&app, Method::POST, "/files/snapshot", None).await;
    assert_eq!(st_file, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(res_file["code"], json!("snapshot_too_large"));
    assert!(
        res_file["message"]
            .as_str()
            .unwrap_or_default()
            .contains("huge.txt")
    );

    let (dir2, app2) = new_test_app();
    assert_eq!(
        call_json(&app2, Method::POST, "/hydrate", Some(json!({ "files": {} })))
            .await
            .0,
        StatusCode::OK
    );
    let chunk = "x".repeat(500 * 1024);
    for idx in 0..17 {
        std::fs::write(
            dir2.path().join(format!("workspace/part-{idx:02}.txt")),
            &chunk,
        )
        .unwrap_or_else(|_| unreachable!());
    }
    let (st_total, res_total) = call_json(&app2, Method::POST, "/files/snapshot", None).await;
    assert_eq!(st_total, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(res_total["code"], json!("snapshot_too_large"));
}

#[test]
fn bounded_walker_rejects_tiny_files_hitting_entry_or_path_budgets() {
    let dir = tempfile::tempdir().unwrap_or_else(|_| unreachable!());
    let ws = dir.path();
    for idx in 0..5 {
        std::fs::write(ws.join(format!("f{idx}.txt")), "").unwrap_or_else(|_| unreachable!());
    }

    let entry_limit = crate::files::WalkLimits {
        max_entries: 4,
        max_path_bytes: 1024,
    };
    assert!(matches!(
        crate::files::collect_file_sizes_bounded(ws, entry_limit),
        Err(ref msg) if msg.contains("entry limit")
    ));
    assert!(matches!(
        crate::files::collect_snapshot_bounded(ws, entry_limit, 1024, 4096),
        Err(ref msg) if msg.contains("entry limit")
    ));

    let path_limit = crate::files::WalkLimits {
        max_entries: 100,
        max_path_bytes: 20,
    };
    assert!(matches!(
        crate::files::collect_file_sizes_bounded(ws, path_limit),
        Err(ref msg) if msg.contains("path metadata")
    ));
    assert!(matches!(
        crate::files::collect_snapshot_bounded(ws, path_limit, 1024, 4096),
        Err(ref msg) if msg.contains("path metadata")
    ));
}

#[test]
fn read_file_bounded_rejects_oversized_file_without_reading_past_limit() {
    let dir = tempfile::tempdir().unwrap_or_else(|_| unreachable!());
    let big_file = dir.path().join("f0.txt");
    std::fs::write(&big_file, "a".repeat(256)).unwrap_or_else(|_| unreachable!());
    assert!(matches!(
        crate::files::read_file_bounded(&big_file, 64, "f0.txt"),
        Err(ref msg) if msg.contains("exceeds 64 byte limit")
    ));
    assert_eq!(
        crate::files::read_file_bounded(&big_file, 256, "f0.txt")
            .unwrap_or(None)
            .map(|b| b.len()),
        Some(256)
    );
}

#[path = "tests_export.rs"]
mod tests_export;

#[path = "tests_export_changes.rs"]
mod tests_export_changes;

#[path = "tests_hydrate_repo.rs"]
mod tests_hydrate_repo;

#[path = "tests_ws_exec.rs"]
mod tests_ws_exec;
