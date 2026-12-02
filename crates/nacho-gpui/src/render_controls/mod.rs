mod buttons;
mod dropdown;
mod dropdown_fuzzy;
mod dropdown_list;
#[cfg(test)]
mod dropdown_list_tests;
mod inputs;

use gpui::{
    AnyElement, App, FontWeight, Hsla, InteractiveElement as _, IntoElement, MouseButton,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, div, px,
};
use gpui_component::switch::Switch;
use gpui_component::{Icon, Sizable as _, Size, h_flex, v_flex};
use nacho_contracts::ui::{
    AnimationEasing, AnimationKind, AnimationSpec, UiActionReq, UiNode, UiTone,
};
use serde_json::{Value, json};

use crate::assets::resolve_icon_path;
use crate::render_anim::{apply_animation, apply_collapse_animation};
use crate::theme::NachoPalette;
use crate::ui_renderer::{RenderCtx, render_children, tone_badge_colors, tone_fg};

use self::buttons::{hover_icon_path, render_action_button, render_button};
use self::dropdown::render_dropdown;
pub(crate) use self::dropdown::{dropdown_menu_shell, render_dropdown_anchor};
use self::inputs::render_text_input;

pub fn render_control_node(
    rctx: &mut RenderCtx<'_, '_>,
    node: &UiNode,
    path: &str,
) -> AnyElement {
    match node {
        UiNode::Dropdown { .. } => render_dropdown(rctx, node, path),
        UiNode::Button { .. } => render_button(rctx, node, path),
        UiNode::ActionButton { .. } => render_action_button(rctx, node, path),
        UiNode::ListItem { .. } => render_list_item(rctx, node, path),
        UiNode::ToggleSwitch { .. } => render_toggle_switch(rctx, node, path),
        UiNode::Collapsible { .. } => render_collapsible(rctx, node, path),
        UiNode::TextInput { .. } => render_text_input(rctx, node),
        UiNode::Composer { .. } => crate::render_composer::render_composer(rctx, node, path),
        UiNode::WindowControls => render_window_controls(rctx),
        _ => div().into_any_element(),
    }
}

fn render_window_controls(rctx: &mut RenderCtx<'_, '_>) -> AnyElement {
    if rctx.app.ui.layout.use_system_titlebar.unwrap_or(false) {
        return div().into_any_element();
    }
    let group = SharedString::from("window-traffic-lights");
    let close = traffic_dot(
        "win-close",
        gpui::rgb(0xFF5F56).into(),
        "×",
        group.clone(),
        rctx.cx.listener(|_, _, window, cx| {
            cx.stop_propagation();
            window.remove_window();
        }),
    );
    let minimize = traffic_dot(
        "win-minimize",
        gpui::rgb(0xFFBD2E).into(),
        "−",
        group.clone(),
        rctx.cx.listener(|_, _, window, cx| {
            cx.stop_propagation();
            window.minimize_window();
        }),
    );
    let zoom = traffic_dot(
        "win-zoom",
        gpui::rgb(0x27C93F).into(),
        "+",
        group.clone(),
        rctx.cx.listener(|_, _, window, cx| {
            cx.stop_propagation();
            window.zoom_window();
        }),
    );
    h_flex()
        .group(group)
        .items_center()
        .gap(px(7.))
        .pr_1()
        .flex_shrink_0()
        .children([close, minimize, zoom])
        .into_any_element()
}

fn traffic_dot(
    id: &'static str,
    color: Hsla,
    glyph: &'static str,
    group: SharedString,
    handler: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut App) + 'static,
) -> AnyElement {
    let glyph_color: Hsla = gpui::rgba(0x000000A8).into();
    div()
        .id(id)
        .size(px(12.))
        .rounded(px(99.))
        .bg(color)
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .on_mouse_down(MouseButton::Left, |_, window, _| {
            window.prevent_default();
        })
        .on_click(handler)
        .child(
            div()
                .text_size(px(9.))
                .line_height(px(9.))
                .font_weight(FontWeight::BOLD)
                .text_color(glyph_color)
                .opacity(0.0)
                .group_hover(group, |s| s.opacity(1.0))
                .child(glyph),
        )
        .into_any_element()
}


fn list_item_shell(
    id: SharedString,
    group_id: SharedString,
    active: bool,
    palette: NachoPalette,
) -> gpui::Stateful<gpui::Div> {
    let hover_bg = if active { palette.hover } else { palette.card };
    let hover_border = if active {
        palette.border_strong
    } else {
        gpui::transparent_black()
    };
    h_flex()
        .id(id)
        .group(group_id)
        .w_full()
        .min_w_0()
        .min_h(px(36.))
        .overflow_hidden()
        .items_center()
        .gap_2()
        .px_2p5()
        .py_1p5()
        .rounded(px(7.))
        .border_1()
        .border_color(if active {
            palette.border_strong
        } else {
            gpui::transparent_black()
        })
        .cursor_pointer()
        .bg(if active {
            palette.hover
        } else {
            gpui::transparent_black()
        })
        .hover(move |s| s.bg(hover_bg).border_color(hover_border))
        .active(move |s| s.bg(palette.pressed))
}

fn render_list_item(rctx: &mut RenderCtx<'_, '_>, node: &UiNode, path: &str) -> AnyElement {
    let UiNode::ListItem {
        id,
        icon,
        title,
        subtitle,
        trailing,
        badge,
        active,
        service,
        plugin_id,
        action_id,
        payload,
    } = node
    else {
        return div().into_any_element();
    };
    let palette = rctx.palette;
    let req = UiActionReq {
        surface_id: id.clone(),
        plugin_id: plugin_id.clone(),
        service: service.clone(),
        action_id: action_id.clone(),
        payload: payload.clone(),
    };
    let group_id = SharedString::from(format!("list-grp-{id}-{path}"));
    let mut row = list_item_shell(
        SharedString::from(format!("list-item-{id}-{path}")),
        group_id.clone(),
        *active,
        palette,
    );
    if let Some(icon_name) = icon {
        let icon_color = if *active { palette.text } else { palette.muted };
        row = row.child(hover_icon_path(
            resolve_icon_path(icon_name),
            14.,
            icon_color,
            palette.text,
            group_id,
        ));
    }
    row = row.child(render_list_item_text(title, subtitle.as_deref(), *active, palette));
    row = append_list_item_right(row, badge.as_deref(), trailing.as_deref(), palette);
    row.on_click(rctx.cx.listener(move |this, _, _, cx| {
        this.dispatch_ui_action(req.clone(), cx);
    }))
    .into_any_element()
}

fn append_list_item_right(
    mut row: gpui::Stateful<gpui::Div>,
    badge: Option<&str>,
    trailing: Option<&str>,
    palette: NachoPalette,
) -> gpui::Stateful<gpui::Div> {
    if let Some(badge_text) = badge.filter(|b| !b.trim().is_empty()) {
        row = row.child(render_list_item_badge(badge_text, palette));
    }
    if let Some(trailing_text) = trailing.filter(|t| !t.trim().is_empty()) {
        row = row.child(render_collapsible_trailing(trailing_text, palette));
    }
    row
}

fn render_list_item_text(
    title: &str,
    subtitle: Option<&str>,
    active: bool,
    palette: NachoPalette,
) -> AnyElement {
    let mut col = v_flex().flex_1().min_w_0().gap_0p5().child(
        div()
            .text_xs()
            .font_weight(if active {
                FontWeight::SEMIBOLD
            } else {
                FontWeight::MEDIUM
            })
            .text_color(palette.text)
            .truncate()
            .child(title.to_owned()),
    );
    if let Some(sub) = subtitle.filter(|s| !s.trim().is_empty()) {
        col = col.child(
            div()
                .text_xs()
                .text_color(palette.muted)
                .truncate()
                .child(sub.to_owned()),
        );
    }
    col.into_any_element()
}

fn render_list_item_badge(label: &str, palette: NachoPalette) -> AnyElement {
    let (fg, bg) = tone_badge_colors(UiTone::Muted, palette);
    div()
        .flex_shrink_0()
        .px(px(6.))
        .py(px(1.))
        .rounded(px(5.))
        .bg(bg)
        .border_1()
        .border_color(palette.border)
        .text_size(px(11.))
        .line_height(px(14.))
        .text_color(fg)
        .child(label.to_owned())
        .into_any_element()
}

fn render_toggle_switch(rctx: &mut RenderCtx<'_, '_>, node: &UiNode, path: &str) -> AnyElement {
    let UiNode::ToggleSwitch {
        id,
        label,
        checked,
        service,
        plugin_id,
        action_id,
        payload,
    } = node
    else {
        return div().into_any_element();
    };
    let req = UiActionReq {
        surface_id: id.clone(),
        plugin_id: plugin_id.clone(),
        service: service.clone(),
        action_id: action_id.clone(),
        payload: payload.clone(),
    };
    let app_entity = rctx.cx.entity().clone();
    let mut switch = Switch::new(SharedString::from(format!("switch-{id}-{path}")))
        .checked(*checked)
        .with_size(Size::Small);
    if let Some(text) = label {
        switch = switch.label(text.clone());
    } else {
        switch = switch.accessibility_label(id.clone());
    }
    switch
        .on_change(move |next, _, cx| {
            let mut next_req = req.clone();
            next_req.payload = match &next_req.payload {
                Value::Object(map) => {
                    let mut merged = map.clone();
                    merged.insert("checked".to_owned(), Value::Bool(*next));
                    Value::Object(merged)
                }
                _ => json!({ "checked": *next }),
            };
            app_entity.update(cx, |this, cx| {
                this.dispatch_ui_action(next_req, cx);
            });
        })
        .into_any_element()
}

fn render_collapsible(rctx: &mut RenderCtx<'_, '_>, node: &UiNode, path: &str) -> AnyElement {
    let UiNode::Collapsible {
        id,
        default_open,
        children,
        ..
    } = node
    else {
        return div().into_any_element();
    };
    let palette = rctx.palette;
    let open = rctx.app.is_disclosure_open(id, *default_open);
    let collapsing = !open && rctx.app.is_disclosure_collapsing(id);
    let epoch = rctx.app.disclosure_epoch(id);
    let header = render_collapsible_header(rctx, node, path, open);
    let mut container = v_flex().w_full().gap_1().child(header);
    if (open || collapsing) && !children.is_empty() {
        let rendered = render_children(rctx, children, path, "d");
        let body = v_flex()
            .gap_1p5()
            .pl_4()
            .pt_1()
            .border_l_1()
            .border_color(palette.border)
            .children(rendered);
        let animated = if collapsing {
            apply_collapse_animation(body, SharedString::from(format!("coll-close-{id}-{epoch}")), 140)
        } else {
            let expand_spec = AnimationSpec {
                kind: AnimationKind::SlideDown,
                duration_ms: 175,
                easing: AnimationEasing::EaseOut,
                repeat: false,
                live: false,
            };
            apply_animation(
                body,
                SharedString::from(format!("coll-open-{id}-{epoch}")),
                Some(&expand_spec),
            )
        };
        container = container.child(animated);
    }
    container.into_any_element()
}

fn render_collapsible_header(
    rctx: &mut RenderCtx<'_, '_>,
    node: &UiNode,
    path: &str,
    open: bool,
) -> AnyElement {
    let UiNode::Collapsible {
        id,
        trailing,
        default_open,
        ..
    } = node
    else {
        return div().into_any_element();
    };
    let palette = rctx.palette;
    let group_id = SharedString::from(format!("coll-grp-{id}-{path}"));
    let left = render_collapsible_left(node, open, palette, group_id.clone());
    let toggle_id = id.clone();
    let default_val = *default_open;
    let mut header = h_flex()
        .id(SharedString::from(format!("coll-{id}-{path}")))
        .group(group_id)
        .w_full()
        .items_center()
        .justify_between()
        .gap_2()
        .px_2()
        .py_0p5()
        .rounded(px(6.))
        .cursor_pointer()
        .hover(move |s| s.bg(palette.hover))
        .active(move |s| s.bg(palette.pressed))
        .child(left)
        .on_click(rctx.cx.listener(move |this, _, _, cx| {
            this.toggle_disclosure(&toggle_id, default_val, cx);
        }));
    if let Some(meta) = trailing.as_deref().filter(|t| !t.trim().is_empty()) {
        header = header.child(render_collapsible_trailing(meta, palette));
    }
    header.into_any_element()
}

fn render_collapsible_trailing(meta: &str, palette: NachoPalette) -> AnyElement {
    if meta == "ok" {
        return Icon::empty()
            .path("icons/check.svg")
            .size(px(13.))
            .text_color(palette.active_fg)
            .flex_shrink_0()
            .into_any_element();
    }
    if meta == "failed" {
        return Icon::empty()
            .path("icons/x.svg")
            .size(px(13.))
            .text_color(palette.failed_fg)
            .flex_shrink_0()
            .into_any_element();
    }
    if let Some((add, del)) = parse_diff_trailing(meta) {
        return h_flex()
            .items_center()
            .gap_1p5()
            .flex_shrink_0()
            .text_xs()
            .font_family("monospace")
            .child(div().text_color(palette.active_fg).child(add.to_owned()))
            .child(div().text_color(palette.failed_fg).child(del.to_owned()))
            .into_any_element();
    }
    div()
        .text_xs()
        .font_family("monospace")
        .text_color(palette.muted)
        .flex_shrink_0()
        .child(meta.to_owned())
        .into_any_element()
}

fn parse_diff_trailing(meta: &str) -> Option<(&str, &str)> {
    let mut parts = meta.split_whitespace();
    let add = parts.next()?;
    let del = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let add_digits = add.strip_prefix('+')?;
    let del_digits = del.strip_prefix('-')?;
    if add_digits.is_empty()
        || del_digits.is_empty()
        || !add_digits.bytes().all(|b| b.is_ascii_digit())
        || !del_digits.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    Some((add, del))
}

fn render_collapsible_left(
    node: &UiNode,
    open: bool,
    palette: NachoPalette,
    group_id: SharedString,
) -> AnyElement {
    let UiNode::Collapsible {
        title,
        subtitle,
        icon,
        tone,
        ..
    } = node
    else {
        return div().into_any_element();
    };
    let chevron = if open {
        "chevron-down"
    } else {
        "chevron-right"
    };
    let mut left = h_flex().items_center().gap_2().min_w_0().child(hover_icon_path(
        format!("icons/{chevron}.svg"),
        14.,
        palette.muted,
        palette.text,
        group_id.clone(),
    ));
    if let Some(icon_name) = icon {
        let base_color = if *tone == UiTone::Default {
            palette.muted
        } else {
            tone_fg(*tone, palette)
        };
        let hover_color = if *tone == UiTone::Default {
            palette.text
        } else {
            base_color
        };
        left = left.child(hover_icon_path(
            resolve_icon_path(icon_name),
            14.,
            base_color,
            hover_color,
            group_id,
        ));
    }
    left = left.child(
        div()
            .text_xs()
            .font_weight(FontWeight::MEDIUM)
            .text_color(tone_fg(*tone, palette))
            .truncate()
            .child(title.clone()),
    );
    if let Some(sub) = subtitle.as_deref().filter(|s| !s.trim().is_empty()) {
        left = left.child(
            div()
                .text_xs()
                .text_color(palette.muted)
                .truncate()
                .child(sub.to_owned()),
        );
    }
    left.into_any_element()
}

