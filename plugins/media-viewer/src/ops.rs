use nacho_contracts::media_viewer::{
    MediaItem, OpenMediaViewerReq, RegisterPreviewerReq, SelectMediaReq, UnregisterPreviewerReq,
};
use nacho_contracts::topics;
use nacho_contracts::ui::{UiActionReq, UiActionRes};
use nacho_kernel::{Context, KernelError, Payload};
use serde_json::{Value, json};

use crate::render;
use crate::state::{self, PreviewerEntry, ViewerState};

pub(crate) async fn dispatch(
    ctx: &Context,
    method: &str,
    input: Payload,
) -> Result<Payload, KernelError> {
    match method {
        "open" => open(ctx, input).await,
        "close" => close(ctx).await,
        "select" => select(ctx, input).await,
        "toggle_source" => toggle_source(ctx).await,
        "register_previewer" => register_previewer(ctx, input).await,
        "unregister_plugin" => {
            let req: UnregisterPreviewerReq = input
                .parse_json()
                .map_err(|e| KernelError::plugin("invalid_request", e.to_string()))?;
            unregister_plugin(ctx, &req.plugin_id).await?;
            encode_ok(json!({ "unregistered": req.plugin_id }))
        }
        "render_ui" => render::render_surface(ctx).await,
        "ui_action" => ui_action(ctx, input).await,
        _ => Err(KernelError::plugin(
            "unknown_method",
            format!("unsupported media_viewer method {method}"),
        )),
    }
}

async fn open(ctx: &Context, input: Payload) -> Result<Payload, KernelError> {
    let req: OpenMediaViewerReq = input
        .parse_json()
        .map_err(|e| KernelError::plugin("invalid_request", e.to_string()))?;
    if req.items.is_empty() {
        state::clear_viewer(ctx).await?;
        emit_ui_updated(ctx).await;
        return encode_ok(json!({ "open": false }));
    }
    let index = req.initial.min(req.items.len().saturating_sub(1));
    let viewer = ViewerState {
        items: req.items,
        index,
        rendered: true,
    };
    state::save_viewer(ctx, &viewer).await?;
    emit_ui_updated(ctx).await;
    encode_ok(json!({ "open": true, "index": index }))
}

async fn close(ctx: &Context) -> Result<Payload, KernelError> {
    state::clear_viewer(ctx).await?;
    emit_ui_updated(ctx).await;
    encode_ok(json!({ "open": false }))
}

async fn select(ctx: &Context, input: Payload) -> Result<Payload, KernelError> {
    let req: SelectMediaReq = input
        .parse_json()
        .map_err(|e| KernelError::plugin("invalid_request", e.to_string()))?;
    let Some(mut viewer) = state::load_viewer(ctx).await? else {
        return encode_ok(json!({ "open": false }));
    };
    let next = req.index.min(viewer.items.len().saturating_sub(1));
    viewer.index = next;
    viewer.rendered = true;
    state::save_viewer(ctx, &viewer).await?;
    emit_ui_updated(ctx).await;
    encode_ok(json!({ "index": next }))
}

async fn step(ctx: &Context, delta: isize) -> Result<Payload, KernelError> {
    let Some(mut viewer) = state::load_viewer(ctx).await? else {
        return encode_ok(json!({ "open": false }));
    };
    let len = viewer.items.len() as isize;
    if len <= 1 {
        return encode_ok(json!({ "index": viewer.index }));
    }
    let next = (viewer.index as isize + delta).rem_euclid(len) as usize;
    viewer.index = next;
    viewer.rendered = true;
    state::save_viewer(ctx, &viewer).await?;
    emit_ui_updated(ctx).await;
    encode_ok(json!({ "index": next }))
}

async fn toggle_source(ctx: &Context) -> Result<Payload, KernelError> {
    let Some(mut viewer) = state::load_viewer(ctx).await? else {
        return encode_ok(json!({ "open": false }));
    };
    viewer.rendered = !viewer.rendered;
    let rendered = viewer.rendered;
    state::save_viewer(ctx, &viewer).await?;
    emit_ui_updated(ctx).await;
    encode_ok(json!({ "rendered": rendered }))
}

async fn register_previewer(ctx: &Context, input: Payload) -> Result<Payload, KernelError> {
    let req: RegisterPreviewerReq = input
        .parse_json()
        .map_err(|e| KernelError::plugin("invalid_request", e.to_string()))?;
    if req.plugin_id.trim().is_empty() || req.preview_url.trim().is_empty() {
        return Err(KernelError::plugin(
            "invalid_request",
            "plugin_id and preview_url are required",
        ));
    }
    let mut entries = state::load_previewers(ctx).await?;
    entries.retain(|entry| entry.plugin_id != req.plugin_id);
    entries.push(PreviewerEntry {
        plugin_id: req.plugin_id.clone(),
        extensions: req
            .extensions
            .into_iter()
            .map(|e| e.trim().trim_start_matches('.').to_ascii_lowercase())
            .filter(|e| !e.is_empty())
            .collect(),
        mime_types: req
            .mime_types
            .into_iter()
            .map(|m| m.trim().to_ascii_lowercase())
            .filter(|m| !m.is_empty())
            .collect(),
        preview_url: req.preview_url.trim().to_owned(),
    });
    state::save_previewers(ctx, &entries).await?;
    emit_ui_updated(ctx).await;
    encode_ok(json!({ "registered": req.plugin_id }))
}

pub(crate) async fn unregister_plugin(ctx: &Context, plugin_id: &str) -> Result<(), KernelError> {
    let mut entries = state::load_previewers(ctx).await?;
    let before = entries.len();
    entries.retain(|entry| entry.plugin_id != plugin_id);
    if entries.len() != before {
        state::save_previewers(ctx, &entries).await?;
        emit_ui_updated(ctx).await;
    }
    Ok(())
}

async fn ui_action(ctx: &Context, input: Payload) -> Result<Payload, KernelError> {
    let req: UiActionReq = input
        .parse_json()
        .map_err(|e| KernelError::plugin("invalid_request", e.to_string()))?;
    let action_res = match req.action_id.as_str() {
        "open" => {
            let payload = Payload::json(&req.payload)
                .map_err(|e| KernelError::plugin("encode", e.to_string()))?;
            let _ = open(ctx, payload).await?;
            ok_action(json!({ "open": true }))
        }
        "close" => {
            let _ = close(ctx).await?;
            ok_action(json!({ "open": false }))
        }
        "prev" => {
            let _ = step(ctx, -1).await?;
            ok_action(Value::Null)
        }
        "next" => {
            let _ = step(ctx, 1).await?;
            ok_action(Value::Null)
        }
        "toggle_source" => {
            let _ = toggle_source(ctx).await?;
            ok_action(Value::Null)
        }
        "select" => {
            let payload = Payload::json(&req.payload)
                .map_err(|e| KernelError::plugin("encode", e.to_string()))?;
            let _ = select(ctx, payload).await?;
            ok_action(Value::Null)
        }
        other => UiActionRes {
            ok: false,
            message: Some(format!("unsupported action {other}")),
            data: Value::Null,
        },
    };
    Payload::json(&action_res).map_err(|e| KernelError::plugin("encode", e.to_string()))
}

pub(crate) fn detect_preview_kind(
    item: &MediaItem,
    previewers: &[PreviewerEntry],
) -> (&'static str, Option<String>) {
    let ext = item
        .file
        .name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    let mime = item.file.mime_type.trim().to_ascii_lowercase();
    for entry in previewers {
        if (!ext.is_empty() && entry.extensions.iter().any(|e| e == &ext))
            || (!mime.is_empty() && entry.mime_types.iter().any(|m| m == &mime))
        {
            return ("frame", Some(entry.preview_url.clone()));
        }
    }
    if is_image(&mime, &ext) {
        return ("image", None);
    }
    if mime == "text/markdown" || matches!(ext.as_str(), "md" | "markdown") {
        return ("markdown", None);
    }
    if mime == "application/pdf" || ext == "pdf" {
        return ("pdf", None);
    }
    if is_code_ext(&ext) {
        return ("code", None);
    }
    if mime.starts_with("text/") || matches!(ext.as_str(), "txt" | "log" | "csv") {
        return ("text", None);
    }
    ("file", None)
}

fn is_image(mime: &str, ext: &str) -> bool {
    matches!(
        mime,
        "image/png" | "image/jpeg" | "image/jpg" | "image/webp" | "image/gif" | "image/svg+xml"
    ) || matches!(ext, "png" | "jpg" | "jpeg" | "webp" | "gif" | "svg")
}

fn is_code_ext(ext: &str) -> bool {
    matches!(
        ext,
        "rs" | "ts"
            | "tsx"
            | "js"
            | "jsx"
            | "py"
            | "go"
            | "sh"
            | "bash"
            | "zsh"
            | "json"
            | "toml"
            | "yaml"
            | "yml"
            | "css"
            | "html"
            | "htm"
            | "sql"
            | "c"
            | "h"
            | "cpp"
            | "hpp"
            | "java"
            | "rb"
            | "svelte"
            | "xml"
            | "ini"
            | "conf"
    )
}

fn ok_action(data: Value) -> UiActionRes {
    UiActionRes {
        ok: true,
        message: None,
        data,
    }
}

fn encode_ok(value: Value) -> Result<Payload, KernelError> {
    Payload::json(&value).map_err(|e| KernelError::plugin("encode", e.to_string()))
}

async fn emit_ui_updated(ctx: &Context) {
    if let Ok(payload) = Payload::json(&json!({})) {
        let _ = ctx.emit(topics::UI_UPDATED, payload).await;
    }
}
