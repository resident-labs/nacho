use gpui::{
    AnyElement, App, FontWeight, Hsla, InteractiveElement as _, IntoElement, MouseButton,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, div, px,
};
use gpui_component::tooltip::Tooltip;
use gpui_component::{Icon, h_flex};
use nacho_contracts::ui::{ButtonVariant, UiActionReq, UiNode, UiTone};
use serde_json::Value;

use crate::app::NachoApp;
use crate::assets::resolve_icon_path;
use crate::theme::NachoPalette;
use crate::ui_renderer::RenderCtx;

struct ButtonStyle {
    bg: Hsla,
    hover_bg: Hsla,
    pressed_bg: Hsla,
    border: Option<Hsla>,
    hover_border: Option<Hsla>,
    fg: Hsla,
    icon_fg: Hsla,
    hover_fg: Hsla,
}

fn button_style(variant: ButtonVariant, palette: NachoPalette) -> ButtonStyle {
    match variant {
        ButtonVariant::Primary | ButtonVariant::CircleSend => ButtonStyle {
            bg: palette.accent,
            hover_bg: palette.accent_hover,
            pressed_bg: palette.accent,
            border: None,
            hover_border: None,
            fg: palette.accent_ink,
            icon_fg: palette.accent_ink,
            hover_fg: palette.accent_ink,
        },
        ButtonVariant::Secondary => ButtonStyle {
            bg: palette.card,
            hover_bg: palette.hover,
            pressed_bg: palette.pressed,
            border: Some(palette.border),
            hover_border: Some(palette.border_strong),
            fg: palette.text,
            icon_fg: palette.muted,
            hover_fg: palette.text,
        },
        ButtonVariant::Ghost | ButtonVariant::Icon => ButtonStyle {
            bg: gpui::transparent_black(),
            hover_bg: palette.hover,
            pressed_bg: palette.pressed,
            border: None,
            hover_border: None,
            fg: palette.muted,
            icon_fg: palette.muted,
            hover_fg: palette.text,
        },
        ButtonVariant::CompactIcon => ButtonStyle {
            bg: gpui::transparent_black(),
            hover_bg: palette.pressed,
            pressed_bg: palette.border_strong,
            border: Some(gpui::transparent_black()),
            hover_border: Some(palette.border_strong),
            fg: palette.muted,
            icon_fg: palette.muted,
            hover_fg: palette.text,
        },
        ButtonVariant::Danger | ButtonVariant::CircleStop => danger_button_style(palette),
    }
}

fn danger_button_style(palette: NachoPalette) -> ButtonStyle {
    ButtonStyle {
        bg: palette.failed_bg,
        hover_bg: Hsla {
            a: 0.26,
            ..palette.failed_fg
        },
        pressed_bg: Hsla {
            a: 0.34,
            ..palette.failed_fg
        },
        border: Some(Hsla {
            a: 0.32,
            ..palette.failed_fg
        }),
        hover_border: Some(Hsla {
            a: 0.55,
            ..palette.failed_fg
        }),
        fg: palette.failed_fg,
        icon_fg: palette.failed_fg,
        hover_fg: palette.failed_fg,
    }
}

pub(super) fn render_button(rctx: &mut RenderCtx<'_, '_>, node: &UiNode, path: &str) -> AnyElement {
    let UiNode::Button {
        label,
        action_id,
        tone,
        payload,
    } = node
    else {
        return div().into_any_element();
    };
    let req = UiActionReq {
        surface_id: String::new(),
        plugin_id: String::new(),
        service: String::new(),
        action_id: action_id.clone(),
        payload: payload.clone(),
    };
    let variant = match tone {
        UiTone::Accent => ButtonVariant::Primary,
        UiTone::Danger => ButtonVariant::Danger,
        UiTone::Muted => ButtonVariant::Ghost,
        UiTone::Default | UiTone::Success | UiTone::Warning => ButtonVariant::Secondary,
    };
    let style = button_style(variant, rctx.palette);
    let hover_border = style.hover_border;
    let mut el = h_flex()
        .id(SharedString::from(format!("ui-btn-{path}-{action_id}")))
        .h(px(28.))
        .px_2p5()
        .rounded(px(8.))
        .items_center()
        .justify_center()
        .bg(style.bg)
        .text_xs()
        .font_weight(FontWeight::MEDIUM)
        .text_color(style.fg)
        .cursor_pointer()
        .hover(move |s| {
            let s = s.bg(style.hover_bg).text_color(style.hover_fg);
            if let Some(border) = hover_border {
                s.border_color(border)
            } else {
                s
            }
        })
        .active(move |s| s.bg(style.pressed_bg))
        .child(label.clone());
    if let Some(border) = style.border {
        el = el.border_1().border_color(border);
    }
    el.on_click(rctx.cx.listener(move |this, _, _, cx| {
        this.dispatch_ui_action(req.clone(), cx);
    }))
    .into_any_element()
}

fn apply_button_interactions(
    el: gpui::Stateful<gpui::Div>,
    style: ButtonStyle,
) -> gpui::Stateful<gpui::Div> {
    el.cursor_pointer()
        .hover(move |s| {
            let s = s.bg(style.hover_bg).text_color(style.hover_fg);
            if let Some(border) = style.hover_border {
                s.border_color(border)
            } else {
                s
            }
        })
        .active(move |s| s.bg(style.pressed_bg))
}

pub(super) fn render_action_button(rctx: &mut RenderCtx<'_, '_>, node: &UiNode, path: &str) -> AnyElement {
    let UiNode::ActionButton {
        id,
        label,
        icon,
        tooltip,
        variant,
        service,
        plugin_id,
        action_id,
        payload,
        field_ids,
        disabled,
    } = node
    else {
        return div().into_any_element();
    };
    let base_req = UiActionReq {
        surface_id: id.clone(),
        plugin_id: plugin_id.clone(),
        service: service.clone(),
        action_id: action_id.clone(),
        payload: payload.clone(),
    };
    if matches!(*variant, ButtonVariant::CircleSend | ButtonVariant::CircleStop) {
        return render_circle_action(rctx, node, path, base_req, *variant);
    }
    let style = button_style(*variant, rctx.palette);
    let hover_group = SharedString::from(format!("act-grp-{id}-{path}"));
    let mut el = styled_action_shell(
        SharedString::from(format!("act-{id}-{path}")),
        *variant,
        label.is_none(),
        &style,
    )
    .group(hover_group.clone());
    if let Some(icon_name) = icon {
        let px_size = if *variant == ButtonVariant::CompactIcon { 12. } else { 14. };
        el = el.child(action_button_icon(icon_name, px_size, style.icon_fg, style.hover_fg, hover_group));
    }
    if let Some(text) = label {
        el = el.child(div().truncate().child(text.clone()));
    }
    el = apply_action_tooltip(el, tooltip.as_deref());
    if *disabled {
        return el.opacity(0.45).into_any_element();
    }
    bind_action_click(rctx, el, style, base_req, field_ids.clone())
}

fn bind_action_click(
    rctx: &mut RenderCtx<'_, '_>,
    el: gpui::Stateful<gpui::Div>,
    style: ButtonStyle,
    base_req: UiActionReq,
    field_ids: Vec<String>,
) -> AnyElement {
    apply_button_interactions(el, style)
        .on_mouse_down(MouseButton::Left, |_, window, _| {
            window.prevent_default();
        })
        .on_click(rctx.cx.listener(move |this, _, window, cx| {
            cx.stop_propagation();
            let mut req = base_req.clone();
            if !field_ids.is_empty() {
                req.payload = inject_fields(this, &req.payload, &field_ids, cx);
                this.clear_masked_fields(&field_ids, window, cx);
            }
            this.dispatch_ui_action(req, cx);
        }))
        .into_any_element()
}

fn apply_action_tooltip(
    el: gpui::Stateful<gpui::Div>,
    tooltip: Option<&str>,
) -> gpui::Stateful<gpui::Div> {
    match tooltip.filter(|t| !t.trim().is_empty()) {
        Some(tip) => {
            let tip_text = tip.to_owned();
            el.tooltip(move |window, cx| Tooltip::new(tip_text.clone()).build(window, cx))
        }
        None => el,
    }
}

pub(super) fn hover_icon_path(
    path: impl Into<SharedString>,
    size_px: f32,
    color: Hsla,
    hover_color: Hsla,
    group: SharedString,
) -> AnyElement {
    div()
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .text_color(color)
        .group_hover(group, move |s| s.text_color(hover_color))
        .child(Icon::empty().path(path).size(px(size_px)))
        .into_any_element()
}

fn action_button_icon(
    name: &str,
    size_px: f32,
    color: Hsla,
    hover_color: Hsla,
    group: SharedString,
) -> AnyElement {
    hover_icon_path(resolve_icon_path(name), size_px, color, hover_color, group)
}

fn styled_action_shell(
    id: SharedString,
    variant: ButtonVariant,
    icon_only: bool,
    style: &ButtonStyle,
) -> gpui::Stateful<gpui::Div> {
    let mut el = h_flex()
        .id(id)
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .gap_1p5()
        .bg(style.bg)
        .text_xs()
        .font_weight(FontWeight::MEDIUM)
        .text_color(style.fg);
    el = if variant == ButtonVariant::CompactIcon {
        el.size(px(22.)).rounded(px(6.))
    } else if icon_only {
        el.size(px(28.)).rounded(px(7.))
    } else if matches!(variant, ButtonVariant::Ghost | ButtonVariant::Icon) {
        el.h(px(28.)).px_2().rounded(px(7.))
    } else {
        el.h(px(30.)).px_2p5().rounded(px(8.))
    };
    if let Some(border) = style.border {
        el = el.border_1().border_color(border);
    }
    el
}

fn circle_action_colors(is_stop: bool, disabled: bool, palette: NachoPalette) -> (Hsla, Hsla, Hsla) {
    if disabled {
        return (palette.hover, palette.hover, palette.muted);
    }
    if is_stop {
        let hover = Hsla {
            a: 0.86,
            ..palette.failed_fg
        };
        return (palette.failed_fg, hover, palette.accent_ink);
    }
    (palette.accent, palette.accent_hover, palette.accent_ink)
}

fn render_circle_action(
    rctx: &mut RenderCtx<'_, '_>,
    node: &UiNode,
    path: &str,
    base_req: UiActionReq,
    variant: ButtonVariant,
) -> AnyElement {
    let UiNode::ActionButton {
        id,
        icon,
        tooltip,
        field_ids,
        disabled,
        ..
    } = node
    else {
        return div().into_any_element();
    };
    let is_stop = variant == ButtonVariant::CircleStop;
    let icon_name = icon
        .as_deref()
        .unwrap_or(if is_stop { "square" } else { "arrow-up" });
    let (bg, hover_bg, icon_color) = circle_action_colors(is_stop, *disabled, rctx.palette);
    let mut el = div()
        .id(SharedString::from(format!("send-{id}-{path}")))
        .size(px(30.))
        .rounded(px(99.))
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .bg(bg)
        .child(
            Icon::empty()
                .path(resolve_icon_path(icon_name))
                .size(px(if is_stop { 12. } else { 15. }))
                .text_color(icon_color),
        );
    el = apply_action_tooltip(el, tooltip.as_deref());
    if !*disabled {
        let field_ids = field_ids.clone();
        el = el
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .active(move |s| s.bg(bg).opacity(0.88))
            .on_click(rctx.cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                dispatch_circle_action(this, base_req.clone(), &field_ids, window, cx);
            }));
    }
    el.into_any_element()
}

fn dispatch_circle_action(
    app: &mut NachoApp,
    mut req: UiActionReq,
    field_ids: &[String],
    window: &mut gpui::Window,
    cx: &mut gpui::Context<NachoApp>,
) {
    if !field_ids.is_empty() {
        if app.composer_has_uploading_files(field_ids) {
            return;
        }
        let images = app.collect_composer_images(field_ids);
        req.payload = inject_fields(app, &req.payload, field_ids, cx);
        if images.is_empty() || app.composer_allows_images(field_ids) {
            app.clear_composer_fields(field_ids, window, cx);
        }
    }
    app.dispatch_ui_action(req, cx);
}

fn inject_fields(
    app: &NachoApp,
    base_payload: &Value,
    field_ids: &[String],
    cx: &App,
) -> Value {
    let fields = app.collect_field_values(field_ids, cx);
    let images = app.collect_composer_images(field_ids);
    let attachments = app.collect_composer_files(field_ids);
    let mut merged = match base_payload {
        Value::Object(map) => map.clone(),
        _ => serde_json::Map::new(),
    };
    merged.insert("fields".to_owned(), Value::Object(fields));
    if !images.is_empty()
        && let Ok(val) = serde_json::to_value(&images)
    {
        merged.insert("images".to_owned(), val);
    }
    if !attachments.is_empty()
        && let Ok(val) = serde_json::to_value(&attachments)
    {
        merged.insert("attachments".to_owned(), val);
    }
    Value::Object(merged)
}

