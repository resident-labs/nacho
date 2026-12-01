import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

import { FakeEvent, installFakeDom } from "./fake-dom.js";
import { h, memo } from "../render/h.js";
import { patchChildren } from "../render/index.js";
import { boot } from "../app.js";

const fixture = JSON.parse(readFileSync(new URL("./fixtures/snapshot.json", import.meta.url), "utf8"));

/** @param {any} node @param {Set<string>} out */
function collectTypes(node, out) {
  if (!node || typeof node !== "object") return out;
  if (Array.isArray(node)) {
    for (const item of node) collectTypes(item, out);
    return out;
  }
  if (typeof node.type === "string") out.add(node.type);
  for (const value of Object.values(node)) collectTypes(value, out);
  return out;
}

const VARIANTS = [
  "box", "clickable", "scroll", "overlay", "split_pane", "spacer", "column", "row", "grid", "spinner",
  "dropdown", "card", "text", "selectable_text", "rich_text", "markdown", "icon", "image", "avatar",
  "status_dot", "code", "diff_view", "badge", "button", "action_button", "list_item", "toggle_switch",
  "collapsible", "text_input", "composer", "image_gallery", "key_value", "progress", "window_controls", "divider",
];

test("fixture covers every UiNode variant", () => {
  const types = collectTypes(fixture.root, new Set());
  for (const variant of VARIANTS) assert.ok(types.has(variant), `fixture is missing ${variant}`);
  assert.equal(VARIANTS.length, 35);
});

test("keyed patching keeps element identity across reorders and text updates", () => {
  const { doc } = installFakeDom();
  const root = doc.createElement("div");
  patchChildren(root, [h("ul", null, [h("li", { key: "a" }, "A"), h("li", { key: "b" }, "B"), h("li", { key: "c" }, "C")])]);
  const list = root.childNodes[0];
  const [a, b, c] = list.childNodes;
  patchChildren(root, [h("ul", { class: "x" }, [h("li", { key: "c" }, "C2"), h("li", { key: "a" }, "A")])]);
  assert.equal(root.childNodes[0], list);
  assert.equal(list.getAttribute("class"), "x");
  assert.deepEqual(list.childNodes, [c, a]);
  assert.equal(c.textContent, "C2");
  assert.equal(b.parentNode, null);
});

test("patching preserves focused inputs and swaps event handlers without rebinding", () => {
  const { doc } = installFakeDom();
  const root = doc.createElement("div");
  let clicks = "";
  patchChildren(root, [h("input", { key: "i", type: "text" }), h("button", { on: { click: () => (clicks += "1") } }, "go")]);
  const input = root.childNodes[0];
  input.value = "typed";
  input.focus();
  const button = root.childNodes[1];
  button.click();
  patchChildren(root, [h("input", { key: "i", type: "text", placeholder: "p" }), h("button", { on: { click: () => (clicks += "2") } }, "go")]);
  assert.equal(root.childNodes[0], input);
  assert.equal(input.value, "typed");
  assert.equal(doc.activeElement, input);
  assert.equal(root.childNodes[1], button);
  button.click();
  assert.equal(clicks, "12");
  assert.equal(button.listeners.get("click").size, 1);
});

test("memo nodes skip re-rendering when deps are unchanged", () => {
  const { doc } = installFakeDom();
  const root = doc.createElement("div");
  let renders = 0;
  const view = (dep) => memo("m", [dep], () => {
    renders += 1;
    return h("p", null, String(dep.n));
  });
  patchChildren(root, [view({ n: 1 })]);
  const p = root.childNodes[0];
  patchChildren(root, [view({ n: 1 })]);
  assert.equal(renders, 1);
  patchChildren(root, [view({ n: 2 })]);
  assert.equal(renders, 2);
  assert.equal(root.childNodes[0], p);
  assert.equal(p.textContent, "2");
});

/**
 * @param {any} snapshot
 */
function fakeTransport(snapshot) {
  /** @type {any[]} */
  const actions = [];
  /** @type {{ onEvent?: () => void, onStatus?: (s: any) => void }} */
  const hooks = {};
  let fetches = 0;
  return {
    actions,
    hooks,
    get fetches() {
      return fetches;
    },
    fetchSnapshot: async () => {
      fetches += 1;
      return structuredClone(snapshot);
    },
    dispatchAction: async (req) => {
      actions.push(req);
      return { ok: true };
    },
    subscribe: (onEvent, onStatus) => {
      hooks.onEvent = onEvent;
      hooks.onStatus = onStatus;
      onStatus({ phase: "connected" });
      return () => {};
    },
    assetUrl: (path) => `/web/${path}`,
    authState: () => /** @type {const} */ ("ready"),
    renderAuthView: () => {},
    signOut: async () => {},
  };
}

const tick = () => new Promise((resolve) => setTimeout(resolve, 0));

/** @param {any} el @param {string} text */
function findByText(el, text) {
  if (el.textContent === text && el.tagName) return el;
  for (const child of el.children ?? []) {
    const found = findByText(child, text);
    if (found) return found;
  }
  return null;
}

test("boot renders the fixture snapshot at desktop width", async () => {
  const { win, doc } = installFakeDom({ width: 1280 });
  const transport = fakeTransport(fixture);
  const root = doc.createElement("div");
  doc.body.appendChild(root);
  const app = boot(/** @type {any} */ (transport), { root, window: /** @type {any} */ (win) });
  await tick();
  win.flushFrames();
  const appEl = root.querySelector(".n-app");
  assert.ok(appEl);
  assert.ok(root.querySelector(".n-composer"));
  assert.ok(root.querySelector(".n-markdown"));
  assert.ok(root.querySelector(".n-diff"));
  assert.ok(root.querySelector(".n-li.is-active"));
  assert.ok(root.querySelector(".n-overlay.is-dim"));
  assert.ok(root.querySelector(".n-split"));
  assert.ok(root.querySelector(".n-switch"));
  assert.equal(root.querySelector(".n-drawer"), null);
  assert.equal(doc.documentElement.style.getPropertyValue("--nacho-accent"), "#5B76FF");
  assert.ok(findByText(root, "Are you sure?"));
  app.destroy();
});

test("boot promotes side panels to drawers on a phone", async () => {
  const { win, doc } = installFakeDom({ width: 390, height: 800 });
  const transport = fakeTransport(fixture);
  const root = doc.createElement("div");
  doc.body.appendChild(root);
  const app = boot(/** @type {any} */ (transport), { root, window: /** @type {any} */ (win) });
  await tick();
  win.flushFrames();
  const drawers = root.querySelectorAll(".n-drawer");
  assert.equal(drawers.length, 2);
  assert.ok(root.querySelector(".n-topbar .n-drawer-toggle-left"));
  assert.ok(root.querySelector(".n-topbar .n-drawer-toggle-right"));
  assert.equal(root.querySelector(".n-drawer-fab"), null);
  const toggle = root.querySelector(".n-drawer-toggle-left");
  toggle.dispatchEvent(new FakeEvent("click", { bubbles: true }));
  win.flushFrames();
  assert.ok(root.querySelector(".n-drawer-left").classList.contains("is-open"));
  app.destroy();
});

test("list item clicks dispatch the action and refresh the snapshot", async () => {
  const { win, doc } = installFakeDom({ width: 1280 });
  const transport = fakeTransport(fixture);
  const root = doc.createElement("div");
  doc.body.appendChild(root);
  const app = boot(/** @type {any} */ (transport), { root, window: /** @type {any} */ (win) });
  await tick();
  win.flushFrames();
  const before = transport.fetches;
  const item = root.querySelector(".n-li.is-active");
  item.dispatchEvent(new FakeEvent("click", { bubbles: true, clientX: 0, clientY: 0 }));
  await tick();
  await tick();
  assert.equal(transport.actions.length, 1);
  assert.deepEqual(transport.actions[0], { surface_id: "item-1", plugin_id: "", service: "fixture.ui", action_id: "open", payload: { id: 1 } });
  assert.ok(transport.fetches > before);
  app.destroy();
});

test("composer send collects the field text and clears it", async () => {
  const { win, doc } = installFakeDom({ width: 1280 });
  const transport = fakeTransport(fixture);
  const root = doc.createElement("div");
  doc.body.appendChild(root);
  const app = boot(/** @type {any} */ (transport), { root, window: /** @type {any} */ (win) });
  await tick();
  win.flushFrames();
  const area = root.querySelector(".n-composer-input");
  assert.ok(area);
  area.value = "hello";
  area.dispatchEvent(new FakeEvent("input", { bubbles: true }));
  win.flushFrames();
  const send = root.querySelector(".n-btn-circle-send");
  assert.ok(send);
  send.dispatchEvent(new FakeEvent("click", { bubbles: true }));
  await tick();
  await tick();
  const sent = transport.actions.find((action) => action.action_id === "send");
  assert.ok(sent, "send action dispatched");
  assert.deepEqual(sent.payload, { fields: { "fixture.composer": "hello" } });
  win.flushFrames();
  assert.equal(app.state.fields.get("fixture.composer")?.value ?? "", "");
  app.destroy();
});

test("global keybindings dispatch outside inputs", async () => {
  const { win, doc } = installFakeDom({ width: 1280 });
  const transport = fakeTransport(fixture);
  const root = doc.createElement("div");
  doc.body.appendChild(root);
  const app = boot(/** @type {any} */ (transport), { root, window: /** @type {any} */ (win) });
  await tick();
  win.flushFrames();
  win.dispatchEvent(new FakeEvent("keydown", { key: "/", ctrlKey: false, altKey: false, shiftKey: false, metaKey: false }));
  await tick();
  assert.equal(transport.actions.at(-1)?.action_id, "focus_search");
  app.destroy();
});

test("enter in the composer submits text and keeps shift+enter for new lines", async () => {
  const { win, doc } = installFakeDom({ width: 1280 });
  const transport = fakeTransport(fixture);
  const root = doc.createElement("div");
  doc.body.appendChild(root);
  const app = boot(/** @type {any} */ (transport), { root, window: /** @type {any} */ (win) });
  await tick();
  win.flushFrames();
  const area = root.querySelector(".n-composer-input");
  area.value = "line";
  area.dispatchEvent(new FakeEvent("input", { bubbles: true }));
  const shifted = new FakeEvent("keydown", { key: "Enter", shiftKey: true, bubbles: true });
  area.dispatchEvent(shifted);
  assert.equal(shifted.defaultPrevented, false);
  assert.equal(transport.actions.length, 0);
  area.dispatchEvent(new FakeEvent("keydown", { key: "Enter", shiftKey: false, bubbles: true }));
  await tick();
  await tick();
  assert.deepEqual(transport.actions[0], { surface_id: "fixture.composer", plugin_id: "", service: "fixture.ui", action_id: "send", payload: { text: "line" } });
  app.destroy();
});
