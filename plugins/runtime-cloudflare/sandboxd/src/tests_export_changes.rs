use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use base64::Engine as _;
use serde_json::{Value, json};
use tower::ServiceExt;

use super::{call_json, new_test_app};
use crate::router;
use crate::state::AppState;

async fn call_json_large(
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
    let bytes = to_bytes(resp.into_body(), 32 * 1024 * 1024)
        .await
        .unwrap_or_default();
    let parsed = serde_json::from_slice(&bytes)
        .unwrap_or(Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, parsed)
}

fn git_ok(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap_or_else(|_| unreachable!());
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

struct TestRepo {
    _dir: tempfile::TempDir,
    ws: std::path::PathBuf,
    app: axum::Router,
    gen_id: String,
    ws_id: String,
    base_tree: String,
    base_commit: String,
}

async fn setup_repo(files: &[(&str, &[u8])]) -> TestRepo {
    let (dir, app) = new_test_app();
    let (_, health) = call_json(&app, Method::GET, "/health", None).await;
    let gen_id = health["generation"]
        .as_str()
        .unwrap_or_else(|| unreachable!())
        .to_owned();
    let (_, hydrated) = call_json(
        &app,
        Method::POST,
        "/hydrate",
        Some(json!({ "files": { "seed.txt": "seed\n" } })),
    )
    .await;
    let ws_id = hydrated["workspace_id"]
        .as_str()
        .unwrap_or_else(|| unreachable!())
        .to_owned();
    let ws = dir.path().join("workspace");
    let _ = std::fs::remove_dir_all(ws.join(".git"));
    let _ = std::fs::remove_file(ws.join("seed.txt"));
    git_ok(&ws, &["init"]);
    git_ok(&ws, &["config", "user.name", "Test"]);
    git_ok(&ws, &["config", "user.email", "test@example.com"]);
    for (path, bytes) in files {
        let full = ws.join(path);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).unwrap_or_else(|_| unreachable!());
        }
        std::fs::write(full, bytes).unwrap_or_else(|_| unreachable!());
    }
    git_ok(&ws, &["add", "-A"]);
    git_ok(&ws, &["commit", "-m", "initial commit"]);
    let base_tree = git_ok(&ws, &["rev-parse", "HEAD^{tree}"]);
    let base_commit = git_ok(&ws, &["rev-parse", "HEAD"]);
    TestRepo {
        _dir: dir,
        ws,
        app,
        gen_id,
        ws_id,
        base_tree,
        base_commit,
    }
}

async fn post_export(repo: &TestRepo, base_tree: &str) -> (StatusCode, Value) {
    call_json_large(
        &repo.app,
        Method::POST,
        "/changes/export",
        Some(json!({
            "base_tree_sha": base_tree,
            "base_commit_sha": repo.base_commit,
            "expected_generation": repo.gen_id,
            "expected_workspace_id": repo.ws_id,
            "max_entries": 200,
            "max_file_bytes": 10 * 1024 * 1024,
            "max_total_bytes": 16 * 1024 * 1024
        })),
    )
    .await
}

async fn post_published(repo: &TestRepo, tree_sha: &str) -> (StatusCode, Value) {
    call_json(
        &repo.app,
        Method::POST,
        "/changes/published",
        Some(json!({
            "snapshot_tree_sha": tree_sha,
            "expected_generation": repo.gen_id,
            "expected_workspace_id": repo.ws_id
        })),
    )
    .await
}

fn decode_entry_bytes(entry: &Value) -> Vec<u8> {
    let raw = entry["bytes_base64"].as_str().unwrap_or_default();
    base64::engine::general_purpose::STANDARD
        .decode(raw)
        .unwrap_or_else(|_| unreachable!())
}

#[tokio::test]
async fn exports_committed_staged_unstaged_untracked_deleted_without_touching_index_or_head() {
    let repo = setup_repo(&[
        ("keep.txt", b"keep\n"),
        ("edit_committed.txt", b"v0\n"),
        ("edit_staged.txt", b"s0\n"),
        ("edit_unstaged.txt", b"u0\n"),
        ("delete_me.txt", b"gone\n"),
    ])
    .await;
    std::fs::write(repo.ws.join("edit_committed.txt"), b"v1\n").unwrap_or_else(|_| unreachable!());
    git_ok(&repo.ws, &["add", "edit_committed.txt"]);
    git_ok(&repo.ws, &["commit", "-m", "commit one"]);
    std::fs::write(repo.ws.join("edit_staged.txt"), b"s1\n").unwrap_or_else(|_| unreachable!());
    git_ok(&repo.ws, &["add", "edit_staged.txt"]);
    std::fs::write(repo.ws.join("edit_unstaged.txt"), b"u1\n").unwrap_or_else(|_| unreachable!());
    std::fs::write(repo.ws.join("new_untracked.txt"), b"hello\n")
        .unwrap_or_else(|_| unreachable!());
    std::fs::remove_file(repo.ws.join("delete_me.txt")).unwrap_or_else(|_| unreachable!());

    let idx_before = std::fs::read(repo.ws.join(".git/index")).unwrap_or_else(|_| unreachable!());
    let idx_mtime_before = std::fs::metadata(repo.ws.join(".git/index"))
        .unwrap_or_else(|_| unreachable!())
        .modified()
        .unwrap_or_else(|_| unreachable!());
    let head_before = git_ok(&repo.ws, &["rev-parse", "HEAD"]);

    let (status, res) = post_export(&repo, &repo.base_tree).await;
    assert_eq!(status, StatusCode::OK, "res: {res}");
    assert_eq!(res["generation"], json!(repo.gen_id));
    assert_eq!(res["workspace_id"], json!(repo.ws_id));
    assert_eq!(res["base_tree_sha"], json!(repo.base_tree));
    assert_eq!(res["head_sha"], json!(head_before));
    assert_eq!(res["commit_subjects"], json!(["commit one"]));

    let entries = res["entries"].as_array().unwrap_or_else(|| unreachable!());
    let paths: Vec<&str> = entries
        .iter()
        .map(|e| e["path"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(
        paths,
        vec![
            "delete_me.txt",
            "edit_committed.txt",
            "edit_staged.txt",
            "edit_unstaged.txt",
            "new_untracked.txt",
        ]
    );
    assert_eq!(entries[0]["kind"], json!("delete"));
    assert_eq!(decode_entry_bytes(&entries[4]), b"hello\n");

    let idx_after = std::fs::read(repo.ws.join(".git/index")).unwrap_or_else(|_| unreachable!());
    let idx_mtime_after = std::fs::metadata(repo.ws.join(".git/index"))
        .unwrap_or_else(|_| unreachable!())
        .modified()
        .unwrap_or_else(|_| unreachable!());
    assert_eq!(idx_before, idx_after);
    assert_eq!(idx_mtime_before, idx_mtime_after);
    assert_eq!(head_before, git_ok(&repo.ws, &["rev-parse", "HEAD"]));
}

#[tokio::test]
async fn privacy_rm_cached_and_gitignored_emits_delete_with_zero_bytes() {
    let repo = setup_repo(&[("secret.env", b"API_KEY=super-secret\n"), ("a.txt", b"ok\n")]).await;
    git_ok(&repo.ws, &["rm", "--cached", "secret.env"]);
    std::fs::write(repo.ws.join(".gitignore"), b"secret.env\n").unwrap_or_else(|_| unreachable!());
    std::fs::write(repo.ws.join("secret.env"), b"API_KEY=even-more-secret\n")
        .unwrap_or_else(|_| unreachable!());

    let (status, res) = post_export(&repo, &repo.base_tree).await;
    assert_eq!(status, StatusCode::OK, "res: {res}");
    let raw = res.to_string();
    assert!(!raw.contains("even-more-secret"));
    assert!(!raw.contains("super-secret"));
    let entries = res["entries"].as_array().unwrap_or_else(|| unreachable!());
    let secret = entries
        .iter()
        .find(|e| e["path"] == json!("secret.env"))
        .unwrap_or_else(|| unreachable!());
    assert_eq!(secret, &json!({ "kind": "delete", "path": "secret.env" }));
}

#[tokio::test]
async fn honors_configured_core_excludes_file() {
    let repo = setup_repo(&[("a.txt", b"ok\n")]).await;
    let excludes = repo._dir.path().join("custom.excludes");
    std::fs::write(&excludes, b"*.local-ignore\n").unwrap_or_else(|_| unreachable!());
    git_ok(
        &repo.ws,
        &[
            "config",
            "core.excludesFile",
            &excludes.to_string_lossy(),
        ],
    );
    std::fs::write(repo.ws.join("skip.local-ignore"), b"do-not-export\n")
        .unwrap_or_else(|_| unreachable!());
    std::fs::write(repo.ws.join("keep.txt"), b"export-me\n").unwrap_or_else(|_| unreachable!());

    let (status, res) = post_export(&repo, &repo.base_tree).await;
    assert_eq!(status, StatusCode::OK, "res: {res}");
    let entries = res["entries"].as_array().unwrap_or_else(|| unreachable!());
    let paths: Vec<&str> = entries
        .iter()
        .map(|e| e["path"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(paths, vec!["keep.txt"]);
}

#[tokio::test]
async fn three_push_dirty_sequence_tracks_deletes_and_restores_across_snapshots() {
    let repo = setup_repo(&[("a.txt", b"alpha\n"), ("c.txt", b"charlie\n")]).await;
    std::fs::remove_file(repo.ws.join("a.txt")).unwrap_or_else(|_| unreachable!());
    std::fs::write(repo.ws.join("b.txt"), b"bravo\n").unwrap_or_else(|_| unreachable!());

    let (st1, res1) = post_export(&repo, &repo.base_tree).await;
    assert_eq!(st1, StatusCode::OK);
    let t1 = res1["snapshot_tree_sha"]
        .as_str()
        .unwrap_or_else(|| unreachable!())
        .to_owned();
    let (p1, _) = post_published(&repo, &t1).await;
    assert_eq!(p1, StatusCode::OK);

    std::fs::write(repo.ws.join("c.txt"), b"charlie-2\n").unwrap_or_else(|_| unreachable!());
    let (st2, res2) = post_export(&repo, &t1).await;
    assert_eq!(st2, StatusCode::OK);
    let entries2 = res2["entries"].as_array().unwrap_or_else(|| unreachable!());
    assert_eq!(entries2.len(), 1);
    assert_eq!(entries2[0]["path"], json!("c.txt"));
    let t2 = res2["snapshot_tree_sha"]
        .as_str()
        .unwrap_or_else(|| unreachable!())
        .to_owned();
    let (p2, _) = post_published(&repo, &t2).await;
    assert_eq!(p2, StatusCode::OK);

    std::fs::write(repo.ws.join("a.txt"), b"alpha\n").unwrap_or_else(|_| unreachable!());
    std::fs::remove_file(repo.ws.join("b.txt")).unwrap_or_else(|_| unreachable!());
    let (st3, res3) = post_export(&repo, &t2).await;
    assert_eq!(st3, StatusCode::OK);
    let entries3 = res3["entries"].as_array().unwrap_or_else(|| unreachable!());
    assert_eq!(entries3.len(), 2);
    assert_eq!(entries3[0]["kind"], json!("file"));
    assert_eq!(entries3[0]["path"], json!("a.txt"));
    assert_eq!(decode_entry_bytes(&entries3[0]), b"alpha\n");
    assert_eq!(entries3[1], json!({ "kind": "delete", "path": "b.txt" }));
}

#[tokio::test]
async fn separate_capture_and_delta_budgets_allow_10mib_then_8mib_dirty_pushes() {
    let repo = setup_repo(&[("seed.txt", b"seed\n")]).await;
    let ten_mib = vec![b'A'; 10 * 1024 * 1024];
    std::fs::write(repo.ws.join("first.bin"), &ten_mib).unwrap_or_else(|_| unreachable!());
    let (st1, res1) = post_export(&repo, &repo.base_tree).await;
    assert_eq!(st1, StatusCode::OK, "push 1 failed");
    let t1 = res1["snapshot_tree_sha"]
        .as_str()
        .unwrap_or_else(|| unreachable!())
        .to_owned();
    let (p1, _) = post_published(&repo, &t1).await;
    assert_eq!(p1, StatusCode::OK);

    let eight_mib = vec![b'B'; 8 * 1024 * 1024];
    std::fs::write(repo.ws.join("second.bin"), &eight_mib).unwrap_or_else(|_| unreachable!());
    let (st2, res2) = post_export(&repo, &t1).await;
    assert_eq!(st2, StatusCode::OK, "push 2 failed");
    let entries2 = res2["entries"].as_array().unwrap_or_else(|| unreachable!());
    assert_eq!(entries2.len(), 1);
    assert_eq!(entries2[0]["path"], json!("second.bin"));
    assert_eq!(entries2[0]["size_bytes"], json!(eight_mib.len()));
}

#[tokio::test]
async fn empty_delta_and_file_directory_transitions_work_cleanly() {
    let repo = setup_repo(&[("leaf", b"i am a file\n"), ("dir/inner.txt", b"inside\n")]).await;
    let (st0, res0) = post_export(&repo, &repo.base_tree).await;
    assert_eq!(st0, StatusCode::OK);
    assert_eq!(res0["snapshot_tree_sha"], json!(repo.base_tree));
    assert_eq!(res0["entries"], json!([]));

    std::fs::remove_file(repo.ws.join("leaf")).unwrap_or_else(|_| unreachable!());
    std::fs::create_dir(repo.ws.join("leaf")).unwrap_or_else(|_| unreachable!());
    std::fs::write(repo.ws.join("leaf/child.txt"), b"now a dir\n")
        .unwrap_or_else(|_| unreachable!());

    std::fs::remove_dir_all(repo.ws.join("dir")).unwrap_or_else(|_| unreachable!());
    std::fs::write(repo.ws.join("dir"), b"now a file\n").unwrap_or_else(|_| unreachable!());

    let (st1, res1) = post_export(&repo, &repo.base_tree).await;
    assert_eq!(st1, StatusCode::OK, "res1: {res1}");
    let entries = res1["entries"].as_array().unwrap_or_else(|| unreachable!());
    let summary: Vec<(&str, &str)> = entries
        .iter()
        .map(|e| {
            (
                e["kind"].as_str().unwrap_or_default(),
                e["path"].as_str().unwrap_or_default(),
            )
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            ("file", "dir"),
            ("delete", "dir/inner.txt"),
            ("delete", "leaf"),
            ("file", "leaf/child.txt"),
        ]
    );
}

#[cfg(unix)]
#[tokio::test]
async fn preserves_binary_executable_and_symlink_modes_without_following_target() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let repo = setup_repo(&[("seed.txt", b"seed\n")]).await;
    let bin_bytes: Vec<u8> = vec![0x00, 0x01, 0xfe, 0xff, 0x89, b'P', b'N', b'G'];
    std::fs::write(repo.ws.join("data.bin"), &bin_bytes).unwrap_or_else(|_| unreachable!());
    let script = repo.ws.join("run.sh");
    std::fs::write(&script, b"#!/bin/sh\necho hi\n").unwrap_or_else(|_| unreachable!());
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700))
        .unwrap_or_else(|_| unreachable!());
    symlink("/etc/passwd", repo.ws.join("escape_link")).unwrap_or_else(|_| unreachable!());

    let (status, res) = post_export(&repo, &repo.base_tree).await;
    assert_eq!(status, StatusCode::OK, "res: {res}");
    let entries = res["entries"].as_array().unwrap_or_else(|| unreachable!());
    let find = |p: &str| {
        entries
            .iter()
            .find(|e| e["path"] == json!(p))
            .unwrap_or_else(|| unreachable!())
    };
    assert_eq!(find("data.bin")["mode"], json!("100644"));
    assert_eq!(decode_entry_bytes(find("data.bin")), bin_bytes);
    assert_eq!(find("run.sh")["mode"], json!("100755"));
    assert_eq!(find("escape_link")["mode"], json!("120000"));
    assert_eq!(decode_entry_bytes(find("escape_link")), b"/etc/passwd");
}

#[tokio::test]
async fn concurrent_worktree_writer_produces_self_consistent_snapshot_tree() {
    let repo = setup_repo(&[("f0.txt", b"init\n"), ("f1.txt", b"init\n")]).await;
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let ws_bg = repo.ws.clone();
    let writer = std::thread::spawn(move || {
        let mut i = 0_u64;
        while !stop_bg.load(Ordering::Relaxed) {
            let tmp0 = ws_bg.join(".tmp-f0");
            let tmp1 = ws_bg.join(".tmp-f1");
            if std::fs::write(&tmp0, format!("iter-{i}\n")).is_ok() {
                let _ = std::fs::rename(&tmp0, ws_bg.join("f0.txt"));
            }
            if std::fs::write(&tmp1, format!("other-{i}\n")).is_ok() {
                let _ = std::fs::rename(&tmp1, ws_bg.join("f1.txt"));
            }
            i = i.wrapping_add(1);
        }
    });
    let (status, res) = post_export(&repo, &repo.base_tree).await;
    stop.store(true, Ordering::Relaxed);
    let _ = writer.join();
    assert_eq!(status, StatusCode::OK, "res: {res}");
    let snap = res["snapshot_tree_sha"]
        .as_str()
        .unwrap_or_else(|| unreachable!());
    assert_eq!(git_ok(&repo.ws, &["cat-file", "-t", snap]), "tree");
    for entry in res["entries"].as_array().unwrap_or_else(|| unreachable!()) {
        if entry["kind"] == json!("file") {
            let path = entry["path"].as_str().unwrap_or_default();
            let blob_bytes = Command::new("git")
                .current_dir(&repo.ws)
                .args(["cat-file", "blob", &format!("{snap}:{path}")])
                .output()
                .unwrap_or_else(|_| unreachable!())
                .stdout;
            assert_eq!(decode_entry_bytes(entry), blob_bytes);
        }
    }
}

#[tokio::test]
async fn mark_published_uses_no_deref_and_does_not_follow_symbolic_ref() {
    let repo = setup_repo(&[("a.txt", b"v1\n")]).await;
    let head_before = git_ok(&repo.ws, &["rev-parse", "HEAD"]);
    let head_ref = git_ok(&repo.ws, &["symbolic-ref", "HEAD"]);
    git_ok(
        &repo.ws,
        &["symbolic-ref", "refs/nacho/published", &head_ref],
    );

    std::fs::write(repo.ws.join("a.txt"), b"v2\n").unwrap_or_else(|_| unreachable!());
    let (st, res) = post_export(&repo, &repo.base_tree).await;
    assert_eq!(st, StatusCode::OK);
    let snap = res["snapshot_tree_sha"]
        .as_str()
        .unwrap_or_else(|| unreachable!())
        .to_owned();

    let (pst, pres) = post_published(&repo, &snap).await;
    assert_eq!(pst, StatusCode::OK, "pres: {pres}");
    assert_eq!(pres["published_tree_sha"], json!(snap));
    assert_eq!(git_ok(&repo.ws, &["rev-parse", "HEAD"]), head_before);
    let raw_ref = std::fs::read_to_string(repo.ws.join(".git/refs/nacho/published"))
        .unwrap_or_else(|_| unreachable!());
    assert_eq!(raw_ref.trim(), snap);
}

#[tokio::test]
async fn per_branch_pins_preserve_legacy_ref_and_survive_gc_across_a_b_a() {
    let repo = setup_repo(&[("a.txt", b"v0\n")]).await;
    let (legacy_st, _) = post_published(&repo, &repo.base_tree).await;
    assert_eq!(legacy_st, StatusCode::OK);

    std::fs::write(repo.ws.join("a.txt"), b"v1\n").unwrap_or_else(|_| unreachable!());
    let (st_a, res_a) = post_export(&repo, &repo.base_tree).await;
    assert_eq!(st_a, StatusCode::OK);
    let tree_a = res_a["snapshot_tree_sha"].as_str().unwrap_or_else(|| unreachable!()).to_owned();
    let (pa_st, _) = post_published_branch(&repo, &tree_a, "root-fix").await;
    assert_eq!(pa_st, StatusCode::OK);

    std::fs::write(repo.ws.join("b.txt"), b"b1\n").unwrap_or_else(|_| unreachable!());
    let (st_b, res_b) = post_export(&repo, &repo.base_tree).await;
    assert_eq!(st_b, StatusCode::OK);
    let tree_b = res_b["snapshot_tree_sha"].as_str().unwrap_or_else(|| unreachable!()).to_owned();
    let (pb_st, _) = post_published_branch(&repo, &tree_b, "root-fix/next").await;
    assert_eq!(pb_st, StatusCode::OK);

    git_ok(&repo.ws, &["gc", "--prune=now"]);
    assert_eq!(git_ok(&repo.ws, &["rev-parse", "refs/nacho/published"]), repo.base_tree);
    let pinned_refs = git_ok(&repo.ws, &["for-each-ref", "--format=%(objectname)", "refs/nacho/published-branches/"]);
    assert!(pinned_refs.contains(&tree_a));
    assert!(pinned_refs.contains(&tree_b));

    std::fs::write(repo.ws.join("a.txt"), b"v2\n").unwrap_or_else(|_| unreachable!());
    let (st_a2, res_a2) = post_export(&repo, &tree_a).await;
    assert_eq!(st_a2, StatusCode::OK, "export against pinned tree A failed: {res_a2}");

    for bad in ["", "bad\nbranch", "bad\0branch"] {
        let (bad_st, bad_res) = post_published_branch(&repo, &tree_a, bad).await;
        assert_eq!(bad_st, StatusCode::BAD_REQUEST, "branch `{bad}`: {bad_res}");
        assert_eq!(bad_res["error"], json!("invalid_branch"));
    }
}

async fn post_published_branch(repo: &TestRepo, snapshot_tree_sha: &str, branch: &str) -> (StatusCode, Value) {
    call_json(
        &repo.app,
        Method::POST,
        "/changes/published",
        Some(json!({
            "branch": branch,
            "snapshot_tree_sha": snapshot_tree_sha,
            "expected_generation": repo.gen_id,
            "expected_workspace_id": repo.ws_id,
        })),
    )
    .await
}

#[tokio::test]
async fn respects_writer_freeze_and_rejects_unmerged_submodule_missing_tree_and_caps() {
    let dir = tempfile::tempdir().unwrap_or_else(|_| unreachable!());
    let ws = dir.path().join("workspace");
    let cargo = dir.path().join("cargo");
    let persist = dir.path().join("persist");
    let fake_proc = dir.path().join("proc");
    std::fs::create_dir_all(&ws).unwrap_or_else(|_| unreachable!());
    std::fs::create_dir_all(&cargo).unwrap_or_else(|_| unreachable!());
    std::fs::create_dir_all(&persist).unwrap_or_else(|_| unreachable!());
    std::fs::create_dir_all(fake_proc.join(std::process::id().to_string()))
        .unwrap_or_else(|_| unreachable!());
    let state = AppState::new(ws.clone(), cargo, persist).with_proc_dir(fake_proc);
    let ws_id = state.mark_hydrated().await;
    let gen_id = state.generation.clone();
    let app = router(state.clone());
    let _freeze = state.try_freeze_workspace_export().unwrap_or_else(|_| unreachable!());

    let (st_busy, res_busy) = call_json(
        &app,
        Method::POST,
        "/changes/export",
        Some(json!({
            "base_tree_sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "expected_generation": gen_id,
            "expected_workspace_id": ws_id,
            "max_entries": 10,
            "max_file_bytes": 1024,
            "max_total_bytes": 1024
        })),
    )
    .await;
    assert_eq!(st_busy, StatusCode::CONFLICT);
    assert_eq!(res_busy["error"], json!("container_busy"));

    let repo = setup_repo(&[("a.txt", b"base\n")]).await;
    git_ok(&repo.ws, &["checkout", "-b", "branch-a"]);
    std::fs::write(repo.ws.join("a.txt"), b"from-a\n").unwrap_or_else(|_| unreachable!());
    git_ok(&repo.ws, &["commit", "-am", "a"]);
    git_ok(&repo.ws, &["checkout", "-"]);
    std::fs::write(repo.ws.join("a.txt"), b"from-main\n").unwrap_or_else(|_| unreachable!());
    git_ok(&repo.ws, &["commit", "-am", "main"]);
    let _ = Command::new("git")
        .current_dir(&repo.ws)
        .args(["merge", "branch-a"])
        .output();
    let (st, res) = post_export(&repo, &repo.base_tree).await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(res["error"], json!("unmerged_index"));
}

#[tokio::test]
async fn rejects_submodule_missing_base_tree_identity_mismatch_and_delta_caps() {
    let repo_sub = setup_repo(&[("a.txt", b"ok\n")]).await;
    std::fs::create_dir(repo_sub.ws.join("submod")).unwrap_or_else(|_| unreachable!());
    git_ok(
        &repo_sub.ws,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{},submod", repo_sub.base_commit),
        ],
    );
    let (st_s, res_s) = post_export(&repo_sub, &repo_sub.base_tree).await;
    assert_eq!(st_s, StatusCode::BAD_REQUEST);
    assert_eq!(res_s["error"], json!("unsupported_entry_type"));

    let repo = setup_repo(&[("a.txt", b"ok\n")]).await;
    let missing_tree = "1111111111111111111111111111111111111111";
    let (st1, res1) = post_export(&repo, missing_tree).await;
    assert_eq!(st1, StatusCode::CONFLICT);
    assert_eq!(res1["error"], json!("base_tree_not_found"));

    let (st2, res2) = call_json(
        &repo.app,
        Method::POST,
        "/changes/export",
        Some(json!({
            "base_tree_sha": repo.base_tree,
            "expected_generation": "wrong-gen",
            "expected_workspace_id": repo.ws_id,
            "max_entries": 10,
            "max_file_bytes": 1024,
            "max_total_bytes": 1024
        })),
    )
    .await;
    assert_eq!(st2, StatusCode::CONFLICT);
    assert_eq!(res2["error"], json!("sandbox_generation_changed"));

    std::fs::write(repo.ws.join("big.txt"), vec![b'x'; 256]).unwrap_or_else(|_| unreachable!());
    let (st3, res3) = call_json(
        &repo.app,
        Method::POST,
        "/changes/export",
        Some(json!({
            "base_tree_sha": repo.base_tree,
            "expected_generation": repo.gen_id,
            "expected_workspace_id": repo.ws_id,
            "max_entries": 10,
            "max_file_bytes": 64,
            "max_total_bytes": 1024
        })),
    )
    .await;
    assert_eq!(st3, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(res3["error"], json!("payload_too_large"));
}

#[tokio::test]
async fn rejects_linked_worktree_git_file_with_unsupported_checkout_layout() {
    let repo = setup_repo(&[("a.txt", b"ok\n")]).await;
    let moved_git = repo._dir.path().join("real-git-dir");
    std::fs::rename(repo.ws.join(".git"), &moved_git).unwrap_or_else(|_| unreachable!());
    std::fs::write(
        repo.ws.join(".git"),
        format!("gitdir: {}\n", moved_git.display()),
    )
    .unwrap_or_else(|_| unreachable!());
    let (st, res) = post_export(&repo, &repo.base_tree).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(res["error"], json!("unsupported_checkout_layout"));
}

#[tokio::test]
async fn fails_closed_when_configured_excludes_file_is_unreadable() {
    let repo = setup_repo(&[("a.txt", b"ok\n")]).await;
    let bad_excludes_dir = repo._dir.path().join("unreadable-excludes-dir");
    std::fs::create_dir_all(&bad_excludes_dir).unwrap_or_else(|_| unreachable!());
    git_ok(
        &repo.ws,
        &[
            "config",
            "core.excludesFile",
            &bad_excludes_dir.to_string_lossy(),
        ],
    );
    std::fs::write(repo.ws.join("untracked.txt"), b"secret\n")
        .unwrap_or_else(|_| unreachable!());
    let (st, res) = post_export(&repo, &repo.base_tree).await;
    assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(res["error"], json!("git_error"));
}

#[tokio::test]
async fn root_workspace_excludes_staged_and_untracked_attachments_only() {
    let repo = setup_repo(&[("main.txt", b"before")]).await;
    let dir = repo.ws.join(".attachments/att_a");
    std::fs::create_dir_all(&dir).unwrap_or_else(|_| unreachable!());
    std::fs::write(dir.join("notes"), b"private").unwrap_or_else(|_| unreachable!());
    git_ok(&repo.ws, &["add", ".attachments"]);
    std::fs::write(dir.join("file two"), b"private").unwrap_or_else(|_| unreachable!());
    std::fs::write(repo.ws.join("main.txt"), b"after").unwrap_or_else(|_| unreachable!());
    let before = git_ok(&repo.ws, &["status", "--porcelain"]);
    let (_, delta) = call_json(&repo.app, Method::GET, "/changes", None).await;
    assert_eq!(delta["files"], json!({"main.txt": "after"}));
    assert!(!delta.to_string().contains(".attachments"));
    let (status, res) = post_export(&repo, &repo.base_tree).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["entries"][0]["path"], "main.txt");
    assert!(!res.to_string().contains(".attachments"));
    assert_eq!(git_ok(&repo.ws, &["status", "--porcelain"]), before);
}
