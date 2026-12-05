use axum::http::{Method, StatusCode};
use base64::Engine as _;
use serde_json::json;

use super::{call_json, git_ok, new_test_app};
use crate::hydrate::unique_temp_path;

fn create_bundle_b64(repo: &std::path::Path, rev: &str) -> String {
    let bundle_file = unique_temp_path("test-bundle", "bundle");
    let bundle_str = bundle_file.to_string_lossy().into_owned();
    git_ok(repo, &["bundle", "create", &bundle_str, rev]);
    let bytes = std::fs::read(&bundle_file).unwrap_or_else(|_| unreachable!());
    let _ = std::fs::remove_file(&bundle_file);
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

#[test]
fn unique_temp_paths_are_distinct() {
    let first = unique_temp_path("nacho-hydrate-bundle", "bundle");
    let second = unique_temp_path("nacho-hydrate-bundle", "bundle");
    assert_ne!(first, second);
}

#[tokio::test]
async fn hydrate_supports_target_path_and_git_identity() {
    let origin = tempfile::tempdir().unwrap_or_else(|_| unreachable!());
    git_ok(origin.path(), &["init", "-b", "main"]);
    git_ok(origin.path(), &["config", "user.name", "Origin"]);
    git_ok(origin.path(), &["config", "user.email", "origin@local"]);
    std::fs::write(origin.path().join("README.md"), "hello\n").unwrap_or_else(|_| unreachable!());
    git_ok(origin.path(), &["add", "."]);
    git_ok(origin.path(), &["commit", "-m", "init"]);
    let bundle_b64 = create_bundle_b64(origin.path(), "refs/heads/main");

    let (dir, app) = new_test_app();
    let (bad_status, _) = call_json(
        &app,
        Method::POST,
        "/hydrate",
        Some(json!({ "target_path": "../escape", "bundle_base64": bundle_b64 })),
    )
    .await;
    assert_eq!(bad_status, StatusCode::BAD_REQUEST);

    let (status, res) = call_json(
        &app,
        Method::POST,
        "/hydrate",
        Some(json!({
            "target_path": "repos/demo",
            "branch": "main",
            "bundle_base64": bundle_b64,
            "git_identity": { "name": "Aria", "email": "aria@example.com" }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(res["ok"], json!(true));
    let target = dir.path().join("workspace").join("repos").join("demo");
    assert_eq!(
        std::fs::read_to_string(target.join("README.md")).unwrap_or_default(),
        "hello\n"
    );
    assert_eq!(git_ok(&target, &["config", "user.name"]), "Aria");
    assert_eq!(git_ok(&target, &["config", "user.email"]), "aria@example.com");
}

#[tokio::test]
async fn hydrate_fetch_mode_updates_origin_refs_without_touching_dirty_files() {
    let origin = tempfile::tempdir().unwrap_or_else(|_| unreachable!());
    git_ok(origin.path(), &["init", "-b", "main"]);
    git_ok(origin.path(), &["config", "user.name", "Origin"]);
    git_ok(origin.path(), &["config", "user.email", "origin@local"]);
    std::fs::write(origin.path().join("app.txt"), "v1\n").unwrap_or_else(|_| unreachable!());
    git_ok(origin.path(), &["add", "."]);
    git_ok(origin.path(), &["commit", "-m", "v1"]);
    let sha1 = git_ok(origin.path(), &["rev-parse", "HEAD"]);
    let bundle1 = create_bundle_b64(origin.path(), "refs/heads/main");

    let (dir, app) = new_test_app();
    let (status, _) = call_json(
        &app,
        Method::POST,
        "/hydrate",
        Some(json!({ "branch": "main", "bundle_base64": bundle1 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let ws = dir.path().join("workspace");
    std::fs::write(ws.join("app.txt"), "local-dirty\n").unwrap_or_else(|_| unreachable!());
    std::fs::write(ws.join("scratch.txt"), "keep-me\n").unwrap_or_else(|_| unreachable!());

    std::fs::write(origin.path().join("app.txt"), "v2\n").unwrap_or_else(|_| unreachable!());
    git_ok(origin.path(), &["add", "."]);
    git_ok(origin.path(), &["commit", "-m", "v2"]);
    let sha2 = git_ok(origin.path(), &["rev-parse", "HEAD"]);
    let bundle2 = create_bundle_b64(origin.path(), "refs/heads/main");

    let (fetch_status, fetch_res) = call_json(
        &app,
        Method::POST,
        "/hydrate",
        Some(json!({
            "mode": "fetch",
            "branch": "main",
            "bundle_base64": bundle2
        })),
    )
    .await;
    assert_eq!(fetch_status, StatusCode::OK);
    assert_eq!(fetch_res["ok"], json!(true));
    assert_eq!(git_ok(&ws, &["rev-parse", "HEAD"]), sha1);
    assert_eq!(git_ok(&ws, &["rev-parse", "refs/remotes/origin/main"]), sha2);
    assert_eq!(
        std::fs::read_to_string(ws.join("app.txt")).unwrap_or_default(),
        "local-dirty\n"
    );
    assert_eq!(
        std::fs::read_to_string(ws.join("scratch.txt")).unwrap_or_default(),
        "keep-me\n"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn hydrate_rejects_symlink_in_target_path() {
    use std::os::unix::fs::symlink;
    let (dir, app) = new_test_app();
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap_or_else(|_| unreachable!());
    symlink(&outside, dir.path().join("workspace").join("link_dir"))
        .unwrap_or_else(|_| unreachable!());

    let (status, _) = call_json(
        &app,
        Method::POST,
        "/hydrate",
        Some(json!({
            "target_path": "link_dir/sub",
            "files": { "a.txt": "nope" }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(!outside.join("sub").exists());
}
