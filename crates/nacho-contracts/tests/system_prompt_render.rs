use nacho_contracts::agent::{
    DEFAULT_SYSTEM_PROMPT_BASE, SystemPromptPayload, SystemPromptSection,
};

#[test]
fn initial_uses_default_base_and_no_sections() {
    let payload = SystemPromptPayload::initial("ses-1");
    assert_eq!(payload.session_id, "ses-1");
    assert_eq!(payload.base, DEFAULT_SYSTEM_PROMPT_BASE);
    assert!(payload.sections.is_empty());
    assert_eq!(payload.render(), DEFAULT_SYSTEM_PROMPT_BASE);
}

#[test]
fn render_sorts_sections_by_priority_trims_and_skips_blank_parts() {
    let payload = SystemPromptPayload {
        session_id: "ses-2".to_owned(),
        base: "  Base prompt  ".to_owned(),
        sections: vec![
            SystemPromptSection {
                id: "late".to_owned(),
                priority: 20,
                content: "  Second  ".to_owned(),
            },
            SystemPromptSection {
                id: "blank".to_owned(),
                priority: 5,
                content: "   \n  ".to_owned(),
            },
            SystemPromptSection {
                id: "early-a".to_owned(),
                priority: 10,
                content: "First A".to_owned(),
            },
            SystemPromptSection {
                id: "early-b".to_owned(),
                priority: 10,
                content: "First B".to_owned(),
            },
        ],
    };
    assert_eq!(
        payload.render(),
        "Base prompt\n\nFirst A\n\nFirst B\n\nSecond"
    );
}

#[test]
fn render_with_blank_base_omits_leading_separator() {
    let payload = SystemPromptPayload {
        session_id: "ses-3".to_owned(),
        base: "   ".to_owned(),
        sections: vec![SystemPromptSection {
            id: "only".to_owned(),
            priority: 0,
            content: "Only section".to_owned(),
        }],
    };
    assert_eq!(payload.render(), "Only section");
}
