use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::json;

use super::tests_hydrate_repo::{spawn_http_server, test_config};
use crate::import_file::{ImportFileReq, import_file_direct};

fn request() -> ImportFileReq {
    ImportFileReq {
        session_id: "sess-1".to_owned(),
        path: ".attachments/att_7/話 notes.bin".to_owned(),
        bytes: vec![0, 0xff, 1, 2],
        expected_generation: "boot-1".to_owned(),
        expected_workspace_id: "ws-1".to_owned(),
    }
}

#[tokio::test(flavor = "current_thread")]
async fn posts_raw_bytes_and_checks_each_receipt_field() {
    let req = request();
    let good = json!({"path": req.path, "size_bytes": 4, "generation": "boot-1", "workspace_id": "ws-1", "created": true});
    let mut responses = vec![(200, good.to_string())];
    for key in ["generation", "workspace_id", "path", "size_bytes"] {
        let mut bad = good.clone();
        bad[key] = if key == "size_bytes" {
            json!(3)
        } else {
            json!("wrong")
        };
        responses.push((200, bad.to_string()));
    }
    responses.push((307, String::new()));
    responses.push((200, "x".repeat(65537)));
    responses.push((409, json!({"error": "attachment_conflict"}).to_string()));
    responses.push((502, "private content".repeat(65536)));
    let (addr, seen, server) = spawn_http_server(responses).await;
    let cfg = test_config(addr);
    assert!(import_file_direct(&cfg, &req).await.unwrap().created);
    for code in [
        "sandbox_generation_changed",
        "workspace_mismatch",
        "cloudflare_decode",
        "cloudflare_decode",
        "cloudflare_http",
        "payload_too_large",
        "attachment_conflict",
    ] {
        assert_eq!(import_file_direct(&cfg, &req).await.unwrap_err().code, code);
    }
    let err = import_file_direct(&cfg, &req).await.unwrap_err();
    assert_eq!(err.code, "cloudflare_http");
    assert!(!err.message.contains("private content"));
    server.await.unwrap();
    let seen = seen.lock().unwrap();
    let wire = &seen[0];
    let headers = String::from_utf8_lossy(&wire[..wire.len() - 4]);
    assert!(headers.starts_with("POST /compute/sessions/sess-1/files/import "));
    assert!(headers.contains("authorization: Bearer tok-123"));
    assert!(headers.contains("x-nacho-expected-generation: boot-1"));
    assert!(headers.contains("x-nacho-expected-workspace-id: ws-1"));
    assert!(headers.contains("x-nacho-file-size: 4"));
    assert!(headers.contains(&format!(
        "x-nacho-file-path: {}",
        URL_SAFE_NO_PAD.encode(req.path)
    )));
    assert!(wire.ends_with(&req.bytes));
}

#[tokio::test(flavor = "current_thread")]
async fn rejects_invalid_imports_before_http() {
    let cfg = test_config("127.0.0.1:9".parse().unwrap());
    for bad in [
        ".attachments/../file",
        "checkout/att_1/file",
        ".attachments/att_1/dir/f",
        "a",
    ] {
        let req = ImportFileReq {
            path: bad.to_owned(),
            ..request()
        };
        assert_eq!(
            import_file_direct(&cfg, &req).await.unwrap_err().code,
            "invalid_path"
        );
    }
    let req = ImportFileReq {
        bytes: vec![0; 10 * 1024 * 1024 + 1],
        ..request()
    };
    assert_eq!(
        import_file_direct(&cfg, &req).await.unwrap_err().code,
        "payload_too_large"
    );
}
