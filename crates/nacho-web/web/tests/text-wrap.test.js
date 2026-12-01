import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

import { renderNode } from "../render/index.js";
import { EMPTY_PLAN } from "../render/layout.js";
import { createClientState } from "../state.js";

const css = readFileSync(new URL("../styles.css", import.meta.url), "utf8");

/** @param {Record<string, unknown>} style */
function renderBoxNode(style) {
  const ctx = /** @type {any} */ ({
    state: createClientState(),
    viewport: { width: 1280, height: 800, coarse: false, mac: false },
    layout: EMPTY_PLAN,
    hoverGroups: new Set(),
    overlays: [],
    version: 0,
    inDrawer: false,
    portalDropdown: null,
  });
  return /** @type {import("../render/h.js").VElement} */ (renderNode(/** @type {any} */ ({ type: "box", style, children: [] }), ctx));
}

/** @param {string} selector */
function allDeclarations(selector) {
  const blocks = [];
  let offset = 0;
  const needle = `\n${selector} {`;
  while (true) {
    const start = css.indexOf(needle, offset);
    if (start < 0) break;
    const end = css.indexOf("}", start);
    assert.ok(end > start, `unterminated rule ${selector}`);
    blocks.push(css.slice(start, end + 1));
    offset = end + 1;
  }
  assert.ok(blocks.length > 0, `missing rule ${selector}`);
  return blocks.join("\n");
}

test("text-wrap: wide horizontal padding uses --n-px and n-pad-x while <= 16 stays inline", () => {
  const wide = renderBoxNode({ padding_x: 32 });
  assert.ok(wide.cls.split(" ").includes("n-pad-x"));
  assert.equal(wide.style["--n-px"], "32px");
  assert.equal(wide.style["padding-left"], undefined);
  assert.equal(wide.style["padding-right"], undefined);

  const edge = renderBoxNode({ padding_x: 16 });
  assert.ok(!edge.cls.split(" ").includes("n-pad-x"));
  assert.equal(edge.style["--n-px"], undefined);
  assert.equal(edge.style["padding-left"], "16px");
  assert.equal(edge.style["padding-right"], "16px");

  const zero = renderBoxNode({ padding_x: 0 });
  assert.ok(!zero.cls.split(" ").includes("n-pad-x"));
  assert.equal(zero.style["--n-px"], undefined);
  assert.equal(zero.style["padding-left"], "0px");
  assert.equal(zero.style["padding-right"], "0px");
});

test("text-wrap: horizontal justify between boxes get the n-h-between class", () => {
  assert.ok(renderBoxNode({ axis: "horizontal", justify: "between" }).cls.split(" ").includes("n-h-between"));
  assert.ok(!renderBoxNode({ axis: "vertical", justify: "between" }).cls.split(" ").includes("n-h-between"));
  assert.ok(!renderBoxNode({ axis: "horizontal", justify: "center" }).cls.split(" ").includes("n-h-between"));
});

test("text-wrap: styles wrap text at word boundaries, cap narrow padding, and grow leading row columns", () => {
  for (const selector of [".n-text", ".n-selectable", ".n-rich", ".n-markdown", ".n-link"]) {
    const rule = allDeclarations(selector);
    assert.match(rule, /overflow-wrap: break-word;/, selector);
    assert.doesNotMatch(rule, /overflow-wrap: anywhere;/, selector);
  }

  const padX = allDeclarations(".n-pad-x");
  assert.match(padX, /padding-left: var\(--n-px\);/);
  assert.match(padX, /padding-right: var\(--n-px\);/);

  assert.match(
    css,
    /@media \(max-width: 767\.98px\)\s*\{\s*\.n-pad-x\s*\{\s*padding-left: min\(var\(--n-px\), 16px\);\s*padding-right: min\(var\(--n-px\), 16px\);\s*\}\s*\}/,
  );

  const leadingRow = allDeclarations(".n-h-between > .n-row:first-child:not(:last-child):has(> :is(.n-v, .n-column))");
  assert.match(leadingRow, /flex: 1 1 0%;/);
});
