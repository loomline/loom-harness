# Extension System Architecture in `loom-harness`

English | [中文](zh/extension-system.md)

> Companion design records: [2026-12-21-microkernel-extension-architecture-redesign.md](../.agents/notes/implemented/architecture/2026-12-21-microkernel-extension-architecture-redesign.md), [2026-12-19-plugin-ecosystem-and-secondary-development.md](../.agents/notes/implemented/architecture/2026-12-19-plugin-ecosystem-and-secondary-development.md); incremental contracts: [execution-context](../.agents/notes/implemented/architecture/2026-12-23-execution-context.md), [hooks-system](../.agents/notes/implemented/architecture/2026-12-23-hooks-system.md), [middleware-system](../.agents/notes/implemented/architecture/2026-12-23-middleware-system.md), [approval-system](../.agents/notes/implemented/architecture/2026-12-23-approval-system.md), [background-tasks](../.agents/notes/implemented/architecture/2026-12-23-background-tasks.md), [context-engineering-system](../.agents/notes/implemented/architecture/2026-12-23-context-engineering-system.md).
>
> Cross-cutting plan: [System Optimization Plan](system-optimization-plan.md) · Persistence: [Session Persistence](session-persistence.md)
>
> Status: the microkernel extension architecture and completion contracts are implemented. The pure ABI (`loom-ext`), the composite extension host (`loom-ext-host`) with single-load three-phase atomic reload (`PreparedReload`, `StagingRollbackGuard`, synchronous in-memory commit before broker notifications) and production `CallLease` enforcement, the three runtime adapters (native, Lua, RPC — with shared `loom_ext::abi::wire` decision contracts, `RuntimeSupportMatrix` fail-at-load validation, `api_version_range` checks, `tool_groups`, `prompt_sections`, `mcp_servers`, `custom_points`, `command/complete`, and structured `{ suspend = ... }` tool suspension), the declarative package system (`loom-packages`) with pure resource package decoupling and single-pass `package_tree_manifest` per-file SHA-256 integrity, all 16 standard host services, persistent tool suspension resume, declarative settle boundary (`Hook::before_settle` + `PendingBoundaryEntry` + cross-wake budget), host-registered custom points, and `loom-runtime` host assembly have landed. Advanced package ecosystem features, the MCP 2026-07-28 stateless upgrade, and `loom-coding-agent` built-in migration to `NativeExtension` remain **Deferred / Future Track** ([System Optimization Plan §6](system-optimization-plan.md#6-deferred--future-track)); each section notes its status.

The reusability of an agent harness is ultimately decided by its extension boundary. If new capabilities can only be added by modifying the core loop or the reference host, every future application (voice assistant, personal assistant, domain service, background daemon) has to fork the harness; if extensions can do anything, hosts cannot reason about security, lifecycle, or composability.

`loom-harness`'s answer is to place the extension system at the microkernel layer: `loom-core` keeps only the minimal loop and provider-agnostic contracts, while capabilities, adapters, distribution packages, and host assembly live in peripheral crates. Extensions, packages, hooks, commands, skills, and tools are not per-host special cases. They are **plugins (extensions)** under one shared contract.

The central rule is:

> Extensions touch the runtime only through **contributions**, **capability-gated host services**, and **immutable generations**. Plugins cannot become an entry point for special cases, and hosts cannot break the plugin boundary for the sake of one application; extension contributions never automatically become model context.

---

## 1. Why a Unified Extension System Is Necessary

Consider a future voice host: no workspace, no plan mode, only local Rust tools and one out-of-process RPC extension; no MCP, no package management, no coding agent:

```text
Voice host starts (workspace-less, Rust + RPC plugin)
  -> wants to enable extensions only, without constructing any unused subsystem
  -> an extension reads the session, writes state, and requests a model completion during a tool call
  -> one extension is reloaded mid-flight; another extension's in-flight call must not cross identities or be killed by mistake
  -> an extension tool spawns a background task; task state is recoverable and capability-scoped
  -> a subagent inherits the parent policy and keeps narrowing; it cannot obtain the parent's UI and approval authority
```

Without a shared extension contract, every host reimplements discovery, validation, trust, lifecycle, capability checks, and behavioral alignment across the Lua/RPC/native runtimes. The result is not a local defect but six classes of architectural problems:

1. **Boundary erosion.** Application concepts (`.loom`, `plan_mode`, `mode:plan`, the `builtin:` prefix, the `main.lua` default entry, the `loom:jobs` log namespace) leak into harness crates; a host's zero-extension path still constructs the extension runtime, scans jobs, and pays for unused dependencies.
2. **Multi-runtime drift.** Native, Lua, and RPC each invent their own capability sets, hook support, decision formats, and cancellation semantics; the same extension behaves differently when moved to another runtime.
3. **Implicit scope and identity.** A mutable `active_scope` and the heuristic "pick the deepest active call" let parallel tool calls, subagents, and RPC callbacks cross identities.
4. **Lifecycle races.** `session_start` runs before the snapshot, reload drops bus events of the old generation, and a failed candidate load can clear extensions that are still running.
5. **Capability conflated with trust.** Either there are no capability declarations (plugins inherit all host permissions) or capability tokens are treated as a sandbox; neither satisfies consent, attribution, and least privilege at the same time.
6. **Distribution and supply-chain gaps.** Install-time scripts, missing digests or lockfiles, silent privilege expansion on upgrade, symlink escapes, and version constraints that are written but never compared.

The extension system solves these six classes through a unified ABI, a composite host, three adapters, a language-agnostic package system, and host assembly.

### Relationship to existing extension seams

This document describes the implemented extension architecture, not a second parallel mechanism:

- `loom-ext` ([`crates/loom-ext/src/abi`](../crates/loom-ext/src/abi)) currently provides pure zero-I/O contracts for manifest, capability, scope, contribution, adapter, service, and policy.
- `loom-ext-host` ([`crates/loom-ext-host/src`](../crates/loom-ext-host/src)) provides the three-phase atomic reload of `CompositeExtensionHost`, `ScopedServiceRouter`, `StaticRustAdapter`, and the standard host services.
- `loom-script` (Lua) and `loom-ext-rpc` (out-of-process JSON-RPC) are two adapters on the same `RuntimeAdapter` contract; native Rust registers compile-time extensions through `StaticRustAdapter`.
- `loom-packages` provides language-agnostic sources, validation, lockfile, digests, consent, dependencies, rollback, and local links.
- `loom-runtime` provides generic host assembly through `ExtensionHostSpec`, `RuntimeExtensionController`, and session hooks; `loom-embed`, `loom-coding-agent`, and external secondary hosts only enable, replace, or disable it.
- Execution context, [hooks](hooks.md), [middleware](middleware.md), [approval and permissions](approval.md), [background tasks](background-tasks.md), [context engineering](context-engineering.md), [tools/skills/MCP](tools-skills-mcp.md), and [subagents](subagent.md) define the shared semantics that cut across these extension seams. This document adds the unified extension model that spans all of them.

---

## 2. Four Interaction Planes

Only by distinguishing four kinds of interaction does the extension system avoid degenerating into "one omnipotent plugin context object".

| Plane | Contents | Rules | Model visibility |
| :--- | :--- | :--- | :--- |
| **Contribution plane** | tools, hooks, middlewares, commands, providers, resources (skills/prompts/themes), subagents, RPC methods, session mutations, resource discovery hooks, UI descriptors/resources | Enters the catalog and catalog generation; `ToolOrigin`, provenance, and `ui://` authority are stamped by the host | Explicit projection only |
| **Service plane** | `session_log`, `session_control`, `input_admission`, `nested_tool`, `ui`, `bus`, `cache`, `jobs`, `subagent`, `timer`, `board`, `artifacts`, `tasks`, `tool_catalog`, `tool_control`, `model_control` | Calls carry a host-minted `CallLease` (enforced in production by `CompositeHostBuilder`); `ScopedServiceRouter` checks generation, cancellation, lease, service availability, capability, scope policy, provenance, and `ui://` ownership in order | Never enters automatically |
| **Control plane** | extension identity, generation, reload, cancellation, deadline, scope, discovered source | Immutable generation; atomic swap-in; anything stale fails closed | Never enters |
| **Distribution plane** | manifest, package, digest, lockfile, consent, dependencies, provenance, registry/marketplace | Declarative; no code execution at install time; consent by exact capability diff | Never enters |

The four planes answer four questions:

- **Contribution:** "What can this extension provide to the runtime?"
- **Service:** "What is this extension allowed to call on the host?"
- **Control:** "Which generation and which call does this callback belong to, and when does it expire?"
- **Distribution:** "Where did this package come from, who verified it, and which capabilities were consented to?"

State written by tools, content produced by hooks, and skills and resources registered by extensions never appear in the prompt automatically. Context engineering must project them deliberately, or a later tool reads them and returns them selectively; conversely, transcript compaction does not clear extension state, and reload does not rewrite canonical history.

---

## 3. Core Model: Extensions, Contributions, Adapters, and Generations

### 3.1 Structural overview

```mermaid
flowchart TD
    P["loom-packages: sources, validation, lockfile, consent, rollback"] --> D["Discovery and validation (ExtensionSource)"]
    D --> L["ExtensionLoadSpec: id, origin, manifest, root, config, consented capabilities"]
    L --> H["CompositeExtensionHost: single generation clock, three-phase atomic reload"]
    H --> N["Native adapter (compile-time Rust)"]
    H --> LU["Lua adapter (dedicated OS thread + isolated VM)"]
    H --> R["RPC adapter (child-process JSON-RPC)"]
    N --> C["ExtensionContribution set"]
    LU --> C
    R --> C
    C --> RT["loom-runtime: catalog, hooks, middleware, resources, commands"]
    C --> SR["ScopedServiceRouter"]
    SR --> SVC["Host services: session_log / jobs / bus / ui / tasks ..."]
    RT --> S["RuntimeSession / host"]
    SVC --> S
    H --> CV["Lifecycle and bus events (dispatched per generation)"]
    CV --> LU
    CV --> R
    CV --> N
```

`loom-ext` is a pure ABI and performs no I/O; `loom-ext-host` is an optional orchestration layer that does not depend on scripting, packages, app-server, or the coding agent; adapters do not depend on the runtime or a specific host; `loom-packages` is language-agnostic. The composition order is decided by the host through `ExtensionHostSpec`, and the disable switch takes precedence over injection and preloading.

### 3.2 Extension identity and manifest

`ExtensionId` is limited to ASCII alphanumerics and `-_.`, forbids leading/trailing dots and `..`; `ExtensionOrigin` distinguishes `Builtin`, `Extension(id)`, `Package(id)`, and `Custom(id)` and converts to `ToolOrigin` for catalog and approval use. The manifest is declarative and statically parseable:

```toml
id = "acme.search"
name = "acme-search"
version = "0.2.0"
api_version = "1"
runtime = "rpc"
entry = "main.py"
requires = ["tool:register", "event:subscribe", "session:write"]
optional_requires = ["model:call"]
config_schema = "config.schema.json"
depends_on = [{ name = "acme-base", version_req = "^1.2" }]
order = 10
```

Validation before loading:

- Paths must be relative, must not contain `..`, and must not escape the extension root; symlinks are skipped or rejected per policy;
- If `sha256` is declared, it must be 64 hex characters and match the digest of the entry file;
- `api_version` (integer or range) and `host_compat` (`min_host_version`/`max_host_version`/`max_api_version`) must be compatible with the host;
- `depends_on` must not contain duplicates or cycles; topological ordering fails closed deterministically by `(order, name, id)`;
- `config_schema` is validated strictly as a closed-object schema; unknown keys fail closed;
- When `runtime` is absent, the host `default_runtime` is used; the adapter must reject a mismatched runtime at handshake.

> Deferred / Future Track: full semver solving for `depends_on.version_req` in topological sorting, resolution, and updates is deferred ([System Optimization Plan §6](system-optimization-plan.md#6-deferred--future-track)); currently only non-emptiness is checked.

### 3.3 Contribution model

One successful load produces a single `ExtensionContribution` set consumed uniformly by the host:

| Contribution slot | Contents | Host handling |
| :--- | :--- | :--- |
| `tools` | `ToolSpec`, execution mode, timeout, readability, annotations, exposure, namespace, loadout metadata | Enters the tool catalog; `read_only` must match `annotations.read_only_hint`; `ToolOrigin` is host-stamped; per-turn `ToolLoadout` can only narrow |
| `tool_groups` | `ToolGroupContribution` (`name`, `description`, `tools`, `default_active`) | Gated by `tool:register`; merged into session tool groups for progressive activation |
| `prompt_sections` | `PromptSectionContribution` (`id`, `title`, `content`, `priority`, `cacheable`) | Gated by `prompt:modify`; merged into system prompt assembly |
| `mcp_servers` | `McpServerContribution` (`name`, `config` JSON object) | Explicit opt-in `mcp:register` (omitted from `STANDARD_CAPABILITIES`); untrusted project extensions skipped; credential headers/`env_allowlist`/`${VAR}` expansions rejected via `validate_project_override`; `trust_annotations = false` unconditionally forced; duplicate/namespace collisions fail closed |
| `input_admission_predicates` | `Arc<dyn InputAdmissionPredicate>` | Gated by `input:admit`; atomically installed into `DefaultInputAdmissionService` on commit |
| `hooks` | `HookContribution { hook, registration, points }` where `HookRegistration` has `{ name, stage, once, timeout, scope, point }` (no `matcher` field) | Gated by `hook:register` plus data-plane capabilities; wrapped in `FilteredPointHook` so undeclared points are no-ops |
| `middlewares` | named around-advice extensions (`model_call`, `tool_call`, `compaction`, `system_prompt`) | Gated by `middleware:register`; validated against adapter `RuntimeSupportMatrix` |
| `commands` | `RichCommandSpec` (`name`, `description`, `argument_hint`, `output_mode`, `action`, `hidden`, `overrides_local`, `has_completions`, `keybinding_hint`) | Enters unified `CommandRegistry` and protocol descriptors (`output_mode` maps into `CommandRunResult.output_action`); dynamic completions served via `AbiCommand::complete` / `command/complete`; advisory `KeybindingHint` never overrides user/reserved bindings; reserved `skill:` prefix is rejected with a diagnostic |
| `providers` | model providers (subject to runtime support constraints) | Gated by `provider:register`; chosen by the host; extension-provider precedence over built-in/configured providers is decided by the host |
| `resources` | skills (aligned metadata + bounded `virtual_resources`), prompts, themes (`ThemeDescriptor`), and `ResourceKind::Custom(String)` (`ResourceSet.custom` with `ResourceFilterSet` support) | Gated by `skill:register` / `template:register` / `theme:register` (or umbrella `resource:register`; custom kinds require `resource:register`) and project trust; skills validated through `loom_resources::SkillBuilder`; merged with disk and package resources in scoped precedence order with collision diagnostics |
| `subagents` | subagent definitions | Merged into definition sources after `subagent:register` capability check (builtin < extension/package < user < project) |
| `rpc_methods` | `ext/<id>/<method>` custom methods | Dispatched atomically via `CompositeExtensionHost::invoke_extension_rpc` (single read lock for generation, contribution, and `effective_grants`, plus `required_capability`, `ScopePolicy`, and guarded `CallLease`) |
| `session_mutations` | `session_before_switch\|fork\|tree` | Vetoable, fail closed in registration order |
| `resource_discovery_hooks` | dynamic discovery of skills/prompts/templates/themes (supported on native, Lua, and RPC) | Registration requires `hook:register`; emitted items are checked per kind against `skill:register`/`template:register`/`theme:register`/`resource:register`, validated through `SkillBuilder`, skipped for untrusted project extensions, and dropped for skills when `skills_enabled = false` |
| `compaction_handler` | `AbiCompactionHandler` (request/result messages, trigger, instructions) | Gated by `compaction:register`; supported by native and RPC adapters (Lua `support_matrix()` sets `supports_compaction_handler = false` and rejects `compaction:register` at load) |
| `custom_points` | `CustomPointContribution` targeting host-registered `CustomPointDescriptor` | Gated by `hook:register` plus descriptor `required_capability`; validated against `RESERVED_BUILTIN_EVENT_NAMES`, host registry, and JSON Schemas; dispatched via `CompositeExtensionHost::dispatch_custom_point` |
| `ui` | descriptors (incl. `UiRenderSlots`) and session-scoped `ui://` resource declarations | Protocol descriptors + text fallback; `ui://` authority must equal the extension id; cleaned up on close/reload |

Contribution validation happens at load time: non-empty tool/command/middleware/RPC names, tool `read_only` consistency, `ui://` ownership, non-empty session mutation declarations. Contributions missing a required capability are rejected and never partially take effect.

### 3.4 Unified adapter contract

All runtimes implement the same `#[async_trait]` `RuntimeAdapter`:

```rust
#[async_trait]
pub trait RuntimeAdapter: Send + Sync {
    fn runtime_kind(&self) -> &str;

    fn support_matrix(&self) -> RuntimeSupportMatrix {
        RuntimeSupportMatrix::full()
    }

    async fn preview(
        &self,
        specs: &[ExtensionLoadSpec],
        host_capabilities: &BTreeSet<String>,
    ) -> Result<AdapterPreview, LoomError>;

    async fn load_generation(
        &self,
        generation: u64,
        specs: &[ExtensionLoadSpec],
        host_capabilities: &BTreeSet<String>,
        router: Arc<dyn HostServiceRouter>,
    ) -> Result<Box<dyn AdapterGeneration>, LoomError>;

    async fn load_generation_with_scope(
        &self,
        generation: u64,
        specs: &[ExtensionLoadSpec],
        host_capabilities: &BTreeSet<String>,
        router: Arc<dyn HostServiceRouter>,
        _scope: &AbiExecutionScope,
    ) -> Result<Box<dyn AdapterGeneration>, LoomError>;

    async fn load_generation_with_leases(
        &self,
        generation: u64,
        specs: &[ExtensionLoadSpec],
        host_capabilities: &BTreeSet<String>,
        router: Arc<dyn HostServiceRouter>,
        scope: &AbiExecutionScope,
        _leases: &BTreeMap<String, CallLease>,
    ) -> Result<Box<dyn AdapterGeneration>, LoomError>;
}
```

- `support_matrix()` returns a machine-checkable `RuntimeSupportMatrix` (`supported_hooks`, `supported_middlewares`, feature booleans for providers/resources/subagents/session_mutations/rpc_methods/compaction_handler/mcp_servers/custom_points, and `unsupported_capabilities`). `CompositeExtensionHost` checks both capabilities and contributed hooks/middlewares/custom points against this matrix before committing a generation, failing at load for unsupported items.
- `preview` must be **lazy**: it does not run lifecycle callbacks, produces no side effects, and the service router is deny-all; it only returns candidate contributions and load diagnostics.
- `AdapterGeneration` carries `generation`, `contributions`, `load_errors`, `set_active_scope` / `set_active_view`, `scoped_contributions`, `with_call_lease` / `with_call_leases`, `set_generation_leases`, `take_runtime_errors`, `dispatch_lifecycle` / `dispatch_lifecycle_with_leases`, `dispatch_bus` / `dispatch_bus_with_leases`, and `shutdown`.
- Lifecycle events cover session start/shutdown/fork/tree navigation, agent and turn, model, tool, `SystemPromptAssembled`, `AgentSettled`, `ExtensionInputResult`, `ModelComplete`, `SubagentSpawned`/`SubagentProgress`/`SubagentEnded`, `BoardPosted`, `TimerFired`, `TaskSpawned`/`TaskProgress`/`TaskEnded`, and `Custom`.
- `CompositeExtensionHost::partition_and_validate` calls `AbiManifest::check_api_version(ABI_API_VERSION)` (using `api_version_range` when declared) uniformly across all three adapters before invoking `load_generation_with_leases`.
- The three adapters share one capability model, scope semantics, and `loom_ext::abi::wire` decision contracts; unsupported contributions/points are rejected at load/handshake, never silently downgraded.

### 3.5 Generation

`CompositeExtensionHost` holds the single monotonically increasing generation clock. One load/reload produces one **complete and immutable** generation:

1. **Prepare (`prepare_reload` / `prepare_reload_inner`).** Acquires `OwnedMutexGuard` over `reload_lock`, discovers and partitions specs **once** by `manifest.runtime` or `default_runtime` (no double `preview + load`), validates `manifest.validate()`, `manifest.check_api_version(ABI_API_VERSION)`, and `RuntimeSupportMatrix`, computes candidate capability grants (including `optional_requires` when runtime-supported, host-supported, and consented), stages `candidate_host_caps`, isolates staged UI writes in `ScopedUiService`, loads the candidate generation once via `load_generation_with_leases`, validates contributions centrally (`validate_contribution_capabilities` + `validate_custom_point_registry`), wraps hooks in `FilteredPointHook`, mints generation-scoped leases via `set_generation_leases` / `with_call_leases`, and applies `ReloadPolicy`. Returns a `PreparedReload` carrying candidate `&ExtensionContributionSet` so the runtime can run candidate `resource_discovery` hooks read-only, merge resources, select providers, call pre-commit `on_reloaded`, and validate agent rebuild before touching the live generation.
2. **Abort on failure (`abort_reload`).** If any step before commit fails (manifest, resource merge, provider selection, `on_reloaded`, or agent rebuild), `abort_reload(prepared).await` tears down candidate RPC child processes and Lua VMs, revokes staged grants/leases/jobs/timers, and drops staged UI entries. Both `StagingRollbackGuard` (during `prepare_reload_inner` awaits) and `PreparedReload::drop` provide a synchronous `Drop` backstop revoking router grants/leases, cancelling candidate timers, discarding staged UI, and spawning async adapter teardown while keeping the reload lock held. The **old generation, old resources, old `host_capabilities`, and old UI stay active** without split-brain, and the error propagates via `Result`.
3. **Commit (`commit_reload`).** Quiesces the old generation (`session_shutdown(Reload)`, bus drain, old job cancellation, old timer cancellation, old UI cleanup, adapter shutdown) and revokes old leases, then performs a **synchronous atomic in-memory commit** with zero `.await` points across: UI store commit (`commit_generation_store`), host capabilities swap, `admission.set_extension_predicates(...)`, `router.sync_generation(...)`, and `active` snapshot swap. Only after the in-memory commit completes does it run async broker UI notifications (`apply_broker_plan`), `session_start`, and cancelled-job notifications. In `loom-runtime`, pre-commit `on_reloaded` must avoid mutating live host state; post-commit host mutations run in `on_committed`.

The generation clock is the sole invalidation criterion: any callback, service call, or continuation holding an old generation fails with `stale extension generation`; late bus events, late job results, and old UI descriptors do not affect the new generation. Cancellation and timeouts are bound to generation and call identity (see §4). Reload is triggered by session methods, `extension/reload`, REPL boundaries, and `ExtensionLoadPolicy` carrying source fingerprints.

---

## 4. Unified Execution Semantics

Extension callbacks are themselves part of the execution context. A mutable ambient scope immediately breaks here:

```text
Model calls two tools in parallel
  -> tool A triggers an RPC extension callback, tool B triggers another callback of the same extension
  -> if the adapter only knows "the most recently written active_scope", both callbacks cross session/operation identity
  -> after tool A requests approval and resumes, the old callback may still write the session with a stale scope
```

The execution contract matches the [execution context architecture](execution-context.md):

- Every tool, hook, middleware, command, and lifecycle callback gets an **explicit per-call ABI view** and a unique call identity; the identity includes `session_id`, `branch_id`, `agent_id`, `invocation_id`, and at operation level also `operation_id` and `parent_operation_id`.
- Extension calls into host services carry an opaque **`CallLease`**, enabled unconditionally in production by `CompositeHostBuilder::build()` (`router.set_require_call_leases(true)`). The host mints an unpredictable token bound to `(extension_id, generation, session_id, invocation_id, operation_id, scope)` and accepts it only from that extension until expiry, cancellation, or revocation. `ScopedServiceRouter` validates the lease and overwrites `call.scope` with the lease's authoritative scope.
- `StaticRustAdapter` isolates concurrent native calls using task-local lease scoping (`static_lease_wrappers.rs` / `SCOPED_NATIVE_LEASES`) so concurrent scopes and custom-point dispatches never mutate or clobber a generation's long-lived `active_lease`.
- Plugin self-reported session IDs, extension identity, permission claims, or scopes are always ignored; unknown, mismatched, or expired leases fail closed with `ServiceError::LeaseInvalid` (`ErrorKind::Permission`, `details.code = "context_lease_expired"`).
- Subagent extension calls use the real child `session_id`; the root relationship is expressed only through lineage fields and never overrides the executing session identity.
- `cancel` and remaining `deadline` propagate across Lua/RPC and never create a new root across an adapter boundary; extension callbacks cannot bypass the caller's cancellation budget.

```rust
pub struct ServiceCall {
    pub extension_id: String,
    pub generation: u64,
    pub scope: AbiExecutionScope,
    pub cancel: CancellationToken,
    pub service: String,
    pub method: String,
    pub params: Value,
    pub lease: Option<CallLease>, // required in production via router.set_require_call_leases(true)
}
```

`ScopedServiceRouter` is the sole gate, executing in fixed order: generation match against active or staged generation (`StaleGeneration`) → cancellation check (`Cancelled`) → `CallLease` validation and authoritative scope override (`LeaseInvalid`) → service exists (`ServiceUnavailable`) → canonical capability requirement (`canonical_required_capability`) or handler `required_capability`, checked against extension grants (`CapabilityDenied`) and `ScopePolicy` (`ScopeDenied`) → authoritative provenance stamping (`source = extension:<id>`, `trust = untrusted`) → `ui://` ownership check (`OwnershipViolation`). For write-like calls such as `session_log.append_content` and `input_admission.request_input`, the host overrides provenance fields instead of trusting plugin payloads.

---

## 5. Interception and Around-Advice: Hooks and Middleware

Interception capability is defined by the [hooks system](hooks.md) and the [middleware system](middleware.md); this section states only the contracts they impose on the extension system.

### 5.1 Hooks

- Five dispatch semantics are declared by the point, not chosen at registration: `Notify` fails open (record and swallow); `Transform`/`Gate`/`Claim` fail closed by default, with explicit `FailOpen` liveness/fallback boundary exceptions (`turn.end`, `run.before_settle`, `compact.summary`) declared by point contract and eligible for strike-count quarantine. `Around` (middleware) always fails closed.
- The point catalog (`HookPoint`) is closed, grouped by input/run boundary, turn and model, tool, compaction, session/subagent/tasks/custom, and streaming (`model.attempt_start` / `model.attempt_end`, `task.spawned` / `task.progress` / `task.ended`, `turn.end`, `run.before_settle`/`run.settled`, `input.claim`, `compact.before|summary|after|failed`, `tool.progress`, `subagent.*`, `custom.emit`).
- Per-handler registration uses `HookContribution { hook, registration, points }` where `HookRegistration` carries `{ name, stage, once, timeout, scope, point }` — there is **no `matcher` field**. `FilteredPointHook` wraps every contributed hook at load time so undeclared points are no-ops and cannot execute outside the extension's validated data-plane capabilities.
- **Declarative settle boundary:** `Hook::before_settle(continuation_active)` returns `Result<Option<TurnEndAction>, LoomError>`. Any `TurnControl::ForceContinue` requires a mandatory non-empty trimmed `reason` (`TurnEndAction::validate_before_settle`). Settle and turn-end hooks may emit an atomic batch of `PendingBoundaryEntry` (`Custom` or `CustomMessage`, validated before persistence via `validate_boundary_entries`; capped at `MAX_BOUNDARY_ENTRIES_PER_BATCH = 32` entries and `MAX_BOUNDARY_ENTRY_BYTES = 64 KiB` per entry). Cross-wake continuation loops are bounded by `max_settled_wake_continuations` (`DEFAULT_MAX_SETTLED_WAKE_CONTINUATIONS = 4`; `0` disables wake continuations).
- **Host-registered custom points:** secondary hosts keep `HookPoint` closed while registering typed extension points via `CustomPointDescriptor` (`point`, `kind`: `GateFailClosed | TransformFailClosed | Notify`, optional `input_schema`/`output_schema` compiled via JSON Schema, optional `required_capability`, optional `default_timeout_ms`). Names colliding with `HookPoint::ALL` or `RESERVED_BUILTIN_EVENT_NAMES` are rejected at registration. `CompositeExtensionHost::dispatch_custom_point` validates schemas, enforces `once`, timeout, cancellation, and per-call `CallLease` isolation, and fails closed for gates/transforms while logging and swallowing `Notify` errors.
- Each dispatch has per-handler and shared deadlines; cancellation propagates end to end, and RPC always sends `$/cancel` when abandoning a call.
- Quarantine applies to `Notify` and the explicitly declared `FailOpen` boundary points (`turn.end`, `run.before_settle`, `compact.summary`); `Gate` and other fail-closed points never quarantine, and malformed returns on fail-closed points are hook errors.

### 5.2 Middleware

- The around-point catalog (`MiddlewareKind::ALL`) is `model_call`, `tool_call`, `compaction`, and `system_prompt`. All three runtime adapters (Native, Lua, and RPC) declare support for all 4 middleware points (`SUPPORTED_RPC_MIDDLEWARE_POINTS`).
- Wire `tool_call` middleware (`ToolCallDecision`) is strictly pre-call (`Proceed | ShortCircuit | Error`) and cannot rewrite approved tool arguments or mutate returned tool results; post-execution tool result rewriting belongs to `tool.after` (in-process Rust host middleware such as `OutputBudgetMiddleware` may still wrap `ToolResult`). Streaming mode is explicit (`passthrough`/`requires_complete_response`; `wrap_stream` is Rust-host-only).
- The host owns slot order (`model_call`: `Media -> Retry -> Compaction -> Budget -> Extension`; `tool_call`: `OutputBudget -> Retry? -> Extension`; `compaction`: `Retry -> Extension`), and extensions only enter extension slots/bands, totally ordered by `(slot, stage, registration_seq)` with stable registration order.
- `MiddlewareContext` is a lightweight read-only view pointing to the active Execution Context (`ExecutionRef` / `ExecutionControl` / `ModelAttemptContext`) plus point metadata and `Next` call budget — never duplicating `cancel`, `deadline`, or `attempt`. Adopted-attempt commit semantics and abandoned-attempt accounting are explicit; execution identity cannot be rewritten; failures all fail closed; a `MiddlewareReport` is produced.

### 5.3 One wire schema shared by three runtimes

`loom_ext::abi::wire` defines the serde decision and payload contracts shared verbatim by Native, Lua, and RPC: `WireError`, `WireToolResult`, `ModelRequestPatch`, `ModelCallDecision`, `ToolCallDecision`, `WireToolSpec`, `WireToolCallPayload`, `WireModelSelectionAction`, `WireToolLoadoutPatch`, `WireSessionMutationDecision`, `ToolGate`, `ToolResultAction`, `TurnControl`, `TurnEndAction`, `Verdict`, `InputClaimOutcome`, `PendingBoundaryEntry`, and `parse_tool_suspend_payload`. Unsupported hooks, middleware points, or capabilities are rejected at load/handshake via `RuntimeSupportMatrix`. The wire channel uses strict single-document JSON; non-conforming output is an error and is never auto-promoted to context.

### 5.4 Capability tiers

Data-plane capabilities overlay `hook:register` and are enforced at load time by `validate_contribution_capabilities` via `required_data_plane_capability(point)`:

| Capability | Coverage |
| :--- | :--- |
| `context:read` | `context.transform`, `context.inject`, `model.convert`, `model.response`, `compact.before`, `compact.summary`, `input.transform`, `input.claim` |
| `prompt:modify` | `prompt.assemble` and declarative `prompt_sections` contributions |
| `model:request` | `model.request` — **explicit opt-in**, omitted from `STANDARD_CAPABILITIES` (never granted by default, including embedded extensions) |
| `tool:intercept` | `tool.before`, `tool.after`, `tool.loadout` (does not require `context:read`) |

Project-layer extensions also carry a definition hash computed over script contents and registration arguments; a changed hash re-triggers trust review, unreviewed definitions are skipped, and the rule applies equally to interactive and headless modes, layered on top of `trust_project`.

---

## 6. Capabilities and Trust

### 6.1 Capability is authorization, consent, and attribution — not a sandbox

Capability tokens (`tool:register`, `tool:execute`, `tools:read`, `tools:control`, `session:write`, `session:read`, `state:write`, `session:control`, `session:handoff`, `turn:request`, `turn:read`, `model:call`, `model:read`, `model:control`, `event:subscribe`, `event:publish`, `bus:drain`, `cache:read`, `cache:write`, `command:register`, `provider:register`, `hook:register`, `middleware:register`, `compaction:register`, `resource:register`, `skill:register`, `template:register`, `theme:register`, `subagent:register`, `subagent:control`, `board:read`, `board:write`, `timer:schedule`, `artifacts:read`, `artifacts:write`, `tasks:read`, `tasks:write`, `input:admit`, `ui:request`, `ui:resource`, `ui:descriptor`, `jobs:submit`/`jobs:cancel`/`jobs:read`, data-plane `context:read`, `prompt:modify`, `tool:intercept`, and **explicit opt-in** `model:request` and `mcp:register`, both excluded from `STANDARD_CAPABILITIES`) express three things:

- **Authorization:** check `required_capability` before a service call; missing it rejects with `ErrorKind::Permission`;
- **Consent:** show newly added capabilities to the user at install or upgrade time, precise to the token diff;
- **Attribution:** write-like operations stamp the extension source from the host, never trusting plugin self-reports.

It does **not** provide process isolation, nor does it limit what trusted code can do. The real boundaries of execution media are:

| Medium | Isolation nature | Notes |
| :--- | :--- | :--- |
| Native Rust | In-process, trusted, compile-time | First-class built-in extensions; capability checks and contribution validation still apply, but it is not a security boundary |
| Lua | In-process, trusted, dedicated OS thread per extension + isolated VM + instruction-count deadline | Prevents hangs and state cross-talk; not a sandbox |
| RPC | Same-user child process, process-group teardown, bounded stderr and queues, JSON-RPC | Language and fault isolation; **not a security sandbox** |

`loom-harness` does not ship OS, container, or WASM sandbox contracts or backends (`SandboxPolicy`/`SandboxBackend` removed). Capabilities are authorization, consent, and attribution only; OS, container, VM, or WASM isolation is strictly an external host/environment responsibility applied outside the harness.

### 6.2 Grants and scope

- Required capabilities: the host must support them and the user must have consented; otherwise loading fails closed.
- Optional capabilities: granted only when host-supported and consented; calls to an ungranted optional capability fail closed.
- `ScopePolicy` narrows by execution scope: root follows host policy; subagent/custom deny by default, denying `session:control`, `turn:request`, `ui:request`/`ui:descriptor`/`ui:resource` by default, and `bus` publishing is not forwarded by default. Subagent extension services, approvals, UI, and user input are denied by default; a host may explicitly grant a child-scoped broker, and authority is non-transitive.
- Definition changes (extensions, packages, hook registrations, MCP configuration) are permission changes: updates re-consent by added-token diff; install and update never edit permission rules; provenance proves origin and integrity only and grants no capability.

### 6.3 Approval integration

- `PermissionRequest` carries extension identity, `extension_generation`, and `ToolOrigin`; approval binds the canonical argument digest after all argument rewrites and re-validation.
- Persistent tool suspension supports all three `SuspensionRequest` kinds (`confirmation_required`, `credential_required`, `user_input`) with a host-derived `interaction_id` (`suspend:<extension_id>:<operation_id>:<attempt>:<call_id>`), optional bounded `checkpoint` (`MAX_SUSPEND_CHECKPOINT_BYTES = 64 KiB`), and `ToolResumeContext` on re-entry. Lua and RPC tools trigger suspension by returning a structured `{ suspend = { ... } }` payload validated by `loom_ext::abi::wire::parse_tool_suspend_payload`. On resume, generation, policy, argument digest, and one-time grant are re-checked for all three kinds.
- Non-tool privileged actions (extension RPC methods via `invoke_extension_rpc`, privileged commands, MCP configuration changes) enforce capability and scope checks or route through the permission service rather than bypassing policy.
- Execution identity and provenance are host-stamped; model parameters, extension payloads, and client metadata cannot elevate identity or permissions.

### 6.4 Disable switch

`SessionOptions::without_extensions()`, `ExtensionHostOption::Disabled`, and `[extensions] enabled = false` in configuration must take precedence over injected hosts and preloaded controllers: when disabled, no host/adapter is constructed, nothing is discovered, no abandoned jobs are scanned, and no extension tools/hooks/middleware/commands are registered, while turns still run normally. A zero-extension host pays no cost for unused subsystems.

---

## 7. Lifecycle, Reload, and Fault Isolation

### 7.1 Externalized atomic `PreparedReload`

```mermaid
sequenceDiagram
    participant S as RuntimeSession
    participant H as CompositeExtensionHost
    participant O as Old-generation adapters
    participant N as Candidate adapters
    participant R as ScopedServiceRouter
    S->>H: prepare_reload(specs, candidate_host_caps)
    H->>N: load candidate generation once + stage grants & ScopedUiService
    H-->>S: PreparedReload (holds reload_lock + candidate contributions)
    S->>S: merge candidate resources, validate provider & agent rebuild
    alt any validation fails
        S->>H: abort_reload(prepared)
        H->>N: terminate candidate VMs / RPC process groups, drop staged UI
        H-->>S: Err(LoomError) — old generation & resources intact
    else validation succeeds
        S->>H: commit_reload(prepared)
        H->>O: session_shutdown(Reload), drain bus, cancel old jobs, shutdown
        H->>R: atomically swap generation, grants, and staged UI
        H->>N: dispatch session_start
        H-->>S: new generation active
    end
```

Failure semantics:

- Candidate errors during `prepare_reload` follow `ReloadPolicy`: fail entirely or load partially; errors enter `extension_infos` and diagnostics and are surfaced via `Result` (never swallowed as `reloaded = false`);
- If any step before commit fails (including candidate resource merge, provider selection, or agent rebuild), `abort_reload(prepared).await` tears down candidate processes/VMs and drops staged UI/grants so the **old generation, old resources, `host_capabilities`, and `package_subagents` remain completely intact**;
- Old-generation `session_shutdown` runs during `commit_reload` while the lock is held; new-generation `session_start` runs after commit; nested callbacks share the outer deadline;
- Standalone resource reloads (`RuntimeSession::reload_resources()` and `resource/reload` RPC) run independently without restarting the extension host and work even when no extension host is active;
- Session switch/new session runs `clear_session` and `SessionStart::Switch` after vetoable `SessionMutation` validation; fork and tree navigation honor the veto of mutation hooks.

### 7.2 Reload, revocation, and catalog generation

- Reload, uninstall, MCP removal, or any removal, schema change, replacement, reorder, or security revocation of an **active** tool (including `Hook::tool_loadout` revocation and `tools/list_changed` altering active tools) bumps `catalog_generation` and **opens a new `ContextEpoch`**. Removed extension tools disappear from the catalog, and old-generation calls fail structurally with `stale generation` / `tool_unavailable`, leaving no `Hidden` tombstones.
- By contrast, **first-time activation** of deferred tools or MCP groups strictly **tail-appends** and stays sticky **without opening a new `ContextEpoch`** (logged as an expected tool-prefix extension). Background refreshes of inactive groups do not change epochs.
- In-flight turns hold the generation and catalog view captured at start; new turns use the new generation. Extension providers may be re-selected after reload, rolling back agent construction on failure.
- Reload resets ephemeral state (UI descriptors, bus state, per-once scope state) and keeps session-level extension state entries and durable records; old-generation jobs are cancelled unless the host explicitly adopts a resume policy.

### 7.3 Fault isolation

- **Tool panics** become structured error results and the loop continues; **hook/middleware/provider panics** emit `AgentEvent::Error` (kind `internal`) and end the run with `reason = error`.
- **Lua** uses a dedicated OS thread and VM per extension, with an instruction-count hook enforcing deadline/shutdown/cancel; the host service bridge synchronously forwards to the actor mailbox on a worker with the remaining deadline. Infinite-loop and cancellation tests cover this.
- **RPC** starts in its own process group, escalates shutdown TERM/KILL to the process group, with Drop cleanup as a fallback; stderr is bounded; the write queue is bounded; abandoned call ids are capped; `$/cancel` uses a priority channel; child processes inherit no unrelated FDs.
- **Fault boundary:** incremental load/handshake failures affect only that extension; static errors such as malformed config schemas and illegal paths are rejected before loading; `Notify` hook errors are recorded and counted without terminating the run.

---

## 8. Host Services and Data Lifecycle

### 8.1 Standard services

| Service | Owner | Capabilities | Semantics |
| :--- | :--- | :--- | :--- |
| `session_log` | `loom-runtime` | `session:read`, `session:write`, `state:write` | Append `Custom` entries under `extension:<id>:<namespace>`, append content with provenance, read/write extension state snapshots and bookmarks, read messages and session metadata; writes are host-stamped |
| `session_control` | `loom-runtime` | `session:control`, `session:handoff` (`handoff` method) | Controlled operations (compact/fork/switch/navigate_tree/rename/reload/shutdown/handoff) are queued and applied after re-checking extension generation; `is_idle`/`wait_for_idle` have reentrancy protection |
| `input_admission` | `loom-ext-host` | `turn:request`, `turn:read` (`receipt`) | Persist `ExtensionInput` (untrusted provenance) before delivery; admission gates plus extension-contributed `InputAdmissionPredicate`s; idempotent receipts cache terminal states only |
| `nested_tool` | `loom-runtime` | `tool:execute` | Nested tool depth and the app registry are authoritatively maintained by the host; forged ancestor call ids are rejected; bounded records and cancellation |
| `ui` | `loom-ext-host` | `ui:request`, `ui:resource` | Descriptors (incl. `UiRenderSlots`) and `ui://` resources validated against the proposed snapshot; per-session state; stale-generation cleanup; broker forwarding |
| `bus` | `loom-ext-host` | `event:publish`, `bus:drain` | Ordered, best-effort, non-durable; lazy single task, bounded FIFO capacity; `drain(generation, timeout)` acts as the reload barrier |
| `cache` | `loom-ext-host` | `cache:read`, `cache:write` | In-memory or `<state_dir>/cache/extensions` file cache; keys include the extension id; writes are bounded |
| `jobs` | `loom-ext-host` | `jobs:submit`/`jobs:cancel`/`jobs:read` (remappable by the host) | Tool-less model completions, timeout, cancellation, usage accounting; durable records (started/completed/failed/cancelled) committed via the canonical session log with a stable `branch_id` for idempotency and never swallowing record write failures; cancelled on reload/fork |
| `subagent` | `loom-runtime` | `subagent:control` | Bounded subagent lifecycle control (`spawn`, `stop`, `list`, etc.) behind `ScopedServiceRouter` |
| `timer` | `loom-ext-host` | `timer:schedule` | Lazy host timers scoped by generation; outgoing-generation timers are cancelled automatically during quiesce |
| `board` | `loom-runtime` (`collab` feature) | `board:read`, `board:write` | Shared collaboration boards; omitted when the `collab` feature is disabled |
| `artifacts` | `loom-runtime` (`collab` feature) | `artifacts:read`, `artifacts:write` | Named milestone artifacts; omitted when the `collab` feature is disabled |
| `tasks` | `loom-runtime` | `tasks:read`, `tasks:write` | Long-running background task inspection (`list`, etc.) and control (`stop`, `cancel`, `send_input`) accessed via router + lease; separate from extension `JobService` |
| `tool_catalog` | `loom-runtime` | `tools:read` | Inspect active tool catalog, metadata, and effective loadout for the session |
| `tool_control` | `loom-runtime` | `tools:control` | Narrow or tune session tool declarations (`get_state`, hide declarations, description overrides) |
| `model_control` | `loom-runtime` | `model:read`, `model:control` | Inspect active model, thinking level, context usage, and catalog (`get_model`, `get_thinking_level`, `get_context_usage`, `list_models`) and switch model/thinking level (`set_model`, `set_thinking_level`) |

`ExtensionHostSpec` decides adapters, default runtime, custom sources, custom services, job log namespace, reload policy, and additional capabilities; `RuntimeExtensionController` assembles the services above into `ScopedServiceRouter`. A custom host may inject only some services; calls to missing services fail closed deterministically.

### 8.2 State lifecycle

| Lifetime | Contents | Rules |
| :--- | :--- | :--- |
| **Ephemeral** | UI descriptors, transient bus state, per-once scope state | Reset on reload/switch; not persisted |
| **Session** | Extension state entries (`ExtensionState` snapshots), extension content entries, input/task records | Written through `session_log`, persisted with the session JSONL; provenance is preserved when projected as synthetic user/state messages; compaction never deletes them |
| **Durable** | Job records, file cache | Survive process restart; job records use a stable `branch_id` for idempotency and never swallow write failures ([Session Persistence](session-persistence.md)); resume follows idempotency and branch rules; abandoned active tasks are not resumed automatically |

Extension state is namespaced; `StateSnapshot` updates are synchronized to frontends via `SessionEvent::ExtensionState` and snapshot replay.

### 8.3 Intersections with context engineering, background tasks, tools/skills/MCP, and subagents

- **Context engineering** ([context-engineering](context-engineering.md)): extension `request_context` enters the `ephemeral_tail` of `S3`, bounded by `S3BudgetGate`; `ContextItem` carries `priority`, `dedupe_key`, and `estimated_tokens` (to be added on the Lua side); extension-contributed content is always wrapped with `untrusted` provenance through `ProvenanceFormatter`; large content travels as `ContextHandle` via `context_read`/`context_search`; child sides restrict readable handles with `ScopedHandleReader` (evolving from `ScopedBlobStore` on `main`); first-time deferred/MCP activation tail-appends without opening a new `ContextEpoch`, while extension reload or active tool removal/change/revocation opens a new `ContextEpoch`.
- **Background tasks** ([background-tasks](background-tasks.md)): the `tasks` ABI host service lives in `loom-runtime` (`tasks:read` / `tasks:write`), not owned by `loom-ext-host` or `loom-subagent`; the extension `JobService` serves extension callbacks only and is not exposed to the model; extensions needing long tasks access the `tasks` service through capability grants and leases; task lifecycle hooks (`task.spawned` / `task.progress` / `task.ended`) are `Notify` only and zero-cost when disabled.
- **Tools, skills, and MCP** ([tools-skills-mcp](tools-skills-mcp.md)): the tool catalog is the source of truth; per-turn `ToolLoadout` only narrows or activates; extension/package tools are just one catalog source; `ToolOrigin` is host-stamped; same-name replacement/disabling is governed by `ToolOverlayPolicy`; skills are instructions, not permissions, and never grant capabilities; third-party descriptions and instructions are untrusted and truncated; MCP annotations such as `readOnlyHint` are trusted only when configuration marks trust; MCP prompts/sampling/elicitation can enter only through explicitly integrated extensions that use approval/suspension. Upgrading `loom-mcp` to the **MCP 2026-07-28 stateless protocol** (`server/discover`, MRTR, `subscriptions/listen`, `ttlMs`/`cacheScope`) is **Deferred / Future Track** ([System Optimization Plan §6](system-optimization-plan.md#6-deferred--future-track)).
- **Subagents** ([subagent](subagent.md)): definition sources merge as `builtin < extension/package < user < project`, with project/package definitions subject to trust and consent; child extension calls use the real child session id, and child scopes deny by default; delegation hands off explicitly through `ChildContextManifest`, `ChildExecutionSpec`, and `ChildReturnEnvelope`; parent cancellation links foreground child operations, background child work binds to session/host lifetime; the disable switch still takes precedence.

---

## 9. Distribution and Supply Chain

### 9.1 Package sources and validation

`loom-packages` is language-agnostic and supports:

- `local:` paths; local links require developer mode and scope trust, and in-place edits at the original path cannot self-approve new capabilities;
- `git+url[#ref]`; `http(s)` archives must carry a SHA-256; a static JSON registry index (`name[@version]` or `registry:`);
- Source types (`Registry`/`Git`/`HttpArchive`/`LocalPath`) are pinned into the lockfile; `update()` must not switch source type.

Security and integrity rules:

- Archives limit entry count, extraction size, and streaming caps, and reject symlinks/hard links, `..`, and absolute paths;
- `validate_package` rejects any symlink in the package, validates manifest, API version, host compatibility, entry as a regular file and optional digest (for code packages), the config schema file, declared resource files (skipped when skills are disabled), and capability grants;
- Pure resource packages (declaring `skills`, `prompts`, `themes`, or `subagents` with no `entry` and no `runtime`) bypass Lua/RPC extension discovery and `LuaPackageValidator` and are discovered and reloaded even when the extension host is disabled;
- `package_tree_manifest(root)` computes both the deterministic tree digest (`loom-package-tree-digest-v1`) and a per-file lowercase SHA-256 map (`BTreeMap<rel_path, sha256>`) in a single pass without changing `LOCKFILE_VERSION = 1`; for lockfile-verified packages (`linked: false`), those per-file digests bind into skill `FileIntegrity` for O(file size) verification on read and bundle listing;
- Discovery loads only lockfile entries whose digest and manifest identity both verify; tampered or unlocked directories are skipped with diagnostics; a malformed lockfile fails closed for its scope;
- Provenance is digest-bound structural metadata and grants no capability; signature/attestation verification is performed by an injectable `ProvenanceVerifier`.

### 9.2 Consent, dependencies, and rollback

- First install grants capabilities as declared after host validation; overwriting install or upgrade that adds capabilities returns `ConsentRequired{added}`, proceeding only on exact approval of added tokens. The consent baseline is re-validated from the installed manifest, never trusting the capability list in the lockfile.
- The dependency graph is validated across user/project scopes: a user package must not depend on a project package; cycles fail closed; remove, unlink, and rollback all validate the dependency graph first.
- Local-link updates also go through added-capability consent; in-place edits at the original path cannot self-escalate.
- Rollback keeps the previous generation and re-validates digest, manifest identity, capabilities, and dependencies.
- Bundled packages (such as `loom-goal`) are materialized under trusted `<config_dir>/bundled/<name>/<version>`, rejecting symlinks at every level, with private permissions, atomic staging, and byte-verified repair; shared temp directories and symlinks are never used.
- `inspect` and the `loom ext` CLI perform static checks only and do not execute extension code; the CLI covers list/search/install/remove/update/create/test/inspect/link/unlink/rollback.

### 9.3 Current completions vs Deferred / Future Track

Active roadmap completions:

1. **Narrow failure boundary.** Only manifest structural errors fail the whole package; a configuration error in one component class disables only that class; a single skill/server/handler failure skips only that item with a diagnostic; component failures do not affect other independent components.
2. **Static manifest and review.** Emit components, hook points, external calls, host compatibility, and network/credential expectations without executing code; an optional hosted marketplace and admin policy (key-merged enablement hierarchy, managed force enable/disable, allowed/blocked sources) stay on the host side; the harness keeps a static index.

Explicitly **Deferred / Future Track** ([System Optimization Plan §6](system-optimization-plan.md#6-deferred--future-track)):

1. **Advanced package ecosystem features** — portable import layer (Agent Plugins 1.1, Agent Skills, MCP config importer mapped onto manifest/resources/contributions), full semver `depends_on.version_req` solver and lockfile pinning, and immutable `<id>/<version|digest>` cache + cross-update `data/<id>` directories.
2. **MCP 2026-07-28 stateless protocol upgrade** — `server/discover`, MRTR, `subscriptions/listen`, `ttlMs`/`cacheScope`, while keeping legacy-handshake fallback; MCP registry namespace ownership means identity only, not code trust.

---

## 10. End-to-End Examples

### 10.1 Installing and calling an RPC tool through approval

```text
User runs /ext install acme-search@registry --approve-added-capabilities ...
  -> loom-packages validates manifest, digest, config schema, and host capabilities
  -> lockfile records source_origin, capabilities, digest, dependencies, and provenance
  -> session reload: the package discovery source yields an ExtensionLoadSpec (Package origin)
  -> CompositeExtensionHost prepare_reload: RPC handshake, declared contributions, capability intersection, staged UI isolation
  -> runtime validates candidate resource merge, provider selection, and agent rebuild
  -> CompositeExtensionHost commit_reload: quiesce old generation, atomically swap contributions + router grants + snapshot, then session_start
  -> model calls the acme.search tool
  -> preflight: argument validation; PermissionRequest carries origin/generation
  -> rules decide ask -> persist SuspensionRecord (argument digest, generation)
  -> approval granted -> the same logical operation_id resumes with a new attempt
  -> the tool calls session_log and model:call services with its lease
  -> result returned; effects commit deterministically; events carry ExecutionRef/ExecutionFrame
```

### 10.2 In-flight calls during reload

```text
Extension acme.search reloads
  -> late callback from old generation: stale extension generation
  -> new contributions swap into catalog generation; removed tools vanish; ContextEpoch opens
  -> in-flight turn holds the generation and catalog view captured at start
  -> old-generation jobs cancelled; UI descriptors cleared; ephemeral state reset
  -> session state entries and durable job records are retained per their respective lifetimes
```

---

## 11. Process, Wire, and Adapter Boundaries

### 11.1 Native, Lua, and RPC

- **Native Rust**: compile-time `NativeExtension`s register through `StaticRustAdapter` (`support_matrix() = RuntimeSupportMatrix::full()`) and receive typed contexts; concurrent calls isolate per-call leases via task-local wrappers (`static_lease_wrappers.rs`). Loading validates manifest, `api_version_range`, required and `optional_requires` capability grants, consent, contributions, data-plane hook capabilities, and tool read-only consistency. Built-in capabilities join replacement/disabling through host `BuiltinPolicy`; migrating `loom-coding-agent`'s remaining built-in contribution bodies across `StaticRustAdapter` into `NativeExtension` is **Deferred / Future Track** ([System Optimization Plan §6](system-optimization-plan.md#6-deferred--future-track)). Note: Plan Mode already runs as a pure `NativeExtension` in `loom-coding-agent/src/builtins/plan_ext/`.
- **Lua**: a dedicated OS thread + current-thread Tokio runtime + `LocalSet` + isolated `mlua::Lua` VM per extension, with no shared mutable globals; an instruction-count hook enforces deadline/shutdown/cancel; the host service bridge posts calls to the actor mailbox and waits within the remaining deadline; entry paths reject symlinks and escapes; `runtime` must be absent or `lua`, and `api_version` is validated via `AbiManifest::check_api_version`. `LuaRuntimeAdapter::support_matrix()` enables all 4 middleware kinds (`model_call`, `tool_call`, `compaction`, `system_prompt`), full hooks (`InputTransform`, `InputClaim`, `ContextTransform`, `ModelConvert`, `ModelRequest`, `ModelResponse`, `ToolBefore`, `ToolAfter`, `TurnEnd`, `RunBeforeSettle`, `CompactBefore`, `CompactSummary`, `PromptAssemble`, `ContextInject`, `ToolLoadout`, `ModelSelect`, `ModelThinking`, `ModelHeaders`, plus all `Notify` points), `tool_groups`, `prompt_sections`, `mcp_servers`, `custom_points`, `providers`, `resources`, `subagents`, `session_mutations`, `rpc_methods`, `command/complete`, and structured `{ suspend = ... }` returns, while setting `supports_compaction_handler: false` and rejecting `compaction:register` at load. Pure resource packages (no `entry` and no `runtime`) are skipped by Lua discovery and `LuaPackageValidator`; `optional_requires` grants are respected; `loom.register_skill` supports aligned skill metadata (`license`, `compatibility`, `metadata`, `allowed_tools`, `disable_model_invocation`, `disable_slash_command`, `virtual_resources`).
- **RPC**: `manifest.runtime_config` parses the launch spec (command, args, env, cwd, message/timeout/startup/shutdown/stderr limits); host-to-extension is `initialize` (protocol version, extension id, generation, capabilities, config, workspace, scope, preview) plus `tool/call`, `command/call`, `hook/call`, `middleware/*`, `rpc/call`, `lifecycle/notify`, `bus/deliver`, `shutdown`; extension-to-host is `service/invoke` (the host ignores plugin-supplied scope/identity and recovers authoritative values from the `CallLease`), `tool/progress`, `log`, `notify`. `AbiInitializeResult` declares tools, `tool_groups`, `prompt_sections`, `mcp_servers`, commands (with completion support), hooks (`SUPPORTED_RPC_HOOKS`: 20 hooks including `resource_discovery`, `claim_input`, `before_settle`, `compact_before`, `compact_summary`, `tool_loadout`, `on_system_prompt`, `model_select`, `thinking_select`, `provider_headers`), all 4 middleware points (`SUPPORTED_RPC_MIDDLEWARE_POINTS`: `model_call`, `tool_call`, `compaction`, `system_prompt`), `compaction_handler`, `custom_points`, static `resources` (`RpcResourceSpec` with aligned skill metadata and bounded `virtual_resources` up to 64 entries / 64 KiB), `subagents`, `session_mutations`, custom RPC methods, and bus events; every non-empty contribution is capability-checked against `RuntimeSupportMatrix` and effective grants, and unsupported points are rejected at load/handshake.

### 11.2 Versions and protocol

- `ABI_API_VERSION = 1`, `PROTOCOL_VERSION = 1`, lockfile version 1; unreleased wire changes are amended in place without bumping the version; after release only additive changes (optional fields).
- `api_version` (`api_version_range`) and `host_compat` are enforced uniformly across all three adapters in `CompositeExtensionHost::partition_and_validate` (`AbiManifest::check_api_version(ABI_API_VERSION)`).
- Protocol-level extension and resource surface: `resource/reload` (independent of `BackendCapabilities::extensions`), `command/complete` (`CommandCompleteParams` / `CommandCompleteResult`, `CommandInfo.has_completions`, `CommandInfo.keybinding_hint`), `extension/list`, `extension/reload` (returns `{reloaded, diagnostics}` and surfaces errors rather than swallowing them), `extension/ui/show|update|close|resolve`, `ThemeDescriptor` (`Snapshot.themes`, transient `SessionEvent::ThemesChanged`), `UiRenderSlots`, `Snapshot.pending_ui_prompt_count` / transient `SessionEvent::UiPromptStateChanged`, durable `SuspensionRecord` surfacing in `Snapshot.pending_interactions` (resumed via `interaction/resolve`), dynamic `ext/<id>/<method>`, session-scoped `ui://` resources, `SessionEvent::ExtensionState`, transient `SessionEvent::CommandsChanged`, and snapshot replay; method capability gating is negotiated by `BackendCapabilities`. Privileged extension methods require execution identity and capability/scope checks via `invoke_extension_rpc`.
- Extension UUIDs and resource cleanup run on session close, reload, or fork; descriptors and resources are per-session isolated, and cross-extension `ui://` writes are rejected.

### 11.3 Secondary hosts and composability

- `loom-embed`'s `EmbeddingBuilder` accepts `ExtensionHostOption::{Default, Disabled, Custom}` and can replace config/paths/provider/catalog/stores/summarizer/API-key, MCP/OAuth, clock, event sink, hooks, extension host/spec/controller, package validator, UI broker, and capability declarations; workspace builds must pass an explicit state dir name, and `in_memory()` disables extensions by default.
- `loom-secondary-host` proves, without `loom-coding-agent` or `loom-script` dependencies: injecting native extensions, the disable switch's zero-discovery/zero-construction path, reuse of preloaded hosts, a voice-domain host (custom permission mode, `voice.tts` service, custom slot), native+RPC multi-runtime composition and reload, subagent isolation, and the goal extension.
- Every new contract (lease, capability tiers, hook/middleware decisions, approval suspension, task service, catalog generation) must ship enable/replace/disable proofs in the fixtures above.

---

## 12. Failure Semantics and Security Invariants

1. **Missing authorization fails closed.** Unknown/expired leases, stale generations, missing capabilities, disallowed scopes, unconsented capabilities, and unparseable principals all reject the operation; missing services and malformed returns also fail closed.
2. **Identity is host-stamped.** Extension id, generation, `ToolOrigin`, provenance, `ui://` ownership, session scope, and permission identity can only be written by the host; model parameters, extension payloads, and client metadata cannot elevate any identity.
3. **Generations are immutable.** Loaded contributions and grants belong to a fixed generation; reload swaps in a new snapshot; old-generation callbacks, events, and job results cannot affect the new generation.
4. **Contributions are data.** Extension-registered descriptions, skill text, tool results, and state content are treated as untrusted data, explicitly projected with provenance before entering model context.
5. **Capabilities are not a sandbox.** `loom-harness` ships no OS, container, or WASM sandbox contracts or backends (`SandboxPolicy`/`SandboxBackend` removed). Documentation and APIs must not describe capability tokens as an isolation guarantee; capabilities cover authorization, consent, and attribution only, RPC provides language/fault isolation only, and OS isolation is strictly an external host responsibility.
6. **No ambient authority.** Extension identity, scope, cancellation, and deadline must be passed explicitly; the system never guesses context from the most recent callback or the deepest active call.
7. **No code execution at install time.** No install scripts; archive/path/symlink restrictions are enforced; packages failing digest verification, tampered, or unlocked are not loaded; upgrades re-consent by added-capability diff; install never modifies permission rules.
8. **Propagation and payloads are bounded.** Message sizes, queues, stderr, caches, job records, descriptors, and resources all have host limits.
9. **Zero extensions, zero cost.** The disable switch takes precedence over injection and preloading; when disabled no extension runtime or service is constructed; unused subsystems of `loom-runtime`/`loom-embed` can be compiled out via Cargo features.
10. **Secondary hosts are composable.** Every optional capability, service, adapter, and policy can be enabled, replaced, or disabled without `loom-coding-agent`.

Error mapping follows the domain-agnostic `LoomError` convention:

- Missing capability requirement: `ErrorKind::Permission`, `missing requirement: <token>`;
- Stale generation: `stale extension generation`;
- Unknown or expired lease: `ErrorKind::Permission`, `details.code = "context_lease_expired"`;
- Capability/scope denial: `CapabilityDenied` / `ScopeDenied`;
- Installing a package that adds capabilities without consent: `PackageError::ConsentRequired{added}`;
- Service unavailable, invalid parameters, ownership violations, cancellation, and internal errors keep existing `ServiceError` semantics;
- Hook/middleware fail-closed errors terminate the current operation; `Notify` errors are recorded, counted, and the handler is skipped after the threshold.

---

## 13. Microkernel Layering, Crate Responsibilities, and Secondary Hosts

| Crate | Owned responsibility | Secondary-host control |
| :--- | :--- | :--- |
| `loom-core` | Minimal loop and `Tool`/`Hook`/`Middleware`/model/permission/event contracts; no extension concepts | Inject providers, tools, hooks, middleware; zero I/O, zero app assumptions |
| `loom-ext` | Pure zero-I/O ABI: origin, manifest, capability, scope, contribution, adapter, service, policy, runtime types; target adds shared decision and lease schemas | Custom adapters, services, scope policies; or no extension host at all |
| `loom-ext-host` | `CompositeExtensionHost` (staged atomic reload, generation clock), `ScopedServiceRouter`, `StaticRustAdapter`, standard services | Replace host/service/policy; custom reload policy; or construct nothing |
| `loom-script` | Lua runtime adapter: isolated VM, instruction-count cancellation, host service bridge, discovery and package validation | `scripting` feature gate; no VM adapter constructed when disabled |
| `loom-ext-rpc` | Out-of-process JSON-RPC adapter: handshake, capability negotiation, cancellation, process group, bounded IO | Optional adapter; replaceable or removable |
| `loom-packages` | Sources, validation, lockfile, digest, consent, dependency graph, rollback, local links, registry, bundled package materialization, static inspect | Inject `PackageValidator` and consent handlers; replace sources; or disable packaging |
| `loom-ui-contract` | Pure zero-I/O protocol descriptors, `ui://` declarations, and state | Frontends choose whether to consume; hosts may forbid UI capabilities |
| `loom-runtime` | `ExtensionHostSpec`, `RuntimeExtensionController`, session discovery and reload, standard service implementations, resource merging, tool overlay and `tool_search` | Enable/replace/disable item by item via `ExtensionHostSpec`/`SessionOptions` |
| `loom-session` | Extension-namespaced entries, state, JSONL persistence and projection | Choose store implementation; persistent extension state can be omitted |
| `loom-resources` | Skill/prompt/theme discovery, `SkillTool`, and package resources | Inject discovery hooks/filters; disable resources |
| `loom-compaction` | Compaction middleware and handler, context- and cancellation-aware | Replace the handler or disable compaction |
| `loom-subagent` | Subagent definitions, derivation and isolation, `ChildContextManifest`, return budget | Replace/disable definition sources and derivation policy |
| `loom-protocol` / `loom-app-server` | `extension/*`, custom `ext/<id>/<method>`, UI/state events, capability gating | Custom backend and capability gating; optional methods |
| `loom-embed` | `EmbeddingBuilder`, `ExtensionHostOption`, session/app-server composition | Inject host/spec/controller or `Disabled`; `in_memory()` disables by default |
| `loom-coding-agent` | `builtin:*` metadata and `BuiltinPolicy`, bundled `loom-goal`, `.loom` defaults, `loom ext` CLI, reference host wiring | Never a harness dependency |
| `loom-secondary-host` / `loom-testing` | Enable/replace/disable proofs without the coding agent; offline fixtures and cross-runtime conformance tests | Verify every seam works independently |

---

## 14. Implementation Status and Verification Strategy

The core microkernel extension completion contracts have landed with regression tests and secondary-host proofs:

1. **Shared decisions, support matrix, and capability tiers (landed).** `loom_ext::abi::wire` decision contracts are shared across Rust/Lua/RPC; data-plane capabilities (`context:read`, `prompt:modify`, opt-in `model:request`, `tool:intercept`) and opt-in `mcp:register` are enforced at load time; `RuntimeSupportMatrix` rejects unsupported hooks/middlewares/capabilities before activation; `AbiManifest::check_api_version` runs uniformly across all three adapters.
2. **Per-call leases and task-local isolation (landed).** `CompositeHostBuilder::build()` enables `router.set_require_call_leases(true)` unconditionally; `ServiceCall` carries `lease: Option<CallLease>`; `StaticRustAdapter` isolates concurrent native calls via task-local lease wrappers (`static_lease_wrappers.rs`).
3. **Single-load 3-phase atomic reload and catalog generation (landed).** `prepare_reload_inner` loads candidates once without double `preview + load`; `commit_reload` performs a synchronous atomic in-memory commit before broker notifications and `SessionStart`; `on_reloaded` runs pre-commit and `on_committed` post-commit; reload/revocation bumps `catalog_generation` and opens a new `ContextEpoch`.
4. **3-runtime parity and 16 standard host services (landed).** Native, Lua, and RPC share hooks, all 4 middleware points, `ext/<id>/<method>` atomic dispatch, `tool_groups`, `prompt_sections`, `mcp_servers`, `custom_points`, `command/complete`, and structured `{ suspend = ... }` tool suspension. Standard services cover `session_log`, `session_control` (incl. `handoff`), `input_admission`, `nested_tool`, `ui`, `bus`, `cache`, `jobs`, `subagent`, `timer`, `board`, `artifacts`, `tasks`, `tool_catalog`, `tool_control`, and `model_control`.
5. **Persistent suspension, settle boundary, custom points, and resources (landed).** `ToolResumeContext` + bounded 64 KiB `checkpoint` + host-derived `interaction_id`; `Hook::before_settle` + mandatory `reason` on `ForceContinue` + atomic `PendingBoundaryEntry` batch + cross-wake `max_settled_wake_continuations` budget; `CustomPointDescriptor` + `RESERVED_BUILTIN_EVENT_NAMES` + JSON Schema validation + `dispatch_custom_point`; `ThemeDescriptor` and `ResourceKind::Custom` (`ResourceSet.custom` with `ResourceFilterSet`).

**Deferred / Future Track** ([System Optimization Plan §6](system-optimization-plan.md#6-deferred--future-track)):

- **Advanced package ecosystem features** — portable Agent Plugins 1.1 / Agent Skills / MCP config importer, full semver `depends_on` solver, and immutable `<id>/<version|digest>` cache + `data/<id>` directories.
- **MCP 2026-07-28 stateless protocol upgrade** — `server/discover`, MRTR, `subscriptions/listen`, `ttlMs`/`cacheScope`.
- **Built-in migration** — migrating `loom-coding-agent` built-in tool/hook/middleware/command contribution bodies across `StaticRustAdapter` into `NativeExtension`.

### Verification strategy

- **ABI and adapter conformance:** the same scripted scenario produces byte-identical decisions and ordering on native, Lua, and RPC; unsupported contributions/points are rejected at handshake; malformed returns fail closed.
- **Generations and reload:** phase ordering, old `session_shutdown`, bus drain, old job cancellation, UI descriptor cleanup, old generation retained on candidate failure, stale callback failures, and concurrent calls not crossing identity/scope.
- **Capabilities and consent:** required/optional capability intersection; missing capability fails load; upgrades consent by diff; in-place local-link escalation rejected; scope policy denies subagent/custom by default; disable switch constructs nothing.
- **Package system:** archive limits, symlink/path escapes, digest tampering, lockfile source pinning, dependency graph, rollback re-validation, trusted bundled-package materialization, static inspect without code execution.
- **Hooks/middleware:** five dispatch semantics, timeout/cancel/circuit breaking, shared deadlines, nested callbacks, byte-identical decision schema, `MiddlewareReport`.
- **Context and approval:** extension `request_context` S3 budget and `untrusted` provenance, `ContextHandle` read authorization, reload opening an epoch, approval bound to argument digest and generation, lease re-checked after resume.
- **Secondary hosts:** `loom-secondary-host` and `loom-embed` tests enable, replace, or disable every seam without `loom-coding-agent`.

---

## 15. Deliberate Design Trade-Offs

1. **One async ABI + multiple runtime adapters, instead of one extension API per language.** Adapters bear protocol and capability alignment cost, but the three runtimes share the same decision, capability, and lifecycle semantics.
2. **Capabilities are authorization/consent/attribution, not a sandbox.** `loom-harness` ships no OS, container, or WASM sandbox contracts or backends (`SandboxPolicy`/`SandboxBackend` removed). Documentation must state isolation boundaries honestly; OS isolation is strictly an external host responsibility rather than something capability tokens pretend to guarantee.
3. **Lua runs in-process and trusted; RPC is an optional out-of-process boundary.** Keeps the scripting developer experience and low latency; does not wrap RPC as a security sandbox and does not reimplement a Claude Code-style shell hook runtime.
4. **Declarative packages with no install-time code.** Gives up install-script convenience in exchange for static validation, rollback, and exact consent; build steps stay in the package author's external release pipeline.
5. **Immutable generations + three-phase atomic reload, instead of in-place hot replacement.** Old callbacks and in-flight turns may fail rather than observe mixed state, in exchange for reasoning-friendly invalidation semantics and deterministic bus drain.
6. **Closed decision catalog + typed serde enums + explicit point declarations.** Rejects arbitrary expression languages and exit-code protocols in exchange for cross-runtime consistency, testability, and no fail-open interception (`HookContribution` + `FilteredPointHook`; no `matcher` field).
7. **The host owns builtin policy, slot order, and the capability catalog.** Extensions cannot override host execution order or trust decisions; built-in capabilities join replacement/disabling through the same ABI, but replacement rules are declared by the host.
8. **Portable package formats as an import layer, not a second runtime *(Deferred / Future Track)*.** When added later, Agent Plugins/Agent Skills/MCP imports normalize onto this repository's manifest, resource, and contribution model rather than adding a second runtime.
9. **Explicit per-call identity and leases, not ambient scope.** Higher signing and passing cost, but attribution never drifts under concurrency, subagents, reload, and restart.
10. **Static registry stays in the harness; hosted marketplaces and signing PKI stay with hosts.** The kernel guarantees only digests, pinning, consent, and injectable verification; discovery channels and publishing governance are not part of the microkernel.

The extension system gives every capability an owning layer, every contribution an explicit consumer, every call a verifiable identity, and every change an immutable generation. Context engineering then decides which non-sensitive content among those extension results deserves the model's attention.

## References

- [Agent Skills specification](https://agentskills.io/specification)
- [Agent Plugins 1.1 specification](https://agent-plugins.org/specification)
- [Model Context Protocol specification (2026-07-28)](https://modelcontextprotocol.io/specification/2026-07-28/changelog)
- [MCP Registry](https://github.com/modelcontextprotocol/registry)
- [Claude Code plugin documentation](https://code.claude.com/docs/en/plugins)
- [Claude Code hooks reference](https://code.claude.com/docs/en/hooks)
- [OpenAI Codex configuration reference](https://developers.openai.com/codex/config-reference)
- [OpenAI Codex plugin building](https://developers.openai.com/plugins/build/plugins)
- [OpenAI Codex App Server](https://github.com/openai/codex/blob/main/codex-rs/app-server/README.md)
- [Zed extension capabilities](https://zed.dev/docs/extensions/capabilities)
- [pi-mono extensions](https://github.com/badlogic/pi-mono)
- [OpenCode plugins](https://opencode.ai/docs/plugins/)
- [Cline plugins](https://docs.cline.bot/customization/plugins)
- [WASI Preview 2 capability security](https://www.systemshardening.com/articles/wasm/wasi-preview-2-capabilities/)
