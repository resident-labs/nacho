use gpui::{
    AnyElement, FontWeight, HighlightStyle, Hsla, InteractiveElement as _, IntoElement,
    ParentElement as _, SharedString, StyleRefinement, Styled as _, div, img, px, relative, rems,
    rgba,
};
use gpui_component::text::{TextView, TextViewStyle};
use gpui_component::{Icon, h_flex, v_flex};
use nacho_contracts::ui::{
    AnimationEasing, AnimationKind, AnimationSpec, DiffLine, DiffLineKind, FontWeightSpec,
    TextSize, UiNode, UiTone,
};

use crate::render_anim::apply_animation;
use crate::theme::NachoPalette;
use crate::ui_renderer::{RenderCtx, tone_badge_colors, tone_dot_color, tone_fg};

pub fn render_content_node(rctx: &mut RenderCtx<'_, '_>, node: &UiNode) -> AnyElement {
    let palette = rctx.palette;
    match node {
        UiNode::Text { value, tone, bold } => render_text(value, *tone, *bold, palette),
        UiNode::SelectableText {
            id,
            value,
            size,
            tone,
        } => render_selectable_text(rctx, id, value, *size, *tone),
        UiNode::RichText { .. } => render_rich_text(node, palette),
        UiNode::Markdown {
            id,
            content,
            stream_smooth,
        } => render_markdown(rctx, id, content, *stream_smooth),
        UiNode::Icon {
            name,
            size,
            tone,
            color,
        } => render_icon(name, *size, *tone, color.as_deref(), palette),
        UiNode::Image { .. } => crate::remote_image::render_image_node(rctx, node),
        UiNode::Avatar {
            asset,
            size,
            rounded,
        } => render_avatar(rctx, asset, *size, *rounded),
        UiNode::StatusDot { tone, size } => render_status_dot(*tone, *size, palette),
        UiNode::Badge { label, tone } => render_badge(label, *tone, palette),
        UiNode::Code { value, language } => render_code(value, language.as_deref(), palette),
        UiNode::DiffView {
            path,
            additions,
            deletions,
            lines,
        } => render_diff_view(path, *additions, *deletions, lines, palette),
        UiNode::KeyValue { key, value } => render_key_value(key, value, palette),
        UiNode::Progress { value, max, label } => {
            render_progress(*value, *max, label.as_deref(), palette)
        }
        UiNode::Spinner { label, size } => render_spinner(rctx, label.as_deref(), *size, palette),
        UiNode::ImageGallery {
            id,
            images,
            thumb_size,
        } => crate::media::render_image_gallery(rctx, id, images, *thumb_size),
        UiNode::FilePreview { .. } => crate::file_preview::render_file_preview(rctx, node),
        _ => div().into_any_element(),
    }
}

fn render_text(value: &str, tone: UiTone, bold: bool, palette: NachoPalette) -> AnyElement {
    let mut el = div().min_w_0().text_xs().text_color(tone_fg(tone, palette));
    if bold {
        el = el.font_weight(FontWeight::SEMIBOLD);
    }
    el.child(value.to_owned()).into_any_element()
}

fn render_rich_text(node: &UiNode, palette: NachoPalette) -> AnyElement {
    let UiNode::RichText {
        value,
        size,
        tone,
        bold,
        mono,
        color,
        size_px,
        weight,
    } = node
    else {
        return div().into_any_element();
    };
    let fg = color
        .as_deref()
        .and_then(crate::theme::parse_hex_color)
        .unwrap_or_else(|| tone_fg(*tone, palette));
    let mut el = div().min_w_0().text_color(fg);
    el = if let Some(custom_px) = size_px {
        let px_val = f32::from(*custom_px).clamp(8.0, 96.0);
        el.text_size(px(px_val)).line_height(px(px_val * 1.35))
    } else {
        match size {
            TextSize::Xs => el.text_size(px(12.)).line_height(px(16.)),
            TextSize::Sm => el.text_size(px(13.)).line_height(px(18.)),
            TextSize::Base => el.text_size(px(14.)).line_height(px(20.)),
            TextSize::Lg => el.text_size(px(18.)).line_height(px(24.)),
            TextSize::Xl => el.text_size(px(28.)).line_height(px(34.)),
        }
    };
    if let Some(spec) = weight {
        el = el.font_weight(match spec {
            FontWeightSpec::Normal => FontWeight::NORMAL,
            FontWeightSpec::Medium => FontWeight::MEDIUM,
            FontWeightSpec::Semibold => FontWeight::SEMIBOLD,
            FontWeightSpec::Bold => FontWeight::BOLD,
        });
    } else if *bold {
        el = el.font_weight(if matches!(size, TextSize::Xl) {
            FontWeight::MEDIUM
        } else {
            FontWeight::SEMIBOLD
        });
    }
    if *mono {
        el = el.font_family("monospace");
    }
    el.child(value.clone()).into_any_element()
}

fn render_selectable_text(
    rctx: &mut RenderCtx<'_, '_>,
    id: &str,
    value: &str,
    size: TextSize,
    tone: UiTone,
) -> AnyElement {
    let mut el = div().min_w_0().text_color(tone_fg(tone, rctx.palette));
    el = match size {
        TextSize::Xs => el.text_size(px(12.)).line_height(px(17.)),
        TextSize::Sm => el.text_size(px(13.)).line_height(px(19.)),
        TextSize::Base => el.text_size(px(13.5)).line_height(px(20.5)),
        TextSize::Lg => el.text_size(px(17.)).line_height(px(23.)),
        TextSize::Xl => el.text_size(px(26.)).line_height(px(32.)),
    };
    let state = rctx.app.cached_text_view(id, value, false, rctx.cx);
    el.child(TextView::new(&state).selectable(true))
        .into_any_element()
}

pub fn escape_plain_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\n' => out.push_str("<br/>"),
            '\r' => {}
            other => out.push(other),
        }
    }
    out
}

pub fn build_markdown_style(palette: NachoPalette) -> TextViewStyle {
    let mut code_block = StyleRefinement::default();
    code_block.text.font_size = Some(px(12.).into());
    code_block.text.line_height = Some(px(18.).into());
    let inline_code = HighlightStyle {
        background_color: Some(palette.code_bg),
        ..HighlightStyle::default()
    };
    TextViewStyle {
        paragraph_gap: rems(0.55),
        heading_base_font_size: px(13.5),
        is_dark: palette.canvas.l < 0.5,
        ..TextViewStyle::default()
    }
    .heading_font_size(|level, _| match level {
        1 => px(17.),
        2 => px(15.5),
        3 => px(14.5),
        _ => px(13.5),
    })
    .code_block(code_block)
    .inline_code(inline_code)
}

pub(crate) fn render_markdown(
    rctx: &mut RenderCtx<'_, '_>,
    id: &str,
    content: &str,
    stream_smooth: bool,
) -> AnyElement {
    let streamed;
    let displayed = if stream_smooth {
        streamed = rctx.app.smooth_stream_text(content, rctx.cx);
        streamed.as_str()
    } else {
        content
    };
    let style = rctx.app.markdown_style.clone();
    let state = rctx.app.cached_text_view(id, displayed, true, rctx.cx);
    div()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .text_size(px(13.5))
        .line_height(px(20.5))
        .text_color(rctx.palette.text)
        .child(TextView::new(&state).style(style).selectable(true))
        .into_any_element()
}

fn render_icon(
    name: &str,
    size: Option<u16>,
    tone: UiTone,
    color: Option<&str>,
    palette: NachoPalette,
) -> AnyElement {
    let px_size = px(f32::from(size.unwrap_or(16)));
    let fg = color
        .and_then(crate::theme::parse_hex_color)
        .unwrap_or_else(|| tone_fg(tone, palette));
    Icon::empty()
        .path(crate::assets::resolve_icon_path(name))
        .size(px_size)
        .text_color(fg)
        .into_any_element()
}

fn render_avatar(
    rctx: &RenderCtx<'_, '_>,
    _asset: &str,
    size: Option<u16>,
    rounded: Option<u16>,
) -> AnyElement {
    let raw_size = size.unwrap_or(24);
    let px_size = px(f32::from(raw_size));
    let px_round = px(f32::from(rounded.unwrap_or(if raw_size >= 40 { 12 } else { 6 })));
    img(rctx.app.logo_image.clone())
        .size(px_size)
        .rounded(px_round)
        .flex_shrink_0()
        .into_any_element()
}

fn render_status_dot(tone: UiTone, size: Option<u16>, palette: NachoPalette) -> AnyElement {
    let px_size = px(f32::from(size.unwrap_or(8)));
    div()
        .size(px_size)
        .rounded(px(99.))
        .flex_shrink_0()
        .bg(tone_dot_color(tone, palette))
        .into_any_element()
}

fn render_badge(label: &str, tone: UiTone, palette: NachoPalette) -> AnyElement {
    let (fg, bg) = tone_badge_colors(tone, palette);
    let mut el = div()
        .flex_shrink_0()
        .px_1p5()
        .py_0p5()
        .rounded(px(5.))
        .bg(bg)
        .text_xs()
        .font_weight(FontWeight::MEDIUM)
        .text_color(fg);
    if matches!(tone, UiTone::Default | UiTone::Muted) {
        el = el.border_1().border_color(palette.border);
    }
    el.child(label.to_owned()).into_any_element()
}

pub(crate) fn render_code(value: &str, language: Option<&str>, palette: NachoPalette) -> AnyElement {
    let mut box_el = v_flex()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .gap_1()
        .p_2p5()
        .rounded(px(palette.radius))
        .bg(palette.code_bg)
        .border_1()
        .border_color(palette.border);
    if let Some(lang) = language.filter(|l| !l.trim().is_empty()) {
        box_el = box_el.child(
            div()
                .text_xs()
                .font_family("monospace")
                .font_weight(FontWeight::MEDIUM)
                .text_color(palette.muted)
                .child(lang.to_owned()),
        );
    }
    box_el
        .child(
            div()
                .w_full()
                .min_w_0()
                .font_family("monospace")
                .text_xs()
                .text_color(palette.text)
                .child(value.to_owned()),
        )
        .into_any_element()
}

fn render_diff_view(
    path: &str,
    additions: u32,
    deletions: u32,
    lines: &[DiffLine],
    palette: NachoPalette,
) -> AnyElement {
    let header = render_diff_header(path, additions, deletions, palette);
    let rows: Vec<AnyElement> = lines
        .iter()
        .map(|line| render_diff_line(line, palette))
        .collect();

    v_flex()
        .w_full()
        .min_w_0()
        .rounded(px(palette.radius))
        .border_1()
        .border_color(palette.border)
        .overflow_hidden()
        .child(header)
        .child(
            v_flex()
                .w_full()
                .min_w_0()
                .py_1()
                .bg(palette.code_bg)
                .children(rows),
        )
        .into_any_element()
}

fn render_diff_header(
    path: &str,
    additions: u32,
    deletions: u32,
    palette: NachoPalette,
) -> AnyElement {
    let left = h_flex()
        .items_center()
        .gap_2()
        .min_w_0()
        .child(
            Icon::empty()
                .path("icons/file-code.svg")
                .size(px(14.))
                .text_color(palette.muted),
        )
        .child(
            div()
                .text_xs()
                .font_family("monospace")
                .text_color(palette.text)
                .truncate()
                .child(path.to_owned()),
        );
    let right = h_flex()
        .items_center()
        .gap_2()
        .flex_shrink_0()
        .child(
            div()
                .text_xs()
                .font_family("monospace")
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(palette.active_fg)
                .child(format!("+{additions}")),
        )
        .child(
            div()
                .text_xs()
                .font_family("monospace")
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(palette.failed_fg)
                .child(format!("-{deletions}")),
        );
    h_flex()
        .items_center()
        .justify_between()
        .gap_3()
        .px_3()
        .py_2()
        .bg(palette.panel)
        .border_b_1()
        .border_color(palette.border)
        .child(left)
        .child(right)
        .into_any_element()
}

fn diff_line_style(kind: DiffLineKind, palette: NachoPalette) -> (Hsla, Hsla, &'static str, Hsla, Hsla) {
    match kind {
        DiffLineKind::Add => (
            palette.active_fg,
            rgba(0x10B98118).into(),
            "+",
            palette.active_fg,
            palette.text,
        ),
        DiffLineKind::Remove => (
            palette.failed_fg,
            rgba(0xF43F5E18).into(),
            "-",
            palette.failed_fg,
            palette.text,
        ),
        DiffLineKind::Context => (
            gpui::transparent_black(),
            gpui::transparent_black(),
            " ",
            palette.muted,
            palette.muted,
        ),
    }
}

fn render_diff_line(line: &DiffLine, palette: NachoPalette) -> AnyElement {
    let (gutter, row_bg, sigil, sigil_fg, text_fg) = diff_line_style(line.kind, palette);
    let line_no = line.line_no.map(|n| n.to_string()).unwrap_or_default();

    h_flex()
        .w_full()
        .items_start()
        .gap_2()
        .pr_3()
        .py_0p5()
        .bg(row_bg)
        .border_l(px(2.))
        .border_color(gutter)
        .child(
            div()
                .w(px(40.))
                .flex_shrink_0()
                .text_right()
                .font_family("monospace")
                .text_xs()
                .text_color(palette.muted)
                .child(line_no),
        )
        .child(
            div()
                .font_family("monospace")
                .text_xs()
                .text_color(sigil_fg)
                .flex_shrink_0()
                .child(sigil),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .font_family("monospace")
                .text_xs()
                .text_color(text_fg)
                .child(line.text.clone()),
        )
        .into_any_element()
}

fn render_key_value(key: &str, value: &str, palette: NachoPalette) -> AnyElement {
    h_flex()
        .items_center()
        .justify_between()
        .gap_3()
        .w_full()
        .child(div().text_xs().text_color(palette.muted).child(key.to_owned()))
        .child(
            div()
                .text_xs()
                .font_family("monospace")
                .text_color(palette.text)
                .child(value.to_owned()),
        )
        .into_any_element()
}

fn render_progress(
    value: u32,
    max: u32,
    label: Option<&str>,
    palette: NachoPalette,
) -> AnyElement {
    let ratio = if max == 0 {
        0.0
    } else {
        (f64::from(value) / f64::from(max)).clamp(0.0, 1.0) as f32
    };
    let header_left = label.unwrap_or("Progress").to_owned();
    let header_right = format!("{value}/{max}");
    v_flex()
        .gap_1()
        .w_full()
        .child(
            h_flex()
                .items_center()
                .justify_between()
                .child(div().text_xs().text_color(palette.muted).child(header_left))
                .child(
                    div()
                        .text_xs()
                        .font_family("monospace")
                        .text_color(palette.muted)
                        .child(header_right),
                ),
        )
        .child(
            div()
                .w_full()
                .h(px(6.))
                .rounded(px(99.))
                .bg(palette.card)
                .border_1()
                .border_color(palette.border)
                .overflow_hidden()
                .child(div().h_full().w(relative(ratio)).bg(palette.accent)),
        )
        .into_any_element()
}

fn render_spinner(
    rctx: &RenderCtx<'_, '_>,
    label: Option<&str>,
    size: Option<u16>,
    palette: NachoPalette,
) -> AnyElement {
    let icon_px = px(f32::from(size.unwrap_or(20).max(14)));
    let spinner = img(rctx.app.spinner_image.clone())
        .id("nacho-spinner-img")
        .size(icon_px)
        .flex_shrink_0();
    let mut row = h_flex().items_center().gap_2().child(spinner);
    if let Some(text) = label.filter(|l| !l.trim().is_empty()) {
        let pulse = AnimationSpec {
            kind: AnimationKind::Pulse,
            duration_ms: 1400,
            easing: AnimationEasing::EaseInOut,
            repeat: true,
            live: true,
        };
        let label_el = apply_animation(
            div().text_xs().text_color(palette.muted).child(text.to_owned()),
            SharedString::from(format!("spin-lbl-{text}")),
            Some(&pulse),
        );
        row = row.child(label_el);
    }
    let fade = AnimationSpec {
        kind: AnimationKind::FadeIn,
        duration_ms: 160,
        easing: AnimationEasing::EaseOut,
        repeat: false,
        live: true,
    };
    apply_animation(
        row,
        SharedString::from(format!("spin-row-{}", label.unwrap_or("default"))),
        Some(&fade),
    )
}
