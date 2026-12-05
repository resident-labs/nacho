use axum::http::{Method, StatusCode};
use base64::Engine as _;
use serde_json::{Value, json};

use super::{call_json, new_test_app};

#[tokio::test]
async fn export_roundtrips_binary_png_bytes() {
    let (dir, app) = new_test_app();
    let png_bytes: Vec<u8> = vec![
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0xFF, 0x00, 0xFE, 0x80, 0x01, 0x02,
    ];
    let sub = dir.path().join("workspace").join("assets");
    std::fs::create_dir_all(&sub).unwrap_or_else(|_| unreachable!());
    std::fs::write(sub.join("shot.png"), &png_bytes).unwrap_or_else(|_| unreachable!());

    let (status, res) = call_json(
        &app,
        Method::POST,
        "/files/export",
        Some(json!({ "path": "assets/shot.png", "max_bytes": 1024 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(res["size_bytes"], json!(png_bytes.len()));
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(res["bytes_base64"].as_str().unwrap_or_default())
        .unwrap_or_else(|_| unreachable!());
    assert_eq!(decoded, png_bytes);
}

#[tokio::test]
async fn export_rejects_traversal_and_invalid_paths() {
    let (_dir, app) = new_test_app();
    for bad in [
        "",
        "/etc/passwd",
        "../secret",
        "a/../b",
        "a//b",
        "a/",
        "./a",
        "a\\b",
        "bad\npath",
    ] {
        let (status, res) = call_json(
            &app,
            Method::POST,
            "/files/export",
            Some(json!({ "path": bad, "max_bytes": 1024 })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "path={bad:?}");
        assert_eq!(res["error"], json!("invalid_path"), "path={bad:?}");
    }
}

#[tokio::test]
async fn export_rejects_directory_and_payload_too_large() {
    let (dir, app) = new_test_app();
    let ws = dir.path().join("workspace");
    std::fs::create_dir_all(ws.join("subdir")).unwrap_or_else(|_| unreachable!());
    std::fs::write(ws.join("big.bin"), vec![0xAB_u8; 64]).unwrap_or_else(|_| unreachable!());

    let (dir_status, dir_res) = call_json(
        &app,
        Method::POST,
        "/files/export",
        Some(json!({ "path": "subdir", "max_bytes": 1024 })),
    )
    .await;
    assert_eq!(dir_status, StatusCode::BAD_REQUEST);
    assert_eq!(dir_res["error"], json!("invalid_path"));

    let (big_status, big_res) = call_json(
        &app,
        Method::POST,
        "/files/export",
        Some(json!({ "path": "big.bin", "max_bytes": 32 })),
    )
    .await;
    assert_eq!(big_status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(big_res["error"], json!("payload_too_large"));
}

#[cfg(unix)]
#[tokio::test]
async fn export_rejects_intermediate_and_leaf_symlinks() {
    use std::os::unix::fs::symlink;
    let (dir, app) = new_test_app();
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap_or_else(|_| unreachable!());
    std::fs::write(outside.join("secret.txt"), "top-secret").unwrap_or_else(|_| unreachable!());
    let ws = dir.path().join("workspace");
    symlink(&outside, ws.join("escape_dir")).unwrap_or_else(|_| unreachable!());
    symlink(outside.join("secret.txt"), ws.join("leaf_link.txt"))
        .unwrap_or_else(|_| unreachable!());

    let (inter_status, inter_res) = call_json(
        &app,
        Method::POST,
        "/files/export",
        Some(json!({ "path": "escape_dir/secret.txt", "max_bytes": 1024 })),
    )
    .await;
    assert_eq!(inter_status, StatusCode::BAD_REQUEST);
    assert_eq!(inter_res["error"], json!("invalid_path"));

    let (leaf_status, leaf_res) = call_json(
        &app,
        Method::POST,
        "/files/export",
        Some(json!({ "path": "leaf_link.txt", "max_bytes": 1024 })),
    )
    .await;
    assert_eq!(leaf_status, StatusCode::BAD_REQUEST);
    assert_eq!(leaf_res["error"], json!("invalid_path"));
}

#[cfg(unix)]
#[tokio::test]
async fn export_rejects_fifo_without_blocking() {
    let (dir, app) = new_test_app();
    let fifo_path = dir.path().join("workspace").join("pipe.fifo");
    let cpath = std::ffi::CString::new(fifo_path.to_string_lossy().as_bytes())
        .unwrap_or_else(|_| unreachable!());
    let rc = unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) };
    assert_eq!(rc, 0);

    let (status, res): (StatusCode, Value) = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        call_json(
            &app,
            Method::POST,
            "/files/export",
            Some(json!({ "path": "pipe.fifo", "max_bytes": 1024 })),
        ),
    )
    .await
    .unwrap_or_else(|_| unreachable!());
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(res["error"], json!("invalid_path"));
}
