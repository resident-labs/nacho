use std::io::Cursor;
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::*;
use crate::hydrate_repo::{
    CheckoutProbeState, HydrateRepoReq, HydrateRepoStatus, MAX_HYDRATE_ARCHIVE_BYTES,
    MAX_HYDRATE_RESPONSE_BYTES, ProbeRepoReq, hydrate_repo_direct, probe_repo_direct,
};

const BASE_COMMIT: &str = "1111111111111111111111111111111111111111";
const EXPECTED_TREE: &str = "2222222222222222222222222222222222222222";
const HEAD_SHA: &str = "3333333333333333333333333333333333333333";
const OTHER_TREE: &str = "4444444444444444444444444444444444444444";

fn sample_hydrate_req() -> HydrateRepoReq {
    HydrateRepoReq {
        session_id: "sess-1".to_owned(),
        repo_subpath: "owner/repo".to_owned(),
        branch: "feat/demo".to_owned(),
        base_commit: BASE_COMMIT.to_owned(),
        expected_tree_sha: EXPECTED_TREE.to_owned(),
        expected_generation: "boot-1".to_owned(),
        expected_workspace_id: "ws-1".to_owned(),
        git_user_name: Some("Alice".to_owned()),
        git_user_email: Some("alice@example.com".to_owned()),
    }
}

fn sample_probe_req() -> ProbeRepoReq {
    ProbeRepoReq {
        session_id: "sess-1".to_owned(),
        repo_subpath: "owner/repo".to_owned(),
        expected_base_tree_sha: EXPECTED_TREE.to_owned(),
        expected_generation: "boot-1".to_owned(),
        expected_workspace_id: "ws-1".to_owned(),
    }
}

pub(super) fn test_config(addr: std::net::SocketAddr) -> CloudflareConfig {
    CloudflareConfig {
        account: "acct".to_owned(),
        worker_url: format!("http://{addr}"),
        api_token: Some("tok-123".to_owned()),
    }
}

fn request_complete(buf: &[u8]) -> bool {
    let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
        return false;
    };
    let head = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
    if head.contains("transfer-encoding: chunked") {
        return buf[end + 4..].windows(5).any(|w| w == b"0\r\n\r\n");
    }
    let content_len = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    buf.len() >= end + 4 + content_len
}

pub(super) async fn spawn_http_server(
    responses: Vec<(u16, String)>,
) -> (
    std::net::SocketAddr,
    Arc<Mutex<Vec<Vec<u8>>>>,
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
            let mut req_buf = Vec::new();
            let mut tmp = [0_u8; 4096];
            loop {
                let n = sock.read(&mut tmp).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                req_buf.extend_from_slice(&tmp[..n]);
                if request_complete(&req_buf) {
                    break;
                }
            }
            seen_bg.lock().unwrap().push(req_buf);
            let extra = if (300..400).contains(&status) {
                "Location: http://127.0.0.1:9/redirected\r\n"
            } else {
                ""
            };
            let resp = format!(
                "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.shutdown().await;
        }
    });
    (addr, seen, handle)
}

fn hydrated_ok_json() -> String {
    json!({
        "status": "hydrated",
        "generation": "boot-1",
        "workspace_id": "ws-1",
        "repo_subpath": "owner/repo",
        "branch": "feat/demo",
        "head_sha": HEAD_SHA,
        "tree_sha": EXPECTED_TREE
    })
    .to_string()
}

fn probe_ok_json() -> String {
    json!({
        "generation": "boot-1",
        "workspace_id": "ws-1",
        "state": {
            "kind": "plain_checkout",
            "head_sha": HEAD_SHA,
            "has_expected_tree": true
        }
    })
    .to_string()
}

#[test]
fn hydrate_and_probe_roundtrip_over_loopback_http() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    rt.block_on(async {
        let (addr, seen, server) =
            spawn_http_server(vec![(200, hydrated_ok_json()), (200, probe_ok_json())]).await;
        let cfg = test_config(addr);
        let payload = vec![0x1f, 0x8b, 0x08, 0x00, 1, 2, 3, 4];
        let hyd = hydrate_repo_direct(&cfg, &sample_hydrate_req(), Cursor::new(payload.clone()))
            .await
            .expect("hydrate ok");
        assert_eq!(hyd.status, HydrateRepoStatus::Hydrated);
        assert_eq!(hyd.tree_sha, EXPECTED_TREE);

        let probe = probe_repo_direct(&cfg, &sample_probe_req())
            .await
            .expect("probe ok");
        assert_eq!(
            probe.state,
            CheckoutProbeState::PlainCheckout {
                head_sha: Some(HEAD_SHA.to_owned()),
                has_expected_tree: true
            }
        );

        server.await.unwrap();
        let captured = seen.lock().unwrap();
        assert_eq!(captured.len(), 2);
        let first = String::from_utf8_lossy(&captured[0]);
        assert!(first.starts_with("POST /compute/sessions/sess-1/hydrate/repo HTTP/1.1"));
        assert!(first.to_ascii_lowercase().contains("authorization: bearer tok-123"));
        assert!(first.to_ascii_lowercase().contains("content-type: application/gzip"));
        assert!(captured[0].windows(payload.len()).any(|w| w == payload.as_slice()));
        let second = String::from_utf8_lossy(&captured[1]);
        assert!(second.starts_with("POST /compute/sessions/sess-1/hydrate/probe HTTP/1.1"));
        assert!(!second.contains("\"session_id\""));
    });
}

#[test]
fn hydrate_enforces_streaming_cap_rejects_redirects_and_non_ascii_headers() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    rt.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let drain_addr = listener.local_addr().expect("addr");
        let drain_server = tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut sink = [0_u8; 8192];
                while sock.read(&mut sink).await.unwrap_or(0) > 0 {}
            }
        });
        let drain_cfg = test_config(drain_addr);
        let too_big_stream = tokio::io::repeat(0x41).take((MAX_HYDRATE_ARCHIVE_BYTES + 1) as u64);
        let err = hydrate_repo_direct(&drain_cfg, &sample_hydrate_req(), too_big_stream)
            .await
            .unwrap_err();
        assert_eq!(err.code, "payload_too_large");
        drain_server.await.unwrap();

        let mut bad_branch = sample_hydrate_req();
        bad_branch.branch = "feat/café".to_owned();
        let non_ascii = hydrate_repo_direct(&drain_cfg, &bad_branch, Cursor::new(vec![1, 2, 3]))
            .await
            .unwrap_err();
        assert_eq!(non_ascii.code, "invalid_input");

        let (addr, _seen, server) = spawn_http_server(vec![
            (302, String::new()),
            (
                200,
                json!({
                    "status": "hydrated",
                    "generation": "boot-1",
                    "workspace_id": "ws-1",
                    "repo_subpath": "owner/repo",
                    "branch": "feat/demo",
                    "head_sha": HEAD_SHA,
                    "tree_sha": OTHER_TREE
                })
                .to_string(),
            ),
            (200, "x".repeat(MAX_HYDRATE_RESPONSE_BYTES + 16)),
        ])
        .await;
        let srv_cfg = test_config(addr);
        let redir = probe_repo_direct(&srv_cfg, &sample_probe_req())
            .await
            .unwrap_err();
        assert_eq!(redir.code, "cloudflare_http");

        let mismatch =
            hydrate_repo_direct(&srv_cfg, &sample_hydrate_req(), Cursor::new(vec![1, 2, 3]))
                .await
                .unwrap_err();
        assert_eq!(mismatch.code, "tree_mismatch");

        let oversized_resp = probe_repo_direct(&srv_cfg, &sample_probe_req())
            .await
            .unwrap_err();
        assert_eq!(oversized_resp.code, "payload_too_large");
        server.await.unwrap();
    });
}
