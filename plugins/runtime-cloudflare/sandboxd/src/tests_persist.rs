use std::fs;
#[cfg(unix)]
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

use crate::router;
use crate::state::AppState;

fn make_app(max_workspace_bytes: Option<usize>) -> (tempfile::TempDir, AppState, axum::Router) {
    let dir = tempfile::tempdir().unwrap_or_else(|_| unreachable!());
    let ws = dir.path().join("workspace");
    let cargo_home = dir.path().join("cargo");
    let persist_dir = dir.path().join("persist");
    let fake_proc = dir.path().join("proc");
    fs::create_dir_all(&ws).unwrap_or_else(|_| unreachable!());
    fs::create_dir_all(&cargo_home).unwrap_or_else(|_| unreachable!());
    fs::create_dir_all(&persist_dir).unwrap_or_else(|_| unreachable!());
    fs::create_dir_all(fake_proc.join(std::process::id().to_string()))
        .unwrap_or_else(|_| unreachable!());
    let mut state = AppState::new(ws, cargo_home, persist_dir).with_proc_dir(fake_proc);
    if let Some(cap) = max_workspace_bytes {
        state = state.with_max_workspace_archive_bytes(cap);
    }
    let app = router(state.clone());
    (dir, state, app)
}

async fn call_json(
    app: &axum::Router,
    method: Method,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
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
    let bytes = to_bytes(resp.into_body(), 8 * 1024 * 1024)
        .await
        .unwrap_or_default();
    let parsed = serde_json::from_slice(&bytes).unwrap_or(Value::String(
        String::from_utf8_lossy(&bytes).into_owned(),
    ));
    (status, parsed)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

struct ExportOut {
    status: StatusCode,
    sha256: Option<String>,
    lease_ms: Option<u64>,
    bytes: Vec<u8>,
}

async fn export_uri(app: &axum::Router, uri: &str) -> ExportOut {
    let req = Request::builder()
        .method(Method::GET)
        .uri(uri)
        .body(Body::empty())
        .unwrap_or_else(|_| unreachable!());
    let resp = app.clone().oneshot(req).await.unwrap_or_else(|_| unreachable!());
    let status = resp.status();
    let sha256 = resp
        .headers()
        .get("x-archive-sha256")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let lease_ms = resp
        .headers()
        .get("x-freeze-lease-ms")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok());
    let len_hdr = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<usize>().ok());
    let bytes = to_bytes(resp.into_body(), 8 * 1024 * 1024)
        .await
        .unwrap_or_default()
        .to_vec();
    if status == StatusCode::OK {
        assert_eq!(len_hdr, Some(bytes.len()));
    }
    ExportOut {
        status,
        sha256,
        lease_ms,
        bytes,
    }
}

async fn export_workspace(app: &axum::Router) -> ExportOut {
    export_uri(app, "/storage/export?scope=workspace").await
}

async fn export_meta(app: &axum::Router) -> ExportOut {
    export_uri(app, "/storage/meta?scope=workspace").await
}

async fn abort_workspace_export(app: &axum::Router) {
    let (status, _) = call_json(app, Method::POST, "/storage/export/abort", None).await;
    assert_eq!(status, StatusCode::OK);
}

async fn post_bytes(app: &axum::Router, uri: &str, content_type: &str, body: Vec<u8>) -> StatusCode {
    let req = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header("content-type", content_type)
        .body(Body::from(body))
        .unwrap_or_else(|_| unreachable!());
    app.clone()
        .oneshot(req)
        .await
        .unwrap_or_else(|_| unreachable!())
        .status()
}

fn seed_roundtrip_workspace(ws: &Path, bin_bytes: &[u8]) {
    fs::write(ws.join("asset.bin"), bin_bytes).unwrap_or_else(|_| unreachable!());
    fs::write(ws.join(".nacho-sandbox-meta.json"), "{\"user\":true}")
        .unwrap_or_else(|_| unreachable!());
    fs::write(ws.join("meta.json"), "{\"user_meta\":1}").unwrap_or_else(|_| unreachable!());
    fs::create_dir_all(ws.join("workspace")).unwrap_or_else(|_| unreachable!());
    fs::write(ws.join("workspace/nested.txt"), "inside-user-workspace-dir")
        .unwrap_or_else(|_| unreachable!());
    let script_path = ws.join("run.sh");
    fs::write(&script_path, "#!/bin/sh\necho ok\n").unwrap_or_else(|_| unreachable!());
    #[cfg(unix)]
    {
        fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755))
            .unwrap_or_else(|_| unreachable!());
        symlink("./asset.bin", ws.join("rel_link")).unwrap_or_else(|_| unreachable!());
        symlink(".", ws.join("dot_link")).unwrap_or_else(|_| unreachable!());
    }
    fs::create_dir_all(ws.join("target/debug")).unwrap_or_else(|_| unreachable!());
    fs::write(ws.join("target/debug/root.bin"), b"exclude-root")
        .unwrap_or_else(|_| unreachable!());
    fs::create_dir_all(ws.join("crates/sub/target/debug")).unwrap_or_else(|_| unreachable!());
    fs::write(ws.join("crates/sub/target/debug/sub.bin"), b"exclude-sub")
        .unwrap_or_else(|_| unreachable!());
    fs::create_dir_all(ws.join("node_modules/pkg")).unwrap_or_else(|_| unreachable!());
    fs::write(ws.join("node_modules/pkg/index.js"), "module.exports = 1;")
        .unwrap_or_else(|_| unreachable!());
}

fn assert_restored_workspace(ws: &Path, bin_bytes: &[u8]) {
    assert_eq!(fs::read(ws.join("asset.bin")).unwrap_or_default(), bin_bytes);
    assert_eq!(
        fs::read_to_string(ws.join(".nacho-sandbox-meta.json")).unwrap_or_default(),
        "{\"user\":true}"
    );
    assert_eq!(
        fs::read_to_string(ws.join("meta.json")).unwrap_or_default(),
        "{\"user_meta\":1}"
    );
    assert_eq!(
        fs::read_to_string(ws.join("workspace/nested.txt")).unwrap_or_default(),
        "inside-user-workspace-dir"
    );
    assert_eq!(
        fs::read_to_string(ws.join("src/target/keep.rs")).unwrap_or_default(),
        "pub const KEEP: u32 = 42;\n"
    );
    #[cfg(unix)]
    {
        let mode = fs::metadata(ws.join("run.sh"))
            .unwrap_or_else(|_| unreachable!())
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o755);
        assert_eq!(
            fs::read_link(ws.join("rel_link")).unwrap_or_else(|_| unreachable!()),
            PathBuf::from("./asset.bin")
        );
        assert_eq!(
            fs::read_link(ws.join("dot_link")).unwrap_or_else(|_| unreachable!()),
            PathBuf::from(".")
        );
    }
    assert!(!ws.join("target").exists());
    assert!(!ws.join("crates/sub/target").exists());
    assert!(!ws.join("node_modules").exists());
}

#[tokio::test]
async fn verbatim_workspace_roundtrip_preserves_git_binary_modes_symlinks_and_excludes_caches() {
    let (dir1, state1, app1) = make_app(None);
    let hydrate_body = json!({
        "files": {
            "Cargo.toml": "[workspace]\nmembers = [\"crates/sub\"]\n",
            "src/target/keep.rs": "pub const KEEP: u32 = 42;\n",
            "crates/sub/Cargo.toml": "[package]\nname = \"sub\"\nversion = \"0.1.0\"\n"
        }
    });
    assert_eq!(call_json(&app1, Method::POST, "/hydrate", Some(hydrate_body)).await.0, StatusCode::OK);
    let bin_bytes: Vec<u8> = vec![0x00, 0x01, 0xff, 0xfe, 0x7f, 0x80, 0x42];
    seed_roundtrip_workspace(&dir1.path().join("workspace"), &bin_bytes);

    let commit_cmd = json!({
        "command": "git add asset.bin run.sh .nacho-sandbox-meta.json && git commit -q -m 'container-only commit'"
    });
    assert_eq!(call_json(&app1, Method::POST, "/exec", Some(commit_cmd)).await.1["exit_code"], json!(0));
    assert_eq!(
        export_uri(&app1, "/storage/export?scope=workspace&expected_generation=wrong").await.status,
        StatusCode::CONFLICT
    );

    let uri = format!("/storage/export?scope=workspace&expected_generation={}", state1.generation);
    let out = export_uri(&app1, &uri).await;
    assert_eq!(out.status, StatusCode::OK);
    assert_eq!(out.sha256.as_deref(), Some(sha256_hex(&out.bytes).as_str()));
    assert!(out.lease_ms.is_some_and(|ms| ms > 0));
    let meta = export_meta(&app1).await;
    assert_eq!(meta.status, StatusCode::OK);
    assert_eq!(meta.sha256.as_deref(), Some(sha256_hex(&meta.bytes).as_str()));

    let (dir2, _state2, app2) = make_app(None);
    assert_eq!(post_bytes(&app2, "/storage/import?scope=workspace", "application/zstd", out.bytes).await, StatusCode::OK);
    assert_eq!(post_bytes(&app2, "/storage/meta?scope=workspace", "application/json", meta.bytes).await, StatusCode::OK);
    let (_, health2) = call_json(&app2, Method::GET, "/health", None).await;
    assert_eq!(health2["hydrated"], json!(true));
    assert_restored_workspace(&dir2.path().join("workspace"), &bin_bytes);
    let (_, log_res) = call_json(&app2, Method::POST, "/exec", Some(json!({ "command": "git log -1 --pretty=%s" }))).await;
    assert_eq!(log_res["stdout"].as_str().unwrap_or_default().trim(), "container-only commit");
}

#[tokio::test]
async fn sidecar_meta_handles_large_repo_and_empty_tree_deletions() {
    let (dir1, state1, app1) = make_app(None);
    let ws1 = dir1.path().join("workspace");
    fs::create_dir_all(ws1.join("pkg")).unwrap_or_else(|_| unreachable!());
    for i in 0..850 {
        fs::write(ws1.join(format!("pkg/module_file_{i:04}.rs")), format!("pub const N: usize = {i};\n"))
            .unwrap_or_else(|_| unreachable!());
    }
    state1.mark_hydrated().await;
    fs::remove_file(ws1.join("pkg/module_file_0000.rs")).unwrap_or_else(|_| unreachable!());

    let out = export_workspace(&app1).await;
    assert_eq!(out.status, StatusCode::OK);
    let meta = export_meta(&app1).await;
    assert_eq!(meta.status, StatusCode::OK);
    assert!(meta.bytes.len() > 30_000);
    abort_workspace_export(&app1).await;

    let (_dir2, _state2, app2) = make_app(None);
    assert_eq!(post_bytes(&app2, "/storage/import?scope=workspace", "application/zstd", out.bytes).await, StatusCode::OK);
    assert_eq!(post_bytes(&app2, "/storage/meta?scope=workspace", "application/json", b"bad".to_vec()).await, StatusCode::BAD_REQUEST);
    assert_eq!(post_bytes(&app2, "/storage/meta?scope=workspace", "application/json", meta.bytes).await, StatusCode::OK);
    let (_, changes) = call_json(&app2, Method::GET, "/changes", None).await;
    assert_eq!(changes["deleted_files"], json!(["pkg/module_file_0000.rs"]));

    fs::remove_dir_all(ws1.join("pkg")).unwrap_or_else(|_| unreachable!());
    let empty_out = export_workspace(&app1).await;
    assert_eq!(empty_out.status, StatusCode::NO_CONTENT);
    assert!(empty_out.lease_ms.is_some());
    let empty_meta = export_meta(&app1).await;
    assert_eq!(empty_meta.status, StatusCode::OK);

    let (_dir3, _state3, app3) = make_app(None);
    assert_eq!(post_bytes(&app3, "/storage/import?scope=workspace&empty=1", "application/octet-stream", Vec::new()).await, StatusCode::OK);
    assert_eq!(post_bytes(&app3, "/storage/meta?scope=workspace", "application/json", empty_meta.bytes).await, StatusCode::OK);
    let (_, empty_changes) = call_json(&app3, Method::GET, "/changes", None).await;
    let deleted = empty_changes["deleted_files"].as_array().cloned().unwrap_or_default();
    assert_eq!(deleted.len(), 850);
}

#[tokio::test]
async fn workspace_export_and_import_enforce_size_cap_413() {
    let (dir, _state, app) = make_app(Some(512));
    let ws = dir.path().join("workspace");
    let mut noise = vec![0_u8; 32 * 1024];
    let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
    for byte in &mut noise {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        *byte = (seed >> 33) as u8;
    }
    fs::write(ws.join("random.bin"), &noise).unwrap_or_else(|_| unreachable!());

    assert_eq!(export_workspace(&app).await.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        post_bytes(&app, "/storage/import?scope=workspace", "application/zstd", vec![0_u8; 1024]).await,
        StatusCode::PAYLOAD_TOO_LARGE
    );
}

#[tokio::test]
async fn freeze_lease_holds_past_eof_and_lifts_on_abort_or_expiry() {
    let dir = tempfile::tempdir().unwrap_or_else(|_| unreachable!());
    let ws = dir.path().join("workspace");
    let cargo_home = dir.path().join("cargo");
    let persist_dir = dir.path().join("persist");
    let fake_proc = dir.path().join("proc");
    fs::create_dir_all(&ws).unwrap_or_else(|_| unreachable!());
    fs::create_dir_all(&cargo_home).unwrap_or_else(|_| unreachable!());
    fs::create_dir_all(&persist_dir).unwrap_or_else(|_| unreachable!());
    fs::create_dir_all(fake_proc.join(std::process::id().to_string()))
        .unwrap_or_else(|_| unreachable!());
    let state = AppState::new(ws, cargo_home, persist_dir)
        .with_proc_dir(fake_proc)
        .with_freeze_lease(Duration::from_millis(120));
    let app = router(state);

    let _ = call_json(&app, Method::POST, "/hydrate", Some(json!({ "files": { "a.txt": "init" } }))).await;
    assert_eq!(export_workspace(&app).await.status, StatusCode::OK);
    assert_eq!(call_json(&app, Method::POST, "/exec", Some(json!({ "command": "echo no" }))).await.0, StatusCode::CONFLICT);

    abort_workspace_export(&app).await;
    assert_eq!(call_json(&app, Method::POST, "/exec", Some(json!({ "command": "echo ok" }))).await.0, StatusCode::OK);

    assert_eq!(export_workspace(&app).await.status, StatusCode::OK);
    tokio::time::sleep(Duration::from_millis(160)).await;
    assert_eq!(call_json(&app, Method::POST, "/exec", Some(json!({ "command": "echo lifted" }))).await.0, StatusCode::OK);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn unconditional_proc_quiescence_rejects_any_other_pid_unreadable_proc_and_disconnected_sse() {
    let (dir, state, app) = make_app(None);
    let _ = state.mark_hydrated().await;
    let fake_proc = dir.path().join("proc");
    fs::create_dir_all(fake_proc.join("99999")).unwrap_or_else(|_| unreachable!());
    fs::write(fake_proc.join("99999/stat"), "99999 (daemon) Z 1 99999 99999 0 -1\n")
        .unwrap_or_else(|_| unreachable!());
    assert_eq!(export_workspace(&app).await.status, StatusCode::CONFLICT);

    fs::remove_dir_all(fake_proc.join("99999")).unwrap_or_else(|_| unreachable!());
    assert_eq!(export_workspace(&app).await.status, StatusCode::NO_CONTENT);
    abort_workspace_export(&app).await;

    let sse_req = Request::builder()
        .method(Method::POST)
        .uri("/exec/stream")
        .header("content-type", "application/json")
        .body(Body::from(json!({ "command": "sleep 0.4; echo done" }).to_string()))
        .unwrap_or_else(|_| unreachable!());
    let sse_resp = app.clone().oneshot(sse_req).await.unwrap_or_else(|_| unreachable!());
    assert_eq!(sse_resp.status(), StatusCode::OK);
    drop(sse_resp);
    assert_eq!(export_workspace(&app).await.status, StatusCode::CONFLICT);
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(export_workspace(&app).await.status, StatusCode::NO_CONTENT);

    let empty_proc = dir.path().join("empty_proc");
    fs::create_dir_all(&empty_proc).unwrap_or_else(|_| unreachable!());
    let empty_proc_state = AppState::new(
        dir.path().join("workspace"),
        dir.path().join("cargo"),
        dir.path().join("persist"),
    )
    .with_proc_dir(empty_proc);
    assert_eq!(export_workspace(&router(empty_proc_state)).await.status, StatusCode::CONFLICT);

    let bad_state = AppState::new(
        dir.path().join("workspace"),
        dir.path().join("cargo"),
        dir.path().join("persist"),
    )
    .with_proc_dir(PathBuf::from("/nonexistent-proc-dir"));
    let bad_app = router(bad_state);
    assert_eq!(export_workspace(&bad_app).await.status, StatusCode::CONFLICT);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn proc_quiescence_allows_pid_one_and_self_only() {
    let (dir, _state, app) = make_app(None);
    let fake_proc = dir.path().join("proc");
    fs::create_dir_all(fake_proc.join("1")).unwrap_or_else(|_| unreachable!());
    fs::write(fake_proc.join("1/stat"), "1 (tini) S 0 1 1 0 -1\n")
        .unwrap_or_else(|_| unreachable!());
    assert_eq!(export_workspace(&app).await.status, StatusCode::NO_CONTENT);
    abort_workspace_export(&app).await;

    fs::create_dir_all(fake_proc.join("42424")).unwrap_or_else(|_| unreachable!());
    fs::write(fake_proc.join("42424/stat"), "42424 (orphan) Z 1 42424 42424 0 -1\n")
        .unwrap_or_else(|_| unreachable!());
    assert_eq!(export_workspace(&app).await.status, StatusCode::CONFLICT);

    fs::remove_dir_all(fake_proc.join("42424")).unwrap_or_else(|_| unreachable!());
    assert_eq!(export_workspace(&app).await.status, StatusCode::NO_CONTENT);
    abort_workspace_export(&app).await;

    fs::create_dir_all(fake_proc.join("42425")).unwrap_or_else(|_| unreachable!());
    fs::write(fake_proc.join("42425/stat"), "42425 (sleep) S 1 42425 42425 0 -1\n")
        .unwrap_or_else(|_| unreachable!());
    assert_eq!(export_workspace(&app).await.status, StatusCode::CONFLICT);

    let pid_one_only = dir.path().join("proc_pid1_only");
    fs::create_dir_all(pid_one_only.join("1")).unwrap_or_else(|_| unreachable!());
    let pid_one_only_state = AppState::new(
        dir.path().join("workspace"),
        dir.path().join("cargo"),
        dir.path().join("persist"),
    )
    .with_proc_dir(pid_one_only);
    assert_eq!(
        export_workspace(&router(pid_one_only_state)).await.status,
        StatusCode::CONFLICT
    );
}

#[cfg(unix)]
#[tokio::test]
async fn unreadable_workspace_returns_500_never_204() {
    let (dir, _state, app) = make_app(None);
    let ws = dir.path().join("workspace");
    fs::set_permissions(&ws, fs::Permissions::from_mode(0o000))
        .unwrap_or_else(|_| unreachable!());
    let out = export_workspace(&app).await;
    fs::set_permissions(&ws, fs::Permissions::from_mode(0o755))
        .unwrap_or_else(|_| unreachable!());
    assert_eq!(out.status, StatusCode::INTERNAL_SERVER_ERROR);
}

#[cfg(unix)]
async fn spawn_persist_server() -> (
    tempfile::TempDir,
    std::net::SocketAddr,
    String,
    axum::Router,
    tokio::task::JoinHandle<()>,
) {
    let (dir, state, app) = make_app(None);
    let generation = state.generation.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap_or_else(|_| unreachable!());
    let addr = listener.local_addr().unwrap_or_else(|_| unreachable!());
    let serve_app = app.clone();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_app).await;
    });
    (dir, addr, generation, app, handle)
}

#[cfg(unix)]
fn build_ws_req(
    addr: std::net::SocketAddr,
    gen_id: &str,
) -> tokio_tungstenite::tungstenite::http::Request<()> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut req = format!("ws://{addr}/exec/ws")
        .into_client_request()
        .unwrap_or_else(|_| unreachable!());
    req.headers_mut().insert(
        "x-nacho-expected-generation",
        gen_id.parse().unwrap_or_else(|_| unreachable!()),
    );
    req
}

#[cfg(unix)]
async fn wait_for_export_freeze(app: &axum::Router) {
    for _ in 0..20 {
        if export_workspace(app).await.status == StatusCode::NO_CONTENT {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    unreachable!("workspace export never became quiescent after WS run exited");
}

#[cfg(unix)]
#[tokio::test]
async fn ws_exec_blocks_workspace_export_and_freeze_rejects_ws_exec() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::connect_async;
    use tokio_tungstenite::tungstenite::{Error as WsError, Message as WsMsg};

    let (_dir, addr, gen_id, app, server) = spawn_persist_server().await;
    assert_eq!(
        call_json(&app, Method::POST, "/hydrate", Some(json!({ "files": {} }))).await.0,
        StatusCode::OK
    );
    let (mut ws, _) = connect_async(build_ws_req(addr, &gen_id))
        .await
        .unwrap_or_else(|_| unreachable!());
    ws.send(WsMsg::Text(json!({ "command": "echo READY; sleep 5", "cwd": "." }).to_string().into()))
        .await
        .unwrap_or_else(|_| unreachable!());
    while let Some(Ok(frame)) = ws.next().await {
        if let WsMsg::Text(text) = frame && text.contains("READY") {
            break;
        }
    }

    assert_eq!(export_workspace(&app).await.status, StatusCode::CONFLICT);

    ws.send(WsMsg::Text(json!({ "type": "cancel" }).to_string().into()))
        .await
        .unwrap_or_else(|_| unreachable!());
    while let Some(Ok(frame)) = ws.next().await {
        if matches!(frame, WsMsg::Close(_)) {
            break;
        }
    }
    drop(ws);

    wait_for_export_freeze(&app).await;

    let err = connect_async(build_ws_req(addr, &gen_id))
        .await
        .err()
        .unwrap_or_else(|| unreachable!());
    let WsError::Http(resp) = err else {
        unreachable!("expected HTTP 409 rejection while frozen");
    };
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    let body = String::from_utf8_lossy(resp.body().as_deref().unwrap_or_default()).into_owned();
    assert!(body.contains("container_busy"), "unexpected body: {body}");

    abort_workspace_export(&app).await;
    let (mut ws2, _) = connect_async(build_ws_req(addr, &gen_id))
        .await
        .unwrap_or_else(|_| unreachable!());
    let _ = ws2.close(None).await;
    server.abort();
}

#[cfg(target_os = "linux")]
#[path = "tests_import.rs"]
mod tests_import;
