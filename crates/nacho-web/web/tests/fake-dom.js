class FakeEventTarget {
  constructor() {
    this.listeners = new Map();
  }

  addEventListener(type, fn) {
    if (!this.listeners.has(type)) this.listeners.set(type, new Set());
    this.listeners.get(type).add(fn);
  }

  removeEventListener(type, fn) {
    this.listeners.get(type)?.delete(fn);
  }

  dispatchEvent(event) {
    event.target ??= this;
    let node = this;
    while (node) {
      event.currentTarget = node;
      for (const fn of node.listeners?.get(event.type) ?? []) fn(event);
      if (!event.bubbles || event.stopped) break;
      node = node.parentNode;
    }
    return !event.defaultPrevented;
  }
}

export class FakeEvent {
  constructor(type, init = {}) {
    this.type = type;
    this.bubbles = init.bubbles ?? false;
    this.defaultPrevented = false;
    this.stopped = false;
    Object.assign(this, init);
  }

  preventDefault() {
    this.defaultPrevented = true;
  }

  stopPropagation() {
    this.stopped = true;
  }
}

class FakeNode extends FakeEventTarget {
  constructor(doc) {
    super();
    this.ownerDocument = doc;
    this.parentNode = null;
    this.childNodes = [];
  }

  get lastChild() {
    return this.childNodes[this.childNodes.length - 1] ?? null;
  }

  get firstChild() {
    return this.childNodes[0] ?? null;
  }

  get parentElement() {
    return this.parentNode instanceof FakeElement ? this.parentNode : null;
  }

  appendChild(child) {
    return this.insertBefore(child, null);
  }

  insertBefore(child, ref) {
    child.parentNode?.removeChild(child);
    const index = ref === null ? this.childNodes.length : this.childNodes.indexOf(ref);
    if (index < 0) throw new Error("insertBefore: ref is not a child");
    this.childNodes.splice(index, 0, child);
    child.parentNode = this;
    return child;
  }

  removeChild(child) {
    const index = this.childNodes.indexOf(child);
    if (index < 0) throw new Error("removeChild: not a child");
    this.childNodes.splice(index, 1);
    child.parentNode = null;
    return child;
  }

  replaceChildren(...nodes) {
    for (const child of [...this.childNodes]) this.removeChild(child);
    for (const node of nodes) this.appendChild(node);
  }

  remove() {
    this.parentNode?.removeChild(this);
  }

  contains(other) {
    for (let node = other; node; node = node.parentNode) if (node === this) return true;
    return false;
  }

  get textContent() {
    return this.childNodes.map((child) => child.textContent).join("");
  }

  set textContent(value) {
    this.replaceChildren();
    if (value) this.appendChild(this.ownerDocument.createTextNode(String(value)));
  }
}

class FakeText extends FakeNode {
  constructor(doc, data) {
    super(doc);
    this.data = data;
    this.nodeType = 3;
  }

  get textContent() {
    return this.data;
  }
}

class FakeStyle {
  constructor() {
    this.props = new Map();
  }

  setProperty(name, value) {
    this.props.set(name, String(value));
  }

  removeProperty(name) {
    this.props.delete(name);
  }

  getPropertyValue(name) {
    return this.props.get(name) ?? "";
  }

  set position(v) {
    this.props.set("position", v);
  }

  set opacity(v) {
    this.props.set("opacity", v);
  }

  set height(v) {
    this.props.set("height", v);
  }

  get height() {
    return this.props.get("height") ?? "";
  }
}

class FakeClassList {
  constructor(el) {
    this.el = el;
  }

  #get() {
    return (this.el.getAttribute("class") ?? "").split(/\s+/).filter(Boolean);
  }

  contains(name) {
    return this.#get().includes(name);
  }

  add(...names) {
    const set = new Set(this.#get());
    for (const name of names) set.add(name);
    this.el.setAttribute("class", [...set].join(" "));
  }

  remove(...names) {
    this.el.setAttribute("class", this.#get().filter((name) => !names.includes(name)).join(" "));
  }

  toggle(name, force) {
    const on = force ?? !this.contains(name);
    if (on) this.add(name);
    else this.remove(name);
    return on;
  }
}

function parseCompound(text) {
  const clean = text.replace(/:not\([^)]*\)/g, "");
  const tag = /^[a-z][a-z0-9-]*/i.exec(clean)?.[0]?.toLowerCase() ?? null;
  const classes = [...clean.matchAll(/\.([\w-]+)/g)].map((m) => m[1]);
  const attrs = [...clean.matchAll(/\[([\w-]+)(?:="([^"]*)")?\]/g)].map((m) => [m[1], m[2]]);
  return { tag, classes, attrs };
}

function parseSelector(selector) {
  return selector.split(",").map((part) => part.trim().split(/\s+/).map(parseCompound));
}

function matchesCompound(el, { tag, classes, attrs }) {
  return (
    (tag === null || el.tagName.toLowerCase() === tag) &&
    classes.every((name) => el.classList.contains(name)) &&
    attrs.every(([name, value]) => (value === undefined ? el.hasAttribute(name) : el.getAttribute(name) === value))
  );
}

function matches(el, parsed) {
  return parsed.some((chain) => {
    if (!matchesCompound(el, chain[chain.length - 1])) return false;
    let index = chain.length - 2;
    for (let node = el.parentNode; node instanceof FakeElement && index >= 0; node = node.parentNode) {
      if (matchesCompound(node, chain[index])) index -= 1;
    }
    return index < 0;
  });
}

export class FakeElement extends FakeNode {
  constructor(doc, tag, ns = null) {
    super(doc);
    this.tagName = tag.toUpperCase();
    this.localName = tag;
    this.namespaceURI = ns;
    this.nodeType = 1;
    this.attributes = new Map();
    this.style = new FakeStyle();
    this.classList = new FakeClassList(this);
    this.dataset = {};
    this.value = "";
    this.checked = false;
    this.scrollTop = 0;
    this.scrollLeft = 0;
    this.scrollHeight = 0;
    this.scrollWidth = 0;
    this.clientHeight = 0;
    this.clientWidth = 0;
    this.offsetHeight = 0;
    this.offsetWidth = 0;
    this.selectionStart = 0;
    this.selectionEnd = 0;
    this.files = [];
  }

  get className() {
    return this.getAttribute("class") ?? "";
  }

  set className(value) {
    this.setAttribute("class", value);
  }

  get hidden() {
    return this.hasAttribute("hidden");
  }

  set hidden(value) {
    if (value) this.setAttribute("hidden", "");
    else this.removeAttribute("hidden");
  }

  get children() {
    return this.childNodes.filter((child) => child instanceof FakeElement);
  }

  setAttribute(name, value) {
    this.attributes.set(name, String(value));
  }

  getAttribute(name) {
    return this.attributes.get(name) ?? null;
  }

  hasAttribute(name) {
    return this.attributes.has(name);
  }

  removeAttribute(name) {
    this.attributes.delete(name);
  }

  querySelectorAll(selector) {
    const parsed = parseSelector(selector);
    const out = [];
    const walk = (node) => {
      for (const child of node.children) {
        if (matches(child, parsed)) out.push(child);
        walk(child);
      }
    };
    walk(this);
    return out;
  }

  querySelector(selector) {
    return this.querySelectorAll(selector)[0] ?? null;
  }

  closest(selector) {
    const parsed = parseSelector(selector);
    for (let node = this; node instanceof FakeElement; node = node.parentNode) if (matches(node, parsed)) return node;
    return null;
  }

  getBoundingClientRect() {
    return { x: 0, y: 0, top: 0, left: 0, right: 0, bottom: 0, width: 0, height: 0 };
  }

  focus() {
    this.ownerDocument.activeElement = this;
  }

  blur() {
    if (this.ownerDocument.activeElement === this) this.ownerDocument.activeElement = this.ownerDocument.body;
  }

  click() {
    this.dispatchEvent(new FakeEvent("click", { bubbles: true }));
  }

  select() {}

  setSelectionRange(start, end) {
    this.selectionStart = start;
    this.selectionEnd = end;
  }

  scrollIntoView() {}

  scrollTo(options) {
    if (typeof options === "object" && options.top !== undefined) this.scrollTop = options.top;
  }

  setPointerCapture() {}

  releasePointerCapture() {}

  hasPointerCapture() {
    return false;
  }
}

class FakeDocument extends FakeNode {
  constructor() {
    super(null);
    this.ownerDocument = this;
    this.documentElement = new FakeElement(this, "html");
    this.head = new FakeElement(this, "head");
    this.body = new FakeElement(this, "body");
    this.documentElement.appendChild(this.head);
    this.documentElement.appendChild(this.body);
    this.appendChild(this.documentElement);
    this.activeElement = this.body;
    this.visibilityState = "visible";
  }

  createElement(tag) {
    return new FakeElement(this, tag);
  }

  createElementNS(ns, tag) {
    return new FakeElement(this, tag, ns);
  }

  createTextNode(data) {
    return new FakeText(this, data);
  }

  getElementById(id) {
    return this.documentElement.querySelector(`[id="${id}"]`);
  }

  querySelector(selector) {
    return this.documentElement.querySelector(selector);
  }

  querySelectorAll(selector) {
    return this.documentElement.querySelectorAll(selector);
  }

  execCommand() {
    return true;
  }
}

/**
 * Installs a minimal DOM on globalThis and returns a window-like object with
 * a manual animation-frame queue.
 * @param {{ width?: number, height?: number }} [options]
 */
export function installFakeDom(options = {}) {
  const doc = new FakeDocument();
  const frames = [];
  const win = new FakeEventTarget();
  Object.assign(win, {
    document: doc,
    innerWidth: options.width ?? 1280,
    innerHeight: options.height ?? 800,
    visualViewport: null,
    isSecureContext: false,
    navigator: { platform: "Linux", userAgent: "node" },
    location: { href: "http://127.0.0.1:7420/" },
    matchMedia: (query) => ({ matches: false, media: query, addEventListener() {}, removeEventListener() {} }),
    requestAnimationFrame: (fn) => {
      frames.push(fn);
      return frames.length;
    },
    cancelAnimationFrame: () => {},
    setTimeout: (fn, ms) => setTimeout(fn, ms),
    clearTimeout: (id) => clearTimeout(id),
    flushFrames: () => {
      let guard = 0;
      while (frames.length > 0 && guard < 50) {
        guard += 1;
        for (const fn of frames.splice(0)) fn(performance.now());
      }
    },
  });
  globalThis.window = /** @type {any} */ (win);
  globalThis.document = /** @type {any} */ (doc);
  globalThis.Node = /** @type {any} */ (FakeNode);
  globalThis.Element = /** @type {any} */ (FakeElement);
  globalThis.HTMLElement = /** @type {any} */ (FakeElement);
  globalThis.HTMLInputElement = /** @type {any} */ (FakeElement);
  globalThis.HTMLTextAreaElement = /** @type {any} */ (FakeElement);
  globalThis.Text = /** @type {any} */ (FakeText);
  globalThis.Event = /** @type {any} */ (FakeEvent);
  globalThis.CSS = /** @type {any} */ ({ escape: (value) => String(value).replace(/[^\w-]/g, (ch) => `\\${ch}`) });
  globalThis.ResizeObserver ??= /** @type {any} */ (class { observe() {} unobserve() {} disconnect() {} });
  return { win, doc };
}
