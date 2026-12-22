# Agent Note: Embedded Lua scripting extension layer

Status: implemented

## Problem

One of the framework's five flexibility targets is user-land extensions with
hooks and reload, like pi's in-process TypeScript extensions. Rust trait objects
cover compile-time extensions by downstream crates but require recompiling the
host, so v1 needs an embedded scripting layer that can extend the harness at
runtime. WASM-based plugin runtimes are explicitly ruled out. The script API,
loading rules, and renewal (hot reload) semantics must be fixed so the core and
the coding agent can integrate against them. The v1 core architecture this
originally hung off is kept as history in the archived
[loom-harness core architecture](../../archived/architecture/2026-12-16-loom-harness-architecture.md).
The v2 architecture generation extends this layer: see
[Lua extension v2](2026-12-16-lua-extension-v2.md) and
[loom-harness v2 architecture](2026-12-16-loom-harness-v2.md). The
[minimal core redesign](2026-12-16-minimal-core-redesign.md) partially
supersedes the runtime and packaging details: the extension contract lives in
`loom-ext` (manifest/API version/capability tokens/generations/lifecycle),
`loom-script` runs one actor VM per generation with JSON messages, transform
errors fail closed, and `loom-packages` ships package installs and consent.

## Decision

`loom-harness` ships an embedded Lua scripting layer in `crates/loom-script`,
behind the `scripting` cargo feature on `loom-coding-agent`, exposing the same
registration surface as in-process Rust extensions.

### Extension points

- Hook callbacks (canonical names): `transform_context`, `convert_to_llm`,
  `before_provider_request`, `after_provider_response`, `before_tool_call`,
  `after_tool_call`, `transform_input`, `on_system_prompt`, with legacy aliases
  (`before_model_call`, `after_model_call`, `context`, etc.) still accepted.
- Event notifications (`loom.on(event, fn)`): `agent_start`, `turn_start`,
  `turn_end`, `agent_end`, `model_call_start`, `model_call_end`,
  `tool_call_start`, `tool_call_end`, `system_prompt_assembled`, `custom`, and
  lifecycle `session_start`/`session_shutdown`; Lua event names map to core
  hook/lifecycle events.
- Registration: `register_tool`, `register_provider`, `register_command`,
  `register_middleware`, `register_skill`, `register_template`, plus
  `append_entry` for host-configured session persistence.
- Extension packages: `loom-ext` manifest validation (`name`, `version`,
  `api_version` range, `entry`, optional `runtime` identifier, `requires`,
  `sha256`, `skills`, `prompts`, themes, subagents, `config_schema`, and
  `resource_filters`) and explicit capability tokens plus
  `mode:*`/`skill:*`/`feature:*`/`tool:*` host compatibility kinds. The Lua
  loader enforces that `runtime` is absent or `"lua"` before entry execution.
- Package installs: `loom-packages` installs local/git/archive/registry-index
  packages into user or trusted project package directories with lockfiles and
  capability consent; runtime package discovery loads only lockfile-verified
  installed trees and skips unlocked or tampered directories with diagnostics.
- Deferred: WASM extension runtime, hosted package marketplaces, and
  sandboxing of extension scripts.

### Runtime and API

- Lua runs via `mlua` with vendored Lua 5.4; each generation runs as an actor
  on one OS thread with a current-thread tokio runtime/local set, and JSON
  messages carry the generation id. `loom-core`, `loom-providers`, and
  `loom-session` build and test without the `scripting` feature.
- Script roots come from `loom_script::extension_dirs(layout,
  workspace_trusted)`: user `<config_dir>/extensions` when configured, then the
  project state extensions directory (`.loom/extensions` in the coding agent)
  only when the workspace is trusted, sorted, skipping symbolic links; explicit
  `ExtensionOptions::script_dirs` replaces those roots and installed package
  directories are appended. Loose top-level `*.lua` files are user-trusted
  extensions with synthesized names. `loom-ext` validates `manifest.toml`
  (`name`, `version`, optional `api_version` range, `entry` defaulting to
  `main.lua`, `requires`, optional `sha256`, `description`, `skills`,
  `prompts`) and rejects escaping paths; missing capability tokens fail closed
  with `missing requirement: <token>`. `ExtensionOptions` (with builders)
  carries the entry sink, UI broker, capabilities/host capabilities, package
  and script directories, workspace trust flag (default `false`), extension
  configs, and runtime sinks for host-provided state.
- The global `loom` table provides:
  - `loom.register_tool{ name, description, schema, execute = function(args,
    ctx) ... end }`
  - `loom.register_command{ name, description, execute = function(args, ctx)
    ... end }`
  - `loom.register_provider{ name, stream = function(request) ... end }`
  - `loom.register_middleware`, `loom.register_skill`,
    `loom.register_template`
  - `loom.on(event, fn)` for the hook callbacks and notifications listed
    above; callbacks receive an event table and run in registration order on
    the current (possibly rewritten) context. Returning `nil`/`false` passes
    through; legacy replacement values and `{ deny = ... }` forms remain
    supported, and decision tables `{ decision = "continue" | "modify" | "deny"
    | "ask", ... }` carry default reasons for deny/ask. `on_system_prompt`
    receives `{ type = "on_system_prompt", sections = [...] }` and can return
    modified sections; event notifications ignore return values. Transform
    hooks and middleware fail closed on runtime errors; notification/lifecycle
    errors are recorded and swallowed.
  - `loom.append_entry{ namespace, data }` persists a custom session entry
    through the configured `EntrySink` (`namespace` defaults to `"extension"`),
    rejecting callbacks from a stale reload generation with a Lua error.
- Lua callbacks are dispatched to the generation actor as JSON messages and run
  synchronously inside the actor; host await points bridge back through async
  tasks. `ctx` for tools and commands exposes `workspace`, `config_dir`, and
  `log` (stderr prefixed `[extension] `); tool contexts also expose
  `tool_call_id`, `tool_name`, and `is_cancelled()`; provider contexts expose
  `emit`. Hook events carry the mutable request, message, context, or tool-call
  fields; `before_provider_request` (legacy `before_model_call`) may update
  `model`, `system` (nil clears it), `params`, and `messages`; `before_tool_call`
  may replace `arguments` and/or `tool_name`.
- Tool results: a string return becomes a text result, `{ error = ... }` an
  error result, `{ content = ..., is_error = ... }` a text or error result;
  `after_tool_call` additionally accepts a full `ToolResult` JSON table.
  Provider `stream(request)` receives `{ model, messages, tools, params }` as
  JSON-converted tables and returns an array of `ModelEvent` JSON tables
  (`{ type = "error", error = "..." }` is accepted as a provider-error
  shorthand).
- `ExtensionSnapshot`/`ExtensionSet` expose `generation`, `tools()`,
  `hooks()`, `middlewares()`, `commands()`, `providers()`, load/runtime errors,
  and extension metadata; `ExtensionError { source, message }` attributes
  contained failures to a script path or callback label. Load/registration
  errors are collected, and scripts never panic or crash the host.
- Scripts are trusted code (as in pi's extensions); there is no sandbox.
- Reload: the runtime fingerprints regular files (path, content hash, length,
  mtime), drains outgoing bus events, runs `session_shutdown(reload)` on the
  old generation while it is still current, builds and validates the new
  generation under the state lock (load-time registrations and `append_entry`
  succeed), swaps `current()` before releasing the lock, and then runs
  `session_start(reload)` on the new snapshot without holding it; initial load
  publishes then runs `session_start(initial)`. `GenerationClock` rejects stale
  callbacks with `stale extension generation`. Nested and reentrant callbacks
  share the outer callback deadline. Preview uses the same load path with inert
  sinks, never publishes, and dispatches no lifecycle events. Reload happens at
  REPL input boundaries and manually via `session.reload_extensions()` or the
  app-server `extension/reload` method.
- Coding-agent integration: `loom-runtime` loads the extension host, wires
  bus/cache/entry/input/job/control/UI sinks, and merges extension resources;
  the coding agent supplies host capabilities (`mode:*`, `skill:*`,
  `feature:*`, `tool:*`), package directories, and the bundled goal package.
  Extension tools are appended after built-in tools (same-name extension
  registrations replace built-ins); extension hooks and middlewares run after
  built-in ones, Lua-registered commands are reachable from the REPL as `/name`
  and via `command/run`, extension load/runtime errors are surfaced at
  startup/input/turn boundaries and in `extension/list`, and a Lua-registered
  provider serves as the model provider when the configured `provider` name
  matches.

## Verification

- `crates/loom-ext/tests/` covers manifests, capabilities, host generations,
  and registry snapshots; `crates/loom-packages/tests/` covers consent, git and
  local sources, lockfiles, and the registry index.
- `crates/loom-script/tests/` covers actors, registrations, hooks (canonical
  and legacy), middleware, decisions, agent input, streaming, system prompt,
  entries, capabilities, resources, package directories, lifecycle, runtime
  errors, stale generations, timeout, side-effect-free preview and reload
  ordering, nested callback deadlines, and extension packages.
- `crates/loom-coding-agent/tests/` scripting and extension suites cover the
  coding-agent integration: `scripting.rs`, `scripting_entries.rs`,
  `builtins_scripting.rs`, `extension_ui.rs`, `extension_trust.rs`,
  `extension_config.rs`, `extension_host.rs`, `extension_runtime_integration.rs`,
  `extension_runtime_scope.rs`, `extension_runtime_settled.rs`,
  `extension_runtime_app_server.rs`, `extension_ecosystem_*.rs`, `ext_cli.rs`,
  `ext_repl.rs`, and `packages.rs` (feature-gated where applicable). Run with
  `cargo test --workspace --all-features` or
  `cargo test -p loom-coding-agent --features scripting`.
- `cargo test --workspace` builds and passes without the `scripting` feature;
  `cargo fmt --all -- --check`,
  `cargo clippy --workspace --all-targets --all-features -- -D warnings`, and
  `python3 tools/verify_agent_notes.py` run in checks.

## Deferred

- Hosted package marketplace and richer dependency resolution (the
  `loom-packages` installer, lockfiles, and capability consent ship).
- WASM extension runtime.
- Sandboxing of extension scripts.

## Alternatives considered

**WASM (wasmtime/wasmer) plugin runtime.** Ruled out in the original scripting
layer for toolchain, binary-size, and complexity cost; the minimal core
redesign keeps WASM deferred rather than permanent, with Lua as the single
shipped runtime.

**Single long-lived Lua state with mutexes.** The v1 layer serialized callbacks
through a tokio mutex around one state; the redesign moved to one actor thread
per generation with JSON messages and generation ids to isolate reloads and
make stale-generation checks natural.

**JavaScript via rquickjs (native QuickJS, no WASM).** Closest to pi's JS/TS
extension style and familiar to extension authors, but Rust↔JS async bridging is
more manual and slower to ship in v1. Can be revisited later behind the same
extension surface.

**Rhai.** Pure Rust with no C dependency, but a smaller ecosystem and weak async
support.

**Python via pyo3.** Familiar authoring, but a heavy interpreter, the GIL, and
distribution pain for an embedded harness.

**Out-of-process plugins over JSON-RPC (MCP-like).** A later candidate behind
the same trait boundary, not a substitute for the required embedded scripting
layer in v1.

**No scripting in v1.** Rejected: the runtime-extensible dimension of pi's
flexibility is a stated goal.

## Consequences

- The embedded Lua layer buys runtime-loadable, hot-reloadable tools, hooks,
  commands, and providers without recompiling the host, and keeps `loom-core`
  and the rest of the workspace free of a Lua dependency via the `scripting`
  feature gate.
- Async bridging between the Lua VM and tokio is the hardest part of the
  layer; the redesign runs one actor thread per generation with JSON messages,
  so scripts do not run concurrently within a generation and each generation
  costs a thread plus conversion overhead at boundaries.
- Scripts are unsandboxed trusted code with full host permissions; there is no
  sandbox or permission gate, and documentation/extension authors must treat
  them like in-process plugins. Sandboxing is deferred.
- Reload during in-flight calls resolves by letting those calls finish on the
  old Lua generation (a new generation is built before swapping), so mixed
  behavior for a single call is avoided, at the cost of keeping old Lua states
  alive while snapshots are held.
- The script API surface churned before v1 shipped and was extended by the v2
  and minimal-core generations with decision tables, `on_system_prompt`, event
  notifications, `append_entry` persistence, explicit capability tokens,
  API-versioned manifests, installable packages, actor generations, and
  fail-closed transforms while keeping legacy return forms and hook aliases.
  Virtual models, MCP registration, TUI renderer registration, WASM, and hosted
  marketplaces remain deferred.

## Related

- [Microkernel extension architecture redesign](2026-12-21-microkernel-extension-architecture-redesign.md)
  supersedes the extension-host ABI, single shared actor VM, and `loom-ext`
  runtime orchestration described here; the Lua-vs-alternatives rationale and
  trusted-code/no-sandbox constraint remain active.
- [Extension host boundary remediation and secondary-host parity](2026-12-21-extension-host-boundary-remediation.md)
  records audited defects and partial supersession of this note.
