<p align="center">
  <img src="./assets/nacho-logo.png" alt="Nacho" width="136" />
</p>

<h1 align="center">Nacho</h1>

<p align="center">
  <strong>A native AI coding workspace you can reshape while it's running.</strong><br/>
  Swap models, sandboxes, tools, themes, or entire UI panels live — with zero restarts.
</p>

<p align="center">
  <a href="https://getnacho.app">Website</a> ·
  <a href="https://getnacho.app/download/">Download</a> ·
  <a href="https://repo.nachoapp.dev">Plugin Store</a> ·
  <a href="./docs/ARCHITECTURE.md">Architecture</a> ·
  <a href="./docs/PLUGINS.md">Plugins</a> ·
  <a href="./docs/UI_GUIDE.md">UI Guide</a> ·
  <a href="./docs/PLATFORM_PRIMITIVES.md">Primitives</a>
</p>

<p align="center">
  <img src="./docs/screenshots/workspace.png" alt="Nacho workspace" width="100%" />
</p>

---

### Highlights

- **Malleable at runtime** — Every capability (agent loop, providers, sandboxes, accounts, themes, and the Studio UI itself) is a hot-swappable plugin with atomic rollback.
- **Native GPU desktop, Ratatui terminal & browser renderers** — Run the frameless GPUI desktop app, the full-featured `ratatui` TUI, or the browser renderer served by any host (phone-friendly, with side panels as drawers) against the exact same live plugin tree (`service.ui`), with smooth streaming, true-color theming, mouse & keyboard navigation, and zero domain logic in any renderer.
- **Bring any model or runtime** — Switch across Anthropic, OpenRouter, OpenAI, DeepSeek, Google Gemini, and local Ollama from the split model picker, and run threads locally or in isolated Cloudflare Worker sandboxes.
- **Zero-lockout plugin control** — Inspect, disable, re-enable, unload, or hot-load any local `wasm32-wasip2` plugin at runtime with zero special-cased protected modules.

---

### Quick Start

Requires Rust with the `wasm32-wasip2` target (`rustup target add wasm32-wasip2`).

```bash
# Launch the native desktop app (GPUI)
cargo run --manifest-path crates/nacho-gpui/Cargo.toml

# Or launch the terminal UI (Ratatui)
cargo run -p nacho-tui

# Or run headless over stdio (ACP) or HTTP/WebSocket RPC
cargo run -p nacho-host-local -- acp --db ./nacho.sqlite
cargo run -p nacho-host-local -- serve --port 7420 --db ./nacho.sqlite

# The serve command also hosts the browser UI: open http://127.0.0.1:7420/
```

For developers building plugins or diving into the Cordis microkernel, WIT contracts, and platform primitives:

- **[docs/ARCHITECTURE.md](./docs/ARCHITECTURE.md)** — Cordis microkernel, WIT contracts, and Cloudflare Durable Object host
- **[docs/PLUGINS.md](./docs/PLUGINS.md)** — Authoring, compiling, and hot-reloading `wasm32-wasip2` plugins live
- **[docs/UI_GUIDE.md](./docs/UI_GUIDE.md)** — Slots, themes, layouts, keybindings, and `UiNode` primitives
- **[docs/PLATFORM_PRIMITIVES.md](./docs/PLATFORM_PRIMITIVES.md)** — Complete blank-canvas primitive specification

---

### License

MIT © [Ola Hulleberg](./LICENSE)

---

<p align="center">
  <sub>Powered by one shared orange cat braincell.</sub>
</p>
