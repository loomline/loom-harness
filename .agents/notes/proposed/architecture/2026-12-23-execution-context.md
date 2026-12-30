# Agent Note: Execution Context

Status: proposed

## Problem

`loom-harness` has request-scoped model context, extension execution scopes, tool-call contexts, cancellation tokens, session metadata, and subagent derivation, but no coherent execution context spanning the complete lifecycle. The missing contract is not another prompt segment. It is the control plane that answers, for every operation: which session and invocation is executing, which state and services are visible, what authority and budget apply, how cancellation and deadlines propagate, and which parent operation caused the work.

Concrete failure modes in the current architecture:

1. **Core execution identity stops at local call fields.** [ToolContext](../../../../crates/loom-core/src/tool.rs) carries `call_id`, `tool_name`, cancellation, updates, and nested depth, but no session, invocation, parent operation, tool origin, state, or services. [Agent::start](../../../../crates/loom-core/src/agent/mod.rs) accepts a cancellation token but no run identity. [AgentEvent](../../../../crates/loom-core/src/event.rs) and [PermissionRequest](../../../../crates/loom-core/src/permission.rs) cannot be correlated to one invocation without out-of-band host state.
2. **Extension scope is rich but not propagated through the core.** [AbiExecutionScope](../../../../crates/loom-ext/src/abi/scope.rs) contains session/agent/workspace/model/trigger/host metadata, yet native core tools and most hooks never receive it. Runtime refreshes a mutable active scope in [session/build.rs](../../../../crates/loom-runtime/src/session/build.rs), and Lua/RPC contributions resolve a bound or currently active scope rather than an invocation value supplied by the call.
3. **Concurrent adapters can recover the wrong caller.** RPC service callbacks fall back to shared scope state and nested-caller heuristics in [transport.rs](../../../../crates/loom-ext-rpc/src/adapter/transport.rs). This is unsafe when tools, sessions, or child agents overlap. The same boundary creates fresh cancellation tokens for some host service calls, detaching them from the originating operation.
4. **Hooks and auxiliary model calls do not share one control path.** Many methods in [hooks.rs](../../../../crates/loom-core/src/hooks/mod.rs) have neither execution context nor cancellation. Compaction middleware lacks the same context. [ProviderSummarizer](../../../../crates/loom-runtime/src/summarizer.rs) and extension jobs construct model requests directly, making it easy to lose invocation identity, middleware, tracing, and budget attribution.
5. **State and services have no common lifetime model.** Host metadata, session metadata, extension state, canonical messages, and captured service handles serve different purposes but are routinely substituted for execution state. A tool cannot perform ADK-style scoped state writes, artifact access, memory search, credential requests, and confirmations through one capability-scoped view.
6. **Child derivation mixes execution identity with target session state.** The reference child derivation rewrites some extension scopes to the root session in [derive.rs](../../../../crates/loom-coding-agent/src/subagent/derive.rs), while other contributions remain bound to construction-time root state. A fresh transcript therefore does not imply fresh execution state or narrowed services.
7. **Wire and durable boundaries lack an explicit propagation contract.** App-server request/turn identity is not the core invocation identity, pending interactions lack complete lineage, and resume has no rule distinguishing serializable execution records from live services, approval grants, cancellation handles, and secrets.

This proposal partially supersedes the execution-scope and child-derivation portions of [Context Engineering System](../../implemented/architecture/2026-12-23-context-engineering-system.md) and [Microkernel Extension Architecture Redesign](../../implemented/architecture/2026-12-21-microkernel-extension-architecture-redesign.md). Those notes remain authoritative for model-request projection, cache/compression policy, extension composition, generation lifecycles, and package boundaries. Cross-cutting conflict resolutions (`C8`, `C10`–`C14`) live in [System Optimization Roadmap](2026-12-23-system-optimization-roadmap.md); durable commit, fencing, and recovery rules live in [Session Persistence](2026-12-23-session-persistence.md). It also extends the tool-call portion of [Compaction and tool context](../../implemented/architecture/2026-12-16-compaction-and-tool-context.md) without changing its artifact or toolkit decisions.

## Proposal

Define a domain-agnostic **Execution Context** system covering input, loop execution, hooks, middleware, model attempts, tools, searches, interactions, commands, jobs, compaction, background work, extension adapters, and subagent delegation. The full contract and examples live in [Execution Context Architecture](../../../../docs/execution-context.md) and its [Chinese translation](../../../../docs/zh/execution-context.md); this note records the structural decisions and rejected alternatives.

### Relationship to Model Context

Execution Context and Model Context are separate but composable systems:

- **Execution Context** carries local services, invocation identity, control handles, scoped state, propagation metadata, and structured effects.
- **Model Context** remains the `S0`–`S3` request projection owned by Context Engineering.

Execution Context is never serialized wholesale into a prompt. A projector, instruction provider, or tool must explicitly select non-secret execution data for model consumption. State-delta entries and execution envelopes are not transcript messages and do not independently switch a `ContextEpoch`.

### One invocation, multiple capability views

The target hierarchy is:

```text
HostEnvironment
  -> SessionContext
    -> InvocationContext
      -> ReadonlyContext
      -> Context
        -> ToolContext
      -> ModelAttemptContext
      -> ChildExecutionSpec -> fresh SessionContext + InvocationContext
```

`HostEnvironment` is the runtime composition root. `SessionContext` binds session/branch identity, stores, trust, policy ceilings, and session-lifetime services. `InvocationContext` represents one input-to-final-response cycle, including steering, retries, tools, compaction, and suspension within that request. Independent children and detached jobs receive linked but distinct invocations.

The core exposes restricted views rather than one universal mutable object:

- **`ReadonlyContext`** provides identity, deeply immutable state snapshots, and explicitly read-only services to instruction and projection consumers. It does not expose a mutable session handle.
- **`Context`** provides callbacks with state overlays, artifact/memory access, interaction services, and an operation-local effect collector.
- **`ToolContext`** adds non-optional tool-call identity, tool origin, parent operation, nested-call derivation, updates, and the tool-only `request_credential` and `request_confirmation` actions.
- **`InvocationContext`** remains the runner/controller object responsible for commit coordination, drain, and invocation completion.
- **`ModelAttemptContext`** gives providers, retry, and request-header paths attempt identity, cancellation, deadline, and trace data without exposing general execution services.

`ModelRequest` remains the sole carrier through model middleware to `ModelProvider::stream` and embeds `ModelAttemptContext`; the existing request cancellation field migrates into that value so no competing cancellation source remains. Retry preserves the request payload and model-call identity while deriving the next attempt context. Per **`C8`**, Execution Context is the single source of truth for `ExecutionRef`, `ExecutionFrame`, and `ExecutionControl`; `MiddlewareContext` is a lightweight read-only view over the active Execution Context plus point metadata and `Next` budget — never a second copy of `cancel`, `deadline`, or `attempt`.

The app-server request-to-response `turn_id` becomes `invocation_id`; the core numeric loop turn becomes `step_index`. Model-call identity remains stable across provider retries while `attempt` increments. Logical tool-operation identity remains stable across suspension while resumed execution increments its operation attempt. Nested parentage is structured, never inferred from formatted IDs.

### Explicit identity and control propagation

Every core callback receives context explicitly, either as a parameter or through an existing value-flow struct such as `ModelRequest`, `ToolCallContext`, `ToolContext`, or a hook context. Ambient task-local state may support tracing convenience but never supplies authoritative identity, policy, services, or state.

`ExecutionControl` contains cancellation, optional deadline, drain, budget handle, and trace context. Parent cancellation cascades only to linked children. Operation timeout cancels the operation without falsely marking the parent invocation cancelled. End-invocation, drain, stop-after-batch/step, and cancellation remain distinct outcomes.

Local deadlines use monotonic time. Cross-process propagation sends remaining duration and the receiver applies the minimum of that value and its own ceiling. A fresh root cancellation token is valid only for a genuinely independent invocation or an explicitly detached background policy.

### Typed execution-state scopes

State uses structured keys:

```rust
pub enum StateScope {
    App,
    User,
    Session,
    Invocation,
    Operation,
}

pub struct StateKey {
    pub scope: StateScope,
    pub namespace: String,
    pub key: String,
}
```

The semantics are:

- **App:** optional application-wide host state; child writes denied by default.
- **User:** optional cross-session state for a host-authenticated principal; child writes denied by default.
- **Session:** branch-aware durable state reconstructed from canonical delta entries; fresh children do not inherit it.
- **Invocation:** memory-only scratch shared by internal steps of one invocation; never persisted and not inherited by a new child invocation. It survives in-process suspension but is empty after process reconstruction; crash-safe inputs use durable `Session` state or a suspension record.
- **Operation:** memory-only scratch for one operation.

Values are bounded JSON, never live objects or secrets. Typed scopes replace string prefixes so validation cannot be bypassed by key spelling. Invocation state lives separately from session state rather than being inserted into a shared map and removed during persistence.

### Private overlays and deterministic effects

State writes do not mutate a shared session map during execution. Every operation reads an immutable committed snapshot plus its own overlay and produces `ExecutionEffects` containing state deltas, artifact references, optional end-invocation, and optional suspension.

Commit follows these rules:

1. Validate scope, namespace, JSON value, and `base_revision: CommitSeq` (`C14`, unified with protocol `expected_revision`) against the batch's pre-commit view.
2. Collect parallel tool effects in assistant source order, never completion order.
3. Reject same-key parallel writes by default with `StateConflict`. Merge only explicitly commutative operations such as `Append` and `CounterAdd`.
4. Do not implicitly deep-merge arbitrary JSON objects as a conflict-resolution mechanism.
5. Treat the batch as one optimistic-concurrency unit: check its shared base snapshot revision once per affected backend before writing. Disjoint writes inside the batch do not make one another stale; later sequential tools start from the newly committed view.
6. Append session-scoped deltas with session/branch/invocation/operation identity and `CommitSeq` revision data. Durable `OperationIntent` / `OperationOutcome` write-ahead commits flow through an explicit core/runtime **`OperationCommitPort`** invoked at the loop/batch boundary (`C11`, batch source-order intents after preflight/approval binding and per-call outcomes as each call settles), never from `tool_call` middleware. App/user backends provide equivalent concurrency checks. Validation and revision failures happen before writes and produce no partial durable commit.
7. Publish committed effects and resulting immutable events only after the commit outcome is known.

Independent session, app, and user backends have no distributed atomic guarantee. A post-write I/O failure is reported as a partial batch commit with execution identity and requires host recovery or compensation; only pre-write validation and revision failures guarantee no partial commit.

Parallel operations cannot observe one another's uncommitted writes. Tools requiring cross-operation read-after-write declare `ExecutionMode::Sequential`. Durable state-delta entries replay along the active branch and survive model-history compaction; invocation/operation state is discarded on teardown.

### Typed local services and secret isolation

`ExecutionServices` and `StateAccessor` are pure port traits used by core views; runtime supplies the concrete facade and merge engine. The facade is not a serialized service registry or an open string-to-`Any` bag for extensions. Existing service traits stay in their owning crates and reach core views through adapters:

- `loom-session` owns durable session-state entries and replay;
- `loom-artifacts` owns blob storage and scoped artifact adapters;
- `loom-ext-host` continues to route custom extension services through `ScopedServiceRouter`;
- runtime assembles state, memory, credential, clock, interaction, and event facades.

Artifacts move by authorized handle and record the existing core `ArtifactRef` receipt in effects. Runtime maps that receipt to `ContextHandle::Artifact` for recovery/model readers; session-entry handles use `ContextHandle::SessionEntry`. Per **`C10`**, `ScopedBlobStore` (`blob:` allowlist) landed on `main` and evolves into `ScopedHandleReader` covering both `blob:` and `entry:` handles; child artifact facades enforce the same grant allowlist as `context_read`, so general artifact methods cannot bypass it. External memory is optional and non-authoritative; explicit `memory.search()` and automatic `S3ContextSource` retrieval remain different consumers with separate policy.

Raw credentials never enter state, JSONL, envelopes, traces, or model payloads. `ToolContext.request_credential` creates a structured suspension. The host broker stores secret material and returns only an opaque reference for state, if one is needed. Resumed tools receive a lease or authenticated client bound to operation, audience, scopes, and expiry. Children receive no ambient credential resolution and no transitive grants.

### Structured tool effects and resume

`CredentialRequired` and `ConfirmationRequired` are `SuspensionRequest` variants, never `LoomError` classifications. `request_credential` and `request_confirmation` exist only on `ToolContext`. Suspension binds canonical tool-call identity, logical operation identity, validated argument digest, extension generation where relevant, lineage, and expiry. It references the canonical assistant tool call rather than duplicating arguments into model-visible synthetic messages.

Parallel batches do not cancel siblings on the first suspension. Every admitted tool reaches a result or suspension unless the batch is cancelled, and outcomes are collected in source order. Only completed siblings' state/artifact effects commit at suspension time; a suspended attempt's uncommitted overlay is discarded so its resumed attempt commits exactly once. Resume inputs belong in the durable suspension record, and pre-suspension external side effects must be idempotent under the logical operation ID or encoded in that record. Completed results and an aggregate batch suspension record are persisted, and no model call occurs until all requests resolve. A completed sibling's `end_invocation` is deferred until all suspensions resolve and discarded on cancellation. Resumed operations receive new attempts while completed siblings retain results. Cancellation cleans pending interactions, produces structured `Cancelled` outcomes for unresolved calls, and restores valid pairing through normalization.

Per **`C13`**, recovery distinguishes two paths explicitly: **suspension resume** (resolving `ConfirmationRequired`, `CredentialRequired`, or `UserInput`, in-process or after crash) re-instantiates the same logical `invocation_id` and `operation_id` with a new `attempt`, resolves authoritative host state, re-checks generation and permission, verifies the argument digest and single-use grant, and preserves tool-result pairing. **Crash continuation (`Continue work`)** after closing an abandoned invocation as `Interrupted` creates a **new `invocation_id`** linked via `parent_invocation_id` / `root_invocation_id` (see [Session Persistence](2026-12-23-session-persistence.md)). Memory-only `Invocation` scratch survives only in-process suspension; crash-safe inputs come from durable `Session` state or the suspension record. `end_invocation` takes effect only after valid results and effect commit; it cannot bypass normalization or persistence.

Error mapping adds domain-agnostic `ErrorKind::Conflict` with `details.code = "state_conflict"`, maps expired leases to `ErrorKind::Permission` with `details.code = "context_lease_expired"`, and maps deadline exhaustion to `ErrorKind::Timeout` with `details.code = "deadline_exceeded"`. Suspension variants never become synthetic tool errors.

Every emitted agent event receives a uniform `AgentEventEnvelope { execution, frame, event }`: stable lineage remains in `ExecutionRef`, while `ExecutionFrame` distinguishes step/model/operation attempts. Event immutability is preserved. This envelope is host-internal; per **`C12`**, `PROTOCOL_VERSION = 1` is amended cleanly in place so `SessionEventParams` carries first-class required `execution` and `frame` fields for `loom-app-client`/TUI correlation (no optional-field security workarounds). Tracing and `ContextReport` carry metadata only and redact leases.

### Child execution derivation

`ChildContextManifest` from the proposed Context Engineering contract describes task/model data. A separate `ChildExecutionSpec` controls execution inheritance using four operations:

- **Inherit:** trace/root lineage and shared monotonic rollout accounting.
- **Reset:** child session/invocation identity, transcript, session/invocation/operation state, host metadata, and child-local resources.
- **Narrow:** permissions, tool ceilings, deadlines, run limits, and context budgets derived from or intersecting `ChildContextManifest.context_budget`, plus optional child-local token caps.
- **Grant:** explicitly allowed artifact handles, app/user reads, memory, credential leases, approval/UI/input brokers, and selected host metadata.

Foreground children link cancellation to the spawning tool. Background children detach from the parent turn but remain bound to session/host lifetime and descendant cleanup policy. Children use their real child session ID in every tool, hook, middleware, header hook, job, and service call; root correlation lives in lineage fields, not a rewritten `child_event_scope`.

Children cannot mutate parent effects or session state directly. They return structured results and coordinator notifications. Grants are non-transitive: grandchildren receive only explicitly re-authorized capabilities and handles.

### Wire envelopes and authoritative lease resolution

Only `ExecutionEnvelope` crosses process boundaries:

```rust
pub struct ExecutionEnvelope {
    pub execution: ExecutionRef,
    pub traceparent: Option<String>,
    pub baggage: BTreeMap<String, String>,
    pub remaining_timeout_ms: Option<u64>,
    pub call_lease: Option<String>,
}
```

Baggage is bounded, namespaced, deterministic, direction-filtered, and sanitized on receipt. Envelopes never carry live services, full state, permission snapshots, approval decisions, secrets, cancellation tokens, or unrestricted store access.

Native Rust receives typed context directly. Lua and RPC adapters receive an ABI view and unique call identity for every callback. Host-service callbacks carry an opaque, unguessable lease bound to `(extension_id, generation, session_id, invocation_id, operation_id)` and valid only for that extension until expiry, cancellation, or teardown. The host resolves authoritative identity and enforces generation, capability, scope, cancellation, and deadline checks. Unknown, mismatched, or expired leases fail closed, plugin-supplied authority claims are ignored, and leases are redacted from traces, logs, events, and `ContextReport`.

Shared `active_scope`, deepest-active-call heuristics, and `AbiExecutionScope::root(...)` fallbacks are removed as execution-recovery mechanisms. App-server clients can supply trace and deadline metadata but not authority. Per **`C12`**, `PROTOCOL_VERSION` stays `1` and is amended cleanly in place to required authoritative fields (no optional-field security workarounds). MCP receives only existing progress/cancel and explicitly allowed bounded trace metadata, not Loom state or general services.

Durable resume records contain lineage, deltas, logical operation IDs, suspension records, argument digests, artifact refs, and budget/deadline policy. Suspension resume reconstructs services and local control handles under the same logical `invocation_id`, replays active-branch state, revalidates policy and generation, and never restores secret, live waiter, or old-process `Invocation` scratch objects from serialized context; crash `Continue work` starts a new `invocation_id` linked via `parent_invocation_id` / `root_invocation_id` (`C13`).

### Crate ownership

| Crate | Responsibility |
| :--- | :--- |
| `loom-core` | Pure invocation/frame contracts, restricted views, service-port/state-accessor traits, effects, explicit loop/tool/hook/middleware propagation, cancellation semantics |
| `loom-runtime` | Host/session/invocation assembly, concrete typed service facade, overlay and deterministic commit, auxiliary entry-point integration |
| `loom-session` | Durable state-delta entries and branch replay |
| `loom-artifacts` | Blob backends and scoped artifact adapters |
| `loom-compaction` | Context-aware compaction middleware/handler propagation and cancellation |
| `loom-ext` / `loom-ext-host` | ABI views, lease-aware service calls, capability/generation enforcement |
| `loom-script` / `loom-ext-rpc` | Explicit per-call adapter propagation and cancellation |
| `loom-protocol` / `loom-app-server` | Invocation identity, optional envelope, request cancellation, interaction correlation, additive event metadata |
| `loom-app-client` | Optional consumption of additive execution/frame fields while existing event payloads remain valid |
| `loom-subagent` | `ChildExecutionSpec` and derivation policy |
| `loom-providers` | Restricted `ModelAttemptContext` consumption and wire-only encoding |
| `loom-coding-agent` | Reference-host state keys, service wiring, search/delegation examples |

The minimal core changes are required because plugins cannot enforce identity, state, and propagation for callbacks they never receive. Storage, network, UI, and application semantics remain outside `loom-core`. Secondary hosts can replace the context factory, state backends, memory/credential services, metadata propagator, and child policy, or disable every optional service without `loom-coding-agent`.

### Implementation order

Each behavior change starts with a failing regression test and runs the matching repository gates. New core code lives in dedicated execution modules rather than growing files near the 1,000-line ratchet.

1. Add core identity, views, effects, event envelopes, and explicit propagation through loop, tool, hook, middleware, provider-attempt, and permission contracts.
2. Add runtime state overlays, deterministic commit, durable session deltas, typed service facades, and command/job/compaction/summarizer integration.
3. Replace ambient native/Lua/RPC scope recovery with per-call ABI context and leases, including cancellation and remaining deadlines.
4. Unify app-server `turn_id` and `invocation_id`, amend `PROTOCOL_VERSION = 1` cleanly in place with required authoritative correlation fields (`C12`), add request cancellation, and correlate interactions without artificial version bumps.
5. Add `ChildExecutionSpec`, remove root-session scope rewriting, and enforce the derivation matrix across services, state, handles, and background descendants.
6. Prove the complete contract with a web-search example and secondary-host tests covering credential leases, artifacts, invocation state, cancellation, resume, and explicit model projection.

The old and new context systems should not remain as two long-lived authoritative paths. Trait and implementation migration ends with one explicit contract, not permanent compatibility shims.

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

## Acceptance criteria

1. **Identity continuity:** preflight, permission, middleware, tool body, after-hooks, service calls, and events observe the same session/invocation/operation lineage; nested operations have structured parent IDs.
2. **Attempt semantics:** model retries preserve model-call identity and increment attempt; suspended tools preserve logical operation identity and create a new attempt only on resume; event envelopes distinguish attempts through `ExecutionFrame`.
3. **State lifetime:** invocation state passes between internal steps and survives only in-process suspension; session state survives resume/compaction and replays only the active branch; crash-safe resume uses durable session/suspension data under the same logical invocation ID; app/user state remains host-scoped.
4. **Deterministic writes:** parallel tools cannot see uncommitted sibling writes, same-key conflicts fail before durable writes, disjoint batch writes share one base revision check, commutative operations merge deterministically, and cross-backend I/O failures are reported for recovery rather than claimed to be atomic.
5. **Control propagation:** hooks, compaction, commands, jobs, approvals, searches, and RPC callbacks receive real cancellation and remaining deadlines; operation-local cancellation is not reported as parent invocation cancellation.
6. **Tool-only authority and suspension:** credential and confirmation actions are unavailable outside `ToolContext`, parallel batches aggregate suspensions without rerunning completed siblings or issuing an early model call, suspended-attempt overlays are discarded so resumed attempts commit exactly once, and resume revalidates generation and permission while preserving tool-result pairing.
7. **Secret isolation:** captured state, JSONL, envelopes, traces, and provider requests contain no raw credentials or unapproved sensitive execution state.
8. **Extension isolation:** concurrent native, Lua, and RPC callbacks cannot cross-attribute sessions or operations; unknown leases and plugin-supplied authority fail closed.
9. **Child isolation:** children receive fresh session/invocation state, narrowed policy, shared budget lineage, explicit grants only, correct foreground/background cancellation, and no transitive grandchild grants.
10. **Protocol continuity:** app-server `turn_id` equals `invocation_id`, pending interactions carry authoritative lineage and clean up on cancellation, `PROTOCOL_VERSION = 1` is amended cleanly in place with required authoritative `execution`/`frame`/revision fields (`C12`, `C14`), and `StateDelta.base_revision` and `expected_revision` both use monotonic `CommitSeq`.
11. **Secondary-host proof:** `loom-secondary-host` and `loom-embed` tests replace and disable context factories, state backends, memory, credentials, propagators, and child policies without `loom-coding-agent`.
12. **Model-context separation:** execution metadata does not alter `S0`–`S3` except through an explicit projector, and state-delta entries do not independently create a `ContextEpoch`.
13. **Repository gates:** focused tests and final `python tools/check_changes.py --all` pass, including formatting, clippy, workspace tests, file-size, boundaries, agent-note verification, and tool self-tests.

## Risks

- **Broad trait migration:** adding context to hooks, middleware, permission, and tests touches many implementations. Mitigation: carry context through existing value-flow structs where possible, keep provider/tool signatures stable when their request/context types already flow, and update all implementations in one coherent contract rather than maintaining parallel legacy paths.
- **Over-expanding the microkernel:** moving storage or service implementations into core would violate its minimal zero-I/O role. Mitigation: core owns only identity, views, effects, and pure contracts; runtime and capability crates own all I/O and concrete services.
- **Service-locator regression:** a generic context can become an unbounded global dependency bag. Mitigation: constructor-inject invocation-independent dependencies, keep service access typed and scoped, and route custom extension services through `ScopedServiceRouter` rather than an open core `Any` map.
- **State-conflict usability:** rejecting same-key parallel writes can expose previously accidental workflows. Mitigation: document sequential read-after-write semantics and provide explicit commutative operations; never hide conflicts with timing-dependent last-writer-wins.
- **Durable schema complexity:** branch-aware state deltas add revision and replay rules to the session log. Mitigation: use deterministic JSON, injected clocks, canonical state entries, and focused resume/fork/conflict tests before enabling host state writes.
- **Partial cross-backend commits:** validation can be atomic, but independent durable backends can still fail after one has written. Mitigation: report the partial batch with execution identity, persist enough data for host recovery or compensation, and never advertise distributed atomicity.
- **Resume security:** reusing approvals or credentials across changed policy or extension generations can elevate stale authority. Mitigation: bind grants to argument digests and logical operations, make them single-use where appropriate, and revalidate on every resume.
- **Pre-suspension side effects:** discarding a suspended attempt's overlay prevents duplicate state deltas but cannot undo external effects already performed. Mitigation: require idempotency under the logical operation ID or explicit recovery data in the durable suspension record.
- **RPC round trips and lease lifecycle:** per-call context and service leases add bookkeeping and latency. Mitigation: use bounded lease tables with expiry, deterministic cleanup on completion/cancel, and native Rust for latency-sensitive callbacks.
- **Background lifecycle ambiguity:** detached work can outlive its expected owner or lose useful lineage. Mitigation: explicit detach policy, parent/root lineage, session/host lifetime tokens, and tested descendant cleanup rules.
- **Documentation/API mismatch before implementation:** the detailed documents describe target types that do not yet exist. Mitigation: both documents are prominently marked as proposed, and the note moves to `implemented/` only after shipped names and behavior are reconciled.
- **Accepted complexity:** the design introduces several views, scopes, and identity types instead of one context bag. This cost is accepted to obtain compile-time authority boundaries, deterministic replay, safe delegation, and secondary-host composability.
