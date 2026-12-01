# Nacho Core Rules (Strict)

These rules are mandatory for all humans and coding agents working in this repository. They are mechanically enforced by `crates/nacho-kernel/tests/core_architecture_guardrails.rs` (run on every `cargo test --workspace`), `clippy.toml`, and `.github/workflows/ci.yml`.

## 1. Core (`crates/`) Is Primitives Only

- `crates/` may ONLY contain these 8 crates:
  - `nacho-wit` — canonical WIT plugin interface definitions
  - `nacho-contracts` — generic zero-logic JSON contracts & UI primitives
  - `nacho-kernel` — pure Cordis microkernel (scopes, LIFO disposables, reactive DI, event bus, plugin lifecycle)
  - `nacho-sdk` — Rust plugin author SDK
  - `nacho-host-local` — generic host primitives (`storage`, `http`, `exec`, `env`, `fs_local`, `git_local`, `shell_local`, `kernel_control`) and unified RPC/WS + HTTP/SSE server
  - `nacho-gpui` — pure primitive GPU renderer with zero domain/vendor logic
  - `nacho-tui` — pure primitive Ratatui terminal renderer with zero domain/vendor logic
  - `nacho-web` — pure primitive browser renderer (plain JS/CSS embedded as static assets) with zero domain/vendor logic
- **Never add vendor, cloud, host, provider, catalog, or feature crates under `crates/`.**
  - Every concrete integration — remote runtimes, model providers, external metadata/directory catalogs, accounts, or tools — MUST be its own standalone plugin under `plugins/<category>-<name>/` behind a generic `nacho-contracts` service interface (with any target-specific worker/daemon code nested inside that plugin directory).
  - Never add marketplaces, example plugins, placeholder plugins, or demo subcommands.
- **Zero vendor/cloud/provider/external-service leakage in core crates:**
  - `crates/nacho-wit`, `crates/nacho-contracts`, `crates/nacho-kernel`, `crates/nacho-sdk`, `crates/nacho-gpui`, `crates/nacho-tui`, `crates/nacho-web`, and `crates/nacho-host-local/src/capabilities/` MUST NOT reference cloud/host vendors, marketplaces, external catalog services, or provider-specific probing.
  - Build generic primitives in the host (`service.http`, `service.shell_local` with `stdin`, `service.storage`, unified `/sessions/{id}/...` HTTP+SSE wire protocol) so plugins compose them without modifying the harness.
- **`nacho-kernel` and `nacho-contracts` dependency isolation:**
  - Neither crate may depend on any `plugins/*` crate, HTTP client, SQLite, Axum, Wasmtime, GPUI, or `worker`.

## 2. Zero Protected or Special-Cased Plugins

- Every plugin registered in the kernel is equal.
- Never introduce `PROTECTED_PLUGINS`, `is_protected`, or lockouts preventing users from disabling, enabling, unloading, modifying, or hot-swapping any plugin.
- Every UI panel, registry, runtime, provider, account, catalog, and tool must degrade cleanly if another plugin is disabled or unloaded.

## 3. Registries & UI Plugins Stay Vendor-Agnostic

- Generic registries (`plugins/runtime-registry`, `plugins/providers`, `plugins/accounts`) and UI plugins (`plugins/ui-shell`, `plugins/ui-sidebar`, `plugins/ui-conversation`, `plugins/ui-workbench`) MUST NOT hardcode external third-party service/catalog URLs or branch on specific cloud/runtime vendor IDs.
- Consume optional enrichment or metadata services through generic `nacho-contracts` interfaces and degrade cleanly when no provider of that service is active.
- Render everything dynamically from generic contract metadata.

## 4. Strict Code Hygiene

- **Zero comments** (`//` or `/*`) in `.rs` files. Keep code self-documenting through clear naming and small functions.
- Keep modules focused by concern; split distinct features or subsystems into dedicated modules instead of growing monolith files.
- **Zero Clippy warnings** with `-D warnings` and `clippy.toml` limits:
  - `cognitive_complexity <= 15`
  - `too_many_lines <= 60`
  - `too_many_arguments <= 5`
  - `max_struct_bools <= 2`
  - `unwrap_used`, `expect_used`, `panic`, `todo`, `dbg_macro` denied outside tests
- Always run plugin tests with `--features native` for touched plugins, `crates/nacho-gpui` Clippy + tests when touching GPUI, plus `cargo clippy --workspace --all-targets -- -D warnings` and `cargo test --workspace`.
