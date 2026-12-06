import { SVG_NS, h } from "./h.js";
import { renderLayoutNode } from "./layout.js";
import { renderContentNode } from "./content.js";
import { renderControlNode } from "./controls.js";
import { renderDropdown } from "./dropdown.js";
import { renderComposer } from "./composer.js";
import { renderFilePreview } from "./file-preview.js";

/**
 * @typedef {import("./h.js").VNode} VNode
 * @typedef {import("./h.js").VChild} VChild
 * @typedef {import("./h.js").VElement} VElement
 * @typedef {import("./h.js").VMemo} VMemo
 * @typedef {import("./h.js").Handler} Handler
 * @typedef {import("../types.js").UiNode} UiNode
 * @typedef {import("../types.js").UiActionReq} UiActionReq
 * @typedef {import("../types.js").DropdownNode} DropdownNode
 * @typedef {import("../types.js").AttachmentRef} AttachmentRef
 * @typedef {import("../state.js").ClientState} ClientState
 * @typedef {import("../state.js").LightboxEntry} LightboxEntry
 * @typedef {import("../mobile.js").Viewport} Viewport
 *
 * @typedef {import("./layout.js").LayoutPlan} LayoutPlan
 *
 * @typedef {{
 *   state: ClientState,
 *   viewport: Viewport,
 *   layout: LayoutPlan,
 *   overlays: UiActionReq[],
 *   version: number,
 *   inDrawer: boolean,
 *   portalDropdown: DropdownNode | null,
 *   dispatch: (req: UiActionReq) => Promise<void>,
 *   fetchFile: (path: string, init?: RequestInit) => Promise<Response>,
 *   uploadFile: (file: File, scopeId: string) => Promise<AttachmentRef>,
 *   assetUrl: (path: string) => string,
 *   requestRender: () => void,
 *   copyText: (text: string) => void,
 *   openLightbox: (entries: LightboxEntry[], index: number) => void,
 *   closeDrawers: () => void,
 *   armTailFollow: () => void,
 *   toast: (message: string, tone?: "default" | "danger") => void,
 * }} RenderCtx
 */

/** @type {WeakMap<Node, VChild>} */
const vnodes = new WeakMap();
/** @type {WeakMap<EventTarget, Record<string, Handler>>} */
const handlers = new WeakMap();

/** @type {{ cls: string, style: Record<string, string>, attrs: Record<string, string>, on: Record<string, Handler> }} */
const EMPTY = { cls: "", style: {}, attrs: {}, on: {} };

/** @param {Event} event */
function delegate(event) {
  const target = event.currentTarget;
  const handler = target ? handlers.get(target)?.[event.type] : undefined;
  if (handler) handler(event);
}

/**
 * @param {unknown} a
 * @param {unknown} b
 * @returns {boolean}
 */
export function deepEqual(a, b) {
  if (a === b) return true;
  if (typeof a !== "object" || typeof b !== "object" || a === null || b === null) return false;
  if (Array.isArray(a)) {
    if (!Array.isArray(b) || a.length !== b.length) return false;
    for (let i = 0; i < a.length; i += 1) if (!deepEqual(a[i], b[i])) return false;
    return true;
  }
  if (Array.isArray(b)) return false;
  const ra = /** @type {Record<string, unknown>} */ (a);
  const rb = /** @type {Record<string, unknown>} */ (b);
  const keys = Object.keys(ra);
  if (keys.length !== Object.keys(rb).length) return false;
  for (const key of keys) if (!deepEqual(ra[key], rb[key])) return false;
  return true;
}

/**
 * @param {VChild | undefined} v
 * @returns {string | number | undefined}
 */
function keyOf(v) {
  return v === undefined || typeof v === "string" ? undefined : v.key;
}

/**
 * @param {VChild | undefined} a
 * @param {VChild} b
 * @returns {boolean}
 */
function sameType(a, b) {
  if (a === undefined) return false;
  if (typeof a === "string" || typeof b === "string") return typeof a === typeof b;
  if (a.kind !== b.kind) return false;
  if (a.kind === "memo" || b.kind === "memo") return a.key === b.key;
  return a.tag === b.tag && a.ns === b.ns;
}

/**
 * @param {Element} el
 * @param {{ cls: string, style: Record<string, string>, attrs: Record<string, string>, on: Record<string, Handler> }} prev
 * @param {VElement} next
 */
function applyProps(el, prev, next) {
  if (prev.cls !== next.cls) {
    if (next.cls === "") el.removeAttribute("class");
    else el.setAttribute("class", next.cls);
  }
  const style = /** @type {HTMLElement} */ (el).style;
  for (const name of Object.keys(prev.style)) {
    if (!(name in next.style)) style.removeProperty(name);
  }
  for (const [name, value] of Object.entries(next.style)) {
    if (prev.style[name] !== value) style.setProperty(name, value);
  }
  for (const name of Object.keys(prev.attrs)) {
    if (!(name in next.attrs)) el.removeAttribute(name);
  }
  for (const [name, value] of Object.entries(next.attrs)) {
    if (prev.attrs[name] !== value) el.setAttribute(name, value);
  }
  const existing = handlers.get(el);
  for (const name of Object.keys(next.on)) {
    if (!existing || !(name in existing)) el.addEventListener(name, delegate);
  }
  if (existing) {
    for (const name of Object.keys(existing)) {
      if (!(name in next.on)) el.removeEventListener(name, delegate);
    }
  }
  handlers.set(el, next.on);
}

/**
 * @param {VMemo} memo
 * @returns {VElement}
 */
function resolveMemo(memo) {
  let resolved = memo.resolved ?? memo.render();
  while (resolved.kind === "memo") resolved = resolved.resolved ?? resolved.render();
  memo.resolved = resolved;
  return resolved;
}

/**
 * @param {VChild} v
 * @param {string | null} ns
 * @param {[Element, VElement][]} created
 * @returns {Node}
 */
function mount(v, ns, created) {
  if (typeof v === "string") {
    const text = document.createTextNode(v);
    vnodes.set(text, v);
    return text;
  }
  if (v.kind === "memo") {
    const node = mount(resolveMemo(v), ns, created);
    vnodes.set(node, v);
    return node;
  }
  const elementNs = v.ns ?? (v.tag === "svg" ? SVG_NS : ns);
  const el = elementNs ? document.createElementNS(elementNs, v.tag) : document.createElement(v.tag);
  applyProps(el, EMPTY, v);
  const childNs = elementNs === SVG_NS && v.tag !== "foreignObject" ? SVG_NS : null;
  for (const child of v.children) el.appendChild(mount(child, childNs, created));
  vnodes.set(el, v);
  if (v.hooks?.create) created.push([el, v]);
  return el;
}

/**
 * @param {Element} el
 * @param {VElement} prev
 * @param {VElement} next
 * @param {[Element, VElement][]} created
 */
function patchElement(el, prev, next, created) {
  next.hooks?.prepatch?.(el);
  applyProps(el, prev, next);
  const childNs = (next.ns ?? (next.tag === "svg" ? SVG_NS : null)) === SVG_NS && next.tag !== "foreignObject" ? SVG_NS : null;
  reconcile(el, next.children, childNs, created);
  next.hooks?.update?.(el);
}

/**
 * @param {Node} node
 * @param {VChild} next
 * @param {string | null} ns
 * @param {[Element, VElement][]} created
 * @returns {Node}
 */
function patchNode(node, next, ns, created) {
  const prev = vnodes.get(node);
  if (typeof next === "string") {
    const text = /** @type {Text} */ (node);
    if (text.data !== next) text.data = next;
    vnodes.set(node, next);
    return node;
  }
  if (prev === undefined || typeof prev === "string") return mount(next, ns, created);
  const prevResolved = prev.kind === "memo" ? resolveMemo(prev) : prev;
  if (next.kind === "memo") {
    if (prev.kind === "memo" && deepEqual(prev.deps, next.deps)) {
      next.resolved = prevResolved;
      vnodes.set(node, next);
      return node;
    }
    const nextResolved = resolveMemo(next);
    if (!sameType(prevResolved, nextResolved)) return mount(next, ns, created);
    patchElement(/** @type {Element} */ (node), prevResolved, nextResolved, created);
    vnodes.set(node, next);
    return node;
  }
  patchElement(/** @type {Element} */ (node), prevResolved, next, created);
  vnodes.set(node, next);
  return node;
}

/** @param {Node} node */
function unmount(node) {
  for (const child of Array.from(node.childNodes)) unmount(child);
  const v = vnodes.get(node);
  if (!v || typeof v === "string") return;
  const resolved = v.kind === "memo" ? v.resolved : v;
  if (resolved && resolved.kind === "el") resolved.hooks?.remove?.(node);
}

/**
 * @param {Element} parent
 * @param {VChild[]} children
 * @param {string | null} ns
 * @param {[Element, VElement][]} created
 */
function reconcile(parent, children, ns, created) {
  /** @type {Map<string | number, Node[]>} */
  const keyed = new Map();
  /** @type {Node[]} */
  const unkeyed = [];
  for (const node of Array.from(parent.childNodes)) {
    const v = vnodes.get(node);
    if (v === undefined) {
      parent.removeChild(node);
      continue;
    }
    const key = keyOf(v);
    if (key === undefined) unkeyed.push(node);
    else {
      const list = keyed.get(key);
      if (list) list.push(node);
      else keyed.set(key, [node]);
    }
  }
  let cursor = 0;
  for (let index = 0; index < children.length; index += 1) {
    const next = children[index];
    const key = keyOf(next);
    /** @type {Node | undefined} */
    let node;
    if (key !== undefined) node = keyed.get(key)?.shift();
    else {
      node = unkeyed[cursor];
      cursor += 1;
    }
    const prev = node ? vnodes.get(node) : undefined;
    const placed = node && sameType(prev, next) ? patchNode(node, next, ns, created) : mount(next, ns, created);
    const ref = parent.childNodes[index] ?? null;
    if (ref !== placed) parent.insertBefore(placed, ref);
  }
  while (parent.childNodes.length > children.length) {
    const last = parent.lastChild;
    if (!last) break;
    unmount(last);
    parent.removeChild(last);
  }
}

/**
 * @param {Element} container
 * @param {VChild[]} children
 */
export function patchChildren(container, children) {
  /** @type {[Element, VElement][]} */
  const created = [];
  reconcile(container, children, null, created);
  for (const [el, v] of created) v.hooks?.create?.(el);
}

/**
 * @param {UiNode} node
 * @returns {string | undefined}
 */
export function nodeKey(node) {
  switch (node.type) {
    case "text_input":
    case "composer":
      return `${node.type}:${node.field_id}`;
    case "clickable":
    case "scroll":
    case "overlay":
    case "split_pane":
    case "dropdown":
    case "selectable_text":
    case "markdown":
    case "image":
    case "action_button":
    case "list_item":
    case "toggle_switch":
    case "collapsible":
    case "image_gallery":
    case "file_preview":
      return `${node.type}:${node.id}`;
    default:
      return undefined;
  }
}

/**
 * @param {UiNode} node
 * @param {RenderCtx} ctx
 * @returns {VChild}
 */
export function renderNode(node, ctx) {
  const key = nodeKey(node);
  const out = renderVariant(node, ctx);
  if (typeof out !== "string" && key !== undefined && out.key === undefined) out.key = key;
  return out;
}

/**
 * @param {UiNode} node
 * @param {RenderCtx} ctx
 * @returns {VNode}
 */
function renderVariant(node, ctx) {
  switch (node.type) {
    case "box":
    case "clickable":
    case "scroll":
    case "overlay":
    case "split_pane":
    case "spacer":
    case "column":
    case "row":
    case "grid":
    case "card":
    case "divider":
      return renderLayoutNode(node, ctx);
    case "text":
    case "selectable_text":
    case "rich_text":
    case "markdown":
    case "icon":
    case "image":
    case "avatar":
    case "status_dot":
    case "badge":
    case "code":
    case "diff_view":
    case "key_value":
    case "progress":
    case "spinner":
    case "image_gallery":
      return renderContentNode(node, ctx);
    case "dropdown":
      return renderDropdown(node, ctx);
    case "composer":
      return renderComposer(node, ctx);
    case "file_preview":
      return renderFilePreview(node, ctx);
    case "button":
    case "action_button":
    case "list_item":
    case "toggle_switch":
    case "collapsible":
    case "text_input":
    case "window_controls":
      return renderControlNode(node, ctx);
    default:
      return h("div", { class: "n-unknown", hidden: true });
  }
}

/**
 * @param {UiNode[] | undefined} nodes
 * @param {RenderCtx} ctx
 * @returns {VChild[]}
 */
export function renderChildren(nodes, ctx) {
  return (nodes ?? []).map((node) => renderNode(node, ctx));
}
