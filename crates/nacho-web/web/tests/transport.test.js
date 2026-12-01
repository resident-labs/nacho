import { test } from "node:test";
import assert from "node:assert/strict";

import { DirectTransport, RefreshGate, TransportError, isSessionUpdate, reconnectDelay } from "../transport.js";

function fakeClock() {
  let now = 0;
  /** @type {{ at: number, fn: () => void, id: number }[]} */
  let timers = [];
  let nextId = 1;
  return {
    now: () => now,
    setTimer: (fn, ms) => {
      const id = nextId;
      nextId += 1;
      timers.push({ at: now + ms, fn, id });
      return id;
    },
    clearTimer: (id) => {
      timers = timers.filter((timer) => timer.id !== id);
    },
    async advance(ms) {
      const target = now + ms;
      for (;;) {
        timers.sort((a, b) => a.at - b.at);
        const next = timers[0];
        if (!next || next.at > target) break;
        timers.shift();
        now = next.at;
        next.fn();
        await Promise.resolve();
        await Promise.resolve();
      }
      now = target;
    },
    get pendingTimers() {
      return timers.length;
    },
  };
}

test("refresh gate coalesces a burst of events into one fetch", async () => {
  const clock = fakeClock();
  let fetches = 0;
  const gate = new RefreshGate({ fetch: async () => void (fetches += 1), ...clock });
  for (let i = 0; i < 20; i += 1) gate.noteEvent();
  await clock.advance(0);
  assert.equal(fetches, 1);
  await clock.advance(1);
  for (let i = 0; i < 5; i += 1) gate.noteEvent();
  await clock.advance(10);
  assert.equal(fetches, 1);
  await clock.advance(40);
  assert.equal(fetches, 2);
  assert.equal(gate.pending, false);
});

test("refresh gate waits out the burst window while an action is in flight", async () => {
  const clock = fakeClock();
  let fetches = 0;
  const gate = new RefreshGate({ fetch: async () => void (fetches += 1), ...clock });
  gate.beginAction();
  gate.noteEvent();
  await clock.advance(200);
  assert.equal(fetches, 0);
  await clock.advance(150);
  assert.equal(fetches, 1);
});

test("refresh gate skips events already covered by the action snapshot", async () => {
  const clock = fakeClock();
  let fetches = 0;
  const gate = new RefreshGate({ fetch: async () => void (fetches += 1), ...clock });
  gate.beginAction();
  gate.noteEvent();
  await clock.advance(50);
  gate.endAction(clock.now());
  await clock.advance(1000);
  assert.equal(fetches, 0);
  assert.equal(gate.inFlight, 0);
});

test("refresh gate fetches events that arrive after the action snapshot started", async () => {
  const clock = fakeClock();
  let fetches = 0;
  const gate = new RefreshGate({ fetch: async () => void (fetches += 1), ...clock });
  gate.beginAction();
  await clock.advance(50);
  const started = clock.now();
  await clock.advance(5);
  gate.noteEvent();
  gate.endAction(started);
  await clock.advance(400);
  assert.equal(fetches, 1);
});

test("reconnect backoff steps and session update detection", () => {
  assert.deepEqual([0, 1, 2, 3, 4, 9].map(reconnectDelay), [500, 500, 1000, 2000, 5000, 5000]);
  assert.equal(isSessionUpdate('{"jsonrpc":"2.0","method":"session/update","params":{}}'), true);
  assert.equal(isSessionUpdate('{"jsonrpc":"2.0","method": "session/update"}'), true);
  assert.equal(isSessionUpdate('{"jsonrpc":"2.0","id":1,"result":{}}'), false);
  assert.equal(isSessionUpdate(new ArrayBuffer(4)), false);
});

function memoryStorage(initial = {}) {
  const map = new Map(Object.entries(initial));
  return {
    getItem: (key) => map.get(key) ?? null,
    setItem: (key, value) => void map.set(key, value),
    removeItem: (key) => void map.delete(key),
    map,
  };
}

function jsonResponse(status, body) {
  return {
    ok: status >= 200 && status < 300,
    status,
    json: async () => body,
    text: async () => (typeof body === "string" ? body : JSON.stringify(body)),
  };
}

test("direct transport sends the bearer token and maps 401 to the auth prompt", async () => {
  /** @type {{ url: string, init: any }[]} */
  const calls = [];
  const storage = memoryStorage({ "nacho.token": "secret" });
  let status = 200;
  const transport = new DirectTransport({
    base: new URL("http://host:7420/"),
    storage,
    fetchImpl: /** @type {any} */ (async (url, init) => {
      calls.push({ url: String(url), init });
      return jsonResponse(status, status === 200 ? { root: null } : "unauthorized");
    }),
    WebSocketImpl: /** @type {any} */ (class {}),
  });
  assert.deepEqual(await transport.fetchSnapshot(), { root: null });
  assert.equal(calls[0].url, "http://host:7420/ui");
  assert.equal(calls[0].init.headers.authorization, "Bearer secret");
  assert.equal(transport.authState(), "ready");

  await transport.dispatchAction({ surface_id: "s", plugin_id: "p", service: "svc", action_id: "a", payload: { x: 1 } });
  assert.equal(calls[1].url, "http://host:7420/ui/action");
  assert.equal(calls[1].init.method, "POST");
  assert.deepEqual(JSON.parse(calls[1].init.body), { surface_id: "s", plugin_id: "p", service: "svc", action_id: "a", payload: { x: 1 } });

  status = 401;
  await assert.rejects(transport.fetchSnapshot(), (error) => error instanceof TransportError && error.status === 401);
  assert.equal(transport.authState(), "unauthenticated");

  status = 500;
  await transport.signOut();
  assert.equal(storage.map.has("nacho.token"), false);
  assert.equal(transport.assetUrl("/assets/nacho-logo.png"), "http://host:7420/web/assets/nacho-logo.png");
});

test("direct transport surfaces host error text", async () => {
  const transport = new DirectTransport({
    base: new URL("http://host/"),
    storage: memoryStorage(),
    fetchImpl: /** @type {any} */ (async () => jsonResponse(503, "  plugin crashed \n")),
    WebSocketImpl: /** @type {any} */ (class {}),
  });
  await assert.rejects(transport.fetchSnapshot(), (error) => error instanceof TransportError && error.message === "plugin crashed" && error.status === 503);
});

test("direct transport fetchFile and uploadFile send auth and file headers", async () => {
  /** @type {{ url: string, init: any }[]} */
  const calls = [];
  const storage = memoryStorage({ "nacho.token": "tok123" });
  const uploadedRef = { id: "att_abc", name: "hello world.md", mime_type: "text/markdown", size_bytes: 5 };
  let nextStatus = 200;
  const transport = new DirectTransport({
    base: new URL("http://host:7420/"),
    storage,
    fetchImpl: /** @type {any} */ (async (url, init) => {
      calls.push({ url: String(url), init });
      if (nextStatus === 401) return jsonResponse(401, "unauthorized");
      if (init?.method === "POST") return jsonResponse(nextStatus, uploadedRef);
      return new Response("hello", { status: nextStatus });
    }),
    WebSocketImpl: /** @type {any} */ (class {}),
  });

  const fetched = await transport.fetchFile("/files/att_abc", { headers: { Range: "bytes=0-3" } });
  assert.equal(fetched.status, 200);
  assert.equal(calls[0].url, "http://host:7420/files/att_abc");
  assert.equal(calls[0].init.headers.get("authorization"), "Bearer tok123");
  assert.equal(calls[0].init.headers.get("range"), "bytes=0-3");

  const file = new File(["hello"], "hello world.md", { type: "" });
  const ref = await transport.uploadFile(file, "scope_1");
  assert.deepEqual(ref, uploadedRef);
  assert.equal(calls[1].url, "http://host:7420/files");
  assert.equal(calls[1].init.method, "POST");
  assert.equal(calls[1].init.headers.authorization, "Bearer tok123");
  assert.equal(calls[1].init.headers["x-file-name"], "hello%20world.md");
  assert.equal(calls[1].init.headers["x-scope-id"], "scope_1");
  assert.equal(calls[1].init.headers["content-type"], "application/octet-stream");
  assert.equal(calls[1].init.body, file);

  nextStatus = 401;
  await assert.rejects(transport.fetchFile("/files/att_abc"), (error) => error instanceof TransportError && error.status === 401);
  assert.equal(transport.authState(), "unauthenticated");
});

test("direct transport fetchFile rejects schemes and protocol-relative URLs without leaking auth", async () => {
  let called = 0;
  const transport = new DirectTransport({
    base: new URL("http://host:7420/"),
    storage: memoryStorage({ "nacho.token": "secret" }),
    fetchImpl: /** @type {any} */ (async () => {
      called += 1;
      return new Response("nope", { status: 200 });
    }),
    WebSocketImpl: /** @type {any} */ (class {}),
  });
  await assert.rejects(
    transport.fetchFile("https://evil.example/x"),
    (error) => error instanceof TransportError && error.status === 400,
  );
  await assert.rejects(
    transport.fetchFile("//evil.example/x"),
    (error) => error instanceof TransportError && error.status === 400,
  );
  assert.equal(called, 0);
});
