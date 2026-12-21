# Agent Note: Microkernel Extension Architecture Redesign

Status: proposed

## Problem

`loom-harness` is positioned as a library-first agent harness framework where `loom-coding-agent` is only one reference application and future hosts (voice assistants, personal assistants, background daemons, domain-specific services) build on the harness crates without inheriting coding-agent assumptions or paying for unused subsystems.

While `loom-core` remains pure and I/O-free, an end-to-end audit of the extension stack (`loom-ext`, `loom-packages`, `loom-script`, `loom-ext-rpc`, `loom-runtime`, `loom-app-server`, `loom-embed`, `loom-protocol`, `loom-tui`, and `loom-coding-agent`) reveals four structural failures that incremental patches have not resolved:

1. **The extension system intrudes into and bloats hosts that want minimal or zero extensions.**
   - `loom-runtime` ([Cargo.toml](../../../../crates/loom-runtime/Cargo.toml)) and `loom-ext` ([Cargo.toml](../../../../crates/loom-ext/Cargo.toml)) expose zero Cargo feature flags. A zero-extension host using `loom-embed` with `without_extensions()` still compiles `loom-packages` (`reqwest`, `rustls`, `tar`, `flate2`), `loom-mcp`, `loom-app-server`, `loom-resources`, and `loom-subagent`.
   - `RuntimeSession` unconditionally constructs `ExtensionRuntime` ([session/mod.rs](../../../../crates/loom-runtime/src/session/mod.rs)), scanning the session store for abandoned jobs on every session build even when extensions are disabled. Attaching any extension host unconditionally spawns an OS thread `"loom-extension-bus"` with a dedicated Tokio runtime ([bus.rs](../../../../crates/loom-runtime/src/extensions/bus.rs)) and initializes a filesystem cache ([cache.rs](../../../../crates/loom-runtime/src/extensions/cache.rs)), regardless of declared capabilities.
   - `loom-app-server` ignores `BackendCapabilities` flags and spawns extension wake/child tasks unconditionally ([handlers/session.rs](../../../../crates/loom-app-server/src/handlers/session.rs)), and `loom-embed` advertises `extensions: true`, `plan: true`, and `ui_descriptors: true` even under `without_extensions()` ([builder.rs](../../../../crates/loom-embed/src/builder.rs)).
   - Application concepts and Lua assumptions leak directly into harness crates: `plan_mode` is hardcoded in `loom-ext` `RuntimeState` and input refusal ([extension_session/mod.rs](../../../../crates/loom-ext/src/extension_session/mod.rs)) and `loom-runtime` capabilities (`"mode:plan"`), `loom-ext` hardcodes `"builtin:"` tool origins ([registry.rs](../../../../crates/loom-ext/src/registry.rs)), `"main.lua"` default entry ([manifest.rs](../../../../crates/loom-ext/src/manifest.rs)), and `"loom:jobs"` log namespace ([extension_jobs.rs](../../../../crates/loom-ext/src/extension_session/extension_jobs.rs)), while `loom-packages` rejects `runtime != "lua"` before invoking injected `PackageValidator` hooks ([package.rs](../../../../crates/loom-packages/src/package.rs)).
   - Sync-thread workarounds for Lua (`spawn_detached`, `thread::sleep(10ms)` polling in `wait_for_idle`, `merge_resources_blocking`) live inside runtime-agnostic crates.

2. **Fat, monolithic traits and duplicated schemas prevent clean multi-runtime composition.**
   - `ExtensionRuntimeHost` is a 21-method god trait ([host_runtime.rs](../../../../crates/loom-ext/src/host_runtime.rs)); `ExtensionContext` bundles 9 mandatory sinks plus a filesystem `WorkspaceLayout` ([context.rs](../../../../crates/loom-ext/src/context.rs)); `SessionBackend` combines 33 core, extension, UI, command, and plan methods ([backend.rs](../../../../crates/loom-app-server/src/backend.rs)).
   - `SessionExtensions` wraps a single `Option<Arc<dyn ExtensionRuntimeHost>>` with four conflicting injection paths in `loom-runtime`. The workspace has only one production `ExtensionHostFactory` (`LoomScriptHostFactory`): there is no reusable static Rust host, no composite multi-runtime host, and `loom-ext-rpc` has zero workspace callers, implements neither `ExtensionRuntimeHost` nor `ExtensionHostFactory`, and covers only 3 of 22 capabilities.
   - UI document and descriptor schemas are duplicated between `loom-ext` and `loom-protocol`, bridged via JSON round-trips, and have already diverged (`parse_client_ui_capabilities` is fail-open in `loom-ext` vs fail-closed in `loom-protocol`).

3. **Critical isolation, security, lifecycle, and concurrency defects persist across the stack.**
   - **Subagent side-effect leakage**: `ExtensionContext::scoped` replaces only `scope` and `nested_tool_executor`; child `entry_sink`, `session_control_sink`, `input_sink`, `model_job_sink`, `ui_broker`, `workspace` (ignoring worktrees), and `provider_headers` still target the **root session** ([context.rs](../../../../crates/loom-ext/src/context.rs), [derive.rs](../../../../crates/loom-coding-agent/src/subagent/derive.rs)).
   - **Lifecycle and reload races**: `session_start` fires before `ExtensionRuntime::set_snapshot()` on both initial load and reload (breaking `request_input`, jobs, controls, and nested tools inside `session_start` with `not loaded` or `stale extension generation`); reload never drains outgoing bus events before advancing the generation; `agent_settled` fires without checking `ExtensionRuntime::is_idle()`; `job_records` leaks across session switches; transient refusals are permanently cached in `receipts`; `reset_to_new_session` bypasses `SessionMutation::Switch`.
   - **Security and integrity defects**: `withdraw_ui_resource` does not verify URI extension ownership; `append_extension_content` allows Lua to spoof `source = "system"` and `trust = "trusted"`; `loom-packages` allows registry dependency confusion on `update()`, in-place linked-package capability escalation bypassing consent, lacks cross-process file locking, skips `resolve_dependency_order()` on production paths, follows symlinks before `validate_package` in `inspect`, and has unverified structural-only provenance.
   - **Runtime instability**: single shared Lua actor deadlocks on `ctx.wait_for_idle()`, breaks concurrent `LuaProvider` streams during nested `execute_tool()`, ignores `CancellationToken` in tools/providers, leaves orphaned nested tool threads on timeout, allows global `loom` mutation to hijack `ctx.append_entry`, and ships a broken `loom-hello` schema (`required = {}` serialized as `{}`). `loom-ext-rpc` deadlocks forever on grandchild FD inheritance during `shutdown()`/`Drop`, buffers unbounded `stderr` (host OOM), fatally tears down connections on evicted abandoned IDs, and busy-polls `try_wait` at 200 Hz with 4 OS threads per process.
   - **App-server and TUI drift**: `initialize` fails to intersect `ui_rich_documents`/`ui_resources`; `command/run` leaves `runtime_state.info` and UI descriptors stale; `ui://` resources have no change events; TUI never refreshes `command/list` after reload and keeps subagent-named API symbols.

4. **Secondary hosts cannot reuse core capabilities without duplicating `loom-coding-agent`.**
   - `loom-coding-agent` traps reusable host capabilities (`builtin_policy.rs`, package management/consent workflows, atomic bundled package materialization, `SkillTool` wiring, `PackageLayer.subagents` recovery, command metadata, host UI descriptor merging, reload provider re-selection).
   - `loom-embed` fails to wire MCP (`SessionOptions.mcp_config` is unreachable), omits `feature:scripting`, silently disables preloaded hosts under `not(feature = "scripting")`, leaks `<state_dir>` into `files/search`, requires a filesystem `state_dir_name` even for in-memory hosts, and does not drive admitted wake turns in `EmbeddedSession`.
   - Custom permission modes advertised in `BackendCapabilities` are rejected by `loom-runtime`.

Trace example of current intrusion and failure:

```text
Secondary voice host (no workspace, no plan mode, Rust + RPC plugins)
  -> depends on loom-embed / loom-runtime
     -> pulls reqwest, rustls, tar, flate2, loom-mcp, loom-app-server
     -> requires fake workspace_root + state_dir_name
     -> constructs ExtensionRuntime + scans SessionStore for abandoned jobs
     -> advertises "mode:plan" + BackendCapabilities.extensions=true
     -> rejects host permission mode "hands_free" (not in BUILTIN_MODES)
     -> cannot compose Rust + RPC runtimes (single ExtensionRuntimeHost; loom-ext-rpc unadapted)
     -> cannot install runtime="rpc" package (blocked before PackageValidator)
```

Because these defects stem from the shape of the ABI, crate boundaries, and synchronous single-host assumptions, patching around them preserves the underlying bloat. A clean-slate redesign of the extension architecture with no backward-compatibility burden is necessary.

This proposal plans to supersede the extension-host architecture established in [2026-12-16-scripting-extension-layer.md](../../implemented/architecture/2026-12-16-scripting-extension-layer.md), [2026-12-16-lua-extension-v2.md](../../implemented/architecture/2026-12-16-lua-extension-v2.md), [2026-12-19-goal-capable-extension-host.md](../../implemented/architecture/2026-12-19-goal-capable-extension-host.md), [2026-12-19-plugin-ecosystem-and-secondary-development.md](../../implemented/architecture/2026-12-19-plugin-ecosystem-and-secondary-development.md), and [2026-12-21-extension-host-boundary-remediation.md](../../implemented/architecture/2026-12-21-extension-host-boundary-remediation.md) once implemented.

## Proposal

Rebuild the extension system as a **strict microkernel architecture** with a pure, zero-I/O ABI, an optional composable orchestration host, three first-class async runtime adapters (Native Rust, per-extension isolated Lua, and full bidirectional out-of-process RPC), decoupled language-agnostic package tooling, and a thin, non-intrusive `loom-runtime` + `loom-embed` host surface.

Core design principles:

1. **Zero-extension hosts pay zero cost.** Optional subsystems (`extensions`, `packages`, `mcp`, `app-server`) are behind Cargo features and lazy runtime activation. A host without extensions compiles no package/HTTP/tar code, allocates no `ExtensionRuntime`, spawns no background OS threads, and performs no disk scans.
2. **Capabilities are interfaces, not mandatory sinks.** The ABI replaces the 21-method `ExtensionRuntimeHost` and 9-sink `ExtensionContext` with an explicit `HostService` capability registry plus open app-defined named services and contribution slots. If a host omits a service (or narrows it for a subagent), calls fail closed deterministically.
3. **One unified async ABI across Rust, Lua, and RPC.** All runtimes implement `RuntimeAdapter` and run side-by-side inside `CompositeExtensionHost`. Standard and custom `HostService` calls share a single `ServiceInvoke` dispatch layer that enforces capabilities, generation staleness, provenance, and scope isolation once.
4. **Application semantics never enter harness crates.** `plan_mode`, `"builtin:"` naming conventions, coding-agent built-in tools, and `.loom` paths live solely in `loom-coding-agent`. `loom-coding-agent` dogfoods the new Native Rust `Extension` ABI for its own built-ins (`plan`, `context`, `ask_user`, `delegate`, `skill`, `mcp`, `compaction`).
5. **No backward-compatibility burden.** Trait signatures, manifest fields, crate boundaries, and internal wire types are designed cleanly for the harness positioning rather than preserving legacy shims.

## Target Crate Architecture and Ownership Boundaries

### Dependency DAG

```text
loom-core (pure loop, Tool, Hook, Middleware, ModelProvider, Permission, ContentBlock; zero I/O)
loom-ui-contract (pure serde-only UI docs, descriptors, ui:// declarations, ClientUiCapabilities, ExtensionState; zero loom-core/I/O)

loom-ext (pure zero-I/O extension ABI: depends ONLY on loom-core, loom-ui-contract, serde/serde_json)
  - ExtensionId, ExtensionOrigin (Builtin | Extension | Package | Custom)
  - ExtensionManifest (language-agnostic; explicit runtime + [runtime] table; semver depends_on)
  - CapabilityToken, CapabilityGrant, HostCapabilities
  - ExtensionContribution (tools, hooks, middlewares, commands, providers, resources, subagents, rpc_methods, custom slots)
  - RuntimeAdapter (async load/preview/reload/shutdown)
  - HostService (typed standard services + ServiceInvoke structured dispatch + open named services)
  - ExecutionScope (session_id, parent_session_id, agent_kind, workspace: Option<PathBuf>, host_metadata)
  - BuiltinPolicy (declarative disable/replace rules across contribution kinds)

loom-ext-host (optional extension orchestration & standard HostService implementations)
  - CompositeExtensionHost (composes StaticRustAdapter + LuaAdapter + RpcAdapter + custom adapters)
  - GenerationClock, 3-phase atomic ReloadCoordinator (preview -> drain/cancel -> commit -> session_start)
  - ScopedServiceRouter (dynamic per-Scope routing & fail-closed subagent capability narrowing)
  - Optional lazy HostServices: SessionLogService, SessionControlService, InputAdmissionService
    (pluggable host predicates, no plan_mode), JobService (configurable log namespace),
    BusService (lazy Tokio task, no dedicated OS thread), CacheService, NestedToolService, UiService
  - ExtensionSource trait (in-memory, bundled, directory, or lockfile-backed discovery)

Runtime adapters (each depends on loom-ext, never on loom-runtime or loom-coding-agent):
  - loom-ext-host::static_adapter (Native Rust extensions; zero external deps)
  - loom-script (Lua RuntimeAdapter: per-extension isolated Lua VM, CancellationToken preemption, built-in loom.json)
  - loom-ext-rpc (Full bidirectional JSON-RPC RuntimeAdapter: tools, commands, events, hooks, middleware, HostService callbacks)

loom-packages (standalone optional package manager; language-agnostic; zero loom-script/loom-runtime dep)
  - Lockfile, PackageManager, PackageValidator trait, ProvenanceVerifier trait
  - OS file locking, source-kind pinning, linked capability snapshots, topological dependency resolution
  - Reusable use-case workflows (install/update/remove/link/rollback/inspect + consent diff)
  - Reusable atomic non-symlink bundled-package materializer
  - Implements ExtensionSource bridge for hosts opting into lockfile-driven package loading

loom-protocol (wire JSON-RPC 2.0 protocol; depends on loom-ui-contract, NEVER loom-core or loom-ext)
loom-app-server (depends on loom-protocol; decomposed SessionBackend + optional Facets; zero tasks for disabled facets)
loom-tui (depends ONLY on loom-protocol + loom-app-client; zero subagent-specific API identifiers)

loom-runtime (thin host foundation with Cargo features: default = []; optional: extensions, packages, mcp, app-server)
  - Single extension attachment seam: HostExtensionSlot (Option<Arc<CompositeExtensionHost>> / builder)
  - Custom permission modes supported end-to-end (no BUILTIN_MODES rejection)
  - Exposes package resources & subagents cleanly; supports optional/no workspace for pure in-memory hosts
  - Zero ExtensionRuntime allocation or bus/cache startup when extensions are absent

loom-embed (ergonomic high-level secondary-host facade over loom-runtime + feature-gated extensions/packages/mcp/app-server)
  - Supports in-memory/workspace-less hosts without requiring state_dir_name
  - Syncs BackendCapabilities with actual enabled features/extensions; ignores state_dir in files/search
  - Exposes MCP config, custom ServerConfig hooks, extension features, and full wake-turn continuation loop

loom-coding-agent (reference CLI/app only)
  - Registers coding-agent built-ins (plan, context, ask_user, delegate, skill, tool_search, mcp, compaction)
    as real Native Rust Extensions via StaticRustAdapter + BuiltinPolicy
  - Implements plan_mode as a coding-agent HostService + InputAdmissionPredicate (zero harness leakage)
  - Bundles loom-goal using the shared atomic materializer
```

### Layer Ownership and Secondary-Host Control Matrix

| Concern | Owning Crate | How a Secondary Host Enables / Replaces / Disables It |
|---|---|---|
| Core loop, Tool/Hook/Middleware/Provider contracts | `loom-core` | Always present; zero I/O; inject any `ModelProvider`, `Tool`, `Hook`, `Middleware`. |
| Pure UI documents, descriptors, `ui://` declarations | `loom-ui-contract` | Shared leaf types; no core or runtime coupling; disable via `UiService` omission / `BackendCapabilities`. |
| Extension ABI (`Extension`, `RuntimeAdapter`, `HostService`, `ContributionSlot`, `BuiltinPolicy`) | `loom-ext` | Pure contract crate; implement custom `RuntimeAdapter`, custom named `HostService`, or custom `ContributionSlot`. |
| Multi-runtime orchestration, 3-phase reload, scoped services, lazy Bus/Cache/Jobs/UI | `loom-ext-host` | Opt-in via `loom-runtime` feature `extensions`; omit unused services individually; replace any service trait. |
| Lua scripting runtime | `loom-script` | Opt-in adapter registered into `CompositeExtensionHost`; omit crate completely for Rust/RPC-only hosts. |
| Out-of-process JSON-RPC runtime | `loom-ext-rpc` | Opt-in adapter registered into `CompositeExtensionHost`; supports any external language without patching harness. |
| Package install/lockfile/consent/materializer | `loom-packages` | Opt-in via feature `packages` or direct crate dep; inject `PackageValidator` & `ProvenanceVerifier`; bypass with custom `ExtensionSource`. |
| App-server protocol & facets | `loom-protocol` / `loom-app-server` | Opt-in via feature `app-server`; implement core `SessionBackend` only, or attach optional `ExtensionFacet` / `CommandFacet` / `UiFacet` / `ControlFacet`. |
| Plan mode, coding tools, `.loom` default, bundled `loom-goal` | `loom-coding-agent` | Never compiled into harness crates; secondary hosts define their own domain extensions, modes, and state dirs. |

## Core ABI and Service Contracts

### 1. Pure Zero-I/O `loom-ext` ABI

`loom-ext` has zero dependency on `tokio`, `loom-layout`, `loom-session`, `loom-resources`, or `loom-protocol`.

- **Explicit origin instead of prefix hacks**: `ExtensionOrigin` is an explicit enum (`Builtin`, `Extension(String)`, `Package(String)`, `Custom(String)`) carried on `ExtensionDescriptor` and propagated into `loom_core::ToolOrigin` (removing `id.starts_with("builtin:")` and making `ToolOrigin` open for custom host origins).
- **Language-agnostic manifest**: `ExtensionManifest` removes `DEFAULT_ENTRY = "main.lua"`. `runtime: String` is explicit (or defaulted by the host's configured default adapter, never by `loom-ext`), accompanied by an open `runtime_config: serde_json::Value` (`[runtime]` table, e.g. `{ entry = "main.lua" }` for Lua or `{ command = ["python3", "plugin.py"], env = {} }` for RPC) and versioned `depends_on: Vec<DependencySpec>` (supporting optional semver requirement).
- **Unified `RuntimeAdapter` trait (fully async)**:
  ```rust
  #[async_trait]
  pub trait RuntimeAdapter: Send + Sync {
      fn runtime_kind(&self) -> &str; // e.g. "native", "lua", "rpc"
      async fn preview(
          &self,
          specs: &[ExtensionLoadSpec],
          capabilities: &HostCapabilities,
      ) -> Result<AdapterPreview, LoomError>;
      async fn load_generation(
          &self,
          generation: Generation,
          specs: &[ExtensionLoadSpec],
          services: Arc<dyn HostServiceRouter>,
      ) -> Result<AdapterGeneration, LoomError>;
  }
  ```
  - `AdapterPreview` returns **both** the candidate `ExtensionContributionSet` and structured `load_errors: Vec<ExtensionLoadError>` so `ExtensionLoadPolicy::validate_preview` never drops candidate errors.
  - `AdapterGeneration` exposes `contributions()`, `dispatch_lifecycle(LifecycleEvent, ExecutionScope)`, `dispatch_bus(BusEnvelope)`, and `shutdown(GracePeriod)`.
- **Dual-layer `HostService` + `ServiceInvoke`**:
  - Standard optional services are small focused Rust traits (`SessionLogService`, `SessionControlService`, `InputAdmissionService`, `JobService`, `BusService`, `CacheService`, `NestedToolService`, `UiService`).
  - Every service (both standard and secondary-host custom named services like `"voice.tts"` or `"coding.plan"`) also registers a `ServiceHandler` for structured invocation:
    `async fn invoke(&self, call: ServiceCall) -> Result<serde_json::Value, ServiceError>`
    where `ServiceCall` carries `(extension_id, generation, capability_grant, scope, cancel_token, service, method, params)`.
  - `ScopedServiceRouter` wraps every call through a **single central gate**:
    1. Rejects stale `generation` (`current != call.generation`).
    2. Checks `capability_grant` against the required capability for `(service, method)` AND the active `ScopePolicy` (fail-closed in subagents).
    3. Stamps authoritative provenance (`source = format!("extension:{}", call.extension_id)`, `trust = ContextTrust::Untrusted`) on content/input writes.
    4. Checks resource ownership (e.g., `ui://<extension_id>/...` authority on both declare and withdraw).
    5. Routes to the target service bound dynamically to `call.scope` (session ID, workspace path, cancel token).
  - Because Lua and RPC both invoke `ScopedServiceRouter::invoke`, capability checks, provenance, generation staleness, and subagent isolation are implemented **once** in `loom-ext-host` instead of three times.
- **Open contribution slots (`ContributionSlot`)**:
  - `ExtensionContribution` carries standard fields (`tools`, `hooks`, `middlewares`, `commands` with rich metadata + session-mutating handler support, `providers` + optional `ModelCatalogOverlay` entries, `resources`, `subagents`, `rpc_methods` namespaced as `ext/<extension_id>/<method>`) plus `custom: HashMap<String, Vec<serde_json::Value>>` so secondary hosts can accept app-specific contributions without modifying `loom-ext`.
- **Middleware identity**: Extension middlewares retain their declared `<extension_id>:<name>` identifier in `loom-runtime` (instead of synthetic `"extension:{index}"`) so `BuiltinPolicy` and config disable lists target them deterministically.

### 2. Multi-Runtime Composition and 3-Phase Atomic Reload (`loom-ext-host`)

`CompositeExtensionHost` owns a map of `runtime_kind -> Arc<dyn RuntimeAdapter>` (e.g., `"native"` + `"lua"` + `"rpc"`), a single `GenerationClock`, and a `ReloadCoordinator`:

1. **Stage & Preview**: Discover extensions via `ExtensionSource` in topological dependency order, partition by `manifest.runtime`, run `adapter.preview(...)` across adapters, and surface both contributions and `load_errors` to host `ExtensionLoadPolicy`. Failed extensions are excluded from the active contribution set (never lingering in `snapshot.extensions()` or leaking partial UI descriptors).
2. **Quiesce Outgoing Generation**: While old generation `N` is still active:
   - Dispatch `session_shutdown` to generation `N`.
   - Explicitly `bus.drain(generation_N, deadline)` so events emitted during `session_shutdown` finish delivery before generation advances.
   - Cancel all active `JobService` tasks belonging to generation `N` and clean up `N`'s uncommitted/ephemeral UI state.
   - Shut down outgoing adapter instances (including RPC child process groups).
3. **Commit & Activate**:
   - Build and atomically publish unified generation `N+1` snapshot into `CompositeExtensionHost` AND sync `ScopedServiceRouter` to `N+1` **before** dispatching `session_start`.
   - Dispatch `session_start(Initial | Reload | Switch)` on generation `N+1`. Because `N+1` is already committed, `request_input`, `jobs`, `controls`, and `execute_tool` inside `session_start` succeed cleanly without false stale-generation errors.
   - Re-select active provider if an extension provider changed (default `true` in `RuntimeSession` when an extension provider is active, not hardcoded to coding-agent).

### 3. Three First-Class Runtime Adapters

1. **Native Rust (`StaticRustAdapter` in `loom-ext-host`)**:
   - Zero serialization overhead; direct Rust closures/structs implementing `NativeExtension`.
   - Supports static built-in extensions (with `ExtensionOrigin::Builtin`) and host-composed dynamic Rust extensions in the same `CompositeExtensionHost`.
2. **Lua (`loom-script` redesigned)**:
   - **Per-extension isolated Lua VM**: Each loaded Lua extension owns its own isolated Lua state and async bridge (no shared mutable global `loom` table; one extension cannot hijack `ctx.append_entry` or block/deadlock another extension or `LuaProvider`).
   - **True async & cancellation**: Lua callbacks run on an interruptible execution harness whose instruction hook checks an `AtomicBool` wired to `CancellationToken` (in addition to callback deadlines). `ctx.wait_for_idle` awaits an async `tokio::sync::Notify` instead of blocking with `thread::sleep(10ms)` and rejects reentrant self-wait during an active turn on the same session.
   - **Clean nested execution**: Per-extension reentrant frame (not global `ReentrantStack`); nested `ctx.execute_tool` derives a child `CancellationToken` cancelled on timeout/parent cancel, normalizes omitted `args` to `{}`, and never breaks unrelated `LuaProvider` streams.
   - **Ergonomics and consistency**: Ship `loom.json.encode`/`decode` built-in (eliminating ~440 lines of hand-rolled JSON in `loom-goal`), emit post-mutation events (`session_forked`, `session_tree_navigated`), normalize empty Lua `{}` in JSON-schema array fields (`required`, `anyOf`, `oneOf`, `allOf`, `enum`) and `resource_discovery` arrays, enforce `read_only == annotations.read_only_hint`, validate tool schemas at registration time, and fix `extensions/examples/loom-hello/main.lua` and `extensions/loom-goal/main.lua`.
3. **Out-of-Process RPC (`loom-ext-rpc` redesigned)**:
   - Implements `RuntimeAdapter` natively so RPC extensions compose directly with Native Rust and Lua inside `CompositeExtensionHost` and load via `manifest.toml` `[runtime]`.
   - **Full bidirectional JSON-RPC 2.0 protocol**:
     - Host -> Plugin: `initialize` (negotiated against **actual** host capabilities and RPC-supported surfaces, never fake `standard()`), `tool/call`, `command/call`, `event/notify`, `hook/call` (`before_tool_call`, `after_tool_call`, `on_system_prompt`, `transform_context`, `before_provider_request`, `model_select`, `tool_loadout`, `provider_headers`, `session_mutation`), `middleware/model_call`, `settled/notify`, `$/cancel`, `shutdown`. Every invocation carries the live `ExecutionScope` (including `session_id` and `workspace`).
     - Plugin -> Host: `service/invoke` (routing directly into `ScopedServiceRouter` for all granted `HostService` capabilities — session log, control, jobs, bus, cache, UI, nested tools, and custom host services) and `tool/progress`.
   - **Process & transport hardening**: Spawn child in its own OS process group / job object and terminate the entire group on shutdown (eliminating grandchild FD-inheritance deadlocks); enforce a strict byte cap on `stderr` reads (preventing host OOM); move transport I/O onto async Tokio child stdio (eliminating 4 OS threads + 200 Hz busy-polling per plugin); use bounded outgoing frame channel with priority lane for `$/cancel`; make `RpcLimits` configurable; ignore late responses for evicted abandoned IDs with a warning instead of fatally tearing down a healthy connection; enforce `read_only == annotations.read_only_hint`.

### 4. Decomposed Protocol, App-Server, and UI Contracts

- **New `loom-ui-contract` crate**: Single source of truth for `UiDocument`, `UiNode`, `UiDescriptor`, `UiRenderDescriptor`, `UiResourceDeclaration`, `ClientUiCapabilities` (single fail-closed `parse_client_ui_capabilities`), `ExtensionStateLevel`, and `ExtensionStateStatus`. Depended on by `loom-ext`, `loom-protocol`, `loom-app-server`, `loom-app-client`, and `loom-tui` — zero JSON round-trip bridges and zero `loom-core` dependency in `loom-tui`.
- **Decomposed `SessionBackend` in `loom-app-server`**:
  - Core `SessionBackend` owns only session metadata, turn execution, steer/abort, transcript, and events.
  - Optional trait facets returned via `fn extension_facet(&self) -> Option<&dyn ExtensionFacet>`, `command_facet()`, `ui_facet()`, `control_facet()`. When a facet is `None` or disabled by `BackendCapabilities`, `loom-app-server` advertises `false`, rejects gated methods, and spawns zero background wake/extension tasks.
- **Protocol fixes**:
  - Intersect `ui_rich_documents` and `ui_resources` against both server and client capabilities during `initialize`; require explicit interactive modal/rich capability before dispatching `extension/ui/show`.
  - Emit `SessionEvent::UiResources` on `declare_resource`/`withdraw_resource` and refresh `RuntimeState.ui_resources` on reload.
  - Refresh `runtime_state.info`, UI descriptors, and extension state updates synchronously after `command/run`, `extension/reload`, and control handlers.
  - Support dynamic namespaced extension RPC methods (`ext/<id>/<method>`) gated by capability negotiation.
  - Update `loom-tui` to refresh `command/list` on reload/`command/run`, fix hidden `SubmitToModel` dispatch, include `/mcp` in `protocol_command_infos`, wire or remove dead extension effects, and rename remaining subagent-specific identifiers (`ToggleSubagentPanel`, `subagent_session_id`, `SubagentHistory`) to generic child-session/side-panel terms.

## Security, Isolation, and Invariant Remediation

Every high- and medium-severity audit finding maps to a concrete invariant in the new architecture:

| Audit Defect | Owning Layer | Structural Fix |
|---|---|---|
| Subagent extension sinks target root session & parent workspace | `loom-ext-host` (`ScopedServiceRouter`) + `loom-subagent` | Dynamic per-`ExecutionScope` routing (`scope.session_id`, `scope.workspace`); child `ScopePolicy` fails closed on `session:control`, `turn:request`, `ui:*`; child jobs cancel on child exit; child `provider_headers` bound to child scope; `bus` isolated by default with opt-in upward relay. |
| `session_start` fires before `set_snapshot()` | `loom-ext-host` (`ReloadCoordinator`) | 3-phase atomic commit commits `N+1` snapshot and router state before invoking `session_start`. |
| Reload drops bus events from `session_shutdown` | `loom-ext-host` (`BusService`) | Explicit `BusService::drain(gen, timeout)` in Phase 2 before generation increment; lazy Tokio task replaces dedicated OS thread. |
| `agent_settled` fires during active background work/wakes | `loom-ext-host` + `loom-runtime` + `loom-app-server` | Central `is_session_idle()` gate checked everywhere before `dispatch_settled`; `EmbeddedSession` drives admitted wake turns. |
| `job_records` leaks across session switch & emits stale `ModelComplete` | `loom-ext-host` (`JobService`) | Key records by `(session_id, job_id)`, clear/re-scope on session switch, check current `(session_id, generation)` before emitting `ModelComplete`, perform store I/O outside mutexes, and allow configurable job namespace (no hardcoded `"loom:jobs"`). |
| Transient refusals permanently cached in `receipts` | `loom-ext-host` (`InputAdmissionService`) | Cache `idempotency_key` only for terminal outcomes (`Admitted`, `Disabled`, `Denied`), never transient refusals (`Busy`, `PendingUserInput`, `BackgroundWork`, `NoActiveTurn`, host predicate refusals). |
| Cross-extension `ui://` withdraw & 64 KiB silent drop | `loom-ext-host` (`UiService`) | Central `ScopedServiceRouter` validates `uri.authority == call.extension_id`; `UiService` enforces the 64 KiB total cap at write time and rejects only the offending write. |
| `append_extension_content` provenance/trust spoofing | `loom-ext-host` (`SessionLogService`) | Unconditionally stamp `source = "extension:<id>"` and `trust = Untrusted` inside `ScopedServiceRouter`. |
| `loom-packages` registry hijacking on `update()` | `loom-packages` | Record `SourceOrigin` (`Registry`, `Git`, `HttpArchive`, `LocalPath`) in `packages.lock`; `update()` never switches a non-registry package to a registry source. |
| Linked package consent bypass (re-link & load time) | `loom-packages` + `loom-ext-host` | Snapshot consented capabilities in `packages.lock` on link; diff against locked baseline on re-link; intersect runtime manifest capabilities with locked consented capabilities at load time (fail closed on unconsented escalation). |
| `loom-packages` missing OS lock, symlink TOCTOU, alphabetical load, unverified provenance, `runtime != "lua"` block | `loom-packages` | OS advisory file locks (`fs2`/flock) per scope; validate tree before reading `manifest.toml`; sort package discovery via `Lockfile::resolve_dependency_order()`; allow cross-scope user->project deps to fail closed; support `config_dir: None` for project-only hosts; allow HTTP redirects for SHA-256-verified archives; preserve tar executable bits and strip single top-level dir; async git with timeout; remove `runtime != "lua"` hardcode in favor of `PackageValidator`; add pluggable `ProvenanceVerifier` trait. |
| `loom-runtime` custom permission modes rejected & `plan_mode` leaked | `loom-runtime` + `loom-coding-agent` | Remove `plan_mode` from `loom-ext` and `loom-runtime`; accept host-registered permission modes from `HostPermissionConfig` throughout `RuntimeSession` and `RuntimeSessionBackend`; move `plan_mode` into coding-agent's native `plan` extension + `InputAdmissionPredicate`. |
| `loom-embed` broken MCP, `feature:scripting`, `without_extensions()`, `files/search` | `loom-embed` | Expose `with_mcp_config`, `with_server_config`, `with_extension_features`; auto-add `feature:scripting` when Lua adapter enabled; never flip `extensions_disabled = true` for `Default` when `scripting` feature is off; mirror disabled extensions into `BackendCapabilities`; add `state_dir_name` to `files/search` ignore list; allow workspace-less in-memory mode. |
| `tools/check_boundaries.py` blind spots | `tools/` | Parse `[dependencies.<crate>]` sub-tables; enforce forbidden edges for `loom-ext`, `loom-ui-contract`, `loom-ext-host`, `loom-packages`, `loom-app-server`, `loom-ext-rpc`, `loom-runtime`, `loom-embed`; scan harness `src/` for `plan_mode`, `mode:plan`, `main.lua`, `builtin:`, `loom:jobs`, `LOOM_*`. |

## Phased Implementation Plan

Each phase is independently buildable, testable, and passes `python tools/check_changes.py --all` before proceeding to the next phase.

### Phase 1: Pure Contracts, UI Schema Convergence, and Boundary Gate Hardening
- **Scope**: `loom-core`, new `loom-ui-contract`, redesigned `loom-ext`, `tools/check_boundaries.py`.
- **Deliverables**:
  1. Create `loom-ui-contract` (pure serde-only UI documents, descriptors, `ui://` declarations, single fail-closed `parse_client_ui_capabilities`, extension state status).
  2. Generalize `loom_core::ToolOrigin` (open origin enum / custom variant) and evaluate moving extension-only nested tracker types into `loom-ext`.
  3. Rebuild `loom-ext` as a zero-I/O ABI crate (`ExtensionOrigin`, language-agnostic `ExtensionManifest` with `[runtime]` + semver `depends_on`, `RuntimeAdapter`, `ExtensionContribution` + open `ContributionSlot`, focused `HostService` traits + `ServiceInvoke`, `ExecutionScope` with optional `workspace`, `BuiltinPolicy`).
  4. Upgrade `tools/check_boundaries.py` to parse `[dependencies.<crate>]` sub-tables, enforce the new crate DAG edges, and flag coding-agent/Lua leaks (`plan_mode`, `main.lua`, `builtin:`, `loom:jobs`).
- **Exit gate**: `loom-ext` and `loom-ui-contract` compile with zero I/O / Tokio / session / layout dependencies; unit tests verify capability negotiation, open slots, manifest parsing, and boundary checker self-tests.

### Phase 2: `loom-ext-host` Orchestration, Scoped Services, and Three Runtime Adapters
- **Scope**: new `loom-ext-host`, redesigned `loom-script`, redesigned `loom-ext-rpc`, `extensions/loom-goal`, `extensions/examples/*`.
- **Deliverables**:
  1. Implement `loom-ext-host`: `CompositeExtensionHost`, `StaticRustAdapter`, `ReloadCoordinator` (3-phase atomic reload with `AdapterPreview` error propagation), `ScopedServiceRouter` (single gate for generation, capabilities, provenance, `ui://` ownership, and fail-closed subagent scope narrowing), and optional lazy services (`SessionLogService`, `SessionControlService`, `InputAdmissionService` with pluggable host predicates, `JobService` keyed by `(session_id, job_id)` with configurable namespace, Tokio-task `BusService` with `drain()`, `CacheService` supporting arbitrary escaped IDs, `NestedToolService`, `UiService` enforcing 64 KiB cap at write time).
  2. Rebuild `loom-script` as an async `RuntimeAdapter` with per-extension isolated Lua VMs, `CancellationToken`-wired instruction hooks, async `wait_for_idle`, per-extension reentrant nested tool execution (with child cancellation and `{}` default args), built-in `loom.json`, schema validation + empty-table normalization, `read_only` annotation consistency, and post-mutation events. Update `extensions/examples/loom-hello` and simplify `extensions/loom-goal` (remove hand-rolled JSON and redundant entry scans; fix `get_goal` annotations).
  3. Rebuild `loom-ext-rpc` as a full bidirectional `RuntimeAdapter` over Tokio async child stdio: support tools, commands, events, hooks, middleware, settled notifications, live `ExecutionScope`, and `service/invoke` callbacks; fix process-group termination, bounded `stderr`, bounded writer + priority `$/cancel`, configurable `RpcLimits`, safe evicted-ID handling, and accurate capability negotiation.
- **Exit gate**: Cross-runtime conformance test suite passes against `StaticRustAdapter`, `loom-script`, and `loom-ext-rpc` both individually and composed together inside one `CompositeExtensionHost`, including subagent isolation, cancellation, and 3-phase reload tests.

### Phase 3: Decoupled Language-Agnostic `loom-packages` and Subagent Integration
- **Scope**: `loom-packages`, `loom-subagent`, `loom-resources`.
- **Deliverables**:
  1. Remove `runtime != "lua"` and mandatory file-entry hardcodes from `loom-packages`; support `[runtime]` validation via injected `PackageValidator` and pluggable `ProvenanceVerifier`.
  2. Fix all security and correctness bugs: OS scope file locking, `SourceOrigin` pinning against registry hijacking, linked-package capability snapshots and load-time intersection, symlink-safe `inspect`, `resolve_dependency_order()` wiring, cross-scope dependency isolation, batch `update` handling of linked packages and edge flips, async git timeouts, safe tar extraction (executable bits + single-dir strip), SHA-256-verified HTTP redirects, and `config_dir: None` project-only support.
  3. Extract reusable package use-case workflows (install/update/remove/link/rollback/inspect + consent diff) and atomic non-symlink bundled-package materialization into `loom-packages` (out of `loom-coding-agent`).
  4. Expose `ExtensionSource` adapter in `loom-packages` returning topologically ordered extension specs, resources, and subagent definitions.
  5. Wire `loom-subagent` child derivation to construct a narrowed child `ExecutionScope` (with worktree `workspace`) and child `ScopePolicy` routed through `ScopedServiceRouter`, auto-cancelling child jobs on exit and binding child `provider_headers` to child scope.
- **Exit gate**: Regression tests fail-first and pass for registry hijacking, linked consent escalation, cross-process lockfile concurrency, non-Lua RPC package install/load, topological ordering, and worktree subagent isolation.

### Phase 4: Thin `loom-runtime`, Decomposed `loom-app-server`/`loom-protocol`, and `loom-embed`
- **Scope**: `loom-protocol`, `loom-app-server`, `loom-app-client`, `loom-tui`, `loom-runtime`, `loom-embed`.
- **Deliverables**:
  1. Migrate `loom-protocol` and `loom-app-server` to `loom-ui-contract`; split `SessionBackend` into core + optional `ExtensionFacet`, `CommandFacet`, `UiFacet`, `ControlFacet`; spawn zero extension tasks when disabled.
  2. Fix protocol and TUI gaps: `initialize` capability intersection for `ui_rich_documents`/`ui_resources`, interactive modal gating, `SessionEvent::UiResources`, synchronous state/descriptor sync after `command/run` and control ops, extension namespaced RPC methods, TUI `command/list` refresh on reload, hidden `SubmitToModel` fix, `/mcp` listing, and removal of subagent-specific identifiers from `loom-tui`.
  3. Refactor `loom-runtime` with Cargo features (`extensions`, `packages`, `mcp`, `app-server`, default minimal): single extension attachment seam, zero `ExtensionRuntime`/bus/cache overhead when disabled, true-idle `agent_settled` gating, custom host permission modes, `reset_to_new_session` `SessionMutation::Switch`, package resources/subagents exposed without requiring an extension host, `resource_discovery` with `config_dir == None`, extension provider `ModelCatalogOverlay` registration and reload re-selection, `run_command` control draining and rich host command handlers with `&mut RuntimeSession`.
  4. Rebuild `loom-embed` over modular `loom-runtime`: workspace-less in-memory mode, `with_mcp_config`, `with_server_config`, `with_extension_features`, `feature:scripting` wiring, accurate `BackendCapabilities` mirroring `without_extensions()`, `files/search` `state_dir` ignore, and `EmbeddedSession` wake-turn continuation driving.
- **Exit gate**: Zero-extension compile/feature-matrix tests (`--no-default-features` and each feature combination) pass; app-server and TUI regression tests pass; `docs/architecture.md`, `docs/embedding.md`, `docs/lua-api.md`, and `docs/protocol.md` updated.

### Phase 5: `loom-coding-agent` Dogfooding and Secondary-Host Proof
- **Scope**: `loom-coding-agent`, `loom-secondary-host`, `stubs/loom.lua`.
- **Deliverables**:
  1. Re-implement `loom-coding-agent` built-in capabilities (`plan`, `context`, `ask_user`, `delegate`, `skill`, `tool_search`, `mcp`, `compaction`) as real Native Rust extensions via `StaticRustAdapter` + shared `BuiltinPolicy`, moving `plan_mode` into the `plan` extension's custom `HostService` and `InputAdmissionPredicate`.
  2. Replace coding-agent's duplicate package workflows, bundled `loom-goal` materializer, parallel command metadata tables, and redundant package rescans with the shared harness APIs.
  3. Expand `loom-secondary-host` (and `loom-embed/examples/alternate_app.rs`) with real end-to-end secondary-app proofs:
     - Zero-extension, workspace-less in-memory host (verifying zero background threads and zero extension capabilities advertised).
     - Non-coding host with custom permission modes, custom named `HostService`, and custom `ContributionSlot`.
     - Multi-runtime composite host running Native Rust + real `extensions/loom-goal` (Lua) + real `loom-ext-rpc` plugin simultaneously in one session, including reload and subagent isolation.
  4. Sync `stubs/loom.lua`, move this note to `.agents/notes/implemented/architecture/`, and consolidate/supersede older extension notes per `.agents/notes/README.md`.
- **Exit gate**: Full workspace `python tools/check_changes.py --all`, `cargo test --workspace --all-features`, `cargo clippy --workspace --all-targets --all-features -- -D warnings`, and `loom-evals` pass cleanly.

## Alternatives considered

### Why not incremental patching on top of the current `ExtensionRuntimeHost`?
Incremental patching was rejected because the core problems — non-feature-gated dependency bloat, synchronous `ExtensionHostFactory`, the 21-method `ExtensionRuntimeHost` and 9-sink `ExtensionContext`, single-host `SessionExtensions`, shared global Lua VM, and disconnected 3-capability `loom-ext-rpc` — are baked into the existing ABI. Patching around them adds compatibility shims and conflict-resolution layers (like the four overlapping extension hooks in `loom-runtime`) while leaving secondary hosts burdened by coding-agent and Lua assumptions.

### Why not collapse extensions into minimal construction-time `loom-core` plugins without a host runtime?
Stripping out lifecycle, reload, jobs, bus, cache, and UI services entirely would force every host that wants stateful/autonomous plugins (such as `loom-goal` or multi-step assistant skills) to reimplement generation safety, job durability, input admission, and UI mediation from scratch. The microkernel split gives minimal hosts the exact same zero-cost simplicity (by omitting `loom-ext-host` or individual services) while keeping reusable, audited orchestration available opt-in.

### Why not merge `loom-ext`, `loom-packages`, `loom-script`, and `loom-ext-rpc` into a single monolithic `loom-plugin` crate?
A single crate weakens compile-time boundary enforcement and makes it harder for secondary hosts to implement custom runtimes or consume pure contracts without pulling transport, VM, or package-manager dependencies. Separate focused crates with strict `check_boundaries.py` rules keep dependency edges explicit and enforceable in CI.

### Why not drop Lua or drop RPC, or switch to WASM Component Model now?
- Dropping Lua breaks `extensions/loom-goal` and lightweight zero-process-overhead scripting.
- Dropping RPC locks out Python/TypeScript/Go ecosystems and process-level fault isolation.
- Replacing both with WASM Component Model introduces heavy toolchain, guest-binding, and async/WIT maturity risk before the host ABI itself is stabilized. Keeping Rust + Lua + RPC on one clean `RuntimeAdapter` ABI solves today's needs and leaves room to add a `WasmAdapter` later without changing `loom-ext` or `loom-runtime`.

### Why not keep `loom-ext` free of open dynamic services (typed standard services only) or drop typed Rust traits for pure JSON?
- Restricting `HostService` to a closed standard set forces secondary apps to either patch harness crates for domain features (repeating the `plan_mode` leak) or bypass capability/scope governance entirely.
- Dropping typed Rust traits for pure JSON penalizes Native Rust extensions and `loom-coding-agent` built-ins with unnecessary serialization and loses compile-time safety. The dual-layer model (typed standard traits + central `ServiceInvoke` dispatch + open named services) gives Rust zero-overhead safety while giving Lua and RPC a single audited bridge.

### Why not merge `loom-embed` into `loom-runtime`?
`loom-runtime` is the modular assembly layer where advanced hosts wire custom stores, services, and servers directly; `loom-embed` is the opinionated builder facade with ergonomic defaults for secondary apps. Keeping `loom-embed` as a thin, well-tested facade (now with working MCP, feature parity, and workspace-less mode) avoids bloating `loom-runtime` with high-level convenience APIs while still giving embedders a simple single entry point.

### Why not mandate built-in ed25519 signing or full `ui://` iframe `postMessage` and TUI theme rendering in this redesign?
- Hardcoding one cryptographic PKI/trust-root in `loom-packages` prematurely constrains enterprise and custom hosts; shipping a pluggable `ProvenanceVerifier` trait with fixed lockfile/consent/source-pinning invariants closes immediate supply-chain gaps while remaining host-extensible.
- Full `ui://` payload transport/`postMessage` and a TUI custom theme engine are presentation-layer expansions orthogonal to the microkernel boundary; fixing `ui://` ownership, capability intersection, and live declaration events closes the contract defects without delaying the core architectural rewrite.

## Acceptance criteria

1. **Zero-extension lightness**: Building `loom-runtime` and `loom-embed` with `--no-default-features` compiles without `loom-ext-host`, `loom-packages`, `reqwest`, `tar`, `flate2`, `loom-mcp`, or `loom-app-server`. Running a workspace-less in-memory session with `without_extensions()` allocates no `ExtensionRuntime`, spawns zero extension OS threads or wake tasks, performs zero disk scans, and advertises `extensions: false`, `plan: false`, `ui_descriptors: false` on app-server when app-server is enabled.
2. **Zero harness leakage**: `python tools/check_boundaries.py` parses sub-table Cargo dependencies and passes with zero occurrences of `plan_mode`, `mode:plan`, `main.lua`, `builtin:`, `loom:jobs`, or `.loom` inside harness crates.
3. **Composable multi-runtime host**: A single `CompositeExtensionHost` runs Native Rust + Lua (`extensions/loom-goal`) + out-of-process RPC (`loom-ext-rpc`) extensions concurrently in one `loom-runtime` / `loom-embed` session, with deterministic precedence via `BuiltinPolicy` and open custom `HostService` / `ContributionSlot` usage verified in `loom-secondary-host`.
4. **Strict subagent isolation**: Automated tests confirm that extensions running inside a worktree subagent read/write only the child session log and child workspace, run child-scoped `provider_headers`, fail closed on `session:control`/`turn:request`/`ui:*`, and cancel child jobs upon child completion.
5. **Lifecycle, concurrency, and cancellation invariants**:
   - `session_start` on both initial load and reload succeeds when calling `request_input`, `jobs`, `controls`, and `execute_tool`.
   - Reload drains outgoing generation bus events before generation commit and surfaces candidate `load_errors` to `validate_preview`.
   - `agent_settled` never fires while `is_session_idle()` is false, and `EmbeddedSession` executes admitted continuation wake turns.
   - Isolated Lua VMs cannot pollute each other's globals, honor `CancellationToken`, do not deadlock on `wait_for_idle`, and cancel nested tools on timeout.
   - `loom-ext-rpc` terminates grandchild processes cleanly on shutdown, caps `stderr` memory, supports hooks/middleware/`service/invoke`, and survives evicted abandoned request IDs.
6. **Package security and language agnosticism**: Installing and loading a non-Lua (`runtime = "rpc"`) package succeeds via `PackageManager` + `ExtensionSource`; regression tests pass for registry hijacking prevention, linked-package capability escalation blocking (both re-link and load time), cross-process OS locking, symlink-safe `inspect`, and topological dependency load ordering.
7. **Coding-agent dogfooding & full CI green**: `loom-coding-agent` built-ins run through `StaticRustAdapter` + `BuiltinPolicy` with `plan_mode` owned exclusively by coding-agent; `python tools/check_changes.py --all` passes across the entire workspace.

## Risks

- **Large coordinated rewrite surface**: Replacing `loom-ext`, introducing `loom-ui-contract` and `loom-ext-host`, rewriting `loom-script` and `loom-ext-rpc`, and converting `loom-coding-agent` built-ins touches most crates in the workspace. Mitigation: execute strictly in the 5 gated phases above so the workspace compiles and passes tests at the end of every phase.
- **Per-extension Lua VM memory overhead**: Giving every Lua extension its own VM increases memory usage compared to a single shared Lua VM (roughly a few hundred KiB per loaded Lua extension). This is an accepted trade-off for security isolation, non-blocking concurrency, and clean cancellation; hosts running dozens of trivial scripts can pack them into one extension or use Native Rust.
- **Bidirectional RPC latency and reentrancy**: Adding hooks, middleware, and `service/invoke` callbacks to `loom-ext-rpc` introduces IPC round-trips on hot paths and requires reentrant request correlation on the async JSON-RPC channel. Mitigation: use full-duplex async Tokio message multiplexing with strict per-call deadlines and cancellation propagation, and document that latency-sensitive hooks belong in Native Rust or Lua.
- **Cargo feature matrix explosion**: Adding features (`extensions`, `packages`, `mcp`, `app-server`) to `loom-runtime` and `loom-embed` creates combinations that can drift out of compilation if untested. Mitigation: add explicit feature-matrix `cargo check` / `cargo test` coverage in CI (`checks.yml`).
- **Breaking external downstream consumers**: Dropping backward compatibility breaks any out-of-tree consumer pinned to the old `ExtensionRuntimeHost`, `ExtensionContext`, or `SessionBackend` traits. This is knowingly accepted to achieve a clean microkernel ABI before downstream ecosystem adoption solidifies.
