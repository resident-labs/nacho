import { DurableObject } from "cloudflare:workers";
import workerDefault, { NachoSessionDo } from "./build/index.js";

const SANDBOX_PORT = 8080;
const SLEEP_AFTER_MS = 10 * 60 * 1000;
const RENEW_INTERVAL_MS = 60 * 1000;
const READY_TIMEOUT_MS = 20_000;
const READY_POLL_MS = 150;
const SESSION_ID_KEY = "session_id";
const CARGO_CACHE_KEY = "cache/cargo.tar.zst";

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

  workspaceKey() {
    const clean = sanitizeKeyPart(this.sessionId);
    return clean ? `sessions/${clean}/workspace.tar.zst` : null;
  }

  async deleteR2Snapshots() {
    const bucket = this.r2Bucket();
    if (!bucket) {
      return;
    }
    const keys = [this.workspaceKey(), this.persistKey()].filter(Boolean);
    if (keys.length > 0) {
      await bucket.delete(keys);
    }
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
      if (resp.status === 204) {
        return true;
      }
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
          return true;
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
    const restoredWorkspace = await this.restoreScope(port, this.workspaceKey(), "workspace");
    if (restoredWorkspace) {
      this.hydrated = true;
    }
  }

  async snapshotToR2(container) {
    if (!this.r2Bucket() || !container || !container.running) {
      return { ok: false };
    }
    const port = container.getTcpPort(SANDBOX_PORT);
    const workspaceOk = await this.snapshotScope(port, this.workspaceKey(), "workspace", false);
    await this.snapshotScope(port, this.persistKey(), "persist", false);
    await this.snapshotScope(port, CARGO_CACHE_KEY, "cargo", true);
    return { ok: workspaceOk };
  }

  async ensureRunning() {
    const container = this.ctx.container;
    if (!container) {
      throw new Error("ctx.container is unavailable on this Durable Object");
    }
    if (!container.running) {
      this.hydrated = false;
      this.generation = null;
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
    if (!container || !container.running) {
      return;
    }
    try {
      const port = container.getTcpPort(SANDBOX_PORT);
      const resp = await port.fetch(new Request("http://sandbox.internal/health"));
      if (!resp.ok) {
        return;
      }
      const data = await resp.json().catch(() => null);
      if (data && typeof data.generation === "string" && data.generation.length > 0) {
        this.generation = data.generation;
      }
      if (data && typeof data.hydrated === "boolean") {
        this.hydrated = data.hydrated;
      }
    } catch (_) {}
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
          can_sleep: false,
          r2_enabled: Boolean(this.r2Bucket()),
          detail: "Zero-container isolate (deploy with [[containers]] to enable Linux builds)",
        });
      }
      const running = Boolean(this.ctx.container.running);
      if (!running) {
        this.hydrated = false;
        this.generation = null;
      } else if (!this.generation) {
        await this.refreshHealthGeneration(this.ctx.container);
      }
      const r2Enabled = Boolean(this.r2Bucket());
      const r2Tag = r2Enabled ? " · R2 persist" : "";
      return Response.json({
        state: running ? "awake" : "sleeping",
        instance_size: this.instanceSize(),
        hydrated: running && this.hydrated,
        generation: running ? this.generation : null,
        can_sleep: r2Enabled,
        r2_enabled: r2Enabled,
        detail: running
          ? this.hydrated
            ? `Container awake (${this.instanceSize()}) · hydrated${r2Tag}`
            : `Container awake (${this.instanceSize()})${r2Tag}`
          : `Container sleeping (${this.instanceSize()}, wakes on demand)${r2Tag}`,
      });
    }
    if (url.pathname === "/__sandbox/sleep") {
      if (!this.r2Bucket()) {
        return Response.json(
          {
            ok: false,
            code: "sleep_unsupported",
            error: "R2 persistence (NACHO_STORAGE) is required for durable container sleep",
          },
          { status: 400 }
        );
      }
      const container = this.ctx.container;
      if (container && container.running) {
        const snap = await this.snapshotToR2(container);
        if (!snap.ok) {
          return Response.json(
            {
              ok: false,
              code: "sleep_snapshot_failed",
              error: "Failed to snapshot workspace to R2 before sleep",
            },
            { status: 500 }
          );
        }
        await container.destroy();
      }
      this.hydrated = false;
      this.generation = null;
      await this.ctx.storage.deleteAlarm();
      return Response.json({ ok: true, state: "sleeping" });
    }
    if (url.pathname === "/__sandbox/destroy") {
      const container = this.ctx.container;
      if (!container) {
        return Response.json(
          {
            ok: false,
            code: "compute_unavailable",
            error: "ctx.container is unavailable on this Durable Object",
          },
          { status: 400 }
        );
      }
      if (container.running) {
        await container.destroy();
      }
      await this.deleteR2Snapshots();
      this.hydrated = false;
      this.generation = null;
      await this.ctx.storage.deleteAlarm();
      return Response.json({ ok: true, state: "sleeping" });
    }
    if (url.pathname === "/reset") {
      const container = this.ctx.container;
      if (!container) {
        return Response.json(
          {
            ok: false,
            code: "compute_unavailable",
            error: "ctx.container is unavailable on this Durable Object",
          },
          { status: 400 }
        );
      }
      if (!container.running) {
        await this.deleteR2Snapshots();
        this.hydrated = false;
        this.generation = null;
        await this.ctx.storage.deleteAlarm();
        return Response.json({
          ok: true,
          hydrated: false,
          files_written: 0,
          files_deleted: 0,
        });
      }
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
        await this.deleteR2Snapshots();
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
