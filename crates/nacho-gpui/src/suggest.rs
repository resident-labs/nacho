use std::ops::Range;

use gpui::{
    AnyElement, App, Context, Entity, Focusable as _, FontWeight, InteractiveElement as _,
    IntoElement, MouseButton, ParentElement as _, SharedString, StatefulInteractiveElement as _,
    Styled as _, Window, div, px,
};
use gpui_component::input::{Enter, Escape, IndentInline, MoveDown, MoveUp, TextareaState};
use gpui_component::{h_flex, v_flex};
use nacho_contracts::ui::{SuggestGroup, Suggestion};

use crate::app::NachoApp;
use crate::render_controls::{dropdown_menu_shell, render_dropdown_anchor};
use crate::ui_renderer::RenderCtx;

const MAX_SUGGESTIONS: usize = 8;
const MENU_MAX_WIDTH: f32 = 440.;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuggestToken {
    pub trigger: char,
    pub start: usize,
    pub query: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuggestPopup {
    field_id: String,
    token: SuggestToken,
    selected: usize,
    dismissed: bool,
}

pub fn suggest_token(text: &str, cursor: usize, triggers: &[char]) -> Option<SuggestToken> {
    let before = text.get(..cursor)?;
    let start = before
        .char_indices()
        .rev()
        .find(|(_, ch)| ch.is_whitespace())
        .map_or(0, |(idx, ch)| idx + ch.len_utf8());
    let word = &before[start..];
    let trigger = word.chars().next().filter(|ch| triggers.contains(ch))?;
    Some(SuggestToken {
        trigger,
        start,
        query: word[trigger.len_utf8()..].to_owned(),
    })
}

pub fn matching_suggestions<'a>(items: &'a [Suggestion], query: &str) -> Vec<&'a Suggestion> {
    let query = query.to_lowercase();
    items
        .iter()
        .filter(|item| item.label.to_lowercase().starts_with(&query))
        .take(MAX_SUGGESTIONS)
        .collect()
}

pub fn token_range(token: &SuggestToken) -> Range<usize> {
    token.start..token.start + token.trigger.len_utf8() + token.query.len()
}

impl NachoApp {
    pub fn sync_composer_suggest(&mut self, field_id: &str, groups: &[SuggestGroup]) {
        if groups.is_empty() {
            self.composer_suggest.remove(field_id);
        } else if self.composer_suggest.get(field_id).map(Vec::as_slice) != Some(groups) {
            self.composer_suggest
                .insert(field_id.to_owned(), groups.to_vec());
        }
    }

    pub fn watch_composer_suggest(
        &mut self,
        field_id: &str,
        state: &Entity<TextareaState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let field_id = field_id.to_owned();
        cx.observe_in(state, window, move |this, state, window, cx| {
            let next = this.next_suggest_popup(&field_id, &state, window, cx);
            let held_by_other = this
                .suggest_popup
                .as_ref()
                .is_some_and(|popup| popup.field_id != field_id);
            if this.suggest_popup != next && !(next.is_none() && held_by_other) {
                this.suggest_popup = next;
                cx.notify();
            }
        })
        .detach();
    }

    fn next_suggest_popup(
        &self,
        field_id: &str,
        state: &Entity<TextareaState>,
        window: &Window,
        cx: &App,
    ) -> Option<SuggestPopup> {
        let groups = self.composer_suggest.get(field_id)?;
        let input = state.read(cx);
        if !input.focus_handle(cx).is_focused(window) {
            return None;
        }
        let triggers: Vec<char> = groups.iter().map(|group| group.trigger).collect();
        let token = suggest_token(&input.value(), input.cursor(), &triggers)?;
        let previous = self.suggest_popup.as_ref().filter(|popup| {
            popup.field_id == field_id
                && popup.token.start == token.start
                && popup.token.trigger == token.trigger
        });
        let selected = previous
            .filter(|popup| popup.token.query == token.query)
            .map_or(0, |popup| popup.selected);
        Some(SuggestPopup {
            field_id: field_id.to_owned(),
            dismissed: previous.is_some_and(|popup| popup.dismissed),
            token,
            selected,
        })
    }

    fn open_suggest(&self, field_id: &str) -> Option<(&SuggestPopup, Vec<&Suggestion>)> {
        let popup = self
            .suggest_popup
            .as_ref()
            .filter(|popup| popup.field_id == field_id && !popup.dismissed)?;
        let group = self
            .composer_suggest
            .get(field_id)?
            .iter()
            .find(|group| group.trigger == popup.token.trigger)?;
        let items = matching_suggestions(&group.items, &popup.token.query);
        (!items.is_empty()).then_some((popup, items))
    }

    fn move_suggest(&mut self, field_id: &str, forward: bool, cx: &mut Context<Self>) -> bool {
        let Some(len) = self.open_suggest(field_id).map(|(_, items)| items.len()) else {
            return false;
        };
        if let Some(popup) = self.suggest_popup.as_mut() {
            let current = popup.selected.min(len - 1);
            popup.selected = if forward {
                (current + 1) % len
            } else {
                (current + len - 1) % len
            };
        }
        cx.notify();
        true
    }

    fn accept_suggest(
        &mut self,
        field_id: &str,
        index: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some((popup, items)) = self.open_suggest(field_id) else {
            return false;
        };
        let chosen = index.unwrap_or(popup.selected).min(items.len() - 1);
        let range = token_range(&popup.token);
        let insert = items[chosen].insert.clone();
        self.suggest_popup = None;
        if let Some(state) = self.composers.get(field_id).cloned() {
            state.update(cx, |input, cx| {
                input.set_selected_range(range, cx);
                input.replace(insert, window, cx);
            });
        }
        cx.notify();
        true
    }

    fn dismiss_suggest(&mut self, field_id: &str, cx: &mut Context<Self>) -> bool {
        if self.open_suggest(field_id).is_none() {
            return false;
        }
        if let Some(popup) = self.suggest_popup.as_mut() {
            popup.dismissed = true;
        }
        cx.notify();
        true
    }
}

pub fn wrap_composer(
    rctx: &mut RenderCtx<'_, '_>,
    field_id: &str,
    composer: gpui::Div,
) -> AnyElement {
    if !rctx.app.composer_suggest.contains_key(field_id) {
        return composer.into_any_element();
    }
    let mut wrap = v_flex().w_full();
    if let Some(menu) = render_suggest_menu(rctx, field_id) {
        wrap = wrap.child(render_dropdown_anchor(menu, true));
    }
    capture_suggest_keys(wrap.child(composer), field_id, rctx.cx).into_any_element()
}

fn capture_suggest_keys(el: gpui::Div, field_id: &str, cx: &mut Context<NachoApp>) -> gpui::Div {
    let down = field_id.to_owned();
    let up = down.clone();
    let tab = down.clone();
    let enter = down.clone();
    let escape = down.clone();
    el.capture_action(cx.listener(move |this, _: &MoveDown, _, cx| {
        if this.move_suggest(&down, true, cx) {
            cx.stop_propagation();
        }
    }))
    .capture_action(cx.listener(move |this, _: &MoveUp, _, cx| {
        if this.move_suggest(&up, false, cx) {
            cx.stop_propagation();
        }
    }))
    .capture_action(cx.listener(move |this, _: &IndentInline, window, cx| {
        if this.accept_suggest(&tab, None, window, cx) {
            cx.stop_propagation();
        }
    }))
    .capture_action(cx.listener(move |this, action: &Enter, window, cx| {
        let plain = !action.shift && !action.secondary;
        if plain && this.accept_suggest(&enter, None, window, cx) {
            cx.stop_propagation();
        }
    }))
    .capture_action(cx.listener(move |this, _: &Escape, _, cx| {
        if this.dismiss_suggest(&escape, cx) {
            cx.stop_propagation();
        }
    }))
}

fn render_suggest_menu(rctx: &mut RenderCtx<'_, '_>, field_id: &str) -> Option<AnyElement> {
    let (selected, items) = rctx.app.open_suggest(field_id).map(|(popup, items)| {
        let owned: Vec<Suggestion> = items.into_iter().cloned().collect();
        (popup.selected.min(owned.len() - 1), owned)
    })?;
    let rows: Vec<AnyElement> = items
        .iter()
        .enumerate()
        .map(|(idx, item)| render_suggest_row(rctx, field_id, idx, item, idx == selected))
        .collect();
    let id = SharedString::from(format!("suggest-menu-{field_id}"));
    let menu = dropdown_menu_shell(id, rctx.palette, None)
        .max_w(px(MENU_MAX_WIDTH))
        .child(v_flex().w_full().p_1p5().gap_0p5().children(rows));
    Some(menu.into_any_element())
}

fn render_suggest_row(
    rctx: &mut RenderCtx<'_, '_>,
    field_id: &str,
    idx: usize,
    item: &Suggestion,
    selected: bool,
) -> AnyElement {
    let palette = rctx.palette;
    let mut row = h_flex()
        .id(SharedString::from(format!("suggest-{field_id}-{idx}")))
        .w_full()
        .min_w_0()
        .items_center()
        .gap_2()
        .px_2p5()
        .py_1p5()
        .rounded(px(7.))
        .cursor_pointer()
        .bg(if selected {
            palette.hover
        } else {
            gpui::transparent_black()
        })
        .hover(move |s| s.bg(palette.hover))
        .active(move |s| s.bg(palette.pressed))
        .child(
            div()
                .flex_shrink_0()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(palette.text)
                .child(item.label.clone()),
        );
    if let Some(detail) = item
        .detail
        .as_deref()
        .filter(|text| !text.trim().is_empty())
    {
        row = row.child(
            div()
                .flex_1()
                .min_w_0()
                .text_xs()
                .text_color(palette.muted)
                .truncate()
                .child(detail.to_owned()),
        );
    }
    let fid = field_id.to_owned();
    row.on_mouse_down(MouseButton::Left, |_, window, _| {
        window.prevent_default();
    })
    .on_click(rctx.cx.listener(move |this, _, window, cx| {
        cx.stop_propagation();
        this.accept_suggest(&fid, Some(idx), window, cx);
    }))
    .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    const TRIGGERS: [char; 2] = ['/', '@'];

    fn token_at_end(text: &str) -> Option<SuggestToken> {
        suggest_token(text, text.len(), &TRIGGERS)
    }

    fn token(trigger: char, start: usize, query: &str) -> Option<SuggestToken> {
        Some(SuggestToken {
            trigger,
            start,
            query: query.to_owned(),
        })
    }

    fn item(label: &str) -> Suggestion {
        Suggestion {
            label: label.to_owned(),
            detail: None,
            insert: format!("/{label} "),
        }
    }

    fn labels(items: &[&Suggestion]) -> Vec<String> {
        items.iter().map(|item| item.label.clone()).collect()
    }

    #[test]
    fn trigger_at_the_start_of_the_text_opens_a_token() {
        assert_eq!(token_at_end("/"), token('/', 0, ""));
        assert_eq!(token_at_end("/pa"), token('/', 0, "pa"));
    }

    #[test]
    fn trigger_after_whitespace_opens_a_token() {
        assert_eq!(token_at_end("hi @an"), token('@', 3, "an"));
        assert_eq!(token_at_end("line\n/co"), token('/', 5, "co"));
    }

    #[test]
    fn trigger_inside_a_word_opens_nothing() {
        assert_eq!(token_at_end("a/b"), None);
        assert_eq!(token_at_end("mail@host"), None);
        assert_eq!(token_at_end("plain words"), None);
    }

    #[test]
    fn trigger_then_whitespace_before_the_caret_opens_nothing() {
        assert_eq!(token_at_end("/pause "), None);
        assert_eq!(token_at_end("@ann and"), None);
    }

    #[test]
    fn caret_moved_back_into_a_token_uses_the_text_before_it() {
        let text = "/pause now";
        assert_eq!(suggest_token(text, 3, &TRIGGERS), token('/', 0, "pa"));
        assert_eq!(suggest_token(text, 8, &TRIGGERS), None);
    }

    #[test]
    fn nearest_of_two_triggers_wins() {
        assert_eq!(token_at_end("@ann /co"), token('/', 5, "co"));
        assert_eq!(token_at_end("/x @a"), token('@', 3, "a"));
    }

    #[test]
    fn unknown_trigger_and_caret_off_a_char_boundary_open_nothing() {
        assert_eq!(suggest_token("#tag", 4, &TRIGGERS), None);
        assert_eq!(suggest_token("/é", 2, &TRIGGERS), None);
    }

    #[test]
    fn filter_matches_label_prefix_ignoring_case_in_node_order() {
        let items = [item("Pause"), item("compact"), item("panel")];
        assert_eq!(
            labels(&matching_suggestions(&items, "pa")),
            ["Pause", "panel"]
        );
        assert_eq!(
            labels(&matching_suggestions(&items, "PA")),
            ["Pause", "panel"]
        );
    }

    #[test]
    fn filter_with_no_match_is_empty() {
        let items = [item("pause")];
        assert!(matching_suggestions(&items, "zz").is_empty());
    }

    #[test]
    fn filter_keeps_at_most_eight_items() {
        let items: Vec<Suggestion> = (0..12).map(|n| item(&format!("cmd{n}"))).collect();
        let matched = matching_suggestions(&items, "");
        assert_eq!(matched.len(), MAX_SUGGESTIONS);
        assert_eq!(matched[0].label, "cmd0");
    }

    #[test]
    fn insert_replaces_exactly_the_trigger_and_query() {
        let mut text = "say /pa please".to_owned();
        let found = suggest_token(&text, 7, &TRIGGERS);
        let range = found.as_ref().map(token_range);
        assert_eq!(range, Some(4..7));
        text.replace_range(4..7, "/pause ");
        assert_eq!(text, "say /pause  please");
    }

    #[test]
    fn insert_range_counts_multibyte_queries_in_bytes() {
        let found = token_at_end("x @åsa");
        assert_eq!(found.as_ref().map(token_range), Some(2..7));
    }
}
