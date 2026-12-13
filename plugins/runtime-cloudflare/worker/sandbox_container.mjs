import {
  CARGO_CACHE_KEY,
  LifecycleError,
  abortSandboxExport,
  downloadAndRestoreMetaSidecar,
  exportAndUploadMetaSidecar,
  markSandboxRestoredEmpty,
  newMetaKey,
  newWorkspaceKey,
  persistKey,
  restoreScopeBestEffort,
  sha256Hex,
  snapshotScopeBestEffort,
  streamWorkspaceExportToR2,
  streamWorkspaceImportFromR2,
} from "./sandbox_storage.mjs";

export { LifecycleError, sha256Hex };

export const MAX_HYDRATE_RESPONSE_BYTES = 64 * 1024;
const SANDBOX_PORT = 8080;
export const SLEEP_AFTER_MS = 10 * 60 * 1000;
export const PLATFORM_GRACE_MS = 5 * 60 * 1000;
export const MAX_INACTIVITY_TIMEOUT_MS = 6 * 60 * 60 * 1000;
export const MAX_SLEEP_RETRIES = 5;
export const SLEEP_RETRY_BASE_MS = 30 * 1000;
export const DEFAULT_FREEZE_LEASE_MS = 60 * 1000;
const RENEW_INTERVAL_MS = 60 * 1000;
export const READY_TIMEOUT_MS = 45_000;
const READY_PROBE_TIMEOUT_MS = 3_000;
const READY_POLL_MS = 150;
const START_MAX_ATTEMPTS = 3;
const START_RETRY_BACKOFF_MS = 500;
const CAPACITY_RETRY_INITIAL_MS = 1_000;
const CAPACITY_RETRY_MAX_MS = 16_000;
export const MAX_EXEC_MS = 630_000;
export const DEFAULT_HEALTH_TIMEOUT_MS = 10_000;
const SESSION_ID_KEY = "session_id";
const PRE_UPGRADE_RETRY_KEY = "pre_upgrade_sleep_retry";
const LAST_EXIT_KEY = "last_exit";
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

async function readCappedText(response, maxBytes = MAX_HYDRATE_RESPONSE_BYTES, { signal = null } = {}) {
  if (!response.body) {
    return { text: "", truncated: false, bytesRead: 0 };
  }
  if (signal?.aborted) {
    throw signal.reason || new Error("aborted");
  }
  const reader = response.body.getReader();
  const decoder = new TextDecoder();
  let text = "";
  let total = 0;
  let truncated = false;
  const onAbort = () => {
    void reader.cancel(signal.reason).catch(() => {});
  };
  if (signal) {
    signal.addEventListener("abort", onAbort, { once: true });
  }
  try {
    while (true) {
      if (signal?.aborted) {
        throw signal.reason || new Error("aborted");
      }
      const { value, done } = await reader.read();
      if (signal?.aborted) {
        throw signal.reason || new Error("aborted");
      }
      if (done) {
        break;
      }
      if (!value || value.byteLength === 0) {
        continue;
      }
      if (total + value.byteLength > maxBytes) {
        const remaining = maxBytes - total;
        if (remaining > 0) {
          text += decoder.decode(value.subarray(0, remaining), { stream: false });
          total += remaining;
        }
        truncated = true;
        await reader.cancel().catch(() => {});
        break;
      }
      text += decoder.decode(value, { stream: true });
      total += value.byteLength;
    }
    if (!truncated) {
      text += decoder.decode();
    }
  } finally {
    if (signal) {
      signal.removeEventListener("abort", onAbort);
    }
    try {
      reader.releaseLock();
    } catch (_) {}
  }
  return { text, truncated, bytesRead: total };
}

function isCapacityError(message) {
  return typeof message === "string" && /no container instance that can be provided/i.test(message);
}

function errorJsonResponse(status, code, message) {
  return Response.json({ ok: false, code, error: message }, { status });
}

function directOpErrorResponse(status, code, message) {
  return Response.json({ ok: false, code, error: code, message }, { status });
}

function extractWorkspaceId(health) {
  return health && typeof health.workspace_id === "string" && health.workspace_id.length > 0
    ? health.workspace_id
    : null;
}

export function createSandboxContainer(BaseClass) {
  return class SandboxContainer extends BaseClass {
    constructor(ctx, env) {
      super(ctx, env);
      this.hydrated = false;
      this.hydratedGeneration = null;
      this.generation = null;
      this.workspaceId = null;
      this.inFlight = 0;
      this.maxExecMs = MAX_EXEC_MS;
      this.healthTimeoutMs = DEFAULT_HEALTH_TIMEOUT_MS;
      this.readyTimeoutMs = READY_TIMEOUT_MS;
      this.capacityRetryInitialMs = CAPACITY_RETRY_INITIAL_MS;
      this.admissionClosed = false;
      this.wakePromise = null;
      this.wakeResetsOnLoss = false;
      this.sleepPromise = null;
      this.clearPromise = null;
      this.sessionId = null;
      this.schemaReady = false;
      this.inactivityTimeoutError = null;
      this.lastExit = null;
      this.monitorSeq = 0;
      this.lastExitMonitorId = 0;
      this.activeMonitor = null;
      const container = ctx.container;
      ctx.blockConcurrencyWhile(async () => {
        let row = null;
        let preUpgradeRetry = null;
        try {
          const savedExit = await ctx.storage.get(LAST_EXIT_KEY);
          if (savedExit && typeof savedExit === "object") {
            this.lastExit = savedExit;
          }
          this.ensureSchema();
          row = this.readLifecycleRow();
          if (row && typeof row.session_id === "string" && row.session_id.length > 0) {
            this.sessionId = row.session_id;
          } else {
            const stored = await ctx.storage.get(SESSION_ID_KEY);
            if (typeof stored === "string" && stored.length > 0) {
              this.sessionId = stored;
            }
            preUpgradeRetry = await ctx.storage.get(PRE_UPGRADE_RETRY_KEY);
          }
        } catch (_) {}
        if (container && container.running) {
          const retryCount = row ? row.sleep_retry_count : Number(preUpgradeRetry?.count || 0);
          const timeoutMs = this.startupInactivityTimeoutMs(retryCount);
          await this.applyInactivityTimeout(container, timeoutMs);
        }
      });
    }

    startupInactivityTimeoutMs(retryCount) {
      if (retryCount > MAX_SLEEP_RETRIES) {
        return MAX_INACTIVITY_TIMEOUT_MS;
      }
      if (retryCount > 0) {
        const retryDelay = SLEEP_RETRY_BASE_MS * (2 ** (retryCount - 1));
        return Math.min(retryDelay + PLATFORM_GRACE_MS, MAX_INACTIVITY_TIMEOUT_MS);
      }
      return SLEEP_AFTER_MS + PLATFORM_GRACE_MS;
    }

    ensureSchema() {
      if (this.schemaReady) {
        return;
      }
      const sql = this.ctx.storage?.sql;
      if (!sql || typeof sql.exec !== "function") {
        throw new Error("DO SQLite storage is unavailable on SandboxContainer");
      }
      sql.exec(`
        CREATE TABLE IF NOT EXISTS workspace_lifecycle (
          id INTEGER PRIMARY KEY CHECK (id = 1),
          session_id TEXT NOT NULL,
          last_admitted_generation TEXT,
          restore_pending INTEGER NOT NULL DEFAULT 0,
          clear_pending INTEGER NOT NULL DEFAULT 0,
          snapshot_kind TEXT NOT NULL DEFAULT 'absent',
          snapshot_r2_key TEXT,
          snapshot_sha256 TEXT,
          snapshot_bytes INTEGER NOT NULL DEFAULT 0,
          snapshot_generation TEXT,
          meta_r2_key TEXT,
          meta_sha256 TEXT,
          sleep_error TEXT,
          sleep_retry_count INTEGER NOT NULL DEFAULT 0,
          reset_gen INTEGER NOT NULL DEFAULT 0,
          updated_at INTEGER NOT NULL DEFAULT 0
        )
      `);
      for (const col of ["meta_r2_key TEXT", "meta_sha256 TEXT", "reset_gen INTEGER NOT NULL DEFAULT 0"]) {
        try {
          sql.exec(`ALTER TABLE workspace_lifecycle ADD COLUMN ${col}`);
        } catch (_) {}
      }
      this.schemaReady = true;
    }

    readLifecycleRow() {
      this.ensureSchema();
      const rows = this.ctx.storage.sql
        .exec("SELECT * FROM workspace_lifecycle WHERE id = 1")
        .toArray();
      if (!rows || rows.length === 0) {
        return null;
      }
      const r = rows[0];
      return {
        session_id: r.session_id,
        last_admitted_generation: r.last_admitted_generation ?? null,
        restore_pending: Boolean(r.restore_pending),
        clear_pending: Boolean(r.clear_pending),
        snapshot_kind: r.snapshot_kind || "absent",
        snapshot_r2_key: r.snapshot_r2_key ?? null,
        snapshot_sha256: r.snapshot_sha256 ?? null,
        snapshot_bytes: Number(r.snapshot_bytes || 0),
        snapshot_generation: r.snapshot_generation ?? null,
        meta_r2_key: r.meta_r2_key ?? null,
        meta_sha256: r.meta_sha256 ?? null,
        sleep_error: r.sleep_error ?? null,
        sleep_retry_count: Number(r.sleep_retry_count || 0),
        reset_gen: Number(r.reset_gen || 0),
        updated_at: Number(r.updated_at || 0),
      };
    }

    writeLifecycleRow(state) {
      this.ensureSchema();
      const now = Date.now();
      this.ctx.storage.sql.exec(
        `INSERT INTO workspace_lifecycle (
          id, session_id, last_admitted_generation, restore_pending, clear_pending,
          snapshot_kind, snapshot_r2_key, snapshot_sha256, snapshot_bytes,
          snapshot_generation, meta_r2_key, meta_sha256, sleep_error, sleep_retry_count,
          reset_gen, updated_at
        ) VALUES (1, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
        ON CONFLICT(id) DO UPDATE SET
          session_id = excluded.session_id,
          last_admitted_generation = excluded.last_admitted_generation,
          restore_pending = excluded.restore_pending,
          clear_pending = excluded.clear_pending,
          snapshot_kind = excluded.snapshot_kind,
          snapshot_r2_key = excluded.snapshot_r2_key,
          snapshot_sha256 = excluded.snapshot_sha256,
          snapshot_bytes = excluded.snapshot_bytes,
          snapshot_generation = excluded.snapshot_generation,
          meta_r2_key = excluded.meta_r2_key,
          meta_sha256 = excluded.meta_sha256,
          sleep_error = excluded.sleep_error,
          sleep_retry_count = excluded.sleep_retry_count,
          reset_gen = excluded.reset_gen,
          updated_at = excluded.updated_at`,
        state.session_id,
        state.last_admitted_generation ?? null,
        state.restore_pending ? 1 : 0,
        state.clear_pending ? 1 : 0,
        state.snapshot_kind || "absent",
        state.snapshot_r2_key ?? null,
        state.snapshot_sha256 ?? null,
        Number(state.snapshot_bytes || 0),
        state.snapshot_generation ?? null,
        state.meta_r2_key ?? null,
        state.meta_sha256 ?? null,
        state.sleep_error ?? null,
        Number(state.sleep_retry_count || 0),
        Number(state.reset_gen || 0),
        now,
      );
    }

    defaultRow(sessionId) {
      return {
        session_id: sessionId || this.sessionId || "unknown",
        last_admitted_generation: null,
        restore_pending: false,
        clear_pending: false,
        snapshot_kind: "absent",
        snapshot_r2_key: null,
        snapshot_sha256: null,
        snapshot_bytes: 0,
        snapshot_generation: null,
        meta_r2_key: null,
        meta_sha256: null,
        sleep_error: null,
        sleep_retry_count: 0,
        reset_gen: 0,
      };
    }

    instanceSize() {
      return this.env?.NACHO_CONTAINER_SIZE || "2 vCPU / 8 GiB / 20 GB";
    }

    r2Bucket() {
      return this.env?.NACHO_STORAGE || null;
    }

    rememberSessionFromHeader(request) {
      const raw = request.headers.get("x-nacho-session-id");
      if (typeof raw === "string" && raw.length > 0) {
        this.sessionId = raw;
      }
    }

    attachContainerMonitor(container, generation = null) {
      if (!container || typeof container.monitor !== "function") {
        this.activeMonitor = null;
        return null;
      }
      let monitorPromise;
      try {
        monitorPromise = container.monitor();
      } catch (_) {
        this.activeMonitor = null;
        return null;
      }
      const mon = {
        id: ++this.monitorSeq,
        generation: generation || null,
        destroyReason: null,
        settled: false,
        exitError: null,
        done: null,
      };
      this.activeMonitor = mon;
      mon.done = Promise.resolve(monitorPromise).then(
        () => this.recordContainerExit(mon, 0, null),
        (err) => {
          const code = typeof err?.exitCode === "number" ? err.exitCode : null;
          const message = err?.message || String(err);
          mon.exitError = message;
          return this.recordContainerExit(mon, code, message);
        },
      );
      return mon;
    }

    setMonitorGeneration(mon, generation) {
      if (mon && typeof generation === "string" && generation.length > 0) {
        mon.generation = generation;
      }
    }

    async recordContainerExit(mon, code, error) {
      if (mon) {
        if (mon.settled) {
          return;
        }
        mon.settled = true;
        if (this.activeMonitor === mon) {
          this.activeMonitor = null;
        }
      }
      const initiatedBy = mon ? mon.destroyReason : null;
      const generation = mon ? mon.generation : null;
      const entry = {
        at_ms: Date.now(),
        generation,
        code,
        error,
        initiated_by: initiatedBy,
      };
      if (!initiatedBy) {
        console.error(`[sandbox_container] container exited unexpectedly: ${JSON.stringify(entry)}`);
      }
      if (mon && mon.id < this.lastExitMonitorId) {
        return;
      }
      if (mon) {
        this.lastExitMonitorId = mon.id;
      }
      this.lastExit = entry;
      try {
        await this.ctx.storage.put(LAST_EXIT_KEY, entry);
      } catch (_) {}
    }

    async destroyContainer(container, reason) {
      const mon = this.activeMonitor;
      if (mon) {
        mon.destroyReason = reason;
      }
      try {
        await container.destroy();
      } catch (err) {
        if (mon && mon.destroyReason === reason) {
          mon.destroyReason = null;
        }
        throw err;
      }
    }

    formatLastExitSuffix(expectedGeneration) {
      if (!expectedGeneration || !this.lastExit || this.lastExit.generation !== expectedGeneration) {
        return "";
      }
      const { at_ms: atMs, code, error, initiated_by: initiatedBy } = this.lastExit;
      const parts = [
        `at_ms=${atMs}`,
        `generation=${expectedGeneration}`,
        `initiated_by=${initiatedBy || "unexpected"}`,
      ];
      if (code !== null && code !== undefined) {
        parts.push(`code=${code}`);
      }
      if (error) {
        parts.push(`error=${error}`);
      }
      return ` (last_exit: ${parts.join(", ")})`;
    }

    async applyInactivityTimeout(container, timeoutMs, { strict = false } = {}) {
      if (!container) {
        return;
      }
      if (typeof container.setInactivityTimeout !== "function") {
        const msg = "ctx.container.setInactivityTimeout is unavailable";
        this.inactivityTimeoutError = msg;
        console.error(`[sandbox_container] ${msg}`);
        if (strict) {
          throw new Error(msg);
        }
        return;
      }
      try {
        await container.setInactivityTimeout(timeoutMs);
        this.inactivityTimeoutError = null;
      } catch (err) {
        const msg = err?.message || String(err);
        this.inactivityTimeoutError = msg;
        console.error(`[sandbox_container] setInactivityTimeout(${timeoutMs}) failed: ${msg}`);
        if (strict) {
          throw err;
        }
      }
    }

    async renewTimeout(container, alarmDelayMs = SLEEP_AFTER_MS, { strict = false } = {}) {
      if (!strict && (!container || !container.running || this.clearPromise)) {
        return;
      }
      const maxAlarmDelay = Math.max(1_000, MAX_INACTIVITY_TIMEOUT_MS - PLATFORM_GRACE_MS);
      const boundedAlarm = Math.min(Math.max(alarmDelayMs, 1_000), maxAlarmDelay);
      const platformTimeout = Math.min(boundedAlarm + PLATFORM_GRACE_MS, MAX_INACTIVITY_TIMEOUT_MS);
      await this.applyInactivityTimeout(container, platformTimeout, { strict });
      try {
        await this.ctx.storage.setAlarm(Date.now() + boundedAlarm);
      } catch (err) {
        if (strict) throw err;
      }
    }

    async fetchHealth(container, { signal } = {}) {
      const port = container.getTcpPort(SANDBOX_PORT);
      let ownController = null;
      let timer = null;
      let effectiveSignal = signal;
      if (!effectiveSignal && this.healthTimeoutMs > 0) {
        ownController = new AbortController();
        effectiveSignal = ownController.signal;
        timer = setTimeout(() => {
          ownController.abort(new Error("health probe timed out"));
        }, this.healthTimeoutMs);
      }
      try {
        const req = effectiveSignal
          ? new Request("http://sandbox.internal/health", { signal: effectiveSignal })
          : new Request("http://sandbox.internal/health");
        const resp = await port.fetch(req);
        if (!resp.ok) {
          throw new Error(`sandboxd /health returned ${resp.status}`);
        }
        const data = await resp.json();
        if (!data || typeof data.generation !== "string" || data.generation.length === 0) {
          throw new Error("sandboxd /health missing generation");
        }
        return data;
      } finally {
        if (timer !== null) {
          clearTimeout(timer);
        }
      }
    }

    async readPreUpgradeRetry() {
      let value;
      try {
        value = await this.ctx.storage.get(PRE_UPGRADE_RETRY_KEY);
      } catch (err) {
        throw new LifecycleError(
          500,
          "storage_read_failed",
          `failed to read pre-upgrade retry marker: ${err?.message || err}`,
        );
      }
      if (value === undefined || value === null) {
        return null;
      }
      const count = Number(value?.count);
      if (!Number.isFinite(count) || count <= 0) {
        throw new LifecycleError(
          500,
          "storage_read_failed",
          "malformed pre-upgrade retry marker in storage",
        );
      }
      return {
        count,
        error: typeof value.error === "string" ? value.error : null,
      };
    }

    async clearPreUpgradeRetry() {
      if (typeof this.ctx.storage.delete === "function") {
        await this.ctx.storage.delete(PRE_UPGRADE_RETRY_KEY);
      } else {
        await this.ctx.storage.put(PRE_UPGRADE_RETRY_KEY, null);
      }
    }

    async verifyAdmittedState(container, { adoptPreUpgrade }) {
      const row = this.readLifecycleRow();
      if (row === null) {
        if (!container.running) {
          const pre = await this.readPreUpgradeRetry();
          if (pre) {
            throw new LifecycleError(
              503,
              "workspace_lost_unexpectedly",
              "pre-upgrade container stopped before clean sleep or adoption",
            );
          }
          return { kind: "fresh", row: null, health: null };
        }
        let health;
        try {
          health = await this.fetchHealth(container);
        } catch (err) {
          throw new LifecycleError(
            503,
            "workspace_unhealthy",
            `pre-upgrade container health failed: ${err?.message || err}`,
          );
        }
        if (!adoptPreUpgrade) {
          return { kind: "pre_upgrade_live", row: null, health };
        }
        if (this.readLifecycleRow() !== null) {
          throw new LifecycleError(
            409,
            "clear_pending",
            "workspace lifecycle state changed during adoption",
          );
        }
        const adopted = {
          ...this.defaultRow(this.sessionId),
          last_admitted_generation: health.generation,
          restore_pending: false,
          clear_pending: false,
          snapshot_kind: "absent",
        };
        this.writeLifecycleRow(adopted);
        try {
          await this.clearPreUpgradeRetry();
        } catch (_) {}
        this.generation = health.generation;
        this.workspaceId = extractWorkspaceId(health);
        this.hydrated = Boolean(health.hydrated);
        this.hydratedGeneration = this.hydrated ? health.generation : null;
        return { kind: "admitted", row: adopted, health };
      }
      if (row.clear_pending) {
        throw new LifecycleError(
          409,
          "clear_pending",
          "workspace disposal is pending; retry clear before resuming",
        );
      }
      if (row.restore_pending) {
        return { kind: "interrupted_restore", row, health: null };
      }
      if (row.last_admitted_generation) {
        if (!container.running) {
          this.generation = null;
          this.workspaceId = null;
          this.hydrated = false;
      this.hydratedGeneration = null;
          throw new LifecycleError(
            503,
            "workspace_lost_unexpectedly",
            `container stopped without a committed workspace snapshot${this.formatLastExitSuffix(row.last_admitted_generation)}`,
          );
        }
        let health;
        try {
          health = await this.fetchHealth(container);
        } catch (err) {
          this.generation = null;
          this.workspaceId = null;
          this.hydrated = false;
      this.hydratedGeneration = null;
          throw new LifecycleError(
            503,
            "workspace_health_check_failed",
            `container health verification failed: ${err?.message || err}`,
          );
        }
        if (health.generation !== row.last_admitted_generation) {
          this.generation = null;
          this.workspaceId = null;
          this.hydrated = false;
      this.hydratedGeneration = null;
          throw new LifecycleError(
            503,
            "workspace_lost_unexpectedly",
            `container restarted with a different boot generation without a committed snapshot${this.formatLastExitSuffix(row.last_admitted_generation)}`,
          );
        }
        this.generation = health.generation;
        this.workspaceId = extractWorkspaceId(health);
        this.hydrated = Boolean(health.hydrated);
        this.hydratedGeneration = this.hydrated ? health.generation : null;
        return { kind: "admitted", row, health };
      }
      return { kind: "sleeping", row, health: null };
    }

    async retirePartialContainer(container, row) {
      if (container.running) {
        try {
          await this.destroyContainer(container, "retire_partial");
        } catch (err) {
          throw new LifecycleError(
            502,
            "container_destroy_failed",
            `failed to retire partial restore container: ${err?.message || err}`,
          );
        }
      }
      this.generation = null;
      this.workspaceId = null;
      this.hydrated = false;
      this.hydratedGeneration = null;
      const cleared = { ...row, restore_pending: false };
      this.writeLifecycleRow(cleared);
      return cleared;
    }

    async waitUntilReady(
      container,
      timeoutMs = READY_TIMEOUT_MS,
      probeTimeoutMs = READY_PROBE_TIMEOUT_MS,
      mon = null,
    ) {
      const startedAt = Date.now();
      const deadline = startedAt + timeoutMs;
      let probes = 0;
      let lastError = "none";
      while (true) {
        if (mon?.settled) {
          lastError = mon.exitError || "container exited before becoming healthy";
          break;
        }
        const remaining = deadline - Date.now();
        if (remaining <= 0) {
          break;
        }
        probes += 1;
        const controller = new AbortController();
        let timer = null;
        try {
          const probeMs = Math.max(1, Math.min(probeTimeoutMs, remaining));
          const timeoutPromise = new Promise((_, reject) => {
            timer = setTimeout(() => {
              controller.abort(new Error("health probe timed out"));
              reject(new Error("health probe timed out"));
            }, probeMs);
          });
          const racers = [
            this.fetchHealth(container, { signal: controller.signal }),
            timeoutPromise,
          ];
          if (mon?.done) {
            racers.push(
              mon.done.then(() => {
                const msg = mon.exitError || "container exited before becoming healthy";
                controller.abort(new Error(msg));
                throw new Error(msg);
              }),
            );
          }
          const health = await Promise.race(racers);
          this.setMonitorGeneration(this.activeMonitor, health.generation);
          this.generation = health.generation;
          this.workspaceId = extractWorkspaceId(health);
          return health;
        } catch (err) {
          lastError = err?.message || String(err);
        } finally {
          if (timer !== null) {
            clearTimeout(timer);
          }
        }
        if (mon?.settled) {
          lastError = mon.exitError || "container exited before becoming healthy";
          break;
        }
        const sleepMs = Math.min(READY_POLL_MS, deadline - Date.now());
        if (sleepMs <= 0) {
          break;
        }
        let sleepTimer = null;
        try {
          const sleepPromise = new Promise((resolve) => {
            sleepTimer = setTimeout(resolve, sleepMs);
          });
          await (mon?.done ? Promise.race([sleepPromise, mon.done]) : sleepPromise);
        } finally {
          if (sleepTimer !== null) {
            clearTimeout(sleepTimer);
          }
        }
      }
      const elapsedMs = Date.now() - startedAt;
      const running = Boolean(container.running);
      const detail = `nacho-sandboxd did not become healthy before timeout (elapsed_ms=${elapsedMs}, running=${running}, probes=${probes}, last_error=${lastError})`;
      console.error(`[sandbox_container] sandbox_start_timeout: ${detail}`);
      throw new LifecycleError(503, "sandbox_start_timeout", detail);
    }

    async startAndWaitReady(container) {
      const startedAt = Date.now();
      let capacityDeadline = null;
      let nonCapacityAttempts = 0;
      let capacityAttempt = 0;
      while (true) {
        const waitBudgetMs = capacityDeadline !== null
          ? capacityDeadline - Date.now()
          : this.readyTimeoutMs;
        if (capacityDeadline !== null && waitBudgetMs <= 0) {
          throw new LifecycleError(
            503,
            "sandbox_start_timeout",
            "nacho-sandboxd capacity retry deadline exceeded",
          );
        }
        let mon = null;
        try {
          await container.start({ enableInternet: true });
          mon = this.attachContainerMonitor(container);
          await this.renewTimeout(container);
          const readyBudgetMs = capacityDeadline !== null
            ? Math.max(0, capacityDeadline - Date.now())
            : this.readyTimeoutMs;
          const health = await this.waitUntilReady(
            container,
            readyBudgetMs,
            READY_PROBE_TIMEOUT_MS,
            mon,
          );
          this.setMonitorGeneration(mon, health.generation);
          return health;
        } catch (err) {
          const errMsg = err?.message || String(err);
          const capacityFailure = isCapacityError(mon?.exitError) || isCapacityError(errMsg);
          const isStartTimeout = err instanceof LifecycleError && err.code === "sandbox_start_timeout";
          if (!isStartTimeout && !capacityFailure) {
            throw err;
          }
          try {
            await this.destroyContainer(container, "start_timeout");
          } catch (destroyErr) {
            const destroyMsg = destroyErr?.message || String(destroyErr);
            console.error(
              `[sandbox_container] destroy after sandbox_start_timeout failed: ${destroyMsg}`,
            );
            throw new LifecycleError(
              503,
              "sandbox_start_timeout",
              `${errMsg}; destroy_error=${destroyMsg}`,
            );
          }
          if (capacityFailure) {
            if (capacityDeadline === null) {
              capacityDeadline = startedAt + this.readyTimeoutMs;
            }
            const delayMs = Math.min(
              this.capacityRetryInitialMs * (2 ** capacityAttempt),
              CAPACITY_RETRY_MAX_MS,
            );
            const remaining = capacityDeadline - Date.now();
            if (remaining <= delayMs) {
              if (err instanceof LifecycleError) {
                throw err;
              }
              throw new LifecycleError(503, "sandbox_start_timeout", errMsg);
            }
            capacityAttempt += 1;
            await new Promise((resolve) => setTimeout(resolve, delayMs));
            continue;
          }
          nonCapacityAttempts += 1;
          const delayMs = START_RETRY_BACKOFF_MS * nonCapacityAttempts;
          if (
            nonCapacityAttempts >= START_MAX_ATTEMPTS
            || (capacityDeadline !== null && capacityDeadline - Date.now() <= delayMs)
          ) {
            throw err;
          }
          await new Promise((resolve) => setTimeout(resolve, delayMs));
        }
      }
    }

    async ensureRunning({ resetOnLoss = false } = {}) {
      while (this.wakePromise) {
        if (!resetOnLoss || this.wakeResetsOnLoss) {
          return await this.wakePromise;
        }
        try {
          return await this.wakePromise;
        } catch (err) {
          if (!(err instanceof LifecycleError) || err.code !== "workspace_lost_unexpectedly") {
            throw err;
          }
        }
      }
      this.wakeResetsOnLoss = resetOnLoss;
      const promise = this._ensureRunningInner({ resetOnLoss }).finally(() => {
        if (this.wakePromise === promise) {
          this.wakePromise = null;
          this.wakeResetsOnLoss = false;
        }
      });
      this.wakePromise = promise;
      return await promise;
    }

    freshLifecycleRow(baseRow, resetGen) {
      return {
        ...baseRow,
        last_admitted_generation: null,
        restore_pending: false,
        clear_pending: false,
        snapshot_kind: "absent",
        snapshot_r2_key: null,
        snapshot_sha256: null,
        snapshot_bytes: 0,
        snapshot_generation: null,
        meta_r2_key: null,
        meta_sha256: null,
        sleep_error: null,
        sleep_retry_count: 0,
        reset_gen: resetGen,
      };
    }

    async resetLostWorkspace(container, row) {
      if (container && container.running) {
        await this.destroyContainer(container, "reset_lost");
      }
      const keysToDelete = [];
      if (row && row.snapshot_kind === "present" && row.snapshot_r2_key) {
        keysToDelete.push(row.snapshot_r2_key);
      }
      if (row && row.meta_r2_key) {
        keysToDelete.push(row.meta_r2_key);
      }
      const baseRow = row ? { ...row } : this.defaultRow(this.sessionId);
      if (this.sessionId && baseRow.session_id === "unknown") {
        baseRow.session_id = this.sessionId;
      }
      this.writeLifecycleRow(this.freshLifecycleRow(baseRow, Number(baseRow.reset_gen || 0)));
      try {
        await this.clearPreUpgradeRetry();
      } catch (_) {}
      this.hydrated = false;
      this.hydratedGeneration = null;
      this.generation = null;
      this.workspaceId = null;
      try {
        await this.ctx.storage.deleteAlarm();
      } catch (_) {}
      const bucket = this.r2Bucket();
      if (bucket && keysToDelete.length > 0) {
        for (const key of keysToDelete) {
          try {
            await bucket.delete(key);
          } catch (_) {}
        }
      }
    }

    async _ensureRunningInner({ resetOnLoss = false } = {}) {
      const container = this.ctx.container;
      if (!container) {
        throw new LifecycleError(
          503,
          "container_unavailable",
          "ctx.container is unavailable on this Durable Object",
        );
      }
      let decision;
      try {
        decision = await this.verifyAdmittedState(container, { adoptPreUpgrade: true });
      } catch (err) {
        if (resetOnLoss && err instanceof LifecycleError && err.code === "workspace_lost_unexpectedly") {
          const row = this.readLifecycleRow();
          try {
            await this.resetLostWorkspace(container, row);
          } catch (resetErr) {
            throw new LifecycleError(
              503,
              "workspace_reset_failed",
              `workspace lost and reset failed: ${resetErr?.message || resetErr}`,
            );
          }
        }
        throw err;
      }
      if (decision.kind === "admitted") {
        await this.renewTimeout(container);
        return { container, row: decision.row };
      }
      let baseRow;
      if (decision.kind === "interrupted_restore") {
        baseRow = await this.retirePartialContainer(container, decision.row);
      } else {
        if (container.running) {
          try {
            await this.destroyContainer(container, "unadmitted");
          } catch (err) {
            throw new LifecycleError(
              502,
              "container_destroy_failed",
              `failed to destroy unadmitted container: ${err?.message || err}`,
            );
          }
        }
        baseRow = decision.row ? { ...decision.row } : this.defaultRow(this.sessionId);
      }
      if (this.sessionId && baseRow.session_id === "unknown") {
        baseRow.session_id = this.sessionId;
      }
      this.writeLifecycleRow({ ...baseRow, restore_pending: true });
      try {
        this.hydrated = false;
      this.hydratedGeneration = null;
        this.generation = null;
        this.workspaceId = null;
        const health = await this.startAndWaitReady(container);
        const port = container.getTcpPort(SANDBOX_PORT);
        const bucket = this.r2Bucket();
        await restoreScopeBestEffort(bucket, port, CARGO_CACHE_KEY, "cargo");
        await restoreScopeBestEffort(bucket, port, persistKey(baseRow.session_id), "persist");
        if (baseRow.snapshot_kind === "present") {
          await streamWorkspaceImportFromR2(bucket, port, baseRow);
          const metaRes = await downloadAndRestoreMetaSidecar(bucket, port, baseRow);
          this.hydrated = metaRes.hydrated;
          this.hydratedGeneration = this.hydrated ? health.generation : null;
          this.workspaceId = null;
        } else if (baseRow.snapshot_kind === "empty") {
          await markSandboxRestoredEmpty(port);
          const metaRes = await downloadAndRestoreMetaSidecar(bucket, port, baseRow);
          this.hydrated = metaRes.hydrated;
          this.hydratedGeneration = this.hydrated ? health.generation : null;
          this.workspaceId = null;
        } else {
          this.hydrated = false;
          this.hydratedGeneration = null;
        }
        const admittedRow = {
          ...baseRow,
          last_admitted_generation: health.generation,
          restore_pending: false,
          sleep_error: null,
          sleep_retry_count: 0,
        };
        this.writeLifecycleRow(admittedRow);
        return { container, row: admittedRow };
      } catch (err) {
        let destroyed =
          !(err instanceof LifecycleError && err.message.includes("destroy_error=")) &&
          !container.running;
        if (container.running) {
          try {
            await this.destroyContainer(container, "restore_failed");
            destroyed = true;
          } catch (_) {
            destroyed = false;
          }
        }
        this.generation = null;
        this.workspaceId = null;
        this.hydrated = false;
        this.hydratedGeneration = null;
        if (destroyed) {
          this.writeLifecycleRow({ ...baseRow, restore_pending: false });
        }
        if (err instanceof LifecycleError) {
          throw err;
        }
        throw new LifecycleError(
          503,
          "workspace_restore_failed",
          err?.message || "workspace restore failed",
        );
      }
    }

    isLeaseExpired(exportStartedAt, leaseMs) {
      const margin = Math.min(2_000, Math.floor(leaseMs / 4));
      return Date.now() - exportStartedAt >= Math.max(1, leaseMs - margin);
    }

    async performSleep({ manual }) {
      const container = this.ctx.container;
      if (!container) {
        return Response.json({ ok: true, state: "isolate_only" });
      }
      let decision;
      try {
        decision = await this.verifyAdmittedState(container, { adoptPreUpgrade: true });
      } catch (err) {
        if (err instanceof LifecycleError) {
          if (
            (err.code === "workspace_health_check_failed" || err.code === "workspace_unhealthy") &&
            container.running
          ) {
            return await this.recordSleepFailure(
              container,
              this.readLifecycleRow(),
              err.status,
              err.code,
              err.message,
              manual,
            );
          }
          return errorJsonResponse(err.status, err.code, err.message);
        }
        return errorJsonResponse(500, "sleep_snapshot_failed", err?.message || "sleep failed");
      }
      if (decision.kind === "interrupted_restore") {
        try {
          await this.retirePartialContainer(container, decision.row);
        } catch (err) {
          return errorJsonResponse(
            err instanceof LifecycleError ? err.status : 502,
            err instanceof LifecycleError ? err.code : "container_destroy_failed",
            err?.message || "failed to retire partial restore",
          );
        }
        return errorJsonResponse(
          409,
          "restore_interrupted",
          "retired interrupted restore container; retained prior snapshot intact",
        );
      }
      if (decision.kind === "fresh" || decision.kind === "sleeping") {
        if (container.running) {
          return errorJsonResponse(
            503,
            "workspace_unadmitted",
            "refusing to snapshot an unadmitted running container",
          );
        }
        this.hydrated = false;
      this.hydratedGeneration = null;
        this.generation = null;
        this.workspaceId = null;
        try {
          await this.ctx.storage.deleteAlarm();
        } catch (_) {}
        return Response.json({ ok: true, state: "sleeping" });
      }
      const effectiveRow = { ...decision.row };
      const liveGen = decision.health.generation;
      const bucket = this.r2Bucket();
      if (!bucket) {
        return await this.recordSleepFailure(
          container,
          effectiveRow,
          503,
          "sleep_unsupported",
          "NACHO_STORAGE R2 bucket is not bound",
          manual,
        );
      }
      const port = container.getTcpPort(SANDBOX_PORT);
      const keepalive = setInterval(() => {
        void this.applyInactivityTimeout(container, PLATFORM_GRACE_MS);
      }, RENEW_INTERVAL_MS);
      let frozenInSandbox = false;
      let uploadedArchiveKey = null;
      let uploadedMetaKey = null;
      try {
        await snapshotScopeBestEffort(bucket, port, persistKey(effectiveRow.session_id), "persist", false);
        await snapshotScopeBestEffort(bucket, port, CARGO_CACHE_KEY, "cargo", true);
        const exportStartedAt = Date.now();
        const exportUrl = `http://sandbox.internal/storage/export?scope=workspace&expected_generation=${encodeURIComponent(liveGen)}`;
        let exportResp;
        try {
          exportResp = await port.fetch(new Request(exportUrl));
        } catch (err) {
          return await this.recordSleepFailure(
            container,
            effectiveRow,
            502,
            "sleep_snapshot_failed",
            `workspace export request failed: ${err?.message || err}`,
            manual,
          );
        }
        if (exportResp.status === 400 || exportResp.status === 404 || exportResp.status === 405) {
          return await this.recordSleepFailure(
            container,
            effectiveRow,
            503,
            "sleep_unsupported",
            "pre-upgrade container daemon does not support workspace export; upgrade container image",
            manual,
          );
        }
        if (exportResp.status === 409) {
          return await this.recordSleepFailure(
            container,
            effectiveRow,
            409,
            "container_busy",
            "workspace has active writers or generation mismatch",
            manual,
          );
        }
        if (exportResp.status === 413) {
          return await this.recordSleepFailure(
            container,
            effectiveRow,
            413,
            "workspace_too_large",
            "workspace archive exceeds size cap",
            manual,
          );
        }
        if (exportResp.status !== 200 && exportResp.status !== 204) {
          const detail = await exportResp.text().catch(() => "");
          return await this.recordSleepFailure(
            container,
            effectiveRow,
            502,
            "sleep_snapshot_failed",
            `workspace export failed (${exportResp.status}): ${detail}`,
            manual,
          );
        }
        frozenInSandbox = true;
        const rawLease = exportResp.headers.get("x-freeze-lease-ms");
        const leaseMs = rawLease !== null && rawLease.trim() !== "" ? Number(rawLease) : NaN;
        if (!Number.isFinite(leaseMs) || leaseMs <= 0) {
          try {
            await exportResp.body?.cancel();
          } catch (_) {}
          try {
            await abortSandboxExport(port);
          } catch (_) {}
          frozenInSandbox = false;
          return await this.recordSleepFailure(
            container,
            effectiveRow,
            502,
            "sleep_snapshot_failed",
            "missing or invalid x-freeze-lease-ms header",
            manual,
          );
        }
        let nextRow;
        try {
          if (exportResp.status === 204) {
            const metaKey = newMetaKey(effectiveRow.session_id);
            const metaOut = await exportAndUploadMetaSidecar(bucket, port, metaKey, liveGen);
            uploadedMetaKey = metaOut.metaKey;
            nextRow = {
              ...effectiveRow,
              last_admitted_generation: null,
              restore_pending: false,
              snapshot_kind: "empty",
              snapshot_r2_key: null,
              snapshot_sha256: null,
              snapshot_bytes: 0,
              snapshot_generation: liveGen,
              meta_r2_key: metaOut.metaKey,
              meta_sha256: metaOut.metaSha256,
              sleep_error: null,
              sleep_retry_count: 0,
            };
          } else {
            const archiveKey = newWorkspaceKey(effectiveRow.session_id);
            const uploaded = await streamWorkspaceExportToR2(bucket, exportResp, archiveKey);
            uploadedArchiveKey = archiveKey;
            const metaKey = newMetaKey(effectiveRow.session_id);
            const metaOut = await exportAndUploadMetaSidecar(bucket, port, metaKey, liveGen);
            uploadedMetaKey = metaOut.metaKey;
            nextRow = {
              ...effectiveRow,
              last_admitted_generation: null,
              restore_pending: false,
              snapshot_kind: "present",
              snapshot_r2_key: archiveKey,
              snapshot_sha256: uploaded.sha256,
              snapshot_bytes: uploaded.bytes,
              snapshot_generation: liveGen,
              meta_r2_key: metaOut.metaKey,
              meta_sha256: metaOut.metaSha256,
              sleep_error: null,
              sleep_retry_count: 0,
            };
          }
          if (this.isLeaseExpired(exportStartedAt, leaseMs)) {
            throw new LifecycleError(
              503,
              "sleep_lease_expired",
              "workspace export freeze lease expired before manifest commit",
            );
          }
        } catch (err) {
          if (uploadedArchiveKey) {
            try { await bucket.delete(uploadedArchiveKey); } catch (_) {}
          }
          if (uploadedMetaKey) {
            try { await bucket.delete(uploadedMetaKey); } catch (_) {}
          }
          let errMsg = err?.message || "R2 snapshot upload failed";
          try {
            await abortSandboxExport(port);
          } catch (abortErr) {
            errMsg = `${errMsg}; ${abortErr?.message || abortErr}`;
          }
          frozenInSandbox = false;
          return await this.recordSleepFailure(
            container,
            effectiveRow,
            err instanceof LifecycleError ? err.status : 502,
            err instanceof LifecycleError ? err.code : "sleep_snapshot_failed",
            errMsg,
            manual,
          );
        }
        const prevKey = effectiveRow.snapshot_r2_key;
        const prevMetaKey = effectiveRow.meta_r2_key;
        try {
          this.writeLifecycleRow(nextRow);
        } catch (err) {
          if (uploadedArchiveKey) {
            try { await bucket.delete(uploadedArchiveKey); } catch (_) {}
          }
          if (uploadedMetaKey) {
            try { await bucket.delete(uploadedMetaKey); } catch (_) {}
          }
          try { await abortSandboxExport(port); } catch (_) {}
          frozenInSandbox = false;
          throw err;
        }
        if (prevKey && prevKey !== nextRow.snapshot_r2_key) {
          try { await bucket.delete(prevKey); } catch (_) {}
        }
        if (prevMetaKey && prevMetaKey !== nextRow.meta_r2_key) {
          try { await bucket.delete(prevMetaKey); } catch (_) {}
        }
        try {
          await this.destroyContainer(container, "sleep");
        } catch (err) {
          return errorJsonResponse(
            502,
            "container_destroy_failed",
            `snapshot committed, but container destroy failed: ${err?.message || err}`,
          );
        }
        frozenInSandbox = false;
        this.hydrated = false;
      this.hydratedGeneration = null;
        this.generation = null;
        this.workspaceId = null;
        try {
          await this.ctx.storage.deleteAlarm();
        } catch (_) {}
        return Response.json({ ok: true, state: "sleeping" });
      } catch (err) {
        if (frozenInSandbox) {
          try { await abortSandboxExport(port); } catch (_) {}
        }
        throw err;
      } finally {
        clearInterval(keepalive);
      }
    }

    async recordSleepFailure(container, row, status, code, message, manual) {
      let prevRetries = row ? (row.sleep_retry_count || 0) : 0;
      if (!row) {
        const pre = await this.readPreUpgradeRetry();
        prevRetries = pre ? pre.count : 0;
      }
      const nextRetries = manual ? prevRetries : prevRetries + 1;
      const exhausted = !manual && nextRetries > MAX_SLEEP_RETRIES;
      let errText = exhausted
        ? `action_needed: ${code}: ${message} (max retries exhausted)`
        : `${code}: ${message}`;
      if (exhausted) {
        try {
          await this.ctx.storage.deleteAlarm();
        } catch (_) {}
        if (container) {
          try {
            await this.applyInactivityTimeout(container, MAX_INACTIVITY_TIMEOUT_MS, { strict: true });
          } catch (err) {
            errText = `${errText}; keepalive failed: ${err?.message || err}`;
          }
        }
      } else {
        const delayMs = manual
          ? SLEEP_AFTER_MS
          : Math.min(SLEEP_RETRY_BASE_MS * (2 ** (nextRetries - 1)), MAX_INACTIVITY_TIMEOUT_MS - PLATFORM_GRACE_MS);
        try {
          await this.renewTimeout(container, delayMs, { strict: true });
        } catch (err) {
          errText = `${errText}; reschedule failed: ${err?.message || err}`;
        }
      }
      if (row) {
        this.writeLifecycleRow({
          ...row,
          sleep_error: errText,
          sleep_retry_count: nextRetries,
        });
      } else {
        await this.ctx.storage.put(PRE_UPGRADE_RETRY_KEY, {
          count: Math.max(1, nextRetries),
          error: errText,
        });
      }
      return errorJsonResponse(status, code, errText);
    }

    async performClear(incomingResetGen = null) {
      const container = this.ctx.container;
      const row = this.readLifecycleRow();
      const baseRow = row ? { ...row } : this.defaultRow(this.sessionId);
      if (this.sessionId && baseRow.session_id === "unknown") {
        baseRow.session_id = this.sessionId;
      }
      const storedResetGen = Number(baseRow.reset_gen || 0);
      if (incomingResetGen !== null && storedResetGen > 0) {
        if (incomingResetGen < storedResetGen) {
          return Response.json({
            ok: true,
            obsolete: true,
            reset_gen: storedResetGen,
          });
        }
        if (incomingResetGen === storedResetGen && !baseRow.clear_pending) {
          return Response.json({
            ok: true,
            already_cleared: true,
            reset_gen: storedResetGen,
          });
        }
      }
      const nextResetGen = incomingResetGen !== null
        ? Math.max(storedResetGen, incomingResetGen)
        : storedResetGen;
      baseRow.reset_gen = nextResetGen;
      this.writeLifecycleRow({ ...baseRow, clear_pending: true, reset_gen: nextResetGen });
      if (container && container.running) {
        try {
          await this.destroyContainer(container, "clear");
        } catch (err) {
          return errorJsonResponse(502, "clear_failed", `container destroy failed: ${err?.message || err}`);
        }
      }
      const keysToDelete = [];
      if (baseRow.snapshot_kind === "present" && baseRow.snapshot_r2_key) {
        keysToDelete.push(baseRow.snapshot_r2_key);
      }
      if (baseRow.meta_r2_key) {
        keysToDelete.push(baseRow.meta_r2_key);
      }
      if (keysToDelete.length > 0) {
        const bucket = this.r2Bucket();
        if (!bucket) {
          return errorJsonResponse(
            503,
            "clear_failed",
            "NACHO_STORAGE R2 bucket is unbound; cannot delete workspace snapshot",
          );
        }
        for (const key of keysToDelete) {
          try {
            await bucket.delete(key);
          } catch (err) {
            return errorJsonResponse(502, "clear_failed", `R2 delete failed: ${err?.message || err}`);
          }
        }
      }
      this.writeLifecycleRow(this.freshLifecycleRow(baseRow, nextResetGen));
      await this.clearPreUpgradeRetry();
      this.hydrated = false;
      this.hydratedGeneration = null;
      this.generation = null;
      this.workspaceId = null;
      try {
        await this.ctx.storage.deleteAlarm();
      } catch (_) {}
      return Response.json({ ok: true, state: container ? "sleeping" : "isolate_only" });
    }

    boundExecStream(container, body, ticker, signal = null) {
      const reader = body.getReader();
      let streamController = null;
      let finished = false;
      let ceilingTimer = null;
      const onSignalAbort = () => {
        abortStream("client_aborted");
      };
      const finish = () => {
        if (finished) {
          return;
        }
        finished = true;
        if (ceilingTimer !== null) {
          clearTimeout(ceilingTimer);
          ceilingTimer = null;
        }
        if (signal) {
          signal.removeEventListener("abort", onSignalAbort);
        }
        clearInterval(ticker);
        this.inFlight = Math.max(0, this.inFlight - 1);
        const renew = this.renewTimeout(container).catch(() => {});
        if (typeof this.ctx.waitUntil === "function") {
          this.ctx.waitUntil(renew);
        }
      };
      const abortStream = (reason) => {
        finish();
        if (streamController) {
          try {
            streamController.error(new Error(reason));
          } catch (_) {}
        }
        void reader.cancel(reason).catch(() => {});
      };
      ceilingTimer = setTimeout(() => {
        abortStream("exec_timeout");
      }, this.maxExecMs);
      if (signal) {
        if (signal.aborted) {
          abortStream("client_aborted");
        } else {
          signal.addEventListener("abort", onSignalAbort, { once: true });
        }
      }
      return new ReadableStream({
        start(controller) {
          streamController = controller;
          if (finished) {
            try {
              controller.error(new Error("exec_aborted"));
            } catch (_) {}
          }
        },
        async pull(controller) {
          try {
            const { value, done } = await reader.read();
            if (finished) {
              return;
            }
            if (done) {
              finish();
              controller.close();
              return;
            }
            controller.enqueue(value);
          } catch (err) {
            finish();
            try {
              controller.error(err);
            } catch (_) {}
          }
        },
        async cancel(reason) {
          finish();
          await reader.cancel(reason).catch(() => {});
        },
      });
    }

    async verifyAwakeAdmittedForDirectOp() {
      const container = this.ctx.container;
      if (!container) {
        throw new LifecycleError(409, "sandbox_unavailable", "Sandbox container is not awake");
      }
      const decision = await this.verifyAdmittedState(container, { adoptPreUpgrade: true });
      if (decision.kind === "interrupted_restore") {
        throw new LifecycleError(
          409,
          "restore_pending",
          "workspace restore is pending; container is not admitted",
        );
      }
      if (decision.kind === "fresh" || decision.kind === "sleeping") {
        throw new LifecycleError(409, "sandbox_unavailable", "Sandbox container is not awake");
      }
      return container;
    }

    async handleDirectPost(request, targetPath, buildProxied) {
      if (this.admissionClosed || this.sleepPromise || this.clearPromise || this.wakePromise) {
        return directOpErrorResponse(
          409,
          "container_busy",
          "container is sleeping, clearing, or restoring",
        );
      }
      const expectedGen = (request.headers.get("x-nacho-expected-generation") || "").trim();
      const expectedWs = (request.headers.get("x-nacho-expected-workspace-id") || "").trim();
      if (!expectedGen || !expectedWs) {
        return directOpErrorResponse(
          400,
          "invalid_input",
          "expected_generation and expected_workspace_id are required",
        );
      }
      this.inFlight += 1;
      let ticker = null;
      let handedToStream = false;
      try {
        const container = await this.verifyAwakeAdmittedForDirectOp();
        const port = container.getTcpPort(SANDBOX_PORT);
        const proxied = await buildProxied(`http://sandbox.internal${targetPath}`, request.signal);
        ticker = setInterval(() => {
          void this.renewTimeout(container);
        }, RENEW_INTERVAL_MS);
        const resp = await port.fetch(proxied);
        if (resp.body) {
          const { readable, writable } = new TransformStream();
          const activeTicker = ticker;
          handedToStream = true;
          const pipeOpts = request.signal ? { signal: request.signal } : undefined;
          const done = resp.body
            .pipeTo(writable, pipeOpts)
            .catch(() => {})
            .finally(() => {
              clearInterval(activeTicker);
              this.inFlight = Math.max(0, this.inFlight - 1);
              return this.renewTimeout(container).catch(() => {});
            });
          this.ctx.waitUntil(done);
          return new Response(readable, {
            status: resp.status,
            statusText: resp.statusText,
            headers: resp.headers,
          });
        }
        await this.renewTimeout(container);
        return resp;
      } catch (err) {
        if (err instanceof LifecycleError) {
          return directOpErrorResponse(err.status, err.code, err.message);
        }
        throw err;
      } finally {
        if (!handedToStream) {
          if (ticker !== null) {
            clearInterval(ticker);
          }
          this.inFlight = Math.max(0, this.inFlight - 1);
        }
      }
    }

    async handleDirectJsonPost(request, targetPath) {
      return await this.handleDirectPost(request, targetPath, async (url, signal) => {
        const init = {
          method: "POST",
          headers: { "content-type": "application/json" },
        };
        if (signal) {
          init.signal = signal;
        }
        if (request.body) {
          init.body = request.body;
          init.duplex = "half";
        }
        return new Request(url, init);
      });
    }

    async handleFileExport(request) {
      return await this.handleDirectJsonPost(request, "/files/export");
    }

    async handleDirectUpload(request, targetPath, fields) {
      return await this.handleDirectPost(request, targetPath, async (url, signal) => {
        const forwardHeaders = new Headers();
        const allowed = [
          "content-type",
          "x-nacho-expected-generation",
          "x-nacho-expected-workspace-id",
          ...fields,
        ];
        for (const name of allowed) {
          const val = request.headers.get(name);
          if (val !== null) {
            forwardHeaders.set(name, val);
          }
        }
        const init = {
          method: "POST",
          headers: forwardHeaders,
        };
        if (signal) {
          init.signal = signal;
        }
        if (request.body) {
          init.body = request.body;
          init.duplex = "half";
        }
        return new Request(url, init);
      });
    }

    async handleExecWs(request) {
      if (this.admissionClosed || this.sleepPromise || this.clearPromise || this.wakePromise) {
        return directOpErrorResponse(
          409,
          "container_busy",
          "container is sleeping, clearing, or restoring",
        );
      }
      const upgrade = request.headers.get("upgrade");
      if (!upgrade || upgrade.toLowerCase() !== "websocket") {
        return directOpErrorResponse(426, "upgrade_required", "WebSocket upgrade required");
      }
      const expected = (request.headers.get("x-nacho-expected-generation") || "").trim();
      if (!expected) {
        return directOpErrorResponse(
          400,
          "invalid_input",
          "x-nacho-expected-generation header is required",
        );
      }
      this.inFlight += 1;
      let ticker = null;
      let handedToWs = false;
      try {
        const container = await this.verifyAwakeAdmittedForDirectOp();
        const port = container.getTcpPort(SANDBOX_PORT);
        const wsHeaders = new Headers();
        for (const name of WS_FORWARD_HEADERS) {
          const val = request.headers.get(name);
          if (val) {
            wsHeaders.set(name, val);
          }
        }
        wsHeaders.set("x-nacho-expected-generation", expected);
        const wsInit = {
          method: "GET",
          headers: wsHeaders,
        };
        if (request.signal) {
          wsInit.signal = request.signal;
        }
        const proxied = new Request("http://sandbox.internal/exec/ws", wsInit);
        ticker = setInterval(() => {
          void this.renewTimeout(container);
        }, RENEW_INTERVAL_MS);
        const upstream = await port.fetch(proxied);
        if (upstream.status !== 101 || !upstream.webSocket) {
          return upstream;
        }
        const containerWs = upstream.webSocket;
        const daemonGen = upstream.headers.get("x-nacho-sandbox-generation");
        containerWs.accept();
        const pair = new WebSocketPair();
        const [clientWs, hostWs] = Object.values(pair);
        hostWs.accept();
        const activeTicker = ticker;
        let closed = false;
        let execTimer = null;
        const closeBoth = (code = 1000, reason = "closed") => {
          if (closed) {
            return;
          }
          closed = true;
          if (execTimer !== null) {
            clearTimeout(execTimer);
            execTimer = null;
          }
          clearInterval(activeTicker);
          this.inFlight = Math.max(0, this.inFlight - 1);
          const renew = this.renewTimeout(container).catch(() => {});
          if (typeof this.ctx.waitUntil === "function") {
            this.ctx.waitUntil(renew);
          }
          const safeCode = normalizeCloseCode(code);
          const safeReason = typeof reason === "string" ? reason.slice(0, 120) : "closed";
          try {
            hostWs.close(safeCode, safeReason);
          } catch (_) {}
          try {
            containerWs.close(safeCode, safeReason);
          } catch (_) {}
        };
        execTimer = setTimeout(() => {
          closeBoth(1011, "exec_timeout");
        }, this.maxExecMs);
        handedToWs = true;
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
      } catch (err) {
        if (err instanceof LifecycleError) {
          return directOpErrorResponse(err.status, err.code, err.message);
        }
        throw err;
      } finally {
        if (!handedToWs) {
          if (ticker !== null) {
            clearInterval(ticker);
          }
          this.inFlight = Math.max(0, this.inFlight - 1);
        }
      }
    }

    async handleStatus() {
      const container = this.ctx.container;
      if (!container) {
        return Response.json({
          deployment: "isolate_only",
          state: "isolate_only",
          instance_size: null,
          hydrated: false,
          generation: null,
          workspace_id: null,
          r2_enabled: Boolean(this.r2Bucket()),
          snapshot_kind: "absent",
          clear_pending: false,
          sleep_error: null,
          in_flight: this.inFlight,
          detail: "Zero-container isolate (deploy with [[containers]] to enable Linux builds)",
        });
      }
      const row = this.readLifecycleRow();
      const preUpgrade = row === null ? await this.readPreUpgradeRetry() : null;
      let sleepError = row ? row.sleep_error : (preUpgrade?.error ?? null);
      const running = Boolean(container.running);
      let effectiveAwake = false;
      let liveGen = null;
      let liveWorkspaceId = null;
      let liveHydrated = false;
      let statusWarning = null;
      if (row && (row.clear_pending || row.restore_pending)) {
        statusWarning = row.clear_pending ? "clear_pending" : "restore_pending";
      } else if (row && row.last_admitted_generation) {
        if (running) {
          try {
            const health = await this.fetchHealth(container);
            if (health.generation === row.last_admitted_generation) {
              effectiveAwake = true;
              liveGen = health.generation;
              liveWorkspaceId = extractWorkspaceId(health);
              liveHydrated = Boolean(health.hydrated);
            } else {
              statusWarning = "workspace_lost_unexpectedly";
            }
          } catch (_) {
            statusWarning = "workspace_lost_unexpectedly";
          }
        } else {
          statusWarning = "workspace_lost_unexpectedly";
        }
      } else if (row === null && running) {
        try {
          const health = await this.fetchHealth(container);
          effectiveAwake = true;
          liveGen = health.generation;
          liveWorkspaceId = extractWorkspaceId(health);
          liveHydrated = Boolean(health.hydrated);
        } catch (_) {
          statusWarning = "workspace_unhealthy";
        }
      } else if (row === null && !running && preUpgrade) {
        statusWarning = "workspace_lost_unexpectedly";
      }
      const snapshotKind = row ? row.snapshot_kind : "absent";
      const r2Tag = this.r2Bucket() ? " · R2 persist" : "";
      const warningTags = [];
      if (statusWarning) {
        warningTags.push(statusWarning);
      }
      if (sleepError) {
        warningTags.push(`sleep error: ${sleepError}`);
      }
      const inactivityTimeoutSupported = typeof container.setInactivityTimeout === "function";
      const inactivityTimeoutError = !inactivityTimeoutSupported
        ? (this.inactivityTimeoutError || "ctx.container.setInactivityTimeout is unavailable")
        : this.inactivityTimeoutError;
      if (inactivityTimeoutError) {
        warningTags.push(`inactivity timeout error: ${inactivityTimeoutError}`);
      }
      const errTag = warningTags.length > 0 ? ` · ${warningTags.join(" · ")}` : "";
      return Response.json({
        deployment: "container",
        state: effectiveAwake ? "awake" : "sleeping",
        instance_size: this.instanceSize(),
        hydrated: effectiveAwake && (liveHydrated || (liveGen !== null && this.hydratedGeneration === liveGen)),
        hydrated_generation: effectiveAwake && liveGen !== null && this.hydratedGeneration === liveGen ? liveGen : null,
        generation: effectiveAwake ? liveGen : null,
        workspace_id: effectiveAwake ? liveWorkspaceId : null,
        r2_enabled: Boolean(this.r2Bucket()),
        snapshot_kind: snapshotKind,
        clear_pending: Boolean(row && row.clear_pending),
        sleep_error: sleepError,
        inactivity_timeout_supported: inactivityTimeoutSupported,
        inactivity_timeout_error: inactivityTimeoutError,
        last_exit: this.lastExit,
        in_flight: this.inFlight,
        detail: effectiveAwake
          ? liveHydrated
            ? `Container awake (${this.instanceSize()}) · hydrated${r2Tag}${errTag}`
            : `Container awake (${this.instanceSize()})${r2Tag}${errTag}`
          : `Container sleeping (${this.instanceSize()}, wakes on demand)${r2Tag}${errTag}`,
      });
    }

    async alarm() {
      const container = this.ctx.container;
      if (this.inFlight > 0 || this.admissionClosed || this.wakePromise || this.sleepPromise || this.clearPromise) {
        await this.renewTimeout(container);
        return;
      }
      this.admissionClosed = true;
      const promise = this.performSleep({ manual: false }).finally(() => {
        this.admissionClosed = false;
        if (this.sleepPromise === promise) {
          this.sleepPromise = null;
        }
      });
      this.sleepPromise = promise;
      await promise;
    }

    async fetch(request) {
      this.rememberSessionFromHeader(request);
      const url = new URL(request.url);
      if (url.pathname === "/__sandbox/status") {
        try {
          return await this.handleStatus();
        } catch (err) {
          return errorJsonResponse(500, "status_failed", err?.message || "status failed");
        }
      }
      if (url.pathname === "/__sandbox/sleep") {
        if (this.inFlight > 0 || this.admissionClosed || this.sleepPromise || this.clearPromise) {
          return errorJsonResponse(409, "container_busy", "container has in-flight requests");
        }
        this.admissionClosed = true;
        const promise = this.performSleep({ manual: true }).finally(() => {
          this.admissionClosed = false;
          if (this.sleepPromise === promise) {
            this.sleepPromise = null;
          }
        });
        this.sleepPromise = promise;
        return await promise;
      }
      if (url.pathname === "/__sandbox/clear") {
        let incomingResetGen = null;
        const headerGen = request.headers.get("x-nacho-reset-gen");
        if (headerGen !== null) {
          const trimmed = headerGen.trim();
          const parsed = /^\d+$/.test(trimmed) ? Number(trimmed) : NaN;
          if (!Number.isSafeInteger(parsed)) {
            return errorJsonResponse(400, "invalid_reset_gen", "invalid x-nacho-reset-gen header");
          }
          incomingResetGen = parsed;
        } else if (request.method === "POST") {
          const rawBody = await request.text();
          if (rawBody.trim().length > 0) {
            let body;
            try {
              body = JSON.parse(rawBody);
            } catch (_) {
              return errorJsonResponse(400, "invalid_reset_gen", "invalid JSON body on clear");
            }
            if (body && typeof body === "object" && body.reset_gen !== undefined && body.reset_gen !== null) {
              if (
                typeof body.reset_gen !== "number"
                || !Number.isSafeInteger(body.reset_gen)
                || body.reset_gen < 0
              ) {
                return errorJsonResponse(400, "invalid_reset_gen", "invalid reset_gen in clear body");
              }
              incomingResetGen = body.reset_gen;
            }
          }
        }
        if (this.admissionClosed || this.sleepPromise || this.clearPromise || this.wakePromise) {
          return errorJsonResponse(409, "container_busy", "container is sleeping, clearing, or restoring");
        }
        this.admissionClosed = true;
        const promise = this.performClear(incomingResetGen).finally(() => {
          this.admissionClosed = false;
          if (this.clearPromise === promise) {
            this.clearPromise = null;
          }
        });
        this.clearPromise = promise;
        return await promise;
      }
      if (url.pathname === "/__sandbox/files/import") {
        return await this.handleDirectUpload(request, "/files/import", [
          "x-nacho-file-path",
          "x-nacho-file-size",
        ]);
      }
      if (url.pathname === "/__sandbox/files/export") {
        return await this.handleFileExport(request);
      }
      if (url.pathname === "/__sandbox/changes/export") {
        return await this.handleDirectJsonPost(request, "/changes/export");
      }
      if (url.pathname === "/__sandbox/changes/published") {
        return await this.handleDirectJsonPost(request, "/changes/published");
      }
      if (url.pathname === "/__sandbox/hydrate/repo") {
        return await this.handleDirectUpload(request, "/hydrate/repo", [
          "x-nacho-repo-subpath",
          "x-nacho-branch",
          "x-nacho-base-commit",
          "x-nacho-expected-tree-sha",
          "x-nacho-git-user-name",
          "x-nacho-git-user-email",
        ]);
      }
      if (url.pathname === "/__sandbox/hydrate/probe") {
        return await this.handleDirectJsonPost(request, "/hydrate/probe");
      }
      if (url.pathname === "/exec/ws") {
        return await this.handleExecWs(request);
      }
      if (this.admissionClosed || this.sleepPromise || this.clearPromise) {
        return errorJsonResponse(409, "container_busy", "container is sleeping or clearing");
      }
      if (url.pathname === "/hydrate") {
        const storedResetGen = Number(this.readLifecycleRow()?.reset_gen || 0);
        if (storedResetGen > 0) {
          const rawHeader = request.headers.get("x-nacho-reset-gen");
          const parsed = rawHeader !== null && /^\d+$/.test(rawHeader.trim())
            ? Number(rawHeader.trim())
            : null;
          if (parsed === null || !Number.isSafeInteger(parsed) || parsed < storedResetGen) {
            return errorJsonResponse(
              409,
              "workspace_reset",
              "Session workspace was reset during promotion; retry the request",
            );
          }
        }
      }
      this.inFlight += 1;
      let ticker = null;
      let handedToStream = false;
      try {
        const resetOnLoss = url.pathname === "/health" || url.pathname === "/hydrate";
        const { container } = await this.ensureRunning({ resetOnLoss });
        const dispatchGen = this.generation;
        const port = container.getTcpPort(SANDBOX_PORT);
        const targetUrl = `http://sandbox.internal${url.pathname}${url.search}`;
        const headers = new Headers(request.headers);
        headers.delete("authorization");
        const hasBody = request.method !== "GET" && request.method !== "HEAD";
        const init = { method: request.method, headers };
        if (request.signal) {
          init.signal = request.signal;
        }
        if (hasBody && request.body) {
          init.body = request.body;
          init.duplex = "half";
        }
        const proxied = new Request(targetUrl, init);
        ticker = setInterval(() => {
          void this.renewTimeout(container);
        }, RENEW_INTERVAL_MS);
        let response = await port.fetch(proxied);
        if (url.pathname === "/hydrate") {
          const { text, truncated } = await readCappedText(
            response,
            MAX_HYDRATE_RESPONSE_BYTES,
            { signal: request.signal },
          );
          if (response.ok) {
            const sameBoot = dispatchGen !== null && this.generation === dispatchGen;
            let hydratedWsId = null;
            if (!truncated) {
              try {
                hydratedWsId = extractWorkspaceId(JSON.parse(text));
              } catch (_) {}
            }
            if (sameBoot) {
              this.hydrated = true;
              this.hydratedGeneration = dispatchGen;
              if (hydratedWsId) {
                this.workspaceId = hydratedWsId;
              }
            }
            if (truncated) {
              response = Response.json(
                {
                  ok: true,
                  truncated: true,
                  generation: dispatchGen,
                  workspace_id: sameBoot ? this.workspaceId : hydratedWsId,
                },
                { status: response.status },
              );
            } else {
              const contentType = response.headers.get("content-type");
              response = new Response(text, {
                status: response.status,
                statusText: response.statusText,
                headers: contentType ? { "content-type": contentType } : {},
              });
            }
          } else {
            const body = truncated ? `${text}\n...[truncated]` : text;
            const contentType = response.headers.get("content-type");
            response = new Response(body, {
              status: response.status,
              statusText: response.statusText,
              headers: !truncated && contentType ? { "content-type": contentType } : { "content-type": "text/plain; charset=utf-8" },
            });
          }
        }
        if (url.pathname === "/reset" && response.ok && (dispatchGen === null || this.generation === dispatchGen)) {
          this.hydrated = false;
          this.hydratedGeneration = null;
          this.workspaceId = null;
        }
        if (url.pathname === "/exec/stream" && response.body) {
          const readable = this.boundExecStream(container, response.body, ticker, request.signal);
          handedToStream = true;
          return new Response(readable, {
            status: response.status,
            statusText: response.statusText,
            headers: response.headers,
          });
        }
        await this.renewTimeout(container);
        return response;
      } catch (error) {
        if (error instanceof LifecycleError) {
          return errorJsonResponse(error.status, error.code, error.message);
        }
        throw error;
      } finally {
        if (!handedToStream) {
          if (ticker !== null) {
            clearInterval(ticker);
          }
          this.inFlight = Math.max(0, this.inFlight - 1);
        }
      }
    }
  };
}
