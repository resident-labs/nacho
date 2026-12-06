import { DurableObject } from "cloudflare:workers";
import workerDefault, { NachoSessionDo } from "./build/index.js";

const SANDBOX_PORT = 8080;
const SLEEP_AFTER_MS = 10 * 60 * 1000;
const RENEW_INTERVAL_MS = 60 * 1000;
const READY_TIMEOUT_MS = 20_000;
const READY_POLL_MS = 150;
const SESSION_ID_KEY = "session_id";
const CARGO_CACHE_KEY = "cache/cargo.tar.zst";
const WS_FORWARD_HEADERS = [
  "upgrade",
  "connection",
  "sec-websocket-key",
  "sec-websocket-version",
  "sec-websocket-protocol",
  "sec-websocket-extensions",
];

function normalizeCloseCode(code) {
  if (code === 1005) {
    return 1000;
  }
  if (
    typeof code !== "number" ||
    !Number.isInteger(code) ||
    code < 1000 ||
    code > 4999 ||
    code === 1004 ||
    code === 1006 ||
    code === 1014 ||
    code === 1015 ||
    (code >= 1016 && code <= 2999)
  ) {
    return 1011;
  }
  return code;
}

function sanitizeKeyPart(raw) {
  return String(raw || "")
    .trim()
    .replace(/[^a-zA-Z0-9._-]/g, "_")
    .slice(0, 128);
}

export class SandboxContainer extends DurableObject {
  constructor(ctx, env) {
    super(ctx, env);
    this.hydrated = false;
    this.generation = null;
    this.workspaceId = null;
    this.inFlight = 0;
    this.sessionId = null;
    const container = ctx.container;
    ctx.blockConcurrencyWhile(async () => {
      try {
        const stored = await ctx.storage.get(SESSION_ID_KEY);
        if (typeof stored === "string" && stored.length > 0) {
          this.sessionId = stored;
        }
      } catch (_) {}
      if (container && container.running && typeof container.setInactivityTimeout === "function") {
        try {
          await container.setInactivityTimeout(SLEEP_AFTER_MS);
        } catch (_) {}
      }
    });
  }

  instanceSize() {
    return this.env?.NACHO_CONTAINER_SIZE || "2 vCPU / 8 GiB / 20 GB";
  }

  r2Bucket() {
    return this.env?.NACHO_STORAGE || null;
  }

  persistKey() {
    const clean = sanitizeKeyPart(this.sessionId);
    return clean ? `sessions/${clean}/persist.tar.zst` : null;
  }

  async rememberSession(request) {
    const raw = request.headers.get("x-nacho-session-id");
    const clean = sanitizeKeyPart(raw);
    if (!clean || clean === this.sessionId) {
      return;
    }
    this.sessionId = clean;
    try {
      await this.ctx.storage.put(SESSION_ID_KEY, clean);
    } catch (_) {}
  }

  async renewTimeout(container) {
    if (container && typeof container.setInactivityTimeout === "function") {
      try {
        await container.setInactivityTimeout(SLEEP_AFTER_MS);
      } catch (_) {}
    }
    try {
      await this.ctx.storage.setAlarm(Date.now() + SLEEP_AFTER_MS);
    } catch (_) {}
  }

  async restoreScope(port, key, scope) {
    const bucket = this.r2Bucket();
    if (!bucket || !key) {
      return false;
    }
    try {
      const obj = await bucket.get(key);
      if (!obj || !obj.body) {
        return false;
      }
      const init = {
        method: "POST",
        headers: {
          "content-type": "application/zstd",
          "content-length": String(obj.size),
        },
        body: obj.size <= 8 * 1024 * 1024 ? await obj.arrayBuffer() : obj.body,
        duplex: "half",
      };
      const resp = await port.fetch(
        new Request(`http://sandbox.internal/storage/import?scope=${scope}`, init)
      );
      return resp.ok;
    } catch (_) {
      return false;
    }
  }

  async snapshotScope(port, key, scope, onlyIfLarger) {
    const bucket = this.r2Bucket();
    if (!bucket || !key) {
      return false;
    }
    try {
      const resp = await port.fetch(
        new Request(`http://sandbox.internal/storage/export?scope=${scope}`)
      );
      if (resp.status !== 200 || !resp.body) {
        return false;
      }
      const len = Number(resp.headers.get("content-length") || "0");
      if (!Number.isFinite(len) || len <= 0) {
        return false;
      }
      if (onlyIfLarger) {
        const existing = await bucket.head(key);
        if (existing && existing.size >= len) {
          try {
            await resp.body.cancel();
          } catch (_) {}
          return false;
        }
      }
      const fls = new FixedLengthStream(len);
      await Promise.all([
        resp.body.pipeTo(fls.writable),
        bucket.put(key, fls.readable, {
          httpMetadata: { contentType: "application/zstd" },
        }),
      ]);
      return true;
    } catch (_) {
      return false;
    }
  }

  async restoreFromR2(container) {
    if (!this.r2Bucket()) {
      return;
    }
    const port = container.getTcpPort(SANDBOX_PORT);
    await this.restoreScope(port, CARGO_CACHE_KEY, "cargo");
    await this.restoreScope(port, this.persistKey(), "persist");
  }

  async snapshotToR2(container) {
    if (!this.r2Bucket() || !container || !container.running) {
      return;
    }
    const port = container.getTcpPort(SANDBOX_PORT);
    await this.snapshotScope(port, this.persistKey(), "persist", false);
    await this.snapshotScope(port, CARGO_CACHE_KEY, "cargo", true);
  }

  async ensureRunning() {
    const container = this.ctx.container;
    if (!container) {
      throw new Error("ctx.container is unavailable on this Durable Object");
    }
    if (!container.running) {
      this.hydrated = false;
      await container.start({ enableInternet: true });
      await this.renewTimeout(container);
      await this.waitUntilReady(container);
      await this.restoreFromR2(container);
    } else {
      await this.renewTimeout(container);
    }
    return container;
  }

  async refreshHealthGeneration(container) {
    try {
      const port = container.getTcpPort(SANDBOX_PORT);
      const resp = await port.fetch(new Request("http://sandbox.internal/health"));
      if (!resp.ok) {
        this.generation = null;
        this.workspaceId = null;
        return;
      }
      const data = await resp.json().catch(() => null);
      if (data && typeof data.generation === "string" && data.generation.length > 0) {
        this.generation = data.generation;
      } else {
        this.generation = null;
      }
      if (data && typeof data.workspace_id === "string" && data.workspace_id.length > 0) {
        this.workspaceId = data.workspace_id;
      } else {
        this.workspaceId = null;
      }
    } catch (_) {
      this.generation = null;
      this.workspaceId = null;
    }
  }

  async waitUntilReady(container) {
    const deadline = Date.now() + READY_TIMEOUT_MS;
    const port = container.getTcpPort(SANDBOX_PORT);
    while (Date.now() < deadline) {
      try {
        const resp = await port.fetch(new Request("http://sandbox.internal/health"));
        if (resp.ok) {
          const data = await resp.json().catch(() => null);
          if (data && typeof data.generation === "string" && data.generation.length > 0) {
            this.generation = data.generation;
          }
          if (data && typeof data.workspace_id === "string" && data.workspace_id.length > 0) {
            this.workspaceId = data.workspace_id;
          } else {
            this.workspaceId = null;
          }
          return;
        }
      } catch (_) {}
      await new Promise((resolve) => setTimeout(resolve, READY_POLL_MS));
    }
    throw new Error("nacho-sandboxd did not become healthy before timeout");
  }

  async alarm() {
    const container = this.ctx.container;
    if (this.inFlight > 0) {
      await this.renewTimeout(container);
      return;
    }
    if (container && container.running) {
      await this.snapshotToR2(container);
      try {
        await container.destroy();
      } catch (_) {}
    }
    this.hydrated = false;
    this.generation = null;
    this.workspaceId = null;
  }

  async handleFileExport(request) {
    const container = this.ctx.container;
    if (!container || !container.running) {
      return Response.json(
        {
          error: "sandbox_unavailable",
          message: "Sandbox container is not awake",
        },
        { status: 409 }
      );
    }
    const expectedGen = (request.headers.get("x-nacho-expected-generation") || "").trim();
    const expectedWs = (request.headers.get("x-nacho-expected-workspace-id") || "").trim();
    if (!expectedGen || !expectedWs) {
      return Response.json(
        {
          error: "invalid_input",
          message: "expected_generation and expected_workspace_id are required",
        },
        { status: 400 }
      );
    }
    this.inFlight += 1;
    try {
      const port = container.getTcpPort(SANDBOX_PORT);
      const body = await request.text();
      const proxied = new Request("http://sandbox.internal/files/export", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body,
      });
      const resp = await port.fetch(proxied);
      await this.renewTimeout(container);
      return resp;
    } finally {
      this.inFlight = Math.max(0, this.inFlight - 1);
    }
  }

  async handleExecWs(request) {
    const upgrade = request.headers.get("upgrade");
    if (!upgrade || upgrade.toLowerCase() !== "websocket") {
      return Response.json(
        { error: "upgrade_required", message: "WebSocket upgrade required" },
        { status: 426 }
      );
    }
    const expected = (request.headers.get("x-nacho-expected-generation") || "").trim();
    if (!expected) {
      return Response.json(
        {
          error: "invalid_input",
          message: "x-nacho-expected-generation header is required",
        },
        { status: 400 }
      );
    }
    const container = this.ctx.container;
    if (!container || !container.running) {
      return Response.json(
        {
          error: "sandbox_unavailable",
          message: "Sandbox container is not awake",
        },
        { status: 409 }
      );
    }
    this.inFlight += 1;
    let ticker = null;
    try {
      const port = container.getTcpPort(SANDBOX_PORT);
      const wsHeaders = new Headers();
      for (const name of WS_FORWARD_HEADERS) {
        const val = request.headers.get(name);
        if (val) {
          wsHeaders.set(name, val);
        }
      }
      wsHeaders.set("x-nacho-expected-generation", expected);
      const proxied = new Request("http://sandbox.internal/exec/ws", {
        method: "GET",
        headers: wsHeaders,
      });
      ticker = setInterval(() => {
        void this.renewTimeout(container);
      }, RENEW_INTERVAL_MS);
      const upstream = await port.fetch(proxied);
      if (upstream.status !== 101 || !upstream.webSocket) {
        clearInterval(ticker);
        this.inFlight = Math.max(0, this.inFlight - 1);
        return upstream;
      }
      const containerWs = upstream.webSocket;
      const daemonGen = upstream.headers.get("x-nacho-sandbox-generation");
      containerWs.accept();
      const pair = new WebSocketPair();
      const [clientWs, hostWs] = Object.values(pair);
      hostWs.accept();
      let closed = false;
      const closeBoth = (code = 1000, reason = "closed") => {
        if (closed) {
          return;
        }
        closed = true;
        clearInterval(ticker);
        this.inFlight = Math.max(0, this.inFlight - 1);
        void this.renewTimeout(container);
        const safeCode = normalizeCloseCode(code);
        const safeReason = typeof reason === "string" ? reason.slice(0, 120) : "closed";
        try {
          hostWs.close(safeCode, safeReason);
        } catch (_) {}
        try {
          containerWs.close(safeCode, safeReason);
        } catch (_) {}
      };
      hostWs.addEventListener("message", (event) => {
        try {
          containerWs.send(event.data);
        } catch (_) {
          closeBoth(1011, "upstream_send_failed");
        }
      });
      containerWs.addEventListener("message", (event) => {
        try {
          hostWs.send(event.data);
        } catch (_) {
          closeBoth(1011, "client_send_failed");
        }
      });
      hostWs.addEventListener("close", (event) => {
        closeBoth(event.code, event.reason || "host_closed");
      });
      hostWs.addEventListener("error", () => {
        closeBoth(1011, "host_error");
      });
      containerWs.addEventListener("close", (event) => {
        closeBoth(event.code, event.reason || "container_closed");
      });
      containerWs.addEventListener("error", () => {
        closeBoth(1011, "container_error");
      });
      const respHeaders = new Headers();
      if (daemonGen) {
        respHeaders.set("x-nacho-sandbox-generation", daemonGen);
      }
      return new Response(null, {
        status: 101,
        webSocket: clientWs,
        headers: respHeaders,
      });
    } catch (error) {
      if (ticker) {
        clearInterval(ticker);
      }
      this.inFlight = Math.max(0, this.inFlight - 1);
      throw error;
    }
  }

  async fetch(request) {
    await this.rememberSession(request);
    const url = new URL(request.url);
    if (url.pathname === "/__sandbox/status") {
      if (!this.ctx.container) {
        return Response.json({
          state: "isolate_only",
          instance_size: null,
          hydrated: false,
          generation: null,
          workspace_id: null,
          r2_enabled: Boolean(this.r2Bucket()),
          detail: "Zero-container isolate (deploy with [[containers]] to enable Linux builds)",
        });
      }
      const running = Boolean(this.ctx.container.running);
      if (!running) {
        this.hydrated = false;
        this.generation = null;
        this.workspaceId = null;
      } else {
        await this.refreshHealthGeneration(this.ctx.container);
      }
      const r2Tag = this.r2Bucket() ? " · R2 persist" : "";
      return Response.json({
        state: running ? "awake" : "sleeping",
        instance_size: this.instanceSize(),
        hydrated: running && this.hydrated,
        generation: running ? this.generation : null,
        workspace_id: running ? this.workspaceId : null,
        r2_enabled: Boolean(this.r2Bucket()),
        detail: running
          ? this.hydrated
            ? `Container awake (${this.instanceSize()}) · hydrated${r2Tag}`
            : `Container awake (${this.instanceSize()})${r2Tag}`
          : `Container sleeping (${this.instanceSize()}, wakes on demand)${r2Tag}`,
      });
    }
    if (url.pathname === "/__sandbox/sleep") {
      const container = this.ctx.container;
      if (container && container.running) {
        await this.snapshotToR2(container);
        await container.destroy();
      }
      this.hydrated = false;
      this.generation = null;
      this.workspaceId = null;
      await this.ctx.storage.deleteAlarm();
      return Response.json({ ok: true, state: "sleeping" });
    }
    if (url.pathname === "/__sandbox/files/export") {
      return this.handleFileExport(request);
    }
    if (url.pathname === "/exec/ws") {
      return this.handleExecWs(request);
    }
    this.inFlight += 1;
    let ticker = null;
    try {
      const container = await this.ensureRunning();
      const port = container.getTcpPort(SANDBOX_PORT);
      const targetUrl = `http://sandbox.internal${url.pathname}${url.search}`;
      const headers = new Headers(request.headers);
      headers.delete("authorization");
      const hasBody = request.method !== "GET" && request.method !== "HEAD";
      const proxied = new Request(targetUrl, {
        method: request.method,
        headers,
        body: hasBody ? request.body : undefined,
      });
      ticker = setInterval(() => {
        void this.renewTimeout(container);
      }, RENEW_INTERVAL_MS);
      const response = await port.fetch(proxied);
      if (url.pathname === "/hydrate" && response.ok) {
        this.hydrated = true;
      } else if (url.pathname === "/reset" && response.ok) {
        this.hydrated = false;
        this.workspaceId = null;
      }
      if (url.pathname === "/exec/stream" && response.body) {
        const { readable, writable } = new TransformStream();
        const done = response.body.pipeTo(writable).finally(() => {
          clearInterval(ticker);
          this.inFlight = Math.max(0, this.inFlight - 1);
          void this.renewTimeout(container);
        });
        this.ctx.waitUntil(done);
        return new Response(readable, {
          status: response.status,
          statusText: response.statusText,
          headers: response.headers,
        });
      }
      clearInterval(ticker);
      this.inFlight = Math.max(0, this.inFlight - 1);
      await this.renewTimeout(container);
      return response;
    } catch (error) {
      if (ticker) {
        clearInterval(ticker);
      }
      this.inFlight = Math.max(0, this.inFlight - 1);
      throw error;
    }
  }
}

export { NachoSessionDo };
export default workerDefault;
