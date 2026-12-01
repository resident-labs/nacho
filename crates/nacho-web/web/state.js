/**
 * @typedef {import("./types.js").DropdownItem} DropdownItem
 * @typedef {import("./types.js").ImageAttachment} ImageAttachment
 * @typedef {import("./types.js").AttachmentRef} AttachmentRef
 *
 * @typedef {{ value: string, dirty: boolean }} FieldState
 * @typedef {{ pinned: boolean, tail: boolean, count: number, nearStartFired: boolean, nearEndFired: boolean }} ScrollState
 * @typedef {{ attachment: ImageAttachment, url: string }} PendingImage
 * @typedef {{ localId: string, name: string, mime_type: string, size_bytes: number, uploading: boolean, ref?: AttachmentRef, previewUrl?: string }} PendingFile
 * @typedef {{ src: string, name: string, sizeBytes?: number }} LightboxEntry
 * @typedef {{ entries: LightboxEntry[], index: number }} LightboxState
 * @typedef {{ id: string, items: DropdownItem[], x: number, y: number }} ContextMenuState
 * @typedef {{ id: string, query: string, highlight: number }} OpenDropdown
 * @typedef {{ id: number, message: string, tone: "default" | "danger" }} Toast
 * @typedef {{ channel: string, payload: unknown }} DragState
 * @typedef {{ trigger: string, start: number, query: string }} SuggestToken
 * @typedef {{ fieldId: string, token: SuggestToken, selected: number, dismissed: boolean, pressed: boolean }} SuggestPopup
 * @typedef {"left" | "inner" | "right"} DrawerSlot
 *
 * @typedef {{ status: "loading" | "ready" | "error", blobUrl?: string }} CachedFileBlob
 * @typedef {{
 *   url: string,
 *   kind: string,
 *   status: "loading" | "ready" | "error" | "too-large" | "parse-failed",
 *   blobUrl?: string,
 *   text?: string,
 *   truncated?: boolean,
 *   buffer?: ArrayBuffer,
 *   frameReady?: boolean,
 *   frameRendered?: boolean,
 *   renderId?: number,
 *   zoom: number,
 *   panX: number,
 *   panY: number,
 * }} FilePreviewState
 *
 * @typedef {{
 *   fields: Map<string, FieldState>,
 *   revealed: Set<string>,
 *   masked: Set<string>,
 *   scrolls: Map<string, ScrollState>,
 *   collapsibles: Map<string, boolean>,
 *   collapsing: Map<string, number>,
 *   splits: Map<string, number>,
 *   dropdown: OpenDropdown | null,
 *   dropdownGroups: Map<string, string | null>,
 *   contextMenu: ContextMenuState | null,
 *   suggest: SuggestPopup | null,
 *   lightbox: LightboxState | null,
 *   drawer: DrawerSlot | null,
 *   attachments: Map<string, PendingImage[]>,
 *   files: Map<string, PendingFile[]>,
 *   fileBlobCache: Map<string, CachedFileBlob>,
 *   filePreviews: Map<string, FilePreviewState>,
 *   composerSupports: Map<string, boolean>,
 *   composerScopes: Map<string, string>,
 *   pendingToggles: Map<string, boolean>,
 *   toasts: Toast[],
 *   drag: DragState | null,
 *   nextAttachmentId: number,
 *   nextToastId: number,
 * }} ClientState
 */

/** @returns {ClientState} */
export function createClientState() {
  return {
    fields: new Map(),
    revealed: new Set(),
    masked: new Set(),
    scrolls: new Map(),
    collapsibles: new Map(),
    collapsing: new Map(),
    splits: new Map(),
    dropdown: null,
    dropdownGroups: new Map(),
    contextMenu: null,
    suggest: null,
    lightbox: null,
    drawer: null,
    attachments: new Map(),
    files: new Map(),
    fileBlobCache: new Map(),
    filePreviews: new Map(),
    composerSupports: new Map(),
    composerScopes: new Map(),
    pendingToggles: new Map(),
    toasts: [],
    drag: null,
    nextAttachmentId: 1,
    nextToastId: 1,
  };
}

/**
 * @param {ClientState} state
 * @param {string} fieldId
 * @returns {FieldState}
 */
export function fieldState(state, fieldId) {
  let entry = state.fields.get(fieldId);
  if (!entry) {
    entry = { value: "", dirty: false };
    state.fields.set(fieldId, entry);
  }
  return entry;
}

/**
 * @param {ClientState} state
 * @param {string} id
 * @returns {ScrollState}
 */
export function scrollState(state, id) {
  let entry = state.scrolls.get(id);
  if (!entry) {
    entry = { pinned: true, tail: false, count: 0, nearStartFired: false, nearEndFired: false };
    state.scrolls.set(id, entry);
  }
  return entry;
}

/**
 * @param {ClientState} state
 * @param {string[]} fieldIds
 * @returns {Record<string, string>}
 */
export function collectFields(state, fieldIds) {
  /** @type {Record<string, string>} */
  const out = {};
  for (const id of fieldIds) {
    const entry = state.fields.get(id);
    if (entry) out[id] = entry.value;
  }
  return out;
}

/**
 * @param {ClientState} state
 * @param {string[]} fieldIds
 * @returns {ImageAttachment[]}
 */
export function collectImages(state, fieldIds) {
  return fieldIds.flatMap((id) => (state.attachments.get(id) ?? []).map((item) => item.attachment));
}

/**
 * @param {ClientState} state
 * @param {string[]} fieldIds
 * @returns {boolean}
 */
export function composersAcceptImages(state, fieldIds) {
  return fieldIds.every((id) => state.composerSupports.get(id) === true);
}

/**
 * @param {ClientState} state
 * @param {string[]} fieldIds
 * @returns {AttachmentRef[]}
 */
export function collectFiles(state, fieldIds) {
  return fieldIds.flatMap((id) => (state.files.get(id) ?? []).flatMap((item) => (item.ref ? [item.ref] : [])));
}

/**
 * @param {ClientState} state
 * @param {string[]} fieldIds
 * @returns {boolean}
 */
export function hasUploadingFiles(state, fieldIds) {
  return fieldIds.some((id) => (state.files.get(id) ?? []).some((item) => item.uploading));
}

/**
 * @param {ClientState} state
 * @param {string[]} fieldIds
 */
export function clearComposerFields(state, fieldIds) {
  for (const id of fieldIds) {
    if (!state.composerSupports.has(id) && !state.composerScopes.has(id)) continue;
    const entry = state.fields.get(id);
    if (entry) {
      entry.value = "";
      entry.dirty = false;
    }
    for (const item of state.attachments.get(id) ?? []) URL.revokeObjectURL(item.url);
    state.attachments.delete(id);
    if (state.suggest?.fieldId === id) state.suggest = null;
    for (const item of state.files.get(id) ?? []) {
      if (item.previewUrl) URL.revokeObjectURL(item.previewUrl);
    }
    state.files.delete(id);
  }
}

/**
 * @param {ClientState} state
 * @param {string[]} fieldIds
 */
export function clearMaskedFields(state, fieldIds) {
  for (const id of fieldIds) {
    const entry = state.fields.get(id);
    if (entry && state.masked.has(id)) entry.value = "";
  }
}

/** @param {ClientState} state */
export function closeTransientMenus(state) {
  state.dropdown = null;
  state.contextMenu = null;
}
