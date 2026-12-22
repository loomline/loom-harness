# Agent Note: Lua extension v2

Status: implemented

## Problem

The v1 Lua layer exposed six hook callbacks, legacy return-value shapes, no
session persistence, and no package capability boundary. The v2 architecture
adds lifecycle events, system-prompt transformation, structured decisions,
extension-written session entries with a reload safety guard, and manifest
capability requirements. The original layer and its rejected runtimes remain
recorded in
[Embedded Lua scripting extension layer](2026-12-16-scripting-extension-layer.md);
this note records only the v2 extension-layer changes as part of the
[loom-harness v2 architecture](2026-12-16-loom-harness-v2.md). The
[minimal core redesign](2026-12-16-minimal-core-redesign.md) partially
supersedes this note: the extension contract moved to `loom-ext` (manifest,
API version, capability tokens, generations, lifecycle), `loom-script` runs one
actor VM per generation, package installation/consent moved to `loom-packages`,
and `ExtensionCapabilities` survives only as a compatibility alias for host
requirements.

## Decision

`loom-ext` defines the extension contract and `loom-script` keeps the
table-style `loom` API on top of it, extending both with the following shipped
behavior.

### Hook events and decision tables

- Canonical Lua event names map to core hook events:
  `transform_context`, `convert_to_llm`, `before_provider_request`,
  `after_provider_response`, `transform_input`, `on_system_prompt`,
  `before_tool_call`, `after_tool_call`, `agent_start`, `turn_start`,
  `turn_end`, `agent_end`, `model_call_start`, `model_call_end`,
  `tool_call_start`, `tool_call_end`, `system_prompt_assembled`, `custom`,
  plus lifecycle `session_start`/`session_shutdown`. Legacy aliases
  (`before_model_call`, `after_model_call`, `context`, etc.) stay accepted.
  `loom.on(event, fn)` rejects unknown event names.
- Notifications receive the serialized core `HookEvent`/lifecycle payload
  (snake-case `type` tag) and their return values are ignored; notification
  and lifecycle callback errors are recorded as runtime errors and swallowed.
  Callback hooks continue to receive mutable event tables and run in
  registration order.
- Transform hooks and middleware fail closed on runtime errors (the model call
  or tool step errors instead of silently continuing). `on_system_prompt`
  receives `{ type = "on_system_prompt", sections = [...] }` and may return a
  `modify` decision with replacement `sections` (or a legacy table carrying
  `sections`); `deny`/`ask` are unsupported there and recorded as runtime
  errors.
- Structured decision tables add a `decision` key: `"continue"`, `"modify"`,
  `"deny"` (reason defaults to `"denied by extension"`), or `"ask"` (reason
  defaults to `"approval required by extension"`). Malformed decision tables
  fail closed: an unknown or non-string `decision` returns a hook error, is
  recorded as a runtime error, and leaves the request, event, or tool call
  unchanged. Legacy return forms stay supported when `decision` is nil:
  replacement input/messages/model/system/params, `{ deny = ... }`, replacement
  tool arguments/tool name, tool-result tables and `{ error, content,
  is_error }`.
- `loom.append_entry{ namespace, data }` persists a custom session entry when
  the host configured an `EntrySink`. The namespace defaults to `"extension"`
  and must be non-empty; `data` is required. Missing sinks return a Lua error.

### Options, capabilities, and entry sink

- `ExtensionOptions` (default `workspace_trusted = false`) carries the
  `entry_sink`, `ui_broker`, capabilities/host capabilities, `package_dirs`,
  optional `script_dirs` replacing layout script roots, `workspace_trusted`,
  callback timeout, extension configs, execution scope/session id/model
  catalog, and host sinks for runtime input requests, model jobs, session
  control, bus, cache, UI descriptors, and nested tool execution, with
  builders; `EntrySink::append_entry(&self, namespace, data) ->
  Result<String, LoomError>` returns the new entry id, and
  `with_ui_broker(Arc<dyn loom_ext::abi::UiBrokerBackend>)` (historically
  `loom_ext::ExtensionUiBroker`) supplies the host UI broker to every Lua
  extension context.
- `loom-ext` capability tokens are explicit (`session:write`,
  `event:subscribe`, `tool:register`, `command:register`, `provider:register`,
  `hook:register`, `middleware:register`, `resource:register`,
  `skill:register`, `template:register`, `ui:request`); host compatibility
  requirements use `HostCapabilities::standard()` with `mode:*`, `skill:*`,
  `feature:*`, and `tool:*` kinds. `CapabilityGrant::from_requirements` fails
  closed with `missing requirement: <token>`; unauthorized API calls return
  `Permission`. Loose `*.lua` scripts receive all standard host capabilities,
  including `ui:request`; package manifests must declare it.
- `ExtensionHost::load_with_layout(WorkspaceLayout, ExtensionOptions)` wires
  the layout and host-provided options; `preview_with_layout` builds a
  candidate host without publishing it, dispatching lifecycle callbacks, or
  invoking real host sinks, and reload preserves the configured options. The
  coding agent supplies a `SessionEntrySink` appending
  `EntryKind::Custom { namespace: Some("extension:{namespace}"), data }`,
  host capabilities listing builtin modes plus `"plan"`, resource skill names,
  feature `"scripting"` only when the `scripting` feature is compiled in, and
  available tool names (`skill` only when skills exist), and an always-attached
  UI adapter that reads the session's app-server UI broker slot at call time
  (converting protocol UI types via serde JSON, binding session/extension/
  generation/request ids, and failing with a structured `Config` error when
  no broker is installed).
- Tool, command, hook, event, and middleware context tables expose
  `show_ui(document) -> handle`, `update_ui(handle, document)`,
  `close_ui(handle, reason?)`, `wait_ui(handle) -> response`, and blocking
  `request_ui(document) -> response`. Documents follow `UiDocument` JSON-shaped
  tables (empty Lua tables normalize to empty arrays in list fields); handles
  and responses round-trip as tables; failures raise Lua errors (command
  failures surface as `ToolError` through the command wrapper). Because Lua
  callbacks run synchronously on the actor's current-thread runtime, each
  broker call runs on a scoped helper OS thread with its own current-thread
  Tokio runtime and is joined: the actor blocks for the broker call, broker
  wait timeouts bound it, and the Lua callback instruction timeout hook cannot
  preempt a blocked Rust UI call.

### Manifests and packages

- Extension directories come from `extension_dirs(layout, workspace_trusted)`:
  the layout's user `<config_dir>/extensions` when configured, then the project
  state extensions directory (`.loom/extensions` in the coding agent) only when
  `workspace_trusted` is true, sorted, skipping symbolic links; non-null
  `ExtensionOptions::script_dirs` replaces those roots, and installed package
  directories are appended. Loose top-level `*.lua` scripts are user-trusted
  extensions with synthesized names.
- `loom-ext` parses and validates `manifest.toml`: `name`, `version`, optional
  `api_version` range (exact/comparator via `ApiVersionRange`; omitted means
  exact `EXTENSION_API_VERSION = 1`), optional `entry` (default `"main.lua"`),
  optional `runtime` (validated identifier; the Lua loader accepts absent or
  `"lua"` and refuses any other runtime before entry execution), `requires`,
  optional `sha256`, `description`, `skills`, `prompts`, themes, subagent
  files, `resource_filters`, and optional `config_schema`. Names, versions,
  relative paths, and 64-hex digests are validated; escaping paths fail
  validation. Malformed packages are recorded as load errors.
- `loom-packages` installs packages from local directories, git repositories,
  sha256-verified `.tar.gz` archives, or a static registry index into
  `<config_dir>/packages/<name>/<version>` (and trusted project
  `.loom/packages/<name>/<version>`), tracking deterministic sorted lockfiles
  and capability consent. Fresh installs auto-grant declared capabilities after
  host-capability validation; updates adding capabilities fail closed unless
  consent approves exactly the added tokens.
- File fingerprinting for reload covers regular files recursively (path,
  content hash, length, mtime) and skips symlinks.

### Actor runtime, generation guard, and reload

- Each generation runs as an actor: one OS thread owns the `!Send` Lua state on
  a current-thread tokio runtime/local set, and JSON messages carry the
  generation id. `ExtensionHost` publishes immutable generations;
  `GenerationClock` makes the new generation active for setup/load-time
  registrations and `append_entry`, while callbacks retained from an old
  generation fail with `stale extension generation`. Hosts without an entry
  sink fail `append_entry` with ``extension `<id>` has no session entry sink``.
- Reload drains outgoing bus events, runs `session_shutdown(reload)` on the old
  generation while it is still current, builds, validates, and publishes the
  new generation under the state lock, swaps `current()` before releasing the
  lock, and then runs `session_start(reload)` on the new snapshot without
  holding it; initial load publishes then runs `session_start(initial)`. The
  `Extension` lifecycle is `setup`, `session_start`, and `session_shutdown`.
  Nested and reentrant callbacks share the outer callback deadline.
- Hook decision parsing fails closed when an explicit `deny`/`ask` carries a
  malformed non-string, non-null `reason`: parsing returns a hook error
  containing ``invalid `reason` value``, records a runtime error, and does not
  use the default reason. Legacy `after_tool_call` content tables are checked
  for key-value pairs rather than Lua `#`, so hash-style tables cannot wipe a
  tool result.
- Extension and package discovery and recursive fingerprinting skip symbolic
  links; a package entry that is a symlink or escapes its package directory is
  rejected with a load error.
- `ExtensionSet`/snapshot exposes load/runtime errors, tools, hooks, commands,
  providers, and generation; `ExtensionHost::current()` returns the active set.

### Other API details

- Legacy registration and result conversion are unchanged: tool results map
  strings, `{ error }`, `{ content, is_error }`, and tables to text/error
  results; provider streams exchange JSON tables; provider-request events
  include `system` when present and `params`, `tools`, `messages`; commands add
  `loom.register_command` and command contexts with workspace/config_dir
  `append_entry` and `log`.

## Verification

- `crates/loom-ext/tests/` covers manifests, capabilities, host generations,
  registry snapshots, and extension UI contracts (`extension_ui.rs`:
  capability/broker/stale-generation/handle failures, mock roundtrip, host
  propagation, wire shape fixture).
- `crates/loom-packages/tests/` covers consent, git/local sources, lockfiles,
  and the registry index.
- `crates/loom-script/tests/` covers loading, registrations, actors, hooks
  (canonical and legacy), middleware, decisions, agent input, streaming,
  system prompt, entries, capabilities, resources, package directories,
  lifecycle, runtime errors, stale generations, timeout, extension UI access
  (`extension_ui.rs`: command/tool/hook/event roundtrip, capability/broker/
  document failures, stale-generation rejection), side-effect-free preview and
  reload ordering (`preview_and_reload.rs`), nested callback deadlines
  (`nested_deadline.rs`), and extension packages.
- `crates/loom-coding-agent/tests/scripting.rs` and `scripting_entries.rs`
  (both feature-gated) cover the coding-agent integration, and
  `extension_ui.rs` (feature-gated) covers Lua UI requests over a slot-mounted
  mock broker, no-broker failure, stale tools after reload, capability gating,
  and the real app-server protocol command flow; run with
  `cargo test --workspace --all-features` or
  `cargo test -p loom-coding-agent --features scripting`.

## Alternatives considered

**WASM plugin runtime.** Rejected in the original scripting note
([Embedded Lua scripting extension layer](2026-12-16-scripting-extension-layer.md)):
toolchain, binary-size, and complexity cost was not wanted. The minimal core
redesign keeps WASM deferred rather than permanently ruled out; Lua remains the
single shipped runtime.

**A single long-lived Lua state with mutexes.** Shared `!Send` Lua state across
async tasks caused contention and made reload isolation hard; the redesign
runs one actor thread per generation with JSON messages and generation ids.

**pi-style global function API without a `loom` table.** Rejected: a single
`loom` table namespaces registration, events, and persistence, avoids polluting
Lua globals, and keeps the v1 table-style API compatible while v2 adds events
and decisions.

**Sandboxed extension execution.** Not adopted in v2: scripts remain trusted
in-process code with host permissions, so no permission gate is defined for
Lua; sandboxing remains deferred.

**Free-form return tables for every callback.** Rejected: the explicit
`decision` table makes `continue`/`modify`/`deny`/`ask` uniform across hooks,
while accepting legacy forms avoids breaking existing scripts.

## Consequences

- Lua extensions can observe every lifecycle event, transform the request-time
  system prompt, express allow/deny/ask/modify decisions uniformly, and persist
  custom session entries, without changes to `loom-core`.
- Preserving legacy return forms keeps v1 scripts working but forces the hook
  bridge to recognize both shapes; ambiguous tables fall back carefully and
  record runtime errors instead of panicking.
- Explicit capability tokens and API-version ranges let hosts check and grant
  capabilities at load and call time; `loom-packages` ships installs, lockfiles,
  and consent, while hosted marketplaces and dependency resolution remain
  deferred.
- The stale-generation guard prevents a reloaded-out callback from writing
  entries or registering against a new generation; per-generation actor threads
  add a thread per generation and JSON conversion overhead at boundaries.
- Scripts remain trusted and unsandboxed; this is a documented deployment
  constraint, not an enforced boundary.

## Related

- [Microkernel extension architecture redesign](2026-12-21-microkernel-extension-architecture-redesign.md)
  supersedes the extension-host ABI, `ExtensionOptions`/`ExtensionHost`
  orchestration, and `loom_ext::ExtensionUiBroker` (now `UiBrokerBackend`)
  described here; the Lua hook/decision-table API, `loom` table namespace, and
  legacy-form compatibility decisions remain active.
- [Extension host boundary remediation and secondary-host parity](2026-12-21-extension-host-boundary-remediation.md)
  records audited defects and partial supersession of this note.
