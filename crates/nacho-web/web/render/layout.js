import { cx, h, memo, px } from "./h.js";
import { nodeKey, renderChildren, renderNode } from "./index.js";
import { icon } from "../icons.js";
import { parseHexColor, toneCard } from "../theme.js";
import { scrollState } from "../state.js";
import { DRAWER_BREAKPOINT, GRID_MIN_CELL, SPLIT_BREAKPOINT, consumeLongPress, longPressHandlers, swipeHandlers } from "../mobile.js";

/**
 * @typedef {import("./h.js").VNode} VNode
 * @typedef {import("./h.js").VChild} VChild
 * @typedef {import("./h.js").VElement} VElement
 * @typedef {import("./h.js").Handler} Handler
 * @typedef {import("./index.js").RenderCtx} RenderCtx
 * @typedef {import("../types.js").UiNode} UiNode
 * @typedef {import("../types.js").NodeStyle} NodeStyle
 * @typedef {import("../types.js").BoxNode} BoxNode
 * @typedef {import("../types.js").ClickableNode} ClickableNode
 * @typedef {import("../types.js").ScrollNode} ScrollNode
 * @typedef {import("../types.js").OverlayNode} OverlayNode
 * @typedef {import("../types.js").SplitPaneNode} SplitPaneNode
 * @typedef {import("../types.js").DropdownItem} DropdownItem
 * @typedef {import("../types.js").UiActionTarget} UiActionTarget
 *
 * @typedef {import("../state.js").DrawerSlot} DrawerSlot
 *
 * @typedef {"row" | "stage" | "drawer-left" | "drawer-inner" | "drawer-right" | "topbar" | "rows"} LayoutRole
 * @typedef {{ roles: WeakMap<object, LayoutRole>, left: boolean, inner: boolean, right: boolean, topbar: boolean }} LayoutPlan
 */

const SIDE_PANEL_MIN = 160;
const STAGE_MIN = 260;
const TOPBAR_MAX_HEIGHT = 64;
const BOUNDARY_TRIGGER_PX = 240;
const BOUNDARY_REARM_PX = 400;
const PIN_TOLERANCE_PX = 32;

/** @type {LayoutPlan} */
export const EMPTY_PLAN = { roles: new WeakMap(), left: false, inner: false, right: false, topbar: false };

/** @type {Partial<Record<LayoutRole, DrawerSlot>>} */
const DRAWER_ROLES = { "drawer-left": "left", "drawer-inner": "inner", "drawer-right": "right" };

const DRAWER_TOGGLES = /** @type {Record<DrawerSlot, { label: string, icon: string }>} */ ({
  left: { label: "Open sidebar", icon: "panel-left" },
  inner: { label: "Open page menu", icon: "list" },
  right: { label: "Open side panel", icon: "panel-right" },
});

/**
 * @param {UiNode} node
 * @returns {node is BoxNode}
 */
function isBox(node) {
  return node.type === "box";
}

/**
 * @param {UiNode} node
 * @returns {node is BoxNode | ScrollNode}
 */
function isPane(node) {
  return node.type === "box" || node.type === "scroll";
}

/**
 * @param {UiNode} node
 * @returns {boolean}
 */
function isFluid(node) {
  return isPane(node) && (node.style?.flex_grow ?? 0) >= 1 && !node.style?.width;
}

/**
 * @param {UiNode} node
 * @returns {node is BoxNode}
 */
function isFluidBox(node) {
  return isBox(node) && isFluid(node);
}

/**
 * @param {BoxNode} row
 * @returns {boolean}
 */
function stretchesChildren(row) {
  const style = row.style ?? {};
  const fills = Boolean(style.full_height) || (style.flex_grow ?? 0) >= 1;
  return fills && (!style.align || style.align === "stretch");
}

/**
 * @param {UiNode} node
 * @param {boolean} [stretched]
 * @returns {number}
 */
export function sidePanelWidth(node, stretched = false) {
  if (!isPane(node)) return 0;
  const style = node.style ?? {};
  if (style.width) return style.full_height || (stretched && !style.height) ? style.width : 0;
  if (!isBox(node) || style.axis !== "horizontal" || style.flex_grow) return 0;
  const children = node.children ?? [];
  if (children.length === 0) return 0;
  let total = 0;
  for (const child of children) {
    if (!isBox(child) || !child.style?.width) return 0;
    if (!child.style.full_height && !style.full_height) return 0;
    total += child.style.width;
  }
  return total;
}

/**
 * @param {UiNode} node
 * @param {number} depth
 * @returns {BoxNode | null}
 */
function findHorizontalRow(node, depth) {
  if (!isBox(node) || depth > 4) return null;
  if (node.style?.axis === "horizontal") return node;
  const children = node.children ?? [];
  const next = children.length === 1 ? children[0] : children.find(isFluidBox);
  return next ? findHorizontalRow(next, depth + 1) : null;
}

/**
 * @param {BoxNode} row
 * @returns {number}
 */
function rowFixedWidth(row) {
  const stretched = stretchesChildren(row);
  return (row.children ?? []).reduce((sum, child) => (isFluid(child) ? sum : sum + sidePanelWidth(child, stretched)), 0);
}

/**
 * @param {BoxNode} row
 * @param {number} width
 * @returns {{ stage: UiNode, left: UiNode[], right: UiNode[] } | null}
 */
function splitRow(row, width) {
  const children = row.children ?? [];
  const stageIndex = children.findIndex(isFluid);
  if (stageIndex < 0) return null;
  const stretched = stretchesChildren(row);
  /** @param {UiNode} child */
  const isPanel = (child) => sidePanelWidth(child, stretched) >= SIDE_PANEL_MIN;
  const left = children.slice(0, stageIndex).filter(isPanel);
  const right = children.slice(stageIndex + 1).filter(isPanel);
  if (left.length + right.length === 0 || width - rowFixedWidth(row) >= STAGE_MIN) return null;
  return { stage: children[stageIndex], left, right };
}

/**
 * @param {UiNode} stage
 * @returns {UiNode | null}
 */
function findTopbar(stage) {
  let node = stage;
  for (let depth = 0; depth < 5; depth += 1) {
    if (!isBox(node) || node.style?.axis === "horizontal") return null;
    const first = node.children?.[0];
    if (!first || !isBox(first)) return null;
    const style = first.style ?? {};
    if (style.axis === "horizontal" && style.height && style.height <= TOPBAR_MAX_HEIGHT) return first;
    node = first;
  }
  return null;
}

/**
 * @param {UiNode | null | undefined} root
 * @param {number} width
 * @returns {LayoutPlan}
 */
export function planLayout(root, width) {
  if (!root || width >= DRAWER_BREAKPOINT) return EMPTY_PLAN;
  /** @type {WeakMap<object, LayoutRole>} */
  const roles = new WeakMap();
  const outer = findHorizontalRow(root, 0);
  const outerStage = outer ? (outer.children ?? []).find(isFluid) ?? null : null;
  const outerSplit = outer ? splitRow(outer, width) : null;
  let hasLeft = false;
  let hasInner = false;
  let hasRight = false;
  if (outer && outerSplit) {
    roles.set(outer, "row");
    roles.set(outerSplit.stage, "stage");
    for (const panel of outerSplit.left) roles.set(panel, "drawer-left");
    for (const panel of outerSplit.right) roles.set(panel, "drawer-right");
    hasLeft = outerSplit.left.length > 0;
    hasRight = outerSplit.right.length > 0;
  }
  const searchFrom = outerStage ?? root;
  const inner = !hasRight && isBox(searchFrom) ? findInnerRow(searchFrom) : null;
  const innerWidth = outer && !outerSplit ? width - rowFixedWidth(outer) : width;
  const innerSplit = inner && inner !== outer ? splitRow(inner, innerWidth) : null;
  if (inner && innerSplit) {
    roles.set(inner, "row");
    if (!outerSplit) roles.set(innerSplit.stage, "stage");
    const leftRole = hasLeft ? "drawer-inner" : "drawer-left";
    for (const panel of innerSplit.left) roles.set(panel, leftRole);
    for (const panel of innerSplit.right) roles.set(panel, "drawer-right");
    hasInner = hasLeft && innerSplit.left.length > 0;
    hasLeft = hasLeft || innerSplit.left.length > 0;
    hasRight = innerSplit.right.length > 0;
  }
  if (!hasLeft && !hasRight) return EMPTY_PLAN;
  const topbar = findTopbar(outerStage ?? innerSplit?.stage ?? root);
  if (topbar) roles.set(topbar, "topbar");
  return { roles, left: hasLeft, inner: hasInner, right: hasRight, topbar: topbar !== null };
}

/**
 * @param {BoxNode} stage
 * @returns {BoxNode | null}
 */
function findInnerRow(stage) {
  /** @type {UiNode} */
  let node = stage;
  for (let depth = 0; depth < 5; depth += 1) {
    if (!isBox(node)) return null;
    const vertical = node.style?.axis !== "horizontal";
    /** @type {UiNode[]} */
    const children = node.children ?? [];
    const row = children.find((child) => {
      if (!isBox(child) || child.style?.axis !== "horizontal") return false;
      const fills = child.style.full_height || (vertical && (child.style.flex_grow ?? 0) >= 1);
      return fills && (child.children ?? []).some(isFluid);
    });
    if (row && isBox(row)) return row;
    /** @type {UiNode | undefined} */
    const next = children.find(isFluidBox);
    if (!next) return null;
    node = next;
  }
  return null;
}

/**
 * @param {number} offset
 * @param {number} total
 * @param {number} minFirst
 * @param {number} minSecond
 * @returns {number | null}
 */
export function clampSplitRatio(offset, total, minFirst, minSecond) {
  if (!Number.isFinite(total) || total <= 1) return null;
  const minRatio = Math.min(0.9, Math.max(0.05, minFirst / total));
  const maxRatio = Math.min(0.95, Math.max(0.1, 1 - minSecond / total));
  const [lo, hi] = minRatio <= maxRatio ? [minRatio, maxRatio] : [0.5, 0.5];
  return Math.min(hi, Math.max(lo, offset / total));
}

/**
 * @param {number | undefined} pct
 * @returns {number}
 */
export function initialSplitRatio(pct) {
  return Math.min(95, Math.max(5, pct ?? 50)) / 100;
}

/**
 * @param {number} columns
 * @param {number} viewportWidth
 * @returns {number}
 */
export function effectiveGridColumns(columns, viewportWidth) {
  const count = Math.max(1, columns);
  return viewportWidth / count < GRID_MIN_CELL ? 1 : count;
}

/**
 * @param {UiActionTarget} target
 * @param {string} surfaceId
 * @returns {import("../types.js").UiActionReq}
 */
export function targetRequest(target, surfaceId) {
  return {
    surface_id: surfaceId,
    plugin_id: target.plugin_id ?? "",
    service: target.service,
    action_id: target.action_id,
    payload: target.payload ?? null,
  };
}

const SURFACE_VARS = /** @type {Record<string, string>} */ ({
  canvas: "var(--nacho-canvas)",
  panel: "var(--nacho-panel)",
  card: "var(--nacho-card)",
  hover: "var(--nacho-hover)",
  code: "var(--nacho-code-bg)",
  accent: "var(--nacho-accent)",
  accent_soft: "var(--nacho-accent-soft)",
  success_soft: "var(--nacho-success-bg)",
  warning_soft: "var(--nacho-warning-bg)",
  danger_soft: "var(--nacho-danger-bg)",
  user_bubble: "var(--nacho-user-bubble)",
});

const EASINGS = /** @type {Record<string, string>} */ ({
  linear: "linear",
  ease_out: "cubic-bezier(0.22, 1, 0.36, 1)",
  ease_in_out: "ease-in-out",
});

/**
 * @typedef {{ classes: string[], style: Record<string, string | undefined>, attrs: Record<string, string> }} StyledBox
 */

/**
 * @param {UiNode | null | undefined} node
 * @param {Set<string>} [out]
 * @returns {Set<string>}
 */
export function collectHoverGroups(node, out = new Set()) {
  if (!node) return out;
  if ("style" in node && node.style) {
    if (node.style.hover_group) out.add(node.style.hover_group);
    if (node.style.reveal_on_hover_group) out.add(node.style.reveal_on_hover_group);
  }
  if ("children" in node && node.children) {
    for (const child of node.children) collectHoverGroups(child, out);
  }
  if (node.type === "split_pane") {
    collectHoverGroups(node.first, out);
    collectHoverGroups(node.second, out);
  } else if (node.type === "composer") {
    if (node.bottom_left) for (const child of node.bottom_left) collectHoverGroups(child, out);
    if (node.bottom_right) for (const child of node.bottom_right) collectHoverGroups(child, out);
  }
  return out;
}

/**
 * @param {NodeStyle | undefined} input
 * @param {{ clipWhenSized: boolean }} options
 * @returns {StyledBox}
 */
export function boxStyle(input, options) {
  const style = input ?? {};
  /** @type {string[]} */
  const classes = [style.axis === "horizontal" ? "n-h" : "n-v"];
  /** @type {Record<string, string | undefined>} */
  const css = {};
  /** @type {Record<string, string>} */
  const attrs = {};
  const grow = style.flex_grow ?? 0;
  if (style.gap !== null && style.gap !== undefined) css.gap = px(style.gap);
  if (style.width) {
    css.width = px(style.width);
    if (!grow) css["flex-shrink"] = "0";
  }
  if (style.max_width) {
    if (!style.width && style.center_x) css.width = "100%";
    css["max-width"] = px(style.max_width);
  }
  if (style.height) {
    css.height = px(style.height);
    if (!grow) css["flex-shrink"] = "0";
  }
  if (style.max_height_pct) {
    css["max-height"] = style.max_height_pct >= 100 ? "100%" : `${style.max_height_pct}%`;
    css["min-height"] = "0";
  }
  if (style.padding_x !== null && style.padding_x !== undefined) {
    if (style.padding_x > 16) {
      css["--n-px"] = px(style.padding_x);
      classes.push("n-pad-x");
    } else {
      css["padding-left"] = px(style.padding_x);
      css["padding-right"] = px(style.padding_x);
    }
  }
  if (style.padding_y !== null && style.padding_y !== undefined) {
    css["padding-top"] = px(style.padding_y);
    css["padding-bottom"] = px(style.padding_y);
  }
  if (grow > 0) {
    css.flex = grow === 1 ? "1 1 0%" : `${grow} ${grow} 0%`;
    css["min-height"] = "0";
  }
  const bg = style.bg ? SURFACE_VARS[style.bg] : undefined;
  if (bg) {
    css["--n-bg"] = bg;
    classes.push("has-bg");
  }
  if (style.border) {
    classes.push(`n-bd-${style.border}`);
    if (style.bg === "accent_soft") css["--n-bdc"] = "color-mix(in srgb, var(--nacho-accent) 30%, transparent)";
  }
  if (style.radius !== null && style.radius !== undefined) css["border-radius"] = px(style.radius);
  if (style.align) css["align-items"] = style.align === "start" ? "flex-start" : style.align === "end" ? "flex-end" : style.align;
  if (style.align === "center" && style.axis !== "horizontal") classes.push("n-v-center");
  if (style.justify) {
    css["justify-content"] = { start: "flex-start", center: "center", end: "flex-end", between: "space-between" }[style.justify];
    if (style.justify === "center" && style.axis === "horizontal" && !style.full_height) classes.push("n-h-center");
    if (style.justify === "between" && style.axis === "horizontal") classes.push("n-h-between");
  }
  if (style.center_x) {
    css["margin-left"] = "auto";
    css["margin-right"] = "auto";
  }
  if (style.full_height) css.height = "100%";
  applyColors(style, classes, css);
  applyLayer(style, classes, css);
  const overflow = style.overflow ?? "auto";
  if (overflow === "hidden" || (overflow === "auto" && options.clipWhenSized && (style.width || style.border || style.radius !== undefined && style.radius !== null))) {
    css.overflow = "hidden";
  } else if (overflow === "scroll_x") {
    css["overflow-x"] = "auto";
  } else if (overflow === "scroll_y") {
    css["overflow-y"] = "auto";
  }
  if (style.animation) {
    classes.push("n-anim", `n-anim-${style.animation.kind.replace(/_/g, "-")}`);
    css["animation-duration"] = `${Math.max(16, style.animation.duration_ms)}ms`;
    css["animation-timing-function"] = EASINGS[style.animation.easing ?? "ease_out"];
    if (style.animation.repeat) css["animation-iteration-count"] = "infinite";
  }
  if (style.hover_group) {
    attrs["data-hg"] = style.hover_group;
  }
  if (style.reveal_on_hover_group) {
    attrs["data-reveal"] = style.reveal_on_hover_group;
    classes.push("n-reveal");
  }
  return { classes, style: css, attrs };
}

/**
 * @param {NodeStyle} style
 * @param {string[]} classes
 * @param {Record<string, string | undefined>} css
 */
function applyColors(style, classes, css) {
  const colors = style.colors;
  if (!colors) return;
  const bg = parseHexColor(colors.bg);
  if (bg) {
    css["--n-bg"] = bg;
    classes.push("has-bg");
  }
  const border = parseHexColor(colors.border);
  if (border) {
    css["--n-bdc"] = border;
    if (!style.border) classes.push("n-bd-all");
  }
  const text = parseHexColor(colors.text);
  if (text) css.color = text;
  const hoverBg = parseHexColor(colors.hover_bg);
  if (hoverBg) {
    css["--n-hover-bg"] = hoverBg;
    classes.push("n-hbg");
  }
  const hoverBorder = parseHexColor(colors.hover_border);
  if (hoverBorder) {
    css["--n-hover-border"] = hoverBorder;
    classes.push("n-hbd");
  }
  const hoverText = parseHexColor(colors.hover_text);
  if (hoverText) {
    css["--n-hover-text"] = hoverText;
    classes.push("n-htx");
  }
}

/**
 * @param {NodeStyle} style
 * @param {string[]} classes
 * @param {Record<string, string | undefined>} css
 */
function applyLayer(style, classes, css) {
  const position = style.position;
  if (position?.kind === "relative") css.position = "relative";
  if (position?.kind === "absolute") {
    css.position = "absolute";
    css.top = px(position.top);
    css.right = px(position.right);
    css.bottom = px(position.bottom);
    css.left = px(position.left);
  }
  if (style.z_index !== undefined && style.z_index !== null) {
    css["z-index"] = String(style.z_index);
    if (!position) css.position = "relative";
  }
  if (style.opacity !== undefined && style.opacity !== null) css.opacity = String(Math.min(100, style.opacity) / 100);
  if (style.shadow && style.shadow !== "none") classes.push(`n-shadow-${style.shadow}`);
}

/**
 * @param {NodeStyle | undefined} style
 * @param {string} surfaceId
 * @param {RenderCtx} ctx
 * @returns {{ attrs: Record<string, string>, on: Record<string, Handler> }}
 */
function dragAndDrop(style, surfaceId, ctx) {
  /** @type {Record<string, string>} */
  const attrs = {};
  /** @type {Record<string, Handler>} */
  const on = {};
  const drag = style?.drag;
  const drop = style?.drop;
  if (drag) {
    attrs.draggable = "true";
    on.dragstart = (/** @type {DragEvent} */ event) => {
      event.stopPropagation();
      ctx.state.drag = { channel: drag.channel, payload: drag.payload ?? null };
      const transfer = event.dataTransfer;
      if (!transfer) return;
      transfer.effectAllowed = "move";
      transfer.setData("application/x-nacho-drag", drag.channel);
      const preview = document.createElement("div");
      preview.className = "n-drag-preview";
      preview.textContent = drag.preview_label?.trim() || drag.channel;
      document.body.appendChild(preview);
      transfer.setDragImage(preview, 14, 14);
      setTimeout(() => preview.remove(), 0);
    };
    on.dragend = () => {
      ctx.state.drag = null;
      for (const el of document.querySelectorAll(".is-drop-over")) el.classList.remove("is-drop-over");
    };
  }
  if (drop) {
    attrs["data-drop"] = drop.channel;
    /** @param {DragEvent} event */
    const accepts = (event) => ctx.state.drag?.channel === drop.channel && event.currentTarget instanceof Element;
    on.dragover = (/** @type {DragEvent} */ event) => {
      if (!accepts(event)) return;
      event.preventDefault();
      event.stopPropagation();
      /** @type {Element} */ (event.currentTarget).classList.add("is-drop-over");
    };
    on.dragleave = (/** @type {DragEvent} */ event) => {
      const target = /** @type {Element} */ (event.currentTarget);
      if (!(event.relatedTarget instanceof Node) || !target.contains(event.relatedTarget)) target.classList.remove("is-drop-over");
    };
    on.drop = (/** @type {DragEvent} */ event) => {
      const dragged = ctx.state.drag;
      if (!dragged || !accepts(event)) return;
      event.preventDefault();
      event.stopPropagation();
      /** @type {Element} */ (event.currentTarget).classList.remove("is-drop-over");
      ctx.state.drag = null;
      void ctx.dispatch({
        surface_id: surfaceId,
        plugin_id: drop.plugin_id ?? "",
        service: drop.service,
        action_id: drop.action_id,
        payload: { target: drop.payload ?? null, dragged: dragged.payload },
      });
    };
  }
  return { attrs, on };
}

/**
 * @param {DrawerSlot} slot
 * @param {RenderCtx} ctx
 * @returns {VElement | null}
 */
function drawerToggle(slot, ctx) {
  if (!ctx.layout[slot]) return null;
  const { label, icon: glyph } = DRAWER_TOGGLES[slot];
  return h(
    "button",
    {
      type: "button",
      class: `n-drawer-toggle n-drawer-toggle-${slot}`,
      "aria-label": label,
      title: label,
      "aria-expanded": String(ctx.state.drawer === slot),
      on: {
        click: (/** @type {MouseEvent} */ event) => {
          event.stopPropagation();
          ctx.state.drawer = slot;
          ctx.requestRender();
        },
      },
    },
    icon(glyph, 18),
  );
}

/**
 * @param {DrawerSlot} slot
 * @param {UiNode[]} panels
 * @param {RenderCtx} ctx
 * @returns {VElement | null}
 */
function drawer(slot, panels, ctx) {
  if (panels.length === 0) return null;
  const open = ctx.state.drawer === slot;
  const side = slot === "right" ? "right" : "left";
  const previous = ctx.inDrawer;
  ctx.inDrawer = true;
  const children = renderChildren(panels, ctx);
  ctx.inDrawer = previous;
  return h(
    "div",
    {
      key: `drawer-${slot}`,
      class: cx("n-drawer", `n-drawer-${side}`, open && "is-open"),
      role: "dialog",
      "aria-modal": open ? "true" : undefined,
      "aria-hidden": open ? undefined : "true",
      inert: open ? undefined : true,
      on: swipeHandlers(side, ctx.closeDrawers),
    },
    children,
  );
}

/**
 * @param {BoxNode} node
 * @param {RenderCtx} ctx
 * @returns {VChild[]}
 */
function promotedRowChildren(node, ctx) {
  /** @type {Record<DrawerSlot, UiNode[]>} */
  const panels = { left: [], inner: [], right: [] };
  /** @type {VChild[]} */
  const middle = [];
  let holdsStage = false;
  for (const child of node.children ?? []) {
    const role = ctx.layout.roles.get(child);
    const slot = role ? DRAWER_ROLES[role] : undefined;
    if (slot) {
      panels[slot].push(child);
      continue;
    }
    if (role === "stage") holdsStage = true;
    middle.push(renderNode(child, ctx));
  }
  const open = ctx.state.drawer;
  const fab = holdsStage && !ctx.layout.topbar
    ? h("div", { key: "drawer-fab", class: "n-drawer-fab" }, [drawerToggle("left", ctx), drawerToggle("inner", ctx), drawerToggle("right", ctx)])
    : null;
  return [
    drawer("left", panels.left, ctx),
    drawer("inner", panels.inner, ctx),
    fab,
    ...middle,
    drawer("right", panels.right, ctx),
    h("div", {
      key: "drawer-backdrop",
      class: cx("n-drawer-backdrop", open !== null && panels[open].length > 0 && "is-open"),
      on: { click: ctx.closeDrawers },
    }),
  ].filter((child) => child !== null);
}

/**
 * @param {BoxNode} node
 * @param {RenderCtx} ctx
 * @returns {VElement}
 */
function renderBox(node, ctx) {
  const style = node.style ?? {};
  const styled = boxStyle(style, { clipWhenSized: true });
  const role = ctx.layout.roles.get(node);
  const children = node.children ?? [];
  if (!style.width && !style.flex_grow && style.justify === "between") styled.style.width = "100%";
  const scrollable = style.overflow === "scroll_x" || style.overflow === "scroll_y";
  if (scrollable) styled.classes.push("n-scrollbar");
  if (
    style.position?.kind === "absolute" &&
    !style.drag &&
    !style.drop &&
    !scrollable &&
    !style.hover_group &&
    !parseHexColor(style.colors?.hover_bg) &&
    !parseHexColor(style.colors?.hover_border) &&
    !parseHexColor(style.colors?.hover_text)
  ) {
    styled.classes.push("n-abs-passthrough");
  }
  /** @type {VChild[]} */
  let rendered;
  if (role === "row") {
    styled.classes.push("n-promoted");
    rendered = promotedRowChildren(node, ctx);
  } else if (role === "rows") {
    if (children.length > 150) styled.classes.push("n-rows-cv");
    rendered = children.map((child) => memo(nodeKey(child), [child, ctx.version], () => /** @type {VElement} */ (renderNode(child, ctx))));
  } else {
    rendered = renderChildren(children, ctx);
  }
  if (role === "stage") styled.classes.push("n-stage");
  if (role === "topbar") {
    styled.classes.push("n-topbar");
    if (style.justify === "between") styled.classes.push("n-topbar-split");
    rendered = [drawerToggle("left", ctx), drawerToggle("inner", ctx), ...rendered, drawerToggle("right", ctx)].filter((child) => child !== null);
  }
  const dnd = dragAndDrop(style, "", ctx);
  return h(
    "div",
    { class: cx("n-box", ...styled.classes), style: styled.style, ...styled.attrs, ...dnd.attrs, on: dnd.on },
    rendered,
  );
}

/**
 * @param {DropdownItem[]} items
 * @param {string} id
 * @param {number} x
 * @param {number} y
 * @param {RenderCtx} ctx
 */
export function openContextMenu(items, id, x, y, ctx) {
  ctx.state.dropdown = null;
  ctx.state.contextMenu = { id, items, x, y };
  ctx.requestRender();
}

/**
 * @param {ClickableNode} node
 * @param {RenderCtx} ctx
 * @returns {VElement}
 */
function renderClickable(node, ctx) {
  const style = node.style ?? {};
  const styled = boxStyle(style, { clipWhenSized: true });
  const hasBg = Boolean(style.bg) || Boolean(parseHexColor(style.colors?.bg));
  const hasBorder = Boolean(style.border) || Boolean(parseHexColor(style.colors?.border));
  const inDrawer = ctx.inDrawer;
  const menu = node.context_menu ?? [];
  const activate = () => {
    ctx.state.contextMenu = null;
    if (inDrawer) ctx.closeDrawers();
    void ctx.dispatch({
      surface_id: node.id,
      plugin_id: node.plugin_id ?? "",
      service: node.service ?? "",
      action_id: node.action_id,
      payload: node.payload ?? null,
    });
  };
  /** @type {Record<string, Handler>} */
  const on = {
    click: (/** @type {MouseEvent} */ event) => {
      event.stopPropagation();
      if (consumeLongPress(event.currentTarget)) return;
      activate();
    },
    keydown: (/** @type {KeyboardEvent} */ event) => {
      if (event.target !== event.currentTarget || (event.key !== "Enter" && event.key !== " ")) return;
      event.preventDefault();
      activate();
    },
  };
  if (menu.length > 0) {
    on.contextmenu = (/** @type {MouseEvent} */ event) => {
      event.preventDefault();
      event.stopPropagation();
      openContextMenu(menu, node.id, event.clientX, event.clientY, ctx);
    };
    Object.assign(on, longPressHandlers((x, y) => openContextMenu(menu, node.id, x, y, ctx)));
  }
  const dnd = dragAndDrop(style, node.id, ctx);
  Object.assign(on, dnd.on);
  return h(
    "div",
    {
      class: cx("n-box", "n-click", ...styled.classes, node.active && "is-active", hasBg && "has-bg", !hasBorder && "n-click-bare", menu.length > 0 && "has-menu"),
      style: styled.style,
      role: "button",
      tabindex: "0",
      "aria-pressed": node.active ? "true" : undefined,
      ...styled.attrs,
      ...dnd.attrs,
      on,
    },
    renderChildren(node.children, ctx),
  );
}

/**
 * @param {ScrollNode} node
 * @param {Element} el
 * @param {RenderCtx} ctx
 */
function checkBoundaries(node, el, ctx) {
  const state = scrollState(ctx.state, node.id);
  const maxY = el.scrollHeight - el.clientHeight;
  if (maxY <= 0) return;
  const pos = Math.max(0, el.scrollTop);
  if (node.on_near_start) {
    if (pos <= BOUNDARY_TRIGGER_PX && !state.nearStartFired) {
      state.nearStartFired = true;
      void ctx.dispatch(targetRequest(node.on_near_start, node.id));
    } else if (pos > BOUNDARY_REARM_PX) {
      state.nearStartFired = false;
    }
  }
  if (node.on_near_end) {
    if (pos + BOUNDARY_TRIGGER_PX >= maxY && !state.nearEndFired) {
      state.nearEndFired = true;
      void ctx.dispatch(targetRequest(node.on_near_end, node.id));
    } else if (pos + BOUNDARY_REARM_PX < maxY) {
      state.nearEndFired = false;
    }
  }
}

/**
 * @param {ScrollNode} node
 * @param {RenderCtx} ctx
 * @returns {VElement}
 */
function renderScroll(node, ctx) {
  const style = node.style ?? {};
  const mode = node.mode ?? "standard";
  const virtual = mode !== "standard";
  const tail = mode === "virtualized_tail";
  const state = scrollState(ctx.state, node.id);
  state.tail = tail;
  const children = node.children ?? [];
  if (state.count !== children.length) {
    state.count = children.length;
    state.nearStartFired = false;
    state.nearEndFired = false;
  }
  const styled = boxStyle(style, { clipWhenSized: false });
  const autoHeight = !style.flex_grow && !style.height && !style.full_height;
  styled.style["padding-bottom"] = px(autoHeight ? style.padding_y ?? 10 : Math.max(style.padding_y ?? 0, 20));
  if (virtual && (style.gap === null || style.gap === undefined)) styled.style.gap = px(12);
  /** @type {VChild[]} */
  let rendered;
  const centered = children.length === 1 && isBox(children[0]) && children[0].style?.center_x ? children[0] : null;
  if (virtual && centered) {
    ctx.layout.roles.set(centered, "rows");
    rendered = [renderNode(centered, ctx)];
  } else if (virtual) {
    if (children.length > 150) styled.classes.push("n-rows-cv");
    rendered = children.map((child) => memo(nodeKey(child), [child, ctx.version], () => /** @type {VElement} */ (renderNode(child, ctx))));
  } else {
    rendered = renderChildren(children, ctx);
  }
  const follow = (/** @type {Element} */ el) => {
    if (tail && scrollState(ctx.state, node.id).pinned) el.scrollTop = el.scrollHeight;
  };
  return h(
    "div",
    {
      class: cx("n-box", "n-scroll", "n-scrollbar", ...styled.classes, tail && "n-scroll-tail"),
      style: styled.style,
      ...styled.attrs,
      on: {
        scroll: (/** @type {Event} */ event) => {
          const el = /** @type {Element} */ (event.currentTarget);
          scrollState(ctx.state, node.id).pinned = el.scrollHeight - el.scrollTop - el.clientHeight <= PIN_TOLERANCE_PX;
          checkBoundaries(node, el, ctx);
        },
      },
      hooks: {
        create: (el) => {
          follow(el);
          el.addEventListener("load", () => follow(el), true);
          checkBoundaries(node, el, ctx);
        },
        update: (el) => {
          follow(el);
          checkBoundaries(node, el, ctx);
        },
      },
    },
    rendered,
  );
}

/**
 * @param {OverlayNode} node
 * @param {RenderCtx} ctx
 * @returns {VElement}
 */
function renderOverlay(node, ctx) {
  const dismiss = node.dismiss ? targetRequest(node.dismiss, node.id) : null;
  if (dismiss) ctx.overlays.push(dismiss);
  return h(
    "div",
    {
      class: cx("n-overlay", "n-scrollbar", node.dim_backdrop && "is-dim"),
      on: {
        click: (/** @type {MouseEvent} */ event) => {
          if (event.target === event.currentTarget && dismiss) void ctx.dispatch(dismiss);
        },
        keydown: (/** @type {KeyboardEvent} */ event) => {
          if (event.key === "Tab") trapFocus(/** @type {Element} */ (event.currentTarget), event);
        },
      },
      hooks: {
        create: (el) => {
          if (!el.contains(document.activeElement)) {
            const first = el.querySelector(FOCUSABLE);
            if (first instanceof HTMLElement) first.focus({ preventScroll: true });
          }
        },
      },
    },
    h("div", { class: "n-overlay-content", role: "dialog", "aria-modal": "true" }, renderChildren(node.children, ctx)),
  );
}

export const FOCUSABLE = 'button:not([disabled]), [href], input:not([disabled]), textarea:not([disabled]), select:not([disabled]), [tabindex]:not([tabindex="-1"])';

/**
 * @param {Element} container
 * @param {KeyboardEvent} event
 */
export function trapFocus(container, event) {
  const items = Array.from(container.querySelectorAll(FOCUSABLE)).filter((el) => el instanceof HTMLElement && el.offsetParent !== null);
  if (items.length === 0) return;
  const first = /** @type {HTMLElement} */ (items[0]);
  const last = /** @type {HTMLElement} */ (items[items.length - 1]);
  if (event.shiftKey && document.activeElement === first) {
    event.preventDefault();
    last.focus();
  } else if (!event.shiftKey && document.activeElement === last) {
    event.preventDefault();
    first.focus();
  }
}

/**
 * @param {SplitPaneNode} node
 * @param {RenderCtx} ctx
 * @returns {VElement}
 */
function renderSplitPane(node, ctx) {
  const axis = node.axis ?? "vertical";
  const ratio = ctx.state.splits.get(node.id) ?? initialSplitRatio(node.initial_ratio_pct);
  const stacked = axis === "horizontal" && ctx.viewport.width < SPLIT_BREAKPOINT;
  const horizontal = axis === "horizontal" && !stacked;
  /** @param {PointerEvent} event */
  const move = (event) => {
    const handle = /** @type {HTMLElement} */ (event.currentTarget);
    if (!handle.hasPointerCapture(event.pointerId)) return;
    const container = handle.parentElement;
    const first = handle.previousElementSibling;
    if (!container || !(first instanceof HTMLElement)) return;
    const rect = container.getBoundingClientRect();
    const next = horizontal
      ? clampSplitRatio(event.clientX - rect.left, rect.width, node.min_first_px ?? 0, node.min_second_px ?? 0)
      : clampSplitRatio(event.clientY - rect.top, rect.height, node.min_first_px ?? 0, node.min_second_px ?? 0);
    if (next === null) return;
    ctx.state.splits.set(node.id, next);
    first.style.setProperty("flex-basis", `${next * 100}%`);
  };
  return h(
    "div",
    { class: cx("n-split", horizontal ? "n-split-h" : "n-split-v", stacked && "n-split-stacked") },
    [
      h("div", { class: "n-split-pane n-split-first", style: { "flex-basis": stacked ? undefined : `${ratio * 100}%` } }, renderNode(node.first, ctx)),
      h(
        "div",
        {
          class: "n-split-handle",
          role: "separator",
          "aria-orientation": horizontal ? "vertical" : "horizontal",
          on: stacked
            ? {}
            : {
                pointerdown: (/** @type {PointerEvent} */ event) => {
                  event.preventDefault();
                  /** @type {HTMLElement} */ (event.currentTarget).setPointerCapture(event.pointerId);
                },
                pointermove: move,
                pointerup: (/** @type {PointerEvent} */ event) => {
                  /** @type {HTMLElement} */ (event.currentTarget).releasePointerCapture(event.pointerId);
                  ctx.requestRender();
                },
              },
        },
        h("div", { class: "n-split-line" }),
      ),
      h("div", { class: "n-split-pane n-split-second" }, renderNode(node.second, ctx)),
    ],
  );
}

/**
 * @param {UiNode} node
 * @param {RenderCtx} ctx
 * @returns {VElement}
 */
export function renderLayoutNode(node, ctx) {
  switch (node.type) {
    case "box":
      return renderBox(node, ctx);
    case "clickable":
      return renderClickable(node, ctx);
    case "scroll":
      return renderScroll(node, ctx);
    case "overlay":
      return renderOverlay(node, ctx);
    case "split_pane":
      return renderSplitPane(node, ctx);
    case "spacer":
      return h("div", { class: "n-spacer" });
    case "column":
      return h("div", { class: "n-column", style: { gap: px(node.gap ?? 0) } }, renderChildren(node.children, ctx));
    case "row":
      return h("div", { class: "n-row", style: { gap: px(node.gap ?? 0) } }, renderChildren(node.children, ctx));
    case "grid": {
      const columns = effectiveGridColumns(node.columns, ctx.viewport.width);
      return h(
        "div",
        { class: "n-grid", style: { gap: px(node.gap ?? 0), "grid-template-columns": columns === 1 ? "minmax(0, 1fr)" : `repeat(${columns}, minmax(0, 1fr))` } },
        (node.children ?? []).map((child) => h("div", { class: "n-grid-cell" }, renderNode(child, ctx))),
      );
    }
    case "card": {
      const colors = toneCard(node.tone);
      const title = node.title?.trim();
      return h("div", { class: "n-card", style: { background: colors.bg, "border-color": colors.border } }, [
        title ? h("div", { class: "n-card-title", style: { color: colors.title } }, title) : null,
        renderChildren(node.children, ctx),
      ]);
    }
    case "divider":
      return h("hr", { class: "n-divider" });
    default:
      return h("div", { hidden: true });
  }
}
