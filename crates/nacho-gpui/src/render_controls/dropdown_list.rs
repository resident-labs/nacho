use gpui::{
    AnyElement, FontWeight, Hsla, InteractiveElement as _, IntoElement, MouseButton,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, div, px,
};
use gpui_component::input::Input;
use gpui_component::scroll::ScrollableElement as _;
use gpui_component::tooltip::Tooltip;
use gpui_component::{FocusableExt as _, Icon, Sizable as _, Size, h_flex, v_flex};
use nacho_contracts::ui::{ButtonVariant, DropdownItem, DropdownPin, MenuDivider, UiActionReq, UiTone};

use crate::assets::resolve_icon_path;
use crate::theme::NachoPalette;
use crate::ui_renderer::RenderCtx;

use super::buttons::hover_icon_path;
use super::dropdown::{DROPDOWN_SEARCH_THRESHOLD, DROPDOWN_VISIBLE_LIMIT};

pub(super) struct DropdownMainCol<'a> {
    pub(super) id: &'a str,
    pub(super) path: &'a str,
    pub(super) filtered: &'a [&'a DropdownItem],
    pub(super) footer_items: &'a [&'a DropdownItem],
    pub(super) custom_option: Option<&'a (String, UiActionReq)>,
    pub(super) empty_hint: &'a str,
}

pub(super) fn render_dropdown_main_col(
    rctx: &mut RenderCtx<'_, '_>,
    data: DropdownMainCol<'_>,
) -> AnyElement {
    let mut main_col = v_flex().flex_1().min_w_0();
    if let Some(search_entity) = rctx.app.dropdown_search_entity(data.id) {
        main_col = main_col.child(render_dropdown_search(
            search_entity,
            data.filtered.len(),
            rctx.palette,
        ));
    }
    main_col = main_col.child(render_dropdown_list(rctx, &data));
    if !data.footer_items.is_empty() {
        main_col = main_col.child(render_dropdown_footer(rctx, data.footer_items, data.path));
    }
    main_col.into_any_element()
}

const DROPDOWN_MENU_MIN_WIDTH: f32 = 232.;

pub(super) fn dropdown_menu_width(
    variant: ButtonVariant,
    searchable: bool,
    has_rail: bool,
    has_side: bool,
    trigger_width: f32,
) -> Option<f32> {
    let extra = if has_side { 196. } else { 0. };
    if has_rail {
        Some(
            if matches!(variant, ButtonVariant::Secondary) {
                460.
            } else {
                400.
            } + extra,
        )
    } else if searchable {
        Some(
            if matches!(variant, ButtonVariant::Secondary) {
                if has_side {
                    440.
                } else {
                    trigger_width.max(440.)
                }
            } else {
                360.
            } + extra,
        )
    } else if has_side {
        Some(280. + extra)
    } else if matches!(variant, ButtonVariant::Secondary) {
        Some(trigger_width.max(DROPDOWN_MENU_MIN_WIDTH))
    } else {
        None
    }
}

pub(super) fn apply_dropdown_menu_width(
    menu: gpui::Stateful<gpui::Div>,
    fixed_width: Option<f32>,
) -> gpui::Stateful<gpui::Div> {
    match fixed_width {
        Some(width) => menu.w(px(width)),
        None => menu.min_w(px(DROPDOWN_MENU_MIN_WIDTH)).max_w(px(300.)),
    }
}

pub(super) fn collect_dropdown_groups(items: &[DropdownItem]) -> Vec<(String, Option<String>)> {
    let mut groups: Vec<(String, Option<String>)> = Vec::new();
    for item in items {
        let Some(name) = item.group.as_deref().filter(|g| !g.trim().is_empty()) else {
            continue;
        };
        if !groups.iter().any(|(known, _)| known == name) {
            groups.push((name.to_owned(), item.group_icon.clone()));
        }
    }
    groups
}

pub(super) fn split_footer_items(
    items: &[DropdownItem],
    has_rail: bool,
) -> (Vec<&DropdownItem>, Vec<&DropdownItem>) {
    if !has_rail {
        return (items.iter().collect(), Vec::new());
    }
    let mut body = Vec::with_capacity(items.len());
    let mut footer = Vec::new();
    for item in items {
        if item.group.is_none() && item.divider == MenuDivider::Before {
            footer.push(item);
        } else {
            body.push(item);
        }
    }
    (body, footer)
}

pub(super) struct DropdownRailData<'a> {
    pub(super) id: &'a str,
    pub(super) path: &'a str,
    pub(super) groups: &'a [(String, Option<String>)],
    pub(super) selected: Option<&'a str>,
    pub(super) has_pinnable: bool,
}

pub(super) fn render_dropdown_group_rail(
    rctx: &mut RenderCtx<'_, '_>,
    data: DropdownRailData<'_>,
) -> AnyElement {
    let palette = rctx.palette;
    let star_tip = if data.has_pinnable { "Pinned" } else { "All" };
    let mut buttons = vec![render_rail_tab(
        rctx,
        RailTabData {
            dropdown_id: data.id,
            tab_key: &format!("rail-all-{}-{}", data.id, data.path),
            group: None,
            tooltip: star_tip,
            icon: "star",
            active: data.selected.is_none(),
        },
    )];
    for (idx, (group, icon)) in data.groups.iter().enumerate() {
        buttons.push(render_rail_tab(
            rctx,
            RailTabData {
                dropdown_id: data.id,
                tab_key: &format!("rail-g{idx}-{}-{}", data.id, data.path),
                group: Some(group.as_str()),
                tooltip: group.as_str(),
                icon: icon.as_deref().unwrap_or("sparkles"),
                active: data.selected == Some(group.as_str()),
            },
        ));
    }
    v_flex()
        .w(px(44.))
        .flex_shrink_0()
        .items_center()
        .py_1p5()
        .gap_1()
        .bg(palette.code_bg)
        .border_r_1()
        .border_color(palette.border)
        .children(buttons)
        .into_any_element()
}

struct RailTabData<'a> {
    dropdown_id: &'a str,
    tab_key: &'a str,
    group: Option<&'a str>,
    tooltip: &'a str,
    icon: &'a str,
    active: bool,
}

fn render_rail_tab(rctx: &mut RenderCtx<'_, '_>, data: RailTabData<'_>) -> AnyElement {
    let palette = rctx.palette;
    let dd_id = data.dropdown_id.to_owned();
    let group_val = data.group.map(str::to_owned);
    let tip_text = data.tooltip.to_owned();
    let group_id = SharedString::from(format!("rail-grp-{}", data.tab_key));
    let icon_color = if data.active {
        palette.text
    } else {
        palette.muted
    };
    let mut btn = h_flex()
        .id(SharedString::from(data.tab_key.to_owned()))
        .group(group_id.clone())
        .relative()
        .size(px(32.))
        .rounded(px(7.))
        .items_center()
        .justify_center()
        .cursor_pointer()
        .bg(if data.active {
            palette.hover
        } else {
            gpui::transparent_black()
        })
        .hover(move |s| s.bg(palette.hover))
        .active(move |s| s.bg(palette.pressed))
        .tooltip(move |window, cx| Tooltip::new(tip_text.clone()).build(window, cx))
        .child(hover_icon_path(
            resolve_icon_path(data.icon),
            15.,
            icon_color,
            palette.text,
            group_id,
        ));
    if data.active {
        btn = btn.child(
            div()
                .absolute()
                .right(px(-5.))
                .w(px(2.))
                .h(px(16.))
                .rounded(px(2.))
                .bg(palette.accent),
        );
    }
    btn.on_click(rctx.cx.listener(move |this, _, _, cx| {
        this.set_dropdown_group(dd_id.clone(), group_val.clone(), cx);
    }))
    .into_any_element()
}

fn render_dropdown_footer(
    rctx: &mut RenderCtx<'_, '_>,
    items: &[&DropdownItem],
    path: &str,
) -> AnyElement {
    let rows: Vec<AnyElement> = items
        .iter()
        .enumerate()
        .map(|(idx, item)| render_dropdown_item(rctx, item, path, 900 + idx))
        .collect();
    v_flex()
        .w_full()
        .p_1p5()
        .border_t_1()
        .border_color(rctx.palette.border)
        .children(rows)
        .into_any_element()
}

fn render_dropdown_search(
    state: gpui::Entity<gpui_component::input::InputState>,
    matched: usize,
    palette: NachoPalette,
) -> AnyElement {
    h_flex()
        .w_full()
        .h(px(37.))
        .items_center()
        .gap_2()
        .px_2p5()
        .border_b_1()
        .border_color(palette.border)
        .bg(palette.panel)
        .child(
            Icon::empty()
                .path("icons/search.svg")
                .size(px(13.))
                .text_color(palette.muted)
                .flex_shrink_0(),
        )
        .child(
            div().flex_1().min_w_0().child(
                Input::new(&state)
                    .appearance(false)
                    .bordered(false)
                    .focus_ring(false)
                    .with_size(Size::Small),
            ),
        )
        .child(
            div()
                .text_xs()
                .font_family("monospace")
                .text_color(palette.muted)
                .flex_shrink_0()
                .child(matched.to_string()),
        )
        .into_any_element()
}

fn render_dropdown_list(
    rctx: &mut RenderCtx<'_, '_>,
    data: &DropdownMainCol<'_>,
) -> AnyElement {
    let palette = rctx.palette;
    if data.filtered.is_empty() && data.custom_option.is_none() {
        return div()
            .px_3()
            .py_4()
            .text_xs()
            .text_color(palette.muted)
            .child(data.empty_hint.to_owned())
            .into_any_element();
    }
    let mut rows = build_dropdown_rows(rctx, data.path, data.filtered);
    if data.filtered.len() > DROPDOWN_VISIBLE_LIMIT {
        let remaining = data.filtered.len() - DROPDOWN_VISIBLE_LIMIT;
        rows.push(
            div()
                .px_2p5()
                .py_1p5()
                .text_xs()
                .text_color(palette.muted)
                .child(format!("Type to filter {remaining} more..."))
                .into_any_element(),
        );
    }
    if let Some((value, req)) = data.custom_option {
        if !rows.is_empty() {
            rows.push(dropdown_divider(palette));
        }
        rows.push(render_dropdown_custom_item(rctx, data.id, data.path, value, req.clone()));
    }
    let total_items = data.filtered.len() + usize::from(data.custom_option.is_some());
    if total_items <= DROPDOWN_SEARCH_THRESHOLD {
        return v_flex().w_full().p_1p5().gap_0p5().children(rows).into_any_element();
    }
    div()
        .w_full()
        .h(px(300.))
        .child(
            v_flex()
                .w_full()
                .p_1p5()
                .gap_0p5()
                .overflow_y_scrollbar()
                .id(SharedString::from(format!("dd-scroll-{}-{}", data.id, data.path)))
                .children(rows),
        )
        .into_any_element()
}

fn render_dropdown_custom_item(
    rctx: &mut RenderCtx<'_, '_>,
    id: &str,
    path: &str,
    value: &str,
    req: UiActionReq,
) -> AnyElement {
    let palette = rctx.palette;
    h_flex()
        .id(SharedString::from(format!("dd-custom-{id}-{path}")))
        .w_full()
        .min_w_0()
        .items_center()
        .gap_2()
        .px_2p5()
        .py_1p5()
        .rounded(px(7.))
        .cursor_pointer()
        .hover(move |s| s.bg(palette.hover))
        .active(move |s| s.bg(palette.pressed))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_0p5()
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(palette.text)
                        .truncate()
                        .child(value.to_owned()),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(palette.muted)
                        .truncate()
                        .child("not in the list"),
                ),
        )
        .on_click(rctx.cx.listener(move |this, _, _, cx| {
            this.close_dropdown(cx);
            this.dispatch_ui_action(req.clone(), cx);
        }))
        .into_any_element()
}

fn build_dropdown_rows(
    rctx: &mut RenderCtx<'_, '_>,
    path: &str,
    filtered: &[&DropdownItem],
) -> Vec<AnyElement> {
    let palette = rctx.palette;
    let mut rows = Vec::with_capacity(filtered.len().min(DROPDOWN_VISIBLE_LIMIT) + 4);
    let mut current_group: Option<&str> = None;
    for (idx, item) in filtered.iter().take(DROPDOWN_VISIBLE_LIMIT).enumerate() {
        let has_divider = item.divider == MenuDivider::Before;
        if has_divider && !rows.is_empty() {
            rows.push(dropdown_divider(palette));
        }
        let next_group = item.group.as_deref().filter(|g| !g.trim().is_empty());
        if next_group != current_group {
            if next_group.is_some() && !rows.is_empty() && !has_divider {
                rows.push(dropdown_divider(palette));
            }
            if let Some(group) = next_group {
                rows.push(render_dropdown_group_header(
                    group,
                    item.group_icon.as_deref(),
                    palette,
                ));
            }
            current_group = next_group;
        }
        rows.push(render_dropdown_item(rctx, item, path, idx));
    }
    rows
}

fn dropdown_divider(palette: NachoPalette) -> AnyElement {
    div()
        .w_full()
        .my_1()
        .h(px(1.))
        .bg(palette.border)
        .into_any_element()
}

fn render_dropdown_group_header(
    label: &str,
    icon: Option<&str>,
    palette: NachoPalette,
) -> AnyElement {
    let mut row = h_flex()
        .w_full()
        .items_center()
        .gap_1p5()
        .px_2p5()
        .pt_1p5()
        .pb_1();
    if let Some(icon_name) = icon {
        row = row.child(
            Icon::empty()
                .path(resolve_icon_path(icon_name))
                .size(px(12.))
                .text_color(palette.muted)
                .flex_shrink_0(),
        );
    }
    row.child(
        div()
            .text_size(px(11.))
            .line_height(px(14.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(palette.muted)
            .truncate()
            .child(label.to_owned()),
    )
    .into_any_element()
}

pub(super) fn dropdown_item_colors(item: &DropdownItem, palette: NachoPalette) -> (Hsla, Hsla, Hsla, Hsla) {
    if item.tone == UiTone::Danger {
        return (
            palette.failed_fg,
            palette.failed_fg,
            palette.failed_bg,
            Hsla {
                a: 0.28,
                ..palette.failed_fg
            },
        );
    }
    if item.active || item.tone == UiTone::Accent {
        return (palette.accent, palette.accent, palette.hover, palette.pressed);
    }
    (palette.muted, palette.text, palette.hover, palette.pressed)
}

fn render_dropdown_item(
    rctx: &mut RenderCtx<'_, '_>,
    item: &DropdownItem,
    path: &str,
    idx: usize,
) -> AnyElement {
    let palette = rctx.palette;
    let group_id = SharedString::from(format!("dd-it-grp-{}-{path}-{idx}", item.id));
    let (icon_fg, icon_hover, hover_bg, pressed_bg) = dropdown_item_colors(item, palette);
    let mut row = h_flex()
        .id(SharedString::from(format!("dd-item-{}-{path}-{idx}", item.id)))
        .group(group_id.clone())
        .w_full()
        .min_w_0()
        .items_center()
        .gap_2()
        .px_2p5()
        .py_1p5()
        .rounded(px(7.))
        .bg(if item.active {
            palette.hover
        } else {
            gpui::transparent_black()
        });
    if let Some(icon_name) = item.icon.as_deref() {
        row = row.child(hover_icon_path(
            resolve_icon_path(icon_name),
            13.,
            icon_fg,
            icon_hover,
            group_id,
        ));
    }
    row = append_dropdown_item_meta(row.child(render_dropdown_item_text(item, palette)), item, palette);
    if let Some(pin) = &item.pin {
        row = row.child(render_dropdown_pin_button(rctx, item, pin, path, idx));
    }
    if item.disabled {
        return row.opacity(0.45).into_any_element();
    }
    let req = dropdown_item_req(item);
    row.cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .active(move |s| s.bg(pressed_bg))
        .on_click(rctx.cx.listener(move |this, _, _, cx| {
            this.close_dropdown(cx);
            this.dispatch_ui_action(req.clone(), cx);
        }))
        .into_any_element()
}

fn render_dropdown_pin_button(
    rctx: &mut RenderCtx<'_, '_>,
    item: &DropdownItem,
    pin: &DropdownPin,
    path: &str,
    idx: usize,
) -> AnyElement {
    let palette = rctx.palette;
    let tip = if pin.pinned { "Unpin" } else { "Pin" };
    let color = if pin.pinned {
        palette.pending_fg
    } else {
        Hsla {
            a: 0.45,
            ..palette.muted
        }
    };
    let req = UiActionReq {
        surface_id: format!("pin-{}", item.id),
        plugin_id: item.plugin_id.clone(),
        service: item.service.clone(),
        action_id: pin.action_id.clone(),
        payload: pin.payload.clone(),
    };
    h_flex()
        .id(SharedString::from(format!("dd-pin-{}-{path}-{idx}", item.id)))
        .size(px(22.))
        .rounded(px(5.))
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .text_color(color)
        .hover(move |s| s.bg(palette.pressed).text_color(palette.pending_fg))
        .tooltip(move |window, cx| Tooltip::new(tip).build(window, cx))
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .on_click(rctx.cx.listener(move |this, _, _, cx| {
            cx.stop_propagation();
            this.dispatch_ui_action(req.clone(), cx);
        }))
        .child(Icon::empty().path(resolve_icon_path("star")).size(px(12.)))
        .into_any_element()
}

fn append_dropdown_item_meta(
    mut row: gpui::Stateful<gpui::Div>,
    item: &DropdownItem,
    palette: NachoPalette,
) -> gpui::Stateful<gpui::Div> {
    if let Some(badge) = item.badge.as_deref().filter(|b| !b.trim().is_empty()) {
        row = row.child(
            div()
                .text_xs()
                .font_family("monospace")
                .text_color(palette.muted)
                .flex_shrink_0()
                .child(badge.to_owned()),
        );
    }
    if item.active {
        row = row.child(
            Icon::empty()
                .path("icons/check.svg")
                .size(px(13.))
                .text_color(palette.accent)
                .flex_shrink_0(),
        );
    }
    row
}

pub(super) fn dropdown_item_req(item: &DropdownItem) -> UiActionReq {
    UiActionReq {
        surface_id: item.id.clone(),
        plugin_id: item.plugin_id.clone(),
        service: item.service.clone(),
        action_id: item.action_id.clone(),
        payload: item.payload.clone(),
    }
}

fn render_dropdown_item_text(item: &DropdownItem, palette: NachoPalette) -> AnyElement {
    let label_color = if item.tone == UiTone::Danger {
        palette.failed_fg
    } else {
        palette.text
    };
    let mut col = v_flex().flex_1().min_w_0().gap_0p5().child(
        div()
            .text_xs()
            .font_weight(FontWeight::MEDIUM)
            .text_color(label_color)
            .truncate()
            .child(item.label.clone()),
    );
    if let Some(sub) = item.subtitle.as_deref().filter(|s| !s.trim().is_empty()) {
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

