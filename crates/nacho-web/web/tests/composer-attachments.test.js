import { test } from "node:test";
import assert from "node:assert/strict";

import { FakeEvent, installFakeDom } from "./fake-dom.js";
import { boot } from "../app.js";
import { fakeTransport, tick } from "./harness.js";
import { MAX_FILE_BYTES, acceptsFile, fileExtensionBadge, formatBytes } from "../render/composer.js";

/**
 * @param {string | null} attachmentScope
 * @param {boolean} [supportsAttachments]
 */
function composerSnapshot(attachmentScope, supportsAttachments = false) {
  return {
    root: {
      type: "composer",
      field_id: "prompt",
      placeholder: "Write a message...",
      service: "service.ui.conversation",
      plugin_id: "nacho.ui.conversation",
      action_id: "send_prompt",
      supports_attachments: supportsAttachments,
      attachment_scope: attachmentScope,
      bottom_left: [],
      bottom_right: [
        {
          type: "action_button",
          id: "send-btn",
          icon: "arrow-up",
          variant: "circle_send",
          service: "service.ui.conversation",
          plugin_id: "nacho.ui.conversation",
          action_id: "send_prompt",
          field_ids: ["prompt"],
        },
      ],
      suggest: [],
    },
  };
}

test("file helpers validate size, format bytes, and extract extension badges", () => {
  assert.equal(acceptsFile({ size: 0 }), false);
  assert.equal(acceptsFile({ size: 1 }), true);
  assert.equal(acceptsFile({ size: MAX_FILE_BYTES }), true);
  assert.equal(acceptsFile({ size: MAX_FILE_BYTES + 1 }), false);
  assert.equal(formatBytes(512), "512 B");
  assert.equal(formatBytes(23_000), "23 KB");
  assert.equal(formatBytes(1_572_864), "1.5 MB");
  assert.equal(fileExtensionBadge("notes.md"), "MD");
  assert.equal(fileExtensionBadge("deck.pptx"), "PPTX");
  assert.equal(fileExtensionBadge("archive.tar.gz"), "GZ");
  assert.equal(fileExtensionBadge("README"), "FILE");
});

test("composer without attachment_scope keeps image-only input and disabled paperclip when unsupported", async () => {
  const { win, doc } = installFakeDom({ width: 1280 });
  const transport = fakeTransport(composerSnapshot(null, false));
  const root = doc.createElement("div");
  doc.body.appendChild(root);
  const app = boot(/** @type {any} */ (transport), { root, window: /** @type {any} */ (win) });
  await tick();
  win.flushFrames();
  const input = root.querySelector(".n-file-input");
  const attachBtn = root.querySelector(".n-attach");
  assert.ok(input);
  assert.ok(attachBtn);
  assert.equal(input.getAttribute("accept"), "image/png,image/jpeg,image/webp,image/gif");
  assert.equal(attachBtn.getAttribute("disabled"), "");
  app.destroy();
});

test("scoped composer uploads any file, shows chip and thumbnail, and submits attachments", async () => {
  const { win, doc } = installFakeDom({ width: 1280 });
  const transport = fakeTransport(composerSnapshot("ses_42", false));
  /** @type {{ name: string, scope: string }[]} */
  const uploads = [];
  /** @type {((ref: any) => void) | null} */
  let finishUpload = null;
  transport.uploadFile = async (file, scopeId) => {
    uploads.push({ name: file.name, scope: scopeId });
    if (file.name === "report.pdf") {
      return await new Promise((resolve) => {
        finishUpload = resolve;
      });
    }
    return { id: "att_img1", name: file.name, mime_type: file.type, size_bytes: file.size };
  };

  const root = doc.createElement("div");
  doc.body.appendChild(root);
  const app = boot(/** @type {any} */ (transport), { root, window: /** @type {any} */ (win) });
  await tick();
  win.flushFrames();

  const input = root.querySelector(".n-file-input");
  const attachBtn = root.querySelector(".n-attach");
  assert.ok(input);
  assert.ok(attachBtn);
  assert.equal(input.getAttribute("accept"), null);
  assert.equal(attachBtn.getAttribute("disabled"), null);

  const pdf = new File(["%PDF-1.7"], "report.pdf", { type: "application/pdf" });
  const png = new File(["pngdata"], "shot.png", { type: "image/png" });
  input.files = [pdf, png];
  input.dispatchEvent(new FakeEvent("change", { bubbles: true }));
  await tick();
  win.flushFrames();

  assert.deepEqual(uploads, [
    { name: "report.pdf", scope: "ses_42" },
    { name: "shot.png", scope: "ses_42" },
  ]);
  assert.ok(root.querySelector(".n-tray-file.is-uploading"));
  assert.ok(root.querySelector(".n-tray-thumb"));

  const area = root.querySelector(".n-composer-input");
  area.value = "check these";
  area.dispatchEvent(new FakeEvent("input", { bubbles: true }));
  area.dispatchEvent(new FakeEvent("keydown", { key: "Enter", shiftKey: false, bubbles: true }));
  await tick();
  assert.equal(transport.actions.length, 0, "should not submit while upload is still pending");

  assert.ok(finishUpload);
  finishUpload({ id: "att_pdf1", name: "report.pdf", mime_type: "application/pdf", size_bytes: 8 });
  await tick();
  win.flushFrames();

  assert.equal(root.querySelector(".n-tray-file.is-uploading"), null);
  assert.equal(root.querySelector(".n-tray-ext")?.textContent, "PDF");

  const sendBtn = root.querySelector(".n-btn-circle-send");
  sendBtn.dispatchEvent(new FakeEvent("click", { bubbles: true }));
  await tick();
  await tick();
  win.flushFrames();

  assert.equal(transport.actions.length, 1);
  assert.deepEqual(transport.actions[0].payload, {
    fields: { prompt: "check these" },
    attachments: [
      { id: "att_pdf1", name: "report.pdf", mime_type: "application/pdf", size_bytes: 8 },
      { id: "att_img1", name: "shot.png", mime_type: "image/png", size_bytes: 7 },
    ],
  });
  assert.equal(root.querySelector(".n-tray"), null);
  app.destroy();
});

test("scoped composer shows error toast and removes chip on upload failure", async () => {
  const { win, doc } = installFakeDom({ width: 1280 });
  const transport = fakeTransport(composerSnapshot("ses_err", false));
  transport.uploadFile = async () => {
    throw new Error("file too large");
  };

  const root = doc.createElement("div");
  doc.body.appendChild(root);
  const app = boot(/** @type {any} */ (transport), { root, window: /** @type {any} */ (win) });
  await tick();
  win.flushFrames();

  const input = root.querySelector(".n-file-input");
  input.files = [new File(["abc"], "bad.bin", { type: "application/octet-stream" })];
  input.dispatchEvent(new FakeEvent("change", { bubbles: true }));
  await tick();
  await tick();
  win.flushFrames();

  assert.equal(root.querySelector(".n-tray"), null);
  assert.ok(app.state.toasts.some((toast) => toast.tone === "danger" && toast.message.includes("file too large")));
  app.destroy();
});
