use std::collections::HashMap;

use gpui::{
    AnyElement, Context, Entity, ExternalPaths, Focusable as _, InteractiveElement as _,
    IntoElement, MouseButton, ParentElement as _, SharedString, StatefulInteractiveElement as _,
    Styled as _, div, px,
};
use gpui_component::input::{Textarea, TextareaState};
use gpui_component::tooltip::Tooltip;
use gpui_component::{Icon, h_flex, v_flex};
use nacho_contracts::ui::UiNode;

use crate::app::{ComposerSpec, NachoApp};
use crate::assets::resolve_icon_path;
use crate::media::{PendingImage, TokenImageMeta, render_composer_tray, render_inline_token_chip};
use crate::theme::NachoPalette;
use crate::ui_renderer::{RenderCtx, render_children};

pub fn render_composer(rctx: &mut RenderCtx<'_, '_>, node: &UiNode, path: &str) -> AnyElement {
    let UiNode::Composer {
        field_id,
        placeholder,
        service,
        plugin_id,
        action_id,
        supports_attachments,
        attachment_hint,
        bottom_left,
        bottom_right,
        suggest,
    } = node
    else {
        return div().into_any_element();
    };
    let spec = ComposerSpec {
        field_id,
        placeholder,
        service,
        plugin_id,
        action_id,
    };
    if rctx.app.composer_supports_attachments.get(field_id) != Some(supports_attachments) {
        rctx.app
            .composer_supports_attachments
            .insert(field_id.clone(), *supports_attachments);
    }
    rctx.app.sync_composer_suggest(field_id, suggest);
    let state = rctx.app.ensure_composer(&spec, rctx.window, rctx.cx);
    let focused = state.focus_handle(rctx.cx).is_focused(rctx.window);
    let palette = rctx.palette;
    let pending = rctx
        .app
        .composer_attachments
        .get(field_id)
        .filter(|items| !items.is_empty())
        .cloned()
        .unwrap_or_default();
    let mut left_nodes = vec![render_attach_button(
        rctx,
        field_id,
        *supports_attachments,
        attachment_hint.as_deref(),
    )];
    left_nodes.extend(render_children(rctx, bottom_left, path, "cl"));
    let right_nodes = render_children(rctx, bottom_right, path, "cr");

    let mut box_el = composer_shell(focused, field_id, palette, rctx.cx);
    if !pending.is_empty() {
        box_el = box_el.child(render_composer_tray(rctx, field_id, &pending));
        if !*supports_attachments {
            box_el = box_el.child(render_vision_warning(attachment_hint.as_deref(), palette));
        }
    }
    box_el = box_el.child(render_composer_textarea(rctx, &state, field_id, &pending));
    if !left_nodes.is_empty() || !right_nodes.is_empty() {
        box_el = box_el.child(render_composer_footer(left_nodes, right_nodes));
    }
    crate::suggest::wrap_composer(rctx, field_id, box_el)
}

fn composer_shell(
    focused: bool,
    field_id: &str,
    palette: NachoPalette,
    cx: &mut Context<'_, NachoApp>,
) -> gpui::Div {
    let drop_fid = field_id.to_owned();
    v_flex()
        .w_full()
        .rounded(px(16.))
        .bg(palette.card)
        .border_1()
        .border_color(if focused {
            palette.accent
        } else {
            palette.border
        })
        .hover(move |s| {
            if focused {
                s.border_color(palette.accent)
            } else {
                s.border_color(palette.border_strong)
            }
        })
        .shadow_sm()
        .px_4()
        .pt_3p5()
        .pb_2p5()
        .gap_3()
        .on_drop::<ExternalPaths>(cx.listener(move |this, paths: &ExternalPaths, window, cx| {
            this.attach_image_paths(&drop_fid, &paths.0, window, cx);
        }))
}

fn render_composer_textarea(
    rctx: &mut RenderCtx<'_, '_>,
    state: &Entity<TextareaState>,
    field_id: &str,
    pending: &[PendingImage],
) -> AnyElement {
    let palette = rctx.palette;
    let paste_view = rctx.cx.entity().clone();
    let paste_fid = field_id.to_owned();
    let mut textarea = Textarea::new(state)
        .appearance(false)
        .bordered(false)
        .on_paste(move |clipboard, window, cx| {
            paste_view.update(cx, |this, cx| {
                this.handle_composer_paste(&paste_fid, clipboard, window, cx)
            })
        });
    if !pending.is_empty() {
        let token_lookup: HashMap<String, TokenImageMeta> = pending
            .iter()
            .map(|item| {
                (
                    item.attachment.id.clone(),
                    TokenImageMeta {
                        name: item.attachment.name.clone(),
                        size_bytes: item.attachment.size_bytes,
                        image: item.image.clone(),
                    },
                )
            })
            .collect();
        let click_view = rctx.cx.entity().clone();
        let click_fid = field_id.to_owned();
        textarea = textarea
            .token(move |token_ctx, _, _| render_inline_token_chip(token_ctx, &token_lookup, palette))
            .on_token_click(move |event, _, cx| {
                let token_id = event.token().id().to_string();
                click_view.update(cx, |this, cx| {
                    this.open_composer_lightbox_by_id(&click_fid, &token_id, cx);
                });
            });
    }
    div().w_full().min_h(px(56.)).child(textarea).into_any_element()
}

fn render_attach_button(
    rctx: &mut RenderCtx<'_, '_>,
    field_id: &str,
    enabled: bool,
    hint: Option<&str>,
) -> AnyElement {
    let palette = rctx.palette;
    let fid = field_id.to_owned();
    let hover_group = SharedString::from(format!("attach-btn-{field_id}"));
    let icon = div()
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .text_color(palette.muted)
        .group_hover(hover_group.clone(), move |s| s.text_color(palette.text))
        .child(Icon::empty().path(resolve_icon_path("paperclip")).size(px(14.)));
    let mut btn = h_flex()
        .id(SharedString::from(format!("composer-attach-{field_id}")))
        .group(hover_group)
        .size(px(28.))
        .rounded(px(7.))
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .child(icon);
    if let Some(tip) = hint.filter(|t| !t.trim().is_empty()) {
        let tip_text = tip.to_owned();
        btn = btn.tooltip(move |window, cx| Tooltip::new(tip_text.clone()).build(window, cx));
    }
    if !enabled {
        return btn.opacity(0.45).into_any_element();
    }
    btn.cursor_pointer()
        .hover(move |s| s.bg(palette.hover))
        .active(move |s| s.bg(palette.pressed))
        .on_mouse_down(MouseButton::Left, |_, window, _| {
            window.prevent_default();
        })
        .on_click(rctx.cx.listener(move |this, _, window, cx| {
            cx.stop_propagation();
            this.prompt_attach_images(fid.clone(), window, cx);
        }))
        .into_any_element()
}

fn render_vision_warning(hint: Option<&str>, palette: NachoPalette) -> AnyElement {
    let msg = hint.unwrap_or("Selected model does not support images");
    h_flex()
        .items_center()
        .gap_1p5()
        .px_2p5()
        .py_1()
        .rounded(px(7.))
        .bg(palette.pending_bg)
        .border_1()
        .border_color(palette.pending_fg)
        .child(
            Icon::empty()
                .path(resolve_icon_path("triangle-alert"))
                .size(px(12.))
                .text_color(palette.pending_fg),
        )
        .child(
            div()
                .text_xs()
                .text_color(palette.pending_fg)
                .child(msg.to_owned()),
        )
        .into_any_element()
}

fn render_composer_footer(
    left_nodes: Vec<AnyElement>,
    right_nodes: Vec<AnyElement>,
) -> AnyElement {
    h_flex()
        .w_full()
        .min_w_0()
        .items_center()
        .justify_between()
        .gap_2()
        .child(h_flex().min_w_0().items_center().gap_1().children(left_nodes))
        .child(
            h_flex()
                .min_w_0()
                .flex_shrink_0()
                .items_center()
                .gap_1p5()
                .children(right_nodes),
        )
        .into_any_element()
}
