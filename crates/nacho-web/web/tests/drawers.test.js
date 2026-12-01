import { test } from "node:test";
import assert from "node:assert/strict";

import { FakeEvent, installFakeDom } from "./fake-dom.js";
import { boot } from "../app.js";
import { planLayout } from "../render/layout.js";

/** @param {any} snapshot */
function fakeTransport(snapshot) {
  /** @type {any[]} */
  const actions = [];
  return {
    actions,
    async fetchSnapshot() { return snapshot; },
    async dispatchAction(/** @type {any} */ req) { actions.push(req); return { ok: true }; },
    subscribe() { return () => {}; },
    assetUrl(/** @type {string} */ path) { return `/web/${path}`; },
    authState() { return /** @type {const} */ ("ready"); },
    renderAuthView() {},
    async signOut() {},
  };
}

const tick = () => new Promise((resolve) => setTimeout(resolve, 0));

/** @param {any} style @param {any[]} [children] */
const box = (style, children = []) => ({ type: "box", style, children });

/** @param {string} id */
const item = (id) => ({ type: "list_item", id, title: id, service: "test.ui", action_id: "open", payload: { id } });

function pageView({ topbar = true, nav = box({ axis: "vertical", width: 212, full_height: true }, [item("nav-a"), item("nav-b")]) } = {}) {
  const header = box({ axis: "horizontal", height: 46, padding_x: 18, align: "center", justify: "between" }, [
    box({ axis: "horizontal", gap: 6 }, [{ type: "text", value: "Page" }]),
    { type: "action_button", id: "back", icon: "x", service: "test.ui", action_id: "back" },
  ]);
  const pane = { type: "scroll", id: "pane", style: { axis: "vertical", flex_grow: 1, padding_x: 32 }, children: [{ type: "text", value: "Body" }] };
  const split = box({ axis: "horizontal", flex_grow: 1 }, [nav, pane]);
  const page = box({ axis: "vertical", flex_grow: 1, full_height: true }, topbar ? [header, split] : [split]);
  return { header, nav, pane, split, page };
}

/** @param {any} lead @param {any} page */
function shell(lead, page) {
  const stage = box({ axis: "vertical", flex_grow: 1, full_height: true }, [page]);
  const root = box({ axis: "horizontal", full_height: true }, [lead, stage]);
  return { stage, root };
}

const rail = () => box({ axis: "vertical", width: 56, full_height: true }, [item("rail-a")]);
const sidebar = () => box({ axis: "vertical", width: 252, full_height: true }, [item("side-a"), item("side-b")]);

/** @param {any} root @param {number} width */
async function mount(root, width) {
  const { win, doc } = installFakeDom({ width, height: 844 });
  const transport = fakeTransport({ surfaces: [], theme: { mode: "dark" }, keybindings: [], root });
  const el = doc.createElement("div");
  doc.body.appendChild(el);
  const app = boot(/** @type {any} */ (transport), { root: el, window: /** @type {any} */ (win) });
  await tick();
  win.flushFrames();
  return { win, el, app, transport };
}

/** @param {any} el @param {string} selector */
function click(el, selector) {
  const target = el.querySelector(selector);
  assert.ok(target, `missing ${selector}`);
  target.dispatchEvent(new FakeEvent("click", { bubbles: true, clientX: 0, clientY: 0 }));
}

/** @param {any} el */
const openDrawers = (el) => el.querySelectorAll(".n-drawer").filter((/** @type {any} */ d) => d.classList.contains("is-open"));

test("drawers: an inner nav beside a narrow rail takes the left drawer on a phone", () => {
  const view = pageView();
  const { stage, root } = shell(rail(), view.page);
  const lead = root.children[0];

  assert.equal(planLayout(root, 1440), planLayout(null, 1440));

  const phone = planLayout(/** @type {any} */ (root), 390);
  assert.equal(phone.left, true);
  assert.equal(phone.inner, false);
  assert.equal(phone.right, false);
  assert.equal(phone.topbar, true);
  assert.equal(phone.roles.get(view.nav), "drawer-left");
  assert.equal(phone.roles.get(view.split), "row");
  assert.equal(phone.roles.get(view.pane), "stage");
  assert.equal(phone.roles.get(view.header), "topbar");
  assert.equal(phone.roles.get(lead), undefined);
  assert.equal(phone.roles.get(root), undefined);
  assert.equal(phone.roles.get(stage), undefined);
});

test("drawers: a fixed-width scroll nav that stretches to the row height counts as a panel", () => {
  const nav = { type: "scroll", id: "nav", style: { axis: "vertical", width: 220 }, children: [item("nav-a")] };
  const view = pageView({ nav: /** @type {any} */ (nav) });
  const { root } = shell(rail(), view.page);
  const phone = planLayout(/** @type {any} */ (root), 390);
  assert.equal(phone.roles.get(nav), "drawer-left");

  view.split.style.align = "center";
  assert.equal(planLayout(/** @type {any} */ (root), 390).roles.get(nav), undefined);
});

test("drawers: an outer sidebar and an inner nav each get their own drawer", () => {
  const view = pageView();
  const { stage, root } = shell(sidebar(), view.page);
  const side = root.children[0];

  assert.equal(planLayout(root, 1440).left, false);

  const phone = planLayout(/** @type {any} */ (root), 390);
  assert.equal(phone.left, true);
  assert.equal(phone.inner, true);
  assert.equal(phone.right, false);
  assert.equal(phone.roles.get(side), "drawer-left");
  assert.equal(phone.roles.get(view.nav), "drawer-inner");
  assert.equal(phone.roles.get(root), "row");
  assert.equal(phone.roles.get(view.split), "row");
  assert.equal(phone.roles.get(stage), "stage");
  assert.equal(phone.roles.get(view.header), "topbar");

  const tablet = planLayout(/** @type {any} */ (root), 700);
  assert.equal(tablet.roles.get(side), undefined);
  assert.equal(tablet.roles.get(view.nav), "drawer-left");
  assert.equal(tablet.inner, false);
});

test("drawers: both left drawers open on their own and close when an item is tapped", async () => {
  const view = pageView();
  const { root } = shell(sidebar(), view.page);
  const { win, el, app, transport } = await mount(root, 390);

  const drawers = el.querySelectorAll(".n-drawer");
  assert.equal(drawers.length, 2);
  assert.ok(el.querySelector(".n-topbar .n-drawer-toggle-left"));
  assert.ok(el.querySelector(".n-topbar .n-drawer-toggle-inner"));
  assert.equal(el.querySelector(".n-topbar .n-drawer-toggle-right"), null);
  assert.ok(el.querySelector(".n-topbar-split"));
  assert.equal(el.querySelector(".n-drawer-fab"), null);

  click(el, ".n-drawer-toggle-inner");
  win.flushFrames();
  assert.deepEqual(openDrawers(el), [drawers[1]]);
  assert.equal(el.querySelector(".n-drawer-toggle-inner").getAttribute("aria-expanded"), "true");
  assert.ok(el.querySelectorAll(".n-drawer-backdrop").some((/** @type {any} */ b) => b.classList.contains("is-open")));

  click(drawers[1], ".n-li");
  win.flushFrames();
  await tick();
  assert.deepEqual(openDrawers(el), []);
  assert.equal(transport.actions.at(-1)?.surface_id, "nav-a");

  click(el, ".n-drawer-toggle-left");
  win.flushFrames();
  assert.deepEqual(openDrawers(el), [drawers[0]]);

  click(el, ".n-drawer-toggle-inner");
  win.flushFrames();
  assert.deepEqual(openDrawers(el), [drawers[1]]);

  click(el, ".n-drawer-toggle-left");
  win.flushFrames();
  click(drawers[0], ".n-li");
  win.flushFrames();
  await tick();
  assert.deepEqual(openDrawers(el), []);
  assert.equal(transport.actions.at(-1)?.surface_id, "side-a");
  app.destroy();
});

test("drawers: an inner nav without a top bar gets a floating toggle", async () => {
  const view = pageView({ topbar: false });
  const { root } = shell(rail(), view.page);
  const { win, el, app } = await mount(root, 390);
  assert.equal(el.querySelectorAll(".n-drawer").length, 1);
  click(el, ".n-drawer-fab .n-drawer-toggle-left");
  win.flushFrames();
  assert.equal(openDrawers(el).length, 1);
  win.dispatchEvent(new FakeEvent("keydown", { key: "Escape", ctrlKey: false, altKey: false, shiftKey: false, metaKey: false }));
  win.flushFrames();
  assert.equal(openDrawers(el).length, 0);
  app.destroy();
});

test("drawers: the page nav is left in place on desktop", async () => {
  const view = pageView();
  const { root } = shell(sidebar(), view.page);
  const { el, app } = await mount(root, 1440);
  assert.equal(el.querySelector(".n-drawer"), null);
  assert.equal(el.querySelector(".n-drawer-toggle"), null);
  assert.equal(el.querySelector(".n-promoted"), null);
  app.destroy();
});

test("drawers: an inner right panel next to a narrow rail still becomes the right drawer", () => {
  const workbench = box({ width: 312, full_height: true }, [item("wb-a")]);
  const body = box({ axis: "horizontal", flex_grow: 1, full_height: true }, [box({ flex_grow: 1, full_height: true }), workbench]);
  const header = box({ axis: "horizontal", height: 46 });
  const page = box({ axis: "vertical", flex_grow: 1, full_height: true }, [header, body]);
  const { root } = shell(rail(), page);
  const phone = planLayout(/** @type {any} */ (root), 390);
  assert.equal(phone.left, false);
  assert.equal(phone.inner, false);
  assert.equal(phone.right, true);
  assert.equal(phone.roles.get(workbench), "drawer-right");
  assert.equal(phone.roles.get(body), "row");
  assert.equal(phone.roles.get(header), "topbar");
});

test("drawers: fixed-width boxes that are not side panels stay in place", () => {
  const fluid = () => box({ flex_grow: 1 });
  const cases = [
    box({ axis: "horizontal", height: 40 }, [box({ width: 180 }), fluid()]),
    box({ axis: "horizontal", flex_grow: 1, align: "center" }, [box({ width: 180 }), fluid()]),
    box({ axis: "horizontal", flex_grow: 1 }, [box({ width: 180, height: 36 }), fluid()]),
    box({ axis: "horizontal", flex_grow: 1 }, [box({ width: 120, full_height: true }), fluid()]),
    box({ axis: "horizontal" }, [box({ width: 212 }), fluid()]),
  ];
  for (const row of cases) {
    const page = box({ axis: "vertical", flex_grow: 1, full_height: true }, [box({ axis: "horizontal", height: 46 }), row]);
    const { root } = shell(rail(), page);
    const phone = planLayout(/** @type {any} */ (root), 390);
    assert.equal(phone.left || phone.right, false, JSON.stringify(row.style));
  }
});
