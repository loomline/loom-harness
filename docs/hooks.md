# Hooks in `loom-harness`

English | [中文](zh/hooks.md)

> Companion design record: [2026-12-23-hooks-system.md](../.agents/notes/implemented/architecture/2026-12-23-hooks-system.md)
>
> Cross-cutting plan: [System Optimization Plan](system-optimization-plan.md) · Substrate: [Execution Context](execution-context.md)
>
> This document describes the target hooks architecture under the 0.1.0 clean
> breaking refactor policy (legacy dual paths such as `before_tool_call` vs
> `before_tool_call_typed` are dropped rather than retained as permanent shims).
> Section 4 maps pre-refactor `Hook` methods onto the target catalog for
> migration reference.

An agent harness lives or dies by its interception surface. Every capability
an extension can offer — permission gates, prompt shaping, context injection,
model routing, compaction policy, progress reporting, audit — is ultimately a
well-placed, well-behaved hook inside one agent loop. When each hook point
invents its own return-value conventions, ordering rules, and failure
behavior, extensions become fragile compositions of special cases, and every
new interception point multiplies the inconsistency.

This article describes the unified hooks architecture for `loom-harness`:
five dispatch semantics shared by all hook points, a complete hook point
catalog, deterministic registration and lifecycle rules, explicit failure and
cancellation contracts, a single wire schema across the three extension
runtimes, and the microkernel layering that lets secondary hosts enable,
replace, or disable every point without `loom-coding-agent`.

---

## 1. Why a Unified Hooks Architecture

`loom-harness` already separates interception (`Hook` trait methods) from
around-advice (the `Middleware` onion). That split is correct and stays. What
the current design lacks is a *shared vocabulary* for everything around those
methods: how results compose across multiple handlers, which errors abort a
run and which are recorded, how registrations are ordered and revoked, and
how decisions travel identically across in-process Rust, an isolated Lua VM,
and an out-of-process RPC extension.

A survey of production agent systems shows that these unspecified corners —
not the hook catalog itself — are where hooks architectures fail:

| External lesson | Consequence for this design |
| :--- | :--- |
| Gemini CLI hooks never fire on its ACP path; OpenClaw hooks are skipped on external runtimes; Cursor misses whole tool families | Interception must live on the **single pipeline inside `loom-core`'s loop**. Every host, transport, and subagent path traverses it by construction; there is no "mode" that bypasses hooks. |
| Google ADK overloads `None` / `{}` / truthy returns with opposite meanings on adjacent hooks; Claude Code encodes decisions in process exit codes | All decisions are **typed serde enums**, identical across Rust, Lua, and RPC. No truthiness sentinels, no exit-code protocol. |
| Claude Code, Gemini, and Cursor default to fail-open on hook errors, silently disabling security gates; VS Code deliberately fails open on notifications to protect liveness | Failure policy is **declared per hook point**: interception fails closed by default (with explicit `FailOpen` liveness/fallback boundary exceptions in Sections 2 and 4), and notification fails open. Extensions cannot override it. |
| LangChain's `request.override` is request-scoped while Vercel's `prepareStep` silently rewrites durable loop state | Payload types distinguish **request-only projection** from **durable actions**. Neither can masquerade as the other. |
| MAF binds approvals to arguments, so a post-approval rewrite is a TOCTOU hole | All argument transforms run **before** permission evaluation, with re-validation and re-approval after any rewrite (already the loom invariant). |
| Claude Code needed `stop_hook_active` plus an 8-continuation cap after runaway Stop-hook loops; Tapable's loop hooks have no iteration cap | Every "continue running" decision carries an **activation flag and a hard cap**. |
| OpenClaw gates conversation access, prompt modification, and model-request interception as separate privileges | Capabilities are **data-plane specific**, not one blanket `hook:register`. |
| VS Code uses per-listener budgets, a shared dispatch budget, strike-count quarantine, and re-materialized cancellation tokens across processes | Timeouts, cancellation, and circuit breaking are **first-class dispatch mechanics**, not adapter-specific afterthoughts. |

---

## 2. Three Extension Styles, Five Dispatch Semantics

Extensions interact with the loop in three styles. The first two travel
through flat, ordered handler chains; the third is the existing middleware
onion and is unchanged.

- **Observe** — lifecycle and telemetry notifications. Return values are
  ignored; failures are recorded, never fatal.
- **Intercept** — transform, gate, or claim a value at a defined point.
  Decisions are typed; failures follow the point's declared policy.
- **Wrap** — around-advice with an explicit `next` continuation callable
  zero, one, or many times (retry, fallback, caching, short-circuit). This is
  `Middleware` today: first registered is outermost.

Every flat hook point declares exactly one of five dispatch semantics. The
declaration is part of the point's contract, not a registration option.

| Dispatch | Handler return | Composition rule | Failure policy | Concurrency |
| :--- | :--- | :--- | :--- | :--- |
| `Notify` | `Result<(), HookError>` | All handlers run in order; results ignored | **FailOpen**: record on the extension, continue | Serial (bounded parallel optional) |
| `Transform` | `Result<Option<T>, HookError>` | Waterfall: `None` keeps the current value, `Some(v)` replaces it for the next handler | **FailClosed** by default (tool domain: `ToolError`); liveness boundary `turn.end` explicitly declares **FailOpen** by point contract (eligible for strike-count quarantine) | Serial only |
| `Gate` | `Result<Verdict, HookError>` | First non-`Continue` verdict short-circuits the chain | **FailClosed** | Serial only |
| `Claim` | `Result<Option<R>, HookError>` | First `Some(r)` wins ("handled"); remaining handlers are skipped | **FailClosed** by default; liveness/fallback boundary points (`run.before_settle`, `compact.summary`) explicitly declare **FailOpen** by point contract (eligible for strike-count quarantine) | Serial only |
| `Around` | `next(req)` called 0..N times | Onion; first registered is outermost | FailClosed | Existing `Middleware` |

Three design rules keep the semantics honest across runtimes:

1. **Decision and failure are separate channels.** `Ok(Verdict::Deny)` is a
   deliberate policy answer; `Err(HookError)` is a broken extension. They
   differ in audit records, persistence behavior, and UI presentation. A veto
   must never have to impersonate an error, and an error must never silently
   become a veto.
2. **`Option<T>` replaces truthiness.** `None` always means "no opinion";
   valid values like `false`, `0`, or an empty list are never ambiguous.
3. **No parallel bail, no general fixpoint loop.** Parallel first-handled
   arbitration is non-deterministic across three runtimes with different
   latencies, and unbounded re-dispatch loops are a hang hazard. "Keep the
   agent running" is expressed as a bounded action on `turn.end` and
   `run.before_settle` (Section 3), not as a generic loop primitive.

---

## 3. Decision Types

A small set of shared enums covers the catalog. The same types serialize to
Lua tables and RPC JSON, so all three runtimes speak one protocol.

```rust
enum Verdict {
    Continue,
    Deny { reason: String },
    Ask { reason: String },
}

enum ToolGate {
    Allow,
    Rewrite { arguments: serde_json::Value }, // re-resolved + re-validated
    DenyToModel { reason: String },           // model-visible policy error; loop continues
    Ask { reason: String },
    AbortRun { reason: String },              // fatal; run ends
}

enum ToolResultAction {
    Continue,
    Replace(ToolResult),
    Block { reason: String },                 // Permission error result; chain stops
}

struct TurnEndAction {
    items: Vec<ContextItem>,                  // durable, provenance-tagged
    control: TurnControl,
}

enum TurnControl {
    Continue,
    ForceContinue,                            // bounded by continuation cap
}
```

`DenyToModel` versus `AbortRun` encodes the seam-scoped recovery rule: a
tool-seam denial feeds a sanitized, model-visible policy error and the loop
continues; a model- or input-seam denial aborts the run. Synthetic tool
results produced by denials carry provenance metadata so UIs and audits can
distinguish policy answers from real tool failures — and so providers never
see a call without a paired result.

---

## 4. The Hook Point Catalog

Names are `domain.action`, snake_case. "Migration reference" maps pre-refactor
`Hook` methods or events onto the closed catalog; under the 0.1.0 clean
breaking refactor policy, legacy dual paths are removed rather than kept as
permanent shims. Points marked **new** do not exist today.

### Input and run boundaries

| Hook point | Dispatch | Payload and decision | Failure | Migration reference |
| :--- | :--- | :--- | :--- | :--- |
| `input.transform` | Transform | `&mut AgentInput`, before admission commit | FailClosed | `transform_input` |
| `input.claim` | Claim | `Handled` consumes and acknowledges the input without persisting a model-bound turn (`input.transform -> input.claim -> commit admission`) | FailClosed | **new** |
| `run.start` | Notify | Run metadata | FailOpen | `AgentStart` |
| `run.before_settle` | Claim | About to go idle; may inject items and request `ForceContinue` | FailOpen (point contract; quarantine-eligible) | **new** |
| `run.settled` | Notify | Truly idle, including cancelled and error outcomes | FailOpen | **new** |
| `run.end` | Notify | `AgentEndReason` | FailOpen | `AgentEnd` |

### Turn and model

| Hook point | Dispatch | Payload and decision | Failure | Migration reference |
| :--- | :--- | :--- | :--- | :--- |
| `turn.start` | Notify | Turn index | FailOpen | `TurnStart` |
| `turn.end` | Transform | `TurnEndAction { items, control }`; `ForceContinue` is capped | FailOpen (point contract; quarantine-eligible) | **upgraded**: `TurnEnd` is notify-only today |
| `prompt.assemble` | Transform | `&mut Vec<PromptSection>` | FailClosed | `on_system_prompt` |
| `context.transform` | Transform | Request-only `&mut Vec<Message>` | FailClosed | `transform_context` |
| `context.inject` | Transform | Accumulates `ContextItem`s with provenance and trust | FailClosed | `request_context` |
| `model.convert` | Transform | Request-only message conversion | FailClosed | `convert_to_llm` |
| `model.select` / `model.thinking` | Gate + Transform | `Replace` / `Reject`; catalog-validated between handlers | FailClosed | `model_select`, `thinking_select` |
| `model.headers` | Transform | Accumulates outbound request headers (exclusive header seam) | FailClosed | `provider_headers` |
| `model.request` | Gate + Transform | `&mut ModelRequest`; `Deny` aborts with a `Permission` error; `Ask` routes through the approval service as `SuspensionRequest::ConfirmationRequired` (fails closed if no approval broker is configured or on denial) | FailClosed | `before_provider_request` |
| `model.response` | Transform | Complete assistant `Message`, before transcript append | FailClosed | `after_provider_response` |
| `model.call_start` / `model.call_end` | Notify | Observation (adopted-attempt boundary) | FailOpen | `ModelCallStart`, `ModelCallEnd` |
| `model.attempt_start` / `model.attempt_end` | Notify | Reports each provider attempt (including retries and abandoned attempts) with frame identity (`loom-core`) | FailOpen | **new** |

### Tools

| Hook point | Dispatch | Payload and decision | Failure | Migration reference |
| :--- | :--- | :--- | :--- | :--- |
| `tool.loadout` | Transform | Narrow-only ceiling changes; deferred activation | FailClosed | `tool_loadout` |
| `tool.before` | Gate + Transform | Typed `ToolCallPayload`; `ToolGate` decision; rewrites re-validated before permission | ToolError | `before_tool_call_typed` (+ explicit `AbortRun`) |
| `tool.after` | Transform + Gate | `ToolResultAction`; shares the tool's timeout budget | ToolError | `after_tool_call_action` |
| `tool.progress` | Notify | Partial results from an optional tool update channel | FailOpen | **new** |
| `tool.start` / `tool.end` | Notify | Covers success, failure, denial, and cancellation | FailOpen | `ToolCallStart`, `ToolCallEnd` |

### Compaction (contracts owned by `loom-compaction`)

| Hook point | Dispatch | Payload and decision | Failure | Migration reference |
| :--- | :--- | :--- | :--- | :--- |
| `compact.before` | Gate | Preparation view; `Deny` cancels this compaction | FailClosed | **new** |
| `compact.summary` | Claim | A returned summary replaces the default LLM summarization | FailOpen (point contract; falls back to default; quarantine-eligible) | **new** |
| `compact.after` / `compact.failed` | Notify | Result or failure reason | FailOpen | **new** |

### Session, subagents, tasks, and custom events

| Hook point | Dispatch | Notes | Migration reference |
| :--- | :--- | :--- | :--- |
| `session.before_switch` / `.before_fork` / `.before_tree` | Gate | Existing vetoable session mutation hooks | `AbiSessionMutationHandler` |
| `session.start` / `session.shutdown` | Notify | Shutdown drains under a shared global budget | Lifecycle events, budget semantics added |
| `subagent.spawned` / `.ended` / `.progress` | Notify | Emitted by `loom-subagent` with the child session id | **new** |
| `task.spawned` / `task.progress` / `task.ended` | Notify | Emitted by optional `loom-tasks` (symmetric with `subagent.*`; zero cost when disabled) | **new** |
| `custom.emit` | Notify | Extension-authored events bridged to the bus | Fixes the never-emitted `HookEvent::Custom` |

### Streaming

`model.response` stays anchored to the complete terminal `Message` — the
correct default for transcript integrity. Stream-internal interception
(incremental redaction, reasoning-tag extraction) belongs to an `Around`
middleware with stream-transform capability. Any interception declaring
`requires_complete_response()` forces **buffered output**: the loop assembles
the full response, runs verdicts, and only then releases events, with the
time-to-first-token cost reported in run metadata. Per-delta independent
redaction is explicitly unsupported because matches span chunk boundaries.

---

## 5. Hook Points in the Request Pipeline

The catalog lands on the same unified projection pipeline described in
[Context Engineering](context-engineering.md). Every model attempt — normal,
compaction re-projection, or overflow retry — traverses the identical points,
so no path can bypass a gate:

```mermaid
flowchart TD
    In["User input (initial or steered)"] --> IT["input.transform (Transform)"]
    IT --> IC{"input.claim (Claim)"}
    IC -->|"handled"| End["Consumed, no model call"]
    IC --> Persist["Persist canonical user message"]
    Persist --> PA["prompt.assemble (Transform)"]
    PA --> TL["tool.loadout (Transform, narrow-only)"]
    TL --> Proj["RequestProjector (read-only)"]
    Proj --> CT["context.transform (Transform, request-only)"]
    CT --> CI["context.inject (Transform) -> S3BudgetGate"]
    CI --> MC["model.convert (Transform)"]
    MC --> MR{"model.request (Gate + Transform)"}
    MR -->|"deny"| Abort["Run ends: Permission error"]
    MR -->|"ask"| Suspend["SuspensionRequest::ConfirmationRequired"]
    Suspend -->|"approved"| MW["Middleware onion (Around)"]
    Suspend -->|"denied / no broker"| Abort
    MR -->|"continue"| MW
    MW --> Stream["provider.stream()"]
    Stream --> MResp["model.response (Transform, complete Message)"]
    MResp --> TB{"tool.before (Gate + Transform)"}
    TB -->|"deny/ask"| Synth["Synthetic policy tool result"]
    TB --> Exec["Execution (progress: tool.progress)"]
    Exec --> TA["tool.after (Transform + Gate)"]
    TA --> TE["turn.end (Transform: items + control)"]
    TE -->|"ForceContinue (capped)"| Proj
    MW -. "ContextReplaced (capped)" .-> Proj
```

Ordering guarantees already in force remain invariants:

- `tool.before` runs in sequential preflight, in assistant source order,
  **before** any execution and before the tool middleware onion; argument
  rewrites are re-resolved, re-validated, and re-approved.
- `tool.after` runs only when the tool body actually returned, inside the
  remaining tool timeout budget; preflight failures, denials, timeouts,
  cancellations, and panics skip it.
- `StopReason::MaxTokens` batches skip all tool hook points and produce
  synthetic `InvalidRequest` results, preserving call/result pairing.
- Notifications fire for every terminal outcome — success, error, denial,
  and cancellation — never silently dropping an end event.

---

## 6. Registration, Ordering, and Lifecycle

```rust
struct HookRegistration {
    name: String,              // required; used for tracing, blame, quarantine
    point: HookPoint,          // strongly typed catalog entry
    stage: i32,                // default 0; lower runs earlier
    matcher: Option<Matcher>,  // host-evaluated; non-matches are never dispatched
    timeout: Option<Duration>, // overrides the point's default budget
    once: bool,
    scope: ScopeId,            // extension generation / session / named group
}
```

- **Deterministic order.** Handlers sort by `(stage, registration_seq)`;
  ties are FIFO. Bands are conventional (`EARLY = -100`, `DEFAULT = 0`,
  `LATE = 100`). There is deliberately no `before: <name>` constraint —
  name-relative insertion is a source of ordering quirks; stages are total
  and predictable.
- **Host-evaluated matchers.** Match predicates over tool name, namespace,
  and annotation-derived facts (reusing `loom-policy` globs) run in the host.
  Non-matching events are never sent to a Lua VM or an RPC process, avoiding
  per-turn cross-runtime round trips. Arbitrary regex over payloads and
  argument-level expression languages are rejected by design; conditional
  logic belongs inside the handler.
- **Snapshot dispatch plans.** Registration changes compile an immutable
  `Arc<[TapEntry]>`; each dispatch holds a snapshot, so registering or
  revoking mid-dispatch affects only subsequent dispatches. Extension
  generations map directly onto plans: reload swaps the plan atomically and
  stale-generation callbacks are refused.
- **Revocation.** Registration returns an idempotent `Subscription`. `once`
  entries are atomically detached *before* awaiting the handler, so reentrant
  triggers cannot double-fire. Scopes revoke in bulk on reload, and a crashed
  RPC connection revokes every registration it owned.
- **Owner-only dispatch.** Extensions receive registration handles, never
  the ability to fire hook points themselves. `custom.emit` is the single,
  constrained emission channel.
- **Duplicate guard.** One extension registering the same point twice
  without a matcher fails at load; different extensions may coexist freely.

One action fires exactly one interception family. Specialization is
expressed through matchers and annotations, never through parallel,
overlapping event families that double-fire on the same operation.

---

## 7. Failure, Timeout, Cancellation, and Circuit Breaking

### Two budgets, always

Every dispatch carries a per-handler timeout (domain defaults: model 30 s,
`tool.before` 15 s, notifications 5 s) **and a shared dispatch deadline**.
Later handlers see the remaining budget, never a fresh full timeout — worst-
case latency is bounded by the deadline, not by handler count.
`session.shutdown` drains under one global budget (2 s default) across all
handlers, logging and proceeding past stragglers.

### Cancellation is end-to-end

Every invocation receives a `CancellationToken` and an absolute deadline:

- **Core**: all hook awaits `select` on the run's token, closing the current
  gap where a hung non-tool hook stalls a run indefinitely.
- **Lua**: hooks receive the run/turn child token instead of a fresh,
  uncancellable token (current behavior); the VM's instruction-count hook
  aborts bytecode on cancellation, sharing the outer callback deadline.
- **RPC**: the deadline serializes as `timeout_ms`; cancellation travels as
  a `$/cancel` notification carrying the call id and re-materializes as a
  local token in the extension process. Timing out or abandoning a call
  **always sends the cancel notification** — abandoning the await while the
  remote side effect continues is not an acceptable terminal state. Any
  future subprocess-hook package must spawn in its own process group and
  kill the whole group on timeout.

### Quarantine for repeat offenders

The dispatcher tracks consecutive errors and timeouts per registration.
After a threshold (3 by default), a registration is skipped for the rest of
the session with a diagnostic event. `Gate` points and other fail-closed
interception never quarantine — a security gate cannot be voted off by its
own failures. Quarantine applies to `Notify` and the explicitly declared
`FailOpen` boundary points (`turn.end`, `run.before_settle`, `compact.summary`),
where liveness or fallback is the point contract.

### Retry isolation and continuation caps

When `Around` middleware invokes `next` multiple times, per-attempt side
effects (state deltas, audit entries) buffer per attempt and only the
adopted attempt commits; abandoned attempts still count their token spend
against budgets. `ForceContinue` on `turn.end` and `run.before_settle`
carries a `continuation_active` flag: after 8 consecutive continuations with
no intervening tool call (host-configurable), the request is refused and
recorded, making stop-hook infinite loops structurally impossible.

---

## 8. Payloads, Persistence, and Approval Binding

- **Request-only versus durable is a type distinction.** `context.transform`
  and `model.*` receive projection copies that can never reach the canonical
  transcript. Durable writes happen only through explicit channels —
  `turn.end` items, `compact.summary` results, `context.inject` items with
  provenance — each stamped `extension:<id>` with a trust level.
- **Approvals bind to final arguments.** `tool.before` rewrites happen before
  the permission gate; the approval record binds the canonical hash of the
  final arguments, and any later transform invalidates the grant and forces
  re-evaluation. This is a tested invariant, not a convention.
- **Pairing is unbreakable.** Every short-circuit, denial, termination, or
  compaction path synthesizes results for unexecuted calls; a transcript can
  never contain a call without a result. This is a core property test.
- **Injection is budgeted.** Injected context text has a per-hook cap and an
  aggregate cap; overflow spills to the artifact store with a reference left
  in place, never a silent truncation. Delimiter spoofing is neutralized by
  the `ProvenanceFormatter` escaping rules shared with the context system.
- **Audits carry no payloads.** Decision records contain a sequence number,
  hook point, decision, reason, and content hash — not the intercepted
  content. Tracing fields are allowlisted.

---

## 9. Capabilities and Trust

`hook:register` remains the base capability, augmented by data-plane grants
declared in the manifest and enforced at load:

| Capability | Covers |
| :--- | :--- |
| `hook:register` | All points (prerequisite) |
| `context:read` | Points that receive conversation content: `context.*`, `model.*`, `turn.end`, `compact.*` |
| `prompt:modify` | `prompt.assemble`, `context.inject` |
| `model:request` | `model.request` — **not granted by default**, including bundled extensions |
| `tool:intercept` | `tool.before`, `tool.after` (does not require `context:read`) |

Project-layer extensions additionally carry a **definition hash** over the
script content and registration parameters. A changed hash re-triggers the
trust review; an unreviewed definition is skipped. This applies identically
in interactive and headless modes and layers on top of `trust_project`, which
remains user-configuration-only. Extensions never decide project trust.

Secondary hosts can disable an entire point family or an entire runtime via
`ExtensionHostSpec` and `SessionOptions`; the disable switch wins over
injected and preloaded hosts, exactly as with extensions today.

---

## 10. One Wire Schema Across Three Runtimes

The decision enums and payload types are serde contracts shared verbatim by
the three adapters:

| Concern | In-process Rust | Lua VM | RPC extension |
| :--- | :--- | :--- | :--- |
| Decisions | Native enum | Table mirroring the serde shape | JSON mirroring the serde shape |
| Typed payloads | `ToolCallPayload` with spec, origin, annotations | Full typed table (existing) | Full typed JSON — closing the current legacy-bridge gap |
| Tool result actions | `Continue` / `Replace` / `Block` | Same | Same — adding the missing `Block` |
| Loadout keys | — | `deny_namespaces` etc. | Aligned to Lua (current singular/plural drift removed) |
| Hook coverage | All points | All points | The same supported set as Lua, with handshake-time rejection of anything else |
| Cancellation | Token | Token + instruction hook | `timeout_ms` + `$/cancel` call id |

Malformed returns on fail-closed points are hook errors, never silent
passes. The wire channel is strict single-document JSON; non-conforming
output is an error, never auto-promoted to context.

---

## 11. Observability

Hook behavior is measurable through the unified observability contracts
defined in [System Optimization Plan §3.3](system-optimization-plan.md#33-unified-observability-and-diagnostics-loom-core-loom-runtime):

- **`HookAuditRecord`** — per-decision audit records (`sequence`, `point`,
  registration name, `decision`, `reason`, and content hash) emitted through
  tracing and the runtime observer. Raw intercepted payloads and credentials
  are excluded.
- **`HookDispatchSummary` inside `ContextReport`** — aggregate counts of
  handler dispatches per point, timeouts, quarantines, continuation-cap
  refusals, and cancellations.
- **Cross-runtime conformance** — offline suites in `loom-testing` replay
  identical scripted scenarios against all three runtimes, asserting
  byte-identical decisions and ordering for the same registration plan.

---

## 12. Microkernel Layering and Deliberate Design Trade-Offs

| Layer / Crate | Owned responsibility | Secondary-host control |
| :--- | :--- | :--- |
| `loom-core` | Five dispatch semantics, decision enums, in-loop hook points (including `model.attempt_start` / `model.attempt_end`), pairing and continuation-cap invariants, cancellation and budget mechanics | All loop invariants expressed without domain knowledge; no coding-agent concepts |
| `loom-compaction` / `loom-session` | `compact.*` contracts and triggers | Replace the handler or disable compaction entirely |
| `loom-subagent` | `subagent.*` emission | Optional crate; children never exceed parent policy |
| `loom-tasks` | `task.spawned` / `task.progress` / `task.ended` emission | Optional crate, symmetric with `subagent.*`; zero cost when disabled |
| `loom-runtime` | Registry, snapshot plans, matcher evaluation, capability gates, quarantine, audit, session lifecycle points, cross-runtime budget bridging | Every family toggleable via `ExtensionHostSpec` / `SessionOptions` |
| `loom-script` / `loom-ext-rpc` | Shared wire schema adapters; aligned supported sets and cancellation | Either runtime optional; RPC rejects unsupported points at handshake |
| `loom-coding-agent` | Built-in hook wiring only | Reference host; harness crates never depend on it |
| `loom-testing` / `loom-secondary-host` | Cross-runtime conformance suites, no-coding-agent enable/replace/disable proofs | Proves every seam works standalone |

Five trade-offs are deliberate:

1. **No built-in subprocess command-hook runtime.** Claude-Code-style
   `settings.json` shell hooks duplicate what Lua and RPC already provide
   with better isolation and cancellation. A subprocess-hook adapter can be
   built as an external extension package; it does not belong in the kernel.
2. **Extensions never decide trust.** Some products let plugins answer the
   project-trust question. Loom keeps `trust_project` in the user
   configuration layer and adds definition-hash review on top — trust
   decisions move toward the user, never toward the extension.
3. **Matchers are host-evaluated, not arbitrary expressions.** Product
   experience shows argument-level expression languages fail open on
   unparseable input. A closed predicate vocabulary over typed facts is
   smaller, testable, and eliminates most cross-runtime traffic.
4. **Buffered output only on explicit demand.** Fail-closed output
   enforcement requires complete-response verdicts before releasing events.
   Making that an opt-in declaration preserves streaming latency everywhere
   else and reports the cost when taken.
5. **`Around` stays middleware.** Folding onion semantics into flat hook
   chains (return-value-driven `next`) conflates two mental models and makes
   retry isolation impossible to reason about. The existing split is kept
   and strengthened, not unified into one abstraction.

---

## 13. Delivery Order

Work lands in dependency order, each step with failing regression tests
written first and secondary-host proofs included:

1. **Dispatch and failure unification**: declare dispatch semantics per
   point; notifications become fail-open with quarantine; core cancellation
   `select`; Lua child tokens; RPC cancel-on-abandon. Pure core/runtime
   changes against the existing surface.
2. **Wire schema unification**: serde decision enums shared by all adapters;
   RPC gains typed payloads, `Block`, and the aligned supported set; loadout
   key drift removed.
3. **Boundary action points**: actionable `turn.end` with items and capped
   `ForceContinue`; `run.before_settle` / `run.settled`; `input.claim`.
4. **Compaction, attempts, and progress**: the four `compact.*` points;
   `model.attempt_start` / `model.attempt_end`; the `tool.progress` channel;
   `subagent.*` and optional `task.*` notifications.
5. **Registry upgrade**: stages, matchers, `once`, snapshot plans,
   capability tiers, definition-hash trust.
6. **Documentation**: dispatch semantics and catalog tables in
   `docs/architecture.md`; the stale `transform_context` and RPC
   descriptions corrected as the mapping lands.

---

Good hooks architecture treats every interception as an engineered contract:
typed in its decisions, deterministic in its composition, bounded in time and
in what it may continue, explicit about what is projection and what is
persistence, and identical no matter which runtime the extension runs in.
When those boundaries hold, an extension written against a bare secondary
host behaves exactly as it does inside the full reference CLI — and a broken
extension can never take a security gate down with it.
