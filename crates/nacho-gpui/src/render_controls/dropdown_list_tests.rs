use nacho_contracts::ui::ButtonVariant;

use super::dropdown_list::dropdown_menu_width;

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
fn rail_search_and_side_widths_ignore_trigger_width() {
    let secondary = ButtonVariant::Secondary;
    assert_eq!(
        dropdown_menu_width(secondary, true, true, false, 600.),
        Some(460.)
    );
    assert_eq!(
        dropdown_menu_width(secondary, true, false, false, 600.),
        Some(440.)
    );
    assert_eq!(
        dropdown_menu_width(secondary, false, false, true, 600.),
        Some(476.)
    );
    assert_eq!(
        dropdown_menu_width(secondary, true, true, true, 600.),
        Some(656.)
    );
}
