use std::sync::{Arc, Mutex};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::*;
use crate::export_changes::{
    ExportChangeEntry, ExportChangesReq, MAX_WIRE_RESPONSE_BYTES, MarkPublishedReq,
    export_changes_direct, mark_published_direct,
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
                "kind": "delete",
                "path": "old.txt"
            },
            {
                "kind": "file",
                "path": "src/main.rs",
                "mode": "100644",
                "bytes_base64": "aGVsbG8=",
                "size_bytes": 5
            }
        ]
    })
}

fn test_config(addr: std::net::SocketAddr) -> CloudflareConfig {
    CloudflareConfig {
        account: "acct".to_owned(),
        worker_url: format!("http://{addr}"),
        api_token: Some("tok-123".to_owned()),
    }
}

async fn spawn_json_server(
    responses: Vec<(u16, String)>,
) -> (
    std::net::SocketAddr,
    Arc<Mutex<Vec<String>>>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_bg = Arc::clone(&seen);
    let handle = tokio::spawn(async move {
        for (status, body) in responses {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let mut req_buf = vec![0_u8; 8192];
            let n = sock.read(&mut req_buf).await.unwrap_or(0);
            seen_bg
                .lock()
                .unwrap()
                .push(String::from_utf8_lossy(&req_buf[..n]).into_owned());
            let resp = format!(
                "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.shutdown().await;
        }
    });
    (addr, seen, handle)
}

#[test]
fn export_changes_and_mark_published_roundtrip_over_streaming_http() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    rt.block_on(async {
        let (addr, seen, server) = spawn_json_server(vec![
            (200, valid_export_body().to_string()),
            (
                200,
                json!({
                    "generation": "boot-1",
                    "workspace_id": "ws-1",
                    "published_tree_sha": SNAP_TREE
                })
                .to_string(),
            ),
        ])
        .await;
        let cfg = test_config(addr);
        let res = export_changes_direct(&cfg, &sample_req())
            .await
            .expect("valid export");
        assert_eq!(res.snapshot_tree_sha, SNAP_TREE);
        assert_eq!(res.entries.len(), 2);
        assert!(matches!(
            &res.entries[1],
            ExportChangeEntry::File { path, size_bytes: 5, .. } if path == "src/main.rs"
        ));

        let pub_req = MarkPublishedReq {
            session_id: "sess-1".to_owned(),
            repo_subpath: Some("owner/repo".to_owned()),
            snapshot_tree_sha: SNAP_TREE.to_owned(),
            expected_generation: "boot-1".to_owned(),
            expected_workspace_id: "ws-1".to_owned(),
        };
        let pub_res = mark_published_direct(&cfg, &pub_req)
            .await
            .expect("valid pin");
        assert_eq!(pub_res.published_tree_sha, SNAP_TREE);

        let _ = server.await;
        let reqs = seen.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        assert!(reqs[0].starts_with("POST /compute/sessions/sess-1/changes/export HTTP/"));
        assert!(reqs[0].to_ascii_lowercase().contains("authorization: bearer tok-123"));
        assert!(!reqs[0].contains("\"session_id\""));
        assert!(reqs[1].starts_with("POST /compute/sessions/sess-1/changes/published HTTP/"));
    });
}

#[test]
fn oversized_chunked_response_aborts_streaming_read_before_buffering() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    rt.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let chunks_sent = Arc::new(Mutex::new(0_usize));
        let chunks_bg = Arc::clone(&chunks_sent);
        let server = tokio::spawn(async move {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let mut req_buf = vec![0_u8; 4096];
            let _ = sock.read(&mut req_buf).await;
            let hdr = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
            if sock.write_all(hdr.as_bytes()).await.is_err() {
                return;
            }
            let chunk_size = 512 * 1024;
            let payload = vec![b'a'; chunk_size];
            let chunk_hdr = format!("{chunk_size:x}\r\n");
            let target_chunks = (MAX_WIRE_RESPONSE_BYTES / chunk_size) + 200;
            for _ in 0..target_chunks {
                if sock.write_all(chunk_hdr.as_bytes()).await.is_err()
                    || sock.write_all(&payload).await.is_err()
                    || sock.write_all(b"\r\n").await.is_err()
                {
                    break;
                }
                *chunks_bg.lock().unwrap() += 1;
            }
        });
        let cfg = test_config(addr);
        let err = export_changes_direct(&cfg, &sample_req())
            .await
            .unwrap_err();
        assert_eq!(err.code, "payload_too_large");
        let _ = server.await;
        assert!(*chunks_sent.lock().unwrap() < (MAX_WIRE_RESPONSE_BYTES / (512 * 1024)) + 200);
    });
}

#[test]
fn bounded_deserializer_rejects_oversized_entries_array() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    rt.block_on(async {
        let entries: Vec<Value> = (0..201)
            .map(|i| json!({ "kind": "delete", "path": format!("f{i:04}.txt") }))
            .collect();
        let mut body = valid_export_body();
        body["entries"] = Value::Array(entries);
        let (addr, _, server) = spawn_json_server(vec![(200, body.to_string())]).await;
        let cfg = test_config(addr);
        let req = ExportChangesReq {
            max_entries: 200,
            ..sample_req()
        };
        let err = export_changes_direct(&cfg, &req).await.unwrap_err();
        assert_eq!(err.code, "payload_too_large");
        let _ = server.await;
    });
}

#[test]
fn rejects_malformed_head_sha_unsorted_duplicate_and_identity_mismatch() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    rt.block_on(async {
        let mut bad_head = valid_export_body();
        bad_head["head_sha"] = json!("not-a-valid-sha");
        let mut unsorted = valid_export_body();
        unsorted["entries"] = json!([
            { "kind": "delete", "path": "z.txt" },
            { "kind": "delete", "path": "a.txt" }
        ]);
        let mut dup = valid_export_body();
        dup["entries"] = json!([
            { "kind": "delete", "path": "a.txt" },
            { "kind": "delete", "path": "a.txt" }
        ]);
        let mut padded_gen = valid_export_body();
        padded_gen["generation"] = json!("boot-1 ");
        let mut bad_empty = valid_export_body();
        bad_empty["entries"] = json!([]);

        let (addr, _, server) = spawn_json_server(vec![
            (200, bad_head.to_string()),
            (200, unsorted.to_string()),
            (200, dup.to_string()),
            (200, padded_gen.to_string()),
            (200, bad_empty.to_string()),
        ])
        .await;
        let cfg = test_config(addr);
        let req = sample_req();
        assert_eq!(
            export_changes_direct(&cfg, &req).await.unwrap_err().code,
            "cloudflare_decode"
        );
        assert_eq!(
            export_changes_direct(&cfg, &req).await.unwrap_err().code,
            "cloudflare_decode"
        );
        assert_eq!(
            export_changes_direct(&cfg, &req).await.unwrap_err().code,
            "cloudflare_decode"
        );
        assert_eq!(
            export_changes_direct(&cfg, &req).await.unwrap_err().code,
            "sandbox_generation_changed"
        );
        assert_eq!(
            export_changes_direct(&cfg, &req).await.unwrap_err().code,
            "cloudflare_decode"
        );
        let _ = server.await;
    });
}
