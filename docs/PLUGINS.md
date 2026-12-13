# Nacho Plugin Authoring Guide

Nacho is built on a **Cordis microkernel** (`nacho-kernel`) where every feature — agent loops, LLM providers, tools, runtimes, UI panels, themes, and self-editing devtools — is an equal, hot-swappable plugin.

Plugins compile to **WASM Components (`wasm32-wasip2`)** against the canonical `nacho:kernel@0.1.0` WIT world and can be loaded, hot-swapped, enabled, disabled, or unloaded **live** with zero restart.

---

## 1. Cordis Mental Model

1. **Spatiotemporal Composability (`EffectScope` + LIFO Disposables)**
   - Every plugin mounts into its own `EffectScope`.
   - Every registration (`provide_service`, `subscribe`, `intercept`) returns a handle owned by that scope.
   - Unloading or hot-swapping automatically unwinds all handles in LIFO order with zero leaks.
2. **Reactive Dependency Injection (`provides` & `requires`)**
   - Declare the service keys your plugin exports (`provides`) and depends on (`requires`).
   - Dependents mount automatically when required services appear and cleanly suspend/remount when a provider reloads.
3. **Zero Protected Plugins**
   - Every plugin is equal. Never assume another optional plugin is active; degrade cleanly if a service call returns `service_not_found`.
4. **Atomic Hot-Swap with Rollback**
   - Calling `plugin_load_file` or `plugin_load_wasm` with an existing plugin's `id` hot-swaps the WASM component live. If the new version's `mount()` fails, the kernel rolls back to the previous version automatically.

---

## 2. Quickstart: Write, Build, and Hot-Load a WASM Plugin

### Fast Iteration Setup (1–2s Rebuilds)
Use `plugin_scaffold` (or create a standalone crate under `~/.local/share/nacho/plugins/<name>`) with a shared target directory so `serde`, `wit-bindgen`, `nacho-sdk`, and `nacho-contracts` compile only once:

```bash
rustup target add wasm32-wasip2
CARGO_TARGET_DIR="$HOME/.local/share/nacho/plugin-target" \
  cargo build --manifest-path "$HOME/.local/share/nacho/plugins/my-plugin/Cargo.toml" \
  --target wasm32-wasip2 --release
```

Then load or hot-reload the resulting `.wasm` live via `plugin_load_file` (local) or `plugin_load_wasm` (remote container / base64).

### Minimal `Cargo.toml`
```toml
[package]
name = "my-nacho-plugin"
version = "0.1.0"
edition = "2024"

[lib]
crate-type = ["cdylib"]

[dependencies]
nacho-contracts = { git = "https://github.com/OlaHulleberg/nacho", package = "nacho-contracts" }
nacho-sdk = { git = "https://github.com/OlaHulleberg/nacho", package = "nacho-sdk" }
serde = { version = "1.0", features = ["derive"] }
serde_json = "1.0"

[profile.release]
opt-level = "s"
debug = 0
```
*(When working inside a local checkout of Nacho, you may also point `nacho-contracts` and `nacho-sdk` at local `path = ".../crates/nacho-contracts"` / `".../crates/nacho-sdk"`.)*

### Minimal `src/lib.rs` (WASM Component)
```rust
use nacho_contracts::services;
use nacho_sdk::{Manifest, NachoPlugin, Payload, PluginCtx, PluginError, export_plugin};
use serde_json::json;

#[derive(Default)]
struct MyPlugin;

impl NachoPlugin for MyPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "community.my-plugin".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec!["service.my_plugin".to_owned()],
            requires: vec![services::STORAGE.to_owned()],
        }
    }

    fn mount(&self, ctx: PluginCtx, _config: Payload) -> Result<(), PluginError> {
        ctx.provide_service("service.my_plugin")?;
        Ok(())
    }

    fn unmount(&self, _ctx: PluginCtx) -> Result<(), PluginError> {
        Ok(())
    }

    fn invoke_service(
        &self,
        _ctx: PluginCtx,
        _service: &str,
        method: &str,
        _input: Payload,
    ) -> Result<Payload, PluginError> {
        match method {
            "ping" => Payload::json(&json!({ "ok": true })),
            other => Err(PluginError::new("unknown_method", format!("unsupported {other}"))),
        }
    }
}

export_plugin!(MyPlugin);
```

---

## 3. WIT Interface (`nacho:kernel@0.1.0`) & `PluginCtx`

Every plugin imports `host` and exports `lifecycle` (generated automatically by `nacho_sdk::export_plugin!`):

| `PluginCtx` method | Purpose |
|---|---|
| `provide_service(service)` | Expose `service` routed to `invoke_service`. |
| `call_service(service, method, payload)` / `call_json(...)` | Call any active kernel or plugin service. |
| `subscribe(topic)` | Subscribe to broadcast events dispatched to `on_event`. |
| `intercept(topic, priority)` | Register a waterfall interceptor dispatched to `on_intercept` (lower priority runs first; return `InterceptOutcome::Pass(payload)` or `InterceptOutcome::Halt(payload)`). |
| `emit(topic, payload)` | Emit a topic event through interceptors and subscribers. |
| `dispose(handle)` | Release a registration handle early. |
| `log(level, message)` | Emit a host log line. |

---

## 4. Core & Standard Service Directory

All service keys are defined in `nacho_contracts::services`:

| Service Key | Key Methods | Purpose |
|---|---|---|
| `service.storage` | `kv_get`, `kv_put`, `kv_delete`, `kv_list`, `log_append`, `log_read` | Persistent SQLite KV store (namespaced) & append-only event logs. |
| `service.timer` | `schedule`, `cancel`, `cancel_owner` | Bounded one-shot wakeups (`50ms..24h`, max `64` per owner) emitting events onto the kernel bus; auto-cancelled when the owning plugin is disabled, unloaded, or hot-swapped. |
| `service.ui` | `register_surface`, `register_provider`, `register_keybindings`, `set_theme_patch`, `set_layout_patch`, `unregister_plugin`, `get_snapshot`, `dispatch_action` | Pure replace window-root UI registry, keyboard shortcuts, themes, and window chrome (`use_system_titlebar`). |
| `service.ui.shell` | `register_slot_provider`, `register_slot_surface`, `register_view`, `register_settings_section`, `register_drawer_tab`, `unregister_plugin`, `list_extensions`, `render_slot`, `get_state` | Optional, replaceable UI Framework plugin (`nacho.ui.shell`) used by bundled & external UI plugins alike. Its `ui_action`s include `select_session { session_id }`, which selects that session, switches to the chat view and emits `ui.updated`; any plugin can send it instead of writing the studio state. `set_view { view }` remembers the view it replaces under the `ui_state` key `previous_view`, and `back` returns to that view if it is still built in or registered, else to `chat`. |
| `service.loop` | `run_turn`, `resume`, `steer`, `compact`, `clear`, `cancel_turn`, `turn_status` | Optional, replaceable Agent Loop Framework plugin (`nacho.durable-loop`). `clear { session_id }` returns `{ session_id, cleared }`: it empties the session's conversation, discards any pending model or tool step, and drops its stream and cancel keys, keeping the turn ID, event log, and queued steers. The next `run_turn` starts a new conversation with a freshly composed system prompt. Discarding a pending step reports `cleared: true` even if the conversation is empty. `clear` answers `session_busy` while a turn is running. At mount, the loop clears stale running flags on local status rows without changing their checkpoints or touching remote status rows. `compact { session_id }` returns `{ session_id, compacted, messages_before, messages_after }`: it keeps the leading system messages and a recent tail of about 16k estimated tokens (4 bytes per token, 8192 per image) without splitting a tool call from its result, summarises the older turns with `service.llm.complete` (retrying once with the oldest half dropped on a context overflow), rebuilds the system message through `agent.system_prompt`, and saves the checkpoint once. It answers `session_busy` when `loop_status` says a turn is running or the checkpoint is `PendingModel` or `PendingExec`, and leaves the checkpoint untouched when the summary fails or is empty. The loop also compacts by itself, before a model step, once the conversation is estimated at 75% of the model's `context_window` (the last response's `usage.prompt_tokens` plus an estimate for the messages added since); a failed attempt is skipped for the rest of the turn and retried on the next turn or resume, and `agent.post_compact` is emitted after automatic compaction too. It never compacts automatically when the window is unknown. `context_window` comes from `service.model_catalog.lookup` through `service.providers.resolve_model` and `RunTurnReq` into the checkpoint. |
| `service.tools` | `list_defs`, `register_tool`, `unregister_plugin`, `invoke`, `set_disabled_builtins`, `hide_plugin_tools`, `show_plugin_tools`, `set_session_tool_mode`, `get_session_tool_mode` | Dynamic LLM agent tool registry. `list_defs` accepts `ListToolsReq { session_id, parent_call_id }` (read-only) to scope built-in tools to the session's eligible compute capabilities without allocating compute. `set_disabled_builtins {names}` takes built-in tools (`run_command`, ...) out of `list_defs` and dispatch so a plugin can register a tool of that name; the default is none. `hide_plugin_tools { plugin_id }` writes a `hidden_plugins/<plugin_id>` marker and `show_plugin_tools { plugin_id }` deletes it (both reject unknown fields); any existing marker hides all of that plugin's tools now and across reloads in both `list_defs` and `invoke` (rejecting with `tool_disabled` unless another plugin registers an enabled tool of the same name), and an unreadable store or malformed marker fails closed. `set_session_tool_mode { session_id, mode }` (`all`, `normal`, `codemode_only`) and `get_session_tool_mode { session_id }` filter per-session `list_defs` (when `{ "session_id" }` is passed) and `invoke` calls (`normal` hides/blocks `code_exec`; `codemode_only` exposes only `code_exec`). Setting a non-empty `parent_call_id` on `ListToolsReq` or `InvokeToolReq` marks a host-minted nested tool call: `codemode_only` applies only when `parent_call_id` is absent/blank, while nested calls see and may invoke the bound session's registered catalog minus `code_exec` (blocking recursive `code_exec` with `nested_code_exec_forbidden`), and `tools.pre_invoke` runs for both model and nested calls. |
| `service.commands` | `register_command`, `unregister_plugin`, `run`, `list` | Slash command registry (`nacho.commands`): `run` finds a command by name and calls its owner's `run_command`; `list {}` returns `{ commands: [{ name, description }] }`, one entry per name (the one `run` picks), sorted by name. |
| `service.kernel_control` | `status`, `load_plugin`, `load_plugin_file`, `reload_plugin`, `schedule_reload_plugin`, `enable_plugin`, `disable_plugin`, `unload_plugin`, `revert_plugin`, `list_persisted` | Live plugin lifecycle & WASM persistence. |
| `service.plugin_repos` | `get_state`, `add_repo`, `remove_repo`, `toggle_repo`, `refresh_repos`, `install_plugin`, `update_plugin`, `install_bundle`, `update_bundle`, `remove_bundle`, `update_all`, `revert_plugin` | Signed plugin repository catalog, single-plugin installs, and signed multi-plugin bundles (`bundles` + `bundles_signature` in `index.json`, built with `nacho-plugin-publisher build-index --bundles <path>`, keeping `signature` backwards-compatible for older hosts). `install_bundle` verifies every member in the bundle's repository before loading any into the kernel; `remove_bundle` requires an installed bundle record and unloads only members added by that bundle that are not shared with another installed bundle. |
| `service.session` | `create_session`, `create_child_session`, `get_session`, `delete_session`, `append_event`, `get_events`, `fork_session`, `list_sessions`, `get_checkpoint`, `save_checkpoint` | Conversation threads & durable checkpoints. |
| `service.providers` | `get_state`, `register_provider`, `unregister_provider`, `save_provider`, `select_model`, `set_reasoning`, `resolve_model`, `test_provider`, `refresh_models`, `clear_key` | Model provider registry & active model selection. Requests accept an optional `account_id` (defaulting to `"default"`), carried on `ModelConfig`; `test_provider` classifies rate-limit (`rate_limited` / `http_429`) and auth (`auth_expired` / `http_401` / `http_403`) failures via `ProviderErrorKind`. |
| `service.projects` | `list`, `add`, `select`, `remove`, `git_status`, `git_diff`, `list_files`, `read_file` | Local project directories & git status/diffs. |
| `service.runtimes` | `list`, `set_default`, `get_thread_runtime`, `set_thread_runtime`, `run_turn`, `resume`, `steer`, `cancel_turn`, `turn_status`, `unpin_compute` | Local & remote compute runtime targets. `get_thread_runtime` returns `ThreadRuntimeRes { session_id, runtime_id, assigned_runtime_id }`, where `runtime_id` falls back to the active default when a binding is absent or inactive and `assigned_runtime_id` preserves the exact stored binding (`Option<String>`) even if that runtime is disabled or unmounted. `run_turn` and `resume` accept optional `expected_runtime_id`: when set, dispatch requires an exact active thread binding (verified via positive `service.kernel_control::status`) and refuses with `runtime_assignment_mismatch` without fallback or assignment writes. `steer`, `cancel_turn`, and `turn_status` go to the thread's runtime and fall back to `service.loop` when it doesn't implement them. `unpin_compute` resolves the thread's exact active runtime binding (requiring positive `service.kernel_control::status`, failing closed if unbound or inactive) and delegates compute unpinning to that runtime's authority (`runtime-local` declares `service.compute` in `REQUIRES` and calls `service.compute::unpin_session`). |
| `service.compute` | `register`, `unregister`, `list`, `configure_pool`, `get_pool`, `get_session_compute`, `set_session_compute`, `unpin_session`, `capabilities`, `ensure`, `invoke_tool`, `status`, `sleep`, `clear`, `pull_changes`, `git_status`, `git_diff` | Generic compute pool registry (`nacho.compute.registry`) and session pin coordinator. Filters candidates before dispatch by tier, `required_capabilities`, `ProviderAdmission::Open`, `max_concurrent`, and live `capacity` (failing closed on malformed or unavailable capacity); persists write-ahead pins before `ensure` and retains them across `ensure` errors and `sleep`; removes pins only after verified `clear`. Read-only `status`, `get_session_compute`, and `capabilities` never allocate. Standalone local hosts register `"local-host"` via `nacho.compute.local` (`service.compute.local`). |
| `service.runtime.cloudflare` | `preview_deploy`, `confirm_deploy`, `cancel_deploy`, `sign_in`, `submit_auth_callback`, `cancel_auth`, `sign_out`, `refresh_deployments`, `sleep_all`, `run_turn`, `resume`, `cancel_turn`, `get_session_compute`, `compute_status`, `sleep_compute`, `pull_changes`, `remote_git_status`, `remote_git_diff` | Cloudflare Workers Durable Object runtime target. `sign_in`/`confirm_deploy` run `wrangler login --browser=false`, publish a `RuntimeAuthPrompt` on `RuntimeTarget`, and accept pasted localhost redirects via `submit_auth_callback` (forwarded locally to `127.0.0.1:8976/oauth/callback`) or cancellation via `cancel_auth`. `get_session_compute` and compute lifecycle methods forward to the session's Durable Object authority. |
| `service.workspace` | `read_file`, `write_file`, `delete_file`, `list_files`, `snapshot`, `file_sizes` | Session virtual filesystem. |
| `service.http` | `request` | Generic outbound HTTP client. |
| `service.fs_local` | `read`, `write`, `edit`, `list`, `search` | Scoped local filesystem operations. |
| `service.shell_local` | `run`, `cancel` | Scoped local shell execution. |
| `service.git_local` | `status`, `diff`, `worktree_add`, `worktree_remove` | Local git inspection & worktrees. |
| `service.github` | `status`, `configure`, `sign_in`, `sign_out`, `get_credential`, `whoami`, `create_repo`, `create_branch`, `read_branch`, `get_file`, `put_file`, `commit_files`, `create_pr`, `list_prs`, `read_pr`, `merge_pr`, `create_issue`, `list_issues`, `read_issue`, `comment_issue`, `invoke_tool`, `ui_action` | GitHub REST & Git Data API plugin (`nacho.github`) over `service.http`. `read_branch` (service-only) resolves an explicit `branch` (or the repository's `default_branch` when omitted) via `/git/ref/heads/{branch}` and `/git/commits/{sha}` and returns `{ exists, branch, commit_sha, tree_sha, parents }`, distinguishing a missing branch on an accessible repository (`exists: false`) from rate-limit, auth, or outage errors. `commit_files` atomically commits file additions, updates (`utf-8` or `base64`, modes `100644`/`100755`/`120000`), and deletions (`deleted_paths`) on top of an explicit 40-char hex `parent_sha`; when `create_branch` is `false` (the default) it verifies the branch tip matches `parent_sha` upfront and updates `branch` with `force: false`, or creates it when `create_branch` is `true`. Branch names are validated against Git ref rules before any HTTP call. Omitting `mode` writes `100644` even over an executable or symlink; callers must pass the desired mode explicitly. Decoded content is capped at 10 MiB per file, 16 MiB per batch, and 200 entries; duplicate literal paths are rejected upfront, while other Git tree conflicts are left to GitHub. `list_prs` and `list_issues` accept optional `page` (default `1`, `>= 1`) and `per_page` (default `20`, `1..=100`), return `page`, `per_page`, and `has_more` (computed from the raw GitHub page length before filtering pull requests out of `list_issues`), and include `author`, `labels`, and `updated_at` on summaries (plus `merged` and `merge_commit_sha` on PR summaries, with `merged` derived from `merged` or `merged_at`). `read_issue` returns an issue summary plus `body`, validates `owner`, `repo`, and `number >= 1`, and rejects pull request numbers with `not_an_issue`. |
| `service.file_store` | `put`, `get_meta`, `resolve_local`, `resolve_for_session`, `read_bytes`, `delete` | Scoped file attachment storage backing `/files` HTTP upload and download routes (`nacho.file-store-local`). `put` takes `bytes_base64` (any backend) or a host-staged `staged_name` (local fast-path); `resolve_local` and `resolve_for_session`'s optional `session_path` are local-only, and `/files/{id}` falls back to `get_meta` + `read_bytes` for stores without them. |
| `service.media_viewer` | `open`, `close`, `select`, `toggle_source`, `register_previewer`, `unregister_plugin`, `render_ui`, `ui_action` | Standalone modal media viewer rendering `UiNode::FilePreview` in `ui-shell`'s `overlay` slot (`nacho.media-viewer`). |
| `service.devtools` | `get_permissions`, `set_permission`, `reset_overrides`, `invoke_tool`, `ui_action` | Self-editing devtools & scoped agent permissions. |

A native plugin that only displays the official catalog can call `nacho_plugin_repos::read_official_index(&ctx)` with the `native` feature and declare `service.http` in its manifest. The reader returns the verified index as JSON using the built-in official URL and signing key. It does not require `service.plugin_repos` or use repository settings, credentials, or lifecycle methods.

---

## 5. Event Topics & Waterfall Interceptors

All standard topic names live in `nacho_contracts::topics`:
- `ui.updated` — triggers live GPUI snapshot refresh (always emit after mutating UI state in `service.storage`!).
- `kernel.plugin.deactivated` — emitted by the kernel (`{ "plugin_id": "..." }`) whenever a plugin is disabled, unloaded, or hot-swapped.
- `session.event` — emitted whenever an event is appended to a thread.
- `agent.system_prompt` — waterfall interceptor emitted on the first admitted turn of a fresh history (`SystemPromptPayload { session_id, base, sections }`) so plugins (such as `nacho.projects` or custom memory/persona plugins) can append priority-sorted `SystemPromptSection` blocks without modifying `durable-loop`.
- `agent.post_compact` — emitted by `durable-loop` after `service.loop.compact` or an automatic compaction saves a compacted checkpoint, with plain data `{ session_id, turn_id, messages_before, messages_after, summary }`. It carries no storage operations; a plugin that keeps state about the system prompt writes its own key when it sees it.
- `agent.pre_turn` — waterfall interceptor emitted once when `service.loop.run_turn` starts, before the system prompt (`PreTurnPayload { session_id, turn_id, model_config, external_loop_service, abort_reason }`). Interceptors can adjust `model_config`, including its `account_id`, or set `abort_reason` to fail the turn without calling the model. Changes to `model_config` are ignored on abort. `resume` uses the persisted model config without re-running the hook. On admission, `external_loop_service` puts the checkpoint in `LoopPhase::PendingExternal` and routes the turn through `<service>.run_external_turn` (with `ExternalTurnReq.fresh` signaling a new or reset external conversation, and `system_prompt` populated on `fresh` turns and `None` otherwise) while `durable-loop` keeps the outer checkpoint, event log, status, and cancel lifecycle; `step_budget: 0` returns `unsupported_step_budget`, `steer` returns `steer_unsupported` while an external turn is running, external services subscribe to `agent.cancel_requested` to stop in-flight work, and `resume` fails an interrupted external turn (`external_turn_interrupted`) instead of falling back to `service.llm`.
- `tools.pre_invoke` — waterfall interceptor emitted by `nacho.tools.core` once per admissible `service.tools.invoke` call, after session tool-mode enforcement and before replaced-builtin, compute, or external dispatch (`PreInvokePayload { session_id, tool_name, arguments, result }`). Interceptors see plain data only and must not mutate the input tuple (`session_id`, `tool_name`, `arguments`): return `InterceptOutcome::Halt` with `result: Some(InvokeToolRes)` (or return an error) to short-circuit without executing the tool, or return `InterceptOutcome::Pass` with the input unchanged to allow. Any mutated input tuple fails closed without executing the tool. Scope is limited to the `service.tools.invoke` boundary of the same kernel; direct service calls and separate kernels are not intercepted.
- `agent.pre_model` — waterfall interceptor emitted before each model call and before `agent.done` (`PreModelPayload { session_id, turn_id, step, messages }`), populated with any queued `service.loop.steer` follow-ups; plugins can inspect or append visible (`user_message`) or hidden (`context_message`) messages.
  - A `PreModelMessage` defaults to `continuation: "follow_up"`. Set `continuation: "context_only"` on a hidden refresh to save it in history without requesting another model call before `agent.done`. If every new message is a hidden refresh, the loop returns the completed answer. A visible message always requests a follow-up, even if marked `context_only`. Any follow-up, including a hidden steer, sends the entire batch to the model.
  - Set `expire_on_compact: true` on a hidden `PreModelMessage` to keep it in the durable loop's model history only until the next successful compaction. The flag defaults to `false` and is ignored for visible inputs. Manual and automatic compaction exclude marked inputs from both the summary and the retained history without removing their events. If no older input remains to summarize, compaction is skipped without calling the model or emitting `agent.post_compact`. A failed or skipped compaction leaves the history and marks unchanged.
- `agent.cancel_requested` — emitted once by `durable-loop` when it records a `cancel_turn` request, without waiting for the running tool to return. Carries `{ session_id }`. The native local shell capability subscribes and cancels its commands for that session. A replacement `service.shell_local` must subscribe to keep implicit Stop behavior: `cancel_session` remains callable, but the loop no longer calls it. A WASM component cannot handle this notification concurrently with its own blocked `invoke_service`; put the process owner in a separately runnable component if it needs to handle Stop during that call.
- `agent.step`, `agent.thinking`, `agent.delta`, `agent.tool_call`, `agent.tool_result`, `agent.done`, `agent.cancelled` — durable agent loop lifecycle. `agent.cancelled` reports the stopped turn, not the request. On failure, `agent.done` includes `error`, `error_code` when known, and `account_id` from the checkpoint’s model config when set, including after `resume`.
- `exec.output` — live command output chunks.
- `orchestration.updated`, `swarm.updated`, `github.updated` — subsystem updates.

### Background Polling & OS Notifications (Plugin Patterns)
- **Recurring polling / cron via `service.timer`:** Subscribe to a custom topic in `mount()`, call `service.timer` → `"schedule"` with `{ "delay_ms": 30000, "topic": "my_plugin.poll", "payload": {}, "owner_plugin_id": ID }`, and re-schedule inside `on_event` after each poll. When your plugin is disabled, unloaded, or hot-swapped, the host automatically cancels all active timers for `owner_plugin_id`.
- **OS desktop notifications via `service.shell_local`:** Plugins can trigger native notifications without any core bloat by invoking `notify-send` (Linux), `osascript -e 'display notification ...'` (macOS), or PowerShell toast APIs (Windows) through `service.shell_local`.

### Registering a Custom Agent Tool Plugin
1. Call `service.tools` → `"register_tool"` with `RegisterToolReq { plugin_id, service, def: ToolDef { name, description, parameters } }` in `mount()`.
2. Handle `method == "invoke_tool"` on your plugin's service, decoding `InvokeToolReq { session_id, tool_name, arguments }` and returning `InvokeToolRes { ok, summary, output, file_path, additions, deletions, backend_used, exit_code, run_id: None, images: Vec::new() }`. `run_id` is the optional opaque ID of a tracked run the tool started and is omitted from JSON when `None`. `images` carries optional validated `ImageAttachment` items returned by the tool (omitted from JSON when empty; capped at 4 images, 2 MiB decoded each, and 4 MiB decoded total).
3. Call `service.tools` → `"unregister_plugin"` with `{ "plugin_id": ID }` in `unmount()`.

### Registering a Slash Command
1. Call `service.commands` → `"register_command"` with `RegisterCommandReq { plugin_id, service, def: CommandDef { name, description } }` in `mount()`, ignoring failure: do not list `service.commands` in `requires`, and tolerate the registry being absent. The registry (`nacho.commands`) must be mounted before your plugin. `name` is lowercased and a leading `/` is dropped; it may not be empty or contain `/`, whitespace or `::`, and a name held by another plugin is refused.
2. Handle `method == "run_command"` on your plugin's service, decoding `RunCommandReq { session_id, name, args }` and returning `CommandOutcome { prompt, banner }`. A `prompt` is sent as the user's message; without one the command is handled, nothing is sent, and `banner` is shown. An error is shown to the user.
3. Call `service.commands` → `"unregister_plugin"` with `{ "plugin_id": ID }` in `unmount()`. The registry also drops a plugin's commands when it sees `kernel.plugin.deactivated` for it.

The conversation treats a leading `/word` as a command only when the word is followed by whitespace or the end of the text, so paths like `/etc/hosts` go to the model untouched. Text for an unregistered command is sent unchanged; an error from a registered command's handler is shown and the text is not sent.

`nacho.durable-loop` registers `/compact`, which compacts the conversation and shows the message count before and after, and `/clear`, which starts a new conversation in the same session. Both answer `session_busy` while a turn is running. If a turn is interrupted or parked, `/clear` discards its pending work, whereas `/compact` still refuses it. A parked turn remains resumable if it is not cleared.

### Offering Composer Suggestions
A `composer` node can offer a list as the user types. Set its `suggest` to groups of `{ trigger, items }`, where `trigger` is one character and each item is `{ label, detail, insert }`. When the word before the caret starts with a group's trigger, at the start of the text or after whitespace, the renderer shows that group's items whose `label` starts with the rest of the word, ignoring case, in the node's order, at most 8. Up and Down move the selection; Enter, Tab or a click replaces the trigger and the typed word with `insert` (so `insert` includes the trigger and any trailing space, e.g. `"/compact "`); Escape closes the list and keeps the text. With the list closed every key behaves as before.

The renderer filters locally and calls no plugin while the user types, so put the whole list in the node when you render it. If two groups share a trigger, the first is used. A composer without `suggest` behaves as before. `nacho.ui.conversation` fills a `/` group from `service.commands` → `list`.

---

## 6. Agent Self-Editing Permissions & Recovery

The `nacho.plugin-devtools` plugin exposes live self-editing tools grouped into 4 scopes (all **enabled by default**, and toggleable anytime in **Settings → Devtools** or by disabling the plugin completely):
- **`inspect`**: `plugin_list`, `ui_inspect`, `nacho_docs`, `plugin_repo_list`
- **`live_ui`**: `ui_set_theme`, `ui_set_layout`, `ui_register_surface`, `ui_remove_surface`
- **`plugin_toggle`**: `plugin_enable`, `plugin_disable`, `plugin_revert`
- **`plugin_install`**: `plugin_load_file`, `plugin_load_wasm`, `plugin_unload`, `plugin_install`, `plugin_repo_add`, `plugin_repo_refresh`, `plugin_scaffold`

### Safe-Mode Recovery
If a custom UI plugin or disabled UI panel ever breaks your layout, launch with `--safe-mode`:
```bash
nacho-gpui --safe-mode
# or
nacho-host-local serve --safe-mode
```
Safe mode skips loading persisted WASM overrides and persisted disabled-plugin states for that boot so you can inspect, fix, or revert plugins cleanly.
