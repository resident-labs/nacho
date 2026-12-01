/**
 * @typedef {(event: any) => void} Handler
 *
 * @typedef {{
 *   create?: (el: any) => void,
 *   prepatch?: (el: any) => void,
 *   update?: (el: any) => void,
 *   remove?: (el: any) => void,
 * }} Hooks
 *
 * @typedef {{
 *   key?: string | number,
 *   class?: string,
 *   style?: Record<string, string | number | null | undefined>,
 *   on?: Record<string, Handler | undefined>,
 *   hooks?: Hooks,
 *   [attr: string]: unknown,
 * }} Props
 *
 * @typedef {{
 *   kind: "el",
 *   tag: string,
 *   ns: string | null,
 *   key: string | number | undefined,
 *   cls: string,
 *   style: Record<string, string>,
 *   attrs: Record<string, string>,
 *   on: Record<string, Handler>,
 *   hooks: Hooks | undefined,
 *   children: VChild[],
 * }} VElement
 *
 * @typedef {{
 *   kind: "memo",
 *   key: string | number | undefined,
 *   deps: unknown[],
 *   render: () => VNode,
 *   resolved?: VNode,
 * }} VMemo
 *
 * @typedef {VElement | VMemo} VNode
 * @typedef {VNode | string} VChild
 * @typedef {VChild | null | undefined | false} VSlot
 * @typedef {VSlot | Array<VSlot | Array<VSlot | VSlot[]>>} VChildren
 */

export const SVG_NS = "http://www.w3.org/2000/svg";

const RESERVED = new Set(["key", "class", "style", "on", "hooks"]);

/**
 * @param {VChildren} input
 * @param {VChild[]} out
 */
function flatten(input, out) {
  if (input === null || input === undefined || input === false) return;
  if (Array.isArray(input)) {
    for (const item of input) flatten(/** @type {VChildren} */ (item), out);
    return;
  }
  out.push(input);
}

/**
 * @param {string} tag
 * @param {Props | null} props
 * @param {VChildren} [children]
 * @param {string | null} [ns]
 * @returns {VElement}
 */
export function h(tag, props, children, ns = null) {
  /** @type {Record<string, string>} */
  const style = {};
  /** @type {Record<string, string>} */
  const attrs = {};
  /** @type {Record<string, Handler>} */
  const on = {};
  const p = props ?? {};
  for (const [name, value] of Object.entries(p.style ?? {})) {
    if (value !== null && value !== undefined && value !== "") style[name] = String(value);
  }
  for (const [name, handler] of Object.entries(p.on ?? {})) {
    if (handler) on[name] = handler;
  }
  for (const [name, value] of Object.entries(p)) {
    if (RESERVED.has(name) || value === null || value === undefined || value === false) continue;
    attrs[name] = value === true ? "" : String(value);
  }
  /** @type {VChild[]} */
  const flat = [];
  flatten(children, flat);
  return {
    kind: "el",
    tag,
    ns,
    key: p.key,
    cls: p.class ?? "",
    style,
    attrs,
    on,
    hooks: p.hooks,
    children: flat,
  };
}

/**
 * @param {string} tag
 * @param {Props | null} props
 * @param {VChildren} [children]
 * @returns {VElement}
 */
export function s(tag, props, children) {
  return h(tag, props, children, SVG_NS);
}

/**
 * @param {string | number | undefined} key
 * @param {unknown[]} deps
 * @param {() => VNode} render
 * @returns {VMemo}
 */
export function memo(key, deps, render) {
  return { kind: "memo", key, deps, render };
}

/**
 * @param {...(string | false | null | undefined)} names
 * @returns {string}
 */
export function cx(...names) {
  return names.filter(Boolean).join(" ");
}

/**
 * @param {number | null | undefined} value
 * @returns {string | undefined}
 */
export function px(value) {
  return value === null || value === undefined ? undefined : `${value}px`;
}

/**
 * @param {VChild | undefined} node
 * @returns {string[]}
 */
export function textContent(node) {
  if (node === undefined) return [];
  if (typeof node === "string") return [node];
  if (node.kind === "memo") return textContent(node.resolved ?? node.render());
  return node.children.flatMap((child) => textContent(child));
}
