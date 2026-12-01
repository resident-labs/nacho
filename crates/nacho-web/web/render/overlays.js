import { cx, h } from "./h.js";
import { icon } from "../icons.js";
import { toneFg } from "../theme.js";
import { renderDropdownMenu } from "./dropdown.js";
import { formatBytes } from "./content.js";
import { DRAWER_BREAKPOINT, swipeHandlers } from "../mobile.js";

/**
 * @typedef {import("./h.js").VChild} VChild
 * @typedef {import("./h.js").VElement} VElement
 * @typedef {import("./index.js").RenderCtx} RenderCtx
 * @typedef {import("../state.js").ContextMenuState} ContextMenuState
 * @typedef {import("../state.js").LightboxState} LightboxState
 * @typedef {import("../transport.js").RouteStatus} RouteStatus
 */

const MENU_MARGIN = 8;

/**
 * @param {Element} el
 * @param {ContextMenuState} menu
 */
function positionContextMenu(el, menu) {
  const card = /** @type {HTMLElement} */ (el);
  if (window.innerWidth < DRAWER_BREAKPOINT) return;
  const left = Math.min(menu.x, window.innerWidth - card.offsetWidth - MENU_MARGIN);
  const top = Math.min(menu.y, window.innerHeight - card.offsetHeight - MENU_MARGIN);
  card.style.left = `${Math.max(MENU_MARGIN, left)}px`;
  card.style.top = `${Math.max(MENU_MARGIN, top)}px`;
}

/**
 * @param {ContextMenuState} menu
 * @param {RenderCtx} ctx
 * @returns {VElement}
 */
function contextMenu(menu, ctx) {
  const sheet = ctx.viewport.width < DRAWER_BREAKPOINT;
  const close = () => {
    ctx.state.contextMenu = null;
    ctx.requestRender();
  };
  /** @type {VChild[]} */
  const rows = [];
  for (const item of menu.items) {
    if (item.divider === "before" && rows.length > 0) rows.push(h("div", { class: "n-menu-divider", role: "separator" }));
    const color = toneFg(item.tone);
    const subtitle = item.subtitle?.trim();
    rows.push(
      h(
        "button",
        {
          type: "button",
          class: cx("n-ctx-item", item.disabled && "is-disabled"),
          role: "menuitem",
          disabled: item.disabled,
          on: {
            click: (/** @type {MouseEvent} */ event) => {
              event.stopPropagation();
              close();
              void ctx.dispatch({
                surface_id: menu.id,
                plugin_id: item.plugin_id ?? "",
                service: item.service ?? "",
                action_id: item.action_id ?? "",
                payload: item.payload ?? null,
              });
            },
          },
        },
        [
          item.icon ? icon(item.icon, 13, { color }) : null,
          h("span", { class: "n-ctx-text" }, [h("span", { class: "n-ctx-label", style: { color } }, item.label), subtitle ? h("span", { class: "n-ctx-sub" }, subtitle) : null]),
        ],
      ),
    );
  }
  return h("div", { key: "context-menu", class: cx("n-menu-layer", sheet && "is-sheet") }, [
    h("div", {
      class: "n-menu-backdrop",
      on: {
        click: close,
        contextmenu: (/** @type {MouseEvent} */ event) => {
          event.preventDefault();
          close();
        },
      },
    }),
    h(
      "div",
      {
        class: cx("n-ctx", sheet && "n-sheet"),
        role: "menu",
        on: sheet ? swipeHandlers("down", close) : {},
        hooks: {
          create: (el) => {
            positionContextMenu(el, menu);
            const first = el.querySelector(".n-ctx-item:not([disabled])");
            if (first instanceof HTMLElement && !ctx.viewport.coarse) first.focus({ preventScroll: true });
          },
          update: (el) => positionContextMenu(el, menu),
        },
      },
      [sheet ? h("div", { class: "n-sheet-handle", "aria-hidden": "true" }) : null, ...rows],
    ),
  ]);
}

/**
 * @param {LightboxState} box
 * @param {RenderCtx} ctx
 * @returns {VElement}
 */
function lightbox(box, ctx) {
  const total = box.entries.length;
  const index = Math.min(box.index, total - 1);
  const entry = box.entries[index];
  const close = () => {
    ctx.state.lightbox = null;
    ctx.requestRender();
  };
  /** @param {number} delta */
  const step = (delta) => {
    if (!ctx.state.lightbox || total <= 1) return;
    ctx.state.lightbox.index = (index + delta + total) % total;
    ctx.requestRender();
  };
  const caption =
    total > 1 ? `${entry.name} (${index + 1}/${total})` : entry.sizeBytes !== undefined ? `${entry.name} · ${formatBytes(entry.sizeBytes)}` : entry.name;
  /**
   * @param {string} name
   * @param {string} label
   * @param {() => void} action
   * @param {string} extra
   */
  const roundButton = (name, label, action, extra) =>
    h(
      "button",
      {
        type: "button",
        class: `n-lightbox-btn ${extra}`,
        "aria-label": label,
        title: label,
        on: {
          click: (/** @type {MouseEvent} */ event) => {
            event.stopPropagation();
            action();
          },
        },
      },
      icon(name, 16),
    );
  const swipeLeft = swipeHandlers("left", () => step(1));
  const swipeRight = swipeHandlers("right", () => step(-1));
  return h(
    "div",
    {
      key: "lightbox",
      class: "n-lightbox",
      role: "dialog",
      "aria-modal": "true",
      "aria-label": entry.name,
      on: {
        click: close,
        pointerdown: (/** @type {PointerEvent} */ event) => {
          swipeLeft.pointerdown(event);
          swipeRight.pointerdown(event);
        },
        pointerup: (/** @type {PointerEvent} */ event) => {
          swipeLeft.pointerup(event);
          swipeRight.pointerup(event);
        },
        pointercancel: (/** @type {PointerEvent} */ event) => {
          swipeLeft.pointercancel(event);
          swipeRight.pointercancel(event);
        },
      },
      hooks: {
        create: (el) => {
          const button = el.querySelector(".n-lightbox-close");
          if (button instanceof HTMLElement) button.focus({ preventScroll: true });
        },
      },
    },
    [
      roundButton("x", "Close", close, "n-lightbox-close"),
      h("div", { class: "n-lightbox-stage" }, [
        total > 1 ? roundButton("chevron-left", "Previous image", () => step(-1), "n-lightbox-prev") : null,
        h(
          "div",
          { class: "n-lightbox-frame", on: { click: (/** @type {MouseEvent} */ event) => event.stopPropagation() } },
          h("img", { key: entry.src, src: entry.src, alt: entry.name }),
        ),
        total > 1 ? roundButton("chevron-right", "Next image", () => step(1), "n-lightbox-next") : null,
      ]),
      h("div", { class: "n-lightbox-caption" }, caption),
    ],
  );
}

/**
 * @param {RouteStatus | null} status
 * @returns {VChild | null}
 */
function statusPill(status) {
  if (!status || status.phase === "connected" || status.phase === "connecting") return null;
  const text = status.phase === "offline" ? "Offline" : status.phase === "blocked" ? status.detail ?? "Connection blocked" : "Reconnecting…";
  return h("div", { key: "status", class: cx("n-status-pill", `is-${status.phase}`), role: "status", "aria-live": "polite" }, [
    h("span", { class: "n-status-dot" }),
    h("span", null, status.routeLabel ? `${text} · ${status.routeLabel}` : text),
    status.retry
      ? h(
          "button",
          {
            type: "button",
            class: "n-status-retry",
            on: {
              click: () => {
                if (status.retry) status.retry();
              },
            },
          },
          "Retry",
        )
      : null,
  ]);
}

/**
 * @param {RenderCtx} ctx
 * @param {RouteStatus | null} status
 * @returns {VChild[]}
 */
export function renderOverlayLayer(ctx, status) {
  const { state } = ctx;
  return [
    ctx.portalDropdown ? renderDropdownMenu(ctx.portalDropdown, ctx) : null,
    state.contextMenu ? contextMenu(state.contextMenu, ctx) : null,
    state.lightbox && state.lightbox.entries.length > 0 ? lightbox(state.lightbox, ctx) : null,
    statusPill(status),
    state.toasts.length > 0
      ? h(
          "div",
          { key: "toasts", class: "n-toasts", role: "status", "aria-live": "polite" },
          state.toasts.map((toast) =>
            h("div", { key: toast.id, class: cx("n-toast", toast.tone === "danger" && "is-danger") }, [
              icon(toast.tone === "danger" ? "circle-alert" : "check", 14),
              h("span", null, toast.message),
            ]),
          ),
        )
      : null,
  ].filter((child) => child !== null);
}
