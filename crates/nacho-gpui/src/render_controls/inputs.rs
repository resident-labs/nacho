use gpui::{
    AnyElement, Focusable as _, InteractiveElement as _, IntoElement, ParentElement as _,
    Styled as _, div, px,
};
use gpui_component::input::Input;
use gpui_component::{FocusableExt as _, Icon, Sizable as _, Size, h_flex};
use nacho_contracts::ui::UiNode;

use crate::app::TextInputSpec;
use crate::theme::NachoPalette;
use crate::ui_renderer::RenderCtx;

fn text_input_shell(focused: bool, palette: NachoPalette) -> gpui::Div {
    let hover_border = if focused {
        palette.accent
    } else {
        palette.border_strong
    };
    h_flex()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .items_center()
        .gap_2()
        .px_3()
        .py_1p5()
        .rounded(px(8.))
        .bg(palette.code_bg)
        .border_1()
        .border_color(if focused { palette.accent } else { palette.border })
        .hover(move |s| s.border_color(hover_border))
}

pub(super) fn render_text_input(rctx: &mut RenderCtx<'_, '_>, node: &UiNode) -> AnyElement {
    let UiNode::TextInput {
        field_id,
        placeholder,
        value,
        icon,
        shortcut_hint,
        masked,
        service,
        plugin_id,
        submit_action,
    } = node
    else {
        return div().into_any_element();
    };
    let spec = TextInputSpec {
        field_id,
        placeholder,
        initial_value: value,
        masked: *masked,
        service,
        plugin_id,
        submit_action: submit_action.as_deref(),
    };
    let state = rctx.app.ensure_text_input(&spec, rctx.window, rctx.cx);
    let focused = state.focus_handle(rctx.cx).is_focused(rctx.window);
    let palette = rctx.palette;
    let mut row = text_input_shell(focused, palette);
    if let Some(icon_name) = icon {
        row = row.child(
            Icon::empty()
                .path(format!("icons/{icon_name}.svg"))
                .size(px(14.))
                .text_color(if focused { palette.text } else { palette.muted }),
        );
    }
    let mut input = Input::new(&state)
        .appearance(false)
        .bordered(false)
        .focus_ring(false)
        .with_size(Size::Small)
        .px_0();
    if *masked {
        input = input.mask_toggle();
    }
    row = row.child(div().flex_1().min_w_0().child(input));
    if let Some(hint) = shortcut_hint.as_deref().filter(|h| !h.trim().is_empty()) {
        row = row.child(render_shortcut_badge(hint, palette));
    }
    row.into_any_element()
}

fn render_shortcut_badge(hint: &str, palette: NachoPalette) -> AnyElement {
    div()
        .px_1p5()
        .py_0p5()
        .rounded(px(4.))
        .bg(palette.panel)
        .border_1()
        .border_color(palette.border)
        .font_family("monospace")
        .text_xs()
        .text_color(palette.muted)
        .flex_shrink_0()
        .child(hint.to_owned())
        .into_any_element()
}
