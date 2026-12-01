import { cx, h } from "./h.js";
import { renderChildren } from "./index.js";
import { icon } from "../icons.js";
import { keepFocus } from "./controls.js";
import { clearComposerFields, fieldState } from "../state.js";
import { handleSuggestKey, renderSuggestMenu, trackSuggest } from "./suggest.js";

/**
 * @typedef {import("./h.js").VElement} VElement
 * @typedef {import("./index.js").RenderCtx} RenderCtx
 * @typedef {import("../types.js").ComposerNode} ComposerNode
 * @typedef {import("../state.js").ClientState} ClientState
 * @typedef {import("../state.js").PendingImage} PendingImage
 */

export const MAX_IMAGE_BYTES = 10 * 1024 * 1024;
export const MAX_ATTACHMENTS = 10;
const ACCEPTED_TYPES = ["image/png", "image/jpeg", "image/webp", "image/gif"];
const LINE_HEIGHT = 20;
const MIN_ROWS = 2;
const MAX_ROWS = 6;

/**
 * @param {File} file
 * @returns {Promise<string>}
 */
function readBase64(file) {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => {
      const result = String(reader.result ?? "");
      resolve(result.slice(result.indexOf(",") + 1));
    };
    reader.onerror = () => reject(reader.error);
    reader.readAsDataURL(file);
  });
}

/**
 * @param {{ type: string, size: number }} file
 * @returns {boolean}
 */
export function acceptsImage(file) {
  return ACCEPTED_TYPES.includes(file.type) && file.size > 0 && file.size <= MAX_IMAGE_BYTES;
}

/**
 * @param {string} fieldId
 * @param {File[]} files
 * @param {RenderCtx} ctx
 */
async function addFiles(fieldId, files, ctx) {
  const list = ctx.state.attachments.get(fieldId) ?? [];
  const accepted = files.filter(acceptsImage).slice(0, Math.max(0, MAX_ATTACHMENTS - list.length));
  if (accepted.length < files.length) ctx.toast("Images must be PNG, JPEG, WebP or GIF under 10 MB, up to 10 per message.", "danger");
  for (const file of accepted) {
    const data = await readBase64(file).catch(() => null);
    if (data === null) continue;
    const id = `img_${ctx.state.nextAttachmentId}`;
    ctx.state.nextAttachmentId += 1;
    const ext = file.type.split("/")[1] === "jpeg" ? "jpg" : file.type.split("/")[1];
    const current = ctx.state.attachments.get(fieldId) ?? [];
    current.push({
      attachment: { id, name: file.name || `image.${ext}`, mime_type: file.type, size_bytes: file.size, data_base64: data },
      url: URL.createObjectURL(file),
    });
    ctx.state.attachments.set(fieldId, current);
  }
  ctx.requestRender();
}

/**
 * @param {DataTransfer | null} transfer
 * @returns {File[]}
 */
function imageFiles(transfer) {
  if (!transfer) return [];
  return Array.from(transfer.files).filter((file) => file.type.startsWith("image/"));
}

/**
 * @param {HTMLTextAreaElement} el
 */
function autoGrow(el) {
  el.style.height = "auto";
  const height = Math.min(Math.max(el.scrollHeight, LINE_HEIGHT * MIN_ROWS), LINE_HEIGHT * MAX_ROWS);
  el.style.height = `${height}px`;
  el.style.overflowY = el.scrollHeight > LINE_HEIGHT * MAX_ROWS ? "auto" : "hidden";
}

/**
 * @param {ComposerNode} node
 * @param {RenderCtx} ctx
 * @returns {VElement}
 */
export function renderComposer(node, ctx) {
  const fieldId = node.field_id;
  const entry = fieldState(ctx.state, fieldId);
  const supports = Boolean(node.supports_attachments);
  ctx.state.composerSupports.set(fieldId, supports);
  const pending = ctx.state.attachments.get(fieldId) ?? [];
  const hint = node.attachment_hint?.trim() || undefined;
  const groups = node.suggest ?? [];
  const suggesting = groups.length > 0;
  const track = (/** @type {Event} */ event) => trackSuggest(/** @type {HTMLTextAreaElement} */ (event.currentTarget), fieldId, groups, ctx);
  const submit = () => {
    const text = entry.value.trim();
    const images = pending.map((item) => item.attachment);
    if (text === "" && images.length === 0) return;
    if (images.length === 0 || supports) clearComposerFields(ctx.state, [fieldId]);
    /** @type {Record<string, unknown>} */
    const payload = { text };
    if (images.length > 0) payload.images = images;
    ctx.armTailFollow();
    ctx.requestRender();
    void ctx.dispatch({ surface_id: fieldId, plugin_id: node.plugin_id ?? "", service: node.service ?? "", action_id: node.action_id, payload });
  };
  /** @param {HTMLTextAreaElement} el */
  const sync = (el) => {
    if (el.value !== entry.value) el.value = entry.value;
    autoGrow(el);
  };
  const lightboxEntries = pending.map((item) => ({ src: item.url, name: item.attachment.name, sizeBytes: item.attachment.size_bytes }));
  return h(
    "div",
    {
      class: "n-composer",
      on: {
        dragover: (/** @type {DragEvent} */ event) => {
          if (!event.dataTransfer?.types.includes("Files")) return;
          event.preventDefault();
          /** @type {Element} */ (event.currentTarget).classList.add("is-drop");
        },
        dragleave: (/** @type {DragEvent} */ event) => {
          const target = /** @type {Element} */ (event.currentTarget);
          if (!(event.relatedTarget instanceof Node) || !target.contains(event.relatedTarget)) target.classList.remove("is-drop");
        },
        drop: (/** @type {DragEvent} */ event) => {
          const files = imageFiles(event.dataTransfer);
          /** @type {Element} */ (event.currentTarget).classList.remove("is-drop");
          if (files.length === 0) return;
          event.preventDefault();
          void addFiles(fieldId, files, ctx);
        },
      },
    },
    [
      pending.length > 0
        ? h(
            "div",
            { class: "n-tray" },
            pending.map((item, index) =>
              h("div", { key: item.attachment.id, class: "n-tray-thumb" }, [
                h(
                  "button",
                  {
                    type: "button",
                    class: "n-tray-open",
                    title: item.attachment.name,
                    "aria-label": `Preview ${item.attachment.name}`,
                    on: { click: () => ctx.openLightbox(lightboxEntries, index) },
                  },
                  h("img", { src: item.url, alt: "" }),
                ),
                h(
                  "button",
                  {
                    type: "button",
                    class: "n-tray-remove",
                    "aria-label": `Remove ${item.attachment.name}`,
                    title: "Remove",
                    on: {
                      mousedown: keepFocus,
                      click: (/** @type {MouseEvent} */ event) => {
                        event.stopPropagation();
                        URL.revokeObjectURL(item.url);
                        ctx.state.attachments.set(
                          fieldId,
                          pending.filter((other) => other.attachment.id !== item.attachment.id),
                        );
                        ctx.requestRender();
                      },
                    },
                  },
                  icon("x", 11),
                ),
              ]),
            ),
          )
        : null,
      pending.length > 0 && !supports
        ? h("div", { class: "n-vision-warning", role: "status" }, [icon("triangle-alert", 12), h("span", null, hint ?? "Selected model does not support images")])
        : null,
      h("textarea", {
        class: "n-composer-input",
        rows: MIN_ROWS,
        placeholder: node.placeholder ?? "",
        "aria-label": node.placeholder || "Message",
        enterkeyhint: ctx.viewport.coarse ? "enter" : "send",
        "data-field": fieldId,
        on: {
          input: (/** @type {Event} */ event) => {
            const el = /** @type {HTMLTextAreaElement} */ (event.currentTarget);
            entry.value = el.value;
            entry.dirty = true;
            autoGrow(el);
            if (suggesting) track(event);
          },
          keydown: (/** @type {KeyboardEvent} */ event) => {
            if (suggesting && handleSuggestKey(event, fieldId, groups, ctx)) return;
            if (event.key !== "Enter" || event.shiftKey || event.isComposing || ctx.viewport.coarse) return;
            event.preventDefault();
            submit();
          },
          keyup: suggesting ? track : undefined,
          click: suggesting ? track : undefined,
          focus: suggesting ? track : undefined,
          blur: suggesting
            ? (/** @type {FocusEvent} */ event) => {
                if (!ctx.state.suggest?.pressed) track(event);
              }
            : undefined,
          paste: (/** @type {ClipboardEvent} */ event) => {
            const files = imageFiles(event.clipboardData);
            if (files.length === 0) return;
            event.preventDefault();
            void addFiles(fieldId, files, ctx);
          },
        },
        hooks: { create: sync, update: sync },
      }),
      h("div", { class: "n-composer-footer" }, [
        h("div", { class: "n-composer-left" }, [
          h("input", {
            type: "file",
            class: "n-file-input",
            accept: ACCEPTED_TYPES.join(","),
            multiple: true,
            tabindex: "-1",
            "aria-hidden": "true",
            "data-attach": fieldId,
            on: {
              change: (/** @type {Event} */ event) => {
                const input = /** @type {HTMLInputElement} */ (event.currentTarget);
                const files = Array.from(input.files ?? []);
                input.value = "";
                if (files.length > 0) void addFiles(fieldId, files, ctx);
              },
            },
          }),
          h(
            "button",
            {
              type: "button",
              class: cx("n-btn", "n-btn-icon", "is-icon-only", "n-attach"),
              title: hint ?? "Attach images",
              "aria-label": hint ?? "Attach images",
              disabled: !supports,
              on: {
                mousedown: keepFocus,
                click: (/** @type {MouseEvent} */ event) => {
                  event.stopPropagation();
                  const input = /** @type {Element} */ (event.currentTarget).parentElement?.querySelector(".n-file-input");
                  if (input instanceof HTMLInputElement) input.click();
                },
              },
            },
            icon("paperclip", 14, { class: "n-btn-glyph" }),
          ),
          renderChildren(node.bottom_left, ctx),
        ]),
        h("div", { class: "n-composer-right" }, renderChildren(node.bottom_right, ctx)),
      ]),
      suggesting ? renderSuggestMenu(fieldId, groups, ctx) : null,
    ],
  );
}
