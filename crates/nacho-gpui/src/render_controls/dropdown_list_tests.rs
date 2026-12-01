use nacho_contracts::ui::{
    ButtonVariant, DropdownItem, DropdownPin, DropdownSearch, MenuDivider, UiActionTarget, UiTone,
};
use serde_json::json;

use super::dropdown_fuzzy::{
    CustomDropdownSpec, custom_dropdown_option, filter_dropdown_items, is_dropdown_searchable,
};
use super::dropdown_list::dropdown_menu_width;

fn make_item(id: &str, label: &str) -> DropdownItem {
    DropdownItem {
        id: id.to_owned(),
        label: label.to_owned(),
        value: None,
        subtitle: None,
        icon: None,
        badge: None,
        group: None,
        group_icon: None,
        divider: MenuDivider::None,
        active: false,
        disabled: false,
        tone: UiTone::Default,
        service: "service.test".to_owned(),
        plugin_id: "plugin.test".to_owned(),
        action_id: "pick".to_owned(),
        payload: json!({ "id": id }),
        pin: None,
    }
}

#[test]
fn plain_secondary_menu_matches_trigger_width() {
    assert_eq!(
        dropdown_menu_width(ButtonVariant::Secondary, false, false, false, 408.),
        Some(408.)
    );
}

#[test]
fn plain_secondary_menu_keeps_floor_for_narrow_or_unmeasured_trigger() {
    assert_eq!(
        dropdown_menu_width(ButtonVariant::Secondary, false, false, false, 120.),
        Some(232.)
    );
    assert_eq!(
        dropdown_menu_width(ButtonVariant::Secondary, false, false, false, 0.),
        Some(232.)
    );
}

#[test]
fn plain_ghost_menu_stays_content_sized() {
    assert_eq!(
        dropdown_menu_width(ButtonVariant::Ghost, false, false, false, 408.),
        None
    );
}

#[test]
fn searchable_secondary_menu_respects_wide_trigger_and_floor() {
    let secondary = ButtonVariant::Secondary;
    assert_eq!(
        dropdown_menu_width(secondary, true, false, false, 600.),
        Some(600.)
    );
    assert_eq!(
        dropdown_menu_width(secondary, true, false, false, 200.),
        Some(440.)
    );
    assert_eq!(
        dropdown_menu_width(secondary, true, false, false, 0.),
        Some(440.)
    );
}

#[test]
fn rail_and_side_widths_ignore_trigger_width() {
    let secondary = ButtonVariant::Secondary;
    assert_eq!(
        dropdown_menu_width(secondary, true, true, false, 600.),
        Some(460.)
    );
    assert_eq!(
        dropdown_menu_width(secondary, false, false, true, 600.),
        Some(476.)
    );
    assert_eq!(
        dropdown_menu_width(secondary, true, true, true, 600.),
        Some(656.)
    );
    assert_eq!(
        dropdown_menu_width(secondary, true, false, true, 600.),
        Some(636.)
    );
}

#[test]
fn search_always_and_allow_custom_enable_search_on_short_lists() {
    assert!(!is_dropdown_searchable(DropdownSearch::Auto, false, 3));
    assert!(!is_dropdown_searchable(DropdownSearch::Auto, false, 8));
    assert!(is_dropdown_searchable(DropdownSearch::Auto, false, 9));
    assert!(is_dropdown_searchable(DropdownSearch::Always, false, 2));
    assert!(is_dropdown_searchable(DropdownSearch::Auto, true, 2));
}

#[test]
fn fuzzy_ranking_prefers_exact_prefix_boundary_substring_then_tighter_subsequence() {
    let items = [
        make_item("loose", "g_xxx_p_xxx_t"),
        make_item("tight", "g_pt"),
        make_item("sub", "mygptmodel"),
        make_item("bound", "acme-gpt-4"),
        make_item("prefix", "gpt-4o"),
        make_item("exact", "gpt"),
    ];
    let refs: Vec<&DropdownItem> = items.iter().collect();
    let ids: Vec<&str> = filter_dropdown_items(&refs, "GPT", None, false)
        .into_iter()
        .map(|item| item.id.as_str())
        .collect();
    assert_eq!(
        ids,
        vec!["exact", "prefix", "bound", "sub", "tight", "loose"]
    );
}

#[test]
fn fuzzy_matches_value_subtitle_badge_and_group_and_breaks_ties_stably() {
    let mut a = make_item("a", "Nova");
    a.value = Some("acme/nova-pro-4".to_owned());
    let mut b = make_item("b", "Swift");
    b.subtitle = Some("fast-model".to_owned());
    let mut c = make_item("c", "Apex");
    c.badge = Some("reasoning".to_owned());
    c.group = Some("Acme".to_owned());
    let mut tie1 = make_item("t1", "alpha-one");
    tie1.value = Some("v1".to_owned());
    let mut tie2 = make_item("t2", "alpha-two");
    tie2.value = Some("v2".to_owned());
    let items = [a, b, c, tie1, tie2];
    let refs: Vec<&DropdownItem> = items.iter().collect();

    let by_value: Vec<&str> = filter_dropdown_items(&refs, "anp4", None, false)
        .into_iter()
        .map(|item| item.id.as_str())
        .collect();
    assert_eq!(by_value, vec!["a"]);

    let by_sub: Vec<&str> = filter_dropdown_items(&refs, "fm", None, false)
        .into_iter()
        .map(|item| item.id.as_str())
        .collect();
    assert_eq!(by_sub, vec!["b"]);

    let multi: Vec<&str> = filter_dropdown_items(&refs, "acm reas", None, false)
        .into_iter()
        .map(|item| item.id.as_str())
        .collect();
    assert_eq!(multi, vec!["c"]);

    assert!(filter_dropdown_items(&refs, "zzz", None, false).is_empty());

    let ties: Vec<&str> = filter_dropdown_items(&refs, "alpha", None, false)
        .into_iter()
        .map(|item| item.id.as_str())
        .collect();
    assert_eq!(ties, vec!["t1", "t2"]);
}

#[test]
fn empty_query_preserves_order_and_pinned_filter() {
    let mut pinned = make_item("p1", "Pinned");
    pinned.pin = Some(DropdownPin {
        pinned: true,
        action_id: "pin".to_owned(),
        payload: json!({}),
    });
    let mut unpinned = make_item("p2", "Unpinned");
    unpinned.pin = Some(DropdownPin {
        pinned: false,
        action_id: "pin".to_owned(),
        payload: json!({}),
    });
    let items = [unpinned, pinned];
    let refs: Vec<&DropdownItem> = items.iter().collect();
    let ids: Vec<&str> = filter_dropdown_items(&refs, "   ", None, true)
        .into_iter()
        .map(|item| item.id.as_str())
        .collect();
    assert_eq!(ids, vec!["p1"]);
}

#[test]
fn custom_option_hides_when_disabled_empty_or_exact_match() {
    let mut item = make_item("m1", "Nova Pro");
    item.value = Some("nova-pro-4".to_owned());
    item.subtitle = Some("Acme".to_owned());
    let items = [item];
    let target = UiActionTarget {
        service: "service.custom".to_owned(),
        plugin_id: "plugin.custom".to_owned(),
        action_id: "set_custom".to_owned(),
        payload: json!({ "provider_id": "beta" }),
    };

    assert!(
        custom_dropdown_option(CustomDropdownSpec {
            id: "dd",
            query: "My-Custom",
            allow_custom: false,
            custom_action: Some(&target),
            items: &items,
        })
        .is_none()
    );
    assert!(
        custom_dropdown_option(CustomDropdownSpec {
            id: "dd",
            query: "   ",
            allow_custom: true,
            custom_action: Some(&target),
            items: &items,
        })
        .is_none()
    );
    for exact in ["nova pro", "NOVA-PRO-4", "acme"] {
        assert!(
            custom_dropdown_option(CustomDropdownSpec {
                id: "dd",
                query: exact,
                allow_custom: true,
                custom_action: Some(&target),
                items: &items,
            })
            .is_none()
        );
    }
}

#[test]
fn custom_option_merges_payload_and_falls_back_to_first_item() {
    let items = [make_item("m1", "Nova Pro")];
    let target = UiActionTarget {
        service: "service.custom".to_owned(),
        plugin_id: "plugin.custom".to_owned(),
        action_id: "set_custom".to_owned(),
        payload: json!({ "provider_id": "beta" }),
    };

    let (value, req) = custom_dropdown_option(CustomDropdownSpec {
        id: "dd",
        query: "  My-New-Model  ",
        allow_custom: true,
        custom_action: Some(&target),
        items: &items,
    })
    .expect("custom option should appear");
    assert_eq!(value, "My-New-Model");
    assert_eq!(req.service, "service.custom");
    assert_eq!(req.plugin_id, "plugin.custom");
    assert_eq!(req.action_id, "set_custom");
    assert_eq!(
        req.payload,
        json!({ "provider_id": "beta", "value": "My-New-Model" })
    );

    let (_, fallback) = custom_dropdown_option(CustomDropdownSpec {
        id: "dd",
        query: "fallback-model",
        allow_custom: true,
        custom_action: None,
        items: &items,
    })
    .expect("fallback custom option should appear");
    assert_eq!(fallback.service, "service.test");
    assert_eq!(fallback.plugin_id, "plugin.test");
    assert_eq!(fallback.action_id, "pick");
    assert_eq!(fallback.payload, json!({ "value": "fallback-model" }));

    assert!(
        custom_dropdown_option(CustomDropdownSpec {
            id: "dd",
            query: "orphan",
            allow_custom: true,
            custom_action: None,
            items: &[],
        })
        .is_none()
    );
}
