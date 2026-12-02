import { h } from "./render/h.js";
import { deepEqual, patchChildren, renderNode } from "./render/index.js";
import { EMPTY_PLAN, collectHoverGroups, planLayout } from "./render/layout.js";
import { renderOverlayLayer } from "./render/overlays.js";
import { downloadFile } from "./render/file-preview.js";
import { handleDropdownKey } from "./render/dropdown.js";
import { spinner } from "./render/content.js";
import { RefreshGate } from "./transport.js";
import { DARK, applyTheme, applyThemePatch } from "./theme.js";
import { createClientState } from "./state.js";
import { isTextEntry, matchKeybinding } from "./keybindings.js";
import { readViewport, trackViewport } from "./mobile.js";
import { icon } from "./icons.js";

/**
 * @typedef {import("./transport.js").HostTransport} HostTransport
 * @typedef {import("./transport.js").RouteStatus} RouteStatus
 * @typedef {import("./types.js").UiSnapshot} UiSnapshot
 * @typedef {import("./types.js").UiActionReq} UiActionReq
 * @typedef {import("./render/index.js").RenderCtx} RenderCtx
 * @typedef {import("./render/h.js").VChild} VChild
 *
 * @typedef {{ root?: HTMLElement | null, window?: Window }} BootOptions
 * @typedef {{ state: import("./state.js").ClientState, dispatch: (req: UiActionReq) => Promise<void>, refresh: () => Promise<void>, render: () => void, destroy: () => void }} App
 */

const TOAST_MS = 2600;

/**
 * @param {string} text
 * @param {Document} doc
 * @returns {Promise<void>}
 */
function writeClipboard(text, doc) {
  if (navigator.clipboard && window.isSecureContext) return navigator.clipboard.writeText(text);
  const area = doc.createElement("textarea");
  area.value = text;
  area.setAttribute("readonly", "");
  area.style.position = "fixed";
  area.style.opacity = "0";
  doc.body.appendChild(area);
  area.select();
  const ok = doc.execCommand("copy");
  area.remove();
  return ok ? Promise.resolve() : Promise.reject(new Error("copy failed"));
}

/**
 * @param {HostTransport} transport
 * @param {BootOptions} [options]
 * @returns {App}
 */
export function boot(transport, options = {}) {
  const win = options.window ?? window;
  const doc = win.document;
  const mount = options.root ?? doc.getElementById("nacho-root") ?? doc.body;
  const appEl = doc.createElement("div");
  appEl.className = "n-app";
  const overlayEl = doc.createElement("div");
  overlayEl.className = "n-overlay-root";
  const authEl = doc.createElement("div");
  authEl.className = "n-auth-root";
  authEl.hidden = true;
  mount.replaceChildren(appEl, overlayEl, authEl);
  const hoverStyle = doc.createElement("style");
  doc.head.appendChild(hoverStyle);
  let hoverCss = "";

  const state = createClientState();
  /** @type {UiSnapshot | null} */
  let snapshot = null;
  /** @type {"connecting" | "ready" | "auth" | "error"} */
  let mode = "connecting";
  let errorDetail = "";
  /** @type {RouteStatus | null} */
  let status = null;
  let snapshotGen = 0;
  let appliedGen = 0;
  let renderQueued = false;
  let hadRightDrawer = false;
  let lastFromAction = false;
  applyTheme(doc, DARK);

  /** @param {boolean} bump */
  const schedule = (bump) => {
    if (bump) ctx.version += 1;
    if (renderQueued) return;
    renderQueued = true;
    win.requestAnimationFrame(render);
  };

  /**
   * @param {string} message
   * @param {"default" | "danger"} [tone]
   */
  const toast = (message, tone = "default") => {
    const id = state.nextToastId;
    state.nextToastId += 1;
    state.toasts = [...state.toasts.slice(-2), { id, message, tone }];
    schedule(false);
    win.setTimeout(() => {
      state.toasts = state.toasts.filter((item) => item.id !== id);
      schedule(false);
    }, TOAST_MS);
  };

  /** @type {RenderCtx} */
  const ctx = {
    state,
    viewport: readViewport(win),
    layout: EMPTY_PLAN,
    overlays: [],
    version: 0,
    inDrawer: false,
    portalDropdown: null,
    dispatch: (req) => dispatch(req),
    fetchFile: (path, init) => transport.fetchFile(path, init),
    uploadFile: (file, scopeId) => transport.uploadFile(file, scopeId),
    assetUrl: (path) => transport.assetUrl(path),
    requestRender: () => schedule(true),
    copyText: (text) => {
      writeClipboard(text, doc).then(
        () => toast("Copied to clipboard"),
        () => toast("Couldn't copy to the clipboard", "danger"),
      );
    },
    openLightbox: (entries, index) => {
      state.dropdown = null;
      state.contextMenu = null;
      state.lightbox = { entries, index };
      schedule(true);
    },
    closeDrawers: () => {
      state.drawer = null;
      schedule(true);
    },
    armTailFollow: () => {
      for (const scroll of state.scrolls.values()) if (scroll.tail) scroll.pinned = true;
    },
    toast,
  };

  /** @param {UiSnapshot} next */
  const applySnapshot = (next) => {
    if (!snapshot || !deepEqual(snapshot.theme, next.theme)) applyTheme(doc, applyThemePatch(next.theme));
    snapshot = next;
    mode = "ready";
    authEl.hidden = true;
    schedule(false);
  };

  /** @param {unknown} error */
  const handleFailure = (error) => {
    if (transport.authState() !== "ready") {
      mode = "auth";
      authEl.hidden = false;
      transport.renderAuthView(authEl, transport.authState());
      schedule(false);
      return;
    }
    const message = error instanceof Error ? error.message : String(error);
    if (snapshot === null) {
      mode = "error";
      errorDetail = message;
      schedule(false);
    } else {
      toast(message || "Couldn't reach the host.", "danger");
    }
  };

  /**
   * @param {boolean} fromAction
   * @returns {Promise<void>}
   */
  const fetchAndApply = async (fromAction) => {
    snapshotGen += 1;
    const seq = snapshotGen;
    const result = await transport.fetchSnapshot().then(
      (snap) => ({ ok: /** @type {const} */ (true), snap }),
      (error) => ({ ok: /** @type {const} */ (false), error }),
    );
    if (seq < appliedGen) return;
    appliedGen = seq;
    if (result.ok) {
      lastFromAction = fromAction;
      applySnapshot(result.snap);
    } else {
      handleFailure(result.error);
    }
  };

  const refresh = () => fetchAndApply(false);
  const gate = new RefreshGate({ fetch: refresh });

  /**
   * @param {UiActionReq} req
   * @returns {Promise<void>}
   */
  async function dispatch(req) {
    if (req.service === "client.clipboard") {
      const payload = /** @type {{ text?: unknown } | null} */ (req.payload);
      if (payload && typeof payload.text === "string") ctx.copyText(payload.text);
      return;
    }
    if (req.service === "client.download") {
      const payload = /** @type {{ url?: unknown, name?: unknown } | null} */ (req.payload);
      if (payload && typeof payload.url === "string") {
        void downloadFile(payload.url, typeof payload.name === "string" ? payload.name : "download", ctx);
      }
      return;
    }
    gate.beginAction();
    const sent = await transport.dispatchAction(req).then(
      () => true,
      (error) => {
        handleFailure(error);
        return false;
      },
    );
    const snapshotStartedAt = performance.now();
    if (sent) await fetchAndApply(true);
    gate.endAction(sent ? snapshotStartedAt : Number.NEGATIVE_INFINITY);
  }

  /** @returns {VChild} */
  const statusView = () => {
    if (mode === "error") {
      return h("div", { class: "n-splash" }, [
        h("div", { class: "n-splash-card" }, [
          icon("circle-alert", 22, { color: "var(--nacho-danger)" }),
          h("h1", { class: "n-splash-title" }, "Can't reach this Nacho host"),
          h("p", { class: "n-splash-text" }, errorDetail || "The host didn't answer."),
          h(
            "button",
            {
              type: "button",
              class: "n-btn n-btn-secondary",
              on: {
                click: () => {
                  mode = "connecting";
                  schedule(false);
                  void refresh();
                },
              },
            },
            [icon("refresh-cw", 14, { class: "n-btn-glyph" }), h("span", { class: "n-btn-label" }, "Try again")],
          ),
        ]),
      ]);
    }
    if (mode === "ready") {
      return h("div", { class: "n-splash" }, h("div", { class: "n-splash-card" }, [
        h("img", { class: "n-splash-logo", src: transport.assetUrl("assets/nacho-logo.png"), alt: "", width: 40, height: 40 }),
        h("h1", { class: "n-splash-title" }, "Nothing to show yet"),
        h("p", { class: "n-splash-text" }, "No plugin is rendering a window on this host."),
      ]));
    }
    return h("div", { class: "n-splash" }, spinner("Connecting to Nacho…", 28, ctx));
  };

  function render() {
    renderQueued = false;
    const root = mode === "ready" ? snapshot?.root ?? null : null;
    ctx.layout = planLayout(root, ctx.viewport.width);
    if (state.drawer && !ctx.layout[state.drawer]) state.drawer = null;
    if (ctx.layout.right && !hadRightDrawer && lastFromAction) state.drawer = "right";
    hadRightDrawer = ctx.layout.right;
    lastFromAction = false;
    ctx.overlays = [];
    ctx.portalDropdown = null;
    ctx.inDrawer = false;
    appEl.hidden = mode === "auth";
    patchChildren(appEl, [root ? renderNode(root, ctx) : statusView()]);
    if (state.dropdown && ctx.portalDropdown === null) state.dropdown = null;
    patchChildren(overlayEl, renderOverlayLayer(ctx, mode === "ready" ? status : null));
    const css = Array.from(collectHoverGroups(root), (name) => {
      const id = CSS.escape(name);
      return `[data-hg=${id}]:hover [data-reveal=${id}],[data-hg=${id}]:focus-within [data-reveal=${id}]{opacity:1}`;
    }).join("\n");
    if (css !== hoverCss) {
      hoverCss = css;
      hoverStyle.textContent = css;
    }
  }

  /** @param {KeyboardEvent} event */
  const onKeyDown = (event) => {
    if (state.lightbox) {
      const total = state.lightbox.entries.length;
      if (event.key === "Escape") state.lightbox = null;
      else if (event.key === "ArrowLeft" && total > 1) state.lightbox.index = (state.lightbox.index - 1 + total) % total;
      else if (event.key === "ArrowRight" && total > 1) state.lightbox.index = (state.lightbox.index + 1) % total;
      else return;
      event.preventDefault();
      schedule(true);
      return;
    }
    if (state.contextMenu && event.key === "Escape") {
      state.contextMenu = null;
      event.preventDefault();
      schedule(true);
      return;
    }
    if (state.dropdown && ctx.portalDropdown && handleDropdownKey(ctx.portalDropdown, ctx, event)) return;
    if (event.key === "Escape" && state.drawer) {
      state.drawer = null;
      event.preventDefault();
      schedule(true);
      return;
    }
    const dismiss = ctx.overlays[ctx.overlays.length - 1];
    if (event.key === "Escape" && dismiss) {
      event.preventDefault();
      void dispatch(dismiss);
      return;
    }
    if (event.defaultPrevented || mode !== "ready") return;
    const binding = matchKeybinding(snapshot?.keybindings ?? [], event, isTextEntry(doc.activeElement), ctx.viewport.mac);
    if (!binding) return;
    event.preventDefault();
    void dispatch({
      surface_id: binding.id,
      plugin_id: binding.plugin_id ?? "",
      service: binding.service,
      action_id: binding.action_id,
      payload: binding.payload ?? null,
    });
  };

  win.addEventListener("keydown", onKeyDown);
  const stopViewport = trackViewport(win, (viewport) => {
    ctx.viewport = viewport;
    doc.documentElement.dataset.pointer = viewport.coarse ? "coarse" : "fine";
    schedule(true);
  });
  const unsubscribe = transport.subscribe(
    () => gate.noteEvent(),
    (next) => {
      const retrying = next.phase === "connecting" && status !== null && status.phase !== "connected";
      if (!retrying) status = next;
      schedule(false);
    },
  );
  void refresh();

  return {
    state,
    dispatch,
    refresh,
    render,
    destroy: () => {
      unsubscribe();
      stopViewport();
      win.removeEventListener("keydown", onKeyDown);
      hoverStyle.remove();
      for (const entry of state.fileBlobCache.values()) {
        if (entry.blobUrl) URL.revokeObjectURL(entry.blobUrl);
      }
      state.fileBlobCache.clear();
      for (const entry of state.filePreviews.values()) {
        if (entry.blobUrl) URL.revokeObjectURL(entry.blobUrl);
      }
      state.filePreviews.clear();
    },
  };
}
