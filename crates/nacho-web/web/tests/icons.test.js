import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

import { hasIcon, icon } from "../icons.js";

const ADDED = ["circle-dot", "file-pen", "github", "message-circle", "orbit"];

test("icons: an unknown name renders a neutral fallback glyph instead of a blank svg", () => {
  for (const name of ["definitely-not-an-icon", "constructor", "toString", "__proto__"]) {
    assert.equal(hasIcon(name), false, name);
    const svg = icon(name, 14);
    assert.equal(svg.tag, "svg");
    assert.equal(svg.attrs.viewBox, "0 0 24 24");
    assert.equal(svg.attrs.stroke, "currentColor");
    assert.ok(svg.children.length > 0, name);
  }
  assert.deepEqual(icon("nope", 14).children, icon("still-nope", 14).children);
});

test("icons: newly added lucide names and github draw real shapes", () => {
  const fallback = JSON.stringify(icon("definitely-not-an-icon", 14).children);
  for (const name of ADDED) {
    assert.ok(hasIcon(name), name);
    const shapes = icon(name, 14).children;
    assert.ok(shapes.length > 0, name);
    assert.notEqual(JSON.stringify(shapes), fallback, name);
  }
});

test("icons: every table entry has geometry and the table stays sorted", () => {
  const source = readFileSync(new URL("../icons.js", import.meta.url), "utf8");
  const table = source.slice(source.indexOf("const ICONS"), source.indexOf("const ALIASES"));
  const names = [...table.matchAll(/^ {2}"([a-z0-9-]+)": "/gm)].map((match) => match[1]);
  assert.ok(names.length > 100);
  assert.deepEqual(names, [...names].sort());
  for (const name of names) {
    for (const shape of icon(name, 14).children) {
      assert.ok(Object.keys(shape.attrs).some((key) => key !== ""), `${name} has an empty ${shape.tag}`);
    }
  }
});
