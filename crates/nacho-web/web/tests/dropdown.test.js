import { test } from "node:test";
import assert from "node:assert/strict";

import { FakeEvent, installFakeDom } from "./fake-dom.js";
import { boot } from "../app.js";
import { fakeTransport, tick } from "./harness.js";
import { createClientState } from "../state.js";
import { customDropdownOption, dropdownModel, filterItems } from "../render/dropdown.js";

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
    item("loose", "g_xxx_p_xxx_t"),
    item("tight", "g_pt"),
    item("sub", "mygptmodel"),
    item("bound", "openai-gpt-4"),
    item("prefix", "gpt-4o"),
    item("exact", "gpt"),
  ];
  assert.deepEqual(
    filterItems(items, "GPT", null, false).map((entry) => entry.id),
    ["exact", "prefix", "bound", "sub", "tight", "loose"],
  );
});

test("dropdown: fuzzy matches value, subtitle, badge, group and preserves order on ties", () => {
  const items = [
    item("a", "Sonnet", { value: "anthropic/claude-sonnet-4" }),
    item("b", "Haiku", { subtitle: "fast-model" }),
    item("c", "Opus", { badge: "reasoning", group: "Anthropic" }),
    item("t1", "alpha-one"),
    item("t2", "alpha-two"),
  ];
  assert.deepEqual(filterItems(items, "acls4", null, false).map((entry) => entry.id), ["a"]);
  assert.deepEqual(filterItems(items, "fm", null, false).map((entry) => entry.id), ["b"]);
  assert.deepEqual(filterItems(items, "anth reas", null, false).map((entry) => entry.id), ["c"]);
  assert.deepEqual(filterItems(items, "zzz", null, false), []);
  assert.deepEqual(filterItems(items, "alpha", null, false).map((entry) => entry.id), ["t1", "t2"]);
});

test("dropdown: search always and allow_custom enable search on short lists", () => {
  const state = createClientState();
  const short = [item("a", "Alpha"), item("b", "Beta")];
  assert.equal(dropdownModel(/** @type {any} */ ({ type: "dropdown", id: "d1", label: "Pick", items: short }), state).searchable, false);
  assert.equal(dropdownModel(/** @type {any} */ ({ type: "dropdown", id: "d2", label: "Pick", search: "always", items: short }), state).searchable, true);
  assert.equal(dropdownModel(/** @type {any} */ ({ type: "dropdown", id: "d3", label: "Pick", allow_custom: true, items: short }), state).searchable, true);
});

test("dropdown: customDropdownOption hides on exact match and merges custom_action payload", () => {
  const node = /** @type {any} */ ({
    type: "dropdown",
    id: "model-dd",
    label: "Model",
    allow_custom: true,
    custom_action: { service: "service.custom", plugin_id: "plugin.custom", action_id: "set_custom", payload: { provider_id: "openrouter" } },
    items: [item("m1", "Claude Sonnet", { value: "claude-sonnet-4", subtitle: "Anthropic" })],
  });
  assert.equal(customDropdownOption(node, "   "), null);
  assert.equal(customDropdownOption(node, "claude sonnet"), null);
  assert.equal(customDropdownOption(node, "CLAUDE-SONNET-4"), null);
  assert.equal(customDropdownOption(node, "anthropic"), null);

  const custom = customDropdownOption(node, "  My-New-Model  ");
  assert.ok(custom);
  assert.equal(custom.value, "My-New-Model");
  assert.deepEqual(custom.req, {
    surface_id: "model-dd",
    plugin_id: "plugin.custom",
    service: "service.custom",
    action_id: "set_custom",
    payload: { provider_id: "openrouter", value: "My-New-Model" },
  });

  const fallbackNode = /** @type {any} */ ({ ...node, custom_action: null });
  const fallback = customDropdownOption(fallbackNode, "fallback-model");
  assert.ok(fallback);
  assert.deepEqual(fallback.req, {
    surface_id: "model-dd",
    plugin_id: "plugin.test",
    service: "service.test",
    action_id: "pick",
    payload: { value: "fallback-model" },
  });
});

test("dropdown: allow_custom renders 'not in the list' row and dispatches on click and Enter", async () => {
  const { win, doc } = installFakeDom({ width: 1280 });
  const snapshot = {
    root: {
      type: "dropdown",
      id: "model-dd",
      label: "Model",
      search: "always",
      allow_custom: true,
      custom_action: { service: "service.models", plugin_id: "plugin.models", action_id: "set_model", payload: { provider: "custom" } },
      items: [
        item("m1", "Claude Sonnet", { value: "claude-sonnet-4" }),
        item("m2", "GPT-4o", { value: "gpt-4o" }),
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
      allow_custom: true,
      custom_action: { service: "service.models", plugin_id: "plugin.models", action_id: "set_model", payload: {} },
      items: [
        item("m1", "Claude Sonnet", { value: "anthropic/claude-sonnet-4" }),
        item("m2", "GPT-4o", { value: "openai/gpt-4o" }),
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

  input.value = "cson";
  input.dispatchEvent(new FakeEvent("input"));
  win.flushFrames();

  const items = sheet.querySelectorAll(".n-menu-item");
  assert.equal(items.length, 2);
  assert.equal(items[0].querySelector(".n-menu-label")?.textContent, "Claude Sonnet");
  assert.equal(items[1].getAttribute("data-custom"), "true");
  assert.equal(items[1].querySelector(".n-menu-label")?.textContent, "cson");
  assert.equal(items[1].querySelector(".n-menu-sub")?.textContent, "not in the list");

  items[1].click();
  await tick();
  win.flushFrames();

  assert.equal(transport.actions.length, 1);
  assert.deepEqual(transport.actions[0].payload, { value: "cson" });
  assert.equal(root.querySelector(".n-menu.n-sheet"), null);

  app.destroy();
});
