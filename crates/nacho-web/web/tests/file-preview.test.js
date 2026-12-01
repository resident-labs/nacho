import { test } from "node:test";
import assert from "node:assert/strict";

import { FakeEvent, installFakeDom } from "./fake-dom.js";
import { boot } from "../app.js";
import { fakeTransport, tick } from "./harness.js";
import {
  OFFICE_SIZE_LIMIT,
  TEXT_PREVIEW_BYTES,
  clampZoom,
  downloadUrlFor,
  fileExtension,
  isSafePreviewUrl,
  parseFrameMessage,
  readOfficeTheme,
} from "../render/file-preview.js";

test("file-preview helpers clamp zoom, build download URLs, and parse frame messages", () => {
  assert.equal(clampZoom(0.2), 1);
  assert.equal(clampZoom(2.5), 2.5);
  assert.equal(clampZoom(20), 8);
  assert.equal(fileExtension("deck.PPTX"), "pptx");
  assert.equal(fileExtension("Makefile"), "");
  assert.equal(downloadUrlFor("/files/att_1"), "/files/att_1?download=1");
  assert.equal(downloadUrlFor("/files/att_1?v=2"), "/files/att_1?v=2&download=1");
  assert.deepEqual(parseFrameMessage({ type: "office:ready" }), { type: "office:ready" });
  assert.deepEqual(parseFrameMessage({ type: "office:rendered", id: 3 }), { type: "office:rendered", id: 3 });
  assert.deepEqual(parseFrameMessage({ type: "office:error", id: 4 }), { type: "office:error", id: 4 });
  assert.deepEqual(parseFrameMessage({ type: "office:close" }), { type: "office:close" });
  assert.equal(parseFrameMessage({ type: "office:rendered" }), null);
  assert.equal(parseFrameMessage("bad"), null);
});

test("markdown file_preview fetches 256 KiB range and toggles rendered vs source", async () => {
  const { win, doc } = installFakeDom({ width: 1280 });
  /** @type {{ path: string, init: any }[]} */
  const calls = [];
  let rendered = true;
  const transport = fakeTransport({
    root: {
      type: "file_preview",
      id: "fp-md",
      url: "/files/att_md",
      name: "README.md",
      mime_type: "text/markdown",
      size_bytes: 24,
      kind: "markdown",
      rendered,
    },
  });
  transport.fetchFile = async (path, init) => {
    calls.push({ path, init });
    return new Response("# Heading\n\nHello **world**", {
      status: 206,
      headers: { "content-range": "bytes 0-25/26" },
    });
  };
  const root = doc.createElement("div");
  doc.body.appendChild(root);
  const app = boot(/** @type {any} */ (transport), { root, window: /** @type {any} */ (win) });
  await tick();
  win.flushFrames();
  await tick();
  win.flushFrames();

  assert.equal(calls.length, 1);
  assert.equal(calls[0].path, "/files/att_md");
  assert.equal(calls[0].init.headers.Range, `bytes=0-${TEXT_PREVIEW_BYTES - 1}`);
  assert.ok(root.querySelector(".n-fp-doc.n-markdown"));
  assert.equal(root.querySelector(".n-fp-code"), null);

  rendered = false;
  transport.fetchSnapshot = async () => ({
    root: {
      type: "file_preview",
      id: "fp-md",
      url: "/files/att_md",
      name: "README.md",
      mime_type: "text/markdown",
      size_bytes: 24,
      kind: "markdown",
      rendered,
    },
  });
  await app.refresh();
  win.flushFrames();
  assert.ok(root.querySelector(".n-fp-code"));
  app.destroy();
});

test("image file_preview fetches blob URL and supports zoom controls", async () => {
  const { win, doc } = installFakeDom({ width: 1280 });
  const transport = fakeTransport({
    root: {
      type: "file_preview",
      id: "fp-img",
      url: "/files/att_img",
      name: "chart.png",
      mime_type: "image/png",
      size_bytes: 16,
      kind: "image",
      rendered: true,
    },
  });
  transport.fetchFile = async () => new Response(new Uint8Array([137, 80, 78, 71]), { status: 200 });
  const root = doc.createElement("div");
  doc.body.appendChild(root);
  const app = boot(/** @type {any} */ (transport), { root, window: /** @type {any} */ (win) });
  await tick();
  win.flushFrames();
  await tick();
  win.flushFrames();

  const imgEl = root.querySelector(".n-fp-image");
  assert.ok(imgEl);
  assert.ok(imgEl.getAttribute("src")?.startsWith("blob:"));
  const zoomBtns = root.querySelectorAll(".n-fp-zoom-btn");
  assert.equal(zoomBtns.length, 2);
  zoomBtns[1].dispatchEvent(new FakeEvent("click", { bubbles: true }));
  win.flushFrames();
  assert.equal(root.querySelector(".n-fp-zoom-fit")?.textContent, "150%");
  app.destroy();
});

test("frame file_preview rejects files over 25 MiB with fallback download card", async () => {
  const { win, doc } = installFakeDom({ width: 1280 });
  const transport = fakeTransport({
    root: {
      type: "file_preview",
      id: "fp-big",
      url: "/files/att_big",
      name: "huge.pptx",
      mime_type: "application/vnd.openxmlformats-officedocument.presentationml.presentation",
      size_bytes: OFFICE_SIZE_LIMIT + 1,
      kind: "frame",
      rendered: true,
      preview_url: "/preview/office.html",
    },
  });
  let fetched = false;
  transport.fetchFile = async () => {
    fetched = true;
    return new Response(new Uint8Array(), { status: 200 });
  };
  const root = doc.createElement("div");
  doc.body.appendChild(root);
  const app = boot(/** @type {any} */ (transport), { root, window: /** @type {any} */ (win) });
  await tick();
  win.flushFrames();

  assert.equal(fetched, false);
  assert.ok(root.querySelector(".n-fp-card"));
  assert.equal(root.querySelector(".n-fp-badge")?.textContent, "PPTX");
  app.destroy();
});

test("image node with /files/ URL fetches through transport.fetchFile", async () => {
  const { win, doc } = installFakeDom({ width: 1280 });
  /** @type {string[]} */
  const fetched = [];
  const transport = fakeTransport({
    root: {
      type: "image",
      id: "authed-thumb",
      source: { kind: "url", url: "/files/att_thumb" },
      alt: "Thumb",
    },
  });
  transport.fetchFile = async (path) => {
    fetched.push(path);
    return new Response(new Uint8Array([1, 2, 3]), { status: 200 });
  };
  const root = doc.createElement("div");
  doc.body.appendChild(root);
  const app = boot(/** @type {any} */ (transport), { root, window: /** @type {any} */ (win) });
  await tick();
  win.flushFrames();
  await tick();
  win.flushFrames();

  assert.deepEqual(fetched, ["/files/att_thumb"]);
  const imgEl = root.querySelector(".n-img-el");
  assert.ok(imgEl);
  assert.ok(imgEl.getAttribute("src")?.startsWith("blob:"));
  app.destroy();
});

test("frame file_preview rejects unsafe preview_url values and falls back to download card", async () => {
  assert.equal(isSafePreviewUrl("/preview/office.html"), true);
  assert.equal(isSafePreviewUrl("https://evil.example/office.html"), false);
  assert.equal(isSafePreviewUrl("//evil.example/office.html"), false);
  assert.equal(isSafePreviewUrl("/preview\\evil.html"), false);
  assert.equal(isSafePreviewUrl(""), false);
  assert.equal(isSafePreviewUrl(null), false);

  for (const badUrl of ["https://evil.example/office.html", "//evil.example/office.html"]) {
    const { win, doc } = installFakeDom({ width: 1280 });
    let fetched = 0;
    const transport = fakeTransport({
      root: {
        type: "file_preview",
        id: "fp-unsafe",
        url: "/files/att_1",
        name: "slides.pptx",
        size_bytes: 1024,
        kind: "frame",
        preview_url: badUrl,
      },
    });
    transport.fetchFile = async () => {
      fetched += 1;
      return new Response(new Uint8Array([1, 2]), { status: 200 });
    };
    const root = doc.createElement("div");
    doc.body.appendChild(root);
    const app = boot(/** @type {any} */ (transport), { root, window: /** @type {any} */ (win) });
    await tick();
    win.flushFrames();
    assert.equal(fetched, 0);
    assert.equal(root.querySelector("iframe"), null);
    assert.ok(root.querySelector(".n-fp-card"));
    app.destroy();
  }
});

test("frame file_preview sends structured OfficeTheme, reloads on url change, and cleans up message listener", async () => {
  const { win, doc } = installFakeDom({ width: 1280 });
  const prevGetComputedStyle = globalThis.getComputedStyle;
  globalThis.getComputedStyle = /** @type {any} */ (() => ({
    getPropertyValue: (name) => (name === "--nacho-accent" ? "#123456" : ""),
  }));
  try {
    const theme = readOfficeTheme(/** @type {any} */ (doc));
    assert.ok(theme && typeof theme === "object");
    assert.equal(theme.mode, "dark");
    assert.equal(theme.focus, "#123456");
    for (const key of ["mode", "bg", "sidebar", "raised", "line", "firm", "selected", "hover", "focus", "text", "muted", "shadow"]) {
      assert.equal(typeof /** @type {any} */ (theme)[key], "string");
    }

    let currentUrl = "/files/att_deck1";
    let currentName = "deck1.pptx";
    const transport = fakeTransport({ root: null });
    transport.fetchSnapshot = async () => ({
      root: {
        type: "file_preview",
        id: "fp-office",
        url: currentUrl,
        name: currentName,
        size_bytes: 16,
        kind: "frame",
        preview_url: "/preview/office.html",
      },
    });
    transport.fetchFile = async () => new Response(new Uint8Array([80, 75, 3, 4]), { status: 200 });

    const root = doc.createElement("div");
    doc.body.appendChild(root);
    const app = boot(/** @type {any} */ (transport), { root, window: /** @type {any} */ (win) });
    await tick();
    win.flushFrames();
    await tick();
    win.flushFrames();

    const iframe1 = root.querySelector("iframe");
    assert.ok(iframe1);
    assert.equal(win.listeners.get("message")?.size, 1);

    /** @type {any[]} */
    const posted = [];
    const fakeWin1 = {
      postMessage: (msg, targetOrigin, transfer) => posted.push({ msg, targetOrigin, transfer }),
    };
    iframe1.contentWindow = fakeWin1;
    win.dispatchEvent(new FakeEvent("message", { origin: "null", source: fakeWin1, data: { type: "office:ready" } }));
    assert.equal(posted.length, 1);
    assert.equal(posted[0].msg.type, "office:render");
    assert.equal(posted[0].msg.kind, "pptx");
    assert.equal(typeof posted[0].msg.theme, "object");
    assert.equal(posted[0].msg.theme.focus, "#123456");

    currentUrl = "/files/att_deck2";
    currentName = "deck2.pptx";
    await app.refresh();
    win.flushFrames();
    await tick();
    win.flushFrames();

    const iframe2 = root.querySelector("iframe");
    assert.ok(iframe2);
    assert.notEqual(iframe2, iframe1, "switching file url must mount a fresh iframe");
    assert.equal(win.listeners.get("message")?.size, 1, "old window message listener must be cleaned up");

    app.destroy();
  } finally {
    globalThis.getComputedStyle = prevGetComputedStyle;
  }
});

test("frame file_preview keeps iframe at child index 0 before and after office:rendered", async () => {
  const { win, doc } = installFakeDom({ width: 1280 });
  const transport = fakeTransport({
    root: {
      type: "file_preview",
      id: "fp-office-pin",
      url: "/files/att_pptx",
      name: "deck.pptx",
      size_bytes: 16,
      kind: "frame",
      preview_url: "/preview/office.html",
    },
  });
  transport.fetchFile = async () => new Response(new Uint8Array([80, 75, 3, 4]), { status: 200 });

  const root = doc.createElement("div");
  doc.body.appendChild(root);
  const app = boot(/** @type {any} */ (transport), { root, window: /** @type {any} */ (win) });
  await tick();
  win.flushFrames();
  await tick();
  win.flushFrames();

  const frameBox = root.querySelector(".n-fp.is-frame");
  assert.ok(frameBox);
  const iframeBefore = frameBox.children[0];
  assert.equal(iframeBefore?.tagName, "IFRAME");
  assert.equal(frameBox.children.length, 2);
  assert.ok(frameBox.children[1].classList.contains("n-fp-loading-overlay"));

  /** @type {any[]} */
  const posted = [];
  const fakeWin = {
    postMessage: (msg, targetOrigin, transfer) => posted.push({ msg, targetOrigin, transfer }),
  };
  iframeBefore.contentWindow = fakeWin;
  win.dispatchEvent(new FakeEvent("message", { origin: "null", source: fakeWin, data: { type: "office:ready" } }));
  win.flushFrames();
  assert.equal(posted.length, 1);
  assert.equal(posted[0].msg.buffer.byteLength, 4);

  win.dispatchEvent(
    new FakeEvent("message", { origin: "null", source: fakeWin, data: { type: "office:rendered", id: posted[0].msg.id } }),
  );
  win.flushFrames();

  assert.equal(frameBox.children.length, 1);
  assert.equal(frameBox.children[0], iframeBefore, "iframe must remain child 0 without being moved");
  assert.ok(iframeBefore.classList.contains("is-visible"));
  assert.equal(root.querySelector(".n-fp-loading-overlay"), null);

  win.dispatchEvent(new FakeEvent("message", { origin: "null", source: fakeWin, data: { type: "office:ready" } }));
  assert.equal(posted.length, 2);
  assert.equal(posted[1].msg.buffer.byteLength, 4, "buffer copy keeps original ArrayBuffer intact for re-post");

  app.destroy();
});

test("image node adds is-auto only when width and height are omitted", async () => {
  const { win, doc } = installFakeDom({ width: 1280 });
  const transport = fakeTransport({
    root: {
      type: "row",
      gap: 8,
      children: [
        { type: "image", id: "auto-img", source: { kind: "url", url: "https://example.com/a.png" }, alt: "Auto" },
        {
          type: "image",
          id: "sized-img",
          source: { kind: "url", url: "https://example.com/b.png" },
          alt: "Sized",
          width: 120,
        },
      ],
    },
  });
  const root = doc.createElement("div");
  doc.body.appendChild(root);
  const app = boot(/** @type {any} */ (transport), { root, window: /** @type {any} */ (win) });
  await tick();
  win.flushFrames();

  const imgs = root.querySelectorAll(".n-img");
  assert.equal(imgs.length, 2);
  assert.equal(imgs[0].classList.contains("is-auto"), true);
  assert.equal(imgs[1].classList.contains("is-auto"), false);
  app.destroy();
});
