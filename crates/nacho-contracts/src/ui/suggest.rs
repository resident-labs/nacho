use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SuggestGroup {
    pub trigger: char,
    #[serde(default)]
    pub items: Vec<Suggestion>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Suggestion {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub insert: String,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::super::UiNode;
    use super::*;

    fn composer(extra: serde_json::Value) -> UiNode {
        let mut node = json!({ "type": "composer", "field_id": "prompt", "action_id": "send" });
        if let (Some(base), Some(more)) = (node.as_object_mut(), extra.as_object()) {
            base.extend(more.clone());
        }
        serde_json::from_value(node).unwrap()
    }

    fn suggest_of(node: &UiNode) -> &[SuggestGroup] {
        match node {
            UiNode::Composer { suggest, .. } => suggest,
            other => panic!("not a composer: {other:?}"),
        }
    }

    #[test]
    fn composer_without_suggest_decodes_with_no_groups() {
        assert!(suggest_of(&composer(json!({}))).is_empty());
    }

    #[test]
    fn composer_suggest_decodes_trigger_and_items() {
        let node = composer(json!({ "suggest": [{
            "trigger": "/",
            "items": [{ "label": "pause", "detail": "Pause the turn", "insert": "/pause " }]
        }] }));
        let expected = SuggestGroup {
            trigger: '/',
            items: vec![Suggestion {
                label: "pause".to_owned(),
                detail: Some("Pause the turn".to_owned()),
                insert: "/pause ".to_owned(),
            }],
        };
        assert_eq!(suggest_of(&node), [expected]);
    }

    #[test]
    fn trigger_longer_than_one_character_is_rejected() {
        let node = json!({
            "type": "composer", "field_id": "prompt", "action_id": "send",
            "suggest": [{ "trigger": "//", "items": [] }]
        });
        assert!(serde_json::from_value::<UiNode>(node).is_err());
    }
}
