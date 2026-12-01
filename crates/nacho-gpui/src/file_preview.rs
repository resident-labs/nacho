use std::sync::Arc;

use gpui::{
    AnyElement, FontWeight, Image, InteractiveElement as _, IntoElement, ObjectFit,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, StyledImage as _,
    div, img, px,
};
use gpui_component::{Icon, h_flex, v_flex};
use nacho_contracts::ui::UiNode;

use crate::assets::resolve_icon_path;
use crate::media::{file_extension_badge, format_bytes, image_format_from_mime};
use crate::render_content::{render_code, render_markdown};
use crate::theme::NachoPalette;
use crate::ui_renderer::RenderCtx;

const TEXT_PREVIEW_BYTES: usize = 262_144;
const IMAGE_PREVIEW_MAX_BYTES: usize = 12 * 1024 * 1024;

#[derive(Clone)]
pub enum FilePreviewContent {
    Loading,
    Image(Arc<Image>),
    Text(String),
    Failed,
}

#[derive(Clone)]
pub struct CachedFilePreview {
    pub url: String,
    pub kind: String,
    pub content: FilePreviewContent,
}

struct PreviewSpec<'a> {
    id: &'a str,
    url: &'a str,
    name: &'a str,
    mime_type: &'a str,
    size_bytes: u64,
    kind: &'a str,
    rendered: bool,
}

pub fn render_file_preview(rctx: &mut RenderCtx<'_, '_>, node: &UiNode) -> AnyElement {
    let UiNode::FilePreview {
        id,
        url,
        name,
        mime_type,
        size_bytes,
        kind,
        rendered,
        ..
    } = node
    else {
        return div().into_any_element();
    };
    let spec = PreviewSpec {
        id,
        url,
        name,
        mime_type,
        size_bytes: *size_bytes,
        kind: if kind.is_empty() { "file" } else { kind.as_str() },
        rendered: *rendered,
    };
    if !matches!(spec.kind, "image" | "markdown" | "code" | "text") {
        return render_external_card(rctx, &spec, "Open externally or save to view this file.");
    }
    let state = ensure_loaded(rctx, &spec);
    match state {
        FilePreviewContent::Loading => render_status_box("Loading...", rctx.palette),
        FilePreviewContent::Failed => render_external_card(rctx, &spec, "Could not load preview."),
        FilePreviewContent::Image(image) => render_image_preview(image, rctx.palette),
        FilePreviewContent::Text(text) => render_text_preview(rctx, &spec, &text),
    }
}

fn ensure_loaded(rctx: &mut RenderCtx<'_, '_>, spec: &PreviewSpec<'_>) -> FilePreviewContent {
    if let Some(existing) = rctx.app.file_previews.get(spec.id)
        && existing.url == spec.url
        && existing.kind == spec.kind
    {
        return existing.content.clone();
    }
    rctx.app.file_previews.insert(
        spec.id.to_owned(),
        CachedFilePreview {
            url: spec.url.to_owned(),
            kind: spec.kind.to_owned(),
            content: FilePreviewContent::Loading,
        },
    );
    spawn_preview_fetch(rctx, spec);
    FilePreviewContent::Loading
}

fn spawn_preview_fetch(rctx: &mut RenderCtx<'_, '_>, spec: &PreviewSpec<'_>) {
    let Some(transport) = rctx.app.transport.clone() else {
        return;
    };
    let runtime = rctx.app.runtime.clone();
    let id = spec.id.to_owned();
    let url = spec.url.to_owned();
    let kind = spec.kind.to_owned();
    let mime = spec.mime_type.to_owned();
    let max_bytes = if kind == "image" {
        Some(IMAGE_PREVIEW_MAX_BYTES)
    } else {
        Some(TEXT_PREVIEW_BYTES)
    };
    let handle = runtime.spawn(async move {
        let bytes = transport.fetch_file_bytes(&url, max_bytes).await.ok()?;
        if kind == "image" {
            let format = image_format_from_mime(&mime)?;
            Some(FilePreviewContent::Image(Arc::new(Image::from_bytes(
                format, bytes,
            ))))
        } else {
            let text = String::from_utf8_lossy(&bytes).into_owned();
            Some(FilePreviewContent::Text(text))
        }
    });
    let expected_url = spec.url.to_owned();
    rctx.cx
        .spawn(async move |this, cx| {
            let content = handle
                .await
                .ok()
                .flatten()
                .unwrap_or(FilePreviewContent::Failed);
            let _ = this.update(cx, |this, cx| {
                if let Some(entry) = this.file_previews.get_mut(&id)
                    && entry.url == expected_url
                {
                    entry.content = content;
                    cx.notify();
                }
            });
        })
        .detach();
}

fn render_image_preview(image: Arc<Image>, palette: NachoPalette) -> AnyElement {
    div()
        .size_full()
        .min_h(px(260.))
        .flex()
        .items_center()
        .justify_center()
        .p_4()
        .bg(palette.panel)
        .child(
            img(image)
                .max_w(px(960.))
                .max_h(px(620.))
                .object_fit(ObjectFit::Contain),
        )
        .into_any_element()
}

fn render_text_preview(
    rctx: &mut RenderCtx<'_, '_>,
    spec: &PreviewSpec<'_>,
    text: &str,
) -> AnyElement {
    let body = if spec.kind == "markdown" && spec.rendered {
        render_markdown(rctx, spec.id, text, false)
    } else {
        let lang = spec
            .name
            .rsplit_once('.')
            .map(|(_, ext)| ext)
            .filter(|ext| !ext.is_empty());
        render_code(text, lang, rctx.palette)
    };
    div()
        .w_full()
        .min_h(px(240.))
        .p_5()
        .bg(rctx.palette.panel)
        .child(body)
        .into_any_element()
}

fn render_status_box(label: &str, palette: NachoPalette) -> AnyElement {
    div()
        .size_full()
        .min_h(px(240.))
        .flex()
        .items_center()
        .justify_center()
        .bg(palette.panel)
        .text_xs()
        .text_color(palette.muted)
        .child(label.to_owned())
        .into_any_element()
}

fn render_external_card(
    rctx: &mut RenderCtx<'_, '_>,
    spec: &PreviewSpec<'_>,
    reason: &str,
) -> AnyElement {
    let palette = rctx.palette;
    let url = spec.url.to_owned();
    let badge = div()
        .px_2p5()
        .py_1p5()
        .rounded(px(8.))
        .bg(palette.accent_soft)
        .text_xs()
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(palette.accent)
        .child(file_extension_badge(spec.name));
    let meta = format!("{} · {reason}", format_bytes(spec.size_bytes));
    let open_btn = h_flex()
        .id(SharedString::from(format!("fp-open-{}", spec.id)))
        .items_center()
        .gap_1p5()
        .px_3()
        .py_1p5()
        .rounded(px(8.))
        .bg(palette.accent)
        .text_xs()
        .font_weight(FontWeight::MEDIUM)
        .text_color(palette.accent_ink)
        .cursor_pointer()
        .hover(move |s| s.bg(palette.accent_hover))
        .on_click(move |_, _, cx| {
            if url.starts_with("http://") || url.starts_with("https://") {
                cx.open_url(&url);
            }
        })
        .child(
            Icon::empty()
                .path(resolve_icon_path("download"))
                .size(px(13.))
                .text_color(palette.accent_ink),
        )
        .child("Open externally / Save");
    v_flex()
        .size_full()
        .min_h(px(240.))
        .items_center()
        .justify_center()
        .gap_2p5()
        .p_6()
        .bg(palette.panel)
        .child(badge)
        .child(
            div()
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(palette.text)
                .child(spec.name.to_owned()),
        )
        .child(div().text_xs().text_color(palette.muted).child(meta))
        .child(open_btn)
        .into_any_element()
}
