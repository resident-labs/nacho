import { cx, h, memo, px } from "./h.js";
import { icon } from "../icons.js";
import { codeBlock, renderMarkdown } from "../markdown.js";
import { parseHexColor, toneBadge, toneDot, toneFg } from "../theme.js";

/**
 * @typedef {import("./h.js").VNode} VNode
 * @typedef {import("./h.js").VElement} VElement
 * @typedef {import("./index.js").RenderCtx} RenderCtx
 * @typedef {import("../types.js").UiNode} UiNode
 * @typedef {import("../types.js").TextSize} TextSize
 * @typedef {import("../types.js").ImageNode} ImageNode
 * @typedef {import("../types.js").ImageSourceSpec} ImageSourceSpec
 * @typedef {import("../types.js").DiffViewNode} DiffViewNode
 * @typedef {import("../types.js").ImageAttachment} ImageAttachment
 */

const SELECTABLE_SIZES = /** @type {Record<TextSize, [number, number]>} */ ({
  xs: [12, 17],
  sm: [13, 19],
  base: [13.5, 20.5],
  lg: [17, 23],
  xl: [26, 32],
});

const RICH_SIZES = /** @type {Record<TextSize, [number, number]>} */ ({
  xs: [12, 16],
  sm: [13, 18],
  base: [14, 20],
  lg: [18, 24],
  xl: [28, 34],
});

const WEIGHTS = { normal: "400", medium: "500", semibold: "600", bold: "700" };

const SAFE_IMAGE_URL = /^(https?:|data:image\/|blob:|\/(?!\/)|\.{1,2}\/)/i;

/**
 * @param {number} bytes
 * @returns {string}
 */
export function formatBytes(bytes) {
  if (bytes >= 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
  if (bytes >= 1024) return `${Math.ceil(bytes / 1024)} KB`;
  return `${bytes} B`;
}

/**
 * @param {ImageSourceSpec} source
 * @param {RenderCtx} ctx
 * @returns {string | null}
 */
export function imageSourceUrl(source, ctx) {
  switch (source.kind) {
    case "url":
      return SAFE_IMAGE_URL.test(source.url.trim()) ? source.url.trim() : null;
    case "asset":
      return ctx.assetUrl(`assets/${source.name.replace(/^.*\//, "")}`);
    case "base64":
      return /^image\/[\w.+-]+$/i.test(source.mime_type) ? `data:${source.mime_type};base64,${source.data_base64.trim()}` : null;
    default:
      return null;
  }
}

/**
 * @param {ImageAttachment} attachment
 * @returns {string | null}
 */
export function attachmentUrl(attachment) {
  return /^image\/[\w.+-]+$/i.test(attachment.mime_type) ? `data:${attachment.mime_type};base64,${attachment.data_base64.trim()}` : null;
}

/** @type {Record<string, (event: Event) => void>} */
const IMAGE_EVENTS = {
  load: (event) => /** @type {Element} */ (event.currentTarget).classList.add("is-loaded"),
  error: (event) => /** @type {Element} */ (event.currentTarget).classList.add("is-error"),
};

/**
 * @param {string} url
 * @param {RenderCtx} ctx
 * @returns {{ src: string | null, loading: boolean }}
 */
function resolveAuthedImage(url, ctx) {
  const cached = ctx.state.fileBlobCache.get(url);
  if (cached) {
    return { src: cached.status === "ready" ? cached.blobUrl ?? null : null, loading: cached.status === "loading" };
  }
  ctx.state.fileBlobCache.set(url, { status: "loading" });
  void ctx
    .fetchFile(url)
    .then(async (res) => {
      if (!res.ok) throw new Error(`HTTP ${res.status}`);
      const blob = await res.blob();
      const blobUrl = URL.createObjectURL(blob);
      ctx.state.fileBlobCache.set(url, { status: "ready", blobUrl });
      ctx.requestRender();
    })
    .catch(() => {
      ctx.state.fileBlobCache.set(url, { status: "error" });
      ctx.requestRender();
    });
  return { src: null, loading: true };
}

/**
 * @param {ImageNode} node
 * @param {RenderCtx} ctx
 * @returns {VElement}
 */
function renderImage(node, ctx) {
  const rawSrc = imageSourceUrl(node.source, ctx);
  const authed = node.source.kind === "url" && rawSrc !== null && rawSrc.startsWith("/files/");
  const resolved = authed ? resolveAuthedImage(rawSrc, ctx) : { src: rawSrc, loading: false };
  const src = resolved.src;
  const name = node.alt?.trim() || "Image";
  const zoom = node.lightbox && src !== null;
  const autoSize = node.width == null && node.height == null;
  return h(
    "span",
    {
      class: cx("n-img", zoom && "is-zoomable", autoSize && "is-auto"),
      style: { width: px(node.width), height: px(node.height), "border-radius": px(node.radius) },
      role: zoom ? "button" : undefined,
      tabindex: zoom ? "0" : undefined,
      "aria-label": zoom ? `Open ${name}` : undefined,
      on: zoom
        ? {
            click: (/** @type {MouseEvent} */ event) => {
              event.stopPropagation();
              ctx.openLightbox([{ src, name }], 0);
            },
            keydown: (/** @type {KeyboardEvent} */ event) => {
              if (event.key === "Enter" || event.key === " ") {
                event.preventDefault();
                ctx.openLightbox([{ src, name }], 0);
              }
            },
          }
        : {},
    },
    [
      src === null
        ? null
        : h("img", {
            key: src,
            class: "n-img-el",
            src,
            alt: node.alt ?? "",
            loading: "lazy",
            decoding: "async",
            style: { "object-fit": (node.fit ?? "contain").replace("_", "-") },
            on: IMAGE_EVENTS,
          }),
      h("span", { class: cx("n-img-fallback", src === null && !resolved.loading && "is-shown") }, icon("image-off", 16)),
    ],
  );
}

/**
 * @param {DiffViewNode} node
 * @returns {VElement}
 */
function renderDiff(node) {
  return h("div", { class: "n-diff" }, [
    h("div", { class: "n-diff-head" }, [
      h("div", { class: "n-diff-file" }, [icon("file-code", 14), h("span", { class: "n-diff-path", title: node.path }, node.path)]),
      h("div", { class: "n-diff-stats" }, [
        h("span", { class: "n-add" }, `+${node.additions ?? 0}`),
        h("span", { class: "n-del" }, `-${node.deletions ?? 0}`),
      ]),
    ]),
    h(
      "div",
      { class: "n-diff-body n-scrollbar" },
      h(
        "div",
        { class: "n-diff-lines" },
        (node.lines ?? []).map((line) => {
          const kind = line.kind ?? "context";
          return h("div", { class: `n-diff-line is-${kind}` }, [
            h("span", { class: "n-diff-no" }, line.line_no === null || line.line_no === undefined ? "" : String(line.line_no)),
            h("span", { class: "n-diff-sigil" }, kind === "add" ? "+" : kind === "remove" ? "-" : " "),
            h("span", { class: "n-diff-text" }, line.text),
          ]);
        }),
      ),
    ),
  ]);
}

/**
 * @param {string | null | undefined} label
 * @param {number | null | undefined} size
 * @param {RenderCtx} ctx
 * @returns {VElement}
 */
export function spinner(label, size, ctx) {
  const dim = Math.max(size ?? 20, 14);
  const text = label?.trim();
  return h("div", { class: "n-spinner", role: "status" }, [
    h("img", { class: "n-spinner-img", src: ctx.assetUrl("assets/nacho-spinner.webp"), alt: "", width: dim, height: dim, style: { width: px(dim), height: px(dim) } }),
    text ? h("span", { class: "n-spinner-label" }, text) : h("span", { class: "n-sr-only" }, "Loading"),
  ]);
}

/**
 * @param {UiNode} node
 * @param {RenderCtx} ctx
 * @returns {VNode}
 */
export function renderContentNode(node, ctx) {
  switch (node.type) {
    case "text":
      return h("div", { class: cx("n-text", node.bold && "is-bold"), style: { color: toneFg(node.tone) } }, node.value);
    case "selectable_text": {
      const [size, line] = SELECTABLE_SIZES[node.size ?? "sm"] ?? SELECTABLE_SIZES.sm;
      return h("div", { class: "n-selectable", style: { color: toneFg(node.tone), "font-size": px(size), "line-height": px(line) } }, node.value);
    }
    case "rich_text": {
      const custom = node.size_px ? Math.min(96, Math.max(8, node.size_px)) : null;
      const [size, line] = custom ? [custom, custom * 1.35] : RICH_SIZES[node.size ?? "sm"] ?? RICH_SIZES.sm;
      const weight = node.weight ? WEIGHTS[node.weight] : node.bold ? (node.size === "xl" ? "500" : "600") : undefined;
      return h(
        "div",
        {
          class: cx("n-rich", node.mono && "is-mono"),
          style: { color: parseHexColor(node.color) ?? toneFg(node.tone), "font-size": px(size), "line-height": px(line), "font-weight": weight },
        },
        node.value,
      );
    }
    case "markdown":
      return memo(undefined, [node.content], () => h("div", { class: "n-markdown" }, renderMarkdown(node.content, { copy: ctx.copyText })));
    case "icon":
      return icon(node.name, node.size ?? 16, { color: parseHexColor(node.color) ?? toneFg(node.tone) });
    case "image":
      return renderImage(node, ctx);
    case "avatar": {
      const size = node.size ?? 24;
      return h("img", {
        class: "n-avatar",
        src: ctx.assetUrl("assets/nacho-logo.png"),
        alt: "",
        style: { width: px(size), height: px(size), "border-radius": px(node.rounded ?? (size >= 40 ? 12 : 6)) },
      });
    }
    case "status_dot": {
      const size = node.size ?? 8;
      return h("span", { class: "n-dot", style: { width: px(size), height: px(size), background: toneDot(node.tone) } });
    }
    case "badge": {
      const colors = toneBadge(node.tone);
      const bordered = (node.tone ?? "default") === "default" || node.tone === "muted";
      return h("span", { class: cx("n-badge", bordered && "is-bordered"), style: { color: colors.fg, background: colors.bg } }, node.label);
    }
    case "code":
      return codeBlock(node.value, node.language?.trim() ?? "", ctx.copyText);
    case "diff_view":
      return renderDiff(node);
    case "key_value":
      return h("div", { class: "n-kv" }, [h("span", { class: "n-kv-key" }, node.key), h("span", { class: "n-kv-value" }, node.value)]);
    case "progress": {
      const ratio = node.max === 0 ? 0 : Math.min(1, Math.max(0, node.value / node.max));
      return h("div", { class: "n-progress" }, [
        h("div", { class: "n-progress-head" }, [h("span", null, node.label ?? "Progress"), h("span", { class: "n-mono" }, `${node.value}/${node.max}`)]),
        h(
          "div",
          { class: "n-progress-track", role: "progressbar", "aria-valuemin": "0", "aria-valuemax": String(node.max), "aria-valuenow": String(node.value) },
          h("div", { class: "n-progress-fill", style: { width: `${ratio * 100}%` } }),
        ),
      ]);
    }
    case "spinner":
      return spinner(node.label, node.size, ctx);
    case "image_gallery": {
      const size = node.thumb_size ?? 72;
      const entries = (node.images ?? []).flatMap((image) => {
        const src = attachmentUrl(image);
        return src ? [{ src, name: image.name, sizeBytes: image.size_bytes }] : [];
      });
      return h(
        "div",
        { class: "n-gallery" },
        entries.map((entry, index) =>
          h(
            "button",
            {
              type: "button",
              class: "n-thumb",
              style: { width: px(size), height: px(size) },
              title: entry.name,
              "aria-label": `Open ${entry.name}`,
              on: {
                click: (/** @type {MouseEvent} */ event) => {
                  event.stopPropagation();
                  ctx.openLightbox(entries, index);
                },
              },
            },
            h("img", { src: entry.src, alt: "", loading: "lazy", decoding: "async" }),
          ),
        ),
      );
    }
    default:
      return h("div", { hidden: true });
  }
}
