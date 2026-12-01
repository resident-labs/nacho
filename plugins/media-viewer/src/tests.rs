use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use nacho_contracts::file_store::{AttachmentRef, PutFileReq};
use nacho_contracts::media_viewer::{
    MediaItem, OpenMediaViewerReq, RegisterPreviewerReq, SelectMediaReq, UnregisterPreviewerReq,
};
use nacho_contracts::services;
use nacho_contracts::storage::{KvDeleteReq, KvGetReq, KvGetRes, KvPutReq};
use nacho_contracts::ui::{UiActionReq, UiActionRes, UiNode, UiSurface};
use nacho_file_store_local::FileStoreLocalNativePlugin;
use nacho_kernel::{BoxFuture, Context, Kernel, KernelError, Manifest, Payload, PluginInstance};
use serde_json::{Value, json};

use crate::MediaViewerNativePlugin;

struct MemoryStorage {
    data: Mutex<HashMap<(String, String), Value>>,
}

impl MemoryStorage {
    fn new() -> Self {
        Self {
            data: Mutex::new(HashMap::new()),
        }
    }
}

impl PluginInstance for MemoryStorage {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.storage".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![services::STORAGE.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service(services::STORAGE)?;
            Ok(())
        })
    }

    fn unmount<'a>(&'a self) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move { Ok(()) })
    }

    fn invoke_service<'a>(
        &'a self,
        _service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            let mut guard = self.data.lock().unwrap_or_else(|e| e.into_inner());
            match method {
                "kv_get" => {
                    let req: KvGetReq = input.parse_json()?;
                    let value = guard.get(&(req.namespace, req.key)).cloned();
                    Payload::json(&KvGetRes { value })
                }
                "kv_put" => {
                    let req: KvPutReq = input.parse_json()?;
                    guard.insert((req.namespace, req.key), req.value);
                    Payload::json(&json!({ "ok": true }))
                }
                "kv_delete" => {
                    let req: KvDeleteReq = input.parse_json()?;
                    guard.remove(&(req.namespace, req.key));
                    Payload::json(&json!({ "ok": true }))
                }
                _ => Err(KernelError::plugin("unknown", method)),
            }
        })
    }
}

fn find_file_preview(node: &UiNode) -> Option<(String, bool, Option<String>)> {
    match node {
        UiNode::FilePreview {
            kind,
            rendered,
            preview_url,
            ..
        } => Some((kind.clone(), *rendered, preview_url.clone())),
        UiNode::Overlay { children, .. }
        | UiNode::Box { children, .. }
        | UiNode::Row { children, .. }
        | UiNode::Column { children, .. } => children.iter().find_map(find_file_preview),
        _ => None,
    }
}

async fn setup_stock_kernel(tag: &str) -> (Kernel, std::path::PathBuf) {
    let base = std::env::temp_dir().join(format!("nacho-mv-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let kernel = Kernel::new();
    kernel
        .register_plugin(Arc::new(MemoryStorage::new()), Payload::empty())
        .await
        .expect("mount storage");
    kernel
        .register_plugin(
            Arc::new(FileStoreLocalNativePlugin::new(
                base.join("files"),
                base.join("staging"),
            )),
            Payload::empty(),
        )
        .await
        .expect("mount file-store-local");
    kernel
        .register_plugin(Arc::new(MediaViewerNativePlugin::new()), Payload::empty())
        .await
        .expect("mount media-viewer");
    (kernel, base)
}

async fn put_file(kernel: &Kernel, name: &str, mime: &str, b64: &str) -> AttachmentRef {
    kernel
        .call_service(
            services::FILE_STORE,
            "put",
            Payload::json(&PutFileReq {
                scope_id: "sess_1".to_owned(),
                name: name.to_owned(),
                mime_type: mime.to_owned(),
                bytes_base64: Some(b64.to_owned()),
                staged_name: None,
            })
            .expect("req"),
        )
        .await
        .expect("put")
        .parse_json()
        .expect("ref")
}

async fn render_preview(kernel: &Kernel) -> UiNode {
    let surface: UiSurface = kernel
        .call_service(services::MEDIA_VIEWER, "render_ui", Payload::empty())
        .await
        .expect("render")
        .parse_json()
        .expect("surface");
    surface.root
}

#[tokio::test]
async fn stock_kernel_media_viewer_opens_toggles_and_closes() {
    let (kernel, base) = setup_stock_kernel("open").await;
    let md_ref = put_file(&kernel, "notes.md", "text/markdown", "IyBIZWxsbw==").await;
    let items = vec![MediaItem {
        url: format!("/files/{}", md_ref.id),
        file: md_ref,
        sender: Some("Alice".to_owned()),
        timestamp: Some("10:00".to_owned()),
    }];
    kernel
        .call_service(
            services::MEDIA_VIEWER,
            "open",
            Payload::json(&OpenMediaViewerReq { items, initial: 0 }).expect("open req"),
        )
        .await
        .expect("open");

    let root = render_preview(&kernel).await;
    assert!(matches!(root, UiNode::Overlay { .. }));
    assert_eq!(
        find_file_preview(&root),
        Some(("markdown".to_owned(), true, None))
    );

    kernel
        .call_service(services::MEDIA_VIEWER, "toggle_source", Payload::empty())
        .await
        .expect("toggle");
    assert_eq!(
        find_file_preview(&render_preview(&kernel).await),
        Some(("markdown".to_owned(), false, None))
    );

    kernel
        .call_service(services::MEDIA_VIEWER, "close", Payload::empty())
        .await
        .expect("close");
    assert_eq!(render_preview(&kernel).await, UiNode::Spacer);
    let _ = std::fs::remove_dir_all(&base);
}

async fn call_mv<T: serde::Serialize>(kernel: &Kernel, method: &str, req: &T) {
    kernel
        .call_service(
            services::MEDIA_VIEWER,
            method,
            Payload::json(req).expect("req"),
        )
        .await
        .expect(method);
}

#[tokio::test]
async fn custom_previewer_registers_and_falls_back_on_unregister() {
    let (kernel, base) = setup_stock_kernel("previewer").await;
    let deck_ref = put_file(
        &kernel,
        "slides.pptx",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "UEsDBAoAAA==",
    )
    .await;
    call_mv(
        &kernel,
        "register_previewer",
        &RegisterPreviewerReq {
            plugin_id: "community.office".to_owned(),
            extensions: vec!["pptx".to_owned()],
            mime_types: Vec::new(),
            preview_url: "/preview/office.html".to_owned(),
        },
    )
    .await;

    let items = vec![MediaItem {
        url: format!("/files/{}", deck_ref.id),
        file: deck_ref,
        sender: None,
        timestamp: None,
    }];
    call_mv(&kernel, "open", &OpenMediaViewerReq { items, initial: 0 }).await;
    call_mv(&kernel, "select", &SelectMediaReq { index: 0 }).await;
    assert_eq!(
        find_file_preview(&render_preview(&kernel).await),
        Some((
            "frame".to_owned(),
            true,
            Some("/preview/office.html".to_owned())
        ))
    );

    call_mv(
        &kernel,
        "unregister_plugin",
        &UnregisterPreviewerReq {
            plugin_id: "community.office".to_owned(),
        },
    )
    .await;
    assert_eq!(
        find_file_preview(&render_preview(&kernel).await),
        Some(("file".to_owned(), true, None))
    );
    let _ = std::fs::remove_dir_all(&base);
}

fn find_button_disabled(node: &UiNode, target_id: &str) -> Option<bool> {
    match node {
        UiNode::ActionButton { id, disabled, .. } if id == target_id => Some(*disabled),
        UiNode::Overlay { children, .. }
        | UiNode::Box { children, .. }
        | UiNode::Row { children, .. }
        | UiNode::Column { children, .. } => {
            children.iter().find_map(|c| find_button_disabled(c, target_id))
        }
        _ => None,
    }
}

#[tokio::test]
async fn ui_action_open_opens_viewer_and_disables_boundary_nav() {
    let (kernel, base) = setup_stock_kernel("ui-action-open").await;
    let first = put_file(&kernel, "a.md", "text/markdown", "IyBB").await;
    let second = put_file(&kernel, "b.md", "text/markdown", "IyBC").await;
    let payload = serde_json::to_value(&OpenMediaViewerReq {
        items: vec![
            MediaItem {
                url: format!("/files/{}", first.id),
                file: first,
                sender: None,
                timestamp: None,
            },
            MediaItem {
                url: format!("/files/{}", second.id),
                file: second,
                sender: None,
                timestamp: None,
            },
        ],
        initial: 0,
    })
    .expect("payload");
    let req = UiActionReq {
        surface_id: "feed".to_owned(),
        plugin_id: crate::ID.to_owned(),
        service: services::MEDIA_VIEWER.to_owned(),
        action_id: "open".to_owned(),
        payload,
    };
    let res: UiActionRes = kernel
        .call_service(
            services::MEDIA_VIEWER,
            "ui_action",
            Payload::json(&req).expect("req"),
        )
        .await
        .expect("ui_action")
        .parse_json()
        .expect("res");
    assert!(res.ok);
    assert_eq!(res.data["open"], json!(true));

    let root = render_preview(&kernel).await;
    assert_eq!(find_button_disabled(&root, "mv-prev"), Some(true));
    assert_eq!(find_button_disabled(&root, "mv-next"), Some(false));

    call_mv(&kernel, "select", &SelectMediaReq { index: 1 }).await;
    let root = render_preview(&kernel).await;
    assert_eq!(find_button_disabled(&root, "mv-prev"), Some(false));
    assert_eq!(find_button_disabled(&root, "mv-next"), Some(true));
    let _ = std::fs::remove_dir_all(&base);
}
