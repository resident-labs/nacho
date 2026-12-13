use super::*;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;

const FILE: &str = ".attachments/att_1/犬 notes.bin";

async fn import(
    app: &axum::Router,
    generation: &str,
    workspace: &str,
    path: &str,
    data: &[u8],
) -> (StatusCode, Value) {
    let request = Request::post("/files/import")
        .header("content-type", "application/octet-stream")
        .header("x-nacho-expected-generation", generation)
        .header("x-nacho-expected-workspace-id", workspace)
        .header("x-nacho-file-path", URL_SAFE_NO_PAD.encode(path))
        .header("x-nacho-file-size", data.len())
        .body(Body::from(data.to_vec()))
        .unwrap_or_else(|_| unreachable!());
    let response = app
        .clone()
        .oneshot(request)
        .await
        .unwrap_or_else(|_| unreachable!());
    let status = response.status();
    let body = to_bytes(response.into_body(), 4096)
        .await
        .unwrap_or_default();
    (status, serde_json::from_slice(&body).unwrap_or_default())
}

#[tokio::test]
async fn binary_replay_survives_workspace_restore_but_never_overwrites_edits() {
    let (_dir, state, app) = make_app(None);
    let ws = state.mark_hydrated().await;
    let bytes = b"a\x00\xff";
    let put = || import(&app, &state.generation, &ws, FILE, bytes);
    let (a, b) = tokio::join!(put(), put());
    assert_eq!((a.0, b.0), (StatusCode::OK, StatusCode::OK));
    assert_ne!(a.1["created"], b.1["created"]);
    assert_eq!(a.1["size_bytes"], 3);
    assert_eq!(a.1["path"], FILE);
    let archive = export_workspace(&app).await;
    let meta = export_meta(&app).await;
    assert_eq!(put().await.1["error"], "container_busy");
    let (_dir2, other, restored) = make_app(None);
    assert_eq!(
        post_bytes(
            &restored,
            "/storage/import?scope=workspace",
            "application/zstd",
            archive.bytes
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(
        post_bytes(
            &restored,
            "/storage/meta?scope=workspace",
            "application/json",
            meta.bytes
        )
        .await,
        StatusCode::OK
    );
    let ws2 = other.workspace_id().await.unwrap_or_default();
    assert_ne!(ws, ws2);
    let target = other.workspace_dir.join(FILE);
    assert_eq!(fs::read(&target).unwrap_or_default(), bytes);
    let replay = || import(&restored, &other.generation, &ws2, FILE, bytes);
    assert_eq!(replay().await.1["created"], false);
    fs::write(&target, b"new").unwrap_or_else(|_| unreachable!());
    let (status, error) = replay().await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error["error"], "attachment_conflict");
    assert_eq!(fs::read(target).unwrap_or_default(), b"new");
}

#[tokio::test]
async fn rejects_wrong_identity_invalid_names_and_symlinks_without_writes() {
    let (dir, state, app) = make_app(None);
    let ws = state.mark_hydrated().await;
    let boot = &state.generation;
    for (generation, workspace, code) in [
        ("", ws.as_str(), "invalid_input"),
        ("old", ws.as_str(), "sandbox_generation_changed"),
        (boot.as_str(), "stale", "workspace_mismatch"),
    ] {
        assert_eq!(
            import(&app, generation, workspace, FILE, b"x").await.1["error"],
            code
        );
    }
    for bad in [
        "/tmp/a",
        "repo/att_1/file",
        ".attachments/../file",
        ".attachments/a/b/c",
        ".attachments/a/.",
        ".attachments/bad id/a",
        ".attachments/a/b\\c",
    ] {
        assert_eq!(
            import(&app, boot, &ws, bad, b"x").await.1["error"],
            "invalid_path"
        );
    }
    assert!(!state.workspace_dir.join(".attachments").exists());
    let outside = dir.path().join("outside");
    fs::create_dir(&outside).unwrap_or_else(|_| unreachable!());
    for segment in [".attachments", ".attachments/att_1", FILE] {
        let path = state.workspace_dir.join(segment);
        symlink(&outside, &path).unwrap_or_else(|_| unreachable!());
        assert!(!import(&app, boot, &ws, FILE, b"x").await.0.is_success());
        fs::remove_file(&path).unwrap_or_else(|_| unreachable!());
        fs::create_dir(path).unwrap_or_else(|_| unreachable!());
    }
    assert_eq!(
        fs::read_dir(outside)
            .unwrap_or_else(|_| unreachable!())
            .count(),
        0
    );
}

#[tokio::test]
async fn accepts_empty_and_ten_mib_but_rejects_one_more_byte() {
    let (_dir, state, app) = make_app(None);
    let ws = state.mark_hydrated().await;
    let boot = &state.generation;
    let mut bytes = vec![0xff; 10 * 1024 * 1024 + 1];
    assert_eq!(
        import(&app, boot, &ws, FILE, &bytes).await.0,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    bytes.pop();
    assert_eq!(
        import(&app, boot, &ws, FILE, &bytes).await.0,
        StatusCode::OK
    );
    assert_eq!(
        fs::read(state.workspace_dir.join(FILE)).unwrap_or_default(),
        bytes
    );
    assert_eq!(
        import(&app, boot, &ws, ".attachments/att_2/empty", &[])
            .await
            .0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn first_read_sees_import_but_workspace_delta_does_not() {
    let (_dir, state, app) = make_app(None);
    let ws = state.mark_hydrated().await;
    let path = ".attachments/att_1/note.txt";
    assert_eq!(
        import(&app, &state.generation, &ws, path, b"notes").await.0,
        StatusCode::OK
    );
    let (_, file) = call_json(
        &app,
        Method::POST,
        "/files/read",
        Some(json!({"path": path})),
    )
    .await;
    assert_eq!(file["content"], "notes");
    let (_, delta) = call_json(&app, Method::GET, "/changes", None).await;
    assert_eq!(delta["files"], json!({}));
    assert!(!delta.to_string().contains(".attachments"));
}
