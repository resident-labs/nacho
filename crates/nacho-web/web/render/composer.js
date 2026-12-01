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
 * @typedef {import("../state.js").PendingFile} PendingFile
 */

export const MAX_IMAGE_BYTES = 10 * 1024 * 1024;
export const MAX_FILE_BYTES = 50 * 1024 * 1024;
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
 * @param {{ size: number }} file
 * @returns {boolean}
 */
export function acceptsFile(file) {
  return file.size > 0 && file.size <= MAX_FILE_BYTES;
}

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
 * @param {string} name
 * @returns {string}
 */
export function fileExtensionBadge(name) {
  const dot = name.lastIndexOf(".");
  if (dot <= 0 || dot === name.length - 1) return "FILE";
  const ext = name.slice(dot + 1).replace(/[^A-Za-z0-9]/g, "").toUpperCase();
  return ext ? ext.slice(0, 4) : "FILE";
}

/**
 * @param {string} fieldId
 * @param {string} scopeId
 * @param {File[]} files
 * @param {RenderCtx} ctx
 */
async function addScopedFiles(fieldId, scopeId, files, ctx) {
  const list = ctx.state.files.get(fieldId) ?? [];
  const accepted = files.filter(acceptsFile).slice(0, Math.max(0, MAX_ATTACHMENTS - list.length));
  if (accepted.length < files.length) ctx.toast("Files must be under 50 MB, up to 10 per message.", "danger");
  if (accepted.length === 0) return;
  /** @type {{ file: File, entry: PendingFile }[]} */
  const batch = [];
  for (const file of accepted) {
    const localId = `file_${ctx.state.nextAttachmentId}`;
    ctx.state.nextAttachmentId += 1;
    const isImage = file.type.startsWith("image/");
    /** @type {PendingFile} */
    const entry = {
      localId,
      name: file.name || "file",
      mime_type: file.type || "application/octet-stream",
      size_bytes: file.size,
      uploading: true,
      previewUrl: isImage ? URL.createObjectURL(file) : undefined,
    };
    const current = ctx.state.files.get(fieldId) ?? [];
    current.push(entry);
    ctx.state.files.set(fieldId, current);
    batch.push({ file, entry });
  }
  ctx.requestRender();
  await Promise.all(
    batch.map(async ({ file, entry }) => {
      try {
        const ref = await ctx.uploadFile(file, scopeId);
        const current = ctx.state.files.get(fieldId) ?? [];
        const live = current.find((item) => item.localId === entry.localId);
        if (!live) return;
        live.uploading = false;
        live.ref = ref;
        live.name = ref.name;
        live.mime_type = ref.mime_type;
        live.size_bytes = ref.size_bytes;
        ctx.requestRender();
      } catch (error) {
        const current = ctx.state.files.get(fieldId) ?? [];
        const next = current.filter((item) => item.localId !== entry.localId);
        if (entry.previewUrl) URL.revokeObjectURL(entry.previewUrl);
        if (next.length > 0) ctx.state.files.set(fieldId, next);
        else ctx.state.files.delete(fieldId);
        const detail = error instanceof Error && error.message ? error.message : `Couldn't upload ${entry.name}.`;
        ctx.toast(detail, "danger");
        ctx.requestRender();
      }
    }),
  );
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
 * @param {boolean} scoped
 * @returns {File[]}
 */
function transferFiles(transfer, scoped) {
  if (!transfer) return [];
  const all = Array.from(transfer.files);
  return scoped ? all : all.filter((file) => file.type.startsWith("image/"));
}

/**
 * @param {string} fieldId
 * @param {PendingFile[]} items
 * @param {RenderCtx} ctx
 * @returns {VElement | null}
 */
function renderScopedTray(fieldId, items, ctx) {
  if (items.length === 0) return null;
  const imageItems = items.filter((item) => item.previewUrl);
  const lightboxEntries = imageItems.map((item) => ({ src: /** @type {string} */ (item.previewUrl), name: item.name, sizeBytes: item.size_bytes }));
  /** @param {PendingFile} item */
  const removeItem = (item) => (/** @type {MouseEvent} */ event) => {
    event.stopPropagation();
    if (item.previewUrl) URL.revokeObjectURL(item.previewUrl);
    const next = (ctx.state.files.get(fieldId) ?? []).filter((other) => other.localId !== item.localId);
    if (next.length > 0) ctx.state.files.set(fieldId, next);
    else ctx.state.files.delete(fieldId);
    ctx.requestRender();
  };
  return h(
    "div",
    { class: "n-tray" },
    items.map((item) => {
      if (item.previewUrl) {
        const idx = imageItems.indexOf(item);
        return h("div", { key: item.localId, class: cx("n-tray-thumb", item.uploading && "is-uploading") }, [
          h(
            "button",
            {
              type: "button",
              class: "n-tray-open",
              title: item.name,
              "aria-label": `Preview ${item.name}`,
              disabled: item.uploading,
              on: { click: () => ctx.openLightbox(lightboxEntries, idx) },
            },
            h("img", { src: item.previewUrl, alt: "" }),
          ),
          item.uploading ? h("span", { class: "n-tray-uploading", "aria-label": "Uploading" }, icon("loader-circle", 14)) : null,
          h(
            "button",
            {
              type: "button",
              class: "n-tray-remove",
              "aria-label": `Remove ${item.name}`,
              title: "Remove",
              on: { mousedown: keepFocus, click: removeItem(item) },
            },
            icon("x", 11),
          ),
        ]);
      }
      return h("div", { key: item.localId, class: cx("n-tray-file", item.uploading && "is-uploading"), title: item.name }, [
        h("span", { class: "n-tray-ext" }, fileExtensionBadge(item.name)),
        h("span", { class: "n-tray-file-meta" }, [
          h("span", { class: "n-tray-file-name" }, item.name),
          h("span", { class: "n-tray-file-size" }, item.uploading ? "Uploading…" : formatBytes(item.size_bytes)),
        ]),
        h(
          "button",
          {
            type: "button",
            class: "n-tray-file-remove",
            "aria-label": `Remove ${item.name}`,
            title: "Remove",
            on: { mousedown: keepFocus, click: removeItem(item) },
          },
          icon("x", 12),
        ),
      ]);
    }),
  );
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
  const scope = node.attachment_scope?.trim() || "";
  const scoped = scope !== "";
  ctx.state.composerSupports.set(fieldId, supports);
  if (scoped) ctx.state.composerScopes.set(fieldId, scope);
  else ctx.state.composerScopes.delete(fieldId);
  const pending = ctx.state.attachments.get(fieldId) ?? [];
  const pendingFiles = ctx.state.files.get(fieldId) ?? [];
  const hint = node.attachment_hint?.trim() || undefined;
  const groups = node.suggest ?? [];
  const suggesting = groups.length > 0;
  const track = (/** @type {Event} */ event) => trackSuggest(/** @type {HTMLTextAreaElement} */ (event.currentTarget), fieldId, groups, ctx);
  const enqueue = (/** @type {File[]} */ files) => {
    if (scoped) void addScopedFiles(fieldId, scope, files, ctx);
    else void addFiles(fieldId, files, ctx);
  };
  const submit = () => {
    const text = entry.value.trim();
    if (scoped) {
      if (pendingFiles.some((item) => item.uploading)) {
        ctx.toast("Wait for uploads to finish.");
        return;
      }
      const attachments = pendingFiles.flatMap((item) => (item.ref ? [item.ref] : []));
      if (text === "" && attachments.length === 0) return;
      clearComposerFields(ctx.state, [fieldId]);
      /** @type {Record<string, unknown>} */
      const payload = { text };
      if (attachments.length > 0) payload.attachments = attachments;
      ctx.armTailFollow();
      ctx.requestRender();
      void ctx.dispatch({ surface_id: fieldId, plugin_id: node.plugin_id ?? "", service: node.service ?? "", action_id: node.action_id, payload });
      return;
    }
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
  const attachLabel = hint ?? (scoped ? "Attach files" : "Attach images");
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
          const files = transferFiles(event.dataTransfer, scoped);
          /** @type {Element} */ (event.currentTarget).classList.remove("is-drop");
          if (files.length === 0) return;
          event.preventDefault();
          enqueue(files);
        },
      },
    },
    [
      scoped
        ? renderScopedTray(fieldId, pendingFiles, ctx)
        : pending.length > 0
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
      !scoped && pending.length > 0 && !supports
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
            const files = transferFiles(event.clipboardData, scoped);
            if (files.length === 0) return;
            event.preventDefault();
            enqueue(files);
          },
        },
        hooks: { create: sync, update: sync },
      }),
      h("div", { class: "n-composer-footer" }, [
        h("div", { class: "n-composer-left" }, [
          h("input", {
            type: "file",
            class: "n-file-input",
            accept: scoped ? undefined : ACCEPTED_TYPES.join(","),
            multiple: true,
            tabindex: "-1",
            "aria-hidden": "true",
            "data-attach": fieldId,
            on: {
              change: (/** @type {Event} */ event) => {
                const input = /** @type {HTMLInputElement} */ (event.currentTarget);
                const files = Array.from(input.files ?? []);
                input.value = "";
                if (files.length > 0) enqueue(files);
              },
            },
          }),
          h(
            "button",
            {
              type: "button",
              class: cx("n-btn", "n-btn-icon", "is-icon-only", "n-attach"),
              title: attachLabel,
              "aria-label": attachLabel,
              disabled: !scoped && !supports,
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
