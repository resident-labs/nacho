import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

import { installFakeDom } from "./fake-dom.js";
import { boot } from "../app.js";
import { boxStyle } from "../render/layout.js";

/** @param {any} snapshot */
function fakeTransport(snapshot) {
  return {
    async fetchSnapshot() { return snapshot; },
    async dispatchAction() { return { ok: true }; },
    subscribe() { return () => {}; },
    assetUrl(/** @type {string} */ path) { return `/web/${path}`; },
    authState() { return /** @type {const} */ ("ready"); },
    renderAuthView() {},
    async signOut() {},
  };
}

const tick = () => new Promise((resolve) => setTimeout(resolve, 0));

const css = readFileSync(new URL("../styles.css", import.meta.url), "utf8");

/** @param {string} selector */
function declarations(selector) {
  const start = css.indexOf(`\n${selector} {`);
  assert.ok(start >= 0, `missing rule ${selector}`);
  return css.slice(start, css.indexOf("}", start));
}

/** @param {any} style @param {any[]} children */
const box = (style, children) => ({ type: "box", style, children });

function settingsRow() {
  const tile = box({ axis: "horizontal", width: 32, height: 32, radius: 8 }, [{ type: "icon", name: "message-circle", size: 16 }]);
  const info = box({ axis: "vertical", gap: 2, flex_grow: 1 }, [
    { type: "rich_text", value: "A provider with a fairly long name", size: "sm", bold: true },
    { type: "rich_text", value: "Sign in with your account to use it here", size: "xs", tone: "muted" },
  ]);
  const right = { type: "row", gap: 8, children: [{ type: "rich_text", value: "Connect", size: "xs", tone: "muted" }, { type: "icon", name: "chevron-right", size: 14 }] };
  return {
    type: "clickable",
    id: "row",
    style: { axis: "horizontal", align: "center", justify: "between", gap: 12, padding_x: 16, padding_y: 13 },
    service: "test.ui",
    action_id: "open",
    children: [{ type: "row", gap: 12, children: [tile, info] }, right],
  };
}

test("trailing: only horizontal boxes that split leading and trailing content get the between class", () => {
  const ctx = /** @type {any} */ ({ hoverGroups: new Set() });
  const options = { clipWhenSized: false };
  assert.ok(boxStyle({ axis: "horizontal", justify: "between" }, ctx, options).classes.includes("n-h-between"));
  assert.ok(!boxStyle({ axis: "vertical", justify: "between" }, ctx, options).classes.includes("n-h-between"));
  assert.ok(!boxStyle({ axis: "horizontal", justify: "end" }, ctx, options).classes.includes("n-h-between"));
});

test("trailing: a phone-width row keeps its trailing cluster beside the title column", async () => {
  const { win, doc } = installFakeDom({ width: 390, height: 844 });
  const transport = fakeTransport({ surfaces: [], theme: { mode: "dark" }, keybindings: [], root: box({ axis: "vertical" }, [settingsRow()]) });
  const el = doc.createElement("div");
  doc.body.appendChild(el);
  boot(/** @type {any} */ (transport), { root: el, window: /** @type {any} */ (win) });
  await tick();
  win.flushFrames();
  const row = el.querySelector(".n-click");
  assert.ok(row);
  assert.ok(row.classList.contains("n-h-between"));
  const [leading, trailing] = row.children;
  assert.ok(leading.classList.contains("n-row"));
  assert.ok(leading.children[1].classList.contains("n-v"));
  assert.ok(trailing.classList.contains("n-row"));
  assert.ok(trailing.children[0].classList.contains("n-rich"));
});

test("trailing: actions and badges stay on one line while the title column shrinks", () => {
  const cluster = declarations(".n-h-between > :is(.n-row, .n-h):last-child:not(:first-child)");
  assert.match(cluster, /flex-shrink: 0;/);
  assert.match(cluster, /flex-wrap: nowrap;/);
  assert.match(cluster, /white-space: nowrap;/);
  assert.match(declarations(".n-h-between > :is(.n-row, .n-h):last-child:not(:first-child) > :is(.n-text, .n-rich)"), /white-space: nowrap;/);
  assert.match(declarations(".n-h-between > .n-row:first-child:not(:last-child):has(> :is(.n-v, .n-column))"), /flex-wrap: nowrap;/);
  for (const selector of [".n-btn", ".n-badge", ".n-li-badge", ".n-trailing"]) {
    const rule = declarations(selector);
    assert.match(rule, /flex-shrink: 0;/, selector);
    assert.match(rule, /white-space: nowrap;/, selector);
  }
  for (const selector of [".n-box", ".n-row", ".n-text", ".n-rich", ".n-li-text"]) assert.match(declarations(selector), /min-width: 0;/, selector);
});
