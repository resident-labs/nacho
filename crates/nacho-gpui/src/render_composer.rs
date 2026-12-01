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
use crate::media::{
    PendingImage, TokenImageMeta, render_composer_file_tray, render_composer_tray,
    render_inline_token_chip,
};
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
        attachment_scope,
        attachment_hint,
        bottom_left,
        bottom_right,
        suggest,
    } = node
    else {
        return div().into_any_element();
    };
    let spec = ComposerSpec { field_id, placeholder, service, plugin_id, action_id };
    let scope = attachment_scope
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    sync_composer_modes(rctx.app, field_id, *supports_attachments, scope);
    rctx.app.sync_composer_suggest(field_id, suggest);
    let state = rctx.app.ensure_composer(&spec, rctx.window, rctx.cx);
    let focused = state.focus_handle(rctx.cx).is_focused(rctx.window);
    let palette = rctx.palette;
    let pending = rctx.app.composer_attachments.get(field_id).cloned().unwrap_or_default();
    let mut left_nodes = vec![render_attach_button(
        rctx,
        field_id,
        scope.is_some() || *supports_attachments,
        scope,
        attachment_hint.as_deref(),
    )];
    left_nodes.extend(render_children(rctx, bottom_left, path, "cl"));
    let right_nodes = render_children(rctx, bottom_right, path, "cr");

    let shell = composer_shell(focused, field_id, palette, rctx.cx);
    let mut box_el = attach_composer_tray(
        rctx,
        shell,
        field_id,
        scope.is_some(),
        (*supports_attachments, attachment_hint.as_deref(), &pending),
    )
    .child(render_composer_textarea(rctx, &state, field_id, &pending));
    if !left_nodes.is_empty() || !right_nodes.is_empty() {
        box_el = box_el.child(render_composer_footer(left_nodes, right_nodes));
    }
    crate::suggest::wrap_composer(rctx, field_id, box_el)
}

fn attach_composer_tray(
    rctx: &mut RenderCtx<'_, '_>,
    mut box_el: gpui::Div,
    field_id: &str,
    scoped: bool,
    legacy: (bool, Option<&str>, &[PendingImage]),
) -> gpui::Div {
    if scoped {
        let pending_files = rctx
            .app
            .composer_files
            .get(field_id)
            .cloned()
            .unwrap_or_default();
        if !pending_files.is_empty() {
            box_el = box_el.child(render_composer_file_tray(rctx, field_id, &pending_files));
        }
        return box_el;
    }
    let (supports_attachments, attachment_hint, pending) = legacy;
    if !pending.is_empty() {
        box_el = box_el.child(render_composer_tray(rctx, field_id, pending));
        if !supports_attachments {
            box_el = box_el.child(render_vision_warning(attachment_hint, rctx.palette));
        }
    }
    box_el
}

fn sync_composer_modes(
    app: &mut NachoApp,
    field_id: &str,
    supports_attachments: bool,
    scope: Option<&str>,
) {
    if app.composer_supports_attachments.get(field_id) != Some(&supports_attachments) {
        app.composer_supports_attachments
            .insert(field_id.to_owned(), supports_attachments);
    }
    match scope {
        Some(scope_id) => {
            if app.composer_scopes.get(field_id).map(String::as_str) != Some(scope_id) {
                app.composer_scopes
                    .insert(field_id.to_owned(), scope_id.to_owned());
            }
        }
        None => {
            app.composer_scopes.remove(field_id);
        }
    }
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
            if let Some(scope_id) = this.composer_scopes.get(&drop_fid).cloned() {
                this.attach_scoped_paths(&drop_fid, &scope_id, &paths.0, cx);
            } else {
                this.attach_image_paths(&drop_fid, &paths.0, window, cx);
            }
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
    scope: Option<&str>,
    hint: Option<&str>,
) -> AnyElement {
    let palette = rctx.palette;
    let fid = field_id.to_owned();
    let scope_owned = scope.map(str::to_owned);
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
    let effective_tip = hint
        .filter(|t| !t.trim().is_empty())
        .or_else(|| scope.map(|_| "Attach files"));
    if let Some(tip) = effective_tip {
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
            if let Some(scope_id) = scope_owned.clone() {
                this.prompt_attach_files(fid.clone(), scope_id, window, cx);
            } else {
                this.prompt_attach_images(fid.clone(), window, cx);
            }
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
