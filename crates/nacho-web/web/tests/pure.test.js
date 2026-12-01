import { test } from "node:test";
import assert from "node:assert/strict";

import { parseMarkdown, parseInline } from "../markdown.js";
import { chordMatches, matchKeybinding, parseChord } from "../keybindings.js";
import { DARK, LIGHT, applyThemePatch, parseHexColor, paletteToCssVars, shiftLightness, withAlpha } from "../theme.js";
import { ICON_NAMES, hasIcon, icon, sanitizeSvg } from "../icons.js";
import { swipeHandlers } from "../mobile.js";
import { boxStyle, clampSplitRatio, effectiveGridColumns, initialSplitRatio, planLayout, sidePanelWidth } from "../render/layout.js";
import { collectGroups, defaultGroup, dropdownModel, filterItems, menuWidth, splitFooterItems } from "../render/dropdown.js";
import { objectPayload, parseDiffTrailing } from "../render/controls.js";
import { formatBytes } from "../render/content.js";
import { createClientState } from "../state.js";

const KEY = (key, mods = {}) => ({ key, ctrlKey: false, altKey: false, shiftKey: false, metaKey: false, ...mods });

test("markdown: block structure", () => {
  const blocks = parseMarkdown("# Title\n\nSome *text*\nwrapped\n\n- [x] done\n- [ ] todo\n\n1. one\n2. two\n\n> quote\n\n---\n\n| a | b |\n|:--|--:|\n| 1 | 2 |\n\n```js\nlet x = 1;\n```");
  assert.deepEqual(
    blocks.map((block) => block.type),
    ["heading", "paragraph", "list", "list", "quote", "hr", "table", "code"],
  );
  assert.deepEqual(blocks[0], { type: "heading", level: 1, text: "Title" });
  assert.equal(blocks[1].type === "paragraph" && blocks[1].text, "Some *text*\nwrapped");
  const tasks = blocks[2];
  assert.ok(tasks.type === "list" && !tasks.ordered);
  assert.deepEqual(tasks.items.map((item) => item.task), [true, false]);
  const ordered = blocks[3];
  assert.ok(ordered.type === "list" && ordered.ordered && ordered.start === 1 && ordered.items.length === 2);
  const table = blocks[6];
  assert.ok(table.type === "table");
  assert.deepEqual(table.align, ["left", "right"]);
  assert.deepEqual(table.rows, [["1", "2"]]);
  assert.deepEqual(blocks[7], { type: "code", lang: "js", text: "let x = 1;" });
});

test("markdown: unterminated fence keeps streaming text as code", () => {
  const blocks = parseMarkdown("before\n\n```py\nprint(1)\n");
  assert.equal(blocks.length, 2);
  assert.deepEqual(blocks[1], { type: "code", lang: "py", text: "print(1)\n" });
});

test("markdown: inline emphasis, code, links and unsafe urls", () => {
  assert.deepEqual(parseInline("a **b** `c` ~~d~~"), [
    { type: "text", text: "a " },
    { type: "strong", children: [{ type: "text", text: "b" }] },
    { type: "text", text: " " },
    { type: "code", text: "c" },
    { type: "text", text: " " },
    { type: "del", children: [{ type: "text", text: "d" }] },
  ]);
  const link = parseInline("[x](https://example.com)")[0];
  assert.deepEqual(link, { type: "link", href: "https://example.com", children: [{ type: "text", text: "x" }] });
  const unsafe = parseInline("[x](javascript:alert(1))");
  assert.ok(unsafe.every((part) => part.type !== "link"));
  const auto = parseInline("see https://example.com/a?b=1.");
  assert.ok(auto.some((part) => part.type === "link" && part.href === "https://example.com/a?b=1"));
});

test("markdown: parse cache returns the same blocks for the same source", () => {
  assert.equal(parseMarkdown("cached text"), parseMarkdown("cached text"));
});

test("keybindings: chord parsing and platform primary key", () => {
  assert.deepEqual(parseChord("cmd+shift+k"), { key: "k", primary: true, ctrl: false, alt: false, shift: true, meta: false });
  assert.equal(parseChord("ctrl+")?.key, "+");
  assert.equal(parseChord("ctrl++")?.key, "+");
  assert.equal(parseChord("shift"), null);
  const chord = parseChord("cmd+n");
  assert.ok(chord);
  assert.equal(chordMatches(chord, KEY("n", { metaKey: true }), true), true);
  assert.equal(chordMatches(chord, KEY("n", { ctrlKey: true }), true), false);
  assert.equal(chordMatches(chord, KEY("n", { ctrlKey: true }), false), true);
  assert.equal(chordMatches(chord, KEY("N", { ctrlKey: true, shiftKey: true }), false), false);
  const escape = parseChord("esc");
  assert.ok(escape && chordMatches(escape, KEY("Escape"), false));
});

test("keybindings: outside_inputs bindings are skipped while typing", () => {
  const bindings = [
    { id: "a", chord: "/", service: "s", action_id: "focus" },
    { id: "b", chord: "cmd+k", scope: /** @type {const} */ ("global"), service: "s", action_id: "palette" },
  ];
  assert.equal(matchKeybinding(bindings, KEY("/"), false, false)?.id, "a");
  assert.equal(matchKeybinding(bindings, KEY("/"), true, false), undefined);
  assert.equal(matchKeybinding(bindings, KEY("k", { ctrlKey: true }), true, false)?.id, "b");
});

test("theme: hex parsing, alpha and lightness shifts", () => {
  assert.equal(parseHexColor(" #5b76ff "), "#5B76FF");
  assert.equal(parseHexColor("#fff"), null);
  assert.equal(parseHexColor("red"), null);
  assert.equal(withAlpha("#5B76FF", 0.14), "rgba(91, 118, 255, 0.14)");
  assert.equal(shiftLightness("#5B76FF", 0), "#5B76FF");
  assert.equal(shiftLightness("#808080", 0.1), "#9A9A9A");
  assert.equal(shiftLightness("#FFFFFF", 0.2), "#FFFFFF");
  assert.equal(shiftLightness("#000000", -0.2), "#000000");
  assert.equal(shiftLightness("#1C1E24", 0.04).length, 7);
});

test("theme: patches derive dependent colors like the desktop renderer", () => {
  const light = applyThemePatch({ mode: "light", border: "#DDDDDD", hover: "#EEEEEE", accent: "#112233", danger: "#FF0000", radius: 6 });
  assert.equal(light.mode, "light");
  assert.equal(light.canvas, LIGHT.canvas);
  assert.equal(light.borderStrong, shiftLightness("#DDDDDD", -0.08));
  assert.equal(light.pressed, shiftLightness("#EEEEEE", -0.04));
  assert.equal(light.accentHover, "#112233");
  assert.equal(light.accentSoft, "rgba(17, 34, 51, 0.14)");
  assert.equal(light.dangerBg, "rgba(255, 0, 0, 0.14)");
  assert.equal(light.radius, 6);
  assert.deepEqual(applyThemePatch(null), DARK);
  assert.equal(applyThemePatch({ canvas: "not-a-color" }).canvas, DARK.canvas);
  const vars = paletteToCssVars(DARK);
  assert.equal(vars["--nacho-accent"], DARK.accent);
  assert.equal(vars["--nacho-radius"], "10px");
});

test("icons: lucide table, aliases and sanitized inline svg", () => {
  assert.ok(hasIcon("search"));
  assert.ok(hasIcon("arrow-up"));
  assert.ok(hasIcon("box") && hasIcon("house") && hasIcon("home"));
  assert.equal(hasIcon("definitely-not-an-icon"), false);
  const svg = icon("search", 16);
  assert.equal(svg.tag, "svg");
  assert.equal(svg.style.width, "16px");
  assert.ok(svg.children.length > 0);
  const fallback = icon("definitely-not-an-icon", 12);
  assert.equal(fallback.tag, "svg");
  const clean = sanitizeSvg('<svg viewBox="0 0 24 24" onload="alert(1)"><script>alert(1)</script><path d="M0 0h24" stroke="red"/><a href="javascript:x"><circle cx="1" cy="1" r="1"/></a><foreignObject><div/></foreignObject></svg>');
  assert.ok(clean);
  const flat = JSON.stringify(clean);
  assert.ok(!flat.includes("onload"));
  assert.ok(!flat.includes("script"));
  assert.ok(!flat.includes("javascript"));
  assert.ok(!flat.includes("foreignObject"));
  assert.ok(flat.includes("M0 0h24"));
  assert.equal(sanitizeSvg("<div>no svg</div>"), null);
});

test("icons: every built-in icon decodes to valid non-empty attributes", () => {
  assert.ok(ICON_NAMES.length > 0);
  for (const name of ICON_NAMES) {
    const svg = icon(name, 16);
    assert.ok(svg.children.length > 0, `${name} should decode to at least one shape`);
    for (const child of svg.children) {
      assert.equal(typeof child, "object");
      assert.ok(child && "tag" in child && child.tag.length > 0, `${name} shape missing tag`);
      const entries = Object.entries(child.attrs);
      assert.ok(entries.length > 0, `${name} shape missing attributes`);
      for (const [attr, value] of entries) {
        assert.match(attr, /^[a-zA-Z_:][\w:.-]*$/, `${name} has invalid attribute name ${JSON.stringify(attr)}`);
        assert.ok(typeof value === "string" && value.length > 0, `${name} attribute ${attr} is empty`);
      }
    }
  }
});

test("mobile: swipeHandlers instances do not collide on the same target", () => {
  const target = /** @type {EventTarget} */ ({});
  let lefts = 0;
  let rights = 0;
  const swipeLeft = swipeHandlers("left", () => {
    lefts += 1;
  });
  const swipeRight = swipeHandlers("right", () => {
    rights += 1;
  });
  const touch = (/** @type {number} */ x, /** @type {number} */ y, id = 1) =>
    /** @type {any} */ ({ pointerType: "touch", pointerId: id, currentTarget: target, clientX: x, clientY: y });

  swipeLeft.pointerdown(touch(100, 200));
  swipeRight.pointerdown(touch(100, 200));
  swipeLeft.pointerup(touch(200, 204));
  swipeRight.pointerup(touch(200, 204));
  assert.equal(lefts, 0);
  assert.equal(rights, 1);

  swipeLeft.pointerdown(touch(200, 200, 2));
  swipeRight.pointerdown(touch(200, 200, 2));
  swipeLeft.pointerup(touch(100, 202, 2));
  swipeRight.pointerup(touch(100, 202, 2));
  assert.equal(lefts, 1);
  assert.equal(rights, 1);
});

test("layout: side panels become drawers only on narrow screens", () => {
  const sidebar = { type: "box", style: { width: 252, full_height: true }, children: [] };
  const header = { type: "box", style: { axis: "horizontal", height: 46 }, children: [] };
  const workbench = { type: "box", style: { width: 312, full_height: true }, children: [] };
  const inner = { type: "box", style: { flex_grow: 1, full_height: true }, children: [] };
  const body = { type: "box", style: { axis: "horizontal", flex_grow: 1, full_height: true }, children: [inner, workbench] };
  const stage = { type: "box", style: { axis: "vertical", flex_grow: 1, full_height: true }, children: [header, body] };
  const root = /** @type {any} */ ({ type: "box", style: { axis: "horizontal", full_height: true }, children: [sidebar, stage] });

  assert.equal(sidePanelWidth(sidebar), 252);
  assert.equal(sidePanelWidth(header), 0);

  const wide = planLayout(root, 1280);
  assert.equal(wide.left || wide.right, false);

  const phone = planLayout(root, 390);
  assert.equal(phone.left, true);
  assert.equal(phone.right, true);
  assert.equal(phone.topbar, true);
  assert.equal(phone.roles.get(sidebar), "drawer-left");
  assert.equal(phone.roles.get(workbench), "drawer-right");
  assert.equal(phone.roles.get(header), "topbar");
  assert.equal(phone.roles.get(stage), "stage");

  const tablet = planLayout(root, 700);
  assert.equal(tablet.left, false);
  assert.equal(tablet.right, true);
  assert.equal(tablet.roles.get(workbench), "drawer-right");
  assert.equal(tablet.roles.get(header), "topbar");
  assert.equal(tablet.roles.get(sidebar), undefined);
});

test("layout: centered boxes wrap their row and center their text", () => {
  const ctx = /** @type {any} */ ({ hoverGroups: new Set() });
  const options = { clipWhenSized: false };
  assert.ok(boxStyle({ axis: "horizontal", justify: "center" }, ctx, options).classes.includes("n-h-center"));
  assert.ok(!boxStyle({ axis: "horizontal", justify: "center", full_height: true }, ctx, options).classes.includes("n-h-center"));
  assert.ok(boxStyle({ axis: "vertical", align: "center" }, ctx, options).classes.includes("n-v-center"));
  assert.ok(!boxStyle({ axis: "horizontal", align: "center" }, ctx, options).classes.includes("n-v-center"));
});

test("layout: split ratio clamps and grid collapse", () => {
  assert.equal(clampSplitRatio(10, 1000, 0, 0), 0.05);
  assert.equal(clampSplitRatio(990, 1000, 0, 0), 0.95);
  assert.equal(clampSplitRatio(100, 1000, 300, 0), 0.3);
  assert.equal(clampSplitRatio(900, 1000, 0, 400), 0.6);
  assert.equal(clampSplitRatio(100, 1000, 800, 800), 0.5);
  assert.equal(clampSplitRatio(100, 0, 0, 0), null);
  assert.equal(initialSplitRatio(undefined), 0.5);
  assert.equal(initialSplitRatio(0), 0.05);
  assert.equal(initialSplitRatio(100), 0.95);
  assert.equal(effectiveGridColumns(3, 1200), 3);
  assert.equal(effectiveGridColumns(3, 390), 1);
  assert.equal(effectiveGridColumns(0, 390), 1);
});

test("dropdown: groups, footer, pinned filtering and widths", () => {
  const items = /** @type {any[]} */ ([
    { id: "a", label: "Alpha", group: "One", pin: { pinned: true } },
    { id: "b", label: "Beta", group: "One", subtitle: "fast", pin: { pinned: false } },
    { id: "c", label: "Gamma", group: "Two", active: true, pin: { pinned: false } },
    { id: "f", label: "Manage", divider: "before" },
  ]);
  assert.deepEqual(collectGroups(items).map((group) => group.name), ["One", "Two"]);
  const { body, footer } = splitFooterItems(items, true);
  assert.deepEqual(footer.map((item) => item.id), ["f"]);
  assert.deepEqual(splitFooterItems(items, false).footer, []);
  assert.deepEqual(filterItems(body, "", null, true).map((item) => item.id), ["a"]);
  assert.deepEqual(filterItems(body, "", "Two", true).map((item) => item.id), ["c"]);
  assert.deepEqual(filterItems(body, "fa", null, true).map((item) => item.id), ["b"]);
  assert.deepEqual(filterItems(body, "one ta", null, true).map((item) => item.id), ["b"]);
  assert.equal(defaultGroup(collectGroups(items), body, true), null);
  const unpinned = body.map((item) => ({ ...item, pin: { pinned: false } }));
  assert.equal(defaultGroup(collectGroups(items), unpinned, true), "Two");
  assert.equal(defaultGroup(collectGroups(items), unpinned, false), null);

  const state = createClientState();
  const many = Array.from({ length: 9 }, (_, index) => ({ id: `i${index}`, label: `Item ${index}`, group: index < 5 ? "A" : "B" }));
  const model = dropdownModel(/** @type {any} */ ({ type: "dropdown", id: "d", label: "D", items: many }), state);
  assert.equal(model.searchable, true);
  assert.equal(model.hasRail, true);
  assert.equal(menuWidth("secondary", model), 460);
  assert.equal(menuWidth("ghost", model), 400);
  const small = dropdownModel(/** @type {any} */ ({ type: "dropdown", id: "e", label: "E", items: many.slice(0, 3) }), state);
  assert.equal(small.searchable, false);
  assert.equal(menuWidth("ghost", small), null);
});

test("controls: trailing diff stats and payload merging helpers", () => {
  assert.deepEqual(parseDiffTrailing("+12 -3"), ["+12", "-3"]);
  assert.equal(parseDiffTrailing("12 files"), null);
  assert.deepEqual(objectPayload({ a: 1 }), { a: 1 });
  assert.deepEqual(objectPayload(null), {});
  assert.deepEqual(objectPayload([1]), {});
  assert.equal(formatBytes(512), "512 B");
  assert.equal(formatBytes(2048), "2 KB");
  assert.equal(formatBytes(5 * 1024 * 1024), "5.0 MB");
});
