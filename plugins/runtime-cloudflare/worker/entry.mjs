import { DurableObject } from "cloudflare:workers";
import workerDefault, { NachoSessionDo } from "./build/index.js";

const SANDBOX_PORT = 8080;
const SLEEP_AFTER_MS = 10 * 60 * 1000;
const RENEW_INTERVAL_MS = 60 * 1000;
const SLEEP_DRAIN_MS = 5_000;
const SLEEP_POLL_MS = 50;
const READY_TIMEOUT_MS = 20_000;
const READY_POLL_MS = 150;
const SESSION_ID_KEY = "session_id";
const GENERATION_KEY = "generation";
const CARGO_CACHE_KEY = "cache/cargo.tar.zst";
const WS_FORWARD_HEADERS = [
  "upgrade",
  "connection",
  "sec-websocket-key",
  "sec-websocket-version",
  "sec-websocket-protocol",
  "sec-websocket-extensions",
];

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
    this.inFlight = 0;
    this.sessionId = null;
    this.generation = null;
    this.sleeping = false;
    this.activeSockets = new Set();
    const container = ctx.container;
    ctx.blockConcurrencyWhile(async () => {
      try {
        const stored = await ctx.storage.get(SESSION_ID_KEY);
        if (typeof stored === "string" && stored.length > 0) {
          this.sessionId = stored;
        }
        const storedGen = await ctx.storage.get(GENERATION_KEY);
        if (typeof storedGen === "string" && storedGen.length > 0) {
          this.generation = storedGen;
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
      const nextGeneration = crypto.randomUUID();
      await this.ctx.storage.put(GENERATION_KEY, nextGeneration);
      this.generation = nextGeneration;
      await container.start({ enableInternet: true });
      await this.renewTimeout(container);
      await this.waitUntilReady(container);
      await this.restoreFromR2(container);
    } else {
      await this.renewTimeout(container);
    }
    return container;
  }

  async waitUntilReady(container) {
    const deadline = Date.now() + READY_TIMEOUT_MS;
    const port = container.getTcpPort(SANDBOX_PORT);
    while (Date.now() < deadline) {
      try {
        const resp = await port.fetch(new Request("http://sandbox.internal/health"));
        if (resp.ok) {
          return;
        }
      } catch (_) {}
      await new Promise((resolve) => setTimeout(resolve, READY_POLL_MS));
    }
    throw new Error("nacho-sandboxd did not become healthy before timeout");
  }

  async alarm() {
    const container = this.ctx.container;
    if (this.sleeping || this.inFlight > 0) {
      await this.renewTimeout(container);
      return;
    }
    const res = await this.drainAndSleep(false);
    if (!res.ok) {
      await this.renewTimeout(container);
    }
  }

  closeActiveSockets(code, reason) {
    for (const closeStream of Array.from(this.activeSockets)) {
      closeStream(code, reason);
    }
  }

  async drainInFlight() {
    const deadline = Date.now() + SLEEP_DRAIN_MS;
    while (this.inFlight > 0 && Date.now() < deadline) {
      await new Promise((resolve) => setTimeout(resolve, SLEEP_POLL_MS));
    }
    return this.inFlight === 0;
  }

  async drainContainerRuns(container) {
    try {
      const port = container.getTcpPort(SANDBOX_PORT);
      const resp = await port.fetch(
        new Request("http://sandbox.internal/exec/drain", { method: "POST" })
      );
      if (!resp.ok) {
        return false;
      }
      const data = await resp.json();
      return Boolean(data && data.ok === true);
    } catch (_) {
      return false;
    }
  }

  async drainAndSleep(explicitSleep) {
    if (this.sleeping) {
      return {
        ok: false,
        status: 409,
        error: "sleep_in_progress",
        message: "Sandbox sleep is already in progress",
      };
    }
    this.sleeping = true;
    try {
      this.closeActiveSockets(1001, "sandbox_sleeping");
      const inFlightDrained = await this.drainInFlight();
      const container = this.ctx.container;
      if (container && container.running) {
        const execDrained = inFlightDrained && (await this.drainContainerRuns(container));
        if (!execDrained) {
          return {
            ok: false,
            status: 503,
            error: "drain_failed",
            message: explicitSleep
              ? "Active sandbox runs did not drain cleanly; skipped snapshot"
              : "Deferred sleep because sandbox runs did not drain cleanly",
          };
        }
        await this.snapshotToR2(container);
        await container.destroy();
      }
      this.hydrated = false;
      await this.ctx.storage.deleteAlarm();
      return { ok: true, status: 200, state: "sleeping" };
    } finally {
      this.sleeping = false;
    }
  }

  async handleHydrateFetch(request) {
    const container = this.ctx.container;
    if (this.sleeping || !container || !container.running || !this.hydrated) {
      return Response.json(
        {
          error: "sandbox_unavailable",
          message: "Sandbox container must be awake and hydrated for fetch",
        },
        { status: 409 }
      );
    }
    const port = container.getTcpPort(SANDBOX_PORT);
    const body = await request.text();
    const proxied = new Request("http://sandbox.internal/hydrate", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body,
    });
    this.inFlight += 1;
    try {
      const resp = await port.fetch(proxied);
      await this.renewTimeout(container);
      return resp;
    } finally {
      this.inFlight = Math.max(0, this.inFlight - 1);
    }
  }

  async handleFileExport(request) {
    const container = this.ctx.container;
    if (this.sleeping || !container || !container.running) {
      return Response.json(
        {
          error: "sandbox_unavailable",
          message: "Sandbox container is not awake",
        },
        { status: 409 }
      );
    }
    const expected = (request.headers.get("x-nacho-expected-generation") || "").trim();
    if (!expected) {
      return Response.json(
        {
          error: "invalid_input",
          message: "expected_generation is required",
        },
        { status: 400 }
      );
    }
    const genBefore = this.generation;
    if (!genBefore || expected !== genBefore) {
      return Response.json(
        {
          error: "sandbox_generation_changed",
          message: "Sandbox container generation does not match expected generation",
          generation: genBefore,
        },
        { status: 409 }
      );
    }
    const port = container.getTcpPort(SANDBOX_PORT);
    const body = await request.text();
    const proxied = new Request("http://sandbox.internal/files/export", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body,
    });
    this.inFlight += 1;
    try {
      const resp = await port.fetch(proxied);
      if (this.sleeping || !container.running || this.generation !== genBefore) {
        return Response.json(
          {
            error: "sandbox_generation_changed",
            message: "Sandbox generation changed during file export",
            generation: this.generation,
          },
          { status: 409 }
        );
      }
      await this.renewTimeout(container);
      if (!resp.ok) {
        return resp;
      }
      const data = await resp.json();
      if (this.sleeping || !container.running || this.generation !== genBefore) {
        return Response.json(
          {
            error: "sandbox_generation_changed",
            message: "Sandbox generation changed during file export",
            generation: this.generation,
          },
          { status: 409 }
        );
      }
      data.generation = genBefore;
      return Response.json(data, {
        status: resp.status,
        headers: { "x-nacho-sandbox-generation": genBefore },
      });
    } finally {
      this.inFlight = Math.max(0, this.inFlight - 1);
    }
  }

  async handleExecWs(request) {
    if (this.sleeping) {
      return Response.json(
        { error: "sandbox_unavailable", message: "Sandbox container is sleeping" },
        { status: 409 }
      );
    }
    const upgrade = request.headers.get("upgrade");
    if (!upgrade || upgrade.toLowerCase() !== "websocket") {
      return Response.json(
        { error: "upgrade_required", message: "WebSocket upgrade required" },
        { status: 426 }
      );
    }
    const expected = (request.headers.get("x-nacho-expected-generation") || "").trim();
    if (expected) {
      const existing = this.ctx.container;
      if (!existing || !existing.running || !this.generation || expected !== this.generation) {
        return Response.json(
          {
            error: "sandbox_generation_changed",
            message: "Sandbox container generation does not match expected generation",
            generation: this.generation,
          },
          { status: 409 }
        );
      }
    }
    this.inFlight += 1;
    let ticker = null;
    try {
      const container = await this.ensureRunning();
      const genAtOpen = this.generation;
      if (this.sleeping || !genAtOpen || (expected && expected !== genAtOpen)) {
        this.inFlight = Math.max(0, this.inFlight - 1);
        return Response.json(
          {
            error: this.sleeping ? "sandbox_unavailable" : "sandbox_generation_changed",
            message: this.sleeping
              ? "Sandbox container is sleeping"
              : "Sandbox container generation changed",
            generation: genAtOpen,
          },
          { status: 409 }
        );
      }
      const port = container.getTcpPort(SANDBOX_PORT);
      const wsHeaders = new Headers();
      for (const name of WS_FORWARD_HEADERS) {
        const val = request.headers.get(name);
        if (val) {
          wsHeaders.set(name, val);
        }
      }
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
      if (this.sleeping || this.generation !== genAtOpen) {
        clearInterval(ticker);
        this.inFlight = Math.max(0, this.inFlight - 1);
        try {
          containerWs.accept();
          containerWs.close(1001, "sandbox_sleeping");
        } catch (_) {}
        return Response.json(
          {
            error: this.sleeping ? "sandbox_unavailable" : "sandbox_generation_changed",
            message: "Sandbox state changed during WebSocket upgrade",
            generation: this.generation,
          },
          { status: 409 }
        );
      }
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
        this.activeSockets.delete(closeBoth);
        clearInterval(ticker);
        this.inFlight = Math.max(0, this.inFlight - 1);
        void this.renewTimeout(container);
        try {
          hostWs.close(code, reason);
        } catch (_) {}
        try {
          containerWs.close(code, reason);
        } catch (_) {}
      };
      this.activeSockets.add(closeBoth);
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
        closeBoth(event.code || 1000, event.reason || "host_closed");
      });
      hostWs.addEventListener("error", () => {
        closeBoth(1011, "host_error");
      });
      containerWs.addEventListener("close", (event) => {
        closeBoth(event.code || 1000, event.reason || "container_closed");
      });
      containerWs.addEventListener("error", () => {
        closeBoth(1011, "container_error");
      });
      return new Response(null, {
        status: 101,
        webSocket: clientWs,
        headers: { "x-nacho-sandbox-generation": genAtOpen },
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
          r2_enabled: Boolean(this.r2Bucket()),
          detail: "Zero-container isolate (deploy with [[containers]] to enable Linux builds)",
        });
      }
      const running = Boolean(this.ctx.container.running);
      if (!running) {
        this.hydrated = false;
      }
      const r2Tag = this.r2Bucket() ? " · R2 persist" : "";
      return Response.json({
        state: running ? "awake" : "sleeping",
        instance_size: this.instanceSize(),
        hydrated: running && this.hydrated,
        generation: this.generation,
        r2_enabled: Boolean(this.r2Bucket()),
        detail: running
          ? this.hydrated
            ? `Container awake (${this.instanceSize()}) · hydrated${r2Tag}`
            : `Container awake (${this.instanceSize()})${r2Tag}`
          : `Container sleeping (${this.instanceSize()}, wakes on demand)${r2Tag}`,
      });
    }
    if (url.pathname === "/__sandbox/sleep") {
      const result = await this.drainAndSleep(true);
      if (!result.ok) {
        return Response.json(
          { ok: false, error: result.error, message: result.message },
          { status: result.status || 503 }
        );
      }
      return Response.json({ ok: true, state: "sleeping" });
    }
    if (url.pathname === "/__sandbox/fetch") {
      return this.handleHydrateFetch(request);
    }
    if (url.pathname === "/__sandbox/files/export") {
      return this.handleFileExport(request);
    }
    if (url.pathname === "/exec/ws") {
      return this.handleExecWs(request);
    }
    if (this.sleeping) {
      return Response.json(
        { error: "sandbox_unavailable", message: "Sandbox container is sleeping" },
        { status: 409 }
      );
    }
    const container = await this.ensureRunning();
    const port = container.getTcpPort(SANDBOX_PORT);
    const targetUrl = `http://sandbox.internal${url.pathname}${url.search}`;
    const proxied = new Request(targetUrl, request);
    this.inFlight += 1;
    const ticker = setInterval(() => {
      void this.renewTimeout(container);
    }, RENEW_INTERVAL_MS);
    try {
      const response = await port.fetch(proxied);
      if (url.pathname === "/hydrate" && response.ok) {
        this.hydrated = true;
      } else if (url.pathname === "/reset" && response.ok) {
        this.hydrated = false;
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
      clearInterval(ticker);
      this.inFlight = Math.max(0, this.inFlight - 1);
      throw error;
    }
  }
}

export { NachoSessionDo };
export default workerDefault;
