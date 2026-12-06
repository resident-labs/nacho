use nacho_contracts::ui::{Axis, BorderSide, NodeStyle, UiNode};
use unicode_width::UnicodeWidthStr;

use crate::icons;
use crate::markdown;
use crate::state::TuiState;

pub fn px_to_cols(px: u16) -> u16 {
    ((u32::from(px) + 4) / 8).clamp(1, u32::from(u16::MAX)) as u16
}

pub fn px_to_rows(px: u16) -> u16 {
    (u32::from(px) / 20).clamp(1, u32::from(u16::MAX)) as u16
}

pub fn pad_x(style: &NodeStyle) -> u16 {
    match style.padding_x.unwrap_or(0) {
        0..=5 => 0,
        6..=19 => 1,
        _ => 2,
    }
}

pub fn pad_y(style: &NodeStyle) -> u16 {
    if style.padding_y.unwrap_or(0) >= 16 {
        1
    } else {
        0
    }
}

pub fn border_insets(border: Option<BorderSide>) -> (u16, u16, u16, u16) {
    match border {
        Some(BorderSide::All) => (1, 1, 1, 1),
        Some(BorderSide::Top) => (0, 0, 1, 0),
        Some(BorderSide::Bottom) => (0, 0, 0, 1),
        Some(BorderSide::Left) => (1, 0, 0, 0),
        Some(BorderSide::Right) => (0, 1, 0, 0),
        None => (0, 0, 0, 0),
    }
}

pub fn gap_cells(gap_px: u16, axis: Axis) -> u16 {
    match axis {
        Axis::Horizontal => u16::from(gap_px > 0),
        Axis::Vertical => u16::from(gap_px >= 10),
    }
}

pub fn is_skipped(node: &UiNode) -> bool {
    matches!(node, UiNode::WindowControls | UiNode::Overlay { .. })
}

pub fn flex_weight(node: &UiNode, axis: Axis) -> Option<u16> {
    match node {
        UiNode::Spacer => Some(1),
        UiNode::Scroll { style, .. } => Some(u16::from(style.flex_grow.unwrap_or(1).max(1))),
        UiNode::SplitPane { .. } => Some(1),
        UiNode::Box { style, children } | UiNode::Clickable { style, children, .. } => {
            if let Some(grow) = style.flex_grow {
                return Some(u16::from(grow.max(1)));
            }
            if axis == Axis::Vertical && style.full_height && style.height.is_none() {
                return Some(1);
            }
            if axis == Axis::Horizontal && style.width.is_some() {
                return None;
            }
            if axis == Axis::Vertical && style.height.is_some() {
                return None;
            }
            if style.axis == axis
                && children
                    .iter()
                    .any(|child| flex_weight(child, axis).is_some())
            {
                return Some(1);
            }
            None
        }
        _ => None,
    }
}

pub fn measure_width(node: &UiNode, state: &TuiState) -> u16 {
    match node {
        UiNode::WindowControls | UiNode::Overlay { .. } => 0,
        UiNode::Spacer | UiNode::Divider => 1,
        UiNode::Text { value, .. }
        | UiNode::RichText { value, .. }
        | UiNode::SelectableText { value, .. } => str_cols(value),
        UiNode::Icon { name, .. } => str_cols(icons::glyph(name)),
        UiNode::StatusDot { .. } => 1,
        UiNode::Avatar { .. } => 3,
        UiNode::Badge { label, .. } => str_cols(label).saturating_add(2),
        UiNode::Spinner { label, .. } => label
            .as_deref()
            .map_or(2, |text| str_cols(text).saturating_add(2)),
        UiNode::Button { label, .. } => str_cols(label).saturating_add(4),
        UiNode::ActionButton { label, icon, .. } => measure_action_btn_w(label.as_deref(), icon.as_deref()),
        UiNode::Dropdown { label, icon, .. } => measure_dropdown_w(label, icon.as_deref()),
        UiNode::ToggleSwitch { label, .. } => label
            .as_deref()
            .map_or(5, |text| str_cols(text).saturating_add(6)),
        UiNode::KeyValue { key, value } => str_cols(key)
            .saturating_add(str_cols(value))
            .saturating_add(2),
        UiNode::Box { style, children } | UiNode::Clickable { style, children, .. } => {
            measure_box_w(style, children, state)
        }
        UiNode::Row { gap, children } => measure_row_w(*gap, children, state),
        UiNode::Column { children, .. } => children
            .iter()
            .map(|c| measure_width(c, state))
            .max()
            .unwrap_or(0),
        UiNode::Composer { .. } | UiNode::TextInput { .. } => u16::MAX,
        _ => 24,
    }
}

fn measure_action_btn_w(label: Option<&str>, icon: Option<&str>) -> u16 {
    let icon_w = icon.map_or(0, |name| str_cols(icons::glyph(name)));
    let label_w = label.map_or(0, str_cols);
    let sep = u16::from(icon_w > 0 && label_w > 0);
    icon_w.saturating_add(sep).saturating_add(label_w).saturating_add(2)
}

fn measure_dropdown_w(label: &str, icon: Option<&str>) -> u16 {
    let icon_w = icon.map_or(0, |name| str_cols(icons::glyph(name)).saturating_add(1));
    icon_w.saturating_add(str_cols(label)).saturating_add(4)
}

fn measure_box_w(style: &NodeStyle, children: &[UiNode], state: &TuiState) -> u16 {
    if let Some(w) = style.width {
        return px_to_cols(w);
    }
    let (bl, br, _, _) = border_insets(style.border);
    let px = pad_x(style).saturating_mul(2).saturating_add(bl).saturating_add(br);
    let inner = match style.axis {
        Axis::Horizontal => measure_row_w(style.gap.unwrap_or(0), children, state),
        Axis::Vertical => children
            .iter()
            .filter(|c| !is_skipped(c))
            .map(|c| measure_width(c, state))
            .max()
            .unwrap_or(0),
    };
    let total = inner.saturating_add(px);
    style.max_width.map_or(total, |max| total.min(px_to_cols(max)))
}

fn measure_row_w(gap_px: u16, children: &[UiNode], state: &TuiState) -> u16 {
    let visible: Vec<&UiNode> = children.iter().filter(|c| !is_skipped(c)).collect();
    if visible.is_empty() {
        return 0;
    }
    let gap = gap_cells(gap_px, Axis::Horizontal);
    let sum: u16 = visible
        .iter()
        .map(|child| measure_width(child, state))
        .fold(0u16, u16::saturating_add);
    sum.saturating_add(gap.saturating_mul((visible.len().saturating_sub(1)) as u16))
}

pub fn measure_height(node: &UiNode, width: u16, state: &TuiState) -> u16 {
    let avail = width.max(1);
    if is_skipped(node) {
        return 0;
    }
    if is_single_row_leaf(node) {
        return 1;
    }
    match node {
        UiNode::Text { value, .. }
        | UiNode::RichText { value, .. }
        | UiNode::SelectableText { value, .. } => markdown::count_wrapped_lines(value, avail),
        UiNode::Markdown { content, .. } => {
            let lines = markdown::render_lines(content, avail, &crate::theme::Palette::dark());
            u16::try_from(lines.len().max(1)).unwrap_or(u16::MAX)
        }
        UiNode::Code { value, .. } => {
            u16::try_from(value.lines().count().max(1) + 2).unwrap_or(u16::MAX)
        }
        UiNode::DiffView { lines, .. } => u16::try_from(lines.len().max(1) + 2).unwrap_or(u16::MAX),
        UiNode::ListItem { subtitle, .. } => {
            if subtitle.as_deref().is_some_and(|s| !s.is_empty()) {
                2
            } else {
                1
            }
        }
        UiNode::TextInput { .. } => 3,
        UiNode::Composer { field_id, .. } => measure_composer_h(field_id, avail, state),
        UiNode::Collapsible {
            id,
            default_open,
            children,
            ..
        } => measure_collapsible_h(id, *default_open, children, avail, state),
        UiNode::Card { children, .. } => {
            measure_stack_h(children, 1, avail.saturating_sub(4).max(1), state).saturating_add(2)
        }
        UiNode::Box { style, children } | UiNode::Clickable { style, children, .. } => {
            measure_box_h(style, children, avail, state)
        }
        UiNode::Column { gap, children } => {
            measure_stack_h(children, gap_cells(*gap, Axis::Vertical), avail, state)
        }
        UiNode::Row { children, .. } => measure_row_h(children, avail, state),
        UiNode::Grid {
            columns,
            gap,
            children,
        } => measure_grid_h(*columns, *gap, children, avail, state),
        UiNode::Scroll { style, .. } => style.height.map_or(6, px_to_rows),
        UiNode::SplitPane { .. } => 8,
        _ => 1,
    }
}

fn is_single_row_leaf(node: &UiNode) -> bool {
    matches!(
        node,
        UiNode::Spacer
            | UiNode::Divider
            | UiNode::Icon { .. }
            | UiNode::StatusDot { .. }
            | UiNode::Avatar { .. }
            | UiNode::Badge { .. }
            | UiNode::Spinner { .. }
            | UiNode::Button { .. }
            | UiNode::ActionButton { .. }
            | UiNode::Dropdown { .. }
            | UiNode::ToggleSwitch { .. }
            | UiNode::KeyValue { .. }
            | UiNode::Progress { .. }
            | UiNode::Image { .. }
            | UiNode::ImageGallery { .. }
            | UiNode::FilePreview { .. }
    )
}

fn measure_composer_h(field_id: &str, avail: u16, state: &TuiState) -> u16 {
    let text = state.input_text(field_id);
    let inner_w = avail.saturating_sub(4).max(1);
    let text_lines = if text.is_empty() {
        1
    } else {
        markdown::count_wrapped_lines(&text, inner_w).clamp(1, 5)
    };
    text_lines.saturating_add(4)
}

fn measure_collapsible_h(
    id: &str,
    default_open: bool,
    children: &[UiNode],
    avail: u16,
    state: &TuiState,
) -> u16 {
    if !state.is_collapsible_open(id, default_open) {
        return 1;
    }
    let inner_w = avail.saturating_sub(2).max(1);
    let body_h = measure_stack_h(children, 0, inner_w, state);
    body_h.saturating_add(1)
}

fn measure_box_h(style: &NodeStyle, children: &[UiNode], avail: u16, state: &TuiState) -> u16 {
    if let Some(h) = style.height {
        return px_to_rows(h);
    }
    let (bl, br, bt, bb) = border_insets(style.border);
    let w = style
        .max_width
        .map_or(avail, |max| avail.min(px_to_cols(max)));
    let inner_w = w
        .saturating_sub(pad_x(style).saturating_mul(2))
        .saturating_sub(bl)
        .saturating_sub(br)
        .max(1);
    let inner_h = match style.axis {
        Axis::Vertical => measure_stack_h(
            children,
            gap_cells(style.gap.unwrap_or(0), Axis::Vertical),
            inner_w,
            state,
        ),
        Axis::Horizontal => measure_row_h(children, inner_w, state),
    };
    inner_h
        .saturating_add(pad_y(style).saturating_mul(2))
        .saturating_add(bt)
        .saturating_add(bb)
}

pub fn measure_stack_h(children: &[UiNode], gap: u16, avail_w: u16, state: &TuiState) -> u16 {
    let visible: Vec<&UiNode> = children.iter().filter(|c| !is_skipped(c)).collect();
    if visible.is_empty() {
        return 0;
    }
    let sum: u16 = visible
        .iter()
        .map(|child| measure_height(child, avail_w, state))
        .fold(0u16, u16::saturating_add);
    sum.saturating_add(gap.saturating_mul((visible.len().saturating_sub(1)) as u16))
}

fn measure_row_h(children: &[UiNode], avail_w: u16, state: &TuiState) -> u16 {
    let visible: Vec<&UiNode> = children.iter().filter(|c| !is_skipped(c)).collect();
    if visible.is_empty() {
        return 0;
    }
    let widths = distribute_horizontal(&visible, avail_w, 1, state);
    visible
        .iter()
        .zip(widths)
        .map(|(child, w)| measure_height(child, w.max(1), state))
        .max()
        .unwrap_or(1)
}

fn measure_grid_h(
    columns: u8,
    gap_px: u16,
    children: &[UiNode],
    avail_w: u16,
    state: &TuiState,
) -> u16 {
    let cols = usize::from(columns.max(1));
    let gap_x = gap_cells(gap_px, Axis::Horizontal);
    let gap_y = gap_cells(gap_px, Axis::Vertical);
    let col_w = avail_w
        .saturating_sub(gap_x.saturating_mul((cols.saturating_sub(1)) as u16))
        / (cols as u16);
    let visible: Vec<&UiNode> = children.iter().filter(|c| !is_skipped(c)).collect();
    let mut total = 0u16;
    for (row_idx, chunk) in visible.chunks(cols).enumerate() {
        if row_idx > 0 {
            total = total.saturating_add(gap_y);
        }
        let row_h = chunk
            .iter()
            .map(|c| measure_height(c, col_w.max(1), state))
            .max()
            .unwrap_or(1);
        total = total.saturating_add(row_h);
    }
    total
}

pub fn distribute_horizontal(
    children: &[&UiNode],
    avail_w: u16,
    gap: u16,
    state: &TuiState,
) -> Vec<u16> {
    if children.is_empty() {
        return Vec::new();
    }
    let total_gap = gap.saturating_mul((children.len().saturating_sub(1)) as u16);
    let usable = avail_w.saturating_sub(total_gap);
    let mut sizes = vec![0u16; children.len()];
    let mut flex_total = 0u32;
    let mut fixed_total = 0u32;
    let mut flex_flags = vec![0u16; children.len()];
    for (idx, child) in children.iter().enumerate() {
        if let Some(weight) = flex_weight(child, Axis::Horizontal) {
            flex_flags[idx] = weight;
            flex_total += u32::from(weight);
        } else {
            let measured = clamp_horizontal_child(child, measure_width(child, state), usable);
            sizes[idx] = measured;
            fixed_total += u32::from(measured);
        }
    }
    scale_fixed_if_overflow(&mut sizes, &flex_flags, fixed_total, usable);
    distribute_flex(&mut sizes, &flex_flags, flex_total, usable);
    sizes
}

fn clamp_horizontal_child(child: &UiNode, measured: u16, usable: u16) -> u16 {
    if let UiNode::Box { style, .. } = child
        && style.width.is_some()
        && usable > 20
    {
        return measured.min(usable / 2);
    }
    measured.min(usable)
}

pub fn distribute_vertical(
    children: &[&UiNode],
    avail_h: u16,
    avail_w: u16,
    gap: u16,
    state: &TuiState,
) -> Vec<u16> {
    if children.is_empty() {
        return Vec::new();
    }
    let total_gap = gap.saturating_mul((children.len().saturating_sub(1)) as u16);
    let usable = avail_h.saturating_sub(total_gap);
    let mut sizes = vec![0u16; children.len()];
    let mut flex_total = 0u32;
    let mut fixed_total = 0u32;
    let mut flex_flags = vec![0u16; children.len()];
    for (idx, child) in children.iter().enumerate() {
        if let Some(weight) = flex_weight(child, Axis::Vertical) {
            flex_flags[idx] = weight;
            flex_total += u32::from(weight);
        } else {
            let measured = measure_height(child, avail_w, state).min(usable);
            sizes[idx] = measured;
            fixed_total += u32::from(measured);
        }
    }
    scale_fixed_if_overflow(&mut sizes, &flex_flags, fixed_total, usable);
    distribute_flex(&mut sizes, &flex_flags, flex_total, usable);
    sizes
}

fn scale_fixed_if_overflow(sizes: &mut [u16], flex: &[u16], fixed_total: u32, usable: u16) {
    let cap = u32::from(usable);
    if fixed_total <= cap || fixed_total == 0 {
        return;
    }
    for (size, &weight) in sizes.iter_mut().zip(flex) {
        if weight == 0 {
            *size = ((u32::from(*size) * cap) / fixed_total) as u16;
        }
    }
}

fn distribute_flex(sizes: &mut [u16], flex: &[u16], flex_total: u32, usable: u16) {
    if flex_total == 0 {
        return;
    }
    let used: u16 = sizes.iter().copied().fold(0u16, u16::saturating_add);
    let rem = u32::from(usable.saturating_sub(used));
    let mut assigned = 0u32;
    let mut last_flex = None;
    for (idx, &weight) in flex.iter().enumerate() {
        if weight > 0 {
            let share = (rem * u32::from(weight)) / flex_total;
            sizes[idx] = share as u16;
            assigned += share;
            last_flex = Some(idx);
        }
    }
    if let Some(last) = last_flex
        && rem > assigned
    {
        sizes[last] = sizes[last].saturating_add((rem - assigned) as u16);
    }
}

pub fn str_cols(text: &str) -> u16 {
    u16::try_from(UnicodeWidthStr::width(text)).unwrap_or(u16::MAX)
}
