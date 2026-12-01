use std::cell::Cell;
use std::rc::Rc;

use gpui::{
    Anchor, AnyElement, Bounds, FontWeight, InteractiveElement as _, IntoElement, MouseButton,
    MouseDownEvent, ParentElement as _, Pixels, SharedString, StatefulInteractiveElement as _,
    Styled as _, anchored, deferred, div, img, point, prelude::FluentBuilder as _, px,
};
use gpui_component::{Icon, h_flex, v_flex};
use nacho_contracts::ui::{
    ButtonVariant, DropdownItem, DropdownSidePanel, DropdownTriggerStyle, MenuPlacement,
    UiActionReq, UiActionTarget, UiNode, UiTone,
};

use crate::app::NachoApp;
use crate::assets::resolve_icon_path;
use crate::render_anim::apply_animation;
use crate::theme::NachoPalette;
use crate::ui_renderer::{RenderCtx, tone_dot_color};

use super::buttons::hover_icon_path;
use super::dropdown_fuzzy::{
    CustomDropdownSpec, custom_dropdown_option, filter_dropdown_items, is_dropdown_searchable,
};
use super::dropdown_list::{
    DropdownMainCol, DropdownRailData, apply_dropdown_menu_width, collect_dropdown_groups,
    dropdown_item_colors, dropdown_item_req, dropdown_menu_width, render_dropdown_group_rail,
    render_dropdown_main_col, split_footer_items,
};

pub(super) const DROPDOWN_SEARCH_THRESHOLD: usize = 8;
pub(super) const DROPDOWN_VISIBLE_LIMIT: usize = 100;

pub(super) fn render_dropdown(rctx: &mut RenderCtx<'_, '_>, node: &UiNode, path: &str) -> AnyElement {
    let UiNode::Dropdown {
        id,
        label,
        items,
        placement,
        trigger_style,
        search,
        allow_custom,
        ..
    } = node
    else {
        return div().into_any_element();
    };
    let full_width_profile =
        matches!(trigger_style, DropdownTriggerStyle::Profile) && !label.trim().is_empty();
    let searchable = is_dropdown_searchable(*search, *allow_custom, items.len());
    let is_open = rctx.app.open_dropdown.as_deref() == Some(id.as_str());
    let trigger_bounds = rctx
        .window
        .use_keyed_state(
            SharedString::from(format!("dd-trigger-bounds-{id}-{path}")),
            rctx.cx,
            |_, _| Rc::new(Cell::new(Bounds::<Pixels>::default())),
        )
        .read(rctx.cx)
        .clone();
    let bounds_capture = Rc::clone(&trigger_bounds);
    let trigger = render_dropdown_trigger(rctx, node, path, is_open, searchable);
    let trigger_wrap = div()
        .when(full_width_profile, |el| el.w_full())
        .on_children_prepainted(move |bounds, _, _| {
            if let Some(first) = bounds.first() {
                bounds_capture.set(*first);
            }
        })
        .child(trigger);

    let opens_up = matches!(placement, MenuPlacement::Top);
    let popup = is_open.then(|| {
        let menu = render_dropdown_menu(rctx, node, path, trigger_bounds, searchable);
        render_dropdown_anchor(menu, opens_up)
    });
    let mut container = v_flex()
        .relative()
        .when(full_width_profile, |el| el.w_full());
    if opens_up && let Some(el) = popup {
        container = container.child(el).child(trigger_wrap);
    } else if let Some(el) = popup {
        container = container.child(trigger_wrap).child(el);
    } else {
        container = container.child(trigger_wrap);
    }
    container.into_any_element()
}

pub(crate) fn render_dropdown_anchor(menu: AnyElement, opens_up: bool) -> AnyElement {
    let anchor = if opens_up {
        Anchor::BottomLeft
    } else {
        Anchor::TopLeft
    };
    let dy = if opens_up { px(-6.) } else { px(6.) };
    div()
        .h(px(0.))
        .child(
            deferred(
                anchored()
                    .anchor(anchor)
                    .offset(point(px(0.), dy))
                    .snap_to_window_with_margin(px(10.))
                    .child(menu),
            )
            .with_priority(10),
        )
        .into_any_element()
}

fn render_dropdown_trigger(
    rctx: &mut RenderCtx<'_, '_>,
    node: &UiNode,
    path: &str,
    is_open: bool,
    searchable: bool,
) -> AnyElement {
    let UiNode::Dropdown {
        id,
        label,
        subtitle,
        icon,
        avatar,
        status_tone,
        variant,
        trigger_style,
        ..
    } = node
    else {
        return div().into_any_element();
    };
    if matches!(trigger_style, DropdownTriggerStyle::Profile) {
        return render_profile_trigger(
            rctx,
            ProfileTriggerData {
                id,
                path,
                label,
                subtitle: subtitle.as_deref(),
                avatar: avatar.as_deref(),
                status_tone: *status_tone,
                is_open,
                searchable,
            },
        );
    }
    let palette = rctx.palette;
    let is_secondary = matches!(variant, ButtonVariant::Secondary);
    let group_id = SharedString::from(format!("dd-trig-grp-{id}-{path}"));
    let trigger = style_dropdown_trigger(
        h_flex()
            .id(SharedString::from(format!("dd-trigger-{id}-{path}")))
            .group(group_id.clone()),
        is_secondary,
        is_open,
        palette,
    );
    let left = render_dropdown_trigger_left(
        label,
        icon.as_deref(),
        is_secondary,
        palette,
        group_id.clone(),
    );
    let chevron = hover_icon_path("icons/chevron-down.svg", 12., palette.muted, palette.text, group_id);
    let dropdown_id = id.clone();
    trigger
        .child(left)
        .child(chevron)
        .on_mouse_down(MouseButton::Left, |_, window, _| {
            window.prevent_default();
        })
        .on_click(rctx.cx.listener(move |this, _, window, cx| {
            this.toggle_dropdown(dropdown_id.clone(), searchable, window, cx);
        }))
        .into_any_element()
}

struct ProfileTriggerData<'a> {
    id: &'a str,
    path: &'a str,
    label: &'a str,
    subtitle: Option<&'a str>,
    avatar: Option<&'a str>,
    status_tone: Option<UiTone>,
    is_open: bool,
    searchable: bool,
}

fn profile_trigger_shell(
    id: SharedString,
    group_id: SharedString,
    is_open: bool,
    palette: NachoPalette,
) -> gpui::Stateful<gpui::Div> {
    let hover_border = if is_open {
        palette.border_strong
    } else {
        palette.border
    };
    h_flex()
        .id(id)
        .group(group_id)
        .w_full()
        .min_w_0()
        .items_center()
        .gap_2p5()
        .px_2()
        .py_1p5()
        .rounded(px(9.))
        .border_1()
        .border_color(if is_open {
            palette.border_strong
        } else {
            gpui::transparent_black()
        })
        .cursor_pointer()
        .bg(if is_open {
            palette.hover
        } else {
            gpui::transparent_black()
        })
        .hover(move |s| s.bg(palette.hover).border_color(hover_border))
        .active(move |s| s.bg(palette.pressed))
}

fn render_profile_trigger(rctx: &mut RenderCtx<'_, '_>, data: ProfileTriggerData<'_>) -> AnyElement {
    let palette = rctx.palette;
    let dropdown_id = data.id.to_owned();
    let searchable = data.searchable;
    let avatar = render_profile_avatar(rctx, data.avatar.is_some(), data.status_tone);
    let elem_id = SharedString::from(format!("dd-profile-{}-{}", data.id, data.path));
    if data.label.trim().is_empty() {
        return h_flex()
            .id(elem_id)
            .size(px(34.))
            .rounded(px(9.))
            .items_center()
            .justify_center()
            .cursor_pointer()
            .bg(if data.is_open {
                palette.hover
            } else {
                gpui::transparent_black()
            })
            .hover(move |s| s.bg(palette.hover))
            .active(move |s| s.bg(palette.pressed))
            .child(avatar)
            .on_click(rctx.cx.listener(move |this, _, window, cx| {
                this.toggle_dropdown(dropdown_id.clone(), searchable, window, cx);
            }))
            .into_any_element();
    }
    let group_id = SharedString::from(format!("dd-prof-grp-{}-{}", data.id, data.path));
    let text = render_profile_text(data.label, data.subtitle, data.status_tone, palette);
    let chevrons =
        hover_icon_path("icons/chevrons-up-down.svg", 13., palette.muted, palette.text, group_id.clone());
    profile_trigger_shell(elem_id, group_id, data.is_open, palette)
        .child(avatar)
        .child(text)
        .child(chevrons)
        .on_click(rctx.cx.listener(move |this, _, window, cx| {
            this.toggle_dropdown(dropdown_id.clone(), searchable, window, cx);
        }))
        .into_any_element()
}

fn render_profile_avatar(
    rctx: &RenderCtx<'_, '_>,
    has_avatar: bool,
    _status_tone: Option<UiTone>,
) -> AnyElement {
    let palette = rctx.palette;
    let inner = if has_avatar {
        img(rctx.app.logo_image.clone())
            .size(px(22.))
            .rounded(px(5.))
            .into_any_element()
    } else {
        Icon::empty()
            .path("icons/user.svg")
            .size(px(14.))
            .text_color(palette.text)
            .into_any_element()
    };
    div()
        .size(px(28.))
        .rounded(px(7.))
        .bg(palette.card)
        .border_1()
        .border_color(palette.border)
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .child(inner)
        .into_any_element()
}

fn render_profile_text(
    label: &str,
    subtitle: Option<&str>,
    status_tone: Option<UiTone>,
    palette: NachoPalette,
) -> AnyElement {
    let mut col = v_flex().flex_1().min_w_0().gap_0p5().child(
        div()
            .text_size(px(12.))
            .line_height(px(15.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(palette.text)
            .truncate()
            .child(label.to_owned()),
    );
    if let Some(sub) = subtitle.filter(|s| !s.trim().is_empty()) {
        let mut sub_row = h_flex().items_center().gap_1p5().min_w_0();
        if let Some(tone) = status_tone {
            sub_row = sub_row.child(
                div()
                    .size(px(5.))
                    .rounded(px(99.))
                    .flex_shrink_0()
                    .bg(tone_dot_color(tone, palette)),
            );
        }
        sub_row = sub_row.child(
            div()
                .text_size(px(11.))
                .line_height(px(14.))
                .text_color(palette.muted)
                .truncate()
                .child(sub.to_owned()),
        );
        col = col.child(sub_row);
    }
    col.into_any_element()
}

fn style_dropdown_trigger(
    base: gpui::Stateful<gpui::Div>,
    is_secondary: bool,
    is_open: bool,
    palette: NachoPalette,
) -> gpui::Stateful<gpui::Div> {
    let trigger = base
        .min_w_0()
        .max_w_full()
        .overflow_hidden()
        .items_center()
        .justify_between()
        .gap_2()
        .rounded(px(8.))
        .cursor_pointer()
        .active(move |s| s.bg(palette.pressed));
    if is_secondary {
        trigger
            .w_full()
            .px_3()
            .py_2()
            .bg(if is_open { palette.hover } else { palette.card })
            .border_1()
            .border_color(if is_open { palette.accent } else { palette.border })
            .hover(move |s| {
                s.bg(palette.hover).border_color(if is_open {
                    palette.accent
                } else {
                    palette.border_strong
                })
            })
    } else {
        trigger
            .max_w(px(260.))
            .px_2()
            .py_1()
            .bg(if is_open {
                palette.hover
            } else {
                gpui::transparent_black()
            })
            .hover(move |s| s.bg(palette.hover))
    }
}

fn render_dropdown_trigger_left(
    label: &str,
    icon: Option<&str>,
    is_secondary: bool,
    palette: NachoPalette,
    group_id: SharedString,
) -> AnyElement {
    let mut left = h_flex().items_center().gap_1p5().min_w_0();
    if let Some(icon_name) = icon {
        let base_color = if is_secondary {
            palette.accent
        } else {
            palette.muted
        };
        let hover_color = if is_secondary {
            palette.accent
        } else {
            palette.text
        };
        left = left.child(hover_icon_path(
            resolve_icon_path(icon_name),
            13.,
            base_color,
            hover_color,
            group_id,
        ));
    }
    left.child(
        div()
            .text_xs()
            .font_weight(FontWeight::MEDIUM)
            .text_color(palette.text)
            .truncate()
            .child(label.to_owned()),
    )
    .into_any_element()
}

struct DropdownMenuSpec<'a> {
    id: &'a str,
    path: &'a str,
    items: &'a [DropdownItem],
    side_panel: Option<&'a DropdownSidePanel>,
    custom_action: Option<&'a UiActionTarget>,
    searchable: bool,
    allow_custom: bool,
}

fn render_dropdown_menu(
    rctx: &mut RenderCtx<'_, '_>,
    node: &UiNode,
    path: &str,
    trigger_bounds: Rc<Cell<Bounds<Pixels>>>,
    searchable: bool,
) -> AnyElement {
    let UiNode::Dropdown {
        id,
        variant,
        menu_animation,
        allow_custom,
        custom_action,
        items,
        side_panel,
        ..
    } = node
    else {
        return div().into_any_element();
    };
    let palette = rctx.palette;
    let trigger_width = f32::from(trigger_bounds.get().size.width);
    let has_side = side_panel.as_ref().is_some_and(|panel| !panel.items.is_empty());
    let (content, has_rail) = render_dropdown_menu_body(
        rctx,
        DropdownMenuSpec {
            id,
            path,
            items,
            side_panel: side_panel.as_ref().filter(|panel| !panel.items.is_empty()),
            custom_action: custom_action.as_ref(),
            searchable,
            allow_custom: *allow_custom,
        },
    );
    let menu = dropdown_menu_shell(
        SharedString::from(format!("dd-menu-{id}-{path}")),
        palette,
        dropdown_menu_width(*variant, searchable, has_rail, has_side, trigger_width),
    )
    .on_mouse_down_out(rctx.cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
        if !trigger_bounds.get().contains(&ev.position) {
            this.close_dropdown(cx);
        }
    }))
    .child(content);
    apply_animation(
        menu,
        SharedString::from(format!("anim-dd-{id}-{path}")),
        menu_animation.as_ref(),
    )
}

pub(crate) fn dropdown_menu_shell(
    id: SharedString,
    palette: NachoPalette,
    width: Option<f32>,
) -> gpui::Stateful<gpui::Div> {
    apply_dropdown_menu_width(
        v_flex()
            .id(id)
            .occlude()
            .rounded(px(12.))
            .bg(palette.panel)
            .border_1()
            .border_color(palette.border)
            .shadow_lg()
            .overflow_hidden(),
        width,
    )
}

fn render_dropdown_menu_body(
    rctx: &mut RenderCtx<'_, '_>,
    spec: DropdownMenuSpec<'_>,
) -> (AnyElement, bool) {
    let groups = collect_dropdown_groups(spec.items);
    let has_rail = spec.searchable && !groups.is_empty();
    let (body_items, footer_items) = split_footer_items(spec.items, has_rail);
    let has_pinnable = body_items.iter().any(|item| item.pin.is_some());
    let selected_group =
        resolve_dropdown_group(rctx.app, spec.id, &groups, &body_items, has_pinnable);
    let query = rctx.app.dropdown_query(spec.id, rctx.cx);
    let filtered =
        filter_dropdown_items(&body_items, &query, selected_group.as_deref(), has_pinnable);
    let custom_option = custom_dropdown_option(CustomDropdownSpec {
        id: spec.id,
        query: &query,
        allow_custom: spec.allow_custom,
        custom_action: spec.custom_action,
        items: spec.items,
    });
    rctx.app.dropdown_enter_action = resolve_enter_action(&filtered, custom_option.as_ref());
    let empty_hint = if query.is_empty() && has_pinnable && selected_group.is_none() {
        "Click the star on any item to pin it here."
    } else {
        "No matches found"
    };
    let main_col = render_dropdown_main_col(
        rctx,
        DropdownMainCol {
            id: spec.id,
            path: spec.path,
            filtered: &filtered,
            footer_items: &footer_items,
            custom_option: custom_option.as_ref(),
            empty_hint,
        },
    );
    if !has_rail && spec.side_panel.is_none() {
        return (main_col, false);
    }
    let mut split = h_flex().w_full().items_stretch();
    if has_rail {
        split = split.child(render_dropdown_group_rail(
            rctx,
            DropdownRailData {
                id: spec.id,
                path: spec.path,
                groups: &groups,
                selected: selected_group.as_deref(),
                has_pinnable,
            },
        ));
    }
    split = split.child(main_col);
    if let Some(panel) = spec.side_panel {
        split = split.child(render_dropdown_side_panel(rctx, panel, spec.path));
    }
    (split.into_any_element(), has_rail)
}

fn resolve_enter_action(
    filtered: &[&DropdownItem],
    custom_option: Option<&(String, UiActionReq)>,
) -> Option<UiActionReq> {
    filtered
        .iter()
        .find(|item| !item.disabled)
        .map(|item| dropdown_item_req(item))
        .or_else(|| custom_option.map(|(_, req)| req.clone()))
}

fn render_dropdown_side_panel(
    rctx: &mut RenderCtx<'_, '_>,
    panel: &DropdownSidePanel,
    path: &str,
) -> AnyElement {
    let palette = rctx.palette;
    let mut header = h_flex()
        .w_full()
        .h(px(37.))
        .items_center()
        .justify_between()
        .gap_2()
        .px_3()
        .border_b_1()
        .border_color(palette.border)
        .bg(palette.panel)
        .child(
            div()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(palette.muted)
                .flex_shrink_0()
                .child(panel.title.clone()),
        );
    if let Some(subtitle) = panel.subtitle.as_deref().filter(|s| !s.is_empty()) {
        header = header.child(
            div()
                .flex_1()
                .min_w_0()
                .text_right()
                .text_xs()
                .text_color(palette.muted)
                .truncate()
                .child(subtitle.to_owned()),
        );
    }
    let rows: Vec<AnyElement> = panel
        .items
        .iter()
        .enumerate()
        .map(|(idx, item)| render_side_panel_item(rctx, item, path, idx))
        .collect();
    v_flex()
        .w(px(196.))
        .flex_shrink_0()
        .border_l_1()
        .border_color(palette.border)
        .child(header)
        .child(v_flex().w_full().p_1p5().gap_0p5().children(rows))
        .into_any_element()
}

fn render_side_panel_item(
    rctx: &mut RenderCtx<'_, '_>,
    item: &DropdownItem,
    path: &str,
    idx: usize,
) -> AnyElement {
    let palette = rctx.palette;
    let (_, _, hover_bg, pressed_bg) = dropdown_item_colors(item, palette);
    let mut row = h_flex()
        .id(SharedString::from(format!("dd-side-{}-{path}-{idx}", item.id)))
        .w_full()
        .min_w_0()
        .items_center()
        .justify_between()
        .gap_2()
        .px_2p5()
        .py(px(7.))
        .rounded(px(7.))
        .bg(if item.active {
            palette.hover
        } else {
            gpui::transparent_black()
        })
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(13.))
                .font_weight(if item.active {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::NORMAL
                })
                .text_color(palette.text)
                .truncate()
                .child(item.label.clone()),
        );
    if item.active {
        row = row.child(
            Icon::empty()
                .path("icons/check.svg")
                .size(px(13.))
                .text_color(palette.accent)
                .flex_shrink_0(),
        );
    }
    if item.disabled {
        return row.opacity(0.45).into_any_element();
    }
    let req = dropdown_item_req(item);
    row.cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .active(move |s| s.bg(pressed_bg))
        .on_click(rctx.cx.listener(move |this, _, _, cx| {
            this.dispatch_ui_action(req.clone(), cx);
        }))
        .into_any_element()
}

fn resolve_dropdown_group(
    app: &NachoApp,
    id: &str,
    groups: &[(String, Option<String>)],
    body_items: &[&DropdownItem],
    has_pinnable: bool,
) -> Option<String> {
    if let Some(choice) = app.dropdown_group_choice(id) {
        return match choice {
            None => None,
            Some(name) if groups.iter().any(|(group, _)| group == name) => Some(name.to_owned()),
            Some(_) => default_dropdown_group(groups, body_items, has_pinnable),
        };
    }
    default_dropdown_group(groups, body_items, has_pinnable)
}

fn default_dropdown_group(
    groups: &[(String, Option<String>)],
    body_items: &[&DropdownItem],
    has_pinnable: bool,
) -> Option<String> {
    if !has_pinnable {
        return None;
    }
    if body_items
        .iter()
        .any(|item| item.pin.as_ref().is_some_and(|pin| pin.pinned))
    {
        return None;
    }
    body_items
        .iter()
        .find(|item| item.active)
        .and_then(|item| item.group.clone())
        .filter(|name| groups.iter().any(|(group, _)| group == name))
        .or_else(|| groups.first().map(|(group, _)| group.clone()))
}

