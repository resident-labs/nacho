import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

import { FakeEvent, installFakeDom } from "./fake-dom.js";
import { fakeTransport, tick } from "./harness.js";
import { boot } from "../app.js";
import { clearComposerFields } from "../state.js";
import { MAX_SUGGESTIONS, applySuggestion, matchingSuggestions, nextSuggestPopup, openSuggest, suggestToken, tokenRange } from "../render/suggest.js";

const TRIGGERS = ["/", "@"];
const fixture = JSON.parse(readFileSync(new URL("./fixtures/snapshot.json", import.meta.url), "utf8"));

/** @param {string} text */
const atEnd = (text) => suggestToken(text, text.length, TRIGGERS);
/** @param {string} trigger @param {number} start @param {string} query */
const token = (trigger, start, query) => ({ trigger, start, query });
/** @param {string} label */
const item = (label) => ({ label, insert: `/${label} ` });
/** @param {{ label: string }[]} items */
const labels = (items) => items.map((entry) => entry.label);

test("suggest: a trigger at the start of the text opens a token", () => {
  assert.deepEqual(atEnd("/"), token("/", 0, ""));
  assert.deepEqual(atEnd("/pa"), token("/", 0, "pa"));
});

test("suggest: a trigger after whitespace opens a token", () => {
  assert.deepEqual(atEnd("hi @an"), token("@", 3, "an"));
  assert.deepEqual(atEnd("line\n/co"), token("/", 5, "co"));
});

test("suggest: a trigger inside a word, or followed by whitespace, opens nothing", () => {
  assert.equal(atEnd("a/b"), null);
  assert.equal(atEnd("mail@host"), null);
  assert.equal(atEnd("plain words"), null);
  assert.equal(atEnd("/pause "), null);
  assert.equal(atEnd("@ann and"), null);
  assert.equal(atEnd(""), null);
  assert.equal(suggestToken("#tag", 4, TRIGGERS), null);
});

test("suggest: a caret moved back into a token uses the text before it", () => {
  assert.deepEqual(suggestToken("/pause now", 3, TRIGGERS), token("/", 0, "pa"));
  assert.equal(suggestToken("/pause now", 8, TRIGGERS), null);
});

test("suggest: the nearest of two triggers wins", () => {
  assert.deepEqual(atEnd("@ann /co"), token("/", 5, "co"));
  assert.deepEqual(atEnd("/x @a"), token("@", 3, "a"));
});

test("suggest: the first of two groups sharing a trigger is used", () => {
  const groups = [
    { trigger: "/", items: [item("first")] },
    { trigger: "/", items: [item("second")] },
  ];
  const popup = nextSuggestPopup(null, "f", groups, "/", 1);
  const open = openSuggest(popup, "f", groups);
  assert.ok(open);
  assert.deepEqual(labels(open.items), ["first"]);
});

test("suggest: the filter matches label prefixes ignoring case, in node order", () => {
  const items = [item("Pause"), item("compact"), item("panel")];
  assert.deepEqual(labels(matchingSuggestions(items, "pa")), ["Pause", "panel"]);
  assert.deepEqual(labels(matchingSuggestions(items, "PA")), ["Pause", "panel"]);
  assert.deepEqual(matchingSuggestions(items, "zz"), []);
});

test("suggest: the filter keeps at most eight items", () => {
  const items = Array.from({ length: 12 }, (_, n) => item(`cmd${n}`));
  const matched = matchingSuggestions(items, "");
  assert.equal(matched.length, MAX_SUGGESTIONS);
  assert.equal(matched[0].label, "cmd0");
});

test("suggest: inserting replaces exactly the trigger and the typed word", () => {
  const found = suggestToken("say /pa please", 7, TRIGGERS);
  assert.ok(found);
  assert.deepEqual(tokenRange(found), [4, 7]);
  assert.deepEqual(applySuggestion("say /pa please", found, "/pause "), { text: "say /pause  please", caret: 11 });
});

test("suggest: escape dismisses the current token and a new token opens again", () => {
  const groups = [{ trigger: "/", items: [item("pause"), item("panel")] }];
  const first = nextSuggestPopup(null, "f", groups, "/p", 2);
  assert.ok(first);
  const dismissed = { ...first, dismissed: true };
  const typed = nextSuggestPopup(dismissed, "f", groups, "/pa", 3);
  assert.equal(openSuggest(typed, "f", groups), null);
  const fresh = nextSuggestPopup(typed, "f", groups, "/pa /p", 6);
  assert.ok(fresh && !fresh.dismissed);
  assert.ok(openSuggest(fresh, "f", groups));
});

test("suggest: the selection survives caret moves but resets when the query changes", () => {
  const groups = [{ trigger: "/", items: [item("pause"), item("panel")] }];
  const popup = { ...nextSuggestPopup(null, "f", groups, "/p", 2), selected: 1 };
  assert.equal(nextSuggestPopup(/** @type {any} */ (popup), "f", groups, "/p", 2)?.selected, 1);
  assert.equal(nextSuggestPopup(/** @type {any} */ (popup), "f", groups, "/pa", 3)?.selected, 0);
});

/** @param {any} node @param {(node: any) => void} visit */
function walk(node, visit) {
  if (!node || typeof node !== "object") return;
  if (Array.isArray(node)) return node.forEach((child) => walk(child, visit));
  visit(node);
  Object.values(node).forEach((child) => walk(child, visit));
}

function suggestSnapshot() {
  const snapshot = structuredClone(fixture);
  walk(snapshot, (node) => {
    if (node.type === "composer") {
      node.suggest = [
        {
          trigger: "/",
          items: [
            { label: "compact", detail: "Compact the conversation", insert: "/compact " },
            { label: "clear", insert: "/clear " },
          ],
        },
      ];
    }
  });
  return snapshot;
}

/** @param {any} area @param {string} text */
function type(area, text) {
  area.focus();
  area.value = text;
  area.selectionStart = text.length;
  area.selectionEnd = text.length;
  area.dispatchEvent(new FakeEvent("input", { bubbles: true }));
}

/** @param {any} area @param {string} key */
function press(area, key) {
  const event = new FakeEvent("keydown", { key, shiftKey: false, ctrlKey: false, metaKey: false, altKey: false, bubbles: true });
  area.dispatchEvent(event);
  return event;
}

async function bootSuggest() {
  const { win, doc } = installFakeDom({ width: 1280 });
  const transport = fakeTransport(suggestSnapshot());
  const root = doc.createElement("div");
  doc.body.appendChild(root);
  const app = boot(/** @type {any} */ (transport), { root, window: /** @type {any} */ (win) });
  await tick();
  win.flushFrames();
  const area = root.querySelector(".n-composer-input");
  assert.ok(area);
  return { win, root, app, transport, area };
}

test("suggest: arrows move the selection and enter inserts without sending", async () => {
  const { win, root, app, transport, area } = await bootSuggest();
  type(area, "/c");
  win.flushFrames();
  assert.equal(root.querySelectorAll(".n-suggest-row").length, 2);
  assert.equal(root.querySelector(".n-composer-input"), area);
  assert.ok(root.querySelector(".n-suggest-row.is-selected")?.textContent?.startsWith("compact"));
  assert.ok(press(area, "ArrowDown").defaultPrevented);
  win.flushFrames();
  assert.equal(root.querySelector(".n-suggest-row.is-selected")?.textContent, "clear");
  press(area, "ArrowDown");
  win.flushFrames();
  assert.ok(root.querySelector(".n-suggest-row.is-selected")?.textContent?.startsWith("compact"));
  press(area, "ArrowUp");
  win.flushFrames();
  assert.equal(root.querySelector(".n-suggest-row.is-selected")?.textContent, "clear");
  assert.ok(press(area, "Enter").defaultPrevented);
  await tick();
  win.flushFrames();
  assert.equal(area.value, "/clear ");
  assert.equal(area.selectionStart, 7);
  assert.equal(app.state.fields.get("fixture.composer")?.value, "/clear ");
  assert.equal(root.querySelector(".n-suggest"), null);
  assert.equal(transport.actions.length, 0);
  app.destroy();
});

test("suggest: clicking a row inserts it and escape keeps the typed text", async () => {
  const { win, root, app, transport, area } = await bootSuggest();
  type(area, "hi /c");
  win.flushFrames();
  const rows = root.querySelectorAll(".n-suggest-row");
  const down = new FakeEvent("mousedown", { bubbles: true });
  rows[0].dispatchEvent(down);
  assert.ok(down.defaultPrevented);
  rows[0].dispatchEvent(new FakeEvent("click", { bubbles: true }));
  win.flushFrames();
  assert.equal(area.value, "hi /compact ");
  assert.equal(root.querySelector(".n-suggest"), null);
  type(area, "hi /compact /c");
  win.flushFrames();
  assert.ok(root.querySelector(".n-suggest"));
  assert.ok(press(area, "Escape").defaultPrevented);
  win.flushFrames();
  assert.equal(root.querySelector(".n-suggest"), null);
  assert.equal(area.value, "hi /compact /c");
  const enter = press(area, "Enter");
  await tick();
  assert.ok(enter.defaultPrevented);
  assert.equal(transport.actions.at(-1)?.payload?.text, "hi /compact /c");
  app.destroy();
});

test("suggest: a composer without groups ignores triggers", async () => {
  const { win, doc } = installFakeDom({ width: 1280 });
  const transport = fakeTransport(fixture);
  const root = doc.createElement("div");
  doc.body.appendChild(root);
  const app = boot(/** @type {any} */ (transport), { root, window: /** @type {any} */ (win) });
  await tick();
  win.flushFrames();
  const area = root.querySelector(".n-composer-input");
  type(area, "/c");
  win.flushFrames();
  assert.equal(root.querySelector(".n-suggest"), null);
  press(area, "Enter");
  await tick();
  assert.equal(transport.actions.at(-1)?.payload?.text, "/c");
  app.destroy();
});

test("suggest: cancelled press or touch-scroll does not leave pressed stuck on blur", async () => {
  const { win, root, app, area } = await bootSuggest();
  type(area, "/c");
  win.flushFrames();
  const row = root.querySelector(".n-suggest-row");
  assert.ok(row);
  row.dispatchEvent(new FakeEvent("pointerdown", { bubbles: true }));
  assert.equal(app.state.suggest?.pressed, true);
  row.dispatchEvent(new FakeEvent("pointercancel", { bubbles: true }));
  assert.equal(app.state.suggest?.pressed, false);

  row.dispatchEvent(new FakeEvent("pointerdown", { bubbles: true }));
  assert.equal(app.state.suggest?.pressed, true);
  area.ownerDocument.dispatchEvent(new FakeEvent("pointerup", { bubbles: true }));
  assert.equal(app.state.suggest?.pressed, false);

  area.ownerDocument.activeElement = null;
  area.dispatchEvent(new FakeEvent("blur"));
  win.flushFrames();
  assert.equal(app.state.suggest, null);
  assert.equal(root.querySelector(".n-suggest"), null);
  app.destroy();
});

test("suggest: clearComposerFields closes an open popup for that composer", async () => {
  const { win, root, app, area } = await bootSuggest();
  type(area, "/c");
  win.flushFrames();
  assert.ok(root.querySelector(".n-suggest"));
  clearComposerFields(app.state, ["other.composer"]);
  assert.ok(app.state.suggest);
  clearComposerFields(app.state, ["fixture.composer"]);
  assert.equal(app.state.suggest, null);
  app.destroy();
});
