use nacho_contracts::media_viewer::MediaItem;
use nacho_contracts::services;
use nacho_contracts::ui::{
    Align, Axis, BorderSide, ButtonVariant, Justify, NodeStyle, OverflowMode, ShadowSize,
    SurfaceBg, TextSize, UiActionTarget, UiNode, UiSurface, UiTone,
};
use nacho_kernel::{Context, KernelError, Payload};
use serde_json::{Value, json};

use crate::ops::detect_preview_kind;
use crate::state::{self, ViewerState};
use crate::{ID, OVERLAY_PRIORITY};

const SURFACE_ID: &str = "nacho.media-viewer.overlay";

pub(crate) async fn render_surface(ctx: &Context) -> Result<Payload, KernelError> {
    let Some(viewer) = state::load_viewer(ctx).await? else {
        return encode_surface(UiNode::Spacer);
    };
    let previewers = state::load_previewers(ctx).await?;
    let idx = viewer.index.min(viewer.items.len().saturating_sub(1));
    let Some(item) = viewer.items.get(idx) else {
        return encode_surface(UiNode::Spacer);
    };
    let (kind, preview_url) = detect_preview_kind(item, &previewers);
    let modal = modal_panel(&viewer, item, idx, kind, preview_url);
    let overlay = UiNode::Overlay {
        id: "media-viewer-overlay".to_owned(),
        dim_backdrop: true,
        dismiss: Some(UiActionTarget {
            service: services::MEDIA_VIEWER.to_owned(),
            plugin_id: ID.to_owned(),
            action_id: "close".to_owned(),
            payload: Value::Null,
        }),
        children: vec![modal],
    };
    encode_surface(overlay)
}

fn encode_surface(root: UiNode) -> Result<Payload, KernelError> {
    let surface = UiSurface {
        id: SURFACE_ID.to_owned(),
        plugin_id: ID.to_owned(),
        service: services::MEDIA_VIEWER.to_owned(),
        priority: OVERLAY_PRIORITY,
        root,
    };
    Payload::json(&surface).map_err(|e| KernelError::plugin("encode", e.to_string()))
}

fn modal_panel(
    viewer: &ViewerState,
    item: &MediaItem,
    index: usize,
    kind: &str,
    preview_url: Option<String>,
) -> UiNode {
    let header = modal_header(item, kind, viewer.rendered);
    let stage = UiNode::Box {
        style: NodeStyle {
            axis: Axis::Vertical,
            flex_grow: Some(1),
            bg: Some(SurfaceBg::Panel),
            overflow: Some(OverflowMode::Hidden),
            ..NodeStyle::default()
        },
        children: vec![UiNode::FilePreview {
            id: format!("mv-preview-{}", item.file.id),
            url: item.url.clone(),
            name: item.file.name.clone(),
            mime_type: item.file.mime_type.clone(),
            size_bytes: item.file.size_bytes,
            kind: kind.to_owned(),
            rendered: viewer.rendered,
            preview_url,
        }],
    };
    let footer = modal_footer(item, index, viewer.items.len());
    UiNode::Box {
        style: NodeStyle {
            axis: Axis::Vertical,
            width: None,
            max_width: Some(1120),
            center_x: true,
            max_height_pct: Some(90),
            bg: Some(SurfaceBg::Card),
            border: Some(BorderSide::All),
            radius: Some(16),
            overflow: Some(OverflowMode::Hidden),
            shadow: Some(ShadowSize::Lg),
            ..NodeStyle::default()
        },
        children: vec![header, stage, footer],
    }
}

struct IconBtn<'a> {
    id: &'a str,
    icon: &'a str,
    tooltip: &'a str,
    service: &'a str,
    action_id: &'a str,
    payload: Value,
    disabled: bool,
}

fn modal_header(item: &MediaItem, kind: &str, rendered: bool) -> UiNode {
    let left = header_identity(item);
    let right = header_controls(item, kind, rendered);
    UiNode::Box {
        style: NodeStyle {
            axis: Axis::Horizontal,
            height: Some(48),
            padding_x: Some(16),
            gap: Some(8),
            align: Some(Align::Center),
            justify: Some(Justify::Between),
            border: Some(BorderSide::Bottom),
            ..NodeStyle::default()
        },
        children: vec![
            UiNode::Row {
                gap: 8,
                children: left,
            },
            UiNode::Row {
                gap: 4,
                children: right,
            },
        ],
    }
}

fn header_identity(item: &MediaItem) -> Vec<UiNode> {
    let title = item
        .sender
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&item.file.name);
    let mut left = vec![UiNode::RichText {
        value: title.to_owned(),
        size: TextSize::Sm,
        tone: UiTone::Default,
        bold: true,
        mono: false,
        color: None,
        size_px: None,
        weight: None,
    }];
    if let Some(ts) = item.timestamp.as_deref().filter(|t| !t.trim().is_empty()) {
        left.push(UiNode::RichText {
            value: ts.to_owned(),
            size: TextSize::Xs,
            tone: UiTone::Muted,
            bold: false,
            mono: false,
            color: None,
            size_px: None,
            weight: None,
        });
    }
    left
}

fn header_controls(item: &MediaItem, kind: &str, rendered: bool) -> Vec<UiNode> {
    let mut right = Vec::new();
    if kind == "markdown" {
        right.push(header_button(IconBtn {
            id: "mv-toggle-source",
            icon: if rendered { "code" } else { "eye" },
            tooltip: if rendered {
                "View source"
            } else {
                "View rendered"
            },
            service: services::MEDIA_VIEWER,
            action_id: "toggle_source",
            payload: Value::Null,
            disabled: false,
        }));
    }
    right.push(header_button(IconBtn {
        id: "mv-download",
        icon: "download",
        tooltip: "Download",
        service: "client.download",
        action_id: "download",
        payload: json!({ "url": item.url, "name": item.file.name }),
        disabled: false,
    }));
    right.push(header_button(IconBtn {
        id: "mv-close",
        icon: "x",
        tooltip: "Close",
        service: services::MEDIA_VIEWER,
        action_id: "close",
        payload: Value::Null,
        disabled: false,
    }));
    right
}

fn modal_footer(item: &MediaItem, index: usize, total: usize) -> UiNode {
    let size = format_bytes(item.file.size_bytes);
    let label = if total > 1 {
        format!("{} · {} · {} of {}", item.file.name, size, index + 1, total)
    } else {
        format!("{} · {}", item.file.name, size)
    };
    let mut children = Vec::new();
    if total > 1 {
        children.push(header_button(IconBtn {
            id: "mv-prev",
            icon: "chevron-left",
            tooltip: "Previous",
            service: services::MEDIA_VIEWER,
            action_id: "prev",
            payload: Value::Null,
            disabled: index == 0,
        }));
    }
    children.push(UiNode::RichText {
        value: label,
        size: TextSize::Xs,
        tone: UiTone::Muted,
        bold: false,
        mono: false,
        color: None,
        size_px: None,
        weight: None,
    });
    if total > 1 {
        children.push(header_button(IconBtn {
            id: "mv-next",
            icon: "chevron-right",
            tooltip: "Next",
            service: services::MEDIA_VIEWER,
            action_id: "next",
            payload: Value::Null,
            disabled: index + 1 >= total,
        }));
    }
    UiNode::Box {
        style: NodeStyle {
            axis: Axis::Horizontal,
            height: Some(40),
            padding_x: Some(16),
            gap: Some(10),
            align: Some(Align::Center),
            justify: Some(if total > 1 {
                Justify::Between
            } else {
                Justify::Center
            }),
            border: Some(BorderSide::Top),
            ..NodeStyle::default()
        },
        children,
    }
}

fn header_button(spec: IconBtn<'_>) -> UiNode {
    UiNode::ActionButton {
        id: spec.id.to_owned(),
        label: None,
        icon: Some(spec.icon.to_owned()),
        tooltip: Some(spec.tooltip.to_owned()),
        variant: ButtonVariant::Icon,
        service: spec.service.to_owned(),
        plugin_id: ID.to_owned(),
        action_id: spec.action_id.to_owned(),
        payload: spec.payload,
        field_ids: Vec::new(),
        disabled: spec.disabled,
    }
}

fn format_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        let mb = (bytes as f64) / (1024.0 * 1024.0);
        format!("{mb:.1} MB")
    } else if bytes >= 1024 {
        let kb = bytes.div_ceil(1024);
        format!("{kb} KB")
    } else {
        format!("{bytes} B")
    }
}
