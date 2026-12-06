use axum::http::{Method, StatusCode};
use base64::Engine as _;
use serde_json::json;

use super::{call_json, new_test_app};

async fn boot_generation(app: &axum::Router) -> String {
    let (status, health) = call_json(app, Method::GET, "/health", None).await;
    assert_eq!(status, StatusCode::OK);
    health["generation"]
        .as_str()
        .unwrap_or_else(|| unreachable!())
        .to_owned()
}

async fn hydrate_files(app: &axum::Router, files: serde_json::Value) -> String {
    let (status, res) = call_json(
        app,
        Method::POST,
        "/hydrate",
        Some(json!({ "files": files })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    res["workspace_id"]
        .as_str()
        .unwrap_or_else(|| unreachable!())
        .to_owned()
}

#[tokio::test]
async fn export_roundtrips_binary_png_bytes() {
    let (dir, app) = new_test_app();
    let gen_id = boot_generation(&app).await;
    let ws_id = hydrate_files(&app, json!({ "seed.txt": "ok\n" })).await;
    let png_bytes: Vec<u8> = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0xff];
    let out_dir = dir.path().join("workspace").join("artifacts");
    std::fs::create_dir_all(&out_dir).unwrap_or_else(|_| unreachable!());
    std::fs::write(out_dir.join("plot.png"), &png_bytes).unwrap_or_else(|_| unreachable!());

    let (status, res) = call_json(
        &app,
        Method::POST,
        "/files/export",
        Some(json!({
            "path": "artifacts/plot.png",
            "max_bytes": 1024,
            "expected_generation": gen_id,
            "expected_workspace_id": ws_id
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(res["size_bytes"], json!(png_bytes.len()));
    assert_eq!(res["generation"], json!(gen_id));
    assert_eq!(res["workspace_id"], json!(ws_id));
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(res["bytes_base64"].as_str().unwrap_or_default())
        .unwrap_or_else(|_| unreachable!());
    assert_eq!(decoded, png_bytes);
}

async fn post_export(
    app: &axum::Router,
    path: &str,
    gen_id: &str,
    ws_id: &str,
) -> (StatusCode, serde_json::Value) {
    call_json(
        app,
        Method::POST,
        "/files/export",
        Some(json!({
            "path": path,
            "max_bytes": 1024,
            "expected_generation": gen_id,
            "expected_workspace_id": ws_id
        })),
    )
    .await
}

#[tokio::test]
async fn export_rejects_unbound_and_stale_boot() {
    let (_dir, app) = new_test_app();
    let gen_id = boot_generation(&app).await;

    let (status, res) = post_export(&app, "a.txt", "", "ws-1").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(res["error"], json!("invalid_input"));

    let (status, res) = post_export(&app, "a.txt", &gen_id, "ws-1").await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(res["error"], json!("workspace_unbound"));
    assert!(res.get("bytes_base64").is_none());

    let ws_a = hydrate_files(&app, json!({ "secret.txt": "workspace-a\n" })).await;
    let (status, res) = post_export(&app, "secret.txt", "boot-stale", &ws_a).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(res["error"], json!("sandbox_generation_changed"));
    assert!(res.get("bytes_base64").is_none());
}

#[tokio::test]
async fn export_rejects_failed_hydrate_rebind_and_reset_on_same_boot() {
    let (_dir, app) = new_test_app();
    let gen_id = boot_generation(&app).await;
    let ws_a = hydrate_files(&app, json!({ "secret.txt": "workspace-a\n" })).await;

    let (reset_before_fail, _) = call_json(&app, Method::POST, "/reset", Some(json!({}))).await;
    assert_eq!(reset_before_fail, StatusCode::OK);

    let (fail_status, fail_res) = call_json(
        &app,
        Method::POST,
        "/hydrate",
        Some(json!({ "bundle_base64": "!!!invalid-base64!!!", "files": {} })),
    )
    .await;
    assert_eq!(fail_status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(fail_res["workspace_id"].is_null());

    let (status, res) = post_export(&app, "secret.txt", &gen_id, &ws_a).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(res["error"], json!("workspace_unbound"));
    assert!(res.get("bytes_base64").is_none());

    let ws_b = hydrate_files(&app, json!({ "secret.txt": "workspace-b\n" })).await;
    assert_ne!(ws_a, ws_b);

    let (status, res) = post_export(&app, "secret.txt", &gen_id, &ws_a).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(res["error"], json!("workspace_mismatch"));
    assert!(res.get("bytes_base64").is_none());

    let (reset_status, _) = call_json(&app, Method::POST, "/reset", Some(json!({}))).await;
    assert_eq!(reset_status, StatusCode::OK);
    let (status, res) = post_export(&app, "secret.txt", &gen_id, &ws_b).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(res["error"], json!("workspace_unbound"));
}

#[tokio::test]
async fn export_rejects_traversal_and_invalid_paths() {
    let (_dir, app) = new_test_app();
    let gen_id = boot_generation(&app).await;
    let ws_id = hydrate_files(&app, json!({ "ok.txt": "hi\n" })).await;
    for bad in ["../etc/passwd", "/etc/passwd", "a/../../b", "a\\b", "", "a/./b"] {
        let (status, res) = call_json(
            &app,
            Method::POST,
            "/files/export",
            Some(json!({
                "path": bad,
                "max_bytes": 1024,
                "expected_generation": gen_id,
                "expected_workspace_id": ws_id
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "path {bad:?}");
        assert_eq!(res["error"], json!("invalid_path"));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn export_rejects_intermediate_and_leaf_symlinks() {
    use std::os::unix::fs::symlink;
    let (dir, app) = new_test_app();
    let gen_id = boot_generation(&app).await;
    let ws_id = hydrate_files(&app, json!({ "ok.txt": "hi\n" })).await;
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap_or_else(|_| unreachable!());
    std::fs::write(outside.join("secret.txt"), "top-secret").unwrap_or_else(|_| unreachable!());

    let ws = dir.path().join("workspace");
    symlink(outside.join("secret.txt"), ws.join("leaf_link")).unwrap_or_else(|_| unreachable!());
    symlink(&outside, ws.join("dir_link")).unwrap_or_else(|_| unreachable!());

    let (status1, res1) = call_json(
        &app,
        Method::POST,
        "/files/export",
        Some(json!({
            "path": "leaf_link",
            "max_bytes": 1024,
            "expected_generation": gen_id,
            "expected_workspace_id": ws_id
        })),
    )
    .await;
    assert_eq!(status1, StatusCode::BAD_REQUEST);
    assert_eq!(res1["error"], json!("invalid_path"));

    let (status2, res2) = call_json(
        &app,
        Method::POST,
        "/files/export",
        Some(json!({
            "path": "dir_link/secret.txt",
            "max_bytes": 1024,
            "expected_generation": gen_id,
            "expected_workspace_id": ws_id
        })),
    )
    .await;
    assert_eq!(status2, StatusCode::BAD_REQUEST);
    assert_eq!(res2["error"], json!("invalid_path"));
}

#[cfg(unix)]
#[tokio::test]
async fn export_rejects_fifo_without_blocking() {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let (dir, app) = new_test_app();
    let gen_id = boot_generation(&app).await;
    let ws_id = hydrate_files(&app, json!({ "ok.txt": "hi\n" })).await;
    let fifo = dir.path().join("workspace").join("pipe.fifo");
    let cpath = CString::new(fifo.as_os_str().as_bytes()).unwrap_or_else(|_| unreachable!());
    let rc = unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) };
    assert_eq!(rc, 0);

    let result = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        call_json(
            &app,
            Method::POST,
            "/files/export",
            Some(json!({
                "path": "pipe.fifo",
                "max_bytes": 1024,
                "expected_generation": gen_id,
                "expected_workspace_id": ws_id
            })),
        ),
    )
    .await
    .unwrap_or_else(|_| unreachable!());
    assert_eq!(result.0, StatusCode::BAD_REQUEST);
    assert_eq!(result.1["error"], json!("invalid_path"));
}

#[tokio::test]
async fn export_rejects_directory_and_payload_too_large() {
    let (dir, app) = new_test_app();
    let gen_id = boot_generation(&app).await;
    let ws_id = hydrate_files(&app, json!({ "ok.txt": "hi\n" })).await;
    let ws = dir.path().join("workspace");
    std::fs::create_dir_all(ws.join("sub")).unwrap_or_else(|_| unreachable!());
    std::fs::write(ws.join("big.bin"), vec![b'a'; 256]).unwrap_or_else(|_| unreachable!());

    let (dir_status, _) = call_json(
        &app,
        Method::POST,
        "/files/export",
        Some(json!({
            "path": "sub",
            "max_bytes": 1024,
            "expected_generation": gen_id,
            "expected_workspace_id": ws_id
        })),
    )
    .await;
    assert_eq!(dir_status, StatusCode::BAD_REQUEST);

    let (big_status, big_res) = call_json(
        &app,
        Method::POST,
        "/files/export",
        Some(json!({
            "path": "big.bin",
            "max_bytes": 64,
            "expected_generation": gen_id,
            "expected_workspace_id": ws_id
        })),
    )
    .await;
    assert_eq!(big_status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(big_res["error"], json!("payload_too_large"));
}
