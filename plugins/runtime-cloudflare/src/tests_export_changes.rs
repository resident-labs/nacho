use super::*;
use crate::export_changes::{
    ExportChangeEntry, ExportChangesReq, MarkPublishedReq, export_changes_via_host,
    mark_published_via_host,
};

const BASE_TREE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SNAP_TREE: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn sample_req() -> ExportChangesReq {
    ExportChangesReq {
        session_id: "sess-1".to_owned(),
        repo_subpath: Some("owner/repo".to_owned()),
        base_tree_sha: BASE_TREE.to_owned(),
        base_commit_sha: Some("cccccccccccccccccccccccccccccccccccccccc".to_owned()),
        expected_generation: "boot-1".to_owned(),
        expected_workspace_id: "ws-1".to_owned(),
        max_entries: 10,
        max_file_bytes: 1024,
        max_total_bytes: 2048,
    }
}

fn ok_http(body: Value) -> Value {
    json!({
        "status": 200,
        "headers": {},
        "body": body.to_string()
    })
}

fn valid_export_body() -> Value {
    json!({
        "generation": "boot-1",
        "workspace_id": "ws-1",
        "base_tree_sha": BASE_TREE,
        "snapshot_tree_sha": SNAP_TREE,
        "head_sha": "dddddddddddddddddddddddddddddddddddddddd",
        "commit_subjects": ["feat: add file"],
        "entries": [
            {
                "kind": "file",
                "path": "src/main.rs",
                "mode": "100644",
                "bytes_base64": "aGVsbG8=",
                "size_bytes": 5
            },
            {
                "kind": "delete",
                "path": "old.txt"
            }
        ]
    })
}

#[test]
fn export_changes_and_mark_published_roundtrip_and_never_touch_fs_local_or_projects() {
    let host = with_config();
    let cfg = config();
    {
        let mut http = host.http_responses.lock().unwrap();
        http.push_back(ok_http(valid_export_body()));
        http.push_back(ok_http(json!({
            "generation": "boot-1",
            "workspace_id": "ws-1",
            "published_tree_sha": SNAP_TREE
        })));
    }

    let req = sample_req();
    let res = block_on(export_changes_via_host(&host, &cfg, &req)).expect("valid export");
    assert_eq!(res.snapshot_tree_sha, SNAP_TREE);
    assert_eq!(res.entries.len(), 2);
    assert!(matches!(
        &res.entries[0],
        ExportChangeEntry::File { path, size_bytes: 5, .. } if path == "src/main.rs"
    ));

    let pub_req = MarkPublishedReq {
        session_id: "sess-1".to_owned(),
        repo_subpath: Some("owner/repo".to_owned()),
        snapshot_tree_sha: SNAP_TREE.to_owned(),
        expected_generation: "boot-1".to_owned(),
        expected_workspace_id: "ws-1".to_owned(),
    };
    let pub_res = block_on(mark_published_via_host(&host, &cfg, &pub_req)).expect("valid pin");
    assert_eq!(pub_res.published_tree_sha, SNAP_TREE);

    let reqs = host.http_requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(
        reqs[0]["url"].as_str(),
        Some(format!("{}/compute/sessions/sess-1/changes/export", worker_url()).as_str())
    );
    assert_eq!(
        reqs[1]["url"].as_str(),
        Some(format!("{}/compute/sessions/sess-1/changes/published", worker_url()).as_str())
    );
    let sent_body: Value = serde_json::from_str(reqs[0]["body"].as_str().unwrap()).unwrap();
    assert!(sent_body.get("session_id").is_none());
    let calls = host.calls.lock().unwrap();
    assert!(!calls.iter().any(|c| c.starts_with(services::FS_LOCAL)));
    assert!(!calls.iter().any(|c| c.starts_with(services::PROJECTS)));
}

#[test]
fn export_changes_rejects_mismatched_identity_base_tree_and_emptiness_invariant() {
    let host = with_config();
    let cfg = config();
    let mut bad_gen = valid_export_body();
    bad_gen["generation"] = json!("boot-other");
    let mut bad_ws = valid_export_body();
    bad_ws["workspace_id"] = json!("ws-other");
    let mut bad_base = valid_export_body();
    bad_base["base_tree_sha"] = json!("eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee");
    let mut bad_empty = valid_export_body();
    bad_empty["entries"] = json!([]);
    let mut bad_nonempty = valid_export_body();
    bad_nonempty["snapshot_tree_sha"] = json!(BASE_TREE);

    {
        let mut http = host.http_responses.lock().unwrap();
        http.push_back(ok_http(bad_gen));
        http.push_back(ok_http(bad_ws));
        http.push_back(ok_http(bad_base));
        http.push_back(ok_http(bad_empty));
        http.push_back(ok_http(bad_nonempty));
    }

    let req = sample_req();
    assert_eq!(
        block_on(export_changes_via_host(&host, &cfg, &req))
            .unwrap_err()
            .code,
        "sandbox_generation_changed"
    );
    assert_eq!(
        block_on(export_changes_via_host(&host, &cfg, &req))
            .unwrap_err()
            .code,
        "workspace_mismatch"
    );
    assert_eq!(
        block_on(export_changes_via_host(&host, &cfg, &req))
            .unwrap_err()
            .code,
        "cloudflare_decode"
    );
    assert_eq!(
        block_on(export_changes_via_host(&host, &cfg, &req))
            .unwrap_err()
            .code,
        "cloudflare_decode"
    );
    assert_eq!(
        block_on(export_changes_via_host(&host, &cfg, &req))
            .unwrap_err()
            .code,
        "cloudflare_decode"
    );
}

#[test]
fn export_changes_rejects_duplicate_paths_dotgit_and_invalid_mode() {
    let host = with_config();
    let cfg = config();
    let mut dup_path = valid_export_body();
    dup_path["entries"] = json!([
        { "kind": "delete", "path": "a.txt" },
        { "kind": "delete", "path": "a.txt" }
    ]);
    let mut dot_git = valid_export_body();
    dot_git["entries"] = json!([{ "kind": "delete", "path": ".git/config" }]);
    let mut bad_mode = valid_export_body();
    bad_mode["entries"] = json!([{
        "kind": "file",
        "path": "sub",
        "mode": "160000",
        "bytes_base64": "aGVsbG8=",
        "size_bytes": 5
    }]);
    {
        let mut http = host.http_responses.lock().unwrap();
        http.push_back(ok_http(dup_path));
        http.push_back(ok_http(dot_git));
        http.push_back(ok_http(bad_mode));
    }
    let req = sample_req();
    assert_eq!(
        block_on(export_changes_via_host(&host, &cfg, &req))
            .unwrap_err()
            .code,
        "cloudflare_decode"
    );
    assert_eq!(
        block_on(export_changes_via_host(&host, &cfg, &req))
            .unwrap_err()
            .code,
        "cloudflare_decode"
    );
    assert_eq!(
        block_on(export_changes_via_host(&host, &cfg, &req))
            .unwrap_err()
            .code,
        "unsupported_entry_type"
    );
}

#[test]
fn export_changes_rejects_bad_base64_oversized_subjects_and_oversized_total() {
    let host = with_config();
    let cfg = config();
    let mut bad_b64 = valid_export_body();
    bad_b64["entries"] = json!([{
        "kind": "file",
        "path": "a.txt",
        "mode": "100644",
        "bytes_base64": "!!!not-base64!!!",
        "size_bytes": 5
    }]);
    let mut bad_subjects = valid_export_body();
    bad_subjects["commit_subjects"] = json!(["x".repeat(300)]);
    let mut oversized_total = valid_export_body();
    oversized_total["entries"] = json!([
        {
            "kind": "file",
            "path": "a.txt",
            "mode": "100644",
            "bytes_base64": "aGVsbG8=",
            "size_bytes": 5
        },
        {
            "kind": "file",
            "path": "b.txt",
            "mode": "100644",
            "bytes_base64": "aGVsbG8=",
            "size_bytes": 5
        }
    ]);
    {
        let mut http = host.http_responses.lock().unwrap();
        http.push_back(ok_http(bad_b64));
        http.push_back(ok_http(bad_subjects));
        http.push_back(ok_http(oversized_total));
    }
    let req = sample_req();
    assert_eq!(
        block_on(export_changes_via_host(&host, &cfg, &req))
            .unwrap_err()
            .code,
        "cloudflare_decode"
    );
    assert_eq!(
        block_on(export_changes_via_host(&host, &cfg, &req))
            .unwrap_err()
            .code,
        "cloudflare_decode"
    );
    let tight = ExportChangesReq {
        max_total_bytes: 8,
        ..req
    };
    assert_eq!(
        block_on(export_changes_via_host(&host, &cfg, &tight))
            .unwrap_err()
            .code,
        "payload_too_large"
    );
}

#[test]
fn mark_published_validates_response_tree_and_identity() {
    let host = with_config();
    let cfg = config();
    {
        let mut http = host.http_responses.lock().unwrap();
        http.push_back(ok_http(json!({
            "generation": "boot-1",
            "workspace_id": "ws-1",
            "published_tree_sha": BASE_TREE
        })));
        http.push_back(ok_http(json!({
            "generation": "boot-wrong",
            "workspace_id": "ws-1",
            "published_tree_sha": SNAP_TREE
        })));
    }
    let req = MarkPublishedReq {
        session_id: "sess-1".to_owned(),
        repo_subpath: None,
        snapshot_tree_sha: SNAP_TREE.to_owned(),
        expected_generation: "boot-1".to_owned(),
        expected_workspace_id: "ws-1".to_owned(),
    };
    assert_eq!(
        block_on(mark_published_via_host(&host, &cfg, &req))
            .unwrap_err()
            .code,
        "cloudflare_decode"
    );
    assert_eq!(
        block_on(mark_published_via_host(&host, &cfg, &req))
            .unwrap_err()
            .code,
        "sandbox_generation_changed"
    );
}
