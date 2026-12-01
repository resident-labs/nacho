import { cx, h } from "./h.js";
import { icon } from "../icons.js";
import { codeBlock, renderMarkdown } from "../markdown.js";
import { formatBytes } from "./content.js";
import { fileExtensionBadge } from "./composer.js";

/**
 * @typedef {import("./h.js").VElement} VElement
 * @typedef {import("./index.js").RenderCtx} RenderCtx
 * @typedef {import("../types.js").FilePreviewNode} FilePreviewNode
 * @typedef {import("../state.js").FilePreviewState} FilePreviewState
 */

export const TEXT_PREVIEW_BYTES = 262144;
export const OFFICE_SIZE_LIMIT = 25 * 1024 * 1024;
const MIN_ZOOM = 1;
const MAX_ZOOM = 8;

/** @type {WeakMap<HTMLIFrameElement, { cleanup: () => void, loads: number }>} */
const frameBindings = new WeakMap();

/**
 * @param {number} scale
 * @returns {number}
 */
export function clampZoom(scale) {
  return Math.min(MAX_ZOOM, Math.max(MIN_ZOOM, scale));
}

/**
 * @param {string} name
 * @returns {string}
 */
export function fileExtension(name) {
  const dot = name.lastIndexOf(".");
  if (dot <= 0 || dot === name.length - 1) return "";
  return name.slice(dot + 1).toLowerCase();
}

/**
 * @param {string} url
 * @returns {string}
 */
export function downloadUrlFor(url) {
  return url.includes("?") ? `${url}&download=1` : `${url}?download=1`;
}

/**
 * @param {string | null | undefined} url
 * @returns {url is string}
 */
export function isSafePreviewUrl(url) {
  return typeof url === "string" && url.startsWith("/") && !url.startsWith("//") && !url.includes("\\");
}

/**
 * @typedef {{
 *   mode: "dark" | "light",
 *   bg: string,
 *   sidebar: string,
 *   raised: string,
 *   line: string,
 *   firm: string,
 *   selected: string,
 *   hover: string,
 *   focus: string,
 *   text: string,
 *   muted: string,
 *   shadow: string,
 * }} OfficeTheme
 */

/**
 * @param {Document} [doc]
 * @returns {OfficeTheme | undefined}
 */
export function readOfficeTheme(doc = document) {
  if (typeof globalThis.getComputedStyle !== "function" || !doc?.documentElement) return undefined;
  const styles = globalThis.getComputedStyle(doc.documentElement);
  /** @param {string} name @param {string} fallback */
  const token = (name, fallback) => styles.getPropertyValue(name).trim() || fallback;
  const mode = doc.documentElement.dataset?.theme === "light" ? "light" : "dark";
  const light = mode === "light";
  return {
    mode,
    bg: token("--nacho-canvas", light ? "#ffffff" : "#0e0f13"),
    sidebar: token("--nacho-panel", light ? "#f6f7f9" : "#12141a"),
    raised: token("--nacho-surface", light ? "#ffffff" : "#14161d"),
    line: token("--nacho-border", light ? "#e2e5ec" : "#262a36"),
    firm: token("--nacho-border-strong", light ? "#cfd5e1" : "#343949"),
    selected: token("--nacho-hover", light ? "#eef1f6" : "#1e222d"),
    hover: token("--nacho-hover", light ? "#eef1f6" : "#1e222d"),
    focus: token("--nacho-accent", "#ff6b2c"),
    text: token("--nacho-text", light ? "#14161d" : "#f2f4f8"),
    muted: token("--nacho-muted", light ? "#5e6678" : "#8e95a5"),
    shadow: light ? "rgba(0, 0, 0, 0.12)" : "rgba(0, 0, 0, 0.45)",
  };
}

/**
 * @param {unknown} data
 * @returns {{ type: "office:ready" } | { type: "office:rendered", id: number } | { type: "office:error", id: number } | { type: "office:close" } | null}
 */
export function parseFrameMessage(data) {
  if (!data || typeof data !== "object") return null;
  const msg = /** @type {Record<string, unknown>} */ (data);
  if (msg.type === "office:ready") return { type: "office:ready" };
  if (msg.type === "office:close") return { type: "office:close" };
  if (msg.type === "office:rendered" && typeof msg.id === "number") return { type: "office:rendered", id: msg.id };
  if (msg.type === "office:error" && typeof msg.id === "number") return { type: "office:error", id: msg.id };
  return null;
}

/**
 * @param {string} url
 * @param {string} name
 * @param {RenderCtx} ctx
 */
export async function downloadFile(url, name, ctx) {
  try {
    const response = await ctx.fetchFile(downloadUrlFor(url));
    if (!response.ok) throw new Error(`HTTP ${response.status}`);
    const blob = await response.blob();
    const blobUrl = URL.createObjectURL(blob);
    const link = document.createElement("a");
    link.href = blobUrl;
    link.download = name || "download";
    link.style.display = "none";
    document.body.appendChild(link);
    link.click();
    link.remove();
    setTimeout(() => URL.revokeObjectURL(blobUrl), 1000);
  } catch {
    ctx.toast(`Couldn't download ${name || "file"}.`, "danger");
  }
}

/**
 * @param {string} id
 * @param {string} url
 * @param {string} kind
 * @param {RenderCtx} ctx
 * @returns {FilePreviewState}
 */
function ensureEntry(id, url, kind, ctx) {
  const existing = ctx.state.filePreviews.get(id);
  if (existing && existing.url === url && existing.kind === kind) return existing;
  if (existing?.blobUrl) URL.revokeObjectURL(existing.blobUrl);
  /** @type {FilePreviewState} */
  const next = {
    url,
    kind,
    status: kind === "file" ? "ready" : "loading",
    zoom: 1,
    panX: 0,
    panY: 0,
  };
  ctx.state.filePreviews.set(id, next);
  return next;
}

/**
 * @param {string} id
 * @param {FilePreviewNode} node
 * @param {string} kind
 * @param {FilePreviewState} entry
 * @param {RenderCtx} ctx
 */
function startLoad(id, node, kind, entry, ctx) {
  if (kind === "file") return;
  if (kind === "frame" && !isSafePreviewUrl(node.preview_url)) {
    entry.status = "ready";
    return;
  }
  if (kind === "frame" && (node.size_bytes ?? 0) > OFFICE_SIZE_LIMIT) {
    entry.status = "too-large";
    return;
  }
  const url = node.url;
  const isCurrent = () => ctx.state.filePreviews.get(id) === entry;
  if (kind === "image" || kind === "pdf") {
    void ctx
      .fetchFile(url)
      .then(async (res) => {
        if (!res.ok) throw new Error(`HTTP ${res.status}`);
        const blob = await res.blob();
        if (!isCurrent()) return;
        entry.blobUrl = URL.createObjectURL(blob);
        entry.status = "ready";
        ctx.requestRender();
      })
      .catch(() => {
        if (!isCurrent()) return;
        entry.status = "error";
        ctx.requestRender();
      });
    return;
  }
  if (kind === "markdown" || kind === "code" || kind === "text") {
    void ctx
      .fetchFile(url, { headers: { Range: `bytes=0-${TEXT_PREVIEW_BYTES - 1}` } })
      .then(async (res) => {
        if (!res.ok && res.status !== 206 && res.status !== 416) throw new Error(`HTTP ${res.status}`);
        const text = res.status === 416 ? "" : await res.text();
        if (!isCurrent()) return;
        const range = res.headers.get("content-range") ?? "";
        const totalMatch = range.match(/\/(\d+)$/);
        const total = totalMatch ? Number(totalMatch[1]) : node.size_bytes ?? text.length;
        entry.text = text;
        entry.truncated = total > TEXT_PREVIEW_BYTES || res.status === 206 && total > TEXT_PREVIEW_BYTES;
        entry.status = "ready";
        ctx.requestRender();
      })
      .catch(() => {
        if (!isCurrent()) return;
        entry.status = "error";
        ctx.requestRender();
      });
    return;
  }
  if (kind === "frame") {
    void ctx
      .fetchFile(url)
      .then(async (res) => {
        if (!res.ok) throw new Error(`HTTP ${res.status}`);
        const buffer = await res.arrayBuffer();
        if (!isCurrent()) return;
        if (buffer.byteLength > OFFICE_SIZE_LIMIT) {
          entry.status = "too-large";
        } else {
          entry.buffer = buffer;
          entry.status = "ready";
        }
        ctx.requestRender();
      })
      .catch(() => {
        if (!isCurrent()) return;
        entry.status = "error";
        ctx.requestRender();
      });
  }
}

/**
 * @param {FilePreviewNode} node
 * @param {string} reason
 * @param {RenderCtx} ctx
 * @returns {VElement}
 */
function renderFallbackCard(node, reason, ctx) {
  return h("div", { class: "n-fp-card" }, [
    h("div", { class: "n-fp-badge" }, fileExtensionBadge(node.name)),
    h("div", { class: "n-fp-card-name" }, node.name),
    h("div", { class: "n-fp-card-meta" }, [
      node.size_bytes ? formatBytes(node.size_bytes) : "",
      node.size_bytes && reason ? " · " : "",
      reason,
    ]),
    h(
      "button",
      {
        type: "button",
        class: "n-btn n-btn-primary n-fp-download",
        on: { click: () => void downloadFile(node.url, node.name, ctx) },
      },
      [icon("download", 14, { class: "n-btn-glyph" }), h("span", { class: "n-btn-label" }, "Download")],
    ),
  ]);
}

/**
 * @param {FilePreviewNode} node
 * @param {FilePreviewState} entry
 * @param {RenderCtx} ctx
 * @returns {VElement}
 */
function renderImageStage(node, entry, ctx) {
  /** @type {Map<number, { x: number, y: number }>} */
  const pointers = new Map();
  let pinchDist = 0;
  let lastTap = 0;
  const setZoom = (/** @type {number} */ nextScale) => {
    const scale = clampZoom(nextScale);
    entry.zoom = scale;
    if (scale === 1) {
      entry.panX = 0;
      entry.panY = 0;
    }
    ctx.requestRender();
  };
  return h("div", { class: "n-fp-image-wrap" }, [
    h(
      "div",
      {
        class: cx("n-fp-image-stage", entry.zoom > 1 && "is-zoomed"),
        on: {
          wheel: (/** @type {WheelEvent} */ event) => {
            event.preventDefault();
            const factor = event.deltaY < 0 ? 1.2 : 1 / 1.2;
            setZoom(entry.zoom * factor);
          },
          dblclick: () => setZoom(entry.zoom > 1 ? 1 : 2.5),
          pointerdown: (/** @type {PointerEvent} */ event) => {
            const el = /** @type {HTMLElement} */ (event.currentTarget);
            el.setPointerCapture?.(event.pointerId);
            pointers.set(event.pointerId, { x: event.clientX, y: event.clientY });
            if (pointers.size === 2) {
              const [a, b] = Array.from(pointers.values());
              pinchDist = Math.hypot(a.x - b.x, a.y - b.y);
            }
          },
          pointermove: (/** @type {PointerEvent} */ event) => {
            const prev = pointers.get(event.pointerId);
            if (!prev) return;
            const next = { x: event.clientX, y: event.clientY };
            pointers.set(event.pointerId, next);
            if (pointers.size === 2) {
              const [a, b] = Array.from(pointers.values());
              const dist = Math.hypot(a.x - b.x, a.y - b.y);
              if (pinchDist > 0) setZoom(entry.zoom * (dist / pinchDist));
              pinchDist = dist;
              return;
            }
            if (entry.zoom > 1) {
              entry.panX += next.x - prev.x;
              entry.panY += next.y - prev.y;
              ctx.requestRender();
            }
          },
          pointerup: (/** @type {PointerEvent} */ event) => {
            pointers.delete(event.pointerId);
            if (pointers.size < 2) pinchDist = 0;
            if (pointers.size === 0 && event.pointerType === "touch") {
              if (event.timeStamp - lastTap < 300) {
                setZoom(entry.zoom > 1 ? 1 : 2.5);
                lastTap = 0;
              } else {
                lastTap = event.timeStamp;
              }
            }
          },
          pointercancel: (/** @type {PointerEvent} */ event) => {
            pointers.delete(event.pointerId);
            if (pointers.size < 2) pinchDist = 0;
          },
        },
      },
      h("img", {
        class: "n-fp-image",
        src: entry.blobUrl ?? "",
        alt: node.name,
        draggable: "false",
        style: { transform: `translate(${entry.panX}px, ${entry.panY}px) scale(${entry.zoom})` },
      }),
    ),
    h("div", { class: "n-fp-zoom", role: "group", "aria-label": "Image zoom" }, [
      h("button", { type: "button", class: "n-fp-zoom-btn", "aria-label": "Zoom out", title: "Zoom out", disabled: entry.zoom <= MIN_ZOOM, on: { click: () => setZoom(entry.zoom / 1.5) } }, "−"),
      h("button", { type: "button", class: "n-fp-zoom-fit", disabled: entry.zoom === 1, on: { click: () => setZoom(1) } }, entry.zoom === 1 ? "Fit" : `${Math.round(entry.zoom * 100)}%`),
      h("button", { type: "button", class: "n-fp-zoom-btn", "aria-label": "Zoom in", title: "Zoom in", disabled: entry.zoom >= MAX_ZOOM, on: { click: () => setZoom(entry.zoom * 1.5) } }, "+"),
    ]),
  ]);
}

/**
 * @param {HTMLIFrameElement} iframe
 * @param {FilePreviewNode} node
 * @param {FilePreviewState} entry
 * @param {RenderCtx} ctx
 */
function postBufferIfReady(iframe, node, entry, ctx) {
  if (!entry.frameReady || !entry.buffer || !iframe.contentWindow || entry.renderId) return;
  const buffer = entry.buffer.slice(0);
  const id = 1;
  entry.renderId = id;
  const theme = readOfficeTheme();
  /** @type {Record<string, unknown>} */
  const payload = { type: "office:render", id, kind: fileExtension(node.name), name: node.name, buffer };
  if (theme) payload.theme = theme;
  iframe.contentWindow.postMessage(payload, "*", [buffer]);
  ctx.requestRender();
}

/**
 * @param {HTMLIFrameElement} iframe
 */
function unbindFrame(iframe) {
  const binding = frameBindings.get(iframe);
  if (!binding) return;
  binding.cleanup();
  frameBindings.delete(iframe);
}

/**
 * @param {HTMLIFrameElement} iframe
 * @param {FilePreviewNode} node
 * @param {FilePreviewState} entry
 * @param {RenderCtx} ctx
 */
function bindFrame(iframe, node, entry, ctx) {
  const existing = frameBindings.get(iframe);
  if (existing) {
    postBufferIfReady(iframe, node, entry, ctx);
    return;
  }
  const onMessage = (/** @type {MessageEvent} */ event) => {
    if (event.source !== iframe.contentWindow || event.origin !== "null") return;
    const msg = parseFrameMessage(event.data);
    if (!msg) return;
    if (msg.type === "office:ready") {
      entry.frameReady = true;
      entry.renderId = undefined;
      postBufferIfReady(iframe, node, entry, ctx);
    } else if (msg.type === "office:rendered" && msg.id === entry.renderId) {
      entry.frameRendered = true;
      ctx.requestRender();
    } else if (msg.type === "office:error" && msg.id === entry.renderId) {
      entry.frameRendered = false;
      entry.status = "parse-failed";
      ctx.requestRender();
    } else if (msg.type === "office:close") {
      const dismiss = ctx.overlays[ctx.overlays.length - 1];
      if (dismiss) void ctx.dispatch(dismiss);
    }
  };
  window.addEventListener("message", onMessage);
  frameBindings.set(iframe, {
    cleanup: () => window.removeEventListener("message", onMessage),
    loads: 0,
  });
  postBufferIfReady(iframe, node, entry, ctx);
}

/**
 * @param {FilePreviewNode} node
 * @param {RenderCtx} ctx
 * @returns {VElement}
 */
export function renderFilePreview(node, ctx) {
  const kind = node.kind || "file";
  const prev = ctx.state.filePreviews.get(node.id);
  const isFresh = !prev || prev.url !== node.url || prev.kind !== kind;
  const entry = ensureEntry(node.id, node.url, kind, ctx);
  if (isFresh) startLoad(node.id, node, kind, entry, ctx);

  if (entry.status === "loading") {
    return h("div", { class: "n-fp n-fp-loading", role: "status" }, "Loading…");
  }
  if (entry.status === "too-large") {
    return h("div", { class: "n-fp" }, renderFallbackCard(node, `Files over ${formatBytes(OFFICE_SIZE_LIMIT)} cannot be previewed.`, ctx));
  }
  if (entry.status === "parse-failed") {
    return h("div", { class: "n-fp" }, renderFallbackCard(node, "Couldn't preview this file.", ctx));
  }
  if (entry.status === "error") {
    return h("div", { class: "n-fp" }, renderFallbackCard(node, "The file did not load.", ctx));
  }

  if (kind === "image") {
    return h("div", { class: "n-fp is-image" }, renderImageStage(node, entry, ctx));
  }
  if (kind === "markdown" || kind === "code" || kind === "text") {
    const text = entry.text ?? "";
    const showRendered = kind === "markdown" && node.rendered !== false;
    return h("div", { class: "n-fp is-text n-scrollbar" }, [
      entry.truncated
        ? h("div", { class: "n-fp-truncated" }, [
            h("span", null, `Showing the first ${formatBytes(TEXT_PREVIEW_BYTES)}.`),
            h("button", { type: "button", class: "n-fp-link", on: { click: () => void downloadFile(node.url, node.name, ctx) } }, "Download full file"),
          ])
        : null,
      showRendered
        ? h("div", { class: "n-fp-doc n-markdown" }, renderMarkdown(text, { copy: ctx.copyText }))
        : h("div", { class: "n-fp-code" }, codeBlock(text, kind === "markdown" ? "markdown" : fileExtension(node.name), ctx.copyText)),
    ]);
  }
  if (kind === "pdf") {
    return h("div", { class: "n-fp is-pdf" }, [
      h("iframe", { class: "n-fp-iframe", src: entry.blobUrl ?? "", title: node.name, referrerpolicy: "no-referrer" }),
      h("div", { class: "n-fp-pdf-bar" }, [
        h("span", null, "PDF preview unavailable on some mobile browsers."),
        h("button", { type: "button", class: "n-btn n-btn-secondary", on: { click: () => void downloadFile(node.url, node.name, ctx) } }, [
          icon("download", 13, { class: "n-btn-glyph" }),
          h("span", { class: "n-btn-label" }, "Download PDF"),
        ]),
      ]),
    ]);
  }
  if (kind === "frame" && isSafePreviewUrl(node.preview_url)) {
    return h("div", { class: "n-fp is-frame" }, [
      h("iframe", {
        key: `${node.id}:${node.preview_url}:${node.url}`,
        class: cx("n-fp-iframe", entry.frameRendered && "is-visible"),
        src: node.preview_url,
        title: node.name,
        sandbox: "allow-scripts",
        referrerpolicy: "no-referrer",
        on: {
          load: (/** @type {Event} */ event) => {
            const iframe = /** @type {HTMLIFrameElement} */ (event.currentTarget);
            const binding = frameBindings.get(iframe);
            if (!binding) return;
            binding.loads += 1;
            if (binding.loads > 1) {
              entry.frameReady = false;
              entry.frameRendered = false;
              entry.status = "parse-failed";
              ctx.requestRender();
            }
          },
        },
        hooks: {
          create: (el) => bindFrame(/** @type {HTMLIFrameElement} */ (el), node, entry, ctx),
          update: (el) => bindFrame(/** @type {HTMLIFrameElement} */ (el), node, entry, ctx),
          remove: (el) => unbindFrame(/** @type {HTMLIFrameElement} */ (el)),
        },
      }),
      !entry.frameRendered ? h("div", { class: "n-fp-loading-overlay", role: "status" }, "Loading…") : null,
    ]);
  }
  return h("div", { class: "n-fp" }, renderFallbackCard(node, "No preview for this file.", ctx));
}
