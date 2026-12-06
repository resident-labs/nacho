#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::hydrate_repo::{
    InstallOutcome, MAX_HYDRATE_ARCHIVE_BYTES, hydrate_repo_with_budget, install_stage_noreplace,
};
use crate::router;
use crate::state::AppState;
use crate::tar_unpack::{MAX_DECODED_TAR_BYTES, UnpackBudget, unpack_targz_reader_with_budget};

const BASE_COMMIT: &str = "1111111111111111111111111111111111111111";
const WRONG_TREE: &str = "2222222222222222222222222222222222222222";

struct TestEnv {
    _dir: tempfile::TempDir,
    ws: std::path::PathBuf,
    app: axum::Router,
    generation: String,
    workspace_id: String,
}

struct HydrateSpec<'a> {
    generation: &'a str,
    workspace_id: &'a str,
    repo_subpath: &'a str,
    branch: &'a str,
    expected_tree_sha: &'a str,
}

async fn setup_hydrated_env() -> TestEnv {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("workspace");
    let cargo_home = dir.path().join("cargo");
    let persist_dir = dir.path().join("persist");
    fs::create_dir_all(&ws).unwrap();
    fs::create_dir_all(&cargo_home).unwrap();
    fs::create_dir_all(&persist_dir).unwrap();
    let state = AppState::new(ws.clone(), cargo_home, persist_dir);
    let generation = state.generation.clone();
    let workspace_id = state.mark_hydrated().await;
    let app = router(state);
    TestEnv {
        _dir: dir,
        ws,
        app,
        generation,
        workspace_id,
    }
}

fn run_git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn build_fixture_archive() -> (Vec<u8>, String) {
    let src = tempfile::tempdir().unwrap();
    let root = src.path();
    run_git(root, &["init", "-q", "-b", "main"]);
    run_git(root, &["config", "user.name", "Fixture"]);
    run_git(root, &["config", "user.email", "fixture@local"]);
    fs::create_dir_all(root.join("bin")).unwrap();
    fs::write(root.join("README.md"), "hello repo\n").unwrap();
    fs::write(root.join(".gitignore"), "*.ignored\n").unwrap();
    fs::write(root.join("tracked.ignored"), "keep me\n").unwrap();
    let script = root.join("bin/run.sh");
    fs::write(&script, "#!/bin/sh\necho ok\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink("README.md", root.join("LINK.md")).unwrap();
    }
    run_git(root, &["add", "-f", "-A"]);
    run_git(root, &["commit", "-q", "-m", "fixture"]);
    let tree_sha = run_git(root, &["rev-parse", "HEAD^{tree}"]);
    let out = Command::new("git")
        .current_dir(root)
        .args([
            "archive",
            "--format=tar.gz",
            "--prefix=owner-repo-1111111/",
            "HEAD",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    (out.stdout, tree_sha)
}

async fn post_hydrate_repo(
    app: &axum::Router,
    spec: &HydrateSpec<'_>,
    body: Body,
) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(Method::POST)
        .uri("/hydrate/repo")
        .header("content-type", "application/gzip")
        .header("x-nacho-expected-generation", spec.generation)
        .header("x-nacho-expected-workspace-id", spec.workspace_id)
        .header("x-nacho-repo-subpath", spec.repo_subpath)
        .header("x-nacho-branch", spec.branch)
        .header("x-nacho-base-commit", BASE_COMMIT)
        .header("x-nacho-expected-tree-sha", spec.expected_tree_sha)
        .header("x-nacho-git-user-name", "Tester")
        .header("x-nacho-git-user-email", "tester@local")
        .body(body)
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
    let parsed = serde_json::from_slice(&bytes).unwrap();
    (status, parsed)
}

async fn post_json(app: &axum::Router, uri: &str, body: Value) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
    let parsed = serde_json::from_slice(&bytes).unwrap();
    (status, parsed)
}

fn probe_req(env: &TestEnv, subpath: &str, tree: &str) -> Value {
    json!({
        "repo_subpath": subpath,
        "expected_base_tree_sha": tree,
        "expected_generation": env.generation,
        "expected_workspace_id": env.workspace_id
    })
}

fn gzip_bytes(raw: &[u8]) -> Vec<u8> {
    let mut child = Command::new("gzip")
        .arg("-c")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(raw).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    out.stdout
}

fn make_tar_header(name: &str, typeflag: u8, size: usize, linkname: &str) -> [u8; 512] {
    let mut hdr = [0_u8; 512];
    hdr[..name.len()].copy_from_slice(name.as_bytes());
    hdr[100..108].copy_from_slice(b"0000644\0");
    hdr[108..116].copy_from_slice(b"0000000\0");
    hdr[116..124].copy_from_slice(b"0000000\0");
    let size_oct = format!("{size:011o}\0");
    hdr[124..136].copy_from_slice(size_oct.as_bytes());
    hdr[136..148].copy_from_slice(b"00000000000\0");
    hdr[148..156].fill(b' ');
    hdr[156] = typeflag;
    hdr[157..157 + linkname.len()].copy_from_slice(linkname.as_bytes());
    hdr[257..263].copy_from_slice(b"ustar\0");
    hdr[263..265].copy_from_slice(b"00");
    let sum: u32 = hdr.iter().map(|&b| u32::from(b)).sum();
    let chk = format!("{sum:06o}\0 ");
    hdr[148..156].copy_from_slice(chk.as_bytes());
    hdr
}

fn build_raw_targz(entries: &[(&str, u8, &[u8], &str)]) -> Vec<u8> {
    let mut tar = Vec::new();
    for (name, kind, data, link) in entries {
        tar.extend_from_slice(&make_tar_header(name, *kind, data.len(), link));
        tar.extend_from_slice(data);
        let rem = data.len() % 512;
        if rem != 0 {
            tar.resize(tar.len() + (512 - rem), 0);
        }
    }
    tar.resize(tar.len() + 1024, 0);
    gzip_bytes(&tar)
}

#[tokio::test]
async fn hydrate_repo_unpacks_commits_preserves_sibling_and_exports_changes() {
    let env = setup_hydrated_env().await;
    let sibling = env.ws.join("owner/sibling");
    fs::create_dir_all(&sibling).unwrap();
    fs::write(sibling.join("keep.txt"), "sibling-data").unwrap();

    let (archive, tree_sha) = build_fixture_archive();
    let spec = HydrateSpec {
        generation: &env.generation,
        workspace_id: &env.workspace_id,
        repo_subpath: "owner/repo",
        branch: "feat/hydrate",
        expected_tree_sha: &tree_sha,
    };
    let (status, res) = post_hydrate_repo(&env.app, &spec, Body::from(archive)).await;
    assert_eq!(status, StatusCode::OK, "res={res}");
    assert_eq!(res["status"], json!("hydrated"));
    assert_eq!(res["tree_sha"], json!(tree_sha));
    let head_sha = res["head_sha"].as_str().unwrap().to_owned();
    assert_eq!(head_sha.len(), 40);

    let repo_dir = env.ws.join("owner/repo");
    assert_eq!(run_git(&repo_dir, &["branch", "--show-current"]), "feat/hydrate");
    assert_eq!(fs::read_to_string(sibling.join("keep.txt")).unwrap(), "sibling-data");
    assert_eq!(fs::read_to_string(repo_dir.join("tracked.ignored")).unwrap(), "keep me\n");

    fs::write(repo_dir.join("added.txt"), "new content\n").unwrap();
    run_git(&repo_dir, &["add", "added.txt"]);
    run_git(&repo_dir, &["commit", "-q", "-m", "local change"]);

    let (exp_status, exp_res) = post_json(
        &env.app,
        "/changes/export",
        json!({
            "repo_subpath": "owner/repo",
            "base_tree_sha": tree_sha,
            "base_commit_sha": head_sha,
            "expected_generation": env.generation,
            "expected_workspace_id": env.workspace_id
        }),
    )
    .await;
    assert_eq!(exp_status, StatusCode::OK, "exp={exp_res}");
    assert_eq!(exp_res["commit_subjects"], json!(["local change"]));
    assert_eq!(exp_res["entries"][0]["path"], json!("added.txt"));
}

#[tokio::test]
async fn hydrate_repo_rejects_tree_mismatch_and_oversized_stream_without_installing() {
    let env = setup_hydrated_env().await;
    let (archive, _) = build_fixture_archive();
    let spec = HydrateSpec {
        generation: &env.generation,
        workspace_id: &env.workspace_id,
        repo_subpath: "owner/mismatch",
        branch: "main",
        expected_tree_sha: WRONG_TREE,
    };
    let (status, res) = post_hydrate_repo(&env.app, &spec, Body::from(archive)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(res["error"], json!("tree_mismatch"));
    assert!(!env.ws.join("owner/mismatch").exists());
    let leftover = fs::read_dir(&env.ws)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().starts_with(".nacho-hydrate-stage"))
        .count();
    assert_eq!(leftover, 0);

    let big_spec = HydrateSpec {
        repo_subpath: "owner/big",
        ..spec
    };
    let oversized = vec![0_u8; MAX_HYDRATE_ARCHIVE_BYTES + 1];
    let (big_status, big_res) = post_hydrate_repo(&env.app, &big_spec, Body::from(oversized)).await;
    assert_eq!(big_status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(big_res["error"], json!("payload_too_large"));
    assert!(!env.ws.join("owner/big").exists());
}

#[tokio::test]
async fn hydrate_repo_preserves_dirty_existing_checkout() {
    let env = setup_hydrated_env().await;
    let (archive, tree_sha) = build_fixture_archive();
    let spec = HydrateSpec {
        generation: &env.generation,
        workspace_id: &env.workspace_id,
        repo_subpath: "owner/repo",
        branch: "work",
        expected_tree_sha: &tree_sha,
    };
    let (s1, _) = post_hydrate_repo(&env.app, &spec, Body::from(archive.clone())).await;
    assert_eq!(s1, StatusCode::OK);

    let repo_dir = env.ws.join("owner/repo");
    fs::write(repo_dir.join("README.md"), "dirty local edit\n").unwrap();
    fs::write(repo_dir.join("untracked.txt"), "keep\n").unwrap();

    let (s2, res2) = post_hydrate_repo(&env.app, &spec, Body::from(archive.clone())).await;
    assert_eq!(s2, StatusCode::OK, "res2={res2}");
    assert_eq!(res2["status"], json!("already_present"));
    assert_eq!(res2["workspace_id"], json!(env.workspace_id));
    assert_eq!(fs::read_to_string(repo_dir.join("README.md")).unwrap(), "dirty local edit\n");
    assert_eq!(fs::read_to_string(repo_dir.join("untracked.txt")).unwrap(), "keep\n");

    let wrong_spec = HydrateSpec {
        expected_tree_sha: WRONG_TREE,
        ..spec
    };
    let (s3, res3) = post_hydrate_repo(&env.app, &wrong_spec, Body::from(archive)).await;
    assert_eq!(s3, StatusCode::CONFLICT);
    assert_eq!(res3["error"], json!("checkout_conflict"));
}

#[tokio::test]
async fn hydrate_repo_rejects_non_repo_and_gitfile_conflicts() {
    let env = setup_hydrated_env().await;
    let (archive, tree_sha) = build_fixture_archive();

    fs::create_dir_all(env.ws.join("owner/plain")).unwrap();
    let plain_spec = HydrateSpec {
        generation: &env.generation,
        workspace_id: &env.workspace_id,
        repo_subpath: "owner/plain",
        branch: "work",
        expected_tree_sha: &tree_sha,
    };
    let (s1, r1) = post_hydrate_repo(&env.app, &plain_spec, Body::from(archive.clone())).await;
    assert_eq!(s1, StatusCode::CONFLICT);
    assert_eq!(r1["error"], json!("checkout_conflict"));

    let wt = env.ws.join("owner/worktree");
    fs::create_dir_all(&wt).unwrap();
    fs::write(wt.join(".git"), "gitdir: /tmp/other\n").unwrap();
    let wt_spec = HydrateSpec {
        repo_subpath: "owner/worktree",
        ..plain_spec
    };
    let (s2, r2) = post_hydrate_repo(&env.app, &wt_spec, Body::from(archive)).await;
    assert_eq!(s2, StatusCode::CONFLICT);
    assert_eq!(r2["error"], json!("checkout_conflict"));
}

#[tokio::test]
async fn hydrate_repo_and_probe_enforce_identity_without_reminting() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("workspace");
    fs::create_dir_all(&ws).unwrap();
    let state = AppState::new(ws, dir.path().join("cargo"), dir.path().join("persist"));
    let generation = state.generation.clone();
    let app = router(state.clone());
    let (archive, tree_sha) = build_fixture_archive();

    let unbound = HydrateSpec {
        generation: &generation,
        workspace_id: "ws-fake",
        repo_subpath: "owner/repo",
        branch: "main",
        expected_tree_sha: &tree_sha,
    };
    let (s1, r1) = post_hydrate_repo(&app, &unbound, Body::from(archive.clone())).await;
    assert_eq!(s1, StatusCode::CONFLICT);
    assert_eq!(r1["error"], json!("workspace_unbound"));
    assert!(state.workspace_id().await.is_none());

    let ws_id = state.mark_hydrated().await;
    let bad_gen = HydrateSpec {
        generation: "wrong-gen",
        workspace_id: &ws_id,
        ..unbound
    };
    let (s2, r2) = post_hydrate_repo(&app, &bad_gen, Body::from(archive.clone())).await;
    assert_eq!(s2, StatusCode::CONFLICT);
    assert_eq!(r2["error"], json!("sandbox_generation_changed"));
    assert_eq!(state.workspace_id().await.as_deref(), Some(ws_id.as_str()));

    let bad_ws = HydrateSpec {
        generation: &generation,
        workspace_id: "wrong-ws",
        ..unbound
    };
    let (s3, r3) = post_hydrate_repo(&app, &bad_ws, Body::from(archive)).await;
    assert_eq!(s3, StatusCode::CONFLICT);
    assert_eq!(r3["error"], json!("workspace_mismatch"));
    assert_eq!(state.workspace_id().await.as_deref(), Some(ws_id.as_str()));

    let (p_bad, pr_bad) = post_json(
        &app,
        "/hydrate/probe",
        json!({
            "repo_subpath": "owner/repo",
            "expected_base_tree_sha": tree_sha,
            "expected_generation": generation,
            "expected_workspace_id": "wrong-ws"
        }),
    )
    .await;
    assert_eq!(p_bad, StatusCode::CONFLICT);
    assert_eq!(pr_bad["error"], json!("workspace_mismatch"));
}

#[tokio::test]
async fn probe_repo_reports_absent_and_plain_checkout_states() {
    let env = setup_hydrated_env().await;
    let (archive, tree_sha) = build_fixture_archive();

    let (s_abs, r_abs) = post_json(&env.app, "/hydrate/probe", probe_req(&env, "owner/repo", &tree_sha)).await;
    assert_eq!(s_abs, StatusCode::OK);
    assert_eq!(r_abs["state"], json!({ "kind": "absent" }));

    let spec = HydrateSpec {
        generation: &env.generation,
        workspace_id: &env.workspace_id,
        repo_subpath: "owner/repo",
        branch: "main",
        expected_tree_sha: &tree_sha,
    };
    let (s_hyd, r_hyd) = post_hydrate_repo(&env.app, &spec, Body::from(archive)).await;
    assert_eq!(s_hyd, StatusCode::OK);
    let head_sha = r_hyd["head_sha"].as_str().unwrap().to_owned();

    let (s_ok, r_ok) = post_json(&env.app, "/hydrate/probe", probe_req(&env, "owner/repo", &tree_sha)).await;
    assert_eq!(s_ok, StatusCode::OK);
    assert_eq!(
        r_ok["state"],
        json!({ "kind": "plain_checkout", "head_sha": head_sha, "has_expected_tree": true })
    );

    let (s_miss, r_miss) = post_json(&env.app, "/hydrate/probe", probe_req(&env, "owner/repo", WRONG_TREE)).await;
    assert_eq!(s_miss, StatusCode::OK);
    assert_eq!(r_miss["state"]["has_expected_tree"], json!(false));
}

#[tokio::test]
async fn probe_repo_reports_unsupported_layouts() {
    let env = setup_hydrated_env().await;
    fs::create_dir_all(env.ws.join("owner/plain")).unwrap();
    let (s_nr, r_nr) = post_json(&env.app, "/hydrate/probe", probe_req(&env, "owner/plain", WRONG_TREE)).await;
    assert_eq!(s_nr, StatusCode::OK);
    assert_eq!(r_nr["state"], json!({ "kind": "unsupported", "reason": "not_a_git_repo" }));

    let wt = env.ws.join("owner/wt");
    fs::create_dir_all(&wt).unwrap();
    fs::write(wt.join(".git"), "gitdir: /tmp/x\n").unwrap();
    let (s_wt, r_wt) = post_json(&env.app, "/hydrate/probe", probe_req(&env, "owner/wt", WRONG_TREE)).await;
    assert_eq!(s_wt, StatusCode::OK);
    assert_eq!(
        r_wt["state"],
        json!({ "kind": "unsupported", "reason": "unsupported_checkout_layout" })
    );
}

#[tokio::test]
async fn hydrate_repo_rejects_unsafe_tar_entries() {
    let env = setup_hydrated_env().await;
    let spec = HydrateSpec {
        generation: &env.generation,
        workspace_id: &env.workspace_id,
        repo_subpath: "owner/unsafe",
        branch: "main",
        expected_tree_sha: WRONG_TREE,
    };
    let dot_git = build_raw_targz(&[("top/.git/config", b'0', b"bad", "")]);
    let (s1, r1) = post_hydrate_repo(&env.app, &spec, Body::from(dot_git)).await;
    assert_eq!(s1, StatusCode::BAD_REQUEST);
    assert_eq!(r1["error"], json!("invalid_archive"));

    let symlink_escape = build_raw_targz(&[
        ("top/sub", b'2', b"", "/etc"),
        ("top/sub/pwn", b'0', b"bad", ""),
    ]);
    let (s2, r2) = post_hydrate_repo(&env.app, &spec, Body::from(symlink_escape)).await;
    assert_eq!(s2, StatusCode::BAD_REQUEST);
    assert_eq!(r2["error"], json!("invalid_archive"));
    assert!(!env.ws.join("owner/unsafe").exists());
}

#[test]
fn tar_unpack_enforces_unpacked_byte_and_entry_limits() {
    let payload_64 = vec![b'a'; 64];
    let archive_bytes = build_raw_targz(&[("top/data.bin", b'0', &payload_64, "")]);

    let stage_ok = tempfile::tempdir().unwrap();
    let res_ok = unpack_targz_reader_with_budget(
        std::io::Cursor::new(&archive_bytes),
        stage_ok.path(),
        UnpackBudget {
            max_entries: 10,
            max_bytes: 64,
            max_decoded_tar_bytes: MAX_DECODED_TAR_BYTES,
        },
    );
    assert!(res_ok.is_ok(), "exact byte budget should pass: {res_ok:?}");

    let stage_over = tempfile::tempdir().unwrap();
    let (status, err) = unpack_targz_reader_with_budget(
        std::io::Cursor::new(&archive_bytes),
        stage_over.path(),
        UnpackBudget {
            max_entries: 10,
            max_bytes: 63,
            max_decoded_tar_bytes: MAX_DECODED_TAR_BYTES,
        },
    )
    .unwrap_err();
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(err.error, "unpack_limit_exceeded");

    let deep_archive = build_raw_targz(&[("top/a/b/c/file.txt", b'0', b"ok", "")]);
    let stage_entries = tempfile::tempdir().unwrap();
    let (e_status, e_err) = unpack_targz_reader_with_budget(
        std::io::Cursor::new(&deep_archive),
        stage_entries.path(),
        UnpackBudget {
            max_entries: 3,
            max_bytes: 1024,
            max_decoded_tar_bytes: MAX_DECODED_TAR_BYTES,
        },
    )
    .unwrap_err();
    assert_eq!(e_status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(e_err.error, "unpack_limit_exceeded");
}

#[tokio::test]
async fn hydrate_aborts_on_oversized_decoded_tar_stream_without_partial_checkout() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("workspace");
    fs::create_dir_all(&ws).unwrap();
    let state = AppState::new(ws.clone(), dir.path().join("cargo"), dir.path().join("persist"));
    let generation = state.generation.clone();
    let workspace_id = state.mark_hydrated().await;

    let mut padded_tar = Vec::new();
    padded_tar.extend_from_slice(&make_tar_header("top/a.txt", b'0', 2, ""));
    padded_tar.extend_from_slice(b"ok");
    padded_tar.resize(padded_tar.len() + 510, 0);
    padded_tar.resize(padded_tar.len() + 8192, 0);
    let archive = gzip_bytes(&padded_tar);

    let mut headers = axum::http::HeaderMap::new();
    headers.insert("content-type", "application/gzip".parse().unwrap());
    headers.insert("x-nacho-expected-generation", generation.parse().unwrap());
    headers.insert("x-nacho-expected-workspace-id", workspace_id.parse().unwrap());
    headers.insert("x-nacho-repo-subpath", "owner/oversized-tar".parse().unwrap());
    headers.insert("x-nacho-branch", "main".parse().unwrap());
    headers.insert("x-nacho-base-commit", BASE_COMMIT.parse().unwrap());
    headers.insert("x-nacho-expected-tree-sha", WRONG_TREE.parse().unwrap());

    let (status, err) = hydrate_repo_with_budget(
        &state,
        &headers,
        Body::from(archive),
        UnpackBudget {
            max_entries: 100,
            max_bytes: 1024 * 1024,
            max_decoded_tar_bytes: 4096,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(err.error, "unpack_limit_exceeded");
    assert!(!ws.join("owner/oversized-tar").exists());
    let leftover = fs::read_dir(&ws)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().starts_with(".nacho-hydrate-stage"))
        .count();
    assert_eq!(leftover, 0);
}

#[test]
fn install_stage_noreplace_preserves_existing_empty_directory() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path();
    let existing = ws.join("owner/empty-dir");
    fs::create_dir_all(&existing).unwrap();
    let stage_leaf = ".nacho-hydrate-stage-test";
    let stage = ws.join(stage_leaf);
    fs::create_dir(&stage).unwrap();
    fs::write(stage.join("should-not-replace.txt"), "staged").unwrap();

    let segments = vec!["owner".to_owned(), "empty-dir".to_owned()];
    let outcome = install_stage_noreplace(ws, stage_leaf, &segments).unwrap();
    assert!(matches!(outcome, InstallOutcome::AlreadyExists));
    assert!(existing.is_dir());
    assert!(
        fs::read_dir(&existing).unwrap().next().is_none(),
        "existing empty directory must not be replaced by staged contents"
    );
    assert!(stage.join("should-not-replace.txt").exists());
}

#[tokio::test]
async fn hydrate_repo_returns_observed_branch_and_does_not_walk_parent_git() {
    let env = setup_hydrated_env().await;
    run_git(&env.ws, &["init", "-q", "-b", "parent-branch"]);
    run_git(&env.ws, &["config", "user.name", "Parent"]);
    run_git(&env.ws, &["config", "user.email", "parent@local"]);
    fs::write(env.ws.join("parent.txt"), "root\n").unwrap();
    run_git(&env.ws, &["add", "parent.txt"]);
    run_git(&env.ws, &["commit", "-q", "-m", "parent"]);

    let (archive, tree_sha) = build_fixture_archive();
    let spec = HydrateSpec {
        generation: &env.generation,
        workspace_id: &env.workspace_id,
        repo_subpath: "owner/repo",
        branch: "initial-branch",
        expected_tree_sha: &tree_sha,
    };
    let (s1, _) = post_hydrate_repo(&env.app, &spec, Body::from(archive.clone())).await;
    assert_eq!(s1, StatusCode::OK);

    let repo_dir = env.ws.join("owner/repo");
    run_git(&repo_dir, &["checkout", "-q", "-b", "switched-branch"]);
    let other_req = HydrateSpec {
        branch: "different-requested",
        ..spec
    };
    let (s2, r2) = post_hydrate_repo(&env.app, &other_req, Body::from(archive)).await;
    assert_eq!(s2, StatusCode::OK, "r2={r2}");
    assert_eq!(r2["status"], json!("already_present"));
    assert_eq!(r2["branch"], json!("switched-branch"));

    fs::create_dir_all(env.ws.join("owner/nested-empty")).unwrap();
    let (ps, pr) = post_json(
        &env.app,
        "/hydrate/probe",
        probe_req(&env, "owner/nested-empty", &tree_sha),
    )
    .await;
    assert_eq!(ps, StatusCode::OK);
    assert_eq!(
        pr["state"],
        json!({ "kind": "unsupported", "reason": "not_a_git_repo" })
    );
}
