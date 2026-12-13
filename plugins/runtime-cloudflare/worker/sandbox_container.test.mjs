import test from "node:test";
import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import {
  MAX_HYDRATE_RESPONSE_BYTES,
  MAX_INACTIVITY_TIMEOUT_MS,
  MAX_SLEEP_RETRIES,
  PLATFORM_GRACE_MS,
  READY_TIMEOUT_MS,
  SLEEP_AFTER_MS,
  createSandboxContainer,
  sha256Hex,
} from "./sandbox_container.mjs";
import { MAX_WORKSPACE_META_BYTES } from "./sandbox_storage.mjs";

class FakeDurableObject {
  constructor(ctx, env) {
    this.ctx = ctx;
    this.env = env;
  }
}

const SandboxContainer = createSandboxContainer(FakeDurableObject);

function createSqlStorage() {
  const db = new DatabaseSync(":memory:");
  let failNextWrite = false;
  return {
    db,
    setFailNextWrite(val) {
      failNextWrite = val;
    },
    exec(query, ...bindings) {
      if (failNextWrite && /INSERT|UPDATE|DELETE/i.test(query)) {
        failNextWrite = false;
        throw new Error("simulated_sqlite_commit_failure");
      }
      const stmt = db.prepare(query);
      if (/^\s*SELECT/i.test(query)) {
        const rows = stmt.all(...bindings);
        return { toArray: () => rows };
      }
      stmt.run(...bindings);
      return { toArray: () => [] };
    },
  };
}

function bytesStream(uint8) {
  return new ReadableStream({
    start(controller) {
      controller.enqueue(uint8);
      controller.close();
    },
  });
}

async function readAllBytes(readable) {
  const reader = readable.getReader();
  const chunks = [];
  let total = 0;
  while (true) {
    const { done, value } = await reader.read();
    if (done) break;
    const u8 = value instanceof Uint8Array ? value : new Uint8Array(value);
    chunks.push(u8);
    total += u8.byteLength;
  }
  const out = new Uint8Array(total);
  let offset = 0;
  for (const c of chunks) {
    out.set(c, offset);
    offset += c.byteLength;
  }
  return out;
}

function createFakeR2() {
  const objects = new Map();
  return {
    objects,
    failPut: false,
    failDelete: false,
    onPut: null,
    onDelete: null,
    async put(key, body) {
      if (this.onPut) await this.onPut(key);
      if (this.failPut) throw new Error("r2_put_failed");
      const bytes = body instanceof Uint8Array ? body : await readAllBytes(body);
      objects.set(key, bytes);
    },
    async get(key) {
      const bytes = objects.get(key);
      if (!bytes) return null;
      return {
        size: bytes.byteLength,
        body: bytesStream(bytes),
        async arrayBuffer() {
          return bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength);
        },
      };
    },
    async head(key) {
      const bytes = objects.get(key);
      return bytes ? { size: bytes.byteLength } : null;
    },
    async delete(key) {
      if (this.onDelete) await this.onDelete(key);
      if (this.failDelete) throw new Error("r2_delete_failed");
      objects.delete(key);
    },
  };
}

function createFakeContainer() {
  let bootSeq = 0;
  let wsSeq = 0;
  const state = {
    running: false,
    generation: null,
    workspaceId: null,
    hydrated: false,
    onExecWs: null,
    onFileExport: null,
    onChangesExport: null,
    onChangesPublished: null,
    workspacePayload: new TextEncoder().encode("initial-empty"),
    workspaceMeta: { version: 1, hydrated: true, baseline_hashes: {} },
    metaExportOverride: null,
    workspaceEmpty: false,
    exportStatus: 200,
    freezeLeaseMs: 60_000,
    healthStatus: 200,
    resetStatus: 200,
    failDestroy: false,
    startCount: 0,
    destroyCount: 0,
    importCount: 0,
    metaImportCount: 0,
    emptyImportCount: 0,
    hydrateCount: 0,
    syncCalls: [],
    abortExportCount: 0,
    resetCount: 0,
    lastExpectedGeneration: null,
    execCalls: [],
    onExport: null,
    onExec: null,
    lastTimeoutMs: null,
    monitorPromise: null,
    resolveMonitor: null,
    rejectMonitor: null,
    simulateExit(code = 0, errorMessage = null) {
      state.running = false;
      state.generation = null;
      state.workspaceId = null;
      state.hydrated = false;
      const resolve = state.resolveMonitor;
      const reject = state.rejectMonitor;
      state.monitorPromise = null;
      state.resolveMonitor = null;
      state.rejectMonitor = null;
      if (code === 0 && !errorMessage) {
        resolve?.();
      } else {
        const err = new Error(errorMessage || `Container exited with unexpected exit code: ${code}`);
        if (typeof code === "number") {
          err.exitCode = code;
        }
        reject?.(err);
      }
    },
  };

  const container = {
    state,
    get running() {
      return state.running;
    },
    async start() {
      state.startCount += 1;
      bootSeq += 1;
      state.running = true;
      state.generation = `boot-gen-${bootSeq}`;
      state.workspaceId = null;
      state.hydrated = false;
      state.monitorPromise = new Promise((resolve, reject) => {
        state.resolveMonitor = resolve;
        state.rejectMonitor = reject;
      });
    },
    monitor() {
      if (!state.running || !state.monitorPromise) {
        throw new Error("monitor() cannot be called on a container that is not running.");
      }
      return state.monitorPromise;
    },
    async destroy() {
      if (state.failDestroy) {
        throw new Error("destroy_failed");
      }
      state.destroyCount += 1;
      state.simulateExit(0, null);
    },
    async setInactivityTimeout(ms) {
      state.lastTimeoutMs = ms;
    },
    getTcpPort() {
      return {
        async fetch(req) {
          const url = new URL(req.url);
          if (url.pathname === "/health") {
            if (state.healthStatus !== 200) {
              return Response.json({ ok: false }, { status: state.healthStatus });
            }
            return Response.json({
              ok: true,
              generation: state.generation,
              workspace_id: state.workspaceId,
              hydrated: state.hydrated,
            });
          }
          if (url.pathname === "/hydrate") {
            if (state.failHydrate) {
              return Response.json(
                { ok: false, hydrated: false, workspace_id: null, warning: "git clone failed" },
                { status: 422 },
              );
            }
            if (state.hydrated && state.workspaceId) {
              return Response.json({
                ok: true,
                hydrated: true,
                files_written: 0,
                files_deleted: 0,
                generation: state.generation,
                workspace_id: state.workspaceId,
              });
            }
            state.hydrateCount += 1;
            wsSeq += 1;
            state.hydrated = true;
            state.workspaceId = `ws-${wsSeq}`;
            const body = await req.json().catch(() => ({}));
            if (body && body.files) {
              state.hydratedFiles = { ...body.files };
            }
            return Response.json({
              ok: true,
              hydrated: true,
              files_written: body && body.files ? Object.keys(body.files).length : 0,
              files_deleted: 0,
              generation: state.generation,
              workspace_id: state.workspaceId,
            });
          }
          if (url.pathname === "/files/read") {
            const body = await req.json();
            const content = state.hydratedFiles ? state.hydratedFiles[body.path] : undefined;
            if (content === undefined) {
              return Response.json({ ok: false, code: "not_found" }, { status: 404 });
            }
            return Response.json({
              ok: true,
              content,
              total_lines: content.split("\n").length,
            });
          }
          if (url.pathname === "/files/list") {
            const files = state.hydratedFiles ? Object.keys(state.hydratedFiles).sort() : [];
            return Response.json({ ok: true, files });
          }
          if (url.pathname === "/files/export") {
            if (state.onFileExport) {
              return state.onFileExport(req, state);
            }
            return Response.json({
              bytes_base64: "b2s=",
              size_bytes: 2,
              generation: state.generation,
              workspace_id: state.workspaceId,
            });
          }
          if (url.pathname === "/changes/export") {
            if (state.onChangesExport) {
              return state.onChangesExport(req, state);
            }
            return Response.json({
              generation: state.generation,
              workspace_id: state.workspaceId,
              base_tree_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
              snapshot_tree_sha: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
              entries: [],
            });
          }
          if (url.pathname === "/changes/published") {
            if (state.onChangesPublished) {
              return state.onChangesPublished(req, state);
            }
            return Response.json({
              generation: state.generation,
              workspace_id: state.workspaceId,
              published_tree_sha: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            });
          }
          if (url.pathname === "/exec/ws") {
            if (state.onExecWs) {
              return state.onExecWs(req, state);
            }
            return Response.json({ error: "not_configured" }, { status: 500 });
          }
          if (url.pathname === "/sync") {
            state.syncCalls.push(JSON.parse(await req.text()));
            return Response.json({ ok: true, hydrated: state.hydrated });
          }
          if (url.pathname === "/reset") {
            state.resetCount += 1;
            if (state.resetStatus >= 400) {
              return Response.json({ ok: false, error: "reset_failed" }, { status: state.resetStatus });
            }
            state.hydrated = false;
            state.workspacePayload = new Uint8Array(0);
            state.workspaceEmpty = true;
            return Response.json({ ok: true, hydrated: false });
          }
          if (url.pathname === "/storage/export/abort") {
            state.abortExportCount += 1;
            return Response.json({ ok: true });
          }
          if (url.pathname === "/storage/meta") {
            if (req.method === "GET") {
              if (state.metaExportOverride) {
                return state.metaExportOverride();
              }
              const raw = JSON.stringify({
                ...state.workspaceMeta,
                hydrated: state.hydrated,
              });
              const bytes = new TextEncoder().encode(raw);
              return new Response(bytes, {
                status: 200,
                headers: {
                  "content-type": "application/json",
                  "content-length": String(bytes.byteLength),
                  "x-archive-sha256": sha256Hex(raw),
                },
              });
            }
            state.metaImportCount += 1;
            state.workspaceMeta = JSON.parse(await req.text());
            state.hydrated = Boolean(state.workspaceMeta.hydrated);
            if (!state.hydrated) {
              state.workspaceId = null;
            } else if (!state.workspaceId) {
              wsSeq += 1;
              state.workspaceId = `ws-${wsSeq}`;
            }
            return Response.json({
              ok: true,
              hydrated: state.hydrated,
              workspace_id: state.workspaceId,
            });
          }
          if (url.pathname === "/storage/export") {
            const scope = url.searchParams.get("scope");
            if (scope !== "workspace") {
              return new Response(null, { status: 204 });
            }
            state.lastExpectedGeneration = url.searchParams.get("expected_generation");
            if (state.onExport) await state.onExport();
            if (state.exportStatus !== 200) {
              return Response.json({ ok: false, error: "export_error" }, { status: state.exportStatus });
            }
            const leaseHeaders = state.freezeLeaseMs !== null
              ? { "x-freeze-lease-ms": String(state.freezeLeaseMs) }
              : {};
            if (state.workspaceEmpty) {
              return new Response(null, {
                status: 204,
                headers: leaseHeaders,
              });
            }
            const bytes = state.workspacePayload;
            const sha = sha256Hex(new TextDecoder().decode(bytes));
            return new Response(bytesStream(bytes), {
              status: 200,
              headers: {
                "content-type": "application/zstd",
                "content-length": String(bytes.byteLength),
                "x-archive-sha256": sha,
                ...leaseHeaders,
              },
            });
          }
          if (url.pathname === "/storage/import") {
            const scope = url.searchParams.get("scope");
            if (scope !== "workspace") {
              return Response.json({ ok: true });
            }
            if (url.searchParams.get("empty") === "1") {
              state.emptyImportCount += 1;
              wsSeq += 1;
              state.hydrated = true;
              state.workspaceId = `ws-${wsSeq}`;
              state.workspaceEmpty = true;
              state.workspacePayload = new Uint8Array(0);
              return Response.json({ ok: true, hydrated: true, workspace_id: state.workspaceId });
            }
            state.importCount += 1;
            const bytes = await readAllBytes(req.body);
            wsSeq += 1;
            state.workspacePayload = bytes;
            state.workspaceEmpty = false;
            state.hydrated = true;
            state.workspaceId = `ws-${wsSeq}`;
            return Response.json({
              ok: true,
              bytes: bytes.byteLength,
              hydrated: true,
              workspace_id: state.workspaceId,
            });
          }
          if (url.pathname === "/exec") {
            if (state.onExec) await state.onExec();
            state.execCalls.push(await req.text());
            return Response.json({ exit_code: 0, stdout: "ok", stderr: "" });
          }
          return Response.json({ ok: true });
        },
      };
    },
  };
  return container;
}

function createHarness({ sql, kv, r2, container, envExtra } = {}) {
  const sqlStorage = sql || createSqlStorage();
  const kvMap = kv || new Map();
  const bucket = r2 === undefined ? createFakeR2() : r2;
  const fakeContainer = container || createFakeContainer();
  let alarmAt = null;
  let readyPromise = Promise.resolve();
  const waitUntilPromises = [];
  const ctx = {
    container: fakeContainer,
    storage: {
      sql: sqlStorage,
      async get(k) {
        return kvMap.get(k);
      },
      async put(k, v) {
        kvMap.set(k, v);
      },
      async delete(k) {
        kvMap.delete(k);
      },
      async setAlarm(ts) {
        alarmAt = ts;
      },
      async deleteAlarm() {
        alarmAt = null;
      },
    },
    blockConcurrencyWhile(fn) {
      readyPromise = Promise.resolve().then(fn);
      return readyPromise;
    },
    waitUntil(p) {
      const wrapped = Promise.resolve(p);
      waitUntilPromises.push(wrapped);
      return wrapped;
    },
  };
  const env = {
    NACHO_STORAGE: bucket,
    ...envExtra,
  };
  const doInstance = new SandboxContainer(ctx, env);
  return {
    doInstance,
    sqlStorage,
    kvMap,
    bucket,
    container: fakeContainer,
    getAlarm: () => alarmAt,
    waitReady: () => readyPromise,
    async flushPending() {
      while (waitUntilPromises.length > 0) {
        await Promise.all(waitUntilPromises.splice(0));
      }
    },
    async fireAlarm() {
      alarmAt = null;
      await doInstance.alarm();
    },
    restart() {
      return createHarness({
        sql: sqlStorage,
        kv: kvMap,
        r2: bucket,
        container: fakeContainer,
        envExtra,
      });
    },
  };
}

function makeReq(path, { method = "GET", sessionId = "sess-1", body } = {}) {
  const headers = { "x-nacho-session-id": sessionId };
  if (body !== undefined) headers["content-type"] = "application/json";
  return new Request(`https://sandbox.internal${path}`, {
    method,
    headers,
    body: body !== undefined ? JSON.stringify(body) : undefined,
  });
}

test("sha256Hex uses node:crypto and separates colliding sanitized session IDs", async () => {
  assert.equal(
    sha256Hex(""),
    "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
  );
  assert.equal(
    sha256Hex("abc"),
    "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
  );

  const h1 = createHarness();
  h1.container.state.workspacePayload = new TextEncoder().encode("session-slash");
  await h1.doInstance.fetch(makeReq("/hydrate", { method: "POST", sessionId: "a/b", body: {} }));
  const sleep1 = await h1.doInstance.fetch(makeReq("/__sandbox/sleep", { method: "POST", sessionId: "a/b", body: {} }));
  assert.equal(sleep1.status, 200);

  const h2 = createHarness();
  h2.container.state.workspacePayload = new TextEncoder().encode("session-underscore");
  await h2.doInstance.fetch(makeReq("/hydrate", { method: "POST", sessionId: "a_b", body: {} }));
  const sleep2 = await h2.doInstance.fetch(makeReq("/__sandbox/sleep", { method: "POST", sessionId: "a_b", body: {} }));
  assert.equal(sleep2.status, 200);

  const key1 = [...h1.bucket.objects.keys()].find((k) => k.includes("/workspace-"));
  const key2 = [...h2.bucket.objects.keys()].find((k) => k.includes("/workspace-"));
  const meta1 = [...h1.bucket.objects.keys()].find((k) => k.includes("/meta-"));
  assert.ok(key1.startsWith(`sessions/${sha256Hex("a/b")}/workspace-`));
  assert.ok(meta1.startsWith(`sessions/${sha256Hex("a/b")}/meta-`));
  assert.ok(key2.startsWith(`sessions/${sha256Hex("a_b")}/workspace-`));
  assert.notEqual(key1.split("/")[1], key2.split("/")[1]);
});

test("manual and alarm sleep, authoritative /hydrate guard, coalesced wakes, and same-gen reconnect", async () => {
  const h = createHarness();
  h.container.state.workspacePayload = new TextEncoder().encode("saved-workspace-v1");
  const hydrateResp = await h.doInstance.fetch(makeReq("/hydrate", { method: "POST", body: {} }));
  assert.equal(hydrateResp.status, 200);
  const firstGen = h.container.state.generation;

  const sleepResp = await h.doInstance.fetch(makeReq("/__sandbox/sleep", { method: "POST", body: {} }));
  assert.equal(sleepResp.status, 200);
  assert.equal(h.container.state.lastExpectedGeneration, firstGen);
  assert.equal(h.container.running, false);

  const staleHydrate = await h.doInstance.fetch(
    makeReq("/hydrate", { method: "POST", body: { files: { "stale.txt": "nope" } } }),
  );
  assert.equal(staleHydrate.status, 200);
  const staleBody = await staleHydrate.json();
  assert.equal(staleBody.ok, true);
  assert.equal(staleBody.hydrated, true);
  assert.equal(staleBody.files_written, 0);
  assert.equal(staleBody.generation, h.container.state.generation);
  assert.equal(staleBody.workspace_id, h.container.state.workspaceId);
  assert.equal(h.container.state.hydrateCount, 1);

  const syncResp = await h.doInstance.fetch(
    makeReq("/sync", { method: "POST", body: { files: { "post.txt": "delta" }, deleted_files: ["old.txt"] } }),
  );
  assert.equal(syncResp.status, 200);
  assert.equal(h.container.state.syncCalls.length, 1);
  assert.equal(new TextDecoder().decode(h.container.state.workspacePayload), "saved-workspace-v1");

  await h.doInstance.alarm();
  assert.equal(h.container.running, false);

  const [r1, r2] = await Promise.all([
    h.doInstance.fetch(makeReq("/exec", { method: "POST", body: { command: "echo 1" } })),
    h.doInstance.fetch(makeReq("/exec", { method: "POST", body: { command: "echo 2" } })),
  ]);
  assert.equal(r1.status, 200);
  assert.equal(r2.status, 200);
  const restarted = h.restart();
  const importsBeforeReconnect = restarted.container.state.importCount;
  const r3 = await restarted.doInstance.fetch(makeReq("/exec", { method: "POST", body: { command: "echo 3" } }));
  assert.equal(r3.status, 200);
  assert.equal(restarted.container.state.importCount, importsBeforeReconnect);
});

test("sleep as first event after interrupted restore, boot mismatch, health failure, and destroy failure", async () => {
  const h = createHarness();
  h.container.state.workspacePayload = new TextEncoder().encode("good-snap");
  await h.doInstance.fetch(makeReq("/hydrate", { method: "POST", body: {} }));
  await h.doInstance.fetch(makeReq("/__sandbox/sleep", { method: "POST", body: {} }));
  const goodKey = [...h.bucket.objects.keys()].find((k) => k.includes("/workspace-"));

  await h.container.start();
  h.container.state.workspacePayload = new TextEncoder().encode("partial-corrupt");
  h.sqlStorage.exec("UPDATE workspace_lifecycle SET restore_pending = 1 WHERE id = 1");

  const statusWhilePending = await (await h.doInstance.fetch(makeReq("/__sandbox/status"))).json();
  assert.equal(statusWhilePending.state, "sleeping");

  const sleepInterrupted = await h.doInstance.fetch(makeReq("/__sandbox/sleep", { method: "POST", body: {} }));
  assert.equal(sleepInterrupted.status, 409);
  assert.equal((await sleepInterrupted.json()).code, "restore_interrupted");
  assert.equal(h.container.running, false);
  assert.ok(h.bucket.objects.has(goodKey));
  assert.equal(new TextDecoder().decode(h.bucket.objects.get(goodKey)), "good-snap");

  await h.doInstance.fetch(makeReq("/exec", { method: "POST", body: { command: "echo wake" } }));

  h.container.state.generation = "boot-gen-mismatched";
  const mismatchedStatus = await (await h.doInstance.fetch(makeReq("/__sandbox/status"))).json();
  assert.equal(mismatchedStatus.state, "sleeping");
  const sleepMismatch = await h.doInstance.fetch(makeReq("/__sandbox/sleep", { method: "POST", body: {} }));
  assert.equal(sleepMismatch.status, 503);
  assert.equal((await sleepMismatch.json()).code, "workspace_lost_unexpectedly");
  assert.ok(h.bucket.objects.has(goodKey));

  const hHealth = createHarness();
  await hHealth.doInstance.fetch(makeReq("/hydrate", { method: "POST", body: {} }));
  hHealth.container.state.healthStatus = 500;
  const sleepUnhealthy = await hHealth.doInstance.fetch(makeReq("/__sandbox/sleep", { method: "POST", body: {} }));
  assert.equal(sleepUnhealthy.status, 503);
  assert.equal((await sleepUnhealthy.json()).code, "workspace_health_check_failed");

  const hDestroy = createHarness();
  await hDestroy.doInstance.fetch(makeReq("/hydrate", { method: "POST", body: {} }));
  hDestroy.container.state.failDestroy = true;
  const sleepDestroyFail = await hDestroy.doInstance.fetch(makeReq("/__sandbox/sleep", { method: "POST", body: {} }));
  assert.equal(sleepDestroyFail.status, 502);
  assert.equal((await sleepDestroyFail.json()).code, "container_destroy_failed");

  const hRestoreDestroy = createHarness();
  await hRestoreDestroy.doInstance.fetch(makeReq("/hydrate", { method: "POST", body: {} }));
  await hRestoreDestroy.doInstance.fetch(makeReq("/__sandbox/sleep", { method: "POST", body: {} }));
  const keyToCorrupt = [...hRestoreDestroy.bucket.objects.keys()].find((k) => k.includes("/workspace-"));
  hRestoreDestroy.bucket.objects.set(keyToCorrupt, new TextEncoder().encode("bad-bytes"));
  hRestoreDestroy.container.state.failDestroy = true;
  const badRestore = await hRestoreDestroy.doInstance.fetch(makeReq("/exec", { method: "POST", body: { command: "echo x" } }));
  assert.equal(badRestore.status, 503);
  const rowAfterFail = hRestoreDestroy.sqlStorage.exec("SELECT restore_pending FROM workspace_lifecycle WHERE id = 1").toArray()[0];
  assert.equal(rowAfterFail.restore_pending, 1);
});

test("pre-upgrade rollout: status is read-only, container preserved, and unsupported export refuses sleep", async () => {
  const legacyKv = new Map([["session_id", "legacy-sess"]]);
  const container = createFakeContainer();
  await container.start();
  container.state.hydrated = true;
  container.state.workspacePayload = new TextEncoder().encode("dirty-pre-upgrade-bytes");
  const originalGen = container.state.generation;

  const h = createHarness({ kv: legacyKv, container });
  const statusResp = await h.doInstance.fetch(makeReq("/__sandbox/status", { sessionId: "legacy-sess" }));
  assert.equal(statusResp.status, 200);
  const statusJson = await statusResp.json();
  assert.equal(statusJson.state, "awake");
  assert.equal(statusJson.generation, originalGen);
  assert.equal(container.state.destroyCount, 0);
  const rowsAfterStatus = h.sqlStorage.exec("SELECT * FROM workspace_lifecycle").toArray();
  assert.equal(rowsAfterStatus.length, 0);

  container.state.exportStatus = 400;
  const preUpgradeSleep = await h.doInstance.fetch(makeReq("/__sandbox/sleep", { method: "POST", sessionId: "legacy-sess", body: {} }));
  assert.equal(preUpgradeSleep.status, 503);
  assert.equal((await preUpgradeSleep.json()).code, "sleep_unsupported");
  assert.equal(container.running, true);
  assert.equal(container.state.destroyCount, 0);
  assert.equal(new TextDecoder().decode(container.state.workspacePayload), "dirty-pre-upgrade-bytes");
});

test("clear while sleeping deletes R2 without waking, and interrupted clear stays closed across restart", async () => {
  const h = createHarness();
  h.container.state.workspacePayload = new TextEncoder().encode("to-be-cleared");
  await h.doInstance.fetch(makeReq("/hydrate", { method: "POST", body: {} }));
  await h.doInstance.fetch(makeReq("/__sandbox/sleep", { method: "POST", body: {} }));
  const startsBeforeClear = h.container.state.startCount;

  const clearResp = await h.doInstance.fetch(makeReq("/__sandbox/clear", { method: "POST", body: {} }));
  assert.equal(clearResp.status, 200);
  assert.equal(h.container.state.startCount, startsBeforeClear);
  assert.equal(h.bucket.objects.size, 0);

  h.container.state.workspacePayload = new TextEncoder().encode("live-session-data");
  await h.doInstance.fetch(makeReq("/hydrate", { method: "POST", body: {} }));
  await h.doInstance.fetch(makeReq("/__sandbox/sleep", { method: "POST", body: {} }));
  await h.doInstance.fetch(makeReq("/exec", { method: "POST", body: { command: "echo wake" } }));

  h.bucket.failDelete = true;
  const failedClear = await h.doInstance.fetch(makeReq("/__sandbox/clear", { method: "POST", body: {} }));
  assert.equal(failedClear.status, 502);

  const afterRestart = h.restart();
  const blockedExec = await afterRestart.doInstance.fetch(makeReq("/exec", { method: "POST", body: { command: "echo blocked" } }));
  assert.equal(blockedExec.status, 409);
  assert.equal((await blockedExec.json()).code, "clear_pending");

  afterRestart.bucket.failDelete = false;
  const retryClear = await afterRestart.doInstance.fetch(makeReq("/__sandbox/clear", { method: "POST", body: {} }));
  assert.equal(retryClear.status, 200);
  assert.equal(afterRestart.bucket.objects.size, 0);
});

test("consumed alarm retries transient health failures and constructor preserves exhausted 6h action window", async () => {
  const h = createHarness();
  await h.doInstance.fetch(makeReq("/hydrate", { method: "POST", body: {} }));
  assert.equal(h.container.state.lastTimeoutMs, SLEEP_AFTER_MS + PLATFORM_GRACE_MS);
  assert.ok(h.getAlarm() !== null);

  h.container.state.healthStatus = 503;
  await h.fireAlarm();
  assert.ok(h.getAlarm() !== null);
  assert.ok(h.container.state.lastTimeoutMs > PLATFORM_GRACE_MS);

  h.container.state.healthStatus = 200;
  h.bucket.failPut = true;
  for (let i = 2; i <= MAX_SLEEP_RETRIES; i += 1) {
    await h.fireAlarm();
    assert.ok(h.getAlarm() !== null);
    assert.ok(h.container.state.lastTimeoutMs > PLATFORM_GRACE_MS);
  }
  assert.equal(h.container.state.abortExportCount, MAX_SLEEP_RETRIES - 1);

  await h.fireAlarm();
  assert.equal(h.getAlarm(), null);
  assert.equal(h.container.state.lastTimeoutMs, MAX_INACTIVITY_TIMEOUT_MS);
  const exhaustedStatus = await (await h.doInstance.fetch(makeReq("/__sandbox/status"))).json();
  assert.ok(exhaustedStatus.sleep_error.includes("action_needed"));

  const restarted = h.restart();
  await restarted.waitReady();
  assert.equal(restarted.container.state.lastTimeoutMs, MAX_INACTIVITY_TIMEOUT_MS);

  restarted.bucket.failPut = false;
  restarted.bucket.onPut = () => new Promise((resolve) => setTimeout(resolve, 40));
  const slowSleep = await restarted.doInstance.fetch(makeReq("/__sandbox/sleep", { method: "POST", body: {} }));
  assert.equal(slowSleep.status, 200);
  assert.equal(restarted.container.running, false);
});

test("admission control rejects manual sleep when busy and rejects writes during upload", async () => {
  const h = createHarness();
  await h.doInstance.fetch(makeReq("/hydrate", { method: "POST", body: {} }));

  let releaseExec;
  let execEnteredResolve;
  const execEntered = new Promise((resolve) => {
    execEnteredResolve = resolve;
  });
  h.container.state.onExec = () => {
    execEnteredResolve();
    return new Promise((resolve) => {
      releaseExec = resolve;
    });
  };

  const execPromise = h.doInstance.fetch(makeReq("/exec", { method: "POST", body: { command: "sleep 1" } }));
  const busySleep = await h.doInstance.fetch(makeReq("/__sandbox/sleep", { method: "POST", body: {} }));
  assert.equal(busySleep.status, 409);
  assert.equal((await busySleep.json()).code, "container_busy");
  await execEntered;
  releaseExec();
  await execPromise;

  h.container.state.onExec = null;
  let releaseExport;
  let exportEnteredResolve;
  const exportEntered = new Promise((resolve) => {
    exportEnteredResolve = resolve;
  });
  h.container.state.onExport = () => {
    exportEnteredResolve();
    return new Promise((resolve) => {
      releaseExport = resolve;
    });
  };
  const sleepPromise = h.doInstance.fetch(makeReq("/__sandbox/sleep", { method: "POST", body: {} }));
  const writeDuringSleep = await h.doInstance.fetch(makeReq("/exec", { method: "POST", body: { command: "echo nope" } }));
  assert.equal(writeDuringSleep.status, 409);
  assert.equal((await writeDuringSleep.json()).code, "container_busy");
  await exportEntered;
  releaseExport();
  assert.equal((await sleepPromise).status, 200);
});

test("proven-empty 204 commit order, missing R2 binding, and corrupted/missing R2 restore", async () => {
  const hNoR2 = createHarness({ r2: null });
  await hNoR2.doInstance.fetch(makeReq("/hydrate", { method: "POST", body: {} }));
  const noR2Sleep = await hNoR2.doInstance.fetch(makeReq("/__sandbox/sleep", { method: "POST", body: {} }));
  assert.equal(noR2Sleep.status, 503);
  assert.equal((await noR2Sleep.json()).code, "sleep_unsupported");
  assert.equal(hNoR2.container.running, true);

  const h = createHarness();
  h.container.state.workspacePayload = new TextEncoder().encode("snap-1");
  await h.doInstance.fetch(makeReq("/hydrate", { method: "POST", body: {} }));
  assert.equal((await h.doInstance.fetch(makeReq("/__sandbox/sleep", { method: "POST", body: {} }))).status, 200);
  const firstKey = [...h.bucket.objects.keys()].find((k) => k.includes("/workspace-"));
  const firstMetaKey = [...h.bucket.objects.keys()].find((k) => k.includes("/meta-"));

  await h.doInstance.fetch(makeReq("/exec", { method: "POST", body: { command: "echo wake" } }));
  h.container.state.workspaceEmpty = true;
  h.container.state.workspaceMeta = { version: 1, hydrated: true, baseline_hashes: { "deleted.txt": 123 } };
  h.sqlStorage.setFailNextWrite(true);
  await assert.rejects(() => h.doInstance.fetch(makeReq("/__sandbox/sleep", { method: "POST", body: {} })));
  assert.ok(h.bucket.objects.has(firstKey));
  assert.ok(h.bucket.objects.has(firstMetaKey));

  const emptySleep = await h.doInstance.fetch(makeReq("/__sandbox/sleep", { method: "POST", body: {} }));
  assert.equal(emptySleep.status, 200);
  assert.equal(h.bucket.objects.has(firstKey), false);
  assert.equal(h.bucket.objects.has(firstMetaKey), false);
  assert.equal(h.bucket.objects.size, 1);
  const wakeEmpty = await h.doInstance.fetch(makeReq("/exec", { method: "POST", body: { command: "echo empty-ok" } }));
  assert.equal(wakeEmpty.status, 200);
  assert.equal(h.container.state.emptyImportCount, 1);
  assert.equal(h.container.state.workspaceMeta.baseline_hashes["deleted.txt"], 123);

  h.container.state.workspaceEmpty = false;
  h.container.state.workspacePayload = new TextEncoder().encode("valid-archive");
  assert.equal((await h.doInstance.fetch(makeReq("/__sandbox/sleep", { method: "POST", body: {} }))).status, 200);
  const validKey = [...h.bucket.objects.keys()].find((k) => k.includes("/workspace-"));
  h.bucket.objects.set(validKey, new TextEncoder().encode("corrupted-bytes"));
  const badShaWake = await h.doInstance.fetch(makeReq("/exec", { method: "POST", body: { command: "echo nope" } }));
  assert.equal(badShaWake.status, 503);
  assert.equal((await badShaWake.json()).code, "workspace_restore_failed");
  assert.equal(h.container.running, false);

  h.bucket.objects.delete(validKey);
  const missingObjWake = await h.doInstance.fetch(makeReq("/exec", { method: "POST", body: { command: "echo nope" } }));
  assert.equal(missingObjWake.status, 503);
  assert.equal((await missingObjWake.json()).code, "workspace_restore_failed");
  assert.equal(h.container.running, false);
});

test("pre-upgrade transient health failures stop after MAX_SLEEP_RETRIES and fail closed if container stops", async () => {
  const legacyKv = new Map([["session_id", "legacy-unhealthy"]]);
  const container = createFakeContainer();
  await container.start();
  container.state.hydrated = true;
  container.state.healthStatus = 503;

  const h = createHarness({ kv: legacyKv, container });
  for (let i = 1; i <= MAX_SLEEP_RETRIES; i += 1) {
    await h.fireAlarm();
    assert.ok(h.getAlarm() !== null);
  }
  await h.fireAlarm();
  assert.equal(h.getAlarm(), null);
  assert.equal(container.state.lastTimeoutMs, MAX_INACTIVITY_TIMEOUT_MS);
  assert.equal(h.sqlStorage.exec("SELECT * FROM workspace_lifecycle").toArray().length, 0);

  const restarted = h.restart();
  await restarted.waitReady();
  assert.equal(restarted.container.state.lastTimeoutMs, MAX_INACTIVITY_TIMEOUT_MS);
  const statusJson = await (await restarted.doInstance.fetch(makeReq("/__sandbox/status", { sessionId: "legacy-unhealthy" }))).json();
  assert.ok(statusJson.sleep_error.includes("action_needed"));

  container.state.running = false;
  container.state.generation = null;
  const startsBeforeLost = container.state.startCount;
  const lostStatus = await (await restarted.doInstance.fetch(makeReq("/__sandbox/status", { sessionId: "legacy-unhealthy" }))).json();
  assert.equal(lostStatus.state, "sleeping");
  assert.ok(lostStatus.detail.includes("workspace_lost_unexpectedly"));
  const lostSleep = await restarted.doInstance.fetch(makeReq("/__sandbox/sleep", { method: "POST", sessionId: "legacy-unhealthy", body: {} }));
  assert.equal(lostSleep.status, 503);
  assert.equal((await lostSleep.json()).code, "workspace_lost_unexpectedly");
  const lostExec = await restarted.doInstance.fetch(makeReq("/exec", { method: "POST", sessionId: "legacy-unhealthy", body: { command: "echo nope" } }));
  assert.equal(lostExec.status, 503);
  assert.equal((await lostExec.json()).code, "workspace_lost_unexpectedly");
  assert.equal(container.state.startCount, startsBeforeLost);

  container.state.healthStatus = 200;
  const lostEnsure = await restarted.doInstance.fetch(makeReq("/health", { method: "GET", sessionId: "legacy-unhealthy" }));
  assert.equal(lostEnsure.status, 503);
  assert.equal((await lostEnsure.json()).code, "workspace_lost_unexpectedly");
  assert.equal(container.state.startCount, startsBeforeLost);

  const freshAfterReset = await restarted.doInstance.fetch(makeReq("/hydrate", { method: "POST", sessionId: "legacy-unhealthy", body: {} }));
  assert.equal(freshAfterReset.status, 200);
});

test("sidecar size cap enforced before buffering, missing/corrupt meta fails restore, and missing lease refused", async () => {
  const h = createHarness();
  await h.doInstance.fetch(makeReq("/hydrate", { method: "POST", body: {} }));

  h.container.state.freezeLeaseMs = null;
  const missingLease = await h.doInstance.fetch(makeReq("/__sandbox/sleep", { method: "POST", body: {} }));
  assert.equal(missingLease.status, 502);
  assert.equal(h.container.running, true);
  h.container.state.freezeLeaseMs = 60_000;

  let bodyReadAfterOverLimit = false;
  h.container.state.metaExportOverride = () => new Response(
    new ReadableStream(
      {
        pull() {
          bodyReadAfterOverLimit = true;
        },
      },
      new CountQueuingStrategy({ highWaterMark: 0 }),
    ),
    {
      status: 200,
      headers: {
        "content-type": "application/json",
        "content-length": String(MAX_WORKSPACE_META_BYTES + 1),
        "x-archive-sha256": sha256Hex("x"),
      },
    },
  );
  const overExport = await h.doInstance.fetch(makeReq("/__sandbox/sleep", { method: "POST", body: {} }));
  assert.equal(overExport.status, 413);
  assert.equal((await overExport.json()).code, "workspace_too_large");
  assert.equal(bodyReadAfterOverLimit, false);
  h.container.state.metaExportOverride = null;

  assert.equal((await h.doInstance.fetch(makeReq("/__sandbox/sleep", { method: "POST", body: {} }))).status, 200);
  const metaKey = [...h.bucket.objects.keys()].find((k) => k.includes("/meta-"));
  const origMetaBytes = h.bucket.objects.get(metaKey);

  const origGet = h.bucket.get.bind(h.bucket);
  let r2BodyConsumed = false;
  h.bucket.get = async (key) => {
    if (key === metaKey) {
      return {
        size: MAX_WORKSPACE_META_BYTES + 1,
        body: new ReadableStream(
          {
            pull() {
              r2BodyConsumed = true;
            },
          },
          new CountQueuingStrategy({ highWaterMark: 0 }),
        ),
        async arrayBuffer() {
          r2BodyConsumed = true;
          return new ArrayBuffer(0);
        },
      };
    }
    return origGet(key);
  };
  const overRestore = await h.doInstance.fetch(makeReq("/exec", { method: "POST", body: { command: "echo nope" } }));
  assert.equal(overRestore.status, 503);
  assert.equal((await overRestore.json()).code, "workspace_restore_failed");
  assert.equal(r2BodyConsumed, false);
  assert.equal(h.container.running, false);
  h.bucket.get = origGet;

  h.bucket.objects.set(metaKey, new TextEncoder().encode("corrupt-meta"));
  const corruptMetaWake = await h.doInstance.fetch(makeReq("/exec", { method: "POST", body: { command: "echo nope" } }));
  assert.equal(corruptMetaWake.status, 503);
  assert.equal((await corruptMetaWake.json()).code, "workspace_restore_failed");
  assert.equal(h.container.running, false);

  h.bucket.objects.delete(metaKey);
  const missingMetaWake = await h.doInstance.fetch(makeReq("/exec", { method: "POST", body: { command: "echo nope" } }));
  assert.equal(missingMetaWake.status, 503);
  assert.equal((await missingMetaWake.json()).code, "workspace_restore_failed");
  assert.equal(h.container.running, false);

  h.bucket.objects.set(metaKey, origMetaBytes);
  const okWake = await h.doInstance.fetch(makeReq("/exec", { method: "POST", body: { command: "echo ok" } }));
  assert.equal(okWake.status, 200);
});

test("slow upload crossing freeze lease expiry aborts stale save before manifest commit", async () => {
  const h = createHarness();
  await h.doInstance.fetch(makeReq("/hydrate", { method: "POST", body: {} }));
  h.container.state.freezeLeaseMs = 50;
  h.bucket.onPut = () => new Promise((resolve) => setTimeout(resolve, 75));

  const expiredSleep = await h.doInstance.fetch(makeReq("/__sandbox/sleep", { method: "POST", body: {} }));
  assert.equal(expiredSleep.status, 503);
  assert.equal((await expiredSleep.json()).code, "sleep_lease_expired");
  assert.equal(h.container.running, true);
  assert.equal(h.bucket.objects.size, 0);
  assert.equal(h.container.state.abortExportCount, 1);
  const row = h.sqlStorage.exec("SELECT snapshot_kind, last_admitted_generation FROM workspace_lifecycle WHERE id = 1").toArray()[0];
  assert.equal(row.snapshot_kind, "absent");
  assert.ok(row.last_admitted_generation);
});

function createMockWebSocket() {
  const listeners = new Map();
  return {
    accepted: false,
    closed: false,
    accept() { this.accepted = true; },
    addEventListener(type, fn) {
      if (!listeners.has(type)) listeners.set(type, []);
      listeners.get(type).push(fn);
    },
    send() {},
    close(code = 1000, reason = "") {
      if (this.closed) return;
      this.closed = true;
      this.closeCode = code;
      this.closeReason = reason;
      for (const fn of listeners.get("close") || []) fn({ code, reason });
    },
    emitClose(code = 1000, reason = "done") {
      this.close(code, reason);
    },
  };
}

test("handleExecWs and handleFileExport enforce admission, inFlight, and lifecycle state", async () => {
  const h = createHarness();
  const makeExportReq = (gen, wsId) => new Request("https://sandbox.internal/__sandbox/files/export", {
    method: "POST",
    headers: {
      "content-type": "application/json",
      "x-nacho-session-id": "sess-1",
      "x-nacho-expected-generation": gen,
      "x-nacho-expected-workspace-id": wsId,
    },
    body: JSON.stringify({ path: "a.txt", max_bytes: 1024, expected_generation: gen, expected_workspace_id: wsId }),
  });
  const makeWsReq = (gen) => new Request("https://sandbox.internal/exec/ws", {
    method: "GET",
    headers: {
      upgrade: "websocket",
      "x-nacho-session-id": "sess-1",
      "x-nacho-expected-generation": gen,
    },
  });

  const sleepingExport = await h.doInstance.fetch(makeExportReq("boot-gen-1", "ws-1"));
  assert.equal(sleepingExport.status, 409);
  assert.equal((await sleepingExport.json()).error, "sandbox_unavailable");
  const sleepingWs = await h.doInstance.fetch(makeWsReq("boot-gen-1"));
  assert.equal(sleepingWs.status, 409);
  assert.equal((await sleepingWs.json()).error, "sandbox_unavailable");
  assert.equal(h.container.state.startCount, 0);

  await h.doInstance.fetch(makeReq("/hydrate", { method: "POST", body: {} }));
  const status = await (await h.doInstance.fetch(makeReq("/__sandbox/status"))).json();
  assert.equal(status.generation, "boot-gen-1");
  assert.equal(status.workspace_id, "ws-1");

  const okExport = await h.doInstance.fetch(makeExportReq("boot-gen-1", "ws-1"));
  assert.equal(okExport.status, 200);
  assert.equal((await okExport.json()).size_bytes, 2);
  await h.flushPending();

  const origWebSocketPair = globalThis.WebSocketPair;
  const origResponse = globalThis.Response;
  let containerWs = null;
  globalThis.WebSocketPair = class {
    constructor() {
      this[0] = createMockWebSocket();
      this[1] = createMockWebSocket();
    }
  };
  globalThis.Response = class extends origResponse {
    constructor(body, init) {
      if (init && init.status === 101) {
        super(null, { status: 200, headers: init.headers });
        this.statusCode101 = 101;
        this.webSocket = init.webSocket;
      } else {
        super(body, init);
      }
    }
  };
  try {
    h.container.state.onExecWs = (_req, st) => {
      containerWs = createMockWebSocket();
      return {
        status: 101,
        webSocket: containerWs,
        headers: new Headers({ "x-nacho-sandbox-generation": st.generation }),
      };
    };
    const wsResp = await h.doInstance.fetch(makeWsReq("boot-gen-1"));
    assert.equal(wsResp.statusCode101, 101);
    assert.equal(h.doInstance.inFlight, 1);

    const busySleep = await h.doInstance.fetch(makeReq("/__sandbox/sleep", { method: "POST", body: {} }));
    assert.equal(busySleep.status, 409);
    assert.equal((await busySleep.json()).code, "container_busy");

    containerWs.emitClose(1000, "finished");
    assert.equal(h.doInstance.inFlight, 0);
  } finally {
    globalThis.WebSocketPair = origWebSocketPair;
    globalThis.Response = origResponse;
  }

  let releaseExport;
  let exportEntered;
  const enteredPromise = new Promise((resolve) => { exportEntered = resolve; });
  h.container.state.onExport = () => {
    exportEntered();
    return new Promise((resolve) => { releaseExport = resolve; });
  };
  const sleepPromise = h.doInstance.fetch(makeReq("/__sandbox/sleep", { method: "POST", body: {} }));
  await enteredPromise;
  const wsDuringSleep = await h.doInstance.fetch(makeWsReq("boot-gen-1"));
  assert.equal(wsDuringSleep.status, 409);
  assert.equal((await wsDuringSleep.json()).error, "container_busy");
  const exportDuringSleep = await h.doInstance.fetch(makeExportReq("boot-gen-1", "ws-1"));
  assert.equal(exportDuringSleep.status, 409);
  assert.equal((await exportDuringSleep.json()).error, "container_busy");
  releaseExport();
  assert.equal((await sleepPromise).status, 200);
  h.container.state.onExport = null;

  h.sqlStorage.exec("UPDATE workspace_lifecycle SET clear_pending = 1 WHERE id = 1");
  const clearExport = await h.doInstance.fetch(makeExportReq("boot-gen-1", "ws-1"));
  assert.equal(clearExport.status, 409);
  assert.equal((await clearExport.json()).error, "clear_pending");
  const clearWs = await h.doInstance.fetch(makeWsReq("boot-gen-1"));
  assert.equal(clearWs.status, 409);
  assert.equal((await clearWs.json()).error, "clear_pending");

  h.sqlStorage.exec("UPDATE workspace_lifecycle SET clear_pending = 0, restore_pending = 1 WHERE id = 1");
  const restoreExport = await h.doInstance.fetch(makeExportReq("boot-gen-1", "ws-1"));
  assert.equal(restoreExport.status, 409);
  assert.equal((await restoreExport.json()).error, "restore_pending");
  const restoreWs = await h.doInstance.fetch(makeWsReq("boot-gen-1"));
  assert.equal(restoreWs.status, 409);
  assert.equal((await restoreWs.json()).error, "restore_pending");

  h.sqlStorage.exec("UPDATE workspace_lifecycle SET restore_pending = 0, last_admitted_generation = 'boot-gen-1' WHERE id = 1");
  const lostExport = await h.doInstance.fetch(makeExportReq("boot-gen-1", "ws-1"));
  assert.equal(lostExport.status, 503);
  assert.equal((await lostExport.json()).error, "workspace_lost_unexpectedly");
  const lostWs = await h.doInstance.fetch(makeWsReq("boot-gen-1"));
  assert.equal(lostWs.status, 503);
  assert.equal((await lostWs.json()).error, "workspace_lost_unexpectedly");
});

test("direct file export and WS exec durably adopt rowless pre-upgrade container so later stop fails closed", async () => {
  const legacyKv = new Map([["session_id", "legacy-direct"]]);
  const container = createFakeContainer();
  await container.start();
  container.state.hydrated = true;
  container.state.workspaceId = "ws-legacy";

  const h = createHarness({ kv: legacyKv, container });
  const preStatus = await (await h.doInstance.fetch(makeReq("/__sandbox/status", { sessionId: "legacy-direct" }))).json();
  assert.equal(preStatus.state, "awake");
  assert.equal(h.sqlStorage.exec("SELECT * FROM workspace_lifecycle").toArray().length, 0);

  const exportResp = await h.doInstance.fetch(new Request("https://sandbox.internal/__sandbox/files/export", {
    method: "POST",
    headers: {
      "content-type": "application/json",
      "x-nacho-session-id": "legacy-direct",
      "x-nacho-expected-generation": container.state.generation,
      "x-nacho-expected-workspace-id": "ws-legacy",
    },
    body: JSON.stringify({
      path: "a.txt",
      max_bytes: 1024,
      expected_generation: container.state.generation,
      expected_workspace_id: "ws-legacy",
    }),
  }));
  assert.equal(exportResp.status, 200);
  await exportResp.text();
  await h.flushPending();

  const adoptedRows = h.sqlStorage.exec("SELECT last_admitted_generation FROM workspace_lifecycle WHERE id = 1").toArray();
  assert.equal(adoptedRows.length, 1);
  assert.equal(adoptedRows[0].last_admitted_generation, container.state.generation);

  container.state.running = false;
  container.state.generation = null;
  const startsBeforeRestart = container.state.startCount;
  const restarted = h.restart();
  await restarted.waitReady();

  const lostExec = await restarted.doInstance.fetch(makeReq("/exec", {
    method: "POST",
    sessionId: "legacy-direct",
    body: { command: "echo nope" },
  }));
  assert.equal(lostExec.status, 503);
  assert.equal((await lostExec.json()).code, "workspace_lost_unexpectedly");
  assert.equal(container.state.startCount, startsBeforeRestart);
});

test("handleFileExport holds inFlight across response body streaming and cancellation", async () => {
  const h = createHarness();
  await h.doInstance.fetch(makeReq("/hydrate", { method: "POST", body: {} }));

  let finishChunk;
  let startedBody;
  const bodyStarted = new Promise((resolve) => { startedBody = resolve; });
  h.container.state.onFileExport = () => {
    let sent = false;
    const stream = new ReadableStream({
      async pull(controller) {
        if (!sent) {
          sent = true;
          controller.enqueue(new TextEncoder().encode("{\"bytes_base64\":\"b2s=\","));
          startedBody();
          await new Promise((resolve) => { finishChunk = resolve; });
          controller.enqueue(new TextEncoder().encode("\"size_bytes\":2}"));
          controller.close();
        }
      },
    });
    return new Response(stream, {
      status: 200,
      headers: { "content-type": "application/json" },
    });
  };

  const makeExportReq = () => new Request("https://sandbox.internal/__sandbox/files/export", {
    method: "POST",
    headers: {
      "content-type": "application/json",
      "x-nacho-session-id": "sess-1",
      "x-nacho-expected-generation": "boot-gen-1",
      "x-nacho-expected-workspace-id": "ws-1",
    },
    body: JSON.stringify({
      path: "big.bin",
      max_bytes: 1024,
      expected_generation: "boot-gen-1",
      expected_workspace_id: "ws-1",
    }),
  });

  const exportResp = await h.doInstance.fetch(makeExportReq());
  assert.equal(exportResp.status, 200);
  const reader = exportResp.body.getReader();
  const first = await reader.read();
  assert.equal(first.done, false);
  await bodyStarted;
  assert.equal(h.doInstance.inFlight, 1);

  const busySleep = await h.doInstance.fetch(makeReq("/__sandbox/sleep", { method: "POST", body: {} }));
  assert.equal(busySleep.status, 409);
  assert.equal((await busySleep.json()).code, "container_busy");

  finishChunk();
  while (!(await reader.read()).done) {}
  await h.flushPending();
  assert.equal(h.doInstance.inFlight, 0);

  const okSleep = await h.doInstance.fetch(makeReq("/__sandbox/sleep", { method: "POST", body: {} }));
  assert.equal(okSleep.status, 200);
});

test("changes export and published direct-op routes enforce admission, headers, and strip authorization", async () => {
  const h = createHarness();
  const seen = [];
  h.container.state.onChangesExport = async (req, st) => {
    seen.push({
      path: "/changes/export",
      auth: req.headers.get("authorization"),
      body: JSON.parse(await req.text()),
    });
    return Response.json({
      generation: st.generation,
      workspace_id: st.workspaceId,
      base_tree_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
      snapshot_tree_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
      entries: [],
    });
  };
  h.container.state.onChangesPublished = async (req, st) => {
    seen.push({
      path: "/changes/published",
      auth: req.headers.get("authorization"),
      body: JSON.parse(await req.text()),
    });
    return Response.json({
      generation: st.generation,
      workspace_id: st.workspaceId,
      published_tree_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    });
  };

  const makeDirect = (path, headers, body) => new Request(`https://sandbox.internal${path}`, {
    method: "POST",
    headers: {
      "content-type": "application/json",
      "x-nacho-session-id": "sess-1",
      authorization: "Bearer secret-do-not-forward",
      ...headers,
    },
    body: JSON.stringify(body),
  });

  const missingHeaders = await h.doInstance.fetch(makeDirect("/__sandbox/changes/export", {}, {}));
  assert.equal(missingHeaders.status, 400);
  assert.equal((await missingHeaders.json()).error, "invalid_input");

  const missingPub = await h.doInstance.fetch(makeDirect("/__sandbox/changes/published", {
    "x-nacho-expected-generation": "boot-gen-1",
  }, {}));
  assert.equal(missingPub.status, 400);
  assert.equal((await missingPub.json()).error, "invalid_input");

  const sleepingExport = await h.doInstance.fetch(makeDirect("/__sandbox/changes/export", {
    "x-nacho-expected-generation": "boot-gen-1",
    "x-nacho-expected-workspace-id": "ws-1",
  }, { base_tree_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" }));
  assert.equal(sleepingExport.status, 409);
  assert.equal((await sleepingExport.json()).error, "sandbox_unavailable");

  const sleepingPub = await h.doInstance.fetch(makeDirect("/__sandbox/changes/published", {
    "x-nacho-expected-generation": "boot-gen-1",
    "x-nacho-expected-workspace-id": "ws-1",
  }, { snapshot_tree_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" }));
  assert.equal(sleepingPub.status, 409);
  assert.equal((await sleepingPub.json()).error, "sandbox_unavailable");
  assert.equal(h.container.state.startCount, 0);

  await h.doInstance.fetch(makeReq("/hydrate", { method: "POST", body: {} }));

  const okExport = await h.doInstance.fetch(makeDirect("/__sandbox/changes/export", {
    "x-nacho-expected-generation": "boot-gen-1",
    "x-nacho-expected-workspace-id": "ws-1",
  }, { base_tree_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" }));
  assert.equal(okExport.status, 200);
  assert.equal((await okExport.json()).workspace_id, "ws-1");
  await h.flushPending();

  const okPub = await h.doInstance.fetch(makeDirect("/__sandbox/changes/published", {
    "x-nacho-expected-generation": "boot-gen-1",
    "x-nacho-expected-workspace-id": "ws-1",
  }, { snapshot_tree_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" }));
  assert.equal(okPub.status, 200);
  assert.equal((await okPub.json()).published_tree_sha, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
  await h.flushPending();

  assert.equal(seen.length, 2);
  assert.equal(seen[0].path, "/changes/export");
  assert.equal(seen[0].auth, null);
  assert.equal(seen[1].path, "/changes/published");
  assert.equal(seen[1].auth, null);
});

test("container readiness timeout aborts hanging health probe within remaining budget and reports sandbox_start_timeout", async () => {
  assert.equal(READY_TIMEOUT_MS, 45_000);
  const h = createHarness();
  let abortedSignals = 0;
  const origGetTcpPort = h.container.getTcpPort.bind(h.container);
  h.container.getTcpPort = () => {
    const port = origGetTcpPort();
    return {
      fetch(req) {
        const url = new URL(req.url);
        if (url.pathname === "/health") {
          return new Promise((_resolve, reject) => {
            if (req.signal) {
              req.signal.addEventListener("abort", () => {
                abortedSignals += 1;
                reject(new Error("aborted"));
              });
            }
          });
        }
        return port.fetch(req);
      },
    };
  };

  const startedAt = Date.now();
  await assert.rejects(
    () => h.doInstance.waitUntilReady(h.container, 80, 500),
    (err) => err?.status === 503 && err?.code === "sandbox_start_timeout",
  );
  const elapsed = Date.now() - startedAt;
  assert.ok(elapsed < 400, `expected timeout near 80ms, got ${elapsed}ms`);
  assert.ok(abortedSignals >= 1, "expected hanging /health probe to be aborted");

  h.container.getTcpPort = origGetTcpPort;
  h.container.state.healthStatus = 503;
  const origWaitUntilReady = h.doInstance.waitUntilReady.bind(h.doInstance);
  h.doInstance.waitUntilReady = (c) => origWaitUntilReady(c, 50, 25);
  const resp = await h.doInstance.fetch(makeReq("/exec", { method: "POST", body: { command: "echo hi" } }));
  assert.equal(resp.status, 503);
  const body = await resp.json();
  assert.equal(body.code, "sandbox_start_timeout");
  assert.match(body.error, /elapsed_ms=\d+/);
  assert.match(body.error, /running=(true|false)/);
  assert.match(body.error, /probes=\d+/);
  assert.match(body.error, /last_error=.+/);
  assert.equal(h.container.state.startCount, 3);
  assert.equal(h.container.state.destroyCount, 3);
  assert.equal(h.container.running, false);
  const row = h.sqlStorage.exec("SELECT restore_pending FROM workspace_lifecycle WHERE id = 1").toArray()[0];
  assert.equal(row.restore_pending, 0);
});

test("readiness timeout destroys stuck instance even when running=false and retries once", async () => {
  const h = createHarness();
  const origWaitUntilReady = h.doInstance.waitUntilReady.bind(h.doInstance);
  const origStart = h.container.start.bind(h.container);
  let attempt = 0;
  h.container.start = async (opts) => {
    attempt += 1;
    await origStart(opts);
    if (attempt === 1) {
      h.container.state.running = false;
      h.container.state.healthStatus = 503;
    } else {
      h.container.state.healthStatus = 200;
    }
  };
  h.doInstance.waitUntilReady = (c) => origWaitUntilReady(c, 40, 20);

  const resp = await h.doInstance.fetch(makeReq("/exec", { method: "POST", body: { command: "echo ok" } }));
  assert.equal(resp.status, 200);
  assert.equal(h.container.state.startCount, 2);
  assert.equal(h.container.state.destroyCount, 1);
  assert.equal(h.container.running, true);
});

test("destroy failure after readiness timeout is reported and not swallowed", async () => {
  const h = createHarness();
  h.container.state.healthStatus = 503;
  h.container.destroy = async () => {
    h.container.state.destroyCount += 1;
    throw new Error("destroy boom");
  };
  const origWaitUntilReady = h.doInstance.waitUntilReady.bind(h.doInstance);
  h.doInstance.waitUntilReady = (c) => origWaitUntilReady(c, 40, 20);

  const resp = await h.doInstance.fetch(makeReq("/exec", { method: "POST", body: { command: "echo nope" } }));
  assert.equal(resp.status, 503);
  const body = await resp.json();
  assert.equal(body.code, "sandbox_start_timeout");
  assert.match(body.error, /destroy_error=destroy boom/);
  assert.equal(h.container.state.startCount, 1);
  assert.ok(h.container.state.destroyCount >= 1);
  const row = h.sqlStorage.exec("SELECT restore_pending FROM workspace_lifecycle WHERE id = 1").toArray()[0];
  assert.equal(row.restore_pending, 1);
});

test("GET /health wakes and admits new or sleeping containers while /__sandbox/status stays read-only", async () => {
  const h = createHarness();

  const initialStatus = await h.doInstance.fetch(makeReq("/__sandbox/status"));
  assert.equal(initialStatus.status, 200);
  const initialBody = await initialStatus.json();
  assert.equal(initialBody.deployment, "container");
  assert.equal(initialBody.state, "sleeping");
  assert.equal(initialBody.generation, null);
  assert.equal(h.container.state.startCount, 0);

  const firstWake = await h.doInstance.fetch(makeReq("/health"));
  assert.equal(firstWake.status, 200);
  const firstHealth = await firstWake.json();
  assert.equal(firstHealth.ok, true);
  assert.equal(firstHealth.generation, "boot-gen-1");
  assert.equal(h.container.state.startCount, 1);
  assert.equal(h.container.running, true);

  const sleepResp = await h.doInstance.fetch(makeReq("/__sandbox/sleep", { method: "POST", body: {} }));
  assert.equal(sleepResp.status, 200);
  assert.equal(h.container.running, false);

  const sleepingStatus = await h.doInstance.fetch(makeReq("/__sandbox/status"));
  assert.equal(sleepingStatus.status, 200);
  const sleepingBody = await sleepingStatus.json();
  assert.equal(sleepingBody.state, "sleeping");
  assert.equal(sleepingBody.generation, null);
  assert.equal(h.container.state.startCount, 1);

  const secondWake = await h.doInstance.fetch(makeReq("/health"));
  assert.equal(secondWake.status, 200);
  const secondHealth = await secondWake.json();
  assert.equal(secondHealth.ok, true);
  assert.equal(secondHealth.generation, "boot-gen-2");
  assert.equal(h.container.state.startCount, 2);
  assert.equal(h.container.running, true);
});

test("hydrated_generation tracks single hydration per generation and R2 restore prevents VFS overwrite", async () => {
  const h = createHarness();

  const coldStatus = await (await h.doInstance.fetch(makeReq("/__sandbox/status"))).json();
  assert.equal(coldStatus.hydrated, false);
  assert.equal(coldStatus.hydrated_generation, null);
  assert.equal(coldStatus.snapshot_kind, "absent");

  const hydrateResp = await h.doInstance.fetch(
    makeReq("/hydrate", { method: "POST", body: { files: { "prep.txt": "from-vfs" } } }),
  );
  assert.equal(hydrateResp.status, 200);
  const firstReceipt = await hydrateResp.json();
  assert.equal(firstReceipt.generation, "boot-gen-1");
  assert.ok(firstReceipt.workspace_id);
  const afterHydrate = await (await h.doInstance.fetch(makeReq("/__sandbox/status"))).json();
  assert.equal(afterHydrate.hydrated, true);
  assert.equal(afterHydrate.hydrated_generation, "boot-gen-1");
  assert.equal(afterHydrate.generation, "boot-gen-1");

  const secondHydrate = await h.doInstance.fetch(
    makeReq("/hydrate", { method: "POST", body: { files: { "prep.txt": "stale-vfs" } } }),
  );
  assert.equal(secondHydrate.status, 200);
  const secondReceipt = await secondHydrate.json();
  assert.equal(secondReceipt.hydrated, true);
  assert.equal(secondReceipt.files_written, 0);
  assert.equal(secondReceipt.generation, firstReceipt.generation);
  assert.equal(secondReceipt.workspace_id, firstReceipt.workspace_id);
  assert.equal(h.container.state.hydrateCount, 1);
  assert.deepEqual(h.container.state.hydratedFiles, { "prep.txt": "from-vfs" });

  const sleepResp = await h.doInstance.fetch(makeReq("/__sandbox/sleep", { method: "POST", body: {} }));
  assert.equal(sleepResp.status, 200);

  const restoredWake = await h.doInstance.fetch(makeReq("/health"));
  assert.equal(restoredWake.status, 200);
  const restoredHealth = await restoredWake.json();
  const restoredStatus = await (await h.doInstance.fetch(makeReq("/__sandbox/status"))).json();
  assert.equal(restoredStatus.hydrated, true);
  assert.equal(restoredStatus.hydrated_generation, "boot-gen-2");
  assert.equal(restoredStatus.generation, "boot-gen-2");
  assert.ok(restoredStatus.snapshot_kind === "present" || restoredStatus.snapshot_kind === "empty");

  const hydrateAfterRestore = await h.doInstance.fetch(
    makeReq("/hydrate", { method: "POST", body: { files: { "prep.txt": "post-restore-stale" } } }),
  );
  assert.equal(hydrateAfterRestore.status, 200);
  const postRestoreReceipt = await hydrateAfterRestore.json();
  assert.equal(postRestoreReceipt.hydrated, true);
  assert.equal(postRestoreReceipt.files_written, 0);
  assert.equal(postRestoreReceipt.generation, restoredHealth.generation);
  assert.equal(postRestoreReceipt.workspace_id, restoredHealth.workspace_id);
  assert.equal(h.container.state.hydrateCount, 1);
  assert.deepEqual(h.container.state.hydratedFiles, { "prep.txt": "from-vfs" });
});

test("container /hydrate response reader enforces 64 KiB cap and truncates oversized error stderr", async () => {
  assert.equal(MAX_HYDRATE_RESPONSE_BYTES, 64 * 1024);
  const h = createHarness();
  let chunksPulled = 0;
  let cancelled = false;
  const origGetTcpPort = h.container.getTcpPort.bind(h.container);
  h.container.getTcpPort = () => {
    const port = origGetTcpPort();
    return {
      async fetch(req) {
        const url = new URL(req.url);
        if (url.pathname === "/hydrate") {
          const chunk = new TextEncoder().encode("E".repeat(16 * 1024));
          const stream = new ReadableStream({
            pull(controller) {
              chunksPulled += 1;
              if (chunksPulled > 20) {
                controller.close();
                return;
              }
              controller.enqueue(chunk);
            },
            cancel() {
              cancelled = true;
            },
          });
          return new Response(stream, {
            status: 500,
            headers: { "content-type": "text/plain" },
          });
        }
        return port.fetch(req);
      },
    };
  };

  const errResp = await h.doInstance.fetch(
    makeReq("/hydrate", { method: "POST", body: { files: { "prep.txt": "v1" } } }),
  );
  assert.equal(errResp.status, 500);
  const errBody = await errResp.text();
  assert.ok(errBody.endsWith("\n...[truncated]"));
  assert.ok(Buffer.byteLength(errBody, "utf8") <= MAX_HYDRATE_RESPONSE_BYTES + 32);
  assert.equal(cancelled, true);
  assert.ok(chunksPulled <= 6, `expected early stream cancel, got ${chunksPulled} chunks`);

  let okCancelled = false;
  let okChunks = 0;
  h.container.getTcpPort = () => {
    const port = origGetTcpPort();
    return {
      async fetch(req) {
        const url = new URL(req.url);
        if (url.pathname === "/hydrate") {
          const chunk = new TextEncoder().encode("W".repeat(16 * 1024));
          const stream = new ReadableStream({
            pull(controller) {
              okChunks += 1;
              if (okChunks > 20) {
                controller.close();
                return;
              }
              controller.enqueue(chunk);
            },
            cancel() {
              okCancelled = true;
            },
          });
          return new Response(stream, {
            status: 200,
            headers: { "content-type": "application/json" },
          });
        }
        return port.fetch(req);
      },
    };
  };

  const okResp = await h.doInstance.fetch(
    makeReq("/hydrate", { method: "POST", body: { files: { "prep.txt": "v1" } } }),
  );
  assert.equal(okResp.status, 200);
  const okBody = await okResp.json();
  assert.equal(okBody.ok, true);
  assert.equal(okBody.truncated, true);
  assert.equal(okCancelled, true);
  assert.ok(okChunks <= 6);
});

test("failed first hydrate followed by sleep and restore stays unhydrated and retryable", async () => {
  const h = createHarness();
  h.container.state.workspaceEmpty = true;
  h.container.state.failHydrate = true;

  const failedResp = await h.doInstance.fetch(
    makeReq("/hydrate", { method: "POST", body: { remote_url: "https://invalid.example/repo.git" } }),
  );
  assert.equal(failedResp.status, 422);
  const statusAfterFail = await (await h.doInstance.fetch(makeReq("/__sandbox/status"))).json();
  assert.equal(statusAfterFail.hydrated, false);
  assert.equal(statusAfterFail.workspace_id, null);

  const sleepResp = await h.doInstance.fetch(makeReq("/__sandbox/sleep", { method: "POST", body: {} }));
  assert.equal(sleepResp.status, 200);
  assert.equal(h.container.running, false);

  const wakeResp = await h.doInstance.fetch(makeReq("/health"));
  assert.equal(wakeResp.status, 200);
  const wakeHealth = await wakeResp.json();
  assert.equal(wakeHealth.hydrated, false);
  assert.equal(wakeHealth.workspace_id, null);

  const statusAfterRestore = await (await h.doInstance.fetch(makeReq("/__sandbox/status"))).json();
  assert.equal(statusAfterRestore.state, "awake");
  assert.equal(statusAfterRestore.hydrated, false);
  assert.equal(statusAfterRestore.hydrated_generation, null);
  assert.equal(statusAfterRestore.workspace_id, null);

  h.container.state.failHydrate = false;
  const retryResp = await h.doInstance.fetch(
    makeReq("/hydrate", { method: "POST", body: { files: { "recovered.txt": "ok" } } }),
  );
  assert.equal(retryResp.status, 200);
  const retryBody = await retryResp.json();
  assert.equal(retryBody.ok, true);
  assert.equal(retryBody.hydrated, true);
  assert.equal(retryBody.generation, wakeHealth.generation);
  assert.ok(retryBody.workspace_id);
  assert.deepEqual(h.container.state.hydratedFiles, { "recovered.txt": "ok" });
});

test("promoted session file tools wake sleeping container and read restored files", async () => {
  const h = createHarness();
  const hydResp = await h.doInstance.fetch(
    makeReq("/hydrate", { method: "POST", body: { files: { "restored.txt": "after-sleep" } } }),
  );
  assert.equal(hydResp.status, 200);
  const sleepResp = await h.doInstance.fetch(makeReq("/__sandbox/sleep", { method: "POST", body: {} }));
  assert.equal(sleepResp.status, 200);
  assert.equal(h.container.running, false);

  const readResp = await h.doInstance.fetch(
    makeReq("/files/read", { method: "POST", body: { path: "restored.txt" } }),
  );
  assert.equal(readResp.status, 200);
  assert.equal(h.container.running, true);
  assert.equal((await readResp.json()).content, "after-sleep");

  const listResp = await h.doInstance.fetch(
    makeReq("/files/list", { method: "POST", body: {} }),
  );
  assert.equal(listResp.status, 200);
  assert.deepEqual((await listResp.json()).files, ["restored.txt"]);
});

test("file import streams only to an awake container, without forwarding credentials", async () => {
  const h = createHarness();
  const bytes = new Uint8Array(10 * 1024 * 1024);
  bytes.set([0xff, 0, 7], bytes.length - 3);
  const path = Buffer.from(".attachments/id/ø notes.bin").toString("base64url");
  const upload = () => new Request("https://sandbox.internal/__sandbox/files/import", {
    method: "POST",
    headers: {
      "content-type": "application/octet-stream",
      "x-nacho-session-id": "sess-1",
      "x-nacho-expected-generation": "boot-gen-1",
      "x-nacho-expected-workspace-id": "ws-1",
      "x-nacho-file-size": String(bytes.length),
      "x-nacho-file-path": path,
      authorization: "Bearer not-forwarded",
    },
    body: bytes,
  });
  assert.equal((await h.doInstance.fetch(upload())).status, 409);
  assert.equal(h.container.state.startCount, 0);
  await h.doInstance.fetch(makeReq("/hydrate", { method: "POST", body: {} }));
  const getPort = h.container.getTcpPort.bind(h.container);
  h.container.getTcpPort = () => ({
    async fetch(req) {
      if (new URL(req.url).pathname !== "/files/import") return getPort().fetch(req);
      assert.equal(req.headers.get("authorization"), null);
      assert.equal(req.headers.get("x-nacho-file-path"), path);
      assert.equal(req.headers.get("x-nacho-file-size"), String(bytes.length));
      assert.equal(req.headers.get("x-nacho-expected-generation"), "boot-gen-1");
      assert.equal(req.headers.get("x-nacho-expected-workspace-id"), "ws-1");
      assert.deepEqual(new Uint8Array(await req.arrayBuffer()), bytes);
      return Response.json({ created: true });
    },
  });
  assert.deepEqual(await (await h.doInstance.fetch(upload())).json(), { created: true });
  await h.flushPending();
  assert.equal(h.doInstance.inFlight, 0);
});

test("direct hydrate/repo streams binary archive without bearer and hydrate/probe checks awake state", async () => {
  const seen = [];
  const h = createHarness();
  const origGetTcpPort = h.container.getTcpPort.bind(h.container);
  h.container.getTcpPort = () => {
    const port = origGetTcpPort();
    return {
      async fetch(req) {
        const url = new URL(req.url);
        if (url.pathname === "/hydrate/repo") {
          const buf = new Uint8Array(await req.arrayBuffer());
          seen.push({
            path: url.pathname,
            auth: req.headers.get("authorization"),
            contentType: req.headers.get("content-type"),
            repoSubpath: req.headers.get("x-nacho-repo-subpath"),
            branch: req.headers.get("x-nacho-branch"),
            bytes: Array.from(buf),
          });
          return Response.json({
            status: "hydrated",
            generation: "boot-gen-1",
            workspace_id: "ws-1",
            repo_subpath: "owner/repo",
            branch: "main",
            head_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            tree_sha: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
          });
        }
        if (url.pathname === "/hydrate/probe") {
          seen.push({
            path: url.pathname,
            auth: req.headers.get("authorization"),
            body: await req.json(),
          });
          return Response.json({
            generation: "boot-gen-1",
            workspace_id: "ws-1",
            state: { kind: "absent" },
          });
        }
        return port.fetch(req);
      },
    };
  };

  const sleepingResp = await h.doInstance.fetch(
    new Request("https://sandbox.internal/__sandbox/hydrate/repo", {
      method: "POST",
      headers: {
        authorization: "Bearer top-secret",
        "content-type": "application/gzip",
        "x-nacho-expected-generation": "boot-gen-1",
        "x-nacho-expected-workspace-id": "ws-1",
      },
      body: new Uint8Array([31, 139, 8, 0]),
    }),
  );
  assert.equal(sleepingResp.status, 409);
  assert.equal((await sleepingResp.json()).error, "sandbox_unavailable");
  assert.equal(h.container.state.startCount, 0);

  await h.doInstance.fetch(makeReq("/hydrate", { method: "POST", body: {} }));

  const payload = new Uint8Array([31, 139, 8, 0, 1, 2, 3, 4]);
  const okHydrate = await h.doInstance.fetch(
    new Request("https://sandbox.internal/__sandbox/hydrate/repo", {
      method: "POST",
      headers: {
        authorization: "Bearer top-secret",
        "content-type": "application/gzip",
        "x-nacho-expected-generation": "boot-gen-1",
        "x-nacho-expected-workspace-id": "ws-1",
        "x-nacho-repo-subpath": "owner/repo",
        "x-nacho-branch": "main",
        "x-nacho-base-commit": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "x-nacho-expected-tree-sha": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
      },
      body: payload,
    }),
  );
  assert.equal(okHydrate.status, 200);
  assert.equal((await okHydrate.json()).status, "hydrated");
  await h.flushPending();

  const okProbe = await h.doInstance.fetch(
    new Request("https://sandbox.internal/__sandbox/hydrate/probe", {
      method: "POST",
      headers: {
        authorization: "Bearer top-secret",
        "content-type": "application/json",
        "x-nacho-expected-generation": "boot-gen-1",
        "x-nacho-expected-workspace-id": "ws-1",
      },
      body: JSON.stringify({
        repo_subpath: "owner/repo",
        expected_base_tree_sha: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        expected_generation: "boot-gen-1",
        expected_workspace_id: "ws-1",
      }),
    }),
  );
  assert.equal(okProbe.status, 200);
  assert.equal((await okProbe.json()).state.kind, "absent");
  await h.flushPending();

  assert.equal(seen.length, 2);
  assert.equal(seen[0].path, "/hydrate/repo");
  assert.equal(seen[0].auth, null);
  assert.equal(seen[0].contentType, "application/gzip");
  assert.equal(seen[0].repoSubpath, "owner/repo");
  assert.deepEqual(seen[0].bytes, Array.from(payload));
  assert.equal(seen[1].path, "/hydrate/probe");
  assert.equal(seen[1].auth, null);
});

test("clear stores monotonic reset_gen and refuses stale hydrate before waking sandboxd", async () => {
  const h = createHarness();

  const clearRes = await h.doInstance.fetch(
    makeReq("/__sandbox/clear", { method: "POST", body: { reset_gen: 2 } }),
  );
  assert.equal(clearRes.status, 200);

  for (const headers of [
    { "content-type": "application/json", "x-nacho-reset-gen": "0" },
    { "content-type": "application/json", "x-nacho-reset-gen": "1" },
    { "content-type": "application/json" },
  ]) {
    const staleResp = await h.doInstance.fetch(
      new Request("https://sandbox.internal/hydrate", {
        method: "POST",
        headers,
        body: JSON.stringify({ files: { "old.txt": "stale" } }),
      }),
    );
    assert.equal(staleResp.status, 409);
    const body = await staleResp.json();
    assert.equal(body.code, "workspace_reset");
  }
  assert.equal(h.container.state.startCount, 0);

  const lowerClearRes = await h.doInstance.fetch(
    makeReq("/__sandbox/clear", { method: "POST", body: { reset_gen: 1 } }),
  );
  assert.equal(lowerClearRes.status, 200);
  const lowerBody = await lowerClearRes.json();
  assert.equal(lowerBody.ok, true);
  assert.equal(lowerBody.obsolete, true);
  assert.equal(lowerBody.reset_gen, 2);
  const stillStale = await h.doInstance.fetch(
    new Request("https://sandbox.internal/hydrate", {
      method: "POST",
      headers: { "content-type": "application/json", "x-nacho-reset-gen": "1" },
      body: JSON.stringify({ files: { "old.txt": "stale" } }),
    }),
  );
  assert.equal(stillStale.status, 409);
  assert.equal((await stillStale.json()).code, "workspace_reset");
  assert.equal(h.container.state.startCount, 0);

  const currentResp = await h.doInstance.fetch(
    new Request("https://sandbox.internal/hydrate", {
      method: "POST",
      headers: { "content-type": "application/json", "x-nacho-reset-gen": "2" },
      body: JSON.stringify({ files: { "fresh.txt": "ok" } }),
    }),
  );
  assert.equal(currentResp.status, 200);
  assert.equal(h.container.state.startCount, 1);
  await h.flushPending();

  const destroysBeforeStale = h.container.state.destroyCount;
  const obsoleteClear = await h.doInstance.fetch(
    new Request("https://sandbox.internal/__sandbox/clear", {
      method: "POST",
      headers: { "x-nacho-reset-gen": "1" },
    }),
  );
  assert.equal(obsoleteClear.status, 200);
  const obsJson = await obsoleteClear.json();
  assert.equal(obsJson.ok, true);
  assert.equal(obsJson.obsolete, true);
  assert.equal(obsJson.reset_gen, 2);
  assert.equal(h.container.state.destroyCount, destroysBeforeStale);
  assert.equal(h.container.running, true);
  const listAfterObsolete = await h.doInstance.fetch(
    makeReq("/files/list", { method: "POST", body: {} }),
  );
  assert.equal(listAfterObsolete.status, 200);

  const sameGenClear = await h.doInstance.fetch(
    new Request("https://sandbox.internal/__sandbox/clear", {
      method: "POST",
      headers: { "x-nacho-reset-gen": "2" },
    }),
  );
  assert.equal(sameGenClear.status, 200);
  const sameJson = await sameGenClear.json();
  assert.equal(sameJson.ok, true);
  assert.equal(sameJson.already_cleared, true);
  assert.equal(sameJson.reset_gen, 2);
  assert.equal(h.container.state.destroyCount, destroysBeforeStale);
  assert.equal(h.container.running, true);
  await h.flushPending();
});

test("clear rejects malformed reset_gen with 400 and refuses busy admission when sleep enters before claim", async () => {
  const h = createHarness();
  await h.doInstance.fetch(makeReq("/hydrate", { method: "POST", body: {} }));
  const destroysBefore = h.container.state.destroyCount;

  for (const badReq of [
    new Request("https://sandbox.internal/__sandbox/clear", {
      method: "POST",
      headers: { "x-nacho-reset-gen": "not-a-number" },
    }),
    new Request("https://sandbox.internal/__sandbox/clear", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ reset_gen: -5 }),
    }),
    new Request("https://sandbox.internal/__sandbox/clear", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: "{bad-json",
    }),
  ]) {
    const resp = await h.doInstance.fetch(badReq);
    assert.equal(resp.status, 400);
    assert.equal((await resp.json()).code, "invalid_reset_gen");
  }
  assert.equal(h.container.state.destroyCount, destroysBefore);
  assert.equal(h.doInstance.admissionClosed, false);

  let releaseExport;
  const exportStarted = new Promise((resolve) => {
    h.container.state.onExport = () => {
      resolve();
      return new Promise((r) => {
        releaseExport = r;
      });
    };
  });

  let releaseBody;
  const slowBody = new ReadableStream({
    start(controller) {
      releaseBody = () => {
        controller.enqueue(new TextEncoder().encode(JSON.stringify({ reset_gen: 3 })));
        controller.close();
      };
    },
  });
  const clearPromise = h.doInstance.fetch(
    new Request("https://sandbox.internal/__sandbox/clear", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: slowBody,
      duplex: "half",
    }),
  );

  const sleepPromise = h.doInstance.fetch(makeReq("/__sandbox/sleep", { method: "POST", body: {} }));
  await exportStarted;
  releaseBody();

  const busyResp = await clearPromise;
  assert.equal(busyResp.status, 409);
  assert.equal((await busyResp.json()).code, "container_busy");
  assert.equal(h.container.state.destroyCount, destroysBefore);

  releaseExport();
  const sleepResp = await sleepPromise;
  assert.equal(sleepResp.status, 200);
  h.container.state.onExport = null;
  await h.flushPending();
});

test("ensure/wake admission resets confirmed workspace loss once; next ensure boots fresh without re-resetting", async () => {
  const h = createHarness();
  const hydrateResp = await h.doInstance.fetch(makeReq("/hydrate", { method: "POST", body: {} }));
  assert.equal(hydrateResp.status, 200);
  const sleepResp = await h.doInstance.fetch(makeReq("/__sandbox/sleep", { method: "POST", body: {} }));
  assert.equal(sleepResp.status, 200);
  const savedSnapKey = h.sqlStorage.exec("SELECT snapshot_r2_key FROM workspace_lifecycle WHERE id = 1").toArray()[0].snapshot_r2_key;
  assert.ok(savedSnapKey && h.bucket.objects.has(savedSnapKey));

  const wakeResp = await h.doInstance.fetch(makeReq("/health", { method: "GET" }));
  assert.equal(wakeResp.status, 200);
  const wakeData = await wakeResp.json();
  const oldGen = wakeData.generation;
  const oldWs = wakeData.workspace_id;
  assert.ok(typeof oldWs === "string" && oldWs.length > 0);

  h.container.state.running = false;
  h.container.state.generation = null;
  const startsBeforeLoss = h.container.state.startCount;

  const lostResp = await h.doInstance.fetch(makeReq("/health", { method: "GET" }));
  assert.equal(lostResp.status, 503);
  assert.equal((await lostResp.json()).code, "workspace_lost_unexpectedly");
  assert.equal(h.container.state.startCount, startsBeforeLoss);
  assert.equal(h.bucket.objects.has(savedSnapKey), false);
  const rowAfterReset = h.sqlStorage.exec("SELECT last_admitted_generation, snapshot_kind FROM workspace_lifecycle WHERE id = 1").toArray()[0];
  assert.equal(rowAfterReset.last_admitted_generation, null);
  assert.equal(rowAfterReset.snapshot_kind, "absent");

  const unhydratedResp = await h.doInstance.fetch(makeReq("/health", { method: "GET" }));
  assert.equal(unhydratedResp.status, 200);
  const unhydratedData = await unhydratedResp.json();
  assert.notEqual(unhydratedData.generation, oldGen);
  assert.equal(unhydratedData.hydrated, false);
  assert.equal(unhydratedData.workspace_id, null);
  assert.equal(h.container.state.startCount, startsBeforeLoss + 1);

  const rehydrateResp = await h.doInstance.fetch(makeReq("/hydrate", { method: "POST", body: {} }));
  assert.equal(rehydrateResp.status, 200);
  const rehydrateData = await rehydrateResp.json();
  assert.ok(typeof rehydrateData.workspace_id === "string" && rehydrateData.workspace_id.length > 0);
  assert.notEqual(rehydrateData.workspace_id, oldWs);
  assert.equal(h.container.state.startCount, startsBeforeLoss + 1);

  const freshResp = await h.doInstance.fetch(makeReq("/health", { method: "GET" }));
  assert.equal(freshResp.status, 200);
  const freshData = await freshResp.json();
  assert.equal(freshData.generation, unhydratedData.generation);
  assert.equal(freshData.workspace_id, rehydrateData.workspace_id);
  assert.equal(freshData.hydrated, true);
  assert.equal(h.container.state.startCount, startsBeforeLoss + 1);

  const secondResp = await h.doInstance.fetch(makeReq("/health", { method: "GET" }));
  assert.equal(secondResp.status, 200);
  const secondData = await secondResp.json();
  assert.equal(secondData.generation, freshData.generation);
  assert.equal(secondData.workspace_id, freshData.workspace_id);
  assert.equal(h.container.state.startCount, startsBeforeLoss + 1);
});

test("alarm-driven sleep and direct export do not consume workspace loss before ensure, and transient health failure does not reset", async () => {
  const h = createHarness();
  await h.doInstance.fetch(makeReq("/hydrate", { method: "POST", body: {} }));
  const gen1 = h.container.state.generation;
  const ws1 = h.container.state.workspaceId;

  h.container.state.healthStatus = 500;
  const transientResp = await h.doInstance.fetch(makeReq("/health", { method: "GET" }));
  assert.equal(transientResp.status, 503);
  assert.equal((await transientResp.json()).code, "workspace_health_check_failed");
  assert.equal(h.container.running, true);
  assert.equal(
    h.sqlStorage.exec("SELECT last_admitted_generation FROM workspace_lifecycle WHERE id = 1").toArray()[0].last_admitted_generation,
    gen1,
  );

  h.container.state.healthStatus = 200;
  const recoveredTransient = await h.doInstance.fetch(makeReq("/health", { method: "GET" }));
  assert.equal(recoveredTransient.status, 200);
  assert.equal((await recoveredTransient.json()).generation, gen1);

  h.container.state.running = false;
  h.container.state.generation = null;

  await h.fireAlarm();
  assert.equal(
    h.sqlStorage.exec("SELECT last_admitted_generation FROM workspace_lifecycle WHERE id = 1").toArray()[0].last_admitted_generation,
    gen1,
  );

  const exportResp = await h.doInstance.fetch(new Request("https://sandbox.internal/__sandbox/files/export", {
    method: "POST",
    headers: {
      "content-type": "application/json",
      "x-nacho-session-id": "sess-1",
      "x-nacho-expected-generation": gen1,
      "x-nacho-expected-workspace-id": ws1,
    },
    body: JSON.stringify({
      path: "a.txt",
      max_bytes: 1024,
      expected_generation: gen1,
      expected_workspace_id: ws1,
    }),
  }));
  assert.equal(exportResp.status, 503);
  assert.equal((await exportResp.json()).code, "workspace_lost_unexpectedly");
  assert.equal(
    h.sqlStorage.exec("SELECT last_admitted_generation FROM workspace_lifecycle WHERE id = 1").toArray()[0].last_admitted_generation,
    gen1,
  );

  const ensureLost = await h.doInstance.fetch(makeReq("/health", { method: "GET" }));
  assert.equal(ensureLost.status, 503);
  assert.equal((await ensureLost.json()).code, "workspace_lost_unexpectedly");
  assert.equal(
    h.sqlStorage.exec("SELECT last_admitted_generation FROM workspace_lifecycle WHERE id = 1").toArray()[0].last_admitted_generation,
    null,
  );

  const ensureFresh = await h.doInstance.fetch(makeReq("/health", { method: "GET" }));
  assert.equal(ensureFresh.status, 200);
});

test("lost-workspace reset commits fresh row even when second R2 delete fails, and propagates authoritative destroy failure", async () => {
  const h = createHarness();
  await h.doInstance.fetch(makeReq("/hydrate", { method: "POST", body: {} }));
  await h.doInstance.fetch(makeReq("/__sandbox/sleep", { method: "POST", body: {} }));
  const savedRow = h.sqlStorage
    .exec("SELECT snapshot_r2_key, meta_r2_key FROM workspace_lifecycle WHERE id = 1")
    .toArray()[0];
  assert.ok(savedRow.snapshot_r2_key && savedRow.meta_r2_key);

  const wakeResp = await h.doInstance.fetch(makeReq("/health", { method: "GET" }));
  assert.equal(wakeResp.status, 200);

  h.container.state.running = false;
  h.container.state.generation = null;

  const origDelete = h.bucket.delete.bind(h.bucket);
  let deleteCalls = 0;
  h.bucket.delete = async (key) => {
    deleteCalls += 1;
    if (deleteCalls === 2) {
      throw new Error("simulated second R2 delete failure");
    }
    return await origDelete(key);
  };

  const lostResp = await h.doInstance.fetch(makeReq("/health", { method: "GET" }));
  assert.equal(lostResp.status, 503);
  assert.equal((await lostResp.json()).code, "workspace_lost_unexpectedly");
  assert.equal(deleteCalls, 2);
  const rowAfter = h.sqlStorage
    .exec("SELECT last_admitted_generation, snapshot_kind, snapshot_r2_key, meta_r2_key FROM workspace_lifecycle WHERE id = 1")
    .toArray()[0];
  assert.equal(rowAfter.last_admitted_generation, null);
  assert.equal(rowAfter.snapshot_kind, "absent");
  assert.equal(rowAfter.snapshot_r2_key, null);
  assert.equal(rowAfter.meta_r2_key, null);

  const freshResp = await h.doInstance.fetch(makeReq("/health", { method: "GET" }));
  assert.equal(freshResp.status, 200);
  const freshGen = (await freshResp.json()).generation;

  h.container.state.generation = "stray-gen-mismatch";
  const origDestroy = h.container.destroy.bind(h.container);
  h.container.destroy = async () => {
    throw new Error("destroy refused");
  };
  const failedReset = await h.doInstance.fetch(makeReq("/health", { method: "GET" }));
  assert.equal(failedReset.status, 503);
  assert.equal((await failedReset.json()).code, "workspace_reset_failed");
  assert.equal(
    h.sqlStorage.exec("SELECT last_admitted_generation FROM workspace_lifecycle WHERE id = 1").toArray()[0].last_admitted_generation,
    freshGen,
  );
  h.container.destroy = origDestroy;
});

test("background /exec/stream probe fails on loss without resetting; foreground ensure consumes loss once and next promotion hydrates fresh", async () => {
  const h = createHarness();
  const hydrate1 = await h.doInstance.fetch(makeReq("/hydrate", { method: "POST", body: {} }));
  assert.equal(hydrate1.status, 200);
  const ws1 = (await hydrate1.json()).workspace_id;
  const gen1 = h.container.state.generation;
  assert.ok(typeof ws1 === "string" && ws1.length > 0);

  const sleepResp = await h.doInstance.fetch(makeReq("/__sandbox/sleep", { method: "POST", body: {} }));
  assert.equal(sleepResp.status, 200);
  const savedSnapKey = h.sqlStorage.exec("SELECT snapshot_r2_key FROM workspace_lifecycle WHERE id = 1").toArray()[0].snapshot_r2_key;
  assert.ok(savedSnapKey && h.bucket.objects.has(savedSnapKey));

  const wakeResp = await h.doInstance.fetch(makeReq("/health", { method: "GET" }));
  assert.equal(wakeResp.status, 200);
  const gen2 = (await wakeResp.json()).generation;

  h.container.state.running = false;
  h.container.state.generation = null;
  const startsBeforeLoss = h.container.state.startCount;

  const probeResp = await h.doInstance.fetch(makeReq("/exec/stream", {
    method: "POST",
    body: { command: "true" },
  }));
  assert.equal(probeResp.status, 503);
  assert.equal((await probeResp.json()).code, "workspace_lost_unexpectedly");
  assert.equal(h.container.state.startCount, startsBeforeLoss);
  assert.equal(h.bucket.objects.has(savedSnapKey), true);
  assert.equal(
    h.sqlStorage.exec("SELECT last_admitted_generation FROM workspace_lifecycle WHERE id = 1").toArray()[0].last_admitted_generation,
    gen2,
  );

  const ensureLost = await h.doInstance.fetch(makeReq("/health", { method: "GET" }));
  assert.equal(ensureLost.status, 503);
  assert.equal((await ensureLost.json()).code, "workspace_lost_unexpectedly");
  assert.equal(h.container.state.startCount, startsBeforeLoss);
  assert.equal(h.bucket.objects.has(savedSnapKey), false);
  const rowAfterReset = h.sqlStorage.exec("SELECT last_admitted_generation, snapshot_kind FROM workspace_lifecycle WHERE id = 1").toArray()[0];
  assert.equal(rowAfterReset.last_admitted_generation, null);
  assert.equal(rowAfterReset.snapshot_kind, "absent");

  const rehydrate = await h.doInstance.fetch(makeReq("/hydrate", { method: "POST", body: {} }));
  assert.equal(rehydrate.status, 200);
  const rehydrateData = await rehydrate.json();
  assert.ok(typeof rehydrateData.workspace_id === "string" && rehydrateData.workspace_id.length > 0);
  assert.notEqual(rehydrateData.workspace_id, ws1);

  const ensureFresh = await h.doInstance.fetch(makeReq("/health", { method: "GET" }));
  assert.equal(ensureFresh.status, 200);
  const freshData = await ensureFresh.json();
  assert.notEqual(freshData.generation, gen1);
  assert.notEqual(freshData.generation, gen2);
  assert.equal(freshData.workspace_id, rehydrateData.workspace_id);
  assert.equal(freshData.hydrated, true);
  assert.equal(h.container.state.startCount, startsBeforeLoss + 1);
});

test("handleExecWs closeBoth registers renewTimeout with ctx.waitUntil", async () => {
  const h = createHarness();
  await h.doInstance.fetch(makeReq("/hydrate", { method: "POST", body: {} }));
  const gen = h.container.state.generation;

  const origWebSocketPair = globalThis.WebSocketPair;
  const origResponse = globalThis.Response;
  let containerWs = null;
  globalThis.WebSocketPair = class {
    constructor() {
      this[0] = createMockWebSocket();
      this[1] = createMockWebSocket();
    }
  };
  globalThis.Response = class extends origResponse {
    constructor(body, init) {
      if (init && init.status === 101) {
        super(null, { status: 200, headers: init.headers });
        this.statusCode101 = 101;
        this.webSocket = init.webSocket;
      } else {
        super(body, init);
      }
    }
  };
  try {
    h.container.state.onExecWs = (_req, st) => {
      containerWs = createMockWebSocket();
      return {
        status: 101,
        webSocket: containerWs,
        headers: new Headers({ "x-nacho-sandbox-generation": st.generation }),
      };
    };
    const wsResp = await h.doInstance.fetch(new Request("https://sandbox.internal/exec/ws", {
      method: "GET",
      headers: {
        upgrade: "websocket",
        "x-nacho-session-id": "sess-1",
        "x-nacho-expected-generation": gen,
      },
    }));
    assert.equal(wsResp.statusCode101, 101);

    let releaseTimeout;
    const origSetTimeout = h.container.setInactivityTimeout.bind(h.container);
    let renewCalls = 0;
    h.container.setInactivityTimeout = async (ms) => {
      renewCalls += 1;
      await new Promise((resolve) => {
        releaseTimeout = resolve;
      });
      return await origSetTimeout(ms);
    };

    containerWs.emitClose(1000, "done");
    assert.equal(renewCalls, 1);

    let flushed = false;
    const flushPromise = h.flushPending().then(() => {
      flushed = true;
    });
    await Promise.resolve();
    assert.equal(flushed, false);

    releaseTimeout();
    await flushPromise;
    assert.equal(flushed, true);
    assert.equal(h.container.state.lastTimeoutMs, SLEEP_AFTER_MS + PLATFORM_GRACE_MS);
  } finally {
    globalThis.WebSocketPair = origWebSocketPair;
    globalThis.Response = origResponse;
  }
});

test("setInactivityTimeout absence and errors are logged and surfaced in /__sandbox/status", async () => {
  const logged = [];
  const origError = console.error;
  console.error = (...args) => logged.push(args.join(" "));
  try {
    const missingContainer = createFakeContainer();
    missingContainer.setInactivityTimeout = undefined;
    const hMissing = createHarness({ container: missingContainer });
    await hMissing.doInstance.fetch(makeReq("/hydrate", { method: "POST", body: {} }));
    const missingStatus = await (await hMissing.doInstance.fetch(makeReq("/__sandbox/status"))).json();
    assert.equal(missingStatus.inactivity_timeout_supported, false);
    assert.equal(missingStatus.inactivity_timeout_error, "ctx.container.setInactivityTimeout is unavailable");
    assert.ok(missingStatus.detail.includes("inactivity timeout error: ctx.container.setInactivityTimeout is unavailable"));
    assert.ok(logged.some((line) => line.includes("ctx.container.setInactivityTimeout is unavailable")));

    const hErr = createHarness();
    let shouldFail = true;
    const origSet = hErr.container.setInactivityTimeout.bind(hErr.container);
    hErr.container.setInactivityTimeout = async (ms) => {
      if (shouldFail) {
        throw new Error("timeout_rpc_failed");
      }
      return await origSet(ms);
    };
    await hErr.doInstance.fetch(makeReq("/hydrate", { method: "POST", body: {} }));
    const errStatus = await (await hErr.doInstance.fetch(makeReq("/__sandbox/status"))).json();
    assert.equal(errStatus.inactivity_timeout_supported, true);
    assert.equal(errStatus.inactivity_timeout_error, "timeout_rpc_failed");
    assert.ok(errStatus.detail.includes("inactivity timeout error: timeout_rpc_failed"));
    assert.ok(logged.some((line) => line.includes("timeout_rpc_failed")));

    shouldFail = false;
    await hErr.doInstance.fetch(makeReq("/health", { method: "GET" }));
    const okStatus = await (await hErr.doInstance.fetch(makeReq("/__sandbox/status"))).json();
    assert.equal(okStatus.inactivity_timeout_supported, true);
    assert.equal(okStatus.inactivity_timeout_error, null);
    assert.equal(okStatus.detail.includes("inactivity timeout error:"), false);
  } finally {
    console.error = origError;
  }
});

test("container.monitor records unexpected exit and initiated sleep destroy in last_exit and workspace_lost_unexpectedly", async () => {
  const logged = [];
  const origError = console.error;
  console.error = (...args) => logged.push(args.join(" "));
  try {
    const h = createHarness();
    await h.doInstance.fetch(makeReq("/hydrate", { method: "POST", body: {} }));
    const beforeStatus = await (await h.doInstance.fetch(makeReq("/__sandbox/status"))).json();
    assert.equal(beforeStatus.last_exit, null);

    h.container.state.simulateExit(137, "Container exited with unexpected exit code: 137");
    await new Promise((resolve) => setTimeout(resolve, 10));

    const afterExitStatus = await (await h.doInstance.fetch(makeReq("/__sandbox/status"))).json();
    assert.equal(afterExitStatus.last_exit.code, 137);
    assert.equal(afterExitStatus.last_exit.initiated_by, null);
    assert.ok(afterExitStatus.last_exit.error.includes("137"));
    assert.ok(typeof afterExitStatus.last_exit.at_ms === "number");
    assert.ok(logged.some((line) => line.includes("container exited unexpectedly")));

    const lostResp = await h.doInstance.fetch(makeReq("/exec", { method: "POST", body: { command: "true" } }));
    assert.equal(lostResp.status, 503);
    const lostBody = await lostResp.json();
    assert.equal(lostBody.code, "workspace_lost_unexpectedly");
    assert.ok(lostBody.error.includes("last_exit:"));
    assert.ok(lostBody.error.includes("code=137"));
    assert.ok(lostBody.error.includes("initiated_by=unexpected"));

    const restarted = createHarness({
      sql: h.sqlStorage,
      kv: h.kvMap,
      r2: h.bucket,
      container: h.container,
    });
    await restarted.waitReady();
    const restartedStatus = await (await restarted.doInstance.fetch(makeReq("/__sandbox/status"))).json();
    assert.equal(restartedStatus.last_exit.code, 137);
    assert.equal(restartedStatus.last_exit.initiated_by, null);

    const hSleep = createHarness();
    await hSleep.doInstance.fetch(makeReq("/hydrate", { method: "POST", body: {} }));
    const sleepResp = await hSleep.doInstance.fetch(makeReq("/__sandbox/sleep", { method: "POST", body: {} }));
    assert.equal(sleepResp.status, 200);
    await new Promise((resolve) => setTimeout(resolve, 10));
    const sleepStatus = await (await hSleep.doInstance.fetch(makeReq("/__sandbox/status"))).json();
    assert.equal(sleepStatus.last_exit.code, 0);
    assert.equal(sleepStatus.last_exit.error, null);
    assert.equal(sleepStatus.last_exit.initiated_by, "sleep");
    assert.equal(sleepStatus.last_exit.generation, "boot-gen-1");

    const noMonContainer = createFakeContainer();
    noMonContainer.monitor = undefined;
    const hNoMon = createHarness({ container: noMonContainer });
    await hNoMon.doInstance.fetch(makeReq("/hydrate", { method: "POST", body: {} }));
    await hNoMon.doInstance.fetch(makeReq("/__sandbox/sleep", { method: "POST", body: {} }));
    const noMonStatus = await (await hNoMon.doInstance.fetch(makeReq("/__sandbox/status"))).json();
    assert.equal(noMonStatus.last_exit, null);
  } finally {
    console.error = origError;
  }
});

test("delayed old monitor settling after restart does not suppress new monitor, overwrite newer exit, or leak into unrelated loss error", async () => {
  const logged = [];
  const origError = console.error;
  console.error = (...args) => logged.push(args.join(" "));
  try {
    const h = createHarness();
    let resolveOldMonitor = null;
    const origDestroy = h.container.destroy.bind(h.container);
    let deferFirstDestroy = true;
    h.container.destroy = async () => {
      if (deferFirstDestroy) {
        deferFirstDestroy = false;
        resolveOldMonitor = h.container.state.resolveMonitor;
        h.container.state.destroyCount += 1;
        h.container.state.running = false;
        h.container.state.generation = null;
        h.container.state.workspaceId = null;
        h.container.state.hydrated = false;
        h.container.state.monitorPromise = null;
        h.container.state.resolveMonitor = null;
        h.container.state.rejectMonitor = null;
        return;
      }
      return await origDestroy();
    };

    await h.doInstance.fetch(makeReq("/hydrate", { method: "POST", body: {} }));
    const genA = h.container.state.generation;
    assert.equal(genA, "boot-gen-1");
    const sleepResp = await h.doInstance.fetch(makeReq("/__sandbox/sleep", { method: "POST", body: {} }));
    assert.equal(sleepResp.status, 200);
    assert.ok(typeof resolveOldMonitor === "function");

    const wakeResp = await h.doInstance.fetch(makeReq("/health", { method: "GET" }));
    assert.equal(wakeResp.status, 200);
    const genB = (await wakeResp.json()).generation;
    assert.equal(genB, "boot-gen-2");

    resolveOldMonitor();
    await new Promise((resolve) => setTimeout(resolve, 10));
    const afterLateOld = await (await h.doInstance.fetch(makeReq("/__sandbox/status"))).json();
    assert.equal(afterLateOld.last_exit.generation, genA);
    assert.equal(afterLateOld.last_exit.initiated_by, "sleep");

    h.container.state.running = false;
    h.container.state.generation = null;
    const lostBeforeBMon = await h.doInstance.fetch(makeReq("/exec", { method: "POST", body: { command: "true" } }));
    assert.equal(lostBeforeBMon.status, 503);
    const lostBeforeBody = await lostBeforeBMon.json();
    assert.equal(lostBeforeBody.code, "workspace_lost_unexpectedly");
    assert.equal(lostBeforeBody.error.includes("last_exit:"), false);

    h.container.state.simulateExit(137, "Container exited with unexpected exit code: 137");
    await new Promise((resolve) => setTimeout(resolve, 10));
    const afterBExit = await (await h.doInstance.fetch(makeReq("/__sandbox/status"))).json();
    assert.equal(afterBExit.last_exit.generation, genB);
    assert.equal(afterBExit.last_exit.code, 137);
    assert.equal(afterBExit.last_exit.initiated_by, null);

    const lostAfterBMon = await h.doInstance.fetch(makeReq("/exec", { method: "POST", body: { command: "true" } }));
    assert.equal(lostAfterBMon.status, 503);
    const lostAfterBody = await lostAfterBMon.json();
    assert.equal(lostAfterBody.code, "workspace_lost_unexpectedly");
    assert.ok(lostAfterBody.error.includes(`generation=${genB}`));
    assert.ok(lostAfterBody.error.includes("code=137"));
    assert.ok(lostAfterBody.error.includes("initiated_by=unexpected"));

    // Also verify an old monitor settling *after* a newer boot's exit does not overwrite it.
    const h2 = createHarness();
    let resolveOld2 = null;
    const origDestroy2 = h2.container.destroy.bind(h2.container);
    let deferFirst2 = true;
    h2.container.destroy = async () => {
      if (deferFirst2) {
        deferFirst2 = false;
        resolveOld2 = h2.container.state.resolveMonitor;
        h2.container.state.destroyCount += 1;
        h2.container.state.running = false;
        h2.container.state.generation = null;
        h2.container.state.workspaceId = null;
        h2.container.state.hydrated = false;
        h2.container.state.monitorPromise = null;
        h2.container.state.resolveMonitor = null;
        h2.container.state.rejectMonitor = null;
        return;
      }
      return await origDestroy2();
    };
    await h2.doInstance.fetch(makeReq("/hydrate", { method: "POST", body: {} }));
    await h2.doInstance.fetch(makeReq("/__sandbox/sleep", { method: "POST", body: {} }));
    const wake2 = await h2.doInstance.fetch(makeReq("/health", { method: "GET" }));
    const genB2 = (await wake2.json()).generation;
    h2.container.state.simulateExit(143, "SIGTERM");
    await new Promise((resolve) => setTimeout(resolve, 10));
    resolveOld2();
    await new Promise((resolve) => setTimeout(resolve, 10));
    const afterBoth = await (await h2.doInstance.fetch(makeReq("/__sandbox/status"))).json();
    assert.equal(afterBoth.last_exit.generation, genB2);
    assert.equal(afterBoth.last_exit.code, 143);
    assert.equal(afterBoth.last_exit.initiated_by, null);
  } finally {
    console.error = origError;
  }
});

test("DO restart attached to a replaced running container does not attribute its exit to saved generation", async () => {
  const h = createHarness();
  await h.doInstance.fetch(makeReq("/hydrate", { method: "POST", body: {} }));
  assert.equal(h.container.state.generation, "boot-gen-1");

  h.container.state.generation = "boot-gen-replaced";
  h.container.state.monitorPromise = new Promise((resolve, reject) => {
    h.container.state.resolveMonitor = resolve;
    h.container.state.rejectMonitor = reject;
  });
  h.container.state.monitorPromise.catch(() => {});
  let monitorAttached = false;
  const origMonitor = h.container.monitor.bind(h.container);
  h.container.monitor = () => {
    monitorAttached = true;
    return origMonitor();
  };
  const restarted = h.restart();
  await restarted.waitReady();
  assert.equal(monitorAttached, false);

  h.container.state.simulateExit(137, "OOM");
  await new Promise((resolve) => setTimeout(resolve, 10));

  const status = await (await restarted.doInstance.fetch(makeReq("/__sandbox/status"))).json();
  assert.equal(status.last_exit, null);

  const lost = await restarted.doInstance.fetch(makeReq("/exec", { method: "POST", body: { command: "true" } }));
  assert.equal(lost.status, 503);
  const lostBody = await lost.json();
  assert.equal(lostBody.code, "workspace_lost_unexpectedly");
  assert.equal(lostBody.error.includes("last_exit:"), false);
});

test("startAndWaitReady stops waiting when monitor rejects with capacity error and retries well under READY_TIMEOUT_MS", async () => {
  const logged = [];
  const origError = console.error;
  console.error = (...args) => logged.push(args.join(" "));
  try {
    const h = createHarness();
    const origStart = h.container.start.bind(h.container);
    let attempt = 0;
    h.container.start = async (opts) => {
      attempt += 1;
      await origStart(opts);
      if (attempt === 1) {
        h.container.state.healthStatus = 503;
        setTimeout(() => {
          h.container.state.simulateExit(
            null,
            "There is no container instance that can be provided to this Durable Object, try again later",
          );
        }, 20);
      } else {
        h.container.state.healthStatus = 200;
      }
    };

    const startedAt = Date.now();
    const resp = await h.doInstance.fetch(makeReq("/exec", { method: "POST", body: { command: "echo ok" } }));
    const elapsedMs = Date.now() - startedAt;

    assert.equal(resp.status, 200);
    assert.equal(h.container.state.startCount, 2);
    assert.equal(h.container.state.destroyCount, 1);
    assert.equal(h.container.running, true);
    assert.ok(elapsedMs >= 450, `expected retry backoff before attempt 2, got elapsedMs=${elapsedMs}`);
    assert.ok(
      elapsedMs < 5_000 && elapsedMs < READY_TIMEOUT_MS,
      `expected retry well under READY_TIMEOUT_MS (${READY_TIMEOUT_MS}ms), got elapsedMs=${elapsedMs}`,
    );

    const status = await (await h.doInstance.fetch(makeReq("/__sandbox/status"))).json();
    assert.match(status.last_exit.error, /no container instance that can be provided/i);
    assert.equal(status.last_exit.generation, null);
  } finally {
    console.error = origError;
  }
});

test("clear destroys directly through open exec WS without /reset, drains inFlight, and does not re-arm alarm", async () => {
  const origWebSocketPair = globalThis.WebSocketPair;
  const origResponse = globalThis.Response;
  let containerWs = null;
  let hostWs = null;
  globalThis.WebSocketPair = class {
    constructor() {
      this[0] = createMockWebSocket();
      this[1] = createMockWebSocket();
      hostWs = this[1];
    }
  };
  globalThis.Response = class extends origResponse {
    constructor(body, init) {
      if (init && init.status === 101) {
        super(null, { status: 200, headers: init.headers });
        this.statusCode101 = 101;
        this.webSocket = init.webSocket;
      } else {
        super(body, init);
      }
    }
  };
  try {
    const h = createHarness();
    await h.doInstance.fetch(makeReq("/hydrate", { method: "POST", body: {} }));
    const resetsBefore = h.container.state.resetCount;
    h.container.state.onExecWs = (_req, st) => {
      containerWs = createMockWebSocket();
      return {
        status: 101,
        webSocket: containerWs,
        headers: new Headers({ "x-nacho-sandbox-generation": st.generation }),
      };
    };
    const origDestroy = h.container.destroy.bind(h.container);
    h.container.destroy = async () => {
      await origDestroy();
      containerWs?.emitClose(1006, "container_destroyed");
    };

    const wsResp = await h.doInstance.fetch(new Request("https://sandbox.internal/exec/ws", {
      method: "GET",
      headers: {
        upgrade: "websocket",
        "x-nacho-session-id": "sess-1",
        "x-nacho-expected-generation": "boot-gen-1",
      },
    }));
    assert.equal(wsResp.statusCode101, 101);
    const duringWs = await (await h.doInstance.fetch(makeReq("/__sandbox/status"))).json();
    assert.equal(duringWs.in_flight, 1);

    const clearResp = await h.doInstance.fetch(makeReq("/__sandbox/clear", { method: "POST", body: {} }));
    assert.equal(clearResp.status, 200);
    assert.equal((await clearResp.json()).state, "sleeping");
    await h.flushPending();
    assert.equal(h.container.running, false);
    assert.equal(h.container.state.resetCount, resetsBefore);
    assert.equal(hostWs.closed, true);
    assert.equal(h.doInstance.inFlight, 0);
    assert.equal(h.getAlarm(), null);

    const afterClear = await (await h.doInstance.fetch(makeReq("/__sandbox/status"))).json();
    assert.equal(afterClear.state, "sleeping");
    assert.equal(afterClear.generation, null);
    assert.equal(afterClear.in_flight, 0);
    assert.equal(afterClear.clear_pending, false);
  } finally {
    globalThis.WebSocketPair = origWebSocketPair;
    globalThis.Response = origResponse;
  }
});

test("connected unread /exec/stream and open /exec/ws settle via maxExecMs ceiling and allow later sleep", async () => {
  const h = createHarness();
  await h.doInstance.fetch(makeReq("/hydrate", { method: "POST", body: {} }));
  h.doInstance.maxExecMs = 40;

  const origGetTcpPort = h.container.getTcpPort.bind(h.container);
  h.container.getTcpPort = () => {
    const port = origGetTcpPort();
    return {
      async fetch(req) {
        if (new URL(req.url).pathname === "/exec/stream") {
          const producedAndDone = new ReadableStream({
            start(controller) {
              controller.enqueue(new TextEncoder().encode("data: {\"type\":\"done\"}\n\n"));
              controller.close();
            },
          });
          return new Response(producedAndDone, {
            status: 200,
            headers: { "content-type": "text/event-stream" },
          });
        }
        return port.fetch(req);
      },
    };
  };

  const unreadResp = await h.doInstance.fetch(makeReq("/exec/stream", {
    method: "POST",
    body: { command: "echo done" },
  }));
  assert.equal(unreadResp.status, 200);
  assert.equal(h.doInstance.inFlight, 1);

  await new Promise((resolve) => setTimeout(resolve, 80));
  await h.flushPending();
  assert.equal(h.doInstance.inFlight, 0);

  const sleepResp = await h.doInstance.fetch(makeReq("/__sandbox/sleep", { method: "POST", body: {} }));
  assert.equal(sleepResp.status, 200);

  await h.doInstance.fetch(makeReq("/hydrate", { method: "POST", body: {} }));
  const origWebSocketPair = globalThis.WebSocketPair;
  const origResponse = globalThis.Response;
  let containerWs = null;
  let hostWs = null;
  globalThis.WebSocketPair = class {
    constructor() {
      this[0] = createMockWebSocket();
      this[1] = createMockWebSocket();
      hostWs = this[1];
    }
  };
  globalThis.Response = class extends origResponse {
    constructor(body, init) {
      if (init && init.status === 101) {
        super(null, { status: 200, headers: init.headers });
        this.statusCode101 = 101;
        this.webSocket = init.webSocket;
      } else {
        super(body, init);
      }
    }
  };
  try {
    h.container.state.onExecWs = (_req, st) => {
      containerWs = createMockWebSocket();
      return {
        status: 101,
        webSocket: containerWs,
        headers: new Headers({ "x-nacho-sandbox-generation": st.generation }),
      };
    };
    const wsResp = await h.doInstance.fetch(new Request("https://sandbox.internal/exec/ws", {
      method: "GET",
      headers: {
        upgrade: "websocket",
        "x-nacho-session-id": "sess-1",
        "x-nacho-expected-generation": h.container.state.generation,
      },
    }));
    assert.equal(wsResp.statusCode101, 101);
    assert.equal(h.doInstance.inFlight, 1);

    await new Promise((resolve) => setTimeout(resolve, 80));
    await h.flushPending();
    assert.equal(containerWs.closed, true);
    assert.equal(containerWs.closeCode, 1011);
    assert.equal(containerWs.closeReason, "exec_timeout");
    assert.equal(hostWs.closed, true);
    assert.equal(h.doInstance.inFlight, 0);
  } finally {
    globalThis.WebSocketPair = origWebSocketPair;
    globalThis.Response = origResponse;
  }
});

test("request.signal cancels /hydrate body read and fetchHealth default timeout bounds hanging admission", async () => {
  const h = createHarness();
  await h.doInstance.fetch(makeReq("/hydrate", { method: "POST", body: {} }));

  const origGetTcpPort = h.container.getTcpPort.bind(h.container);
  let readerCancelled = false;
  h.container.getTcpPort = () => {
    const port = origGetTcpPort();
    return {
      async fetch(req) {
        if (new URL(req.url).pathname === "/hydrate") {
          const stalledBody = new ReadableStream({
            start(controller) {
              controller.enqueue(new TextEncoder().encode("{\"ok\":"));
            },
            cancel() {
              readerCancelled = true;
            },
          });
          return new Response(stalledBody, {
            status: 200,
            headers: { "content-type": "application/json" },
          });
        }
        return port.fetch(req);
      },
    };
  };

  const clientAbort = new AbortController();
  const hydratePromise = h.doInstance.fetch(new Request("https://sandbox.internal/hydrate", {
    method: "POST",
    headers: { "content-type": "application/json", "x-nacho-session-id": "sess-1" },
    body: "{}",
    signal: clientAbort.signal,
  }));
  await new Promise((resolve) => setTimeout(resolve, 20));
  clientAbort.abort(new Error("client_disconnected"));
  await assert.rejects(hydratePromise, /client_disconnected/);
  assert.equal(readerCancelled, true);
  assert.equal(h.doInstance.inFlight, 0);

  h.doInstance.healthTimeoutMs = 30;
  let healthAborted = false;
  h.container.getTcpPort = () => {
    const port = origGetTcpPort();
    return {
      async fetch(req) {
        if (new URL(req.url).pathname === "/health") {
          await new Promise((_resolve, reject) => {
            req.signal?.addEventListener("abort", () => {
              healthAborted = true;
              reject(req.signal.reason);
            }, { once: true });
          });
        }
        return port.fetch(req);
      },
    };
  };
  const execResp = await h.doInstance.fetch(makeReq("/exec", { method: "POST", body: { command: "true" } }));
  assert.equal(execResp.status, 503);
  assert.equal((await execResp.json()).code, "workspace_health_check_failed");
  assert.equal(healthAborted, true);
  assert.equal(h.doInstance.inFlight, 0);
  assert.equal(h.doInstance.wakePromise, null);
});

test("delayed old /hydrate completion after clear and fresh unhydrated boot does not mark new boot hydrated", async () => {
  const h = createHarness();
  await h.doInstance.fetch(makeReq("/health", { method: "GET" }));
  const gen1 = h.container.state.generation;

  let releaseOldHydrate;
  let oldHydrateEntered;
  const entered = new Promise((resolve) => { oldHydrateEntered = resolve; });
  const origGetTcpPort = h.container.getTcpPort.bind(h.container);
  let intercepted = false;
  h.container.getTcpPort = () => {
    const port = origGetTcpPort();
    return {
      async fetch(req) {
        if (new URL(req.url).pathname === "/hydrate" && !intercepted) {
          intercepted = true;
          oldHydrateEntered();
          await new Promise((resolve) => { releaseOldHydrate = resolve; });
          return Response.json({ ok: true, generation: gen1, workspace_id: "ws-old" });
        }
        return port.fetch(req);
      },
    };
  };

  const oldHydratePromise = h.doInstance.fetch(makeReq("/hydrate", { method: "POST", body: {} }));
  await entered;

  const clearResp = await h.doInstance.fetch(makeReq("/__sandbox/clear", { method: "POST", body: {} }));
  assert.equal(clearResp.status, 200);

  const boot2Resp = await h.doInstance.fetch(makeReq("/health", { method: "GET" }));
  assert.equal(boot2Resp.status, 200);
  const gen2 = h.container.state.generation;
  assert.notEqual(gen2, gen1);

  releaseOldHydrate();
  await oldHydratePromise;

  const statusAfter = await (await h.doInstance.fetch(makeReq("/__sandbox/status"))).json();
  assert.equal(statusAfter.generation, gen2);
  assert.equal(statusAfter.hydrated, false);
  assert.equal(statusAfter.hydrated_generation, null);
  assert.equal(statusAfter.in_flight, 0);
});

test("startAndWaitReady retries repeating capacity errors with exponential backoff past 3 attempts and succeeds within READY_TIMEOUT_MS", async () => {
  const logged = [];
  const origError = console.error;
  console.error = (...args) => logged.push(args.join(" "));
  try {
    const h = createHarness();
    const origStart = h.container.start.bind(h.container);
    const capacityUntil = Date.now() + 5_000;
    const attemptTimes = [];
    h.container.start = async (opts) => {
      attemptTimes.push(Date.now());
      await origStart(opts);
      if (Date.now() < capacityUntil) {
        h.container.state.healthStatus = 503;
        setTimeout(() => {
          h.container.state.simulateExit(
            null,
            "There is no container instance that can be provided to this Durable Object, try again later",
          );
        }, 5);
      } else {
        h.container.state.healthStatus = 200;
      }
    };

    const startedAt = Date.now();
    const resp = await h.doInstance.fetch(makeReq("/exec", { method: "POST", body: { command: "echo ok" } }));
    const elapsedMs = Date.now() - startedAt;

    assert.equal(resp.status, 200);
    assert.ok(h.container.state.startCount >= 4, `expected >=4 attempts across ~5s capacity outage, got ${h.container.state.startCount}`);
    assert.ok(elapsedMs >= 5_000 && elapsedMs < READY_TIMEOUT_MS, `expected recovery in 5s..${READY_TIMEOUT_MS}ms, got ${elapsedMs}ms`);
    assert.equal(h.container.running, true);
    const gap1 = attemptTimes[1] - attemptTimes[0];
    const gap2 = attemptTimes[2] - attemptTimes[1];
    const gap3 = attemptTimes[3] - attemptTimes[2];
    assert.ok(gap1 >= 900 && gap2 >= 1_800 && gap3 >= 3_600, `expected 1s/2s/4s exponential backoff, got ${gap1}/${gap2}/${gap3}ms`);
  } finally {
    console.error = origError;
  }
});

test("startAndWaitReady enforces total capacity deadline on direct container.start rejections and remaining readiness budget", async () => {
  const logged = [];
  const origError = console.error;
  console.error = (...args) => logged.push(args.join(" "));
  try {
    const h = createHarness();
    h.doInstance.readyTimeoutMs = 180;
    h.doInstance.capacityRetryInitialMs = 40;
    const startedAt = Date.now();
    const attemptOffsets = [];
    h.container.start = async () => {
      attemptOffsets.push(Date.now() - startedAt);
      throw new Error("There is no container instance that can be provided to this Durable Object, try again later");
    };

    const resp = await h.doInstance.fetch(makeReq("/exec", { method: "POST", body: { command: "echo nope" } }));
    const elapsedMs = Date.now() - startedAt;

    assert.equal(resp.status, 503);
    assert.equal((await resp.json()).code, "sandbox_start_timeout");
    assert.equal(attemptOffsets.length, 3, `expected attempts at ~0, ~40, ~120ms before 180ms deadline, got ${JSON.stringify(attemptOffsets)}`);
    assert.ok(attemptOffsets.every((t) => t < 180), `no attempt may start at/after deadline: ${JSON.stringify(attemptOffsets)}`);
    assert.ok(elapsedMs < 240, `expected stop before sleeping past deadline, got ${elapsedMs}ms`);
  } finally {
    console.error = origError;
  }
});
