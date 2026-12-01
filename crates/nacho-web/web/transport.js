import { h } from "./render/h.js";
import { patchChildren } from "./render/index.js";
import { icon } from "./icons.js";

/**
 * @typedef {import("./types.js").UiSnapshot} UiSnapshot
 * @typedef {import("./types.js").UiActionReq} UiActionReq
 * @typedef {import("./types.js").UiActionRes} UiActionRes
 * @typedef {import("./types.js").AttachmentRef} AttachmentRef
 *
 * @typedef {{
 *   routeLabel?: string,
 *   phase: "connecting" | "connected" | "backoff" | "offline" | "blocked",
 *   detail?: string,
 *   retry?: () => void
 * }} RouteStatus
 *
 * @typedef {"ready" | "unauthenticated" | "approval-pending" | "blocked"} AuthState
 *
 * @typedef {Object} HostTransport
 * @property {() => Promise<UiSnapshot>} fetchSnapshot
 * @property {(req: UiActionReq) => Promise<UiActionRes>} dispatchAction
 * @property {(path: string, init?: RequestInit) => Promise<Response>} fetchFile
 * @property {(file: File, scopeId: string) => Promise<AttachmentRef>} uploadFile
 * @property {(onEvent: () => void, onStatus: (s: RouteStatus) => void) => () => void} subscribe
 * @property {(path: string) => string} assetUrl
 * @property {() => AuthState} authState
 * @property {(container: HTMLElement, state: AuthState) => void} renderAuthView
 * @property {() => Promise<void>} signOut
 */

export const BURST_WINDOW_MS = 300;
export const MIN_REFRESH_GAP_MS = 32;
export const RECONNECT_STEPS_MS = [500, 1000, 2000, 5000];
export const POLL_INTERVAL_MS = 2000;
const POLL_AFTER_FAILURES = 3;
const TOKEN_KEY = "nacho.token";

/**
 * @typedef {{
 *   fetch: () => Promise<void>,
 *   now?: () => number,
 *   setTimer?: (fn: () => void, ms: number) => unknown,
 *   clearTimer?: (handle: unknown) => void,
 *   minGapMs?: number,
 *   burstMs?: number,
 * }} RefreshGateOptions
 */

export class RefreshGate {
  /** @type {() => Promise<void>} */
  #fetch;
  /** @type {() => number} */
  #now;
  /** @type {(fn: () => void, ms: number) => unknown} */
  #setTimer;
  /** @type {(handle: unknown) => void} */
  #clearTimer;
  #minGap;
  #burst;
  #lastEventAt = Number.NEGATIVE_INFINITY;
  #coveredUntil = Number.NEGATIVE_INFINITY;
  #lastFetchAt = Number.NEGATIVE_INFINITY;
  #inFlight = 0;
  #actionStartedAt = 0;
  #fetching = false;
  /** @type {unknown} */
  #timer = null;
  #timerAt = Number.POSITIVE_INFINITY;

  /** @param {RefreshGateOptions} options */
  constructor(options) {
    this.#fetch = options.fetch;
    this.#now = options.now ?? (() => performance.now());
    this.#setTimer = options.setTimer ?? ((fn, ms) => setTimeout(fn, ms));
    this.#clearTimer = options.clearTimer ?? ((handle) => clearTimeout(/** @type {ReturnType<typeof setTimeout>} */ (handle)));
    this.#minGap = options.minGapMs ?? MIN_REFRESH_GAP_MS;
    this.#burst = options.burstMs ?? BURST_WINDOW_MS;
  }

  get pending() {
    return this.#lastEventAt > this.#coveredUntil;
  }

  get inFlight() {
    return this.#inFlight;
  }

  noteEvent() {
    this.#lastEventAt = this.#now();
    this.#schedule();
  }

  beginAction() {
    if (this.#inFlight === 0) this.#actionStartedAt = this.#now();
    this.#inFlight += 1;
  }

  /** @param {number} snapshotStartedAt */
  endAction(snapshotStartedAt) {
    this.#inFlight = Math.max(0, this.#inFlight - 1);
    this.#coveredUntil = Math.max(this.#coveredUntil, snapshotStartedAt);
    this.#schedule();
  }

  /**
   * @param {number} at
   * @returns {number}
   */
  #earliest(at) {
    let next = Math.max(at, this.#lastFetchAt + this.#minGap);
    if (this.#inFlight > 0) next = Math.max(next, this.#actionStartedAt + this.#burst);
    return next;
  }

  #schedule() {
    if (!this.pending || this.#fetching) return;
    const now = this.#now();
    const at = this.#earliest(now);
    if (this.#timer !== null) {
      if (this.#timerAt <= at) return;
      this.#clearTimer(this.#timer);
    }
    this.#timerAt = at;
    this.#timer = this.#setTimer(() => {
      this.#timer = null;
      this.#timerAt = Number.POSITIVE_INFINITY;
      void this.#run();
    }, Math.max(0, at - now));
  }

  async #run() {
    if (this.#fetching || !this.pending) return;
    const now = this.#now();
    if (this.#earliest(now) > now) {
      this.#schedule();
      return;
    }
    this.#fetching = true;
    this.#lastFetchAt = now;
    await this.#fetch().catch(() => undefined);
    this.#coveredUntil = Math.max(this.#coveredUntil, now);
    this.#fetching = false;
    this.#schedule();
  }
}

export class TransportError extends Error {
  /**
   * @param {string} message
   * @param {number} status
   */
  constructor(message, status) {
    super(message);
    this.status = status;
  }
}

/**
 * @param {unknown} raw
 * @returns {boolean}
 */
export function isSessionUpdate(raw) {
  return typeof raw === "string" && /"method"\s*:\s*"session\/update"/.test(raw);
}

/**
 * @param {number} failures
 * @returns {number}
 */
export function reconnectDelay(failures) {
  return RECONNECT_STEPS_MS[Math.min(Math.max(failures, 1), RECONNECT_STEPS_MS.length) - 1];
}

/**
 * @typedef {{
 *   base?: URL,
 *   storage?: Pick<Storage, "getItem" | "setItem" | "removeItem">,
 *   fetchImpl?: typeof fetch,
 *   WebSocketImpl?: typeof WebSocket,
 * }} DirectTransportOptions
 */

/** @implements {HostTransport} */
export class DirectTransport {
  /** @type {URL} */
  #base;
  /** @type {Pick<Storage, "getItem" | "setItem" | "removeItem">} */
  #storage;
  /** @type {typeof fetch} */
  #fetch;
  /** @type {typeof WebSocket} */
  #WebSocket;
  #token = "";
  /** @type {AuthState} */
  #auth = "ready";
  #rejected = false;
  /** @type {(() => void) | null} */
  #onEvent = null;
  /** @type {((status: RouteStatus) => void) | null} */
  #onStatus = null;
  /** @type {WebSocket | null} */
  #socket = null;
  /** @type {ReturnType<typeof setTimeout> | null} */
  #retryTimer = null;
  /** @type {ReturnType<typeof setInterval> | null} */
  #pollTimer = null;
  #failures = 0;
  #active = false;

  /** @param {DirectTransportOptions} [options] */
  constructor(options = {}) {
    this.#base = options.base ?? new URL(".", window.location.href);
    this.#storage = options.storage ?? window.sessionStorage;
    this.#fetch = options.fetchImpl ?? ((input, init) => window.fetch(input, init));
    this.#WebSocket = options.WebSocketImpl ?? window.WebSocket;
    this.#token = this.#storage.getItem(TOKEN_KEY) ?? "";
  }

  /** @returns {Record<string, string>} */
  #headers() {
    /** @type {Record<string, string>} */
    const headers = { accept: "application/json" };
    if (this.#token) headers.authorization = `Bearer ${this.#token}`;
    return headers;
  }

  /**
   * @param {"GET" | "POST"} method
   * @param {string} path
   * @param {unknown} [body]
   * @returns {Promise<unknown>}
   */
  async #request(method, path, body) {
    const headers = this.#headers();
    if (body !== undefined) headers["content-type"] = "application/json";
    const response = await this.#fetch(new URL(path, this.#base), {
      method,
      headers,
      cache: "no-store",
      body: body === undefined ? undefined : JSON.stringify(body),
    });
    if (response.status === 401) {
      this.#rejected = this.#token !== "";
      this.#auth = "unauthenticated";
      this.#closeSocket();
      throw new TransportError("This host needs an access token.", 401);
    }
    if (!response.ok) {
      const detail = await response.text().catch(() => "");
      throw new TransportError(detail.trim() || `The host answered ${response.status}.`, response.status);
    }
    this.#auth = "ready";
    return response.json();
  }

  /** @returns {Promise<UiSnapshot>} */
  async fetchSnapshot() {
    return /** @type {UiSnapshot} */ (await this.#request("GET", "ui"));
  }

  /**
   * @param {UiActionReq} req
   * @returns {Promise<UiActionRes>}
   */
  async dispatchAction(req) {
    return /** @type {UiActionRes} */ (await this.#request("POST", "ui/action", req));
  }

  /**
   * @param {string} path
   * @param {RequestInit} [init]
   * @returns {Promise<Response>}
   */
  async fetchFile(path, init = {}) {
    const trimmed = typeof path === "string" ? path.trim() : "";
    if (!trimmed || trimmed.startsWith("//") || /^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(trimmed) || trimmed.includes("\\")) {
      throw new TransportError("Invalid file path.", 400);
    }
    const url = new URL(trimmed.replace(/^\/+/, ""), this.#base);
    if (url.origin !== this.#base.origin) {
      throw new TransportError("Refusing cross-origin file request.", 400);
    }
    const headers = new Headers(init.headers);
    if (this.#token) headers.set("authorization", `Bearer ${this.#token}`);
    const response = await this.#fetch(url, {
      ...init,
      headers,
      cache: init.cache ?? "no-store",
    });
    if (response.status === 401) {
      this.#rejected = this.#token !== "";
      this.#auth = "unauthenticated";
      this.#closeSocket();
      throw new TransportError("This host needs an access token.", 401);
    }
    return response;
  }

  /**
   * @param {File} file
   * @param {string} scopeId
   * @returns {Promise<AttachmentRef>}
   */
  async uploadFile(file, scopeId) {
    const headers = this.#headers();
    headers["x-file-name"] = encodeURIComponent(file.name || "file");
    headers["x-scope-id"] = scopeId;
    headers["content-type"] = file.type || "application/octet-stream";
    const response = await this.#fetch(new URL("files", this.#base), {
      method: "POST",
      headers,
      cache: "no-store",
      body: file,
    });
    if (response.status === 401) {
      this.#rejected = this.#token !== "";
      this.#auth = "unauthenticated";
      this.#closeSocket();
      throw new TransportError("This host needs an access token.", 401);
    }
    if (!response.ok) {
      const detail = await response.text().catch(() => "");
      throw new TransportError(detail.trim() || `The host answered ${response.status}.`, response.status);
    }
    this.#auth = "ready";
    return /** @type {AttachmentRef} */ (await response.json());
  }

  /**
   * @param {() => void} onEvent
   * @param {(status: RouteStatus) => void} onStatus
   * @returns {() => void}
   */
  subscribe(onEvent, onStatus) {
    this.#onEvent = onEvent;
    this.#onStatus = onStatus;
    this.#active = true;
    document.addEventListener("visibilitychange", this.#onVisible);
    window.addEventListener("online", this.#onOnline);
    window.addEventListener("offline", this.#onOffline);
    void this.#connect();
    return () => {
      this.#active = false;
      document.removeEventListener("visibilitychange", this.#onVisible);
      window.removeEventListener("online", this.#onOnline);
      window.removeEventListener("offline", this.#onOffline);
      this.#clearTimers();
      this.#closeSocket();
      this.#onEvent = null;
      this.#onStatus = null;
    };
  }

  #onVisible = () => {
    if (document.visibilityState !== "visible") return;
    this.#onEvent?.();
    if (!this.#socket) this.#reconnectNow();
  };

  #onOnline = () => {
    this.#reconnectNow();
    this.#onEvent?.();
  };

  #onOffline = () => {
    this.#onStatus?.({ phase: "offline", retry: () => this.#reconnectNow() });
  };

  #clearTimers() {
    if (this.#retryTimer !== null) clearTimeout(this.#retryTimer);
    if (this.#pollTimer !== null) clearInterval(this.#pollTimer);
    this.#retryTimer = null;
    this.#pollTimer = null;
  }

  #closeSocket() {
    const socket = this.#socket;
    this.#socket = null;
    if (socket) socket.close();
  }

  #reconnectNow() {
    if (this.#retryTimer !== null) clearTimeout(this.#retryTimer);
    this.#retryTimer = null;
    this.#failures = 0;
    if (!this.#socket) void this.#connect();
  }

  /** @returns {URL} */
  #socketUrl() {
    const url = new URL("ws", this.#base);
    url.protocol = url.protocol === "https:" ? "wss:" : "ws:";
    return url;
  }

  /** @returns {Promise<string | null>} */
  async #ticket() {
    const response = await this.#fetch(new URL("auth/ws-ticket", this.#base), { method: "POST", headers: this.#headers(), cache: "no-store" }).catch(() => null);
    if (!response || !response.ok) return null;
    const body = /** @type {{ ticket?: unknown }} */ (await response.json().catch(() => ({})));
    return typeof body.ticket === "string" ? body.ticket : null;
  }

  async #connect() {
    if (!this.#active || this.#auth !== "ready" || this.#socket) return;
    this.#onStatus?.({ phase: "connecting" });
    const url = this.#socketUrl();
    if (this.#token) {
      const ticket = await this.#ticket();
      if (ticket === null) {
        this.#fail();
        return;
      }
      url.searchParams.set("ticket", ticket);
    }
    if (!this.#active || this.#socket) return;
    const socket = new this.#WebSocket(url.href);
    this.#socket = socket;
    socket.onopen = () => {
      this.#failures = 0;
      if (this.#pollTimer !== null) clearInterval(this.#pollTimer);
      this.#pollTimer = null;
      this.#onStatus?.({ phase: "connected" });
      this.#onEvent?.();
    };
    socket.onmessage = (event) => {
      if (isSessionUpdate(event.data)) this.#onEvent?.();
    };
    socket.onclose = () => {
      if (this.#socket !== socket) return;
      this.#socket = null;
      this.#fail();
    };
  }

  #fail() {
    if (!this.#active || this.#auth !== "ready") return;
    this.#failures += 1;
    const offline = typeof navigator !== "undefined" && navigator.onLine === false;
    this.#onStatus?.({ phase: offline ? "offline" : "backoff", retry: () => this.#reconnectNow() });
    if (this.#failures >= POLL_AFTER_FAILURES && this.#pollTimer === null) {
      this.#pollTimer = setInterval(() => this.#onEvent?.(), POLL_INTERVAL_MS);
    }
    this.#retryTimer = setTimeout(() => {
      this.#retryTimer = null;
      void this.#connect();
    }, reconnectDelay(this.#failures));
  }

  /**
   * @param {string} path
   * @returns {string}
   */
  assetUrl(path) {
    return new URL(`web/${path.replace(/^\/+/, "")}`, this.#base).href;
  }

  /** @returns {AuthState} */
  authState() {
    return this.#auth;
  }

  /**
   * @param {HTMLElement} container
   * @param {AuthState} _state
   */
  renderAuthView(container, _state) {
    let revealed = false;
    const error = this.#rejected ? "That token was not accepted. Check it and try again." : "";
    /** @param {SubmitEvent} event */
    const submit = (event) => {
      event.preventDefault();
      const form = /** @type {HTMLFormElement} */ (event.currentTarget);
      const input = form.elements.namedItem("token");
      const token = input instanceof HTMLInputElement ? input.value.trim() : "";
      if (token === "") {
        if (input instanceof HTMLInputElement) input.focus();
        return;
      }
      this.#token = token;
      this.#storage.setItem(TOKEN_KEY, token);
      this.#auth = "ready";
      this.#rejected = false;
      this.#reconnectNow();
      this.#onEvent?.();
    };
    const draw = () => {
      patchChildren(container, [
        h("div", { class: "n-auth" }, [
          h("form", { class: "n-auth-card", on: { submit }, novalidate: true }, [
            h("img", { class: "n-auth-logo", src: this.assetUrl("assets/nacho-logo.png"), alt: "", width: 44, height: 44 }),
            h("h1", { class: "n-auth-title" }, "Connect to this host"),
            h("p", { class: "n-auth-text" }, "This Nacho host needs an access token. It stays in this tab and is never added to a URL."),
            h("label", { class: "n-input n-auth-input" }, [
              icon("key-round", 14, { class: "n-input-icon" }),
              h("input", {
                class: "n-input-field",
                name: "token",
                type: revealed ? "text" : "password",
                placeholder: "Access token",
                autocomplete: "current-password",
                autocapitalize: "off",
                spellcheck: "false",
                "aria-label": "Access token",
                "aria-invalid": error ? "true" : undefined,
                hooks: { create: (el) => el.focus({ preventScroll: true }) },
              }),
              h(
                "button",
                {
                  type: "button",
                  class: "n-input-reveal",
                  "aria-label": revealed ? "Hide token" : "Show token",
                  on: {
                    mousedown: (/** @type {MouseEvent} */ event) => event.preventDefault(),
                    click: () => {
                      revealed = !revealed;
                      draw();
                    },
                  },
                },
                icon(revealed ? "eye-off" : "eye", 14),
              ),
            ]),
            error ? h("p", { class: "n-auth-error", role: "alert" }, [icon("circle-alert", 13), h("span", null, error)]) : null,
            h("button", { type: "submit", class: "n-btn n-btn-primary n-auth-submit" }, h("span", { class: "n-btn-label" }, "Connect")),
          ]),
        ]),
      ]);
    };
    draw();
  }

  async signOut() {
    this.#token = "";
    this.#storage.removeItem(TOKEN_KEY);
    this.#auth = "unauthenticated";
    this.#rejected = false;
    this.#closeSocket();
    this.#onEvent?.();
  }
}
