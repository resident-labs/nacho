import { cx, h } from "./h.js";

/**
 * @typedef {import("./h.js").VElement} VElement
 * @typedef {import("./index.js").RenderCtx} RenderCtx
 * @typedef {import("../types.js").SuggestGroup} SuggestGroup
 * @typedef {import("../types.js").Suggestion} Suggestion
 * @typedef {import("../state.js").SuggestToken} SuggestToken
 * @typedef {import("../state.js").SuggestPopup} SuggestPopup
 */

export const MAX_SUGGESTIONS = 8;
const WHITESPACE = /\s/;

/**
 * @param {string} text
 * @param {number} cursor
 * @param {string[]} triggers
 * @returns {SuggestToken | null}
 */
export function suggestToken(text, cursor, triggers) {
  if (cursor > text.length) return null;
  let start = cursor;
  while (start > 0 && !WHITESPACE.test(text[start - 1])) start -= 1;
  const first = text.codePointAt(start);
  if (start === cursor || first === undefined) return null;
  const trigger = String.fromCodePoint(first);
  if (!triggers.includes(trigger)) return null;
  return { trigger, start, query: text.slice(start + trigger.length, cursor) };
}

/**
 * @param {Suggestion[]} items
 * @param {string} query
 * @returns {Suggestion[]}
 */
export function matchingSuggestions(items, query) {
  const lower = query.toLowerCase();
  return items.filter((item) => item.label.toLowerCase().startsWith(lower)).slice(0, MAX_SUGGESTIONS);
}

/**
 * @param {SuggestToken} token
 * @returns {[number, number]}
 */
export function tokenRange(token) {
  return [token.start, token.start + token.trigger.length + token.query.length];
}

/**
 * @param {SuggestPopup | null} previous
 * @param {string} fieldId
 * @param {SuggestGroup[]} groups
 * @param {string} text
 * @param {number} cursor
 * @returns {SuggestPopup | null}
 */
export function nextSuggestPopup(previous, fieldId, groups, text, cursor) {
  const token = suggestToken(
    text,
    cursor,
    groups.map((group) => group.trigger),
  );
  if (token === null) return null;
  const same =
    previous !== null && previous.fieldId === fieldId && previous.token.start === token.start && previous.token.trigger === token.trigger
      ? previous
      : null;
  return {
    fieldId,
    token,
    selected: same !== null && same.token.query === token.query ? same.selected : 0,
    dismissed: same?.dismissed ?? false,
    pressed: false,
  };
}

/**
 * @param {SuggestPopup | null} popup
 * @param {string} fieldId
 * @param {SuggestGroup[]} groups
 * @returns {{ popup: SuggestPopup, items: Suggestion[] } | null}
 */
export function openSuggest(popup, fieldId, groups) {
  if (popup === null || popup.fieldId !== fieldId || popup.dismissed) return null;
  const group = groups.find((candidate) => candidate.trigger === popup.token.trigger);
  if (!group) return null;
  const items = matchingSuggestions(group.items ?? [], popup.token.query);
  return items.length > 0 ? { popup, items } : null;
}

/**
 * @param {string} text
 * @param {SuggestToken} token
 * @param {string} insert
 * @returns {{ text: string, caret: number }}
 */
export function applySuggestion(text, token, insert) {
  const [start, end] = tokenRange(token);
  return { text: text.slice(0, start) + insert + text.slice(end), caret: start + insert.length };
}

/**
 * @param {SuggestPopup | null} a
 * @param {SuggestPopup | null} b
 * @returns {boolean}
 */
function samePopup(a, b) {
  if (a === null || b === null) return a === b;
  return (
    a.fieldId === b.fieldId &&
    a.token.start === b.token.start &&
    a.token.trigger === b.token.trigger &&
    a.token.query === b.token.query &&
    a.selected === b.selected &&
    a.dismissed === b.dismissed &&
    a.pressed === b.pressed
  );
}

/**
 * @param {HTMLTextAreaElement} el
 * @param {string} fieldId
 * @param {SuggestGroup[]} groups
 * @param {RenderCtx} ctx
 */
export function trackSuggest(el, fieldId, groups, ctx) {
  const current = ctx.state.suggest;
  const focused = el.ownerDocument.activeElement === el;
  const next = focused ? nextSuggestPopup(current, fieldId, groups, el.value, el.selectionStart) : null;
  const heldByOther = current !== null && current.fieldId !== fieldId;
  if (samePopup(current, next) || (next === null && heldByOther)) return;
  ctx.state.suggest = next;
  ctx.requestRender();
}

/**
 * @param {HTMLTextAreaElement} el
 * @param {SuggestToken} token
 * @param {Suggestion} item
 * @param {RenderCtx} ctx
 */
function acceptSuggestion(el, token, item, ctx) {
  const next = applySuggestion(el.value, token, item.insert);
  ctx.state.suggest = null;
  el.value = next.text;
  el.focus();
  el.setSelectionRange(next.caret, next.caret);
  el.dispatchEvent(new Event("input", { bubbles: true }));
}

/**
 * @param {KeyboardEvent} event
 * @param {string} fieldId
 * @param {SuggestGroup[]} groups
 * @param {RenderCtx} ctx
 * @returns {boolean}
 */
export function handleSuggestKey(event, fieldId, groups, ctx) {
  const open = openSuggest(ctx.state.suggest, fieldId, groups);
  if (open === null || event.isComposing) return false;
  const { popup, items } = open;
  const current = Math.min(popup.selected, items.length - 1);
  const plain = !event.shiftKey && !event.metaKey && !event.ctrlKey && !event.altKey;
  if ((event.key === "ArrowDown" || event.key === "ArrowUp") && plain) {
    const step = event.key === "ArrowDown" ? 1 : items.length - 1;
    ctx.state.suggest = { ...popup, selected: (current + step) % items.length };
  } else if ((event.key === "Enter" || event.key === "Tab") && plain) {
    acceptSuggestion(/** @type {HTMLTextAreaElement} */ (event.currentTarget), popup.token, items[current], ctx);
  } else if (event.key === "Escape") {
    ctx.state.suggest = { ...popup, dismissed: true };
  } else {
    return false;
  }
  event.preventDefault();
  event.stopPropagation();
  ctx.requestRender();
  return true;
}

/** @param {HTMLElement} el */
function revealSelected(el) {
  const row = el.querySelector(".is-selected");
  if (row) row.scrollIntoView({ block: "nearest" });
}

/**
 * @param {string} fieldId
 * @param {SuggestGroup[]} groups
 * @param {RenderCtx} ctx
 * @returns {VElement | null}
 */
export function renderSuggestMenu(fieldId, groups, ctx) {
  const open = openSuggest(ctx.state.suggest, fieldId, groups);
  if (open === null) return null;
  const { popup, items } = open;
  const selected = Math.min(popup.selected, items.length - 1);
  const clearPressed = () => {
    popup.pressed = false;
  };
  /** @param {Event} event */
  const press = (event) => {
    event.preventDefault();
    if (popup.pressed) return;
    popup.pressed = true;
    const doc = /** @type {Element | null} */ (event.currentTarget)?.ownerDocument;
    if (!doc) return;
    const release = () => {
      popup.pressed = false;
      doc.removeEventListener("pointerup", release);
      doc.removeEventListener("pointercancel", release);
      doc.removeEventListener("mouseup", release);
    };
    doc.addEventListener("pointerup", release);
    doc.addEventListener("pointercancel", release);
    doc.addEventListener("mouseup", release);
  };
  return h(
    "div",
    { class: "n-suggest", role: "listbox", "aria-label": "Suggestions", hooks: { create: revealSelected, update: revealSelected } },
    items.map((item, index) => {
      const detail = item.detail?.trim();
      return h(
        "div",
        {
          key: `${index}:${item.label}`,
          class: cx("n-suggest-row", index === selected && "is-selected"),
          role: "option",
          "aria-selected": index === selected ? "true" : "false",
          on: {
            pointerdown: press,
            mousedown: press,
            pointerup: clearPressed,
            pointercancel: clearPressed,
            click: (/** @type {MouseEvent} */ event) => {
              event.stopPropagation();
              popup.pressed = false;
              const textarea = /** @type {Element} */ (event.currentTarget).closest(".n-composer")?.querySelector(".n-composer-input");
              if (textarea instanceof HTMLTextAreaElement) acceptSuggestion(textarea, popup.token, item, ctx);
              ctx.requestRender();
            },
          },
        },
        [h("span", { class: "n-suggest-label" }, item.label), detail ? h("span", { class: "n-suggest-detail" }, detail) : null],
      );
    }),
  );
}
