use gpui::{ListOffset, px};

use super::*;

fn message(id: &str, content: &str) -> UiNode {
    UiNode::Markdown {
        id: id.to_owned(),
        content: content.to_owned(),
        stream_smooth: false,
    }
}

fn list_of(mode: ScrollMode, nodes: Vec<UiNode>) -> VirtualListData {
    build_virtual_list_data(&NodeStyle::default(), mode, &nodes)
}

fn messages(mode: ScrollMode, range: Range<usize>) -> VirtualListData {
    let nodes = range.map(|n| message(&format!("m{n}"), "hello")).collect();
    list_of(mode, nodes)
}

fn with_edit(data: &VirtualListData, ix: usize) -> VirtualListData {
    let mut nodes: Vec<UiNode> = data.rows.iter().map(|row| row.node.clone()).collect();
    nodes[ix] = message(&format!("m{ix}"), "edited");
    list_of(data.metrics.mode, nodes)
}

fn state_for(data: &VirtualListData) -> ListState {
    let state = new_list_state(data.metrics.mode);
    state.reset(data.rows.len());
    if data.metrics.mode == ScrollMode::VirtualizedTail {
        state.scroll_to_end();
    }
    state
}

fn scrolled_up(state: &ListState, item_ix: usize) -> ListOffset {
    let offset = ListOffset {
        item_ix,
        offset_in_item: px(12.),
    };
    state.scroll_to(offset);
    offset
}

#[test]
fn a_changed_first_row_is_remeasured_and_keeps_a_scrolled_up_reader() {
    let prev = messages(ScrollMode::VirtualizedTail, 0..6);
    let next = with_edit(&prev, 0);
    let state = state_for(&prev);
    let offset = scrolled_up(&state, 3);
    assert_eq!(
        diff_rows(&prev.rows, &next.rows).map(|diff| diff.remeasured),
        Some(0..1)
    );
    let outcome = sync_single_list_state(&prev, &next, &state);
    assert_eq!(outcome, VirtualSyncOutcome::Updated);
    assert_eq!(state.logical_scroll_top(), offset);
    assert_eq!(state.item_count(), 6);
}

#[test]
fn a_changed_middle_row_remeasures_only_that_row() {
    let prev = messages(ScrollMode::VirtualizedTail, 0..6);
    let next = with_edit(&prev, 2);
    let diff = diff_rows(&prev.rows, &next.rows);
    let expected = RowDiff {
        dropped_front: 0,
        added_front: 0,
        remeasured: 2..3,
        spliced: 3..3,
        inserted: 0,
    };
    assert_eq!(diff, Some(expected));
}

#[test]
fn a_dropped_prefix_keeps_the_reader_on_the_same_row() {
    let prev = messages(ScrollMode::VirtualizedTail, 0..10);
    let next = messages(ScrollMode::VirtualizedTail, 3..11);
    let state = state_for(&prev);
    scrolled_up(&state, 6);
    let diff = diff_rows(&prev.rows, &next.rows);
    assert_eq!(diff.as_ref().map(|diff| diff.dropped_front), Some(3));
    assert_eq!(
        diff.as_ref().map(|diff| diff.remeasured.clone()),
        Some(0..1)
    );
    let outcome = sync_single_list_state(&prev, &next, &state);
    assert_eq!(outcome, VirtualSyncOutcome::Updated);
    assert_eq!(state.logical_scroll_top().item_ix, 3);
    assert_eq!(state.item_count(), 8);
}

#[test]
fn rows_added_in_front_keep_the_reader_on_the_same_row() {
    let prev = messages(ScrollMode::VirtualizedTail, 5..10);
    let next = messages(ScrollMode::VirtualizedTail, 0..10);
    let state = state_for(&prev);
    scrolled_up(&state, 2);
    assert_eq!(
        sync_single_list_state(&prev, &next, &state),
        VirtualSyncOutcome::Updated
    );
    assert_eq!(state.logical_scroll_top().item_ix, 7);
    assert_eq!(state.item_count(), 10);
}

#[test]
fn a_list_following_the_tail_still_follows_appended_rows() {
    let prev = messages(ScrollMode::VirtualizedTail, 0..4);
    let next = with_edit(&messages(ScrollMode::VirtualizedTail, 0..6), 0);
    let state = state_for(&prev);
    assert!(state.is_following_tail());
    assert_eq!(
        sync_single_list_state(&prev, &next, &state),
        VirtualSyncOutcome::Updated
    );
    assert_eq!(state.item_count(), 6);
    assert_eq!(state.logical_scroll_top().item_ix, 6);
}

#[test]
fn a_list_sharing_no_rows_still_resets_to_the_end() {
    let prev = messages(ScrollMode::VirtualizedTail, 0..4);
    let next = messages(ScrollMode::VirtualizedTail, 10..13);
    let state = state_for(&prev);
    scrolled_up(&state, 1);
    assert_eq!(
        sync_single_list_state(&prev, &next, &state),
        VirtualSyncOutcome::Reset
    );
    assert_eq!(state.logical_scroll_top().item_ix, 3);
}

#[test]
fn identical_rows_are_unchanged() {
    let prev = messages(ScrollMode::VirtualizedTop, 0..3);
    let state = state_for(&prev);
    assert_eq!(
        sync_single_list_state(&prev, &prev.clone(), &state),
        VirtualSyncOutcome::Unchanged
    );
}
