use std::cell::Cell;
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    AnyElement, Context, FollowMode, IntoElement, ListAlignment, ListState, ParentElement as _,
    Pixels, Styled as _, Window, div, list, px,
};
use gpui_component::scroll::ScrollableElement as _;
use nacho_contracts::ui::{Axis, NodeStyle, ScrollMode, UiActionReq, UiActionTarget, UiNode};

use crate::app::NachoApp;
use crate::theme::NachoPalette;
use crate::ui_renderer::{RenderCtx, render_node};

const BOUNDARY_TRIGGER_PX: f32 = 240.0;
const BOUNDARY_REARM_PX: f32 = 400.0;
const UNMEASURED_ROW_PX: f32 = 64.0;
const ROW_SAMPLE_LIMIT: u32 = 512;

#[derive(Clone, PartialEq)]
pub struct VirtualListRow {
    pub node: UiNode,
    pub gap_above: u16,
    pub animate: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct VirtualListMetrics {
    pub max_width: Option<u16>,
    pub pad_x: u16,
    pub pad_y: u16,
    pub mode: ScrollMode,
}

#[derive(Clone, PartialEq)]
pub struct VirtualListData {
    pub rows: Arc<Vec<VirtualListRow>>,
    pub metrics: VirtualListMetrics,
}

pub struct VirtualScrollEntry {
    pub data: VirtualListData,
    pub state: ListState,
    pub near_start_fired: bool,
    pub near_end_fired: bool,
    pub row_heights: Rc<Cell<RowHeights>>,
}

#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct RowHeights {
    total: f32,
    count: u32,
}

impl RowHeights {
    fn record(self, height: f32) -> Self {
        let (total, count) = if self.count >= ROW_SAMPLE_LIMIT {
            (self.total / 2.0, self.count / 2)
        } else {
            (self.total, self.count)
        };
        Self {
            total: total + height,
            count: count + 1,
        }
    }

    fn estimate(self) -> Pixels {
        if self.count == 0 {
            px(UNMEASURED_ROW_PX)
        } else {
            px(self.total / self.count as f32)
        }
    }
}

fn fill_unmeasured_rows(state: &ListState, heights: RowHeights) {
    state.clone().with_uniform_item_height(heights.estimate());
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum VirtualSyncOutcome {
    Unchanged,
    Updated,
    Reset,
}

pub struct VirtualScrollRenderArgs<'a> {
    pub id: &'a str,
    pub style: &'a NodeStyle,
    pub mode: ScrollMode,
    pub on_near_start: Option<&'a UiActionTarget>,
    pub on_near_end: Option<&'a UiActionTarget>,
    pub children: &'a [UiNode],
}

pub fn new_list_state(mode: ScrollMode) -> ListState {
    let state = ListState::new(0, ListAlignment::Top, px(280.));
    apply_follow_mode(&state, mode);
    state
}

fn apply_follow_mode(state: &ListState, mode: ScrollMode) {
    if mode == ScrollMode::VirtualizedTail {
        state.set_follow_mode(FollowMode::Tail);
    } else {
        state.set_follow_mode(FollowMode::Normal);
    }
}

pub fn take_virtual_scrolls(root: &mut UiNode) -> HashMap<String, VirtualListData> {
    let mut out = HashMap::new();
    collect_virtual_scrolls_mut(root, &mut out);
    out
}

pub fn build_virtual_list_data(
    style: &NodeStyle,
    mode: ScrollMode,
    children: &[UiNode],
) -> VirtualListData {
    build_virtual_list_data_owned(style, mode, children.to_vec())
}

fn build_virtual_list_data_owned(
    style: &NodeStyle,
    mode: ScrollMode,
    children: Vec<UiNode>,
) -> VirtualListData {
    let pad_x = style.padding_x.unwrap_or(0);
    let pad_y = style.padding_y.unwrap_or(0);
    let default_gap = style.gap.unwrap_or(12);
    let (items, max_width, item_gap) = unwrap_centered_owned(children, default_gap);
    let mut rows = Vec::with_capacity(items.len());
    for (idx, item) in items.into_iter().enumerate() {
        let first_gap = if idx == 0 { 0 } else { item_gap };
        push_turn_rows_owned(item, first_gap, &mut rows);
    }
    VirtualListData {
        rows: Arc::new(rows),
        metrics: VirtualListMetrics {
            max_width,
            pad_x,
            pad_y,
            mode,
        },
    }
}

pub fn sync_virtual_scrolls(
    entries: &mut HashMap<String, VirtualScrollEntry>,
    next_map: HashMap<String, VirtualListData>,
) -> VirtualSyncOutcome {
    let mut outcome = VirtualSyncOutcome::Unchanged;
    let prev_len = entries.len();
    entries.retain(|id, _| next_map.contains_key(id));
    if entries.len() != prev_len {
        outcome = VirtualSyncOutcome::Updated;
    }
    for (id, next_data) in next_map {
        if let Some(entry) = entries.get_mut(&id) {
            let item_outcome = sync_single_list_state(&entry.data, &next_data, &entry.state);
            if item_outcome == VirtualSyncOutcome::Reset {
                apply_follow_mode(&entry.state, next_data.metrics.mode);
            }
            if item_outcome != VirtualSyncOutcome::Unchanged {
                if entry.data.rows.len() != next_data.rows.len() {
                    entry.near_start_fired = false;
                    entry.near_end_fired = false;
                }
                fill_unmeasured_rows(&entry.state, entry.row_heights.get());
                entry.data = next_data;
                outcome = merge_outcome(outcome, item_outcome);
            }
        } else {
            let state = new_list_state(next_data.metrics.mode);
            state.reset_with_uniform_height(next_data.rows.len(), px(UNMEASURED_ROW_PX));
            if next_data.metrics.mode == ScrollMode::VirtualizedTail {
                state.scroll_to_end();
            }
            entries.insert(
                id,
                VirtualScrollEntry {
                    data: next_data,
                    state,
                    near_start_fired: false,
                    near_end_fired: false,
                    row_heights: Rc::default(),
                },
            );
            outcome = VirtualSyncOutcome::Reset;
        }
    }
    outcome
}

fn merge_outcome(a: VirtualSyncOutcome, b: VirtualSyncOutcome) -> VirtualSyncOutcome {
    match (a, b) {
        (VirtualSyncOutcome::Reset, _) | (_, VirtualSyncOutcome::Reset) => {
            VirtualSyncOutcome::Reset
        }
        (VirtualSyncOutcome::Updated, _) | (_, VirtualSyncOutcome::Updated) => {
            VirtualSyncOutcome::Updated
        }
        _ => VirtualSyncOutcome::Unchanged,
    }
}

pub fn sync_single_list_state(
    prev: &VirtualListData,
    next: &VirtualListData,
    state: &ListState,
) -> VirtualSyncOutcome {
    let next_len = next.rows.len();
    let tail = next.metrics.mode == ScrollMode::VirtualizedTail;
    let same_mode = prev.metrics.mode == next.metrics.mode;
    let diff = if same_mode {
        diff_rows(&prev.rows, &next.rows)
    } else {
        None
    };
    let Some(diff) = diff else {
        if !same_mode {
            apply_follow_mode(state, next.metrics.mode);
        }
        state.reset(next_len);
        if tail {
            state.scroll_to_end();
        }
        return VirtualSyncOutcome::Reset;
    };
    if diff.is_empty() {
        return if prev.metrics == next.metrics {
            VirtualSyncOutcome::Unchanged
        } else {
            VirtualSyncOutcome::Updated
        };
    }
    diff.apply(state);
    if tail && state.is_following_tail() {
        state.scroll_to_end();
    }
    VirtualSyncOutcome::Updated
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RowDiff {
    dropped_front: usize,
    added_front: usize,
    remeasured: Range<usize>,
    spliced: Range<usize>,
    inserted: usize,
}

impl RowDiff {
    fn is_empty(&self) -> bool {
        self.dropped_front == 0
            && self.added_front == 0
            && self.remeasured.is_empty()
            && self.spliced.is_empty()
            && self.inserted == 0
    }

    fn apply(&self, state: &ListState) {
        if self.dropped_front > 0 || self.added_front > 0 {
            state.splice(0..self.dropped_front, self.added_front);
        }
        if !self.remeasured.is_empty() {
            state.remeasure_items(self.remeasured.clone());
        }
        if !self.spliced.is_empty() || self.inserted > 0 {
            state.splice(self.spliced.clone(), self.inserted);
        }
    }
}

fn diff_rows(prev: &[VirtualListRow], next: &[VirtualListRow]) -> Option<RowDiff> {
    let (dropped_front, added_front) = align_front(prev, next);
    let old = &prev[dropped_front..];
    let new = &next[added_front..];
    let prefix = common_len(old.iter(), new.iter());
    let suffix =
        common_len(old.iter().rev(), new.iter().rev()).min(old.len().min(new.len()) - prefix);
    let old_end = old.len() - suffix;
    let new_changed = new.len() - prefix - suffix;
    let kept = (old_end - prefix).min(new_changed);
    let old_kept = &old[prefix..prefix + kept];
    let new_kept = &new[prefix..prefix + kept];
    let shared = dropped_front + added_front + prefix + suffix > 0
        || old_kept.iter().zip(new_kept).any(|(a, b)| a == b);
    if !shared && !prev.is_empty() {
        return None;
    }
    let changed = old_kept
        .iter()
        .zip(new_kept)
        .rposition(|(a, b)| a != b)
        .map_or(0, |ix| ix + 1);
    let start = added_front + prefix;
    Some(RowDiff {
        dropped_front,
        added_front,
        remeasured: start..start + changed,
        spliced: start + kept..added_front + old_end,
        inserted: new_changed - kept,
    })
}

fn align_front(prev: &[VirtualListRow], next: &[VirtualListRow]) -> (usize, usize) {
    let (Some(first_prev), Some(first_next)) = (prev.first(), next.first()) else {
        return (0, 0);
    };
    if first_prev.node == first_next.node {
        return (0, 0);
    }
    if let Some(dropped) = prev.iter().position(|row| row.node == first_next.node) {
        return (dropped, 0);
    }
    next.iter()
        .position(|row| row.node == first_prev.node)
        .map_or((0, 0), |added| (0, added))
}

fn common_len<'a>(
    a: impl Iterator<Item = &'a VirtualListRow>,
    b: impl Iterator<Item = &'a VirtualListRow>,
) -> usize {
    a.zip(b).take_while(|(x, y)| x == y).count()
}

fn ensure_virtual_entry<'a>(
    entries: &'a mut HashMap<String, VirtualScrollEntry>,
    args: &VirtualScrollRenderArgs<'_>,
) -> &'a mut VirtualScrollEntry {
    let entry = entries.entry(args.id.to_owned()).or_insert_with(|| {
        let data = build_virtual_list_data(args.style, args.mode, args.children);
        let state = new_list_state(args.mode);
        state.reset_with_uniform_height(data.rows.len(), px(UNMEASURED_ROW_PX));
        if args.mode == ScrollMode::VirtualizedTail {
            state.scroll_to_end();
        }
        VirtualScrollEntry {
            data,
            state,
            near_start_fired: false,
            near_end_fired: false,
            row_heights: Rc::default(),
        }
    });
    let total = entry.data.rows.len();
    if entry.state.item_count() != total {
        entry
            .state
            .reset_with_uniform_height(total, entry.row_heights.get().estimate());
        apply_follow_mode(&entry.state, args.mode);
        if args.mode == ScrollMode::VirtualizedTail {
            entry.state.scroll_to_end();
        }
    }
    if entry.state.is_scrolled_to_end().is_none() {
        fill_unmeasured_rows(&entry.state, entry.row_heights.get());
    }
    entry
}

pub fn render_virtual_scroll(
    rctx: &mut RenderCtx<'_, '_>,
    args: &VirtualScrollRenderArgs<'_>,
) -> AnyElement {
    let entry = ensure_virtual_entry(&mut rctx.app.virtual_scrolls, args);
    let list_state = entry.state.clone();
    let heights = Rc::clone(&entry.row_heights);
    let rows = Arc::clone(&entry.data.rows);
    let metrics = entry.data.metrics;
    let total = rows.len();
    let actions = check_boundary_triggers(entry, args.id, args.on_near_start, args.on_near_end);
    for req in actions {
        rctx.app.dispatch_ui_action(req, rctx.cx);
    }
    let view = rctx.cx.entity().clone();
    let palette = rctx.palette;
    let list_id = args.id.to_owned();
    let list_el = list(list_state.clone(), move |ix, window, cx| {
        let Some(row) = rows.get(ix) else {
            return div().into_any_element();
        };
        let spec = RowRenderSpec {
            list_id: &list_id,
            row,
            ix,
            total,
            metrics,
            palette,
        };
        let row = view.update(cx, |this, cx| render_virtual_row(this, &spec, window, cx));
        record_row_height(row, Rc::clone(&heights))
    })
    .size_full();

    div()
        .relative()
        .flex()
        .flex_col()
        .flex_1()
        .w_full()
        .min_h_0()
        .min_w_0()
        .overflow_hidden()
        .child(list_el)
        .vertical_scrollbar(&list_state)
        .into_any_element()
}

fn record_row_height(row: AnyElement, heights: Rc<Cell<RowHeights>>) -> AnyElement {
    div()
        .w_full()
        .on_children_prepainted(move |bounds, _, _| {
            if let Some(row) = bounds.first() {
                heights.set(heights.get().record(f32::from(row.size.height)));
            }
        })
        .child(row)
        .into_any_element()
}

fn check_boundary_triggers(
    entry: &mut VirtualScrollEntry,
    scroll_id: &str,
    on_near_start: Option<&UiActionTarget>,
    on_near_end: Option<&UiActionTarget>,
) -> Vec<UiActionReq> {
    let mut actions = Vec::new();
    let max_y = f32::from(entry.state.max_offset_for_scrollbar().y);
    if max_y <= 0.0 {
        return actions;
    }
    let pos_y = (-f32::from(entry.state.scroll_px_offset_for_scrollbar().y)).max(0.0);
    if let Some(target) = on_near_start {
        if pos_y <= BOUNDARY_TRIGGER_PX && !entry.near_start_fired {
            entry.near_start_fired = true;
            actions.push(target_to_req(scroll_id, target));
        } else if pos_y > BOUNDARY_REARM_PX {
            entry.near_start_fired = false;
        }
    }
    if let Some(target) = on_near_end {
        if pos_y + BOUNDARY_TRIGGER_PX >= max_y && !entry.near_end_fired {
            entry.near_end_fired = true;
            actions.push(target_to_req(scroll_id, target));
        } else if pos_y + BOUNDARY_REARM_PX < max_y {
            entry.near_end_fired = false;
        }
    }
    actions
}

fn target_to_req(scroll_id: &str, target: &UiActionTarget) -> UiActionReq {
    UiActionReq {
        surface_id: scroll_id.to_owned(),
        plugin_id: target.plugin_id.clone(),
        service: target.service.clone(),
        action_id: target.action_id.clone(),
        payload: target.payload.clone(),
    }
}

struct RowRenderSpec<'a> {
    list_id: &'a str,
    row: &'a VirtualListRow,
    ix: usize,
    total: usize,
    metrics: VirtualListMetrics,
    palette: NachoPalette,
}

fn render_virtual_row(
    app: &mut NachoApp,
    spec: &RowRenderSpec<'_>,
    window: &mut Window,
    cx: &mut Context<'_, NachoApp>,
) -> AnyElement {
    let mut rctx = RenderCtx {
        app,
        window,
        cx,
        palette: spec.palette,
        suppress_animations: !spec.row.animate,
        overlays: None,
    };
    let row_path = format!("vscroll-{}-row-{}", spec.list_id, spec.ix);
    let content = render_node(&mut rctx, &spec.row.node, &row_path);
    let top_pad = if spec.ix == 0 {
        f32::from(spec.metrics.pad_y)
    } else {
        f32::from(spec.row.gap_above)
    };
    let bottom_pad = if spec.ix + 1 == spec.total {
        f32::from(spec.metrics.pad_y)
    } else {
        0.0
    };
    let inner = if let Some(max_w) = spec.metrics.max_width {
        div()
            .w_full()
            .max_w(px(f32::from(max_w)))
            .mx_auto()
            .min_w_0()
            .child(content)
    } else {
        div().w_full().min_w_0().child(content)
    };
    div()
        .w_full()
        .px(px(f32::from(spec.metrics.pad_x)))
        .pt(px(top_pad))
        .pb(px(bottom_pad))
        .child(inner)
        .into_any_element()
}

fn unwrap_centered_owned(
    mut children: Vec<UiNode>,
    default_gap: u16,
) -> (Vec<UiNode>, Option<u16>, u16) {
    if children.len() == 1
        && let Some(UiNode::Box { style, .. }) = children.first()
        && style.center_x
        && let Some(UiNode::Box {
            style,
            children: inner,
        }) = children.pop()
    {
        return (inner, style.max_width, style.gap.unwrap_or(default_gap));
    }
    (children, None, default_gap)
}

fn push_turn_rows_owned(turn: UiNode, first_gap: u16, out: &mut Vec<VirtualListRow>) {
    if let UiNode::Box { style, children } = turn {
        if is_flattenable_turn_box(&style) && !children.is_empty() {
            let item_gap = style.gap.unwrap_or(6);
            for (idx, item) in children.into_iter().enumerate() {
                let gap_above = if idx == 0 { first_gap } else { item_gap };
                let animate = is_live_node(&item);
                out.push(VirtualListRow {
                    node: item,
                    gap_above,
                    animate,
                });
            }
            return;
        }
        let wrapped = UiNode::Box { style, children };
        let animate = is_live_node(&wrapped);
        out.push(VirtualListRow {
            node: wrapped,
            gap_above: first_gap,
            animate,
        });
        return;
    }
    let animate = is_live_node(&turn);
    out.push(VirtualListRow {
        node: turn,
        gap_above: first_gap,
        animate,
    });
}

fn is_flattenable_turn_box(style: &NodeStyle) -> bool {
    style.axis == Axis::Vertical
        && style.bg.is_none()
        && style.border.is_none()
        && style.hover_group.is_none()
        && style.reveal_on_hover_group.is_none()
        && style.animation.is_none()
        && style.padding_x.is_none()
        && style.padding_y.is_none()
        && style.drag.is_none()
        && style.drop.is_none()
}

fn is_live_node(node: &UiNode) -> bool {
    match node {
        UiNode::Spinner { .. } => true,
        UiNode::Collapsible { live, .. } => *live,
        UiNode::Markdown { stream_smooth, .. } => *stream_smooth,
        UiNode::Box { style, .. } => style.animation.as_ref().is_some_and(|a| a.live),
        _ => false,
    }
}

fn collect_virtual_scrolls_mut(node: &mut UiNode, out: &mut HashMap<String, VirtualListData>) {
    match node {
        UiNode::Scroll {
            id,
            style,
            mode,
            children,
            ..
        } => {
            if *mode != ScrollMode::Standard {
                let taken = std::mem::take(children);
                out.insert(id.clone(), build_virtual_list_data_owned(style, *mode, taken));
                return;
            }
            for child in children {
                collect_virtual_scrolls_mut(child, out);
            }
        }
        UiNode::Box { children, .. }
        | UiNode::Clickable { children, .. }
        | UiNode::Overlay { children, .. }
        | UiNode::Column { children, .. }
        | UiNode::Row { children, .. }
        | UiNode::Grid { children, .. }
        | UiNode::Card { children, .. } => {
            for child in children {
                collect_virtual_scrolls_mut(child, out);
            }
        }
        UiNode::SplitPane { first, second, .. } => {
            collect_virtual_scrolls_mut(first, out);
            collect_virtual_scrolls_mut(second, out);
        }
        _ => {}
    }
}

#[cfg(test)]
mod estimate_tests;

#[cfg(test)]
mod sync_tests;

#[cfg(test)]
mod tests {
    use nacho_contracts::ui::UiTone;

    use super::*;

    fn markdown_box(id: &str) -> UiNode {
        UiNode::Box {
            style: NodeStyle {
                axis: Axis::Vertical,
                gap: Some(2),
                hover_group: Some(id.to_owned()),
                ..NodeStyle::default()
            },
            children: vec![UiNode::Markdown {
                id: id.to_owned(),
                content: format!("hello {id}"),
                stream_smooth: false,
            }],
        }
    }

    fn sample_virtual_scroll(id: &str, mode: ScrollMode, turns: Vec<UiNode>) -> UiNode {
        UiNode::Scroll {
            id: id.to_owned(),
            style: NodeStyle {
                axis: Axis::Vertical,
                padding_x: Some(24),
                padding_y: Some(24),
                ..NodeStyle::default()
            },
            mode,
            on_near_start: None,
            on_near_end: None,
            children: vec![UiNode::Box {
                style: NodeStyle {
                    axis: Axis::Vertical,
                    gap: Some(18),
                    max_width: Some(736),
                    center_x: true,
                    ..NodeStyle::default()
                },
                children: turns,
            }],
        }
    }

    #[test]
    fn flattens_assistant_turn_boxes_with_preserved_gaps_and_live_flags() {
        let turn = UiNode::Box {
            style: NodeStyle {
                axis: Axis::Vertical,
                gap: Some(6),
                ..NodeStyle::default()
            },
            children: vec![
                markdown_box("msg-1"),
                UiNode::Text {
                    value: "tool row".to_owned(),
                    tone: UiTone::Muted,
                    bold: false,
                },
                UiNode::Spinner {
                    label: Some("Thinking...".to_owned()),
                    size: Some(14),
                },
            ],
        };
        let mut tree = sample_virtual_scroll(
            "chat-scroll",
            ScrollMode::VirtualizedTail,
            vec![markdown_box("user-1"), turn],
        );
        let mut map = take_virtual_scrolls(&mut tree);
        let data = map.remove("chat-scroll").expect("virtual scroll extracted");
        assert_eq!(data.rows.len(), 4);
        assert_eq!(data.rows[0].gap_above, 0);
        assert_eq!(data.rows[1].gap_above, 18);
        assert_eq!(data.rows[2].gap_above, 6);
        assert_eq!(data.rows[3].gap_above, 6);
        assert!(!data.rows[0].animate);
        assert!(data.rows[3].animate);
        assert_eq!(data.metrics.max_width, Some(736));
        assert_eq!(data.metrics.pad_x, 24);
    }

    #[test]
    fn sync_supports_multiple_generic_virtual_scrolls_and_evicts_stale() {
        let mut entries = HashMap::new();
        let mut t1 = UiNode::Row {
            gap: 8,
            children: vec![
                sample_virtual_scroll(
                    "tickets-list",
                    ScrollMode::VirtualizedTop,
                    vec![markdown_box("tk-1")],
                ),
                sample_virtual_scroll(
                    "chat-scroll",
                    ScrollMode::VirtualizedTail,
                    vec![markdown_box("u1")],
                ),
            ],
        };
        let m1 = take_virtual_scrolls(&mut t1);
        assert_eq!(sync_virtual_scrolls(&mut entries, m1), VirtualSyncOutcome::Reset);
        assert_eq!(entries.len(), 2);

        let mut t2 = sample_virtual_scroll(
            "tickets-list",
            ScrollMode::VirtualizedTop,
            vec![markdown_box("tk-1"), markdown_box("tk-2")],
        );
        let m2 = take_virtual_scrolls(&mut t2);
        assert_eq!(
            sync_virtual_scrolls(&mut entries, m2),
            VirtualSyncOutcome::Updated
        );
        assert_eq!(entries.len(), 1);
        assert!(entries.contains_key("tickets-list"));
        assert_eq!(entries["tickets-list"].state.item_count(), 2);
    }

    #[test]
    fn a_tail_list_replaced_by_other_rows_follows_the_tail_again() {
        let mut entries = HashMap::new();
        let mut first = sample_virtual_scroll(
            "chat-scroll",
            ScrollMode::VirtualizedTail,
            vec![markdown_box("a1"), markdown_box("a2")],
        );
        sync_virtual_scrolls(&mut entries, take_virtual_scrolls(&mut first));
        entries["chat-scroll"]
            .state
            .scroll_to(gpui::ListOffset::default());
        assert!(!entries["chat-scroll"].state.is_following_tail());

        let mut other = sample_virtual_scroll(
            "chat-scroll",
            ScrollMode::VirtualizedTail,
            vec![markdown_box("b1")],
        );
        let outcome = sync_virtual_scrolls(&mut entries, take_virtual_scrolls(&mut other));
        assert_eq!(outcome, VirtualSyncOutcome::Reset);
        assert!(entries["chat-scroll"].state.is_following_tail());
        assert_eq!(entries["chat-scroll"].state.logical_scroll_top().item_ix, 1);
    }
}
