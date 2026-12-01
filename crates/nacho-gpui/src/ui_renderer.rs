use gpui::{AnyElement, Context, Hsla, IntoElement, ParentElement as _, Styled as _, Window, div};
use nacho_contracts::ui::{UiNode, UiTone};

use crate::app::NachoApp;
use crate::render_content::render_content_node;
use crate::render_controls::render_control_node;
use crate::render_layout::render_layout_node;
use crate::theme::NachoPalette;

pub struct RenderCtx<'a, 'b> {
    pub app: &'a mut NachoApp,
    pub window: &'a mut Window,
    pub cx: &'a mut Context<'b, NachoApp>,
    pub palette: NachoPalette,
    pub suppress_animations: bool,
    pub overlays: Option<Vec<AnyElement>>,
}

pub fn render_ui_root(
    app: &mut NachoApp,
    root: &UiNode,
    palette: NachoPalette,
    window: &mut Window,
    cx: &mut Context<'_, NachoApp>,
) -> (AnyElement, Vec<AnyElement>) {
    let mut rctx = RenderCtx {
        app,
        window,
        cx,
        palette,
        suppress_animations: false,
        overlays: Some(Vec::new()),
    };
    let content = div()
        .size_full()
        .overflow_hidden()
        .bg(palette.canvas)
        .text_color(palette.text)
        .child(render_node(&mut rctx, root, "root"))
        .into_any_element();
    (content, rctx.overlays.unwrap_or_default())
}

pub fn render_node(rctx: &mut RenderCtx<'_, '_>, node: &UiNode, path: &str) -> AnyElement {
    match node {
        UiNode::Box { .. }
        | UiNode::Clickable { .. }
        | UiNode::Scroll { .. }
        | UiNode::Overlay { .. }
        | UiNode::SplitPane { .. }
        | UiNode::Spacer
        | UiNode::Column { .. }
        | UiNode::Row { .. }
        | UiNode::Grid { .. }
        | UiNode::Card { .. }
        | UiNode::Divider => render_layout_node(rctx, node, path),
        UiNode::Text { .. }
        | UiNode::SelectableText { .. }
        | UiNode::RichText { .. }
        | UiNode::Markdown { .. }
        | UiNode::Icon { .. }
        | UiNode::Image { .. }
        | UiNode::Avatar { .. }
        | UiNode::StatusDot { .. }
        | UiNode::Badge { .. }
        | UiNode::Code { .. }
        | UiNode::DiffView { .. }
        | UiNode::KeyValue { .. }
        | UiNode::Progress { .. }
        | UiNode::Spinner { .. }
        | UiNode::ImageGallery { .. }
        | UiNode::FilePreview { .. } => render_content_node(rctx, node),
        UiNode::Dropdown { .. }
        | UiNode::Button { .. }
        | UiNode::ActionButton { .. }
        | UiNode::ListItem { .. }
        | UiNode::ToggleSwitch { .. }
        | UiNode::Collapsible { .. }
        | UiNode::TextInput { .. }
        | UiNode::Composer { .. }
        | UiNode::WindowControls => render_control_node(rctx, node, path),
    }
}

pub fn render_children(
    rctx: &mut RenderCtx<'_, '_>,
    children: &[UiNode],
    path: &str,
    tag: &str,
) -> Vec<AnyElement> {
    let mut rendered = Vec::with_capacity(children.len());
    for (idx, child) in children.iter().enumerate() {
        let child_path = format!("{path}-{tag}{idx}");
        rendered.push(render_node(rctx, child, &child_path));
    }
    rendered
}

pub fn tone_fg(tone: UiTone, palette: NachoPalette) -> Hsla {
    match tone {
        UiTone::Default => palette.text,
        UiTone::Accent => palette.accent,
        UiTone::Muted => palette.muted,
        UiTone::Success => palette.active_fg,
        UiTone::Warning => palette.pending_fg,
        UiTone::Danger => palette.failed_fg,
    }
}

pub fn tone_dot_color(tone: UiTone, palette: NachoPalette) -> Hsla {
    match tone {
        UiTone::Default | UiTone::Muted => palette.muted,
        UiTone::Accent => palette.accent,
        UiTone::Success => palette.active_fg,
        UiTone::Warning => palette.pending_fg,
        UiTone::Danger => palette.failed_fg,
    }
}

pub fn tone_badge_colors(tone: UiTone, palette: NachoPalette) -> (Hsla, Hsla) {
    match tone {
        UiTone::Default => (palette.text, palette.card),
        UiTone::Accent => (palette.accent, palette.accent_soft),
        UiTone::Muted => (palette.muted, palette.panel),
        UiTone::Success => (palette.active_fg, palette.active_bg),
        UiTone::Warning => (palette.pending_fg, palette.pending_bg),
        UiTone::Danger => (palette.failed_fg, palette.failed_bg),
    }
}

pub fn tone_card_colors(tone: UiTone, palette: NachoPalette) -> (Hsla, Hsla, Hsla) {
    match tone {
        UiTone::Default => (palette.panel, palette.border, palette.text),
        UiTone::Accent => (palette.accent_soft, palette.accent, palette.accent),
        UiTone::Muted => (palette.card, palette.border, palette.muted),
        UiTone::Success => (palette.active_bg, palette.active_fg, palette.active_fg),
        UiTone::Warning => (palette.pending_bg, palette.pending_fg, palette.pending_fg),
        UiTone::Danger => (palette.failed_bg, palette.failed_fg, palette.failed_fg),
    }
}
