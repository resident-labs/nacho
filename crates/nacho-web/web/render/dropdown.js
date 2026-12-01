import { cx, h, px } from "./h.js";
import { icon } from "../icons.js";
import { toneDot } from "../theme.js";
import { keepFocus, objectPayload } from "./controls.js";
import { DRAWER_BREAKPOINT, swipeHandlers } from "../mobile.js";

/**
 * @typedef {import("./h.js").VChild} VChild
 * @typedef {import("./h.js").VElement} VElement
 * @typedef {import("./index.js").RenderCtx} RenderCtx
 * @typedef {import("../types.js").DropdownNode} DropdownNode
 * @typedef {import("../types.js").DropdownItem} DropdownItem
 * @typedef {import("../types.js").DropdownSidePanel} DropdownSidePanel
 * @typedef {import("../types.js").ButtonVariant} ButtonVariant
 * @typedef {import("../types.js").UiActionReq} UiActionReq
 * @typedef {import("../state.js").ClientState} ClientState
 *
 * @typedef {{ name: string, icon: string | null }} DropdownGroup
 * @typedef {{ value: string, req: UiActionReq }} CustomOption
 * @typedef {{
 *   searchable: boolean,
 *   groups: DropdownGroup[],
 *   hasRail: boolean,
 *   hasPinnable: boolean,
 *   selectedGroup: string | null,
 *   filtered: DropdownItem[],
 *   footer: DropdownItem[],
 *   customOption: CustomOption | null,
 *   query: string,
 *   sidePanel: DropdownSidePanel | null,
 * }} DropdownModel
 */

export const SEARCH_THRESHOLD = 8;
export const VISIBLE_LIMIT = 100;
const MENU_MARGIN = 10;
const MENU_GAP = 6;

/**
 * @param {DropdownItem[]} items
 * @returns {DropdownGroup[]}
 */
export function collectGroups(items) {
  /** @type {DropdownGroup[]} */
  const groups = [];
  for (const item of items) {
    const name = item.group?.trim() ? item.group : null;
    if (name && !groups.some((group) => group.name === name)) groups.push({ name, icon: item.group_icon ?? null });
  }
  return groups;
}

/**
 * @param {DropdownItem[]} items
 * @param {boolean} hasRail
 * @returns {{ body: DropdownItem[], footer: DropdownItem[] }}
 */
export function splitFooterItems(items, hasRail) {
  if (!hasRail) return { body: items, footer: [] };
  /** @type {DropdownItem[]} */
  const body = [];
  /** @type {DropdownItem[]} */
  const footer = [];
  for (const item of items) {
    if (!item.group && item.divider === "before") footer.push(item);
    else body.push(item);
  }
  return { body, footer };
}

/** @param {string} ch */
function isWordChar(ch) {
  return /[\p{L}\p{N}]/u.test(ch);
}

/**
 * @param {number} tier
 * @param {number} gap
 * @param {number} start
 * @param {number} fieldBonus
 * @returns {number}
 */
function composeScore(tier, gap, start, fieldBonus) {
  return tier * 100_000_000 - Math.min(gap, 999) * 10_000 - Math.min(start, 999) * 10 + fieldBonus;
}

/**
 * @param {string[]} token
 * @param {string[]} field
 * @returns {[number, number] | null}
 */
function findContiguousMatch(token, field) {
  /** @type {number | null} */
  let firstPlain = null;
  const limit = field.length - token.length;
  for (let start = 0; start <= limit; start += 1) {
    let ok = true;
    for (let i = 0; i < token.length; i += 1) {
      if (field[start + i] !== token[i]) {
        ok = false;
        break;
      }
    }
    if (!ok) continue;
    if (start > 0 && !isWordChar(field[start - 1])) return [3, start];
    if (firstPlain === null) firstPlain = start;
  }
  return firstPlain !== null ? [2, firstPlain] : null;
}

/**
 * @param {string[]} token
 * @param {string[]} field
 * @param {number} from
 * @returns {number | null}
 */
function matchForward(token, field, from) {
  let ti = 0;
  for (let fi = from; fi < field.length; fi += 1) {
    if (field[fi] === token[ti]) {
      ti += 1;
      if (ti === token.length) return fi;
    }
  }
  return null;
}

/**
 * @param {string[]} token
 * @param {string[]} field
 * @param {number} end
 * @returns {number}
 */
function matchBackward(token, field, end) {
  let ti = token.length;
  for (let fi = end; fi >= 0; fi -= 1) {
    if (field[fi] === token[ti - 1]) {
      ti -= 1;
      if (ti === 0) return fi;
    }
  }
  return 0;
}

/**
 * @param {string[]} token
 * @param {string[]} field
 * @returns {[number, number] | null}
 */
function findBestSubsequence(token, field) {
  /** @type {[number, number] | null} */
  let best = null;
  let searchFrom = 0;
  while (true) {
    const end = matchForward(token, field, searchFrom);
    if (end === null) break;
    const start = matchBackward(token, field, end);
    const span = end - start + 1;
    if (best === null || span < best[1]) best = [start, span];
    searchFrom = start + 1;
  }
  return best;
}

/**
 * @param {string[]} token
 * @param {string[]} field
 * @param {number} fieldBonus
 * @returns {number | null}
 */
function scoreField(token, field, fieldBonus) {
  if (token.length === 0 || field.length < token.length) return null;
  let exact = field.length === token.length;
  let prefix = true;
  for (let i = 0; i < token.length; i += 1) {
    if (field[i] !== token[i]) {
      exact = false;
      prefix = false;
      break;
    }
  }
  if (exact) return composeScore(5, 0, 0, fieldBonus);
  if (prefix) return composeScore(4, 0, 0, fieldBonus);
  const contiguous = findContiguousMatch(token, field);
  if (contiguous !== null) return composeScore(contiguous[0], 0, contiguous[1], fieldBonus);
  const subseq = findBestSubsequence(token, field);
  if (subseq === null) return null;
  return composeScore(1, subseq[1] - token.length, subseq[0], fieldBonus);
}

/**
 * @param {DropdownItem} item
 * @param {string[][]} tokens
 * @returns {number | null}
 */
function scoreItemTokens(item, tokens) {
  const raw = [item.label, item.value ?? "", item.subtitle ?? "", item.badge ?? "", item.group ?? ""];
  /** @type {Array<[number, string[]]>} */
  const fields = [];
  for (let idx = 0; idx < raw.length; idx += 1) {
    if (raw[idx] !== "") fields.push([5 - idx, Array.from(raw[idx].toLowerCase())]);
  }
  let total = 0;
  for (const token of tokens) {
    /** @type {number | null} */
    let best = null;
    for (const [bonus, chars] of fields) {
      const score = scoreField(token, chars, bonus);
      if (score !== null && (best === null || score > best)) best = score;
    }
    if (best === null) return null;
    total += best;
  }
  return total;
}

/**
 * @param {DropdownItem[]} items
 * @param {string} query
 * @param {string | null} selectedGroup
 * @param {boolean} hasPinnable
 * @returns {DropdownItem[]}
 */
export function filterItems(items, query, selectedGroup, hasPinnable) {
  const tokens = query
    .trim()
    .toLowerCase()
    .split(/\s+/)
    .filter(Boolean)
    .map((tok) => Array.from(tok));
  if (tokens.length === 0) {
    return items.filter((item) => {
      if (selectedGroup !== null && item.group !== selectedGroup) return false;
      return selectedGroup === null && hasPinnable ? item.pin?.pinned === true : true;
    });
  }
  /** @type {Array<{ item: DropdownItem, score: number }>} */
  const scored = [];
  for (const item of items) {
    if (selectedGroup !== null && item.group !== selectedGroup) continue;
    const score = scoreItemTokens(item, tokens);
    if (score !== null) scored.push({ item, score });
  }
  scored.sort((a, b) => b.score - a.score);
  return scored.map((entry) => entry.item);
}

/**
 * @param {DropdownItem[]} items
 * @param {string} queryLower
 * @returns {boolean}
 */
function hasExactMatch(items, queryLower) {
  return items.some(
    (item) =>
      item.label.trim().toLowerCase() === queryLower ||
      (item.value ?? "").trim().toLowerCase() === queryLower ||
      (item.subtitle ?? "").trim().toLowerCase() === queryLower,
  );
}

/**
 * @param {DropdownNode} node
 * @param {string} query
 * @returns {CustomOption | null}
 */
export function customDropdownOption(node, query) {
  if (node.allow_custom !== true) return null;
  const trimmed = query.trim();
  if (trimmed === "") return null;
  const items = node.items ?? [];
  if (hasExactMatch(items, trimmed.toLowerCase())) return null;
  if (node.custom_action) {
    const target = node.custom_action;
    const payload = { ...objectPayload(target.payload), value: trimmed };
    return {
      value: trimmed,
      req: {
        surface_id: node.id,
        plugin_id: target.plugin_id ?? "",
        service: target.service,
        action_id: target.action_id,
        payload,
      },
    };
  }
  const first = items[0];
  if (!first) return null;
  return {
    value: trimmed,
    req: {
      surface_id: node.id,
      plugin_id: first.plugin_id ?? "",
      service: first.service ?? "",
      action_id: first.action_id ?? "",
      payload: { value: trimmed },
    },
  };
}

/**
 * @param {DropdownGroup[]} groups
 * @param {DropdownItem[]} body
 * @param {boolean} hasPinnable
 * @returns {string | null}
 */
export function defaultGroup(groups, body, hasPinnable) {
  if (!hasPinnable || body.some((item) => item.pin?.pinned === true)) return null;
  const active = body.find((item) => item.active)?.group;
  if (active && groups.some((group) => group.name === active)) return active;
  return groups[0]?.name ?? null;
}

/**
 * @param {DropdownNode} node
 * @param {ClientState} state
 * @returns {DropdownModel}
 */
export function dropdownModel(node, state) {
  const items = node.items ?? [];
  const searchable = node.search === "always" || node.allow_custom === true || items.length > SEARCH_THRESHOLD;
  const groups = collectGroups(items);
  const hasRail = searchable && groups.length > 0;
  const { body, footer } = splitFooterItems(items, hasRail);
  const hasPinnable = body.some((item) => item.pin !== null && item.pin !== undefined);
  let selectedGroup = defaultGroup(groups, body, hasPinnable);
  if (state.dropdownGroups.has(node.id)) {
    const choice = state.dropdownGroups.get(node.id) ?? null;
    selectedGroup = choice === null || groups.some((group) => group.name === choice) ? choice : selectedGroup;
  }
  const query = state.dropdown?.id === node.id ? state.dropdown.query : "";
  const sidePanel = node.side_panel && (node.side_panel.items ?? []).length > 0 ? node.side_panel : null;
  const customOption = customDropdownOption(node, query);
  return { searchable, groups, hasRail, hasPinnable, selectedGroup, filtered: filterItems(body, query, selectedGroup, hasPinnable), footer, customOption, query, sidePanel };
}

/**
 * @param {ButtonVariant | undefined} variant
 * @param {DropdownModel} model
 * @returns {number | null}
 */
export function menuWidth(variant, model) {
  const extra = model.sidePanel ? 196 : 0;
  const secondary = (variant ?? "secondary") === "secondary";
  if (model.hasRail) return (secondary ? 460 : 400) + extra;
  if (model.searchable) return (secondary ? 440 : 360) + extra;
  if (model.sidePanel) return 280 + extra;
  return null;
}

/**
 * @param {DropdownItem} item
 * @param {string} surfaceId
 * @returns {import("../types.js").UiActionReq}
 */
function itemRequest(item, surfaceId) {
  return { surface_id: surfaceId, plugin_id: item.plugin_id ?? "", service: item.service ?? "", action_id: item.action_id ?? "", payload: item.payload ?? null };
}

/**
 * @param {DropdownNode} node
 * @param {RenderCtx} ctx
 */
function toggleDropdown(node, ctx) {
  if (ctx.state.dropdown?.id === node.id) {
    ctx.state.dropdown = null;
  } else {
    const items = node.items ?? [];
    ctx.state.contextMenu = null;
    ctx.state.dropdown = { id: node.id, query: "", highlight: Math.max(0, items.findIndex((item) => item.active)) };
  }
  ctx.requestRender();
}

/**
 * @param {DropdownNode} node
 * @param {RenderCtx} ctx
 * @returns {VElement}
 */
export function renderDropdown(node, ctx) {
  const open = ctx.state.dropdown?.id === node.id;
  if (open) ctx.portalDropdown = node;
  const profile = node.trigger_style === "profile";
  const label = node.label.trim();
  const on = {
    mousedown: keepFocus,
    click: (/** @type {MouseEvent} */ event) => {
      event.stopPropagation();
      toggleDropdown(node, ctx);
    },
  };
  const common = { type: "button", "data-dd-trigger": node.id, "aria-haspopup": "listbox", "aria-expanded": String(open), on };
  if (profile) {
    const avatar = h(
      "span",
      { class: "n-dd-avatar" },
      node.avatar ? h("img", { src: ctx.assetUrl("assets/nacho-logo.png"), alt: "" }) : icon("user", 14),
    );
    if (label === "") {
      return h("button", { ...common, class: cx("n-dd-profile-compact", open && "is-open"), "aria-label": "Open menu" }, avatar);
    }
    const subtitle = node.subtitle?.trim();
    return h("button", { ...common, class: cx("n-dd-profile", open && "is-open") }, [
      avatar,
      h("span", { class: "n-dd-profile-text" }, [
        h("span", { class: "n-dd-profile-label" }, label),
        subtitle
          ? h("span", { class: "n-dd-profile-sub" }, [
              node.status_tone ? h("span", { class: "n-dot", style: { width: "5px", height: "5px", background: toneDot(node.status_tone) } }) : null,
              h("span", { class: "n-truncate" }, subtitle),
            ])
          : null,
      ]),
      icon("chevrons-up-down", 13, { class: "n-dd-chevron" }),
    ]);
  }
  const secondary = (node.variant ?? "secondary") === "secondary";
  return h("button", { ...common, class: cx("n-dd-trigger", secondary ? "is-secondary" : "is-ghost", open && "is-open") }, [
    h("span", { class: "n-dd-trigger-left" }, [node.icon ? icon(node.icon, 13, { class: "n-dd-trigger-icon" }) : null, h("span", { class: "n-truncate" }, node.label)]),
    icon("chevron-down", 12, { class: "n-dd-chevron" }),
  ]);
}

/**
 * @param {DropdownItem} item
 * @param {number} index
 * @param {boolean} highlighted
 * @param {RenderCtx} ctx
 * @returns {VElement}
 */
function menuItem(item, index, highlighted, ctx) {
  const danger = item.tone === "danger";
  const accent = item.active || item.tone === "accent";
  const badge = item.badge?.trim();
  const subtitle = item.subtitle?.trim();
  const pin = item.pin;
  return h(
    "div",
    {
      class: cx("n-menu-item", item.active && "is-active", highlighted && "is-highlight", danger && "is-danger", accent && "is-accent", item.disabled && "is-disabled"),
      role: "option",
      "aria-selected": item.active ? "true" : "false",
      "aria-disabled": item.disabled ? "true" : undefined,
      "data-index": index >= 0 ? String(index) : undefined,
      on: item.disabled
        ? {}
        : {
            click: (/** @type {MouseEvent} */ event) => {
              event.stopPropagation();
              ctx.state.dropdown = null;
              ctx.requestRender();
              void ctx.dispatch(itemRequest(item, item.id));
            },
          },
    },
    [
      item.icon ? icon(item.icon, 13, { class: "n-menu-icon" }) : null,
      h("span", { class: "n-menu-text" }, [h("span", { class: "n-menu-label" }, item.label), subtitle ? h("span", { class: "n-menu-sub" }, subtitle) : null]),
      badge ? h("span", { class: "n-menu-badge" }, badge) : null,
      item.active ? icon("check", 13, { class: "n-menu-check" }) : null,
      pin
        ? h(
            "button",
            {
              type: "button",
              class: cx("n-menu-pin", pin.pinned && "is-pinned"),
              title: pin.pinned ? "Unpin" : "Pin",
              "aria-label": pin.pinned ? `Unpin ${item.label}` : `Pin ${item.label}`,
              on: {
                mousedown: keepFocus,
                click: (/** @type {MouseEvent} */ event) => {
                  event.stopPropagation();
                  void ctx.dispatch({
                    surface_id: `pin-${item.id}`,
                    plugin_id: item.plugin_id ?? "",
                    service: item.service ?? "",
                    action_id: pin.action_id ?? "",
                    payload: pin.payload ?? null,
                  });
                },
              },
            },
            icon("star", 12),
          )
        : null,
    ],
  );
}

/**
 * @param {CustomOption} option
 * @param {number} index
 * @param {boolean} highlighted
 * @param {RenderCtx} ctx
 * @returns {VElement}
 */
function customMenuItem(option, index, highlighted, ctx) {
  return h(
    "div",
    {
      class: cx("n-menu-item", "is-custom", highlighted && "is-highlight"),
      role: "option",
      "aria-selected": "false",
      "data-custom": "true",
      "data-index": String(index),
      on: {
        click: (/** @type {MouseEvent} */ event) => {
          event.stopPropagation();
          ctx.state.dropdown = null;
          ctx.requestRender();
          void ctx.dispatch(option.req);
        },
      },
    },
    [h("span", { class: "n-menu-text" }, [h("span", { class: "n-menu-label" }, option.value), h("span", { class: "n-menu-sub" }, "not in the list")])],
  );
}

/**
 * @param {DropdownModel} model
 * @param {RenderCtx} ctx
 * @returns {VChild[]}
 */
function menuRows(model, ctx) {
  const highlight = ctx.state.dropdown?.highlight ?? -1;
  /** @type {VChild[]} */
  const rows = [];
  /** @type {string | null} */
  let currentGroup = null;
  const visible = model.filtered.slice(0, VISIBLE_LIMIT);
  visible.forEach((item, index) => {
    const divider = item.divider === "before";
    if (divider && rows.length > 0) rows.push(h("div", { class: "n-menu-divider", role: "separator" }));
    const group = item.group?.trim() ? item.group : null;
    if (group !== currentGroup) {
      if (group && rows.length > 0 && !divider) rows.push(h("div", { class: "n-menu-divider", role: "separator" }));
      if (group) rows.push(h("div", { class: "n-menu-group" }, [item.group_icon ? icon(item.group_icon, 12) : null, h("span", { class: "n-truncate" }, group)]));
      currentGroup = group;
    }
    rows.push(menuItem(item, index, index === highlight, ctx));
  });
  if (model.filtered.length > VISIBLE_LIMIT) {
    rows.push(h("div", { class: "n-menu-more" }, `Type to filter ${model.filtered.length - VISIBLE_LIMIT} more…`));
  }
  if (model.customOption) {
    if (rows.length > 0) rows.push(h("div", { class: "n-menu-divider", role: "separator" }));
    rows.push(customMenuItem(model.customOption, visible.length, visible.length === highlight, ctx));
  }
  return rows;
}

/**
 * @param {DropdownModel} model
 * @param {RenderCtx} ctx
 * @returns {VElement}
 */
function mainColumn(model, ctx) {
  const empty = model.query === "" && model.hasPinnable && model.selectedGroup === null ? "Star an item to pin it here." : "No matches";
  const totalItems = model.filtered.length + (model.customOption ? 1 : 0);
  const list =
    totalItems === 0
      ? h("div", { class: "n-menu-empty" }, empty)
      : h(
          "div",
          {
            class: cx("n-menu-list", "n-scrollbar", totalItems > SEARCH_THRESHOLD && "is-tall"),
            role: "listbox",
            hooks: {
              update: (el) => {
                const active = el.querySelector(".n-menu-item.is-highlight");
                if (active instanceof HTMLElement) active.scrollIntoView({ block: "nearest" });
              },
            },
          },
          menuRows(model, ctx),
        );
  return h("div", { class: "n-menu-main" }, [
    model.searchable
      ? h("div", { class: "n-menu-search" }, [
          icon("search", 13),
          h("input", {
            class: "n-menu-search-input",
            type: "search",
            placeholder: "Search…",
            "aria-label": "Search",
            autocomplete: "off",
            spellcheck: "false",
            on: {
              input: (/** @type {Event} */ event) => {
                const open = ctx.state.dropdown;
                if (!open) return;
                open.query = /** @type {HTMLInputElement} */ (event.currentTarget).value;
                open.highlight = 0;
                ctx.requestRender();
              },
            },
            hooks: {
              create: (el) => {
                el.value = model.query;
                if (!ctx.viewport.coarse) el.focus({ preventScroll: true });
              },
            },
          }),
          h("span", { class: "n-menu-count" }, String(model.filtered.length)),
        ])
      : null,
    list,
    model.footer.length > 0 ? h("div", { class: "n-menu-footer" }, model.footer.map((item) => menuItem(item, -1, false, ctx))) : null,
  ]);
}

/**
 * @param {DropdownNode} node
 * @param {DropdownModel} model
 * @param {RenderCtx} ctx
 * @returns {VElement}
 */
function groupRail(node, model, ctx) {
  /**
   * @param {string | null} group
   * @param {string} iconName
   * @param {string} tooltip
   */
  const tab = (group, iconName, tooltip) =>
    h(
      "button",
      {
        type: "button",
        class: cx("n-rail-tab", model.selectedGroup === group && "is-active"),
        title: tooltip,
        "aria-label": tooltip,
        "aria-pressed": String(model.selectedGroup === group),
        on: {
          mousedown: keepFocus,
          click: (/** @type {MouseEvent} */ event) => {
            event.stopPropagation();
            ctx.state.dropdownGroups.set(node.id, group);
            if (ctx.state.dropdown) ctx.state.dropdown.highlight = 0;
            ctx.requestRender();
          },
        },
      },
      icon(iconName, 15),
    );
  return h("div", { class: "n-rail" }, [
    tab(null, "star", model.hasPinnable ? "Pinned" : "All"),
    ...model.groups.map((group) => tab(group.name, group.icon ?? "sparkles", group.name)),
  ]);
}

/**
 * @param {DropdownSidePanel} panel
 * @param {RenderCtx} ctx
 * @returns {VElement}
 */
function sidePanel(panel, ctx) {
  const subtitle = panel.subtitle?.trim();
  return h("div", { class: "n-menu-side" }, [
    h("div", { class: "n-menu-side-head" }, [h("span", { class: "n-menu-side-title" }, panel.title), subtitle ? h("span", { class: "n-menu-side-sub" }, subtitle) : null]),
    h(
      "div",
      { class: "n-menu-side-list" },
      (panel.items ?? []).map((item) =>
        h(
          "div",
          {
            class: cx("n-menu-side-item", item.active && "is-active", item.disabled && "is-disabled", item.tone === "danger" && "is-danger"),
            role: "option",
            "aria-selected": item.active ? "true" : "false",
            on: item.disabled
              ? {}
              : {
                  click: (/** @type {MouseEvent} */ event) => {
                    event.stopPropagation();
                    void ctx.dispatch(itemRequest(item, item.id));
                  },
                },
          },
          [h("span", { class: "n-truncate" }, item.label), item.active ? icon("check", 13, { class: "n-menu-check" }) : null],
        ),
      ),
    ),
  ]);
}

/**
 * @param {Element} menu
 * @param {DropdownNode} node
 */
function positionMenu(menu, node) {
  const el = /** @type {HTMLElement} */ (menu);
  const trigger = document.querySelector(`[data-dd-trigger="${CSS.escape(node.id)}"]`);
  if (!trigger || window.innerWidth < DRAWER_BREAKPOINT) return;
  const rect = trigger.getBoundingClientRect();
  const width = el.offsetWidth;
  const height = el.offsetHeight;
  const vw = window.innerWidth;
  const vh = window.innerHeight;
  const left = Math.min(Math.max(MENU_MARGIN, rect.left), Math.max(MENU_MARGIN, vw - width - MENU_MARGIN));
  const below = rect.bottom + MENU_GAP;
  const above = rect.top - MENU_GAP - height;
  const prefersTop = node.placement === "top";
  let top = prefersTop ? above : below;
  if (prefersTop && top < MENU_MARGIN && below + height <= vh - MENU_MARGIN) top = below;
  if (!prefersTop && top + height > vh - MENU_MARGIN && above >= MENU_MARGIN) top = above;
  top = Math.min(Math.max(MENU_MARGIN, top), Math.max(MENU_MARGIN, vh - height - MENU_MARGIN));
  el.style.left = `${Math.round(left)}px`;
  el.style.top = `${Math.round(top)}px`;
  el.style.setProperty("--n-menu-origin", top < rect.top ? "bottom" : "top");
}

/**
 * @param {DropdownNode} node
 * @param {RenderCtx} ctx
 * @returns {VElement}
 */
export function renderDropdownMenu(node, ctx) {
  const model = dropdownModel(node, ctx.state);
  const sheet = ctx.viewport.width < DRAWER_BREAKPOINT;
  const width = menuWidth(node.variant, model);
  const close = () => {
    ctx.state.dropdown = null;
    ctx.requestRender();
  };
  const animation = node.menu_animation;
  return h("div", { key: `menu-${node.id}`, class: cx("n-menu-layer", sheet && "is-sheet") }, [
    h("div", { class: "n-menu-backdrop", on: { click: close, contextmenu: (/** @type {MouseEvent} */ event) => { event.preventDefault(); close(); } } }),
    h(
      "div",
      {
        class: cx("n-menu", sheet && "n-sheet", animation && "n-anim", animation && `n-anim-${animation.kind.replace(/_/g, "-")}`),
        style: {
          width: sheet ? undefined : px(width),
          "min-width": sheet || width ? undefined : "232px",
          "max-width": sheet || width ? undefined : "300px",
          "animation-duration": animation ? `${Math.max(16, animation.duration_ms)}ms` : undefined,
        },
        on: sheet ? swipeHandlers("down", close) : {},
        hooks: { create: (el) => positionMenu(el, node), update: (el) => positionMenu(el, node) },
      },
      [
        sheet ? h("div", { class: "n-sheet-handle", "aria-hidden": "true" }) : null,
        h("div", { class: cx("n-menu-split", (model.hasRail || model.sidePanel) && "has-split") }, [
          model.hasRail ? groupRail(node, model, ctx) : null,
          mainColumn(model, ctx),
          model.sidePanel ? sidePanel(model.sidePanel, ctx) : null,
        ]),
      ],
    ),
  ]);
}

/**
 * @param {DropdownNode} node
 * @param {RenderCtx} ctx
 * @param {KeyboardEvent} event
 * @returns {boolean}
 */
export function handleDropdownKey(node, ctx, event) {
  const open = ctx.state.dropdown;
  if (!open || open.id !== node.id) return false;
  const model = dropdownModel(node, ctx.state);
  const visible = Math.min(model.filtered.length, VISIBLE_LIMIT);
  const count = visible + (model.customOption ? 1 : 0);
  if (event.key === "Escape") {
    ctx.state.dropdown = null;
  } else if (event.key === "ArrowDown" && count > 0) {
    open.highlight = (open.highlight + 1 + count) % count;
  } else if (event.key === "ArrowUp" && count > 0) {
    open.highlight = (open.highlight - 1 + count) % count;
  } else if (event.key === "Enter") {
    if (open.highlight === visible && model.customOption) {
      ctx.state.dropdown = null;
      void ctx.dispatch(model.customOption.req);
    } else {
      const item = model.filtered[open.highlight];
      if (!item || item.disabled) return false;
      ctx.state.dropdown = null;
      void ctx.dispatch(itemRequest(item, item.id));
    }
  } else {
    return false;
  }
  event.preventDefault();
  ctx.requestRender();
  return true;
}
