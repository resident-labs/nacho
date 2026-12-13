use nacho_contracts::ui::{TextSize, UiNode, UiTone};
use serde_json::json;

use super::tool_event;
use crate::{events, nodes};

#[test]
fn empty_response_ends_the_turn_with_a_muted_note() {
    let events = [
        tool_event(1, "assistant_message", json!({"content": "Checking."})),
        tool_event(2, "empty_response", json!({"content": "No reply."})),
    ];
    let tree = events::build(&events, &Default::default());
    let [UiNode::Box { children, .. }] = tree.as_slice() else {
        panic!("expected one assistant turn");
    };
    assert_eq!(children.len(), 2);
    assert_eq!(
        children[1],
        nodes::text("No reply.", TextSize::Xs, UiTone::Muted)
    );
    assert!(!serde_json::to_string(&tree).unwrap().contains("msg-fork-1"));
}

#[test]
fn missing_content_uses_the_default_note_but_old_errors_stay_errors() {
    let message = "Model finished without returning a response.";
    let events = [
        tool_event(1, "empty_response", json!({})),
        tool_event(2, "error", json!({"content": message})),
    ];
    let tree = events::build(&events, &Default::default());
    let [UiNode::Box { children, .. }] = tree.as_slice() else {
        panic!("expected one assistant turn");
    };
    assert_eq!(children.len(), 2);
    assert_eq!(
        children[0],
        nodes::text(message, TextSize::Xs, UiTone::Muted)
    );
    assert!(matches!(
        children[1],
        UiNode::Card {
            tone: UiTone::Danger,
            ..
        }
    ));
}
