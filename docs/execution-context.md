# Execution Context Architecture in `loom-harness`

English | [中文](zh/execution-context.md)

> Companion design record: [2026-12-23-execution-context.md](../.agents/notes/implemented/architecture/2026-12-23-execution-context.md) | Cross-cutting plan: [System Optimization Plan](system-optimization-plan.md)
>
> Status: proposed architecture. This document specifies target contracts, not APIs that already exist. Together with [Session Persistence](session-persistence.md) (the canonical atomic-commit log substrate), Execution Context forms the dual substrate of `loom-harness`. For the model-request projection, prefix-cache, compression, and `S0`–`S3` contracts, see [Context Engineering](context-engineering.md).

An agent needs two different kinds of context. The first is the information sent to a model: instructions, transcript messages, tool schemas, reminders, retrieval snippets, and compressed history. The second is the information required to execute the agent itself: which session and invocation are running, what state a tool can read, which services it may use, how much time and budget remain, how to request credentials or confirmation, and how a child task relates to its parent.

`loom-harness` calls the second kind **Execution Context**. It is the single control-plane and service-plane substrate spanning the complete execution lifecycle, not only the agent loop. It covers input admission, hooks, middleware, model attempts, tools, web search, approvals, extension callbacks, commands, jobs, compaction, background work, and subagent delegation. Every other subsystem composes on top of this contract rather than inventing parallel identity, scope, or cancellation channels.

The central rule is:

> Execution Context is never implicitly sent to the model. Model Context is an explicit, budgeted projection of execution data and canonical history.

---

## 1. Why a Unified Execution Context Is Necessary

A harness can have an excellent request projector and still lose execution identity immediately after the model returns a tool call. Consider this trajectory:

```text
User request
  -> app-server creates turn_id = "turn-7"
  -> RuntimeSession refreshes an extension scope
  -> Agent starts with a cancellation token but no invocation identity
  -> two tools run in parallel
  -> an RPC extension handles one tool using its currently active scope
  -> the tool requests credentials and starts a nested search
  -> a child agent is spawned
  -> the parent turn is cancelled
```

Without a shared execution contract, each arrow becomes a separate translation problem. The app-server knows `turn-7`; the core loop knows only a numeric turn; the tool knows only `call_id`; the RPC adapter knows whichever scope was most recently written; the credential prompt cannot reliably identify its originating operation; the child receives a new session but may retain root-bound services.

The resulting defects are architectural rather than cosmetic:

1. **Identity fragmentation.** Session, agent, run, app-server turn, loop turn, model attempt, tool call, and nested operation have no common lineage.
2. **Ambient scope attribution.** Mutable `active_scope` slots and contribution-build-time bindings make concurrent work depend on which callback ran most recently.
3. **Broken control propagation.** Fresh cancellation tokens at command, hook, RPC, job, and approval boundaries detach work from its caller.
4. **State without lifecycle semantics.** Host metadata, session metadata, transcript messages, extension state, and ad hoc tool captures are not a substitute for typed app/user/session/invocation state.
5. **Service overexposure or service loss.** A tool either captures broad root services at construction or receives no artifacts, memory, credentials, and interaction services at execution time.
6. **Unsafe delegation.** Copying a parent context can leak state and authority; constructing a fresh root context can lose lineage, budget, and policy.

Execution Context addresses all six with one invocation model and explicit, capability-scoped views.

### Relationship to current seams

The proposal extends existing contracts rather than introducing a parallel prompt mechanism:

- `ToolContext` currently carries call-local fields and cancellation in `crates/loom-core/src/tool.rs`.
- `AbiExecutionScope` carries extension session/agent/workspace identity and host metadata in `crates/loom-ext/src/abi/scope.rs`.
- `ModelRequest` carries model-input data; under the unreleased `0.1.0` clean-refactor policy, its standalone `cancel` field is removed in place in favor of `ModelAttemptContext` (no dual-carrier compromise).
- `ScopedServiceRouter` already provides capability and generation checks in `crates/loom-ext-host/src/router.rs`.
- `ChildSessionMode::Fresh` already establishes transcript isolation in `crates/loom-subagent/src/contracts.rs`.

The new system supplies the missing common execution semantics across these seams.

---

## 2. Four Data Planes and Their Boundaries

Execution Context becomes manageable only when four kinds of data are kept distinct.

| Plane | Examples | Serialization and lifetime | Model visibility |
| :--- | :--- | :--- | :--- |
| **Local services** | Stores, clients, credential broker, clock, event sinks, memory backend | Process-local, non-serializable, injected and capability-scoped | Never automatic |
| **Propagation metadata** | Execution IDs, trace parent, bounded baggage, remaining timeout, opaque call lease | Small, validated, optionally transported across process boundaries | Never automatic |
| **Execution state** | App preferences, user state, session state, invocation scratch, operation scratch | JSON values with explicit scope; durable only where declared | Only through explicit projection |
| **Model Context** | `S0` instructions and tools, `S1` baseline, `S2` transcript, `S3` working tail | Request-specific projection governed by Context Engineering | Explicitly sent to the model |

These planes answer different questions:

- **Services:** “What may this operation do?”
- **Metadata:** “Which operation is this, and how does it relate to other work?”
- **State:** “What data has this execution produced or remembered?”
- **Model Context:** “What should the model read on this attempt?”

A state value such as `last_search_handle` does not appear in a prompt merely because a tool wrote it. A hook or projector must deliberately render it into `S3`, or a later tool must read it and return selected content. Conversely, transcript compaction does not erase invocation state, and clearing invocation state does not rewrite canonical history.

The Context Engineering “Working Memory” inputs map onto these planes rather than forming a separate state store. Long-lived plan/goal data and mode policy normally live in `Session` state or existing runtime session fields; per-invocation anti-loop counters and scratch data live in `Invocation` state; remaining rollout budget is a control handle in `ExecutionControl`, not a JSON state value. `S3` contributors read those sources explicitly and render bounded, non-secret projections.

---

## 3. Core Model: Environment, Session, Invocation, and Views

### 3.1 Structural overview

```mermaid
flowchart TD
    H["HostEnvironment: process services and factories"] --> S["SessionContext: session identity, branch, stores, policy"]
    S --> I["InvocationContext: one input-to-response cycle"]
    I --> R["ReadonlyContext: immutable instruction/projection view"]
    I --> C["Context: hooks, callbacks, middleware"]
    C --> T["ToolContext: tool identity and tool-only actions"]
    I --> M["ModelAttemptContext: provider, retry, headers"]
    C --> D["ChildExecutionSpec"]
    D --> CS["New SessionContext"]
    D --> CI["New InvocationContext"]
```

`HostEnvironment` and `SessionContext` belong to runtime assembly. The core loop consumes an `InvocationContext` and derives restricted views. Heavy dependencies unrelated to a specific invocation should still be constructor-injected into tools and providers; Execution Context is not a replacement for ordinary dependency injection.

### 3.2 `HostEnvironment`

The process-level composition root owns:

- provider and model catalogs;
- extension hosts and service factories;
- optional app/user state backend factories;
- tracer, clock, and host execution policy;
- global resource and permission ceilings.

It is not passed wholesale to tools. It constructs narrower session and invocation environments.

### 3.3 `SessionContext`

A session execution environment owns:

- `session_id`, active branch/leaf, agent identity, and workspace/layout data;
- session store, blob store, and session state accessor;
- host-stamped principal and trust information;
- effective permission ceilings;
- session-scoped service facades;
- session-lifetime cancellation and cleanup.

A branch switch or fork derives a new session view. Existing invocations retain their original branch identity; they never consult a mutable “current session” slot to rediscover themselves.

### 3.4 `InvocationContext`

An invocation is one complete input-to-final-response cycle. It includes steering, model retries, tool batches, compaction, and approval/auth suspension within that request. Independent child agents and detached background jobs receive new invocations linked to the original one.

Illustrative target shape:

```rust
pub struct InvocationContext {
    identity: InvocationIdentity,
    control: ExecutionControl,
    services: Arc<dyn ExecutionServices>,
    state: Arc<dyn StateAccessor>,
    initial_input: AgentInput,
}

pub struct InvocationIdentity {
    pub session_id: String,
    pub branch_id: Option<String>,
    pub agent_id: String,
    pub invocation_id: String,
    pub parent_invocation_id: Option<String>,
    pub root_invocation_id: String,
    pub trigger: ExecutionTrigger,
}

pub struct ExecutionControl {
    pub cancel: CancellationToken,
    pub deadline: Option<Deadline>,
    pub drain: DrainSignal,
    pub budget: Option<ExecutionBudgetHandle>,
    pub trace: TraceContext,
}
```

The app-server's existing request-to-response `turn_id` becomes the `invocation_id`. The core loop's numeric `turn` is renamed or reinterpreted as `step_index`; it is not a second invocation identifier.

`ExecutionTrigger` describes why work exists, for example `UserInput`, `Steer`, `ExtensionCommand`, `ManualCompaction`, `ExtensionJob`, `BackgroundWake`, `Subagent`, or `Custom(String)`. Triggers are labels and policy inputs, not authorization claims supplied by a client.

### 3.5 Capability-scoped views

```rust
pub struct ReadonlyContext {
    // Identity, immutable state snapshot, and explicitly read-only services.
}

pub struct Context {
    invocation: Arc<InvocationContext>,
    frame: ExecutionFrame,
    effects: EffectCollector,
}

pub struct ToolContext {
    base: Context,
    call: ToolCallIdentity,
}
```

| View | Intended consumer | State mutation | Services | Special capabilities |
| :--- | :--- | :---: | :--- | :--- |
| `ReadonlyContext` | Instruction providers and projectors | No | Explicit read-only subset | None |
| `Context` | Hooks, callbacks, middleware, commands | Buffered delta only | Scoped state/artifact/memory/interaction services | Controlled effects |
| `ToolContext` | Tool body and tool callbacks | Buffered delta only | Same as `Context`, narrowed for the call | Credentials, confirmation, nested calls, tool updates |
| `InvocationContext` | Agent runner and runtime controller | Commit coordination | Full invocation services allowed by host | Drain, completion, invocation lifecycle |
| `ModelAttemptContext` | Providers, retry, request-header hooks | No | No general service registry | Attempt identity, cancellation, deadline, trace |
| `MiddlewareContext` | Model/tool/compaction middleware | No (delegates to active view) | Read-only view of active Execution Context | Point metadata and bounded `Next` budget; never duplicates `cancel`/`deadline`/`attempt` |

Unlike ADK's current Python aliases, `Context` and `ToolContext` are distinct Rust types. Calling `request_credential` outside a tool is a compile-time impossibility rather than a runtime `ValueError`. `ReadonlyContext` exposes an immutable snapshot, not a live mutable session behind a shallow read-only map. `MiddlewareContext` is a lightweight read-only view pointing at the active Execution Context plus point metadata and the `Next` budget—never a second carrier of `cancel`, `deadline`, or `attempt`.

`ModelRequest` remains the sole value passed through model middleware to `ModelProvider::stream`. It carries a `ModelAttemptContext`; under the unreleased `0.1.0` clean-refactor policy, the legacy `ModelRequest.cancel` field is removed in place so there is exactly one cancellation carrier (no dual-carrier workaround). Retry preserves the request payload and model-call identity but derives the next attempt context. Request-header hooks consume this same attempt view, not `ReadonlyContext`.

---

## 4. Identity, Lineage, and Control Semantics

### 4.1 Execution identity

A common `ExecutionRef` identifies the stable part of an operation:

```rust
pub struct ExecutionRef {
    pub session_id: String,
    pub branch_id: Option<String>,
    pub agent_id: String,
    pub invocation_id: String,
    pub operation_id: Option<String>,
    pub parent_operation_id: Option<String>,
}
```

A separate `ExecutionFrame` identifies the current position within that invocation:

```rust
pub enum ExecutionFrame {
    Invocation,
    Step { index: u32 },
    ModelCall { model_call_id: String },
    ModelAttempt { model_call_id: String, attempt: u32 },
    Operation { kind: OperationKind, attempt: u32 },
}
```

The distinction between logical operations and physical attempts matters:

- A model retry keeps `invocation_id` and `model_call_id`, increments `attempt`, and starts a new provider span.
- A tool call keeps its provider-issued `tool_call_id`; its logical `operation_id` remains stable across approval suspension, while resumed execution receives a new operation attempt.
- A nested tool receives a new `operation_id` whose `parent_operation_id` is the calling tool's operation. Parentage is structured data, never encoded only in a formatted call-ID string.
- Compaction and summarization are auxiliary model operations within the invocation, not new user invocations.

### 4.2 Cancellation, deadline, drain, and completion

These controls are related but not interchangeable:

| Mechanism | Meaning | Scope |
| :--- | :--- | :--- |
| **Cancellation** | Abort current work cooperatively and stop issuing dependent work | Parent cascades to linked children only |
| **Deadline** | Latest permitted execution time; child deadline is the minimum of inherited and local limits | Invocation, attempt, operation |
| **Drain** | Stop accepting new work and finish or persist in-flight work cleanly | Session, host, background worker |
| **End invocation** | Complete the current invocation after required result pairing and effect commit | One invocation |
| **Stop after batch/step** | Existing loop control for bounded execution | One invocation |

Cancellation tokens remain explicit and work across threads and runtimes. There are two valid ways to create a root token: entry into a genuinely independent invocation, or an explicitly detached background policy. A hook, RPC adapter, command, or service callback must not create an unexplained fresh root.

A tool-local timeout cancels that tool operation. It does not implicitly make the parent `RunHandle` report cancellation. Parent cancellation does cancel linked foreground tools, model streams, interactions, and child agents.

Across process boundaries, deadlines travel as **remaining duration**, not a sender's wall-clock timestamp. The receiver computes a local monotonic deadline and applies its own stricter ceiling. Durable jobs may additionally persist wall-clock policy for restart decisions.

### 4.3 Explicit propagation, no ambient authority

The primary propagation mechanism is an explicit parameter or a field already flowing through `ModelRequest`, `ToolCallContext`, `ToolContext`, hook contexts, and service calls.

Ambient task-local context is not an authoritative source of identity, policy, state, or services. `loom-core` deliberately has no Tokio dependency, and implicit propagation also fails across manually spawned tasks, thread pools, extension VMs, and process boundaries unless every adapter reproduces it. Instrumentation may maintain ambient span convenience, but execution correctness must not depend on it.

---

## 5. Layered Execution State

### 5.1 Typed scopes instead of string prefixes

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

| Scope | Lifetime and visibility | Durability | Default child-agent behavior |
| :--- | :--- | :--- | :--- |
| `App` | Application-wide, host-defined | Optional host backend | No writes; reads require a grant |
| `User` | Across sessions for one host-authenticated principal | Optional host backend | No writes; reads require a grant |
| `Session` | Current session and active branch | Canonical state-delta entries | Fresh child does not inherit |
| `Invocation` | One invocation and its internal steps | Memory only | Not inherited by a new child invocation |
| `Operation` | One tool, search, command, or callback | Memory only | Never inherited |

State values are bounded JSON data. They cannot contain functions, connections, locks, live service objects, cancellation tokens, or raw credentials. Namespaces prevent unrelated extensions from accidentally sharing keys; scope is a typed field, so no colon-containing key can bypass validation.

`Invocation` corresponds to ADK's `temp:` concept, but it lives in a separate invocation store from the start. It is never written into a shared session map and later stripped from persistence. `Session` state is branch-aware and reconstructed by replaying committed deltas on the active branch.

### 5.2 State changes are effects, not shared-map mutation

```rust
pub struct StateDelta {
    pub key: StateKey,
    pub operation: StateOperation,
    pub base_revision: Option<CommitSeq>,
}

pub enum StateOperation {
    Set(serde_json::Value),
    Delete,
    Append(Vec<serde_json::Value>),
    CounterAdd(i64),
}

pub struct ExecutionEffects {
    pub state: Vec<StateDelta>,
    pub artifacts: Vec<ArtifactRef>,
    pub end_invocation: bool,
    pub suspension: Option<SuspensionRequest>,
}
```

Every callback or tool receives a private overlay over an immutable committed snapshot. Reads see committed data plus the same operation's own writes. Parallel operations never observe each other's uncommitted writes.

Commit follows this algorithm:

1. Finish the operation and validate every delta's scope, namespace, value, size, and base revision against the batch's pre-commit view.
2. Collect operation effects in assistant tool-call source order, not completion order.
3. Detect multiple writes to the same key within one parallel batch. The default is a structured `StateConflict`; only declared commutative operations such as `Append` and `CounterAdd` merge automatically.
4. Merge non-conflicting deltas deterministically. Arbitrary recursive JSON deep-merge is not an implicit conflict policy.
5. Treat the batch as one optimistic-concurrency unit: check its shared `base_revision` (unified on the monotonic `CommitSeq` from [Session Persistence](session-persistence.md)) once against each affected backend immediately before writing. Disjoint writes inside the batch do not make one another stale. A later sequential tool starts from the newly committed view.
6. Commit session-scoped deltas to canonical JSONL entries with execution identity. Commit app/user deltas through their host backends with equivalent optimistic concurrency. Validation and revision failures occur before writes and produce no partial durable commit.
7. Publish effects and resulting events only after the commit outcome is known. Invocation and operation scopes remain memory-only.

There is no distributed atomic guarantee across independent session, app, and user backends. An I/O failure after one backend has already written is surfaced as a partially committed batch with execution identity and must be recovered or compensated by the owning host; the no-partial-commit guarantee applies to pre-write validation and revision conflicts.

Tools requiring strict read-after-write between operations declare `ExecutionMode::Sequential`. This reuses the existing execution-mode contract rather than adding hidden locking around every state read.

### 5.3 Persistence and replay

The JSONL session log (Schema v2, amended cleanly in place with the atomic `Commit` envelope per [Session Persistence](session-persistence.md)) remains the source of truth for durable session facts. Durable state is represented by typed or namespaced state-delta entries carrying:

- session and branch identity;
- invocation and operation identity;
- expected and resulting `CommitSeq` revision;
- canonical delta payload;
- commit timestamp supplied by the injected clock.

State-delta entries do not project as user or assistant messages. Security erasure can remove sensitive state values under host policy, and the erasure itself remains explicit. Invocation and operation state disappear on teardown; durable session state survives compaction because compaction summarizes model history rather than rewriting execution-state history.

---

## 6. Services: Typed, Optional, and Capability-Scoped

`ExecutionServices` and `StateAccessor` are pure port traits used by the core views; `loom-runtime` supplies their concrete facade and state merge engine. Service traits such as `BlobStore` remain in their owning capability crates and reach the views through adapters, so `loom-core` never depends on `loom-runtime`, storage, or network implementations. The facade is not serialized and is not an open string-to-`Any` registry exposed to extensions.

| Service | Owning layer | Execution-time rule |
| :--- | :--- | :--- |
| State | `loom-runtime` and `loom-session` | Optional backends; writes become deltas |
| Artifacts | `loom-artifacts` | Scoped reads/writes, digest verification, bounded paging |
| Memory | Host-provided optional service | Non-authoritative; explicit search and explicit projection |
| Credentials | Host-provided broker | Opaque references and scoped leases, never state values |
| Permission and user input | Core contracts with runtime/app-server implementations | Execution identity plus cancellation and deadline |
| Clock, tracing, events | Runtime | Metadata-only and host-configured |
| Custom extension services | `loom-ext-host` | Existing `ScopedServiceRouter` capability and generation gates |

### 6.1 Artifacts

Artifact methods save or load data through a scoped facade and record the existing core `ArtifactRef` receipts in operation effects. Large data is passed by handle rather than copied into state. When an artifact is exposed to recovery tools or the model, the runtime maps that receipt to the Context Engineering `ContextHandle::Artifact`; session-entry handles follow the separate `ContextHandle::SessionEntry` path. Access to either handle kind is an authorization decision, and knowledge of a digest or entry ID is not treated as a universal capability.

The model may receive a handle in a tool result, but it can read the underlying content only through an enabled reader whose grants are enforced by the host. On `main`, `ScopedBlobStore` already enforces the `blob:` allowlist for child sessions; the target contract evolves it into `ScopedHandleReader` covering both `blob:` and `entry:` handles so a general artifact or session-entry reader cannot bypass the child's grants.

### 6.2 Memory

Execution-time memory search and automatic model-context retrieval are separate consumers of a possible shared backend:

- `Context.memory().search(...)` is an explicit service call made by a tool or callback.
- `S3ContextSource`, part of the proposed Context Engineering contract, is an explicit request-projection contributor.
- Session JSONL remains authoritative for canonical session facts; external memory is optional and non-authoritative.

### 6.3 Credentials and authentication

Raw access tokens, refresh tokens, authorization codes, and client secrets never enter execution state, session JSONL, propagation metadata, traces, or model messages.

The authentication flow is:

```text
ToolContext.request_credential(requirements)
  -> record CredentialRequired suspension
  -> host mediates the authorization interaction
  -> CredentialBroker stores secret material outside execution state
  -> state contains only an opaque credential reference, if needed
  -> resumed tool obtains a lease bound to operation, audience, scopes, and expiry
  -> tool receives an authenticated client or narrowly scoped credential capability
```

A child agent cannot resolve an arbitrary credential reference. Grants are audience- and operation-bound and are not transitive by default.

---

## 7. End-to-End Execution Pipeline

### 7.1 Ordinary input-to-response flow

```mermaid
flowchart TD
    In["CLI / embed / app-server input"] --> Auth["Host authenticates principal and builds SessionContext"]
    Auth --> Inv["Create InvocationContext; app-server turn_id = invocation_id"]
    Inv --> TI["transform_input with Context"]
    TI --> Claim["input.claim (ack without model turn if claimed)"]
    Claim --> Persist["Persist canonical input + InvocationStarted"]
    Persist --> Step["Start agent step"]
    Step --> RO["ReadonlyContext for instructions and projection"]
    RO --> Hook["Context for transform and request hooks"]
    Hook --> Attempt["ModelRequest with ModelAttemptContext for middleware and provider"]
    Attempt --> Intents["OperationCommitPort: batch OperationIntent (source order)"]
    Intents --> Tools["Derive ToolContext for each call"]
    Tools --> Outcomes["OperationCommitPort: per-call OperationOutcome as settled"]
    Outcomes --> FX["Validate and deterministically commit ExecutionEffects"]
    FX --> Event["Emit immutable events with ExecutionRef + ExecutionFrame"]
    Event --> Next{"Another step?"}
    Next -->|Yes| Step
    Next -->|No| End["Complete invocation; discard invocation/operation state"]
```

Every input transformation, model attempt, permission check, user interaction, tool call, nested operation, and emitted event can therefore be attributed to the same invocation without consulting ambient state.

### 7.2 Hooks and middleware

- Input, context, request, lifecycle, and selection hooks receive the appropriate restricted view.
- Model and tool middleware receive a lightweight read-only `MiddlewareContext` referencing the active Execution Context plus point metadata and `Next` budget (never duplicating `cancel`, `deadline`, or `attempt`), along with `ModelRequest` or `ToolCallContext`. Request-header hooks consume the `ModelAttemptContext` embedded in `ModelRequest`.
- Operation intent and outcome write-ahead commits run through `OperationCommitPort` (from [Session Persistence](session-persistence.md)) at the loop/batch boundary: batch source-order `OperationIntent` records commit after preflight/approval binding, and per-call `OperationOutcome` records commit as each call settles. Middleware never writes canonical session JSONL.
- Compaction, system-prompt, and after-assistant middleware receive the real invocation context and cancellation.
- Execution identity is not middleware-rewritable.
- A tool-name or argument rewrite after permission evaluation requires re-resolution, schema validation, and permission re-evaluation. Approval records bind to the validated argument digest.

### 7.3 Work outside the agent loop

The following entry points create or resume explicit invocations/operations instead of synthesizing an unrelated root scope:

- manual compaction;
- extension commands and custom host RPC;
- extension jobs;
- background wake turns;
- provider summarization;
- approval and credential resume;
- host-defined scheduled or proactive work.

Their trigger and lifecycle differ, but their identity, service, state, cancellation, and observability contracts do not.

### 7.4 Events and observability

A uniform envelope avoids adding identical metadata to every event variant:

```rust
pub struct AgentEventEnvelope {
    pub execution: ExecutionRef,
    pub frame: ExecutionFrame,
    pub event: AgentEvent,
}
```

`ExecutionRef` identifies the stable lineage while `ExecutionFrame` distinguishes the step, model attempt, or operation attempt that emitted the event. Events remain immutable after emission. Tracing spans map naturally to `agent.invocation`, `agent.step`, `model.call`, `model.attempt`, `tool.call`, `extension.callback`, and `subagent.invocation`. `ContextReport` may include execution IDs, but never state values, secrets, call leases, or duplicated message bodies.

This envelope is host-internal. Under the unreleased `0.1.0` clean-evolution policy, `PROTOCOL_VERSION = 1` is amended cleanly in place: the inner `session/event` `event` variant payload keeps its shape, while `SessionEventParams` carries first-class required `execution` and `frame` fields (and interaction payloads carry required correlation fields) so `loom-app-client` and the TUI correlate events directly without optional-field workarounds.

---

## 8. Tool Actions and Suspension

Tool actions are structured effects consumed by the host. They are not strings that the model must interpret as control flow.

### 8.1 Credential and confirmation requests

`CredentialRequired` and `ConfirmationRequired` are `SuspensionRequest` variants, never `LoomError` classifications. `request_credential` and `request_confirmation` exist only on `ToolContext` and produce a structured suspension associated with:

- canonical `tool_call_id` and logical `operation_id`;
- validated tool-name and argument digest;
- extension identity and generation where applicable;
- invocation and parent-operation lineage;
- expiry and cancellation policy.

The original arguments remain in the canonical assistant tool call. Suspension records reference that entry rather than duplicating arguments into a new model-visible synthetic message.

A parallel tool batch has explicit suspension semantics:

1. Every admitted tool runs to a completed result or a suspension unless the batch is cancelled; a first suspension does not implicitly cancel siblings.
2. Outcomes are collected in source order. Only completed siblings' state/artifact effects commit at suspension time, using the batch revision rules. A suspended attempt's uncommitted overlay is discarded, so its resumed attempt commits those changes exactly once. Any data required for resume must be explicit in the durable suspension record; external side effects before suspension must be idempotent under the logical operation ID or otherwise encoded in that record.
3. Completed tool results and the batch suspension record are persisted canonically. All suspension requests in the batch are aggregated; no next model call occurs until every request has resolved. A completed sibling's `end_invocation` is deferred until all suspensions resolve and is discarded if the batch is cancelled.
4. Resolved operations resume as new attempts while completed siblings retain their persisted results. Pending interactions are removed on resolution or cancellation.
5. If the invocation is cancelled, unresolved operations receive structured `Cancelled` tool outcomes, and the normalizer restores valid tool-call/result pairing before any later model request.

Two recovery paths must never be conflated:

- **Suspension resume** (resolving `ConfirmationRequired`, `CredentialRequired`, or `UserInput`, whether in process or after restart) re-instantiates the **same logical `invocation_id`** and **`operation_id`** with a new `attempt`.
- **Crash continuation (`Continue work`)** after closing an abandoned invocation as `Interrupted` creates a **new `invocation_id`** linked via `parent_invocation_id` and `root_invocation_id` (see [Session Persistence §8](session-persistence.md#8-recovery)).

A new user request after final response also starts a new invocation. `Invocation` state survives only in-process suspension; it is empty after process reconstruction. Data required for crash-safe resume must live in durable `Session` state or the durable suspension record.

Resume then performs all of the following:

1. Resolve the exact session, invocation, and operation from authoritative host state.
2. Re-check extension generation and current permission policy.
3. Verify the argument digest and single-use approval/credential grant.
4. Create a new operation attempt linked to the same logical operation.
5. Preserve tool-call/result pairing before ending or continuing the invocation.

### 8.2 `end_invocation`

`end_invocation` is cooperative completion. It takes effect only after the current tool batch has produced valid results and commitable effects. It cannot leave unmatched tool calls or bypass canonical persistence. Cancellation remains the mechanism for immediate abort; drain remains the mechanism for stopping new work.

---

## 9. Example: Web Search Across Multiple Steps

A web-search tool demonstrates why identity, state, services, and projection must work together.

```text
Model call "model-3" returns tool call "call-9"
  -> core derives operation "op-9" with parent model/step lineage
  -> preflight validates arguments and evaluates the permission snapshot
  -> ToolContext obtains a search-scoped credential lease, if required
  -> SearchProvider executes under min(invocation deadline, tool deadline)
  -> full response is saved as blob "blob:abc..."
  -> tool writes Invocation state search/last_handle = "blob:abc..."
  -> tool returns a bounded summary, provenance, and the handle
  -> effects commit and ToolExecutionEnd carries invocation/op identity
  -> a later tool reads search/last_handle and pages through the artifact
  -> a projector explicitly renders only the selected excerpt into S3
```

The search provider and HTTP client may be constructor-injected. Execution Context supplies what changes per call: identity, cancellation, remaining deadline, credential lease, state, artifact access, and trace correlation.

Cancellation of `op-9` stops the HTTP request and artifact work for that operation without pretending the entire invocation was cancelled by the user. The raw credential and full search response never appear in propagation metadata or session state.

---

## 10. Subagent Derivation and Isolation

Delegation uses two separate specifications:

- **`ChildContextManifest`**, from [Context Engineering](context-engineering.md) (implemented on `main`), describes model/task data: `task_brief`, `context_refs`, `constraints`, `completion_criteria`, `return_contract`, `context_budget`, and `return_budget`.
- **`ChildExecutionSpec`** describes execution derivation: identity, state, services, policy, cancellation, deadlines, budgets, and lifecycle. It narrows execution ceilings against values including `manifest.context_budget` rather than duplicating that field.

The four derivation verbs have precise meanings:

- **Inherit:** safe lineage or shared monotonic accounting continues from the immediate parent.
- **Reset:** child-owned identity and state are created fresh.
- **Narrow:** an effective parent/host ceiling is intersected with a child limit.
- **Grant:** an otherwise absent capability is explicitly added by host policy for this child.

| Context element | Derivation rule |
| :--- | :--- |
| Session and invocation IDs | Reset; record immediate parent and root lineage |
| Transcript and session state | Reset; `ChildSessionMode::Fresh` is the only session mode |
| Invocation and operation state | Reset; never share the parent's scratch map |
| Trace and root lineage | Inherit and create a child span |
| Rollout budget | Inherit the shared monotonic budget; optionally narrow with a child cap |
| Permission and tool ceilings | Narrow from the immediate parent's effective values |
| Deadline and run limits | Narrow to the minimum inherited and local limit |
| Artifact handles | Grant manifest-approved handles plus structurally registered child-created handles |
| App/user state | Default deny writes; reads require explicit grants |
| Memory | Optional scoped facade; no ambient parent-session search |
| Credentials | Never share raw secrets; grant only scoped broker/lease access |
| Approval, UI, and user input | Default deny; optionally grant child-scoped brokers |
| Host metadata | Reset, then copy only host-allowlisted values |
| Foreground cancellation | Link to the spawning tool operation |
| Background cancellation | Detach from the parent turn but bind to session/host lifetime and descendant policy |

Every child tool, hook, middleware, header hook, job, and service call uses the real child `session_id`. A separate `child_event_scope` with a root session ID is not part of the target design. Root correlation is represented by lineage fields, not by overwriting the executing session identity.

Children do not write directly into the parent's effects or session state. They return structured results and coordinator notifications. Handle grants are non-transitive: a grandchild receives only handles explicitly re-granted from the child's authorized set.

---

## 11. Process, Wire, and Resume Boundaries

### 11.1 `ExecutionEnvelope`

Only a small, explicit envelope crosses process boundaries:

```rust
pub struct ExecutionEnvelope {
    pub execution: ExecutionRef,
    pub traceparent: Option<String>,
    pub baggage: BTreeMap<String, String>,
    pub remaining_timeout_ms: Option<u64>,
    pub call_lease: Option<String>,
}
```

Baggage is bounded, namespaced, deterministic, and filtered by direction and trust level. It never contains credentials, personal data, permission decisions, or internal service details. Receivers sanitize invalid or untrusted values rather than merging them blindly over trusted local metadata.

The envelope never contains:

- live service handles or cancellation tokens;
- full state snapshots;
- permission snapshots or approval decisions;
- raw session stores or unrestricted artifact access;
- secrets.

### 11.2 Native, Lua, and RPC extensions

Native Rust code receives typed context directly. Lua and RPC adapters receive the corresponding ABI view and a unique call identity for every tool, hook, middleware, command, and lifecycle callback.

When an extension calls back into a host service, it supplies the opaque `call_lease`. The host mints an unguessable token bound to `(extension_id, generation, session_id, invocation_id, operation_id)` and accepts it only from that extension until expiry, cancellation, or teardown. The host resolves the authoritative invocation and operation, then applies generation, capability, scope, cancellation, and deadline checks. Plugin-supplied session IDs or authority claims are ignored. Unknown, mismatched, or expired leases fail closed. Leases are redacted from traces, logs, events, and `ContextReport`.

A shared mutable `active_scope`, a deepest-active-call heuristic, and a fallback to `AbiExecutionScope::root(...)` are not valid recovery mechanisms under this contract.

### 11.3 App server and MCP

The app server authenticates the client and constructs invocation identity on the server. Clients may supply trace propagation and deadlines, but cannot stamp session ownership, permission, extension generation, or credential grants. Under the unreleased `0.1.0` policy, `PROTOCOL_VERSION = 1` is amended cleanly in place with first-class required correlation fields on `SessionEventParams` and interaction payloads rather than optional-field workarounds.

MCP servers do not receive Loom state or general host services. Existing MCP progress and cancellation remain the control path; only explicitly allowed, bounded trace metadata may be added.

### 11.4 Resume and reconstruction

Durable records may contain execution lineage, state deltas, logical operation IDs, suspension records, validated argument digests, artifact references, and budget/deadline policy. They do not contain live services, waiters, cancellation handles, span objects, or secrets.

Suspension resume reconstructs the host and session environment, replays the active branch's durable state, re-resolves services, re-checks policy and extension generation, and creates fresh local control handles and operation attempts under the **same logical `invocation_id` and `operation_id`**. By contrast, crash continuation (`Continue work` after an abandoned invocation is closed as `Interrupted`) starts a **new `invocation_id`** linked via `parent_invocation_id` and `root_invocation_id`. Memory-only `Invocation` scratch from the old process is not restored; crash-safe inputs must come from durable `Session` state or the suspension record. Background work resumes only under an explicit host lifecycle policy.

---

## 12. Failure Semantics and Security Invariants

1. **Fail closed on missing authority.** An absent broker, unknown lease, stale generation, invalid grant, or unresolved principal denies the associated privileged operation.
2. **Identity is host-stamped.** Model arguments, extension payloads, and client metadata cannot elevate session, agent, permission, or principal identity.
3. **Effects are deterministic.** Parallel completion order cannot decide durable state. Conflicting writes fail unless their operations are explicitly commutative.
4. **Cancellation is scoped.** Operation cancellation, invocation cancellation, drain, and completion remain distinguishable in events and errors.
5. **No secret projection.** Secrets never enter state, baggage, traces, canonical messages, or provider payloads.
6. **No ambient context recovery.** A missing context is an error; the system does not guess from the most recent callback or deepest active call.
7. **No authorization through visibility.** Tool exposure and metadata filtering are ergonomic controls, not substitutes for preflight and service-side authorization.
8. **No history rewriting for execution state.** State deltas append durable facts; they do not mutate projected transcript entries or silently alter cache epochs.
9. **Bounded propagation.** Metadata count, key/value sizes, state values, artifact pages, and operation payloads have host-enforced ceilings.
10. **Secondary-host composability.** Every optional state, memory, credential, propagation, and child policy can be replaced or disabled without `loom-coding-agent`.

Error mapping is explicit:

- `StateConflict` uses a new domain-agnostic `ErrorKind::Conflict` with `details.code = "state_conflict"`; retry is permitted only after obtaining a new state snapshot.
- `ContextLeaseExpired` uses `ErrorKind::Permission` with `details.code = "context_lease_expired"` and fails closed.
- `DeadlineExceeded` uses the existing `ErrorKind::Timeout` with `details.code = "deadline_exceeded"`; `Cancelled` keeps the existing kind.
- `CredentialRequired` and `ConfirmationRequired` are `SuspensionRequest` variants, never tool errors and never synthetic tool failures.

All mappings preserve the existing `LoomError.phase` and `LoomError.details` conventions.

---

## 13. Crate Ownership and Implementation Order

| Crate | Owned responsibility | Secondary-host control |
| :--- | :--- | :--- |
| `loom-core` | Invocation/frame identity, context views (including lightweight read-only `MiddlewareContext`), pure service-port, `OperationCommitPort`, and state-accessor traits, state delta (`base_revision: CommitSeq`)/effect contracts, loop/tool/hook/middleware propagation, cancellation semantics | Inject context factory and providers; no I/O or application assumptions |
| `loom-runtime` | Host/session/invocation assembly, concrete typed service facade, `OperationCommitPort` (batch intent / per-call outcome commits), state overlay/merge/commit, command/job/compaction integration | Replace factories/backends; disable optional services |
| `loom-session` | Durable state-delta entries (`CommitSeq` revision), atomic `Commit` envelope (`CURRENT_SCHEMA_VERSION = 2` amended in place), and branch replay | Choose store implementation; omit durable state service |
| `loom-artifacts` | Blob implementation and scoped artifact adapters (`ScopedBlobStore` evolving to `ScopedHandleReader`) | Replace or disable blob backend |
| `loom-compaction` | Context-aware compaction middleware/handler propagation and cancellation | Replace handlers or disable compaction without losing invocation identity |
| `loom-ext` / `loom-ext-host` | ABI views, lease-aware service calls, capability and generation enforcement | Custom adapter, service, scope policy, or no extension host |
| `loom-script` / `loom-ext-rpc` | Per-invocation adapter propagation and cancellation | Optional adapters; no ambient authority |
| `loom-protocol` / `loom-app-server` | Clean in-place `PROTOCOL_VERSION = 1` amendment: invocation identity, required `execution`/`frame` event and interaction correlation, request cancellation, authoritative interaction targeting | Custom backend and host authentication/policy |
| `loom-app-client` | Consume first-class `execution`/`frame` correlation on `SessionEventParams` and interactions (inner event payloads unchanged) | Custom client or transport |
| `loom-subagent` | `ChildExecutionSpec` and derivation policy | Replace/disable child services and derivation policy |
| `loom-providers` | Consume `ModelAttemptContext`; wire-only encoding | Provider-specific implementations, no execution services |
| `loom-coding-agent` | Reference host state keys, service wiring, web-search and delegation examples | Never a harness dependency |

Implementation should proceed in this order, with regression tests introduced before each behavioral change:

1. **Core contracts.** Add dedicated execution modules, invocation/frame identity, restricted views, event envelopes, and explicit propagation through the loop, tools, hooks, middleware, and permission interactions.
2. **Runtime state and services.** Add state overlays, deterministic commit, durable session deltas, service facades, and coverage for commands, compaction, jobs, and summarization.
3. **Extension boundaries.** Replace ambient scope recovery with per-call ABI context and leases across native, Lua, and RPC adapters.
4. **App server and protocol.** Unify `turn_id` with `invocation_id`, amend `PROTOCOL_VERSION = 1` cleanly in place with first-class required `execution`/`frame` correlation fields, request cancellation, and authoritative interaction correlation.
5. **Subagent derivation.** Implement `ChildExecutionSpec`, remove root-session scope rewriting, and enforce state/service/grant isolation.
6. **End-to-end examples.** Use web search and a secondary host to prove credentials, artifacts, invocation state, cancellation, resume, and explicit model projection.

New core execution code should live in dedicated modules rather than expanding files already close to the repository's 1,000-line ratchet.

---

## 14. Verification Strategy

Tests remain deterministic and offline, using `ScriptedProvider`, memory stores, wiremock, and fake propagators.

### Core contract tests

- The same invocation and parent lineage is observed by preflight, permission, middleware, tool body, after-hooks, and emitted events.
- Model retries preserve model-call identity and increment only the attempt; event envelopes distinguish attempts through `ExecutionFrame`.
- Parallel tools receive isolated state overlays and deterministic source-order commit; same-key writes conflict rather than depending on completion order.
- Parallel batches aggregate multiple suspensions, preserve completed sibling results, commit completed effects once, discard suspended-attempt overlays so resumed attempts commit exactly once, and issue no model call until all requests resolve.
- Nested calls carry structured parent operation IDs.
- Operation-local cancellation does not falsely mark the parent invocation cancelled.
- Execution identity cannot be rewritten by middleware, and post-approval argument changes revalidate.

### Runtime and persistence tests

- One tool writes invocation state and a later tool reads it; invocation teardown removes it.
- Session state survives process reconstruction and compaction, while branch forks replay only their active delta path.
- Validation failures and stale revisions return `StateConflict` before any durable write; an I/O failure across independent backends is reported as a partial batch commit for host recovery rather than falsely claiming distributed atomicity.
- Commands, jobs, compaction, and summarization carry explicit context and real cancellation.

### Extension and wire tests

- Concurrent native, Lua, and RPC callbacks on shared hosts cannot cross-attribute sessions or operations.
- Service callbacks require valid leases; unknown leases and plugin-supplied authority fail closed.
- Cancellation and remaining deadlines cross RPC boundaries without creating fresh roots.
- App-server pending interactions are cleaned up on cancellation and resolve only against their authoritative session/operation.

### Subagent and secondary-host tests

- Children receive fresh session/invocation state, narrowed policy, shared budget lineage, and only explicit service/handle grants.
- Foreground cancellation, background detachment, and descendant cleanup follow the configured matrix.
- Grandchildren do not inherit grants transitively.
- A secondary host replaces and disables app/user state, memory, credentials, propagators, and child policies without `loom-coding-agent`.
- Sensitive execution state and credentials never appear in captured `ModelRequest` data unless a host deliberately projects non-secret content.

---

## 15. Deliberate Design Trade-Offs

1. **Explicit propagation over ambient convenience.** Passing context through traits and request structs increases signature churn, but removes last-writer-wins attribution and task/thread/process propagation gaps.
2. **Distinct view types over one universal context object.** More types are required, but tool-only authority and read-only constraints are enforced by the Rust type system.
3. **Private overlays and conflict errors over shared last-writer-wins state.** Parallel tools cannot casually overwrite the same key, but replay and debugging remain deterministic.
4. **Typed scopes over string prefixes.** Hosts must use structured keys, while validation cannot be bypassed by naming tricks.
5. **Opaque credential leases over serializable auth state.** Resume requires a broker, but secrets never become transcript or state data.
6. **New child invocations over shared parent scratch state.** Parent-to-child data transfer requires explicit handles and manifests, which is exactly the isolation boundary needed for independent delegation.
7. **Small wire envelopes over serializing the whole context.** Remote adapters must call back through governed services, but no service or authority graph accidentally crosses a trust boundary.
8. **Execution Context and Model Context remain separate systems.** Two projection paths must be understood, but neither token budgets nor cache stability are compromised by runtime control data.

Execution Context makes every operation attributable, every service capability explicit, every state transition replayable, and every child derivation narrow by construction. Context Engineering then decides which non-secret results of that execution deserve to consume model attention.

## References

- [Google ADK: Agent Context](https://adk.dev/context/)
- [Google ADK: Session State](https://adk.dev/sessions/state/)
- [OpenAI Agents SDK: Context](https://openai.github.io/openai-agents-python/context/)
- [LangChain: Context](https://docs.langchain.com/oss/python/concepts/context)
- [LangGraph: Runtime](https://docs.langchain.com/oss/python/langgraph/runtime)
- [OpenTelemetry: Context Propagation](https://opentelemetry.io/docs/concepts/context-propagation/)
- [OpenTelemetry: Baggage API](https://opentelemetry.io/docs/specs/otel/baggage/api/)
- [gRPC: Deadlines](https://grpc.io/docs/guides/deadlines/)
- [gRPC: Cancellation](https://grpc.io/docs/guides/cancellation/)
- [gRPC: Metadata](https://grpc.io/docs/guides/metadata/)
