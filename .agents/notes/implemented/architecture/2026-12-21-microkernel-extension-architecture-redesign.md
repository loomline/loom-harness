# Agent Note: Microkernel Extension Architecture Redesign

Status: implemented

## Problem

`loom-harness` is positioned as a library-first agent harness framework where `loom-coding-agent` is only one reference application and future hosts (voice assistants, personal assistants, background daemons, domain-specific services) build on the harness crates without inheriting coding-agent assumptions or paying for unused subsystems.

While `loom-core` remained pure and I/O-free, an end-to-end audit of the extension stack (`loom-ext`, `loom-packages`, `loom-script`, `loom-ext-rpc`, `loom-runtime`, `loom-app-server`, `loom-embed`, `loom-protocol`, `loom-tui`, and `loom-coding-agent`) uncovered four structural failures that incremental patches had not resolved:

1. **The extension system intruded into and bloated hosts that wanted minimal or zero extensions.**
   - `loom-runtime` ([Cargo.toml](../../../../crates/loom-runtime/Cargo.toml)) and `loom-ext` ([Cargo.toml](../../../../crates/loom-ext/Cargo.toml)) exposed zero Cargo feature flags. A zero-extension host using `loom-embed` with `without_extensions()` still compiled `loom-packages` (`reqwest`, `rustls`, `tar`, `flate2`), `loom-mcp`, `loom-app-server`, `loom-resources`, and `loom-subagent`.
   - `RuntimeSession` unconditionally constructed `ExtensionRuntime`, scanning the session store for abandoned jobs on every session build even when extensions were disabled. Attaching any extension host unconditionally spawned an OS thread `"loom-extension-bus"` with a dedicated Tokio runtime and initialized a filesystem cache regardless of declared capabilities.
   - `loom-app-server` ignored `BackendCapabilities` flags and spawned extension wake/child tasks unconditionally, and `loom-embed` advertised `extensions: true`, `plan: true`, and `ui_descriptors: true` even under `without_extensions()`.
   - Application concepts and Lua assumptions leaked directly into harness crates: `plan_mode` was hardcoded in `loom-ext` `RuntimeState` and input refusal and in `loom-runtime` capabilities (`"mode:plan"`), `loom-ext` hardcoded `"builtin:"` tool origins, `"main.lua"` default entry, and `"loom:jobs"` log namespace, while `loom-packages` rejected `runtime != "lua"` before invoking injected `PackageValidator` hooks.
   - Sync-thread workarounds for Lua (`spawn_detached`, `thread::sleep(10ms)` polling in `wait_for_idle`) lived inside runtime-agnostic crates.

2. **Fat, monolithic traits and duplicated schemas prevented clean multi-runtime composition.**
   - `ExtensionRuntimeHost` was a 21-method god trait in legacy `crates/loom-ext/src/host_runtime.rs`; `ExtensionContext` bundled 9 mandatory sinks plus a filesystem `WorkspaceLayout`; `SessionBackend` combined core, extension, UI, command, and plan methods in one trait.
   - `SessionExtensions` wrapped a single `Option<Arc<dyn ExtensionRuntimeHost>>` with overlapping injection paths in `loom-runtime`. The workspace had only one production `ExtensionHostFactory` (`LoomScriptHostFactory`): there was no reusable static Rust host, no composite multi-runtime host, and `loom-ext-rpc` had zero workspace callers, implemented neither `ExtensionRuntimeHost` nor `ExtensionHostFactory`, and covered only 3 of 22 capabilities.
   - UI document and descriptor schemas were duplicated between `loom-ext` and `loom-protocol`, bridged via JSON round-trips, and had diverged (`parse_client_ui_capabilities` was fail-open in `loom-ext` vs fail-closed in `loom-protocol`).

3. **Critical isolation, security, lifecycle, and concurrency defects persisted across the stack.**
   - **Subagent side-effect leakage**: legacy `ExtensionContext::scoped` replaced only `scope` and `nested_tool_executor`; child `entry_sink`, `session_control_sink`, `input_sink`, `model_job_sink`, `ui_broker`, `workspace` (ignoring worktrees), and `provider_headers` still targeted the root session.
   - **Lifecycle and reload races**: `session_start` fired before `set_snapshot()` on both initial load and reload (breaking `request_input`, jobs, controls, and nested tools inside `session_start` with `not loaded` or `stale extension generation`); reload dropped outgoing bus events before advancing the generation; `agent_settled` fired without checking idle state; `job_records` leaked across session switches; transient refusals were permanently cached in `receipts`; `reset_to_new_session` bypassed `SessionMutation::Switch`.
   - **Security and integrity defects**: `withdraw_ui_resource` did not verify URI extension ownership; `append_extension_content` allowed Lua to spoof `source = "system"` and `trust = "trusted"`; `loom-packages` allowed registry dependency confusion on `update()`, in-place linked-package capability escalation bypassing consent, lacked cross-process file locking, skipped `resolve_dependency_order()` on production paths, followed symlinks before `validate_package` in `inspect`, and had unverified structural-only provenance.
   - **Runtime instability**: the single shared Lua actor deadlocked on `ctx.wait_for_idle()`, broke concurrent `LuaProvider` streams during nested `execute_tool()`, ignored `CancellationToken` in tools/providers, left orphaned nested tool threads on timeout, allowed global `loom` mutation to hijack `ctx.append_entry`, and shipped a broken `loom-hello` schema (`required = {}` serialized as `{}`). `loom-ext-rpc` deadlocked on grandchild FD inheritance during `shutdown()`/`Drop`, buffered unbounded `stderr`, fatally tore down connections on evicted abandoned IDs, and busy-polled `try_wait` at 200 Hz with 4 OS threads per process.
   - **App-server and TUI drift**: `initialize` failed to intersect `ui_rich_documents`/`ui_resources`; `command/run` left `runtime_state.info` and UI descriptors stale; `ui://` resources had no change events; TUI did not refresh `command/list` after reload and kept subagent-named API symbols.

4. **Secondary hosts could not reuse core capabilities without duplicating `loom-coding-agent`.**
   - `loom-coding-agent` trapped reusable host capabilities (`builtin_policy.rs`, package management/consent workflows, atomic bundled package materialization, `SkillTool` wiring, `PackageLayer.subagents` recovery, command metadata, host UI descriptor merging, reload provider re-selection).
   - `loom-embed` failed to wire MCP (`SessionOptions.mcp_config` was unreachable), omitted `feature:scripting`, silently disabled preloaded hosts under `not(feature = "scripting")`, leaked `<state_dir>` into `files/search`, required a filesystem `state_dir_name` even for in-memory hosts, and did not drive admitted wake turns in `EmbeddedSession`.
   - Custom permission modes advertised in `BackendCapabilities` were rejected by `loom-runtime`.

Trace example of the previous intrusion and failure:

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

Because these defects stemmed from the shape of the ABI, crate boundaries, and synchronous single-host assumptions, patching around them preserved the underlying bloat. A clean-slate microkernel redesign with no backward-compatibility shims was required.

This note supersedes the extension-host ABI, orchestration, and adapter architecture established in [2026-12-16-scripting-extension-layer.md](2026-12-16-scripting-extension-layer.md), [2026-12-16-lua-extension-v2.md](2026-12-16-lua-extension-v2.md), [2026-12-19-goal-capable-extension-host.md](2026-12-19-goal-capable-extension-host.md), [2026-12-19-plugin-ecosystem-and-secondary-development.md](2026-12-19-plugin-ecosystem-and-secondary-development.md), and [2026-12-21-extension-host-boundary-remediation.md](2026-12-21-extension-host-boundary-remediation.md). Those notes remain active for their non-superseded decisions (`loom-goal` product semantics, Lua API/decision-table rationale, package trust/consent model, `loom-acp`, and protocol/cursor/runtime-convergence invariants).

## Decision

The extension system is rebuilt as a **microkernel architecture** with a pure, zero-I/O ABI (`loom-ext`), a standalone pure UI contract crate (`loom-ui-contract`), an optional composable orchestration host (`loom-ext-host`), three first-class async `RuntimeAdapter` implementations (native Rust, per-extension isolated Lua, and bidirectional out-of-process JSON-RPC), decoupled language-agnostic package tooling (`loom-packages`), and feature-gated `loom-runtime` + `loom-embed` host surfaces. The legacy `host_runtime`, `extension_session`, `ExtensionRuntimeHost`, `ExtensionHostFactory`, `LoomScriptHostFactory`, and `loom_ext::ExtensionUiBroker` transition layers are removed.

Invocation-scoped identity, state, services, and replacement of ambient active-scope recovery are specified by [Execution Context](../../proposed/architecture/2026-12-23-execution-context.md). This note remains authoritative for extension composition, adapter boundaries, and generation lifecycles.

Core design principles:

1. **Zero-extension hosts pay zero cost.** Optional subsystems (`extensions`, `packages`, `mcp`, `app-server`) are Cargo features on `loom-runtime` and `loom-embed` (`default = ["extensions", "packages", "mcp", "app-server"]`, strippable via `--no-default-features`). Hosts running without extensions allocate no `CompositeExtensionHost`, spawn no background OS threads or wake tasks, perform no abandoned-job scans, and advertise `extensions: false`, `plan: false`, and `ui_descriptors: false`.
2. **Capabilities are interfaces, not mandatory sinks.** The ABI replaces the monolithic `ExtensionRuntimeHost` and 9-sink `ExtensionContext` with focused service traits (`SessionLogService`, `SessionControlService`, `InputAdmissionService`, `JobService`, `BusService`, `CacheService`, `NestedToolService`, `UiService`), a central `HostServiceRouter` / `ServiceHandler` dispatch layer, and open host-defined named services. Omitted or narrowed services fail closed deterministically.
3. **One unified async ABI across Rust, Lua, and RPC.** All three runtimes implement `loom_ext::abi::RuntimeAdapter` and compose inside `loom_ext_host::CompositeExtensionHost`. Standard and custom service calls flow through `ScopedServiceRouter`, enforcing generation staleness, capability grants, provenance stamping, resource ownership, and scope isolation once.
4. **Application semantics stay out of harness crates.** `plan_mode`, `mode:plan`, `builtin:` origin prefixes, `main.lua` defaults, `loom:jobs` log namespaces, and `.loom` state-dir literals are absent from harness crate `src/` trees and enforced by `tools/check_boundaries.py`.
5. **No legacy compatibility shims.** Superseded traits, duplicate UI schemas, and legacy `loom-script` / `loom-ext-rpc` host layers are deleted cleanly rather than bridged indefinitely.

## Crate Architecture and Ownership Boundaries

### Dependency DAG

```text
loom-core (pure loop, Tool, Hook, Middleware, ModelProvider, Permission, ContentBlock; zero I/O)
loom-ui-contract (pure serde/thiserror UI docs, descriptors, ui:// declarations, ClientUiCapabilities, ExtensionState; zero loom-core/I/O)

loom-ext (pure zero-I/O extension ABI: loom-core, loom-ui-contract, async-trait, jsonschema, serde/serde_json, toml, tracing)
  - abi::origin: ExtensionId, ExtensionOrigin (Builtin | Extension | Package | Custom)
  - abi::manifest: AbiManifest, ApiVersionRange, DependencySpec, HostCompatibility, parse_abi_manifest_toml, topological_abi_extension_order
  - abi::capability: CapabilitySet, CapabilityGrant, HostCapabilities, STANDARD_CAPABILITIES
  - abi::contribution: ExtensionContribution, ExtensionContributionSet, ToolContribution, NamedMiddleware, AbiCommand, ProviderContribution, ResourceContribution, RpcMethodContribution, custom slots
  - abi::adapter: RuntimeAdapter, AdapterPreview, AdapterGeneration, ExtensionLoadSpec, ExtensionLoadError, LifecycleEvent, BusEnvelope
  - abi::service: HostServiceRouter, ServiceHandler, ServiceCall, ServiceError, standard service traits, InputAdmissionPredicate, UiBrokerBackend
  - abi::scope: AbiExecutionScope, AgentKind, BackgroundWorkSummary, ScopePolicy
  - abi::policy: BuiltinPolicy, BuiltinDisableSet, BuiltinKind
  - abi::runtime_types: ExtensionRuntimeSettings, ExtensionWakeInput, SessionControlRequest

loom-ext-host (optional orchestration host; zero loom-script, loom-app-server, loom-packages, or loom-coding-agent deps)
  - composite: CompositeExtensionHost, CompositeHostBuilder, ExtensionSource, InMemoryExtensionSource, ReloadPolicy, ReloadReport
  - router: ScopedServiceRouter, ScopePolicyResolver
  - static_adapter: StaticRustAdapter, NativeExtension, StaticAdapterGeneration
  - services: DefaultInputAdmissionService, LazyBusService, FsCacheService, MemoryCacheService, ScopedJobService, ScopedUiService

Runtime adapters (each depends on loom-ext, never on loom-runtime or loom-coding-agent):
  - loom-ext-host::static_adapter (native Rust extensions)
  - loom-script::isolated (LuaRuntimeAdapter: per-extension isolated OS thread + mlua VM, built-in loom.json)
  - loom-ext-rpc::adapter (RpcRuntimeAdapter: async Tokio bidirectional JSON-RPC 2.0 adapter)

loom-packages (standalone language-agnostic package manager; zero loom-script, loom-runtime, or loom-app-server deps)
  - Lockfile, PackageManager, PackageValidator, ProvenanceVerifier, StructuralProvenanceVerifier
  - scope_lock (OS advisory locking), SourceOrigin pinning, verify_and_intersect_capabilities
  - PackageWorkflow (reusable install/update/remove/link/rollback/inspect + consent diff)
  - materialize_bundled_package (atomic non-symlink bundled materialization)
  - PackageExtensionSource (implements lockfile-driven extension discovery)

loom-protocol (wire JSON-RPC 2.0 protocol; depends on loom-core, loom-ui-contract)
loom-app-server (depends on loom-protocol; SessionBackend + optional facets in facets.rs)
loom-tui (depends only on loom-protocol + loom-app-client; zero loom-core dependency)

loom-runtime (feature-gated: default = ["extensions", "packages", "mcp", "app-server"])
  - extensions::spec: ExtensionHostSpec, ExtensionAdapterFactory, RuntimeExtensionSource
  - extensions::abi_services: RuntimeExtensionController, RuntimeInputAdmitter, RuntimeJobExecutor,
    RuntimeNestedToolService, RuntimeSessionControlService, RuntimeSessionLogService, RuntimeUiBrokerBridge
  - Custom permission modes supported end-to-end; zero plan_mode references
  - Zero ExtensionController/bus/cache allocation when extensions are disabled or omitted

loom-embed (feature-gated: default = ["extensions", "packages", "mcp", "app-server"], optional "scripting")
  - EmbeddingBuilder::new(workspace) and EmbeddingBuilder::in_memory()
  - ExtensionHostOption::{Default, Disabled, Custom(Box<ExtensionHostSpec>)}
  - with_composite_host, with_extension_host_spec, with_extension_controller, with_extension_features,
    with_custom_permission_modes, with_mcp_config/settings/paths, with_server_config_hook
  - Mirrors disabled extensions in BackendCapabilities; drives wake turns in EmbeddedSession

loom-coding-agent (reference CLI/app only)
  - builtins/abi.rs registers coding-agent built-in metadata (context, plan, ask_user, delegate, skill,
    tool_search, mcp, compaction) via StaticRustAdapter with ExtensionOrigin::Builtin
  - Owns CodingPlanService ("coding.plan") and CodingPlanInputPredicate ("plan_mode_active")
  - default_extension_host_spec() composes coding_builtin_adapter() + LuaRuntimeAdapter + CodingLuaExtensionSource
    with job_log_namespace = "loom:jobs"
  - Uses shared loom_packages::materialize_bundled_package for bundled loom-goal
```

### Layer Ownership and Secondary-Host Control Matrix

| Concern | Owning Crate | How a Secondary Host Enables / Replaces / Disables It |
|---|---|---|
| Core loop, Tool/Hook/Middleware/Provider contracts | `loom-core` | Always present; zero I/O; inject any `ModelProvider`, `Tool`, `Hook`, `Middleware`. |
| Pure UI documents, descriptors, `ui://` declarations | `loom-ui-contract` | Shared leaf types; no core or runtime coupling; disable via `UiService` omission / `BackendCapabilities`. |
| Extension ABI (`RuntimeAdapter`, `HostServiceRouter`, `BuiltinPolicy`, `AbiManifest`) | `loom-ext` | Pure contract crate; implement custom `RuntimeAdapter`, custom named `ServiceHandler`, or custom contribution slots. |
| Multi-runtime orchestration, 3-phase reload, scoped routing, lazy services | `loom-ext-host` | Opt-in via `loom-runtime` feature `extensions`; omit unused services individually; replace any service handler. |
| Lua scripting runtime | `loom-script` | Opt-in adapter registered into `CompositeExtensionHost` / `ExtensionHostSpec`; omit crate for Rust/RPC-only hosts. |
| Out-of-process JSON-RPC runtime | `loom-ext-rpc` | Opt-in adapter registered into `CompositeExtensionHost` / `ExtensionHostSpec`; runs any external language. |
| Package install/lockfile/consent/materializer | `loom-packages` | Opt-in via feature `packages` or direct dep; inject `PackageValidator` & `ProvenanceVerifier`; bypass with custom `ExtensionSource`. |
| App-server protocol & facets | `loom-protocol` / `loom-app-server` | Opt-in via feature `app-server`; implement core `SessionBackend` only, or expose `ExtensionFacet` / `CommandFacet` / `UiFacet` / `ControlFacet`. |
| Plan mode, coding tools, `.loom` default, bundled `loom-goal` | `loom-coding-agent` | Never compiled into harness crates; secondary hosts define their own domain extensions, modes, and state dirs. |

## Core ABI and Service Contracts

### 1. Pure Zero-I/O `loom-ext` ABI

`loom-ext` exports the pure ABI from both `loom_ext::abi::*` and `loom_ext::*` and depends only on `loom-core`, `loom-ui-contract`, `async-trait`, `jsonschema`, `serde`, `serde_json`, `toml`, and `tracing` (enforced by `EXT_ALLOWED_DEPS` in `tools/check_boundaries.py`).

- **Explicit origin**: `ExtensionOrigin` (`Builtin`, `Extension`, `Package`, `Custom`) replaces string-prefix detection (`id.starts_with("builtin:")`).
- **Language-agnostic manifest**: `AbiManifest` carries explicit `runtime`, open `runtime_config` (`serde_json::Value`), and versioned `depends_on: Vec<DependencySpec>` with `topological_abi_extension_order`.
- **Unified async `RuntimeAdapter`**: `preview(specs, capabilities)` returns `AdapterPreview` with both candidate contributions and `ExtensionLoadError` values so `ReloadPolicy` never drops candidate errors. `load_generation(generation, specs, router)` returns an `AdapterGeneration` handling contributions, lifecycle events, bus envelopes, and graceful shutdown.
- **Dual-layer `HostServiceRouter` + standard service traits**: Standard optional services (`SessionLogService`, `SessionControlService`, `InputAdmissionService`, `JobService`, `BusService`, `CacheService`, `NestedToolService`, `UiService`) coexist with open `ServiceHandler` implementations invoked via `ServiceCall`. `ScopedServiceRouter` enforces a single central gate for every call:
  1. Rejects stale generations.
  2. Checks capability grants and per-scope `ScopePolicy` (fail-closed in subagents).
  3. Stamps authoritative provenance (`source = "extension:<id>"`, `trust = Untrusted`) on content/input writes.
  4. Enforces `ui://<extension_id>/...` authority on resource declare/withdraw.
  5. Routes dynamically to the target `call.scope` (session ID, workspace, cancel token).
- **Open contribution slots and middleware identity**: `ExtensionContribution` carries standard fields (`tools`, `hooks`, `middlewares`, `commands`, `providers`, `resources`, `subagents`, `rpc_methods`) plus open custom slots; `NamedMiddleware` preserves explicit middleware identity for declarative `BuiltinPolicy` targeting.

### 2. Multi-Runtime Composition and 3-Phase Atomic Reload (`loom-ext-host`)

`CompositeExtensionHost` coordinates registered adapters under one generation clock:

1. **Stage & Preview**: Discover specs in topological dependency order via `ExtensionSource`, partition by runtime kind, run `adapter.preview(...)`, and apply `ReloadPolicy` (`AllowAllReloadPolicy` / `FailOnAnyErrorPolicy` / custom) with candidate `load_errors` preserved.
2. **Quiesce Outgoing Generation**: Dispatch `session_shutdown` while generation `N` is still active, drain `LazyBusService` before advancing, cancel active jobs for generation `N`, and shut down outgoing adapter generations.
3. **Commit & Activate**: Publish generation `N+1` and sync `ScopedServiceRouter` to `N+1` **before** dispatching `session_start` (`Initial`, `Reload`, or `Switch`), so calls to `request_input`, jobs, controls, and nested tools inside `session_start` succeed cleanly.

### 3. Three First-Class Runtime Adapters

1. **Native Rust (`StaticRustAdapter` in `loom-ext-host`)**: Zero-serialization adapter hosting `NativeExtension` implementations with explicit `ExtensionOrigin`.
2. **Isolated Lua (`LuaRuntimeAdapter` in `loom-script::isolated`)**: Each Lua extension runs in its own OS thread and `mlua::Lua` VM with zero shared mutable globals across extensions. `PreviewRouter` denies service calls during preview. Callbacks honor `CancellationToken`, support async `wait_for_idle` without busy-polling, run nested `execute_tool` through the router with per-call cancellation, ship built-in `loom.json`, validate schemas and empty-table normalization, emit post-mutation events (`session_forked`, `session_tree_navigated`), and enforce `read_only == annotations.read_only_hint`.
3. **Out-of-Process RPC (`RpcRuntimeAdapter` in `loom-ext-rpc::adapter`)**: Implements `RuntimeAdapter` over async Tokio child stdio with a full bidirectional JSON-RPC 2.0 protocol (tools, commands, events, `SUPPORTED_RPC_HOOKS`, middlewares, settled notifications, live `AbiExecutionScope`, `service/invoke` callbacks into `HostServiceRouter`, and `tool/progress`). Each child runs in its own OS process group terminated on shutdown/`Drop`, `stderr` lines are capped (`DEFAULT_MAX_STDERR_LINE_BYTES`), outgoing frames use a bounded channel with a priority lane for `$/cancel`, limits are configurable (`RpcLimitsConfig`), and late responses for evicted abandoned IDs are ignored safely. `PreviewDenyRouter` keeps preview handshakes side-effect-free.

### 4. Decomposed Protocol, App-Server, and UI Contracts

- **`loom-ui-contract`**: Single source of truth for `UiDocument`, `UiNode`, `UiDescriptor`, `UiRenderDescriptor`, `UiResourceDeclaration`, `ClientUiCapabilities` (single fail-closed `parse_client_ui_capabilities`), `ExtensionStateLevel`, and `ExtensionStateStatus`. Consumed by `loom-ext`, `loom-protocol`, `loom-app-server`, `loom-app-client`, and `loom-tui` with zero JSON round-trip bridges and zero `loom-core` dependency in `loom-tui`.
- **Decomposed `SessionBackend` facets (`crates/loom-app-server/src/facets.rs`)**: Optional `ExtensionFacet`, `CommandFacet`, `UiFacet`, and `ControlFacet` traits decouple core session execution from extension, command, UI, and control surfaces.
- **Protocol and TUI fixes**: `initialize` intersects UI capabilities; `SessionEvent::UiResources` reports resource changes; `runtime_state.info` and descriptors refresh synchronously after commands/reload/control ops; namespaced extension RPC (`ext/<id>/<method>`) dispatches through `ExtensionFacet::call_extension_rpc`; `loom-tui` refreshes `command/list` on reload and removes subagent-specific identifiers from generic protocol surfaces.

## Security, Isolation, and Invariant Remediation

| Audit Defect | Owning Layer | Shipped Structural Fix |
|---|---|---|
| Subagent extension sinks target root session & parent workspace | `loom-ext-host` (`ScopedServiceRouter`) + `loom-subagent` | Dynamic per-`AbiExecutionScope` routing (`session_id`, `workspace`); child `ScopePolicy` fails closed on restricted capabilities; child jobs cancel on exit. |
| `session_start` fires before snapshot commit | `loom-ext-host` (`CompositeExtensionHost`) | 3-phase commit updates the published snapshot and router generation before invoking `session_start`. |
| Reload drops bus events from `session_shutdown` | `loom-ext-host` (`LazyBusService`) | Outgoing generation bus events drain before generation advance; lazy Tokio task replaces dedicated OS thread. |
| `agent_settled` fires during active background work/wakes | `loom-ext-host` + `loom-runtime` + `loom-app-server` | `is_idle(session_id)` gate checked before settled dispatch; `EmbeddedSession` drives admitted wake turns. |
| `job_records` leaks across session switch | `loom-ext-host` (`ScopedJobService`) | Records scoped by session and generation, cleared on session switch, configurable `job_log_namespace` (no hardcoded `"loom:jobs"` in harness crates). |
| Transient refusals permanently cached in `receipts` | `loom-ext-host` (`DefaultInputAdmissionService`) | Separates `TerminalRefusal` from `TransientRefusal`; idempotency keys cache only terminal outcomes. |
| Cross-extension `ui://` withdraw & 64 KiB cap | `loom-ext-host` (`ScopedServiceRouter` + `ScopedUiService`) | Central URI authority check (`uri.authority == call.extension_id`); write-time size enforcement. |
| `append_extension_content` provenance spoofing | `loom-ext-host` (`ScopedServiceRouter`) | Unconditionally stamps authoritative `source` and `Untrusted` trust inside the router. |
| `loom-packages` registry hijacking on `update()` | `loom-packages` (`SourceOrigin`) | Records `SourceOrigin` in `packages.lock` so `update()` never switches source kind. |
| Linked package consent bypass | `loom-packages` (`link.rs`) | `verify_and_intersect_capabilities` intersects runtime manifest capabilities with locked consented baseline. |
| `loom-packages` OS lock, symlink TOCTOU, dependency order, provenance, `runtime != "lua"` | `loom-packages` | `scope_lock` advisory locking, tree validation before manifest read, topological ordering, `PackageValidator` delegation (no hardcoded `"lua"`), `ProvenanceVerifier` trait, `materialize_bundled_package`, and `PackageWorkflow`. |
| `loom-runtime` custom permission modes rejected & `plan_mode` leaked | `loom-runtime` + `loom-coding-agent` | `plan_mode` removed from `loom-ext`, `loom-ext-host`, and `loom-runtime`; custom permission modes flow through host config; coding-agent owns `CodingPlanService` and `CodingPlanInputPredicate`. |
| `loom-embed` MCP, `feature:scripting`, `without_extensions()`, in-memory mode | `loom-embed` | Exposes `with_mcp_config`/`with_mcp_settings`/`with_mcp_config_paths`, `with_extension_features`, `with_server_config_hook`, `with_composite_host`, `EmbeddingBuilder::in_memory()`; mirrors disabled extensions in `BackendCapabilities`. |
| `tools/check_boundaries.py` blind spots | `tools/check_boundaries.py` | Parses `[dependencies.<crate>]` sub-tables; enforces allowlists/forbidden edges for `loom-core`, `loom-ext`, `loom-ui-contract`, `loom-ext-host`, `loom-packages`, `loom-app-server`, `loom-ext-rpc`, `loom-protocol`, `loom-tui`, `loom-runtime`, `loom-embed`; scans harness `src/` for `.loom`, `loom ext`, `loom: `, `loom:jobs`, `plan_mode`/`mode:plan`, `main.lua`, and `builtin:` with an empty `SOURCE_ALLOWLIST`. |

## Alternatives considered

### Why not incremental patching on top of the current `ExtensionRuntimeHost`?
Incremental patching was rejected because the core problems — non-feature-gated dependency bloat, synchronous `ExtensionHostFactory`, the 21-method `ExtensionRuntimeHost` and 9-sink `ExtensionContext`, single-host `SessionExtensions`, shared global Lua VM, and disconnected 3-capability `loom-ext-rpc` — were baked into the existing ABI. Patching around them would add compatibility shims and conflict-resolution layers (like the overlapping extension hooks in `loom-runtime`) while leaving secondary hosts burdened by coding-agent and Lua assumptions.

### Why not collapse extensions into minimal construction-time `loom-core` plugins without a host runtime?
Stripping out lifecycle, reload, jobs, bus, cache, and UI services entirely would force every host that wants stateful/autonomous plugins (such as `loom-goal` or multi-step assistant skills) to reimplement generation safety, job durability, input admission, and UI mediation from scratch. The microkernel split gives minimal hosts zero-cost simplicity (by omitting `loom-ext-host` or individual services) while keeping reusable, audited orchestration available opt-in.

### Why not merge `loom-ext`, `loom-packages`, `loom-script`, and `loom-ext-rpc` into a single monolithic `loom-plugin` crate?
A single crate weakens compile-time boundary enforcement and makes it harder for secondary hosts to implement custom runtimes or consume pure contracts without pulling transport, VM, or package-manager dependencies. Separate focused crates with strict `check_boundaries.py` rules keep dependency edges explicit and enforceable in CI.

### Why not drop Lua or drop RPC, or switch to WASM Component Model now?
- Dropping Lua breaks `extensions/loom-goal` and lightweight zero-process-overhead scripting.
- Dropping RPC locks out Python/TypeScript/Go ecosystems and process-level fault isolation.
- Replacing both with WASM Component Model introduces heavy toolchain, guest-binding, and async/WIT maturity risk before the host ABI itself is stabilized. Keeping Rust + Lua + RPC on one clean `RuntimeAdapter` ABI solves current needs and leaves room to add a `WasmAdapter` later without changing `loom-ext` or `loom-runtime`.

### Why not keep `loom-ext` free of open dynamic services (typed standard services only) or drop typed Rust traits for pure JSON?
- Restricting `HostService` to a closed standard set forces secondary apps to either patch harness crates for domain features (repeating the `plan_mode` leak) or bypass capability/scope governance entirely.
- Dropping typed Rust traits for pure JSON penalizes Native Rust extensions and `loom-coding-agent` built-ins with unnecessary serialization and loses compile-time safety. The dual-layer model (typed standard traits + central `ServiceInvoke` dispatch + open named services) gives Rust zero-overhead safety while giving Lua and RPC a single audited bridge.

### Why not merge `loom-embed` into `loom-runtime`?
`loom-runtime` is the modular assembly layer where advanced hosts wire custom stores, services, and servers directly; `loom-embed` is the opinionated builder facade with ergonomic defaults for secondary apps. Keeping `loom-embed` as a thin, tested facade (now with working MCP, feature parity, and workspace-less mode) avoids bloating `loom-runtime` with high-level convenience APIs while still giving embedders a simple single entry point.

### Why not mandate built-in ed25519 signing or full `ui://` iframe `postMessage` and TUI theme rendering in this redesign?
- Hardcoding one cryptographic PKI/trust-root in `loom-packages` prematurely constrains enterprise and custom hosts; shipping a pluggable `ProvenanceVerifier` trait with fixed lockfile/consent/source-pinning invariants closes immediate supply-chain gaps while remaining host-extensible.
- Full `ui://` payload transport/`postMessage` and a TUI custom theme engine are presentation-layer expansions orthogonal to the microkernel boundary; fixing `ui://` ownership, capability intersection, and live declaration events closes the contract defects without delaying the core architectural rewrite.

## Consequences

- **Cleaner crate boundaries and zero-extension builds**: `loom-ext` and `loom-ui-contract` are pure zero-I/O leaf crates; `loom-runtime` and `loom-embed` compile cleanly with `--no-default-features` without `loom-ext-host`, `loom-packages`, `loom-mcp`, or `loom-app-server`.
- **Single security and lifecycle enforcement point**: Capability checks, stale-generation rejection, provenance stamping, `ui://` ownership, and subagent scope narrowing live once in `loom-ext-host::ScopedServiceRouter` rather than being duplicated across adapters.
- **Per-extension Lua VM memory cost**: Each loaded Lua extension owns a dedicated OS thread and `mlua::Lua` VM (trading higher per-extension memory for global-state isolation, non-blocking concurrency, and clean cancellation).
- **Bidirectional RPC latency and reentrancy**: Hooks, middlewares, and `service/invoke` callbacks over `loom-ext-rpc` incur IPC round-trips; async Tokio multiplexing with per-call deadlines and prioritized `$/cancel` contains deadlock risk, while latency-sensitive hooks remain best suited for native Rust or Lua.
- **Feature-matrix maintenance**: Cargo features on `loom-runtime` and `loom-embed` require explicit feature-combination build/test coverage so disabled paths do not rot.
- **Breaking API change**: Removing `ExtensionRuntimeHost`, `ExtensionHostFactory`, `LoomScriptHostFactory`, `extension_session`, `host_runtime`, and `loom_ext::ExtensionUiBroker` breaks out-of-tree consumers pinned to the pre-redesign traits; this was knowingly accepted to keep a single clean ABI with no legacy transition layer.

## Verification

- `loom-ext`, `loom-ui-contract`, and `loom-ext-host` unit and integration tests cover ABI manifests, capability grants, topological ordering, 3-phase reload ordering, `ScopedServiceRouter` isolation/provenance/ownership, `DefaultInputAdmissionService` terminal vs transient refusal caching, `LazyBusService` draining, `ScopedJobService` session scoping, and `ScopedUiService` caps.
- `loom-script` tests cover `LuaRuntimeAdapter` isolated VMs, `PreviewRouter`, cancellation, `wait_for_idle`, nested tool execution, `loom.json`, schema validation, and `read_only` consistency.
- `loom-ext-rpc` tests cover `RpcRuntimeAdapter` bidirectional tools, commands, hooks, middlewares, `service/invoke`, process-group shutdown, bounded `stderr`, prioritized `$/cancel`, and evicted abandoned IDs.
- `loom-packages` tests cover `SourceOrigin` pinning, `verify_and_intersect_capabilities`, `scope_lock`, symlink-safe `inspect`, dependency ordering, `PackageValidator` delegation for non-Lua runtimes, and `materialize_bundled_package`.
- `loom-embed/tests/{app_server,boundaries,embedding,extension_host,extension_ui,multi_runtime_composite,phase4_embed,settled}.rs` and `loom-secondary-host/tests/{boundaries,extension_host,goal_extension,microkernel_secondary_host,runtime_session}.rs` cover workspace-less in-memory hosts, feature-gated builds, custom permission modes, composite multi-runtime hosts, and coding-agent-free secondary hosts.
- `python3 tools/check_boundaries.py`, `python3 tools/check_file_size.py`, `python3 tools/verify_agent_notes.py`, and `python3 -m unittest discover -s tools/tests -p 'test_*.py'` pass with an empty `SOURCE_ALLOWLIST`.

## Deferred

- **Coding-agent built-in body migration**: `crates/loom-coding-agent/src/builtins/abi.rs` registers all 8 coding-agent built-ins (`context`, `plan`, `ask_user`, `delegate`, `skill`, `tool_search`, `mcp`, `compaction`) through `StaticRustAdapter` with explicit `ExtensionOrigin::Builtin` metadata and ships `CodingPlanService` / `CodingPlanInputPredicate`, while `build_contributions()` currently returns empty contributions and the runtime tool/hook/middleware/command bodies remain wired through `RuntimeHooks`. Moving those bodies into `NativeExtension::build_contributions` is deferred.
- **Default Cargo features on `loom-runtime` / `loom-embed`**: Both crates keep `default = ["extensions", "packages", "mcp", "app-server"]` for ergonomic full-featured usage; minimal hosts opt out via `--no-default-features` and enable only needed features.
- **WASM runtime, cryptographic PKI trust roots, and rich `ui://` `postMessage` rendering**: Deferred as noted in `## Alternatives considered`.
