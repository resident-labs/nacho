import { test } from "node:test";
import assert from "node:assert/strict";

import { FakeEvent, installFakeDom } from "./fake-dom.js";
import { boot } from "../app.js";
import { fakeTransport, tick } from "./harness.js";
import { createClientState } from "../state.js";
import { dropdownModel } from "../render/dropdown.js";
import { customDropdownOption, filterItems } from "../render/dropdown-fuzzy.js";

/** @param {string} id @param {string} label @param {Record<string, unknown>} [extra] */
function item(id, label, extra = {}) {
  return /** @type {any} */ ({
    id,
    label,
    service: "service.test",
    plugin_id: "plugin.test",
    action_id: "pick",
    payload: { id },
    ...extra,
  });
}

test("dropdown: fuzzy ranking orders exact > prefix > word-boundary > substring > tighter subsequence", () => {
  const items = [
    item("loose", "m_xxx_o_xxx_d"),
    item("tight", "m_od"),
    item("sub", "mymodalpha"),
    item("bound", "acme-mod-4"),
    item("prefix", "mod-4x"),
    item("exact", "mod"),
  ];
  assert.deepEqual(
    filterItems(items, "MOD", null, false).map((entry) => entry.id),
    ["exact", "prefix", "bound", "sub", "tight", "loose"],
  );
});

test("dropdown: fuzzy matches value, subtitle, badge, group and preserves order on ties", () => {
  const items = [
    item("a", "Nova", { value: "acme/nova-pro-4" }),
    item("b", "Swift", { subtitle: "fast-model" }),
    item("c", "Apex", { badge: "reasoning", group: "Acme" }),
    item("t1", "alpha-one"),
    item("t2", "alpha-two"),
  ];
  assert.deepEqual(filterItems(items, "anp4", null, false).map((entry) => entry.id), ["a"]);
  assert.deepEqual(filterItems(items, "fm", null, false).map((entry) => entry.id), ["b"]);
  assert.deepEqual(filterItems(items, "acm reas", null, false).map((entry) => entry.id), ["c"]);
  assert.deepEqual(filterItems(items, "zzz", null, false), []);
  assert.deepEqual(filterItems(items, "alpha", null, false).map((entry) => entry.id), ["t1", "t2"]);
});

test("dropdown: search always and custom_action enable search on short lists", () => {
  const state = createClientState();
  const short = [item("a", "Alpha"), item("b", "Beta")];
  const customAction = { service: "service.custom", plugin_id: "plugin.custom", action_id: "set_custom", payload: {} };
  assert.equal(dropdownModel(/** @type {any} */ ({ type: "dropdown", id: "d1", label: "Pick", items: short }), state).searchable, false);
  assert.equal(dropdownModel(/** @type {any} */ ({ type: "dropdown", id: "d2", label: "Pick", search: "always", items: short }), state).searchable, true);
  assert.equal(dropdownModel(/** @type {any} */ ({ type: "dropdown", id: "d3", label: "Pick", custom_action: customAction, items: short }), state).searchable, true);
});

test("dropdown: customDropdownOption hides on missing target or exact match and merges payload", () => {
  const node = /** @type {any} */ ({
    type: "dropdown",
    id: "model-dd",
    label: "Model",
    custom_action: { service: "service.custom", plugin_id: "plugin.custom", action_id: "set_custom", payload: { provider_id: "beta" } },
    items: [item("m1", "Nova Pro", { value: "nova-pro-4", subtitle: "Acme" })],
  });
  assert.equal(customDropdownOption(/** @type {any} */ ({ ...node, custom_action: null }), "My-New-Model"), null);
  assert.equal(customDropdownOption(node, "   "), null);
  assert.equal(customDropdownOption(node, "nova pro"), null);
  assert.equal(customDropdownOption(node, "NOVA-PRO-4"), null);
  assert.equal(customDropdownOption(node, "acme"), null);

  const custom = customDropdownOption(node, "  My-New-Model  ");
  assert.ok(custom);
  assert.equal(custom.value, "My-New-Model");
  assert.deepEqual(custom.req, {
    surface_id: "model-dd",
    plugin_id: "plugin.custom",
    service: "service.custom",
    action_id: "set_custom",
    payload: { provider_id: "beta", value: "My-New-Model" },
  });

  const emptyListCustom = customDropdownOption(/** @type {any} */ ({ ...node, items: [] }), "custom-on-empty");
  assert.ok(emptyListCustom);
  assert.deepEqual(emptyListCustom.req.payload, { provider_id: "beta", value: "custom-on-empty" });
});

test("dropdown: custom_action renders 'not in the list' row and dispatches on Enter", async () => {
  const { win, doc } = installFakeDom({ width: 1280 });
  const snapshot = {
    root: {
      type: "dropdown",
      id: "model-dd",
      label: "Model",
      search: "always",
      custom_action: { service: "service.models", plugin_id: "plugin.models", action_id: "set_model", payload: { provider: "custom" } },
      items: [
        item("m1", "Nova Pro", { value: "nova-pro-4" }),
        item("m2", "Swift Mini", { value: "swift-mini" }),
      ],
    },
  };
  const transport = fakeTransport(snapshot);
  const root = doc.createElement("div");
  doc.body.appendChild(root);
  const app = boot(/** @type {any} */ (transport), { root, window: /** @type {any} */ (win) });
  await tick();
  win.flushFrames();

  const trigger = root.querySelector('[data-dd-trigger="model-dd"]');
  assert.ok(trigger);
  trigger.click();
  win.flushFrames();

  const input = root.querySelector(".n-menu-search-input");
  assert.ok(input);
  input.value = "my-new-model";
  input.dispatchEvent(new FakeEvent("input"));
  win.flushFrames();

  assert.equal(root.querySelector(".n-menu-empty"), null);
  const customRow = root.querySelector('[data-custom="true"]');
  assert.ok(customRow);
  assert.equal(customRow.querySelector(".n-menu-label")?.textContent, "my-new-model");
  assert.equal(customRow.querySelector(".n-menu-sub")?.textContent, "not in the list");

  win.dispatchEvent(new FakeEvent("keydown", { key: "Enter", target: input }));
  await tick();
  win.flushFrames();

  assert.equal(transport.actions.length, 1);
  assert.deepEqual(transport.actions[0], {
    surface_id: "model-dd",
    plugin_id: "plugin.models",
    service: "service.models",
    action_id: "set_model",
    payload: { provider: "custom", value: "my-new-model" },
  });
  assert.equal(root.querySelector(".n-menu"), null);

  app.destroy();
});

test("dropdown: 390px phone bottom sheet renders search, fuzzy results, and custom row", async () => {
  const { win, doc } = installFakeDom({ width: 390, height: 844, coarse: true });
  const snapshot = {
    root: {
      type: "dropdown",
      id: "phone-dd",
      label: "Model",
      search: "always",
      custom_action: { service: "service.models", plugin_id: "plugin.models", action_id: "set_model", payload: {} },
      items: [
        item("m1", "Nova Pro", { value: "acme/nova-pro-4" }),
        item("m2", "Swift Mini", { value: "beta/swift-mini" }),
      ],
    },
  };
  const transport = fakeTransport(snapshot);
  const root = doc.createElement("div");
  doc.body.appendChild(root);
  const app = boot(/** @type {any} */ (transport), { root, window: /** @type {any} */ (win) });
  await tick();
  win.flushFrames();

  const trigger = root.querySelector('[data-dd-trigger="phone-dd"]');
  assert.ok(trigger);
  trigger.click();
  win.flushFrames();

  const sheet = root.querySelector(".n-menu.n-sheet");
  assert.ok(sheet);
  const input = sheet.querySelector(".n-menu-search-input");
  assert.ok(input);

  input.value = "npro";
  input.dispatchEvent(new FakeEvent("input"));
  win.flushFrames();

  const items = sheet.querySelectorAll(".n-menu-item");
  assert.equal(items.length, 2);
  assert.equal(items[0].querySelector(".n-menu-label")?.textContent, "Nova Pro");
  assert.equal(items[1].getAttribute("data-custom"), "true");
  assert.equal(items[1].querySelector(".n-menu-label")?.textContent, "npro");
  assert.equal(items[1].querySelector(".n-menu-sub")?.textContent, "not in the list");

  items[1].click();
  await tick();
  win.flushFrames();

  assert.equal(transport.actions.length, 1);
  assert.deepEqual(transport.actions[0].payload, { value: "npro" });
  assert.equal(root.querySelector(".n-menu.n-sheet"), null);

  app.destroy();
});
