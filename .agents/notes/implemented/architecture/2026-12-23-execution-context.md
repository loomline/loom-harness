# Agent Note: Execution Context

Status: implemented

## Problem

`loom-harness` previously had request-scoped model context, extension execution scopes, tool-call contexts, cancellation tokens, session metadata, and subagent derivation, without one coherent execution context spanning the complete lifecycle. Concrete failure modes before this change:

1. **Core execution identity stopped at local call fields.** [ToolContext](../../../../crates/loom-core/src/tool.rs) carried `call_id`, `tool_name`, cancellation, updates, and nested depth without session, invocation, parent operation, tool origin, state, or services. [Agent::start](../../../../crates/loom-core/src/agent/mod.rs) accepted cancellation without run identity. [AgentEvent](../../../../crates/loom-core/src/event.rs) and [PermissionRequest](../../../../crates/loom-core/src/permission.rs) could not correlate to one invocation without out-of-band host state.
2. **Extension scope was not propagated through core and relied on ambient mutable state.** [AbiExecutionScope](../../../../crates/loom-ext/src/abi/scope.rs) carried session/agent/workspace/model/trigger/host metadata, yet native core tools and most hooks never received it. Runtime mutated an ambient active scope through `set_active_scope`, and Lua/RPC adapters fell back to mutable `active_scope` slots rather than explicit per-call scope values.
3. **Concurrent adapters could recover the wrong caller.** RPC `service/invoke` callbacks fell back to shared `active_scope` state and `resolve_nested_tool_caller_in_map` deepest-active-call heuristics in [transport.rs](../../../../crates/loom-ext-rpc/src/adapter/transport.rs), risking cross-attribution when tools, sessions, or child agents overlapped.
4. **Hooks and auxiliary model calls lacked one control path.** Many methods in [hooks.rs](../../../../crates/loom-core/src/hooks/mod.rs) had neither execution context nor cancellation. Auxiliary calls in [ProviderSummarizer](../../../../crates/loom-runtime/src/summarizer.rs) and extension jobs constructed model requests without full invocation lineage, deadline, and trace metadata.
5. **State and services lacked a common lifetime model.** Host metadata, session metadata, extension state, canonical messages, and captured service handles were frequently substituted for execution state without typed lifetime boundaries or private overlays.
6. **Child derivation mixed execution identity with target session state.** Child derivation previously rewrote some extension scopes to the root session in [derive.rs](../../../../crates/loom-coding-agent/src/subagent/derive.rs) instead of preserving child identity and explicit lineage.
7. **Wire and durable boundaries lacked explicit correlation.** App-server turn identity was decoupled from core invocation identity, pending interactions lacked complete lineage, and resume lacked a clear separation between serializable execution records and live services/grants.

This note partially supersedes the execution-scope and child-derivation portions of [Context Engineering System](2026-12-23-context-engineering-system.md) and [Microkernel Extension Architecture Redesign](2026-12-21-microkernel-extension-architecture-redesign.md). Those notes remain authoritative for model-request projection, cache/compression policy, extension composition, generation lifecycles, and package boundaries. Cross-cutting conflict resolutions (`C8`, `C10`–`C14`) live in [System Optimization Roadmap](../../proposed/architecture/2026-12-23-system-optimization-roadmap.md); durable commit, fencing, and recovery rules live in [Session Persistence](../../proposed/architecture/2026-12-23-session-persistence.md). It also extends the tool-call portion of [Compaction and tool context](2026-12-16-compaction-and-tool-context.md) without changing its artifact or toolkit decisions.

## Decision

`loom-harness` implements a domain-agnostic **Execution Context** control plane across `loom-core`, `loom-runtime`, `loom-ext`, `loom-ext-host`, `loom-script`, `loom-ext-rpc`, `loom-app-server`, `loom-subagent`, and `loom-providers`. Companion target documentation lives in [Execution Context Architecture](../../../../docs/execution-context.md) and its [Chinese translation](../../../../docs/zh/execution-context.md).

### Relationship to Model Context

Execution Context and Model Context remain separate, composable systems:

- **Execution Context** carries invocation identity, control handles, scoped state, propagation metadata, typed local services, and structured effects.
- **Model Context** remains the `S0`–`S3` request projection owned by Context Engineering.

Execution Context is never serialized wholesale into a prompt. Projectors, instruction providers, and tools explicitly select non-secret execution data for model consumption. State-delta entries and execution envelopes are not transcript messages and do not independently switch a `ContextEpoch`.

### One invocation, restricted capability views

The core execution types live under `crates/loom-core/src/execution/`:

- **`ExecutionRef`**, **`ExecutionFrame`**, and **`AgentEventEnvelope`** (`identity.rs`): stable lineage (`session_id`, `invocation_id`, `parent_invocation_id`, `root_invocation_id`, `branch_id`, `operation_id`) separated from per-attempt frames (`step_index`, `model_call_id`, `attempt`, operation attempt). `RunHandle` emits `AgentEventEnvelope` directly into `loom-app-server`, preserving event immutability and carrying authoritative correlation metadata.
- **`ExecutionControl`** (`control.rs`): cancellation token, optional monotonic deadline, drain, budget handle, and trace context. Parent cancellation cascades only to linked children; operation timeouts do not falsely mark the parent invocation cancelled.
- **`StateScope`** and **`StateKey`** (`state.rs`): typed scopes (`App`, `User`, `Session`, `Invocation`, `Operation`) replacing string prefixes.
- **`ModelAttemptContext`** (`context.rs`): embedded inside `ModelRequest` as the sole carrier of attempt identity, cancellation, deadline, and trace data to providers, retry middleware, request-header hooks, `ProviderSummarizer`, and extension job executors.
- **`ReadonlyContext`** (`context.rs`): immutable identity, state snapshot, and read-only view propagated explicitly into `Hook` methods and `RequestProjector`.
- **`ExecutionServices`** (`services.rs`): intentionally lean core clock/name port (`loom-core` remains zero-I/O and minimal). Runtime hosts compose rich services directly via `RuntimeExecutionServices` (`crates/loom-runtime/src/execution/services.rs`), `SessionServices`, and `SessionContributor` rather than adding separate `HostEnvironment` or `SessionContext` wrapper structs.

`ToolContext` carries execution identity, tool origin, parent operation lineage, nested-call derivation, updates, and tool-only suspension actions (`request_credential`, `request_confirmation`).

### Explicit identity, canonical spans, and extension leases

Every core callback, hook, middleware layer, tool, provider call, and extension dispatch receives explicit execution context:

- **Canonical tracing spans:** all 11 canonical `SPAN_*` constants are defined in [observability.rs](../../../../crates/loom-core/src/observability.rs) (`agent.invocation`, `agent.step`, `model.call`, `model.attempt`, `tool.call`, `middleware.call`, `hook.dispatch`, `extension.callback`, `subagent.invocation`, `task.run`, `session.commit`) and emitted at their owning boundaries.
- **Zero ambient `active_scope`:** `AdapterGeneration::set_active_scope`, `AdapterGeneration::set_active_view`, `CompositeExtensionHost::set_active_scope`, `RuntimeSession::refresh_extension_scope`, and mutable `active_scope` slots on `IsolatedVm` and `RpcAsyncTransport` are removed. Every dispatch path supplies an explicit `AbiExecutionScope` and fresh `CallLease`s per scoped contribution view (`scoped_contributions_guarded`, `with_call_leases`, `dispatch_lifecycle_with_leases`, `dispatch_bus_with_leases`).
- **Mandatory `CallLease` enforcement:** `CompositeHostBuilder::build()` enforces `router.set_require_call_leases(true)`. Native Rust wraps every contribution kind with immutable per-call lease wrappers (`static_lease_wrappers.rs`), Lua passes immutable `bound_scope` + `call_lease` per `VmCommand`, and RPC forwards `call_id` + `call_lease` on wire requests and notifications.
- **Strict RPC `service/invoke` caller resolution:** `resolve_nested_tool_caller_in_map`, `tool_call_depths`, prefix matching, and deepest-active-call fallback heuristics are removed from [transport.rs](../../../../crates/loom-ext-rpc/src/adapter/transport.rs). Inbound `service/invoke` resolves its caller strictly from an exact wire `call_id` (validated against the active call's bound `CallLease` when leased) or a unique active `call_lease`. Unknown `call_id`, missing/mismatched `call_lease`, or ambiguous matches fail closed with `ServiceError::LeaseInvalid`. Nested tool `parent_call_id` is derived strictly from the resolved tool call's own `host_call_id`.

### Typed local services, deterministic effects, and child isolation

- Private state overlays prevent parallel siblings from observing uncommitted writes; sequential tools observe newly committed views.
- Same-key parallel writes fail with `ErrorKind::Conflict` (`state_conflict`) unless explicitly commutative; expired leases map to `ErrorKind::Permission` (`context_lease_expired`); deadline exhaustion maps to `ErrorKind::Timeout` (`deadline_exceeded`).
- Secrets never enter state, JSONL, envelopes, traces, or model payloads; `request_credential` and `request_confirmation` produce `SuspensionRequest` variants only on `ToolContext`.
- `ChildExecutionSpec` derives child execution with explicit inherit/reset/narrow/grant rules, keeping child session IDs real across tools, hooks, middleware, jobs, and service calls.

### Crate ownership

| Crate | Responsibility |
| :--- | :--- |
| `loom-core` | Pure identity/frame/envelope contracts, `ExecutionControl`, `ReadonlyContext`, `ModelAttemptContext`, `StateScope`/`StateKey`, lean `ExecutionServices` port, and `SPAN_*` constants |
| `loom-runtime` | `RuntimeExecutionServices`, `SessionServices`/`SessionContributor` composition, overlays, deterministic commit, auxiliary model-call lineage, and explicit `scoped_contributions_guarded` wiring |
| `loom-session` | Durable state-delta entries and branch replay |
| `loom-artifacts` | Blob backends and scoped artifact adapters |
| `loom-compaction` | Context-aware compaction middleware/handler propagation and cancellation |
| `loom-ext` / `loom-ext-host` | `AbiExecutionScope`, `AbiExecutionView`, `CallLease`, mandatory lease enforcement in `ScopedServiceRouter`, immutable per-call native wrappers |
| `loom-script` / `loom-ext-rpc` | Explicit immutable per-call scope and lease propagation with zero ambient `active_scope` or RPC deepest-call heuristics |
| `loom-protocol` / `loom-app-server` / `loom-app-client` | Unified invocation identity, `AgentEventEnvelope` forwarding, request cancellation, and interaction correlation |
| `loom-subagent` | `ChildExecutionSpec` and derivation policy |
| `loom-providers` | Restricted `ModelAttemptContext` consumption and wire-only encoding |
| `loom-coding-agent` | Reference-host state keys, service wiring, and delegation integration |

Secondary hosts can enable, replace, or disable services, adapters, policies, and context factories without `loom-coding-agent`, verified by `loom-embed` and `loom-secondary-host`.

## Alternatives considered

### Why not extend `S3` or add execution metadata to `ModelRequest.messages`?

That would conflate runtime control data with model attention, invite secret/state projection, and destabilize prefix caching. Execution Context is consumed by tools, hooks, services, and hosts that never belong in the transcript. Only `ModelRequest` carrying a restricted `ModelAttemptContext` reaches providers; model-visible data remains an explicit projection.

### Why not keep `AbiExecutionScope` plus `active_scope` and add a few IDs?

A larger ambient scope still has last-writer-wins behavior under parallel calls and cannot represent private state overlays, operation-local effects, typed tool authority, or secure service leases. The missing guarantee is invocation-scoped propagation, not additional fields on a mutable slot.

### Why not use Tokio task-local or another implicit context everywhere?

`loom-core` cannot depend on Tokio, and ambient propagation must be reproduced across manual spawns, thread pools, Lua VMs, RPC processes, and resume. Making it authoritative would hide missing adapters and recreate attribution races. Explicit values are the only uniform contract; ambient spans remain optional instrumentation.

### Why not adopt one unified mutable `Context` alias like current ADK Python?

Aliases make read-only and tool-only constraints runtime checks and expose more authority than many consumers need. Distinct Rust views enforce those boundaries at compile time while sharing one invocation core. The additional types are intentional capability boundaries, not cosmetic wrappers.

### Why not store state directly in a shared session map and merge deltas afterward?

Immediate shared writes expose uncommitted data to parallel siblings, make completion timing observable, and require complex supersession rules. Private overlays provide deterministic reads and allow same-key conflicts to fail before persistence. Sequential execution remains available for intentional read-after-write workflows.

### Why not resolve same-key parallel writes by source order or last completion?

Both silently discard one operation's update; last completion also makes durable state timing-dependent. The proposal rejects conflicting writes unless a declared commutative operation makes the result order-independent. Source order still controls deterministic collection and event emission.

### Why not use ADK-style `app:`, `user:`, and `temp:` string keys?

Typed scopes make lifetime, persistence, and validation explicit and prevent prefix spelling from bypassing schema checks. Separate invocation storage also avoids temporarily mixing non-durable scratch into the canonical session map.

### Why not serialize credentials in invocation or session state for easy resume?

That would expose bearer material to JSONL, replay, state readers, traces, and accidental model projection. Opaque references and broker-issued leases preserve resume without making secrets part of execution data.

### Why not clone the parent's invocation context for subagents?

Sharing parent scratch, services, and approval state creates hidden authority and data channels. A new child session and invocation with explicit lineage, narrowed ceilings, and non-transitive grants makes every shared capability visible in `ChildExecutionSpec`.

### Why not serialize the complete context to RPC extensions?

Live services and authority cannot be serialized safely, while sending full state and permission snapshots leaks data and invites forgery. A small envelope plus host-resolved lease preserves correlation and callback capability without transferring the authority graph.

### Why not preserve the old signatures indefinitely through adapter shims?

Two authoritative context paths would preserve ambient fallbacks and make every new consumer decide which identity to trust. Since backward compatibility is not required for this unreleased contract, migration should end in one explicit model with tests updated alongside trait changes.

## Consequences

**What this bought:**

- Single authoritative lineage (`ExecutionRef` + `ExecutionFrame`) across loops, hooks, middleware, model attempts, tools, extensions, app-server events, and subagents.
- Zero ambient `active_scope` or `set_active_scope` state across native, Lua, and RPC adapters; concurrent calls and sessions cannot clobber one another's scope or leases.
- Fail-closed RPC `service/invoke` caller resolution bound strictly to exact wire `call_id` or unique active `call_lease`, with deepest-active-call heuristics eliminated.
- Compile-time separation between read-only (`ReadonlyContext`), model-attempt (`ModelAttemptContext`), and tool-only (`ToolContext`) authority while keeping `ExecutionServices` a lean core clock/name port.
- Complete 11-span observability vocabulary (`SPAN_*`) emitted across core, runtime, extension, subagent, task, and session boundaries.

**What this cost / accepted trade-offs:**

- Explicit scope and lease plumbing replaces convenient ambient setters across adapters, runtime dispatchers, and test harnesses.
- Rich host services are composed in runtime (`RuntimeExecutionServices`, `SessionServices`, `SessionContributor`) rather than exposed through a heavyweight core `HostEnvironment`/`SessionContext` wrapper hierarchy.
- RPC plugins making nested `service/invoke` callbacks must echo the `call_id` and/or `call_lease` supplied in the incoming host request; omitting or mismatching them fails closed.
- Independent session, app, and user backends still have no distributed atomic commit guarantee; post-write I/O failures report partial batch commits for host recovery.

## Verification

- `cargo test -p loom-ext -p loom-ext-host -p loom-script -p loom-ext-rpc -p loom-runtime -p loom-embed -p loom-secondary-host -p loom-goal-tests --all-features` covers core contracts, mandatory `CallLease` enforcement, 3-runtime parity, and secondary-host isolation without `loom-coding-agent`.
- `crates/loom-ext-rpc/tests/service_invoke_isolation.rs` verifies missing, wrong, and unknown `call_lease`/`call_id` rejection and concurrent same-session/cross-session isolation.
- `rg -n "set_active_scope|set_active_view|resolve_nested_tool_caller" crates/ extensions/` returns zero matches.
- `python3 tools/check_file_size.py`, `python3 tools/check_boundaries.py`, and `python3 tools/verify_agent_notes.py` enforce file-size, dependency/boundary, and note-link invariants.

## Deferred

- Separate `HostEnvironment` and `SessionContext` wrapper structs are intentionally deferred; runtime composes session and host services via `RuntimeExecutionServices`, `SessionServices`, and `SessionContributor`.
- Full durable write-ahead `OperationIntent`/`OperationOutcome` and `CommitSeq` unification remain tracked in [Session Persistence](../../proposed/architecture/2026-12-23-session-persistence.md).
- Full `PROTOCOL_VERSION = 1` wire-level `execution`/`frame` evolution and request-level cancellation remain coordinated with [Model Provider Layer](../../proposed/architecture/2026-12-23-model-provider-layer.md) and [Approval System](../../proposed/architecture/2026-12-23-approval-system.md).
