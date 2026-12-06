import { createHash } from "node:crypto";

export const MAX_WORKSPACE_ARCHIVE_BYTES = 256 * 1024 * 1024;
export const MAX_WORKSPACE_META_BYTES = 16 * 1024 * 1024;
export const CARGO_CACHE_KEY = "cache/cargo.tar.zst";

export class LifecycleError extends Error {
  constructor(status, code, message) {
    super(message);
    this.status = status;
    this.code = code;
  }
}

export function sha256Hex(text) {
  return createHash("sha256").update(String(text)).digest("hex");
}

export function sha256BytesHex(bytes) {
  return createHash("sha256").update(bytes).digest("hex");
}

export function isValidSha256Hex(raw) {
  return typeof raw === "string" && /^[0-9a-f]{64}$/.test(raw);
}

export function sanitizeKeyPart(raw) {
  return String(raw || "")
    .trim()
    .replace(/[^a-zA-Z0-9._-]/g, "_")
    .slice(0, 128);
}

function randomId() {
  return typeof crypto !== "undefined" && typeof crypto.randomUUID === "function"
    ? crypto.randomUUID()
    : `${Date.now()}-${Math.random().toString(16).slice(2)}`;
}

export function newWorkspaceKey(sessionId) {
  return `sessions/${sha256Hex(sessionId)}/workspace-${randomId()}.tar.zst`;
}

export function newMetaKey(sessionId) {
  return `sessions/${sha256Hex(sessionId)}/meta-${randomId()}.json`;
}

export function persistKey(sessionId) {
  const clean = sanitizeKeyPart(sessionId);
  return clean ? `sessions/${clean}/persist.tar.zst` : null;
}

export async function restoreScopeBestEffort(bucket, port, key, scope) {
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
      new Request(`http://sandbox.internal/storage/import?scope=${scope}`, init),
    );
    return resp.ok;
  } catch (_) {
    return false;
  }
}

export async function snapshotScopeBestEffort(bucket, port, key, scope, onlyIfLarger) {
  if (!bucket || !key) {
    return false;
  }
  try {
    const resp = await port.fetch(
      new Request(`http://sandbox.internal/storage/export?scope=${scope}`),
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
    if (typeof FixedLengthStream === "function") {
      const fls = new FixedLengthStream(len);
      await Promise.all([
        resp.body.pipeTo(fls.writable),
        bucket.put(key, fls.readable, {
          httpMetadata: { contentType: "application/zstd" },
        }),
      ]);
    } else {
      await bucket.put(key, resp.body, {
        httpMetadata: { contentType: "application/zstd" },
      });
    }
    return true;
  } catch (_) {
    return false;
  }
}

export async function streamWorkspaceExportToR2(bucket, exportResp, newKey) {
  const len = Number(exportResp.headers.get("content-length") || "0");
  const headerSha = exportResp.headers.get("x-archive-sha256") || "";
  if (
    !Number.isFinite(len) ||
    len <= 0 ||
    len > MAX_WORKSPACE_ARCHIVE_BYTES ||
    !isValidSha256Hex(headerSha)
  ) {
    try {
      await exportResp.body.cancel();
    } catch (_) {}
    throw new LifecycleError(
      len > MAX_WORKSPACE_ARCHIVE_BYTES ? 413 : 502,
      len > MAX_WORKSPACE_ARCHIVE_BYTES ? "workspace_too_large" : "sleep_snapshot_failed",
      "invalid workspace export metadata or size cap exceeded",
    );
  }
  const hasher = createHash("sha256");
  let streamedBytes = 0;
  const meter = new TransformStream({
    transform(chunk, controller) {
      const bytes = chunk instanceof Uint8Array ? chunk : new Uint8Array(chunk);
      streamedBytes += bytes.byteLength;
      if (streamedBytes > MAX_WORKSPACE_ARCHIVE_BYTES) {
        controller.error(new Error("archive_too_large"));
        return;
      }
      hasher.update(bytes);
      controller.enqueue(bytes);
    },
  });
  const putOpts = { httpMetadata: { contentType: "application/zstd" } };
  try {
    if (typeof FixedLengthStream === "function") {
      const fls = new FixedLengthStream(len);
      await Promise.all([
        exportResp.body.pipeThrough(meter).pipeTo(fls.writable),
        bucket.put(newKey, fls.readable, putOpts),
      ]);
    } else {
      await Promise.all([
        exportResp.body.pipeTo(meter.writable),
        bucket.put(newKey, meter.readable, putOpts),
      ]);
    }
    const actualSha = hasher.digest("hex");
    if (streamedBytes !== len || actualSha !== headerSha) {
      throw new Error("streamed workspace archive digest or length mismatch");
    }
    return { bytes: len, sha256: actualSha };
  } catch (err) {
    try {
      await bucket.delete(newKey);
    } catch (_) {}
    throw new LifecycleError(
      502,
      "sleep_snapshot_failed",
      `R2 snapshot upload failed: ${err?.message || err}`,
    );
  }
}

async function readBoundedStream(readable, maxBytes, expectedLen, overflowStatus, overflowCode, overflowMsg) {
  if (!readable) {
    throw new LifecycleError(overflowStatus, overflowCode, "missing stream body");
  }
  const reader = readable.getReader();
  const chunks = [];
  let total = 0;
  try {
    while (true) {
      const { done, value } = await reader.read();
      if (done) {
        break;
      }
      const u8 = value instanceof Uint8Array ? value : new Uint8Array(value);
      total += u8.byteLength;
      if (total > maxBytes || (expectedLen > 0 && total > expectedLen)) {
        try {
          await reader.cancel();
        } catch (_) {}
        throw new LifecycleError(overflowStatus, overflowCode, overflowMsg);
      }
      chunks.push(u8);
    }
  } finally {
    reader.releaseLock();
  }
  const out = new Uint8Array(total);
  let offset = 0;
  for (const c of chunks) {
    out.set(c, offset);
    offset += c.byteLength;
  }
  return out;
}

export async function exportAndUploadMetaSidecar(bucket, port, metaKey, expectedGen) {
  const url = `http://sandbox.internal/storage/meta?scope=workspace&expected_generation=${encodeURIComponent(expectedGen)}`;
  let resp;
  try {
    resp = await port.fetch(new Request(url));
  } catch (err) {
    throw new LifecycleError(
      502,
      "sleep_snapshot_failed",
      `workspace meta export failed: ${err?.message || err}`,
    );
  }
  if (resp.status === 409) {
    throw new LifecycleError(409, "container_busy", "workspace generation mismatch during meta export");
  }
  if (resp.status === 413) {
    throw new LifecycleError(413, "workspace_too_large", "workspace metadata exceeds size cap");
  }
  if (!resp.ok) {
    throw new LifecycleError(
      502,
      "sleep_snapshot_failed",
      `workspace meta export returned ${resp.status}`,
    );
  }
  const contentLen = Number(resp.headers.get("content-length") || "0");
  if (Number.isFinite(contentLen) && contentLen > MAX_WORKSPACE_META_BYTES) {
    try {
      await resp.body?.cancel();
    } catch (_) {}
    throw new LifecycleError(413, "workspace_too_large", "workspace metadata exceeds size cap");
  }
  const headerSha = resp.headers.get("x-archive-sha256") || "";
  const expectedLen = Number.isFinite(contentLen) && contentLen > 0 ? contentLen : 0;
  const bytes = await readBoundedStream(
    resp.body,
    MAX_WORKSPACE_META_BYTES,
    expectedLen,
    413,
    "workspace_too_large",
    "workspace metadata exceeds size cap",
  );
  if (bytes.byteLength === 0 || (expectedLen > 0 && bytes.byteLength !== expectedLen)) {
    throw new LifecycleError(502, "sleep_snapshot_failed", "workspace metadata sidecar invalid size");
  }
  const actualSha = sha256BytesHex(bytes);
  if (!isValidSha256Hex(headerSha) || actualSha !== headerSha) {
    throw new LifecycleError(502, "sleep_snapshot_failed", "workspace metadata digest mismatch");
  }
  try {
    await bucket.put(metaKey, bytes, {
      httpMetadata: { contentType: "application/json" },
    });
  } catch (err) {
    try {
      await bucket.delete(metaKey);
    } catch (_) {}
    throw new LifecycleError(
      502,
      "sleep_snapshot_failed",
      `R2 meta sidecar upload failed: ${err?.message || err}`,
    );
  }
  return { metaKey, metaSha256: actualSha };
}

export async function streamWorkspaceImportFromR2(bucket, port, row) {
  if (!bucket || !row.snapshot_r2_key || !isValidSha256Hex(row.snapshot_sha256)) {
    throw new LifecycleError(
      503,
      "workspace_restore_failed",
      "workspace snapshot metadata or R2 bucket is missing",
    );
  }
  let obj;
  try {
    obj = await bucket.get(row.snapshot_r2_key);
  } catch (err) {
    throw new LifecycleError(
      503,
      "workspace_restore_failed",
      `R2 get failed: ${err?.message || err}`,
    );
  }
  if (!obj || !obj.body) {
    throw new LifecycleError(
      503,
      "workspace_restore_failed",
      "workspace snapshot object missing in R2",
    );
  }
  const objSize = Number(obj.size || 0);
  if (objSize > MAX_WORKSPACE_ARCHIVE_BYTES) {
    try {
      await obj.body.cancel();
    } catch (_) {}
    throw new LifecycleError(
      503,
      "workspace_restore_failed",
      "workspace snapshot exceeds size cap",
    );
  }
  const hasher = createHash("sha256");
  let streamedBytes = 0;
  const verifier = new TransformStream({
    transform(chunk, controller) {
      const bytes = chunk instanceof Uint8Array ? chunk : new Uint8Array(chunk);
      streamedBytes += bytes.byteLength;
      if (streamedBytes > MAX_WORKSPACE_ARCHIVE_BYTES) {
        controller.error(new Error("archive_too_large"));
        return;
      }
      hasher.update(bytes);
      controller.enqueue(bytes);
    },
  });
  const pipePromise = obj.body.pipeTo(verifier.writable);
  const headers = { "content-type": "application/zstd" };
  if (Number.isFinite(objSize) && objSize > 0) {
    headers["content-length"] = String(objSize);
  }
  let resp;
  try {
    const [fetchResp] = await Promise.all([
      port.fetch(
        new Request("http://sandbox.internal/storage/import?scope=workspace", {
          method: "POST",
          headers,
          body: verifier.readable,
          duplex: "half",
        }),
      ),
      pipePromise,
    ]);
    resp = fetchResp;
  } catch (err) {
    throw new LifecycleError(
      503,
      "workspace_restore_failed",
      `workspace import failed: ${err?.message || err}`,
    );
  }
  if (!resp.ok) {
    const detail = await resp.text().catch(() => "");
    throw new LifecycleError(
      503,
      "workspace_restore_failed",
      `sandboxd workspace import returned ${resp.status}: ${detail}`,
    );
  }
  const actualSha = hasher.digest("hex");
  if (actualSha !== row.snapshot_sha256) {
    throw new LifecycleError(
      503,
      "workspace_restore_failed",
      "workspace snapshot SHA-256 mismatch",
    );
  }
  if (row.snapshot_bytes > 0 && streamedBytes !== row.snapshot_bytes) {
    throw new LifecycleError(
      503,
      "workspace_restore_failed",
      "workspace snapshot byte length mismatch",
    );
  }
}

export async function downloadAndRestoreMetaSidecar(bucket, port, row) {
  if (!bucket || !row.meta_r2_key || !isValidSha256Hex(row.meta_sha256)) {
    throw new LifecycleError(
      503,
      "workspace_restore_failed",
      "workspace metadata sidecar reference missing",
    );
  }
  let obj;
  try {
    obj = await bucket.get(row.meta_r2_key);
  } catch (err) {
    throw new LifecycleError(
      503,
      "workspace_restore_failed",
      `R2 meta sidecar get failed: ${err?.message || err}`,
    );
  }
  if (!obj) {
    throw new LifecycleError(
      503,
      "workspace_restore_failed",
      "workspace metadata sidecar missing in R2",
    );
  }
  const objSize = Number(obj.size || 0);
  if (objSize <= 0 || objSize > MAX_WORKSPACE_META_BYTES) {
    try {
      await obj.body?.cancel();
    } catch (_) {}
    throw new LifecycleError(
      503,
      "workspace_restore_failed",
      "workspace metadata sidecar exceeds size cap",
    );
  }
  const bytes = await readBoundedStream(
    obj.body,
    MAX_WORKSPACE_META_BYTES,
    objSize,
    503,
    "workspace_restore_failed",
    "workspace metadata sidecar exceeds size cap",
  );
  if (bytes.byteLength !== objSize) {
    throw new LifecycleError(
      503,
      "workspace_restore_failed",
      "workspace metadata sidecar length mismatch",
    );
  }
  const actualSha = sha256BytesHex(bytes);
  if (actualSha !== row.meta_sha256) {
    throw new LifecycleError(
      503,
      "workspace_restore_failed",
      "workspace metadata sidecar SHA-256 mismatch",
    );
  }
  let parsedMeta;
  try {
    parsedMeta = JSON.parse(new TextDecoder().decode(bytes));
  } catch (err) {
    throw new LifecycleError(
      503,
      "workspace_restore_failed",
      `workspace metadata sidecar invalid JSON: ${err?.message || err}`,
    );
  }
  if (!parsedMeta || typeof parsedMeta.hydrated !== "boolean") {
    throw new LifecycleError(
      503,
      "workspace_restore_failed",
      "workspace metadata sidecar missing boolean hydrated field",
    );
  }
  const resp = await port.fetch(
    new Request("http://sandbox.internal/storage/meta?scope=workspace", {
      method: "POST",
      headers: {
        "content-type": "application/json",
        "content-length": String(bytes.byteLength),
      },
      body: bytes,
    }),
  );
  if (!resp.ok) {
    const detail = await resp.text().catch(() => "");
    throw new LifecycleError(
      503,
      "workspace_restore_failed",
      `sandboxd meta import returned ${resp.status}: ${detail}`,
    );
  }
  try {
    await resp.body?.cancel();
  } catch (_) {}
  return { hydrated: parsedMeta.hydrated };
}

export async function markSandboxRestoredEmpty(port) {
  const resp = await port.fetch(
    new Request("http://sandbox.internal/storage/import?scope=workspace&empty=1", {
      method: "POST",
    }),
  );
  if (!resp.ok) {
    throw new LifecycleError(
      503,
      "workspace_restore_failed",
      `failed to mark empty workspace restored (${resp.status})`,
    );
  }
}

export async function abortSandboxExport(port) {
  let resp;
  try {
    resp = await port.fetch(
      new Request("http://sandbox.internal/storage/export/abort", {
        method: "POST",
      }),
    );
  } catch (err) {
    throw new LifecycleError(
      502,
      "export_abort_failed",
      `sandboxd export abort request failed: ${err?.message || err}`,
    );
  }
  if (!resp.ok) {
    throw new LifecycleError(
      502,
      "export_abort_failed",
      `sandboxd export abort returned ${resp.status}`,
    );
  }
}
