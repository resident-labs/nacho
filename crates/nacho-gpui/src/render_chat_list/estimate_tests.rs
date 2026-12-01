use super::*;

fn message_list(count: usize) -> VirtualListData {
    let nodes: Vec<UiNode> = (0..count)
        .map(|n| UiNode::Markdown {
            id: format!("m{n}"),
            content: "hello".to_owned(),
            stream_smooth: false,
        })
        .collect();
    build_virtual_list_data(&NodeStyle::default(), ScrollMode::VirtualizedTail, &nodes)
}

fn content_height(entry: &VirtualScrollEntry) -> f32 {
    f32::from(entry.state.max_offset_for_scrollbar().y)
}

#[test]
fn estimate_falls_back_to_a_constant_before_any_row_is_measured() {
    assert_eq!(RowHeights::default().estimate(), px(UNMEASURED_ROW_PX));
}

#[test]
fn estimate_is_the_average_of_measured_rows() {
    let heights = RowHeights::default().record(40.0).record(80.0);
    assert_eq!(heights.estimate(), px(60.0));
}

#[test]
fn estimate_keeps_following_recent_rows_past_the_sample_limit() {
    let mut heights = RowHeights::default();
    for _ in 0..ROW_SAMPLE_LIMIT {
        heights = heights.record(20.0);
    }
    for _ in 0..ROW_SAMPLE_LIMIT {
        heights = heights.record(100.0);
    }
    assert!(heights.count <= ROW_SAMPLE_LIMIT);
    assert!(f32::from(heights.estimate()) > 70.0);
}

#[test]
fn a_new_list_counts_every_row_with_the_fallback_height() {
    let mut entries = HashMap::new();
    let next = HashMap::from([("chat".to_owned(), message_list(10))]);
    sync_virtual_scrolls(&mut entries, next);
    assert_eq!(content_height(&entries["chat"]), 10.0 * UNMEASURED_ROW_PX);
}

#[test]
fn appended_rows_count_with_the_measured_estimate() {
    let mut entries = HashMap::new();
    sync_virtual_scrolls(
        &mut entries,
        HashMap::from([("chat".to_owned(), message_list(10))]),
    );
    entries["chat"]
        .row_heights
        .set(RowHeights::default().record(100.0));
    sync_virtual_scrolls(
        &mut entries,
        HashMap::from([("chat".to_owned(), message_list(12))]),
    );
    assert_eq!(
        content_height(&entries["chat"]),
        10.0 * UNMEASURED_ROW_PX + 200.0
    );
}

#[test]
fn rows_whose_heights_were_dropped_are_refilled_on_the_next_render() {
    let mut entries = HashMap::new();
    sync_virtual_scrolls(
        &mut entries,
        HashMap::from([("chat".to_owned(), message_list(10))]),
    );
    entries["chat"].state.reset(10);
    assert_eq!(content_height(&entries["chat"]), 0.0);
    let style = NodeStyle::default();
    let args = VirtualScrollRenderArgs {
        id: "chat",
        style: &style,
        mode: ScrollMode::VirtualizedTail,
        on_near_start: None,
        on_near_end: None,
        children: &[],
    };
    let entry = ensure_virtual_entry(&mut entries, &args);
    assert_eq!(content_height(entry), 10.0 * UNMEASURED_ROW_PX);
}
