#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Bytes;
use axum::http::StatusCode;
use nacho_contracts::file_store::{AttachmentRef, ResolveLocalRes};
use nacho_contracts::services;
use nacho_file_store_local::FileStoreLocalNativePlugin;
use nacho_host_local::{boot_full_kernel, build_router_with_staging_dir};
use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};
use tokio::net::TcpListener;

struct TempDirs {
    base: PathBuf,
    root: PathBuf,
    staging: PathBuf,
}

impl TempDirs {
    fn new(label: &str) -> Self {
        let mut rand = [0_u8; 8];
        getrandom::fill(&mut rand).expect("random");
        let suffix: String = rand.iter().map(|b| format!("{b:02x}")).collect();
        let base = std::env::temp_dir().join(format!("nacho-files-http-{label}-{suffix}"));
        let root = base.join("files");
        let staging = base.join("staging");
        fs::create_dir_all(&root).expect("create root");
        fs::create_dir_all(&staging).expect("create staging");
        Self {
            base,
            root,
            staging,
        }
    }
}

impl Drop for TempDirs {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

async fn spawn_router(router: axum::Router) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    addr
}

async fn spawn_with_file_store(
    label: &str,
    token: Option<&str>,
) -> (SocketAddr, TempDirs) {
    let dirs = TempDirs::new(label);
    let (kernel, rpc) = boot_full_kernel(None).await.expect("boot");
    let store = FileStoreLocalNativePlugin::new(&dirs.root, &dirs.staging);
    kernel
        .register_plugin(Arc::new(store), Payload::empty())
        .await
        .expect("mount file store");
    let router = build_router_with_staging_dir(
        kernel,
        rpc,
        token.map(str::to_owned),
        dirs.staging.clone(),
    );
    let addr = spawn_router(router).await;
    (addr, dirs)
}

#[tokio::test]
async fn files_routes_return_501_when_file_store_not_mounted() {
    let dirs = TempDirs::new("unmounted");
    let (kernel, rpc) = boot_full_kernel(None).await.expect("boot");
    let router = build_router_with_staging_dir(kernel, rpc, None, dirs.staging.clone());
    let addr = spawn_router(router).await;
    let client = reqwest::Client::new();

    let get_res = client
        .get(format!("http://{addr}/files/att_0123456789abcdef0123456789abcdef"))
        .send()
        .await
        .expect("get");
    assert_eq!(get_res.status(), StatusCode::NOT_IMPLEMENTED);

    let post_res = client
        .post(format!("http://{addr}/files"))
        .header("x-scope-id", "scope1")
        .header("x-file-name", "note.txt")
        .body("hello")
        .send()
        .await
        .expect("post");
    assert_eq!(post_res.status(), StatusCode::NOT_IMPLEMENTED);
}

#[tokio::test]
async fn upload_requires_bearer_auth_and_roundtrips_with_headers() {
    let (addr, _dirs) = spawn_with_file_store("roundtrip", Some("tok-1")).await;
    let client = reqwest::Client::new();

    let unauth = client
        .post(format!("http://{addr}/files"))
        .header("x-scope-id", "scope_a")
        .body("data")
        .send()
        .await
        .expect("unauth");
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    let upload = client
        .post(format!("http://{addr}/files"))
        .header("authorization", "Bearer tok-1")
        .header("x-scope-id", "scope_a")
        .header("x-file-name", "hello%20world.txt")
        .header("content-type", "text/plain")
        .body("0123456789abcdef")
        .send()
        .await
        .expect("upload");
    assert_eq!(upload.status(), StatusCode::OK);
    let att: AttachmentRef = upload.json().await.expect("attachment json");
    assert_eq!(att.name, "hello world.txt");
    assert_eq!(att.size_bytes, 16);

    let full = client
        .get(format!("http://{addr}/files/{}", att.id))
        .header("authorization", "Bearer tok-1")
        .send()
        .await
        .expect("full get");
    assert_eq!(full.status(), StatusCode::OK);
    assert_eq!(
        full.headers().get("cache-control").and_then(|v| v.to_str().ok()),
        Some("private, no-store")
    );
    assert_eq!(
        full.headers()
            .get("x-content-type-options")
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    assert_eq!(
        full.headers().get("accept-ranges").and_then(|v| v.to_str().ok()),
        Some("bytes")
    );
    assert!(full.headers().get("content-security-policy").is_none());
    assert_eq!(full.text().await.expect("body"), "0123456789abcdef");
}

#[tokio::test]
async fn range_request_returns_206_partial_content() {
    let (addr, _dirs) = spawn_with_file_store("range", None).await;
    let client = reqwest::Client::new();
    let att: AttachmentRef = client
        .post(format!("http://{addr}/files"))
        .header("x-scope-id", "scope_r")
        .header("x-file-name", "bytes.txt")
        .header("content-type", "text/plain")
        .body("0123456789abcdef")
        .send()
        .await
        .expect("upload")
        .json()
        .await
        .expect("json");

    let partial = client
        .get(format!("http://{addr}/files/{}", att.id))
        .header("range", "bytes=4-9")
        .send()
        .await
        .expect("range get");
    assert_eq!(partial.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        partial
            .headers()
            .get("content-range")
            .and_then(|v| v.to_str().ok()),
        Some("bytes 4-9/16")
    );
    assert_eq!(partial.text().await.expect("partial body"), "456789");
}

#[tokio::test]
async fn svg_receives_sandbox_csp_and_sanitized_download_disposition() {
    let (addr, _dirs) = spawn_with_file_store("svg_headers", None).await;
    let client = reqwest::Client::new();
    let svg_att: AttachmentRef = client
        .post(format!("http://{addr}/files"))
        .header("x-scope-id", "scope_b")
        .header("x-file-name", "bad%22%5C%0Aname%20%C3%A9.svg")
        .header("content-type", "image/svg+xml")
        .body("<svg/>")
        .send()
        .await
        .expect("svg upload")
        .json()
        .await
        .expect("svg json");
    let svg_res = client
        .get(format!("http://{addr}/files/{}?download=1", svg_att.id))
        .send()
        .await
        .expect("svg get");
    assert_eq!(svg_res.status(), StatusCode::OK);
    assert_eq!(
        svg_res
            .headers()
            .get("content-security-policy")
            .and_then(|v| v.to_str().ok()),
        Some("sandbox")
    );
    let disp = svg_res
        .headers()
        .get("content-disposition")
        .and_then(|v| v.to_str().ok())
        .expect("disposition");
    assert!(disp.starts_with("attachment; filename=\""));
    assert!(disp.contains("filename*=UTF-8''"));
    assert!(!disp.contains('\r') && !disp.contains('\n'));
    assert!(!disp.contains('\\'));
}

#[tokio::test]
async fn html_receives_sandbox_csp() {
    let (addr, _dirs) = spawn_with_file_store("html_headers", None).await;
    let client = reqwest::Client::new();
    let html_att: AttachmentRef = client
        .post(format!("http://{addr}/files"))
        .header("x-scope-id", "scope_b")
        .header("x-file-name", "page.html")
        .header("content-type", "text/html; charset=utf-8")
        .body("<h1>hi</h1>")
        .send()
        .await
        .expect("html upload")
        .json()
        .await
        .expect("html json");
    let html_res = client
        .get(format!("http://{addr}/files/{}", html_att.id))
        .send()
        .await
        .expect("html get");
    assert_eq!(
        html_res
            .headers()
            .get("content-security-policy")
            .and_then(|v| v.to_str().ok()),
        Some("sandbox")
    );
}

#[tokio::test]
async fn upload_allows_over_2mib_and_rejects_over_50mib() {
    let (addr, dirs) = spawn_with_file_store("limits", None).await;
    let client = reqwest::Client::new();

    let three_mib = vec![b'x'; 3 * 1024 * 1024];
    let ok_res = client
        .post(format!("http://{addr}/files"))
        .header("x-scope-id", "scope_c")
        .header("x-file-name", "three.bin")
        .body(three_mib)
        .send()
        .await
        .expect("3 mib upload");
    assert_eq!(ok_res.status(), StatusCode::OK);
    let att: AttachmentRef = ok_res.json().await.expect("3 mib json");
    assert_eq!(att.size_bytes, 3 * 1024 * 1024);

    let chunk = Bytes::from(vec![b'y'; 1024 * 1024]);
    let stream = futures_util::stream::iter((0..51).map(move |_| {
        Ok::<Bytes, std::io::Error>(chunk.clone())
    }));
    let too_big = client
        .post(format!("http://{addr}/files"))
        .header("x-scope-id", "scope_c")
        .header("x-file-name", "huge.bin")
        .body(reqwest::Body::wrap_stream(stream))
        .send()
        .await
        .expect("51 mib upload");
    assert_eq!(too_big.status(), StatusCode::PAYLOAD_TOO_LARGE);

    let leftover: Vec<_> = fs::read_dir(&dirs.staging)
        .expect("read staging")
        .flatten()
        .collect();
    assert!(leftover.is_empty());
}

struct SymlinkMockStore {
    host_path: String,
}

impl PluginInstance for SymlinkMockStore {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.symlink-store".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![services::FILE_STORE.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(services::FILE_STORE)?;
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        _service: &'a str,
        method: &'a str,
        _input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            if method == "resolve_local" {
                return Payload::json(&ResolveLocalRes {
                    host_path: self.host_path.clone(),
                    name: "link.txt".to_owned(),
                    mime_type: "text/plain".to_owned(),
                    size_bytes: 5,
                });
            }
            Err(KernelError::plugin("unknown_method", method))
        })
    }
}

#[cfg(unix)]
#[tokio::test]
async fn get_file_enforces_o_nofollow_on_symlinks() {
    use std::os::unix::fs::symlink;

    let dirs = TempDirs::new("nofollow");
    let target = dirs.base.join("target.txt");
    let link = dirs.base.join("link.txt");
    fs::write(&target, b"hello").expect("write target");
    symlink(&target, &link).expect("create symlink");

    let (kernel, rpc) = boot_full_kernel(None).await.expect("boot");
    let mock = SymlinkMockStore {
        host_path: link.to_string_lossy().into_owned(),
    };
    kernel
        .register_plugin(Arc::new(mock), Payload::empty())
        .await
        .expect("mount mock");
    let router = build_router_with_staging_dir(kernel, rpc, None, dirs.staging.clone());
    let addr = spawn_router(router).await;
    let res = reqwest::Client::new()
        .get(format!("http://{addr}/files/att_0123456789abcdef0123456789abcdef"))
        .send()
        .await
        .expect("get symlink");
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
}
