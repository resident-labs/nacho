import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

import { installFakeDom } from "./fake-dom.js";
import { boot } from "../app.js";

const css = readFileSync(new URL("../styles.css", import.meta.url), "utf8");

/** @param {string} selector */
function rule(selector) {
  const escaped = selector.replace(/[.*+?^${}()|[\]\\>]/g, "\\$&");
  const match = new RegExp(`(?:^|\\n)${escaped} \\{([^}]*)\\}`).exec(css);
  assert.ok(match, `missing rule ${selector}`);
  return new Map(
    match[1]
      .split(";")
      .map((line) => line.trim())
      .filter(Boolean)
      .map((line) => {
        const colon = line.indexOf(":");
        return [line.slice(0, colon).trim(), line.slice(colon + 1).trim()];
      }),
  );
}

/** @param {string} value */
function minPx(value) {
  const match = /^max\((\d+)px, env\([\w-]+\)\)$/.exec(value);
  assert.ok(match, `padding ${value} keeps a fixed minimum beside the safe area`);
  return Number(match[1]);
}

const overlayPadding = rule(".n-overlay").get("padding")?.split(/\s(?=max\()/) ?? [];

/**
 * Width the stylesheet leaves an overlay's direct child: the overlay is the
 * viewport minus its padding, the content may shrink to it (min-width: 0,
 * max-width: 100%) and so may the child (max-width: 100%).
 * @param {number} viewport
 * @param {number} authored
 */
function clampedWidth(viewport, authored) {
  const [, right, , left] = overlayPadding.map(minPx);
  return Math.min(authored, viewport - left - right);
}

const WIDE = {
  type: "box",
  style: { axis: "vertical", width: 520, bg: "card", border: "all", radius: 12, padding_x: 16, padding_y: 16, gap: 12, shadow: "lg" },
  children: [
    { type: "text", value: "Rename workspace", bold: true },
    { type: "text", value: "Pick a name that fits." },
  ],
};

const TALL = {
  type: "box",
  style: { axis: "vertical", width: 460, height: 1200, bg: "card", border: "all", radius: 12, padding_x: 16, padding_y: 16 },
  children: Array.from({ length: 40 }, (_, index) => ({ type: "text", value: `Line ${index + 1}` })),
};

/** @param {any} modal */
function snapshot(modal) {
  return {
    root: {
      type: "box",
      style: { axis: "vertical", full_height: true, bg: "canvas" },
      children: [
        { type: "text", value: "Behind" },
        { type: "overlay", id: "modal", dim_backdrop: true, dismiss: { service: "test.ui", action_id: "close" }, children: [modal] },
      ],
    },
    surfaces: [],
    theme: { mode: "dark", accent: "#5B76FF" },
    layout: { use_system_titlebar: false },
    keybindings: [],
  };
}

/**
 * @param {any} modal
 * @param {{ width: number, height: number, visualHeight?: number }} viewport
 */
async function renderModal(modal, viewport) {
  const { win, doc } = installFakeDom(viewport);
  if (viewport.visualHeight) {
    Object.assign(win, { visualViewport: { height: viewport.visualHeight, offsetTop: 0, addEventListener() {}, removeEventListener() {} } });
  }
  const transport = {
    fetchSnapshot: async () => structuredClone(snapshot(modal)),
    dispatchAction: async () => ({ ok: true }),
    subscribe: (/** @type {any} */ _onEvent, /** @type {any} */ onStatus) => {
      onStatus({ phase: "connected" });
      return () => {};
    },
    assetUrl: (/** @type {string} */ path) => `/web/${path}`,
    authState: () => "ready",
    renderAuthView: () => {},
    signOut: async () => {},
  };
  const root = doc.createElement("div");
  doc.body.appendChild(root);
  const app = boot(/** @type {any} */ (transport), { root, window: /** @type {any} */ (win) });
  await new Promise((resolve) => setTimeout(resolve, 0));
  win.flushFrames();
  const overlay = root.querySelector(".n-overlay");
  assert.ok(overlay, "overlay rendered");
  const content = overlay.childNodes[0];
  assert.ok(content.classList.contains("n-overlay-content"));
  const card = content.childNodes[0];
  assert.ok(card.classList.contains("n-box"));
  return { app, doc, overlay, card };
}

test("overlay css clamps modals to the viewport width", () => {
  assert.deepEqual(overlayPadding.map(minPx), [12, 12, 12, 12]);
  const content = rule(".n-overlay-content");
  assert.equal(content.get("min-width"), "0");
  assert.equal(content.get("max-width"), "100%");
  assert.equal(content.get("margin"), "auto");
  assert.equal(rule(".n-overlay-content > *").get("max-width"), "100%");
  assert.equal(rule("*,\n*::before,\n*::after").get("box-sizing"), "border-box");
});

test("overlay css fits the visual viewport height and scrolls inside", () => {
  const overlay = rule(".n-overlay");
  assert.equal(overlay.get("position"), "fixed");
  assert.equal(overlay.get("top"), "var(--n-vv-top, 0px)");
  assert.equal(overlay.get("height"), "var(--n-vvh, 100dvh)");
  assert.equal(overlay.get("overflow-y"), "auto");
  assert.equal(overlay.get("overflow-x"), "hidden");
  assert.equal(overlay.get("overscroll-behavior"), "contain");
  assert.equal(overlay.has("align-items"), false, "auto margins centre the modal so a tall one never overflows above the top");
  assert.equal(rule(".n-overlay-content").has("max-height"), false, "the modal keeps its height and the overlay scrolls, so its shadow is not clipped");
});

test("a wide modal shrinks to the phone width and keeps its width on desktop", async () => {
  const phone = await renderModal(WIDE, { width: 390, height: 844 });
  assert.equal(phone.card.style.getPropertyValue("width"), "520px");
  assert.equal(phone.card.style.getPropertyValue("max-width"), "", "no inline max-width overrides the stylesheet clamp");
  assert.equal(clampedWidth(390, 520), 366);
  phone.app.destroy();
  const desktop = await renderModal(WIDE, { width: 1280, height: 900 });
  assert.equal(desktop.card.style.getPropertyValue("width"), "520px");
  assert.equal(clampedWidth(1280, 520), 520);
  desktop.app.destroy();
});

test("a tall modal scrolls inside the overlay at phone size and above the keyboard", async () => {
  const phone = await renderModal(TALL, { width: 390, height: 844 });
  assert.ok(phone.overlay.classList.contains("n-scrollbar"));
  assert.ok(phone.overlay.classList.contains("is-dim"));
  assert.equal(phone.doc.documentElement.style.getPropertyValue("--n-vvh"), "844px");
  assert.equal(phone.card.style.getPropertyValue("height"), "1200px");
  assert.equal(phone.card.style.getPropertyValue("max-height"), "");
  assert.equal(clampedWidth(390, 460), 366);
  phone.app.destroy();
  const keyboard = await renderModal(TALL, { width: 390, height: 844, visualHeight: 500 });
  assert.equal(keyboard.doc.documentElement.style.getPropertyValue("--n-vvh"), "500px");
  keyboard.app.destroy();
});
