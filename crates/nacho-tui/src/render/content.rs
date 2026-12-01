use nacho_contracts::ui::{DiffLine, DiffLineKind, FontWeightSpec, TextSize, UiNode, UiTone};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Gauge, Paragraph, Widget, Wrap};

use crate::icons;
use crate::markdown;
use crate::render::RenderCtx;
use crate::theme::parse_hex_color;

pub fn render(ctx: &mut RenderCtx<'_>, node: &UiNode, area: Rect, buf: &mut Buffer) {
    match node {
        UiNode::Text { value, tone, bold } => {
            render_text(
                ctx,
                TextStyle {
                    value,
                    tone: *tone,
                    bold: *bold,
                    color: None,
                },
                area,
                buf,
            );
        }
        UiNode::SelectableText { value, tone, .. } => {
            render_text(
                ctx,
                TextStyle {
                    value,
                    tone: *tone,
                    bold: false,
                    color: None,
                },
                area,
                buf,
            );
        }
        UiNode::RichText { .. } => render_rich_text(ctx, node, area, buf),
        UiNode::Markdown { content, .. } => render_markdown(ctx, content, area, buf),
        UiNode::Icon {
            name, tone, color, ..
        } => render_icon(ctx, (name, *tone, color.as_deref()), area, buf),
        UiNode::Badge { label, tone } => render_badge(ctx, label, *tone, area, buf),
        UiNode::Spinner { label, .. } => render_spinner(ctx, label.as_deref(), area, buf),
        UiNode::Code { value, language } => {
            render_code(ctx, value, language.as_deref(), area, buf);
        }
        UiNode::DiffView {
            path,
            additions,
            deletions,
            lines,
        } => render_diff(ctx, (path, *additions, *deletions, lines), area, buf),
        UiNode::KeyValue { key, value } => render_key_value(ctx, key, value, area, buf),
        UiNode::Progress { value, max, label } => {
            render_progress(ctx, (*value, *max, label.as_deref()), area, buf);
        }
        UiNode::Divider => render_divider(ctx, area, buf),
        _ => render_media_or_dot(ctx, node, area, buf),
    }
}

fn render_rich_text(ctx: &RenderCtx<'_>, node: &UiNode, area: Rect, buf: &mut Buffer) {
    let UiNode::RichText {
        value,
        size,
        tone,
        bold,
        color,
        weight,
        ..
    } = node
    else {
        return;
    };
    let is_bold = *bold
        || matches!(size, TextSize::Lg | TextSize::Xl)
        || matches!(weight, Some(FontWeightSpec::Semibold | FontWeightSpec::Bold));
    render_text(
        ctx,
        TextStyle {
            value,
            tone: *tone,
            bold: is_bold,
            color: color.as_deref(),
        },
        area,
        buf,
    );
}

fn render_media_or_dot(ctx: &RenderCtx<'_>, node: &UiNode, area: Rect, buf: &mut Buffer) {
    match node {
        UiNode::StatusDot { tone, .. } => {
            let style = Style::default()
                .fg(ctx.palette.tone(*tone))
                .bg(ctx.parent_bg);
            Paragraph::new("●").style(style).render(area, buf);
        }
        UiNode::Avatar { .. } => {
            let style = Style::default()
                .fg(ctx.palette.accent)
                .bg(ctx.parent_bg)
                .add_modifier(Modifier::BOLD);
            Paragraph::new("◈").style(style).render(area, buf);
        }
        UiNode::Image { alt, .. } => {
            let text = format!("[img: {}]", alt.as_deref().unwrap_or("image"));
            Paragraph::new(text)
                .style(Style::default().fg(ctx.palette.muted).bg(ctx.parent_bg))
                .render(area, buf);
        }
        UiNode::ImageGallery { images, .. } => {
            let names: Vec<&str> = images.iter().map(|img| img.name.as_str()).collect();
            let text = if names.is_empty() {
                "[images]".to_owned()
            } else {
                format!("[{}]", names.join(", "))
            };
            Paragraph::new(text)
                .style(Style::default().fg(ctx.palette.muted).bg(ctx.parent_bg))
                .render(area, buf);
        }
        UiNode::FilePreview { name, .. } => {
            let text = format!("[file: {name}]");
            Paragraph::new(text)
                .style(Style::default().fg(ctx.palette.muted).bg(ctx.parent_bg))
                .render(area, buf);
        }
        _ => {}
    }
}

struct TextStyle<'a> {
    value: &'a str,
    tone: UiTone,
    bold: bool,
    color: Option<&'a str>,
}

fn render_text(ctx: &RenderCtx<'_>, spec: TextStyle<'_>, area: Rect, buf: &mut Buffer) {
    let fg = spec
        .color
        .and_then(parse_hex_color)
        .unwrap_or_else(|| ctx.palette.tone(spec.tone));
    let mut style = Style::default().fg(fg).bg(ctx.parent_bg);
    if spec.bold {
        style = style.add_modifier(Modifier::BOLD);
    }
    if area.height <= 1 {
        let single =
            markdown::truncate(spec.value.lines().next().unwrap_or(""), usize::from(area.width));
        Paragraph::new(single).style(style).render(area, buf);
    } else {
        Paragraph::new(spec.value)
            .style(style)
            .wrap(Wrap { trim: false })
            .render(area, buf);
    }
}

fn render_markdown(ctx: &RenderCtx<'_>, content: &str, area: Rect, buf: &mut Buffer) {
    let lines = markdown::render_lines(content, area.width, &ctx.palette);
    Paragraph::new(lines)
        .style(Style::default().fg(ctx.palette.text).bg(ctx.parent_bg))
        .render(area, buf);
}

fn render_icon(
    ctx: &RenderCtx<'_>,
    spec: (&str, UiTone, Option<&str>),
    area: Rect,
    buf: &mut Buffer,
) {
    let (name, tone, color_hex) = spec;
    let fg = color_hex
        .and_then(parse_hex_color)
        .unwrap_or_else(|| ctx.palette.tone(tone));
    Paragraph::new(icons::glyph(name))
        .style(Style::default().fg(fg).bg(ctx.parent_bg))
        .render(area, buf);
}

fn render_badge(ctx: &RenderCtx<'_>, label: &str, tone: UiTone, area: Rect, buf: &mut Buffer) {
    let (fg, bg) = match tone {
        UiTone::Accent => (ctx.palette.accent, ctx.palette.accent_soft),
        UiTone::Success => (ctx.palette.success, ctx.palette.success_soft),
        UiTone::Warning => (ctx.palette.warning, ctx.palette.warning_soft),
        UiTone::Danger => (ctx.palette.danger, ctx.palette.danger_soft),
        UiTone::Muted => (ctx.palette.muted, ctx.palette.hover),
        UiTone::Default => (ctx.palette.text, ctx.palette.hover),
    };
    let text = markdown::truncate(&format!(" {label} "), usize::from(area.width));
    Paragraph::new(text)
        .style(Style::default().fg(fg).bg(bg).add_modifier(Modifier::BOLD))
        .render(area, buf);
}

fn render_spinner(ctx: &RenderCtx<'_>, label: Option<&str>, area: Rect, buf: &mut Buffer) {
    let frame = icons::spinner_glyph(ctx.state.spinner_frame);
    let mut spans = vec![Span::styled(
        frame.to_owned(),
        Style::default().fg(ctx.palette.accent).bg(ctx.parent_bg),
    )];
    if let Some(text) = label {
        spans.push(Span::styled(
            format!(" {text}"),
            Style::default().fg(ctx.palette.muted).bg(ctx.parent_bg),
        ));
    }
    Paragraph::new(Line::from(spans)).render(area, buf);
}

fn render_code(
    ctx: &RenderCtx<'_>,
    value: &str,
    language: Option<&str>,
    area: Rect,
    buf: &mut Buffer,
) {
    let title = language.unwrap_or("code");
    let block = Block::default()
        .title(format!(" {title} "))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(ctx.palette.border).bg(ctx.palette.code_bg))
        .style(Style::default().fg(ctx.palette.text).bg(ctx.palette.code_bg));
    let inner = block.inner(area);
    block.render(area, buf);
    Paragraph::new(value)
        .style(Style::default().fg(ctx.palette.text).bg(ctx.palette.code_bg))
        .render(inner, buf);
}

fn render_diff(
    ctx: &RenderCtx<'_>,
    spec: (&str, u32, u32, &[DiffLine]),
    area: Rect,
    buf: &mut Buffer,
) {
    let (path, additions, deletions, lines) = spec;
    let title = format!(" {path} (+{additions} -{deletions}) ");
    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(ctx.palette.border).bg(ctx.palette.code_bg))
        .style(Style::default().fg(ctx.palette.text).bg(ctx.palette.code_bg));
    let inner = block.inner(area);
    block.render(area, buf);
    let rendered: Vec<Line<'static>> = lines
        .iter()
        .take(usize::from(inner.height))
        .map(|line| diff_line(ctx, line))
        .collect();
    Paragraph::new(rendered)
        .style(Style::default().bg(ctx.palette.code_bg))
        .render(inner, buf);
}

fn diff_line(ctx: &RenderCtx<'_>, line: &DiffLine) -> Line<'static> {
    let (prefix, fg, bg) = match line.kind {
        DiffLineKind::Add => ("+", ctx.palette.success, ctx.palette.success_soft),
        DiffLineKind::Remove => ("-", ctx.palette.danger, ctx.palette.danger_soft),
        DiffLineKind::Context => (" ", ctx.palette.muted, ctx.palette.code_bg),
    };
    let num = line
        .line_no
        .map_or_else(|| "    ".to_owned(), |n| format!("{n:>4}"));
    Line::from(vec![
        Span::styled(
            format!("{num} {prefix} "),
            Style::default().fg(fg).bg(bg),
        ),
        Span::styled(line.text.clone(), Style::default().fg(fg).bg(bg)),
    ])
}

fn render_key_value(ctx: &RenderCtx<'_>, key: &str, value: &str, area: Rect, buf: &mut Buffer) {
    let line = Line::from(vec![
        Span::styled(
            format!("{key}: "),
            Style::default().fg(ctx.palette.muted).bg(ctx.parent_bg),
        ),
        Span::styled(
            value.to_owned(),
            Style::default().fg(ctx.palette.text).bg(ctx.parent_bg),
        ),
    ]);
    Paragraph::new(line).render(area, buf);
}

fn render_progress(
    ctx: &RenderCtx<'_>,
    spec: (u32, u32, Option<&str>),
    area: Rect,
    buf: &mut Buffer,
) {
    let (value, max, label) = spec;
    let ratio = if max == 0 {
        0.0
    } else {
        (f64::from(value) / f64::from(max)).clamp(0.0, 1.0)
    };
    let text = label.map_or_else(|| format!("{value}/{max}"), ToOwned::to_owned);
    Gauge::default()
        .ratio(ratio)
        .label(text)
        .gauge_style(Style::default().fg(ctx.palette.accent).bg(ctx.palette.hover))
        .render(area, buf);
}

fn render_divider(ctx: &RenderCtx<'_>, area: Rect, buf: &mut Buffer) {
    let line = "─".repeat(usize::from(area.width));
    Paragraph::new(line)
        .style(Style::default().fg(ctx.palette.border).bg(ctx.parent_bg))
        .render(area, buf);
}
