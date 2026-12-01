use nacho_contracts::ui::{DropdownItem, DropdownSearch, UiActionReq, UiActionTarget};
use serde_json::{Value, json};

use super::dropdown::DROPDOWN_SEARCH_THRESHOLD;

pub(super) struct CustomDropdownSpec<'a> {
    pub(super) id: &'a str,
    pub(super) query: &'a str,
    pub(super) allow_custom: bool,
    pub(super) custom_action: Option<&'a UiActionTarget>,
    pub(super) items: &'a [DropdownItem],
}

pub(super) fn is_dropdown_searchable(
    search: DropdownSearch,
    allow_custom: bool,
    item_count: usize,
) -> bool {
    matches!(search, DropdownSearch::Always)
        || allow_custom
        || item_count > DROPDOWN_SEARCH_THRESHOLD
}

pub(super) fn filter_dropdown_items<'a>(
    items: &[&'a DropdownItem],
    query: &str,
    selected_group: Option<&str>,
    has_pinnable: bool,
) -> Vec<&'a DropdownItem> {
    let tokens: Vec<Vec<char>> = query
        .split_whitespace()
        .map(|tok| tok.to_lowercase().chars().collect())
        .collect();
    if tokens.is_empty() {
        return filter_empty_query(items, selected_group, has_pinnable);
    }
    let mut scored: Vec<(&'a DropdownItem, i64)> = items
        .iter()
        .copied()
        .filter_map(|item| {
            if !matches_group(item, selected_group) {
                return None;
            }
            score_item_tokens(item, &tokens).map(|score| (item, score))
        })
        .collect();
    scored.sort_by_key(|a| std::cmp::Reverse(a.1));
    scored.into_iter().map(|(item, _)| item).collect()
}

pub(super) fn custom_dropdown_option(
    spec: CustomDropdownSpec<'_>,
) -> Option<(String, UiActionReq)> {
    if !spec.allow_custom {
        return None;
    }
    let trimmed = spec.query.trim();
    if trimmed.is_empty() {
        return None;
    }
    let query_lower = trimmed.to_lowercase();
    if item_has_exact_match(spec.items, &query_lower) {
        return None;
    }
    let req = build_custom_action_req(spec.id, spec.custom_action, spec.items, trimmed)?;
    Some((trimmed.to_owned(), req))
}

fn filter_empty_query<'a>(
    items: &[&'a DropdownItem],
    selected_group: Option<&str>,
    has_pinnable: bool,
) -> Vec<&'a DropdownItem> {
    items
        .iter()
        .copied()
        .filter(|item| {
            if !matches_group(item, selected_group) {
                return false;
            }
            if selected_group.is_none() && has_pinnable {
                return item.pin.as_ref().is_some_and(|pin| pin.pinned);
            }
            true
        })
        .collect()
}

fn matches_group(item: &DropdownItem, selected_group: Option<&str>) -> bool {
    selected_group.is_none_or(|wanted| item.group.as_deref() == Some(wanted))
}

fn item_has_exact_match(items: &[DropdownItem], query_lower: &str) -> bool {
    items.iter().any(|item| {
        item.label.trim().to_lowercase() == query_lower
            || item
                .value
                .as_deref()
                .is_some_and(|v| v.trim().to_lowercase() == query_lower)
            || item
                .subtitle
                .as_deref()
                .is_some_and(|s| s.trim().to_lowercase() == query_lower)
    })
}

fn build_custom_action_req(
    id: &str,
    custom_action: Option<&UiActionTarget>,
    items: &[DropdownItem],
    value: &str,
) -> Option<UiActionReq> {
    if let Some(target) = custom_action {
        let payload = merge_custom_value(&target.payload, value);
        return Some(UiActionReq {
            surface_id: id.to_owned(),
            plugin_id: target.plugin_id.clone(),
            service: target.service.clone(),
            action_id: target.action_id.clone(),
            payload,
        });
    }
    let first = items.first()?;
    Some(UiActionReq {
        surface_id: id.to_owned(),
        plugin_id: first.plugin_id.clone(),
        service: first.service.clone(),
        action_id: first.action_id.clone(),
        payload: json!({ "value": value }),
    })
}

fn merge_custom_value(payload: &Value, value: &str) -> Value {
    match payload {
        Value::Object(map) => {
            let mut merged = map.clone();
            merged.insert("value".to_owned(), Value::String(value.to_owned()));
            Value::Object(merged)
        }
        _ => json!({ "value": value }),
    }
}

fn score_item_tokens(item: &DropdownItem, tokens: &[Vec<char>]) -> Option<i64> {
    let raw_fields = [
        item.label.as_str(),
        item.value.as_deref().unwrap_or_default(),
        item.subtitle.as_deref().unwrap_or_default(),
        item.badge.as_deref().unwrap_or_default(),
        item.group.as_deref().unwrap_or_default(),
    ];
    let fields: Vec<(i64, Vec<char>)> = raw_fields
        .iter()
        .enumerate()
        .filter(|(_, text)| !text.is_empty())
        .map(|(idx, text)| (5 - idx as i64, text.to_lowercase().chars().collect()))
        .collect();
    let mut total: i64 = 0;
    for token in tokens {
        let best = fields
            .iter()
            .filter_map(|(bonus, chars)| score_field(token, chars, *bonus))
            .max()?;
        total += best;
    }
    Some(total)
}

fn score_field(token: &[char], field: &[char], field_bonus: i64) -> Option<i64> {
    if token.is_empty() || field.len() < token.len() {
        return None;
    }
    if field == token {
        return Some(compose_score(5, 0, 0, field_bonus));
    }
    if field.starts_with(token) {
        return Some(compose_score(4, 0, 0, field_bonus));
    }
    if let Some((tier, start)) = find_contiguous_match(token, field) {
        return Some(compose_score(tier, 0, start, field_bonus));
    }
    let (start, span) = find_best_subsequence(token, field)?;
    Some(compose_score(1, span - token.len(), start, field_bonus))
}

fn compose_score(tier: i64, gap: usize, start: usize, field_bonus: i64) -> i64 {
    tier * 100_000_000 - (gap.min(999) as i64) * 10_000 - (start.min(999) as i64) * 10 + field_bonus
}

fn find_contiguous_match(token: &[char], field: &[char]) -> Option<(i64, usize)> {
    let mut first_plain = None;
    let limit = field.len() - token.len();
    for start in 0..=limit {
        if &field[start..start + token.len()] != token {
            continue;
        }
        if start > 0 && !field[start - 1].is_alphanumeric() {
            return Some((3, start));
        }
        if first_plain.is_none() {
            first_plain = Some(start);
        }
    }
    first_plain.map(|start| (2, start))
}

fn find_best_subsequence(token: &[char], field: &[char]) -> Option<(usize, usize)> {
    let mut best: Option<(usize, usize)> = None;
    let mut search_from = 0;
    while let Some(end) = match_forward(token, field, search_from) {
        let start = match_backward(token, field, end);
        let span = end - start + 1;
        if best.is_none_or(|(_, best_span)| span < best_span) {
            best = Some((start, span));
        }
        search_from = start + 1;
    }
    best
}

fn match_forward(token: &[char], field: &[char], from: usize) -> Option<usize> {
    let mut ti = 0;
    for (fi, &ch) in field.iter().enumerate().skip(from) {
        if ch == token[ti] {
            ti += 1;
            if ti == token.len() {
                return Some(fi);
            }
        }
    }
    None
}

fn match_backward(token: &[char], field: &[char], end: usize) -> usize {
    let mut ti = token.len();
    for fi in (0..=end).rev() {
        if field[fi] == token[ti - 1] {
            ti -= 1;
            if ti == 0 {
                return fi;
            }
        }
    }
    0
}
