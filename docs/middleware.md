# Middleware in `loom-harness`

English | [中文](zh/middleware.md)

> Companion design record: [2026-12-23-middleware-system.md](../.agents/notes/implemented/architecture/2026-12-23-middleware-system.md)
>
> Cross-cutting plan: [System Optimization Plan](system-optimization-plan.md) · Persistence: [Session Persistence](session-persistence.md)
>
> This document describes the target middleware architecture under the 0.1.0
> clean breaking refactor policy (legacy methods such as
> `Middleware::after_assistant_message` are retired rather than retained as
> permanent shims). It complements [Hooks](hooks.md), [Approval](approval.md),
> [Execution Context](execution-context.md), and
> [Context Engineering](context-engineering.md). The current `Middleware`
> onion is correct in shape and remains the only around-advice mechanism; this
> document makes its points, ordering, limits, wire protocol, and lifecycle
> explicit.

An agent harness has two distinct ways to intercept execution. Either it offers
a *named point on a pipeline* (observe, transform, gate, claim a value), or it
lets a layer *wrap a call* and decide whether, when, and how many times the
underlying operation runs. `loom-harness` already separates the first — flat
hooks — from the second — the `Middleware` onion. What is missing is the same
shared rigor the hooks architecture brings to flat chains: a closed catalog of
around points, explicit context and cancellation, a repeatable continuation
with hard call limits, per-attempt commit rules, deterministic ordering,
one typed wire schema across runtimes, and observability of the effective
request.

---

## 1. Why Middleware Needs Its Own Contract

`Middleware` today exposes four methods (`model_call`, `tool_call`,
`compaction`, `system_prompt`) plus a linear `after_assistant_message`
callback ([`middleware.rs`](../crates/loom-core/src/middleware.rs)). The onion
composition is correct, and `MiddlewareStack` in
[`loom-runtime/src/middleware.rs`](../crates/loom-runtime/src/middleware.rs)
fixes the built-in slot order. In the unified contract, `model_call` uses
`Media -> Retry -> Compaction -> Budget -> Extension`, `tool_call` owns
`OutputBudget -> Retry? -> Extension`, and `compaction` uses
`Retry -> Extension` around summarization only. Five gaps remain (a sixth —
the raw `CompactionMiddleware` bypass — is already fixed on `main`):

1. **No explicit call context.** Middleware methods receive only their request;
   cancellation, deadlines, attempt identity, execution scope, and remaining
   budget are absent or ambient. `IsolatedMiddleware::model_call` and
   `compaction` create a fresh `CancellationToken::new()`
   ([`adapters.rs`](../crates/loom-script/src/isolated/adapters.rs)), and RPC
   middleware cannot propagate a shared deadline.
2. **Continuation semantics are implicit and inconsistent.** `ModelCallNext`
   is repeatable (`Arc + Clone`) while `ToolCallNext` is `FnOnce`; nothing
   bounds repeated `next` calls, distinguishes abandoned attempts from adopted
   ones, or states whether a retried call may re-run side-effecting tools.
3. **Point and ordering ownership is split.** `loom-core` keeps a flat
   `Vec<Arc<dyn Middleware>>`; `loom-runtime` sorts by a six-variant
   `MiddlewareSlot`; extensions are always innermost by registration order.
   There is no matcher, stage, `once`, scope, or snapshot plan, and the order
   invariant lives in a comment rather than a contract.
4. **Adapters drift.** Lua middleware accepts ad-hoc table patches and can
   rewrite tool arguments; RPC middleware speaks `phase: "request"` /
   `phase: "response"` with `action: "continue" | "rewrite" | "short_circuit" |
   "error"` and `wrap_response`
   ([`contributions.rs`](../crates/loom-ext-rpc/src/adapter/contributions.rs)).
   The two runtimes do not produce the same decisions for the same scenario,
   and RPC exposes only `model_call`.
5. **Historical compaction bypass (resolved on `main`).**
   `CompactionMiddleware` on `model_call` previously called raw
   `next(request.clone())`, bypassing the projection pipeline. On `main` it
   already yields `ModelEvent::ContextReplaced` to re-enter `RequestProjector`
   ([`loom-compaction/src/lib.rs`](../crates/loom-compaction/src/lib.rs),
   [Context Engineering](context-engineering.md)). The remaining split is
   keeping proactive threshold / overflow triggering on `model_call` while
   giving summarization calls their own `compaction` around-point.
6. **No attempt-level observability.** A middleware that calls `next` three
   times produces one terminal message and no record of the chain, the adopted
   attempt, short-circuits, or buffering cost.

Research across production agent harnesses shows the same corners failing
elsewhere:

| External lesson | Consequence for this design |
| :--- | :--- |
| LangChain `wrap_model_call` / `wrap_tool_call` may call `handler` zero, one, or many times; attempts that are retried discard earlier state updates | `next` is a typed, repeatable continuation with a hard call limit; only the adopted attempt commits state and observable results, while abandoned attempts still count token spend. |
| Microsoft Agent Framework, Semantic Kernel, and Strands document `next`-forgetting, hidden retry spans, and hook pairs firing once around a retried call | Attempt count and per-attempt reporting are first-class; hooks fire once around the adopted outcome, per-attempt details travel through attempt reports. |
| Codex `PreToolUse` hooks run concurrently with block-OR and last-completion-wins rewrite selection; its extension interceptors are response-only and LIFO | Serial, totally ordered middleware chains; no concurrent rewrite races; request and response phases are both typed and documented. |
| Claude Code runs matching hooks in parallel and merges decisions by precedence; exit-code failures default to fail-open | Middleware never runs in parallel; every around point is fail-closed and cannot be configured fail-open. |
| Pi's tool chaining is replaced rather than wrapped; provider response hooks are observers only; replay depends on transactional boundary edits | Middleware owns control flow only; typed request/response phases preserve replay; transactional durable edits stay with hooks and execution effects. |
| Google ADK's first non-`None` return hides work from later observers; OpenAI keeps lifecycle hooks observational and moves blocking to guardrails | Decisions are typed values, never truthiness; authorization belongs to policy/approval, not middleware; observability records the effective post-middleware result. |
| LangChain PII redaction once streamed unredacted tokens and still recorded original text in traces | Request-only overlays and durable state are separate types; buffered response interception is declared and reported, never silent. |
| AgentScope separates Onion, Transformer, Tool source, Notification, and Gates; NOOA adds a re-entry guard; agent-kit validates after every mutation | The five hooks dispatch semantics plus the middleware onion stay distinct; arguments are validated after every rewrite; re-entrant wrapping is bounded by call limits and scopes. |

---

## 2. Where Middleware Fits

`loom-harness` has four interception surfaces. Each answers a different
question, and a feature belongs to exactly one of them:

| Surface | Question it answers | Dispatch | Examples |
| :--- | :--- | :--- | :--- |
| **Hooks** ([Hooks](hooks.md)) | "Here is a value at a named point; observe it, transform it, gate it, or claim it." | `Notify`, `Transform`, `Gate`, `Claim` — flat, serial, fixed point | Prompt shaping, context injection, tool preflight gates, compaction veto, lifecycle events |
| **Middleware** (this document) | "Wrap this call; decide whether, when, and how many times the operation runs, and what result is adopted." | `Around` — onion, first registered outermost, explicit `next` | Retry, fallback, caching, short-circuit, timeout, stream wrapping, model/tool substitution |
| **Policy / Approval** ([Approval](approval.md)) | "Is this action authorized; what exact action was approved?" | Deterministic rules + approval suspension | Permission rules, command/path scopes, approval binding to argument digests |
| **Execution Context** ([Execution Context](execution-context.md)) | "Who is executing, under which identity, cancellation, deadline, services, and state?" | Explicit context propagation | Invocation/attempt identity, scoped state, effects, services |

Rules that keep the surfaces from overlapping:

1. **Linear transforms are hooks, not middleware.** If a layer would call
   `next` exactly once, it belongs to the matching `Transform` hook point
   (`prompt.assemble`, `context.transform`, `model.request`, `tool.before`,
   `tool.after`, `compact.before`). Middleware exists for control flow that a
   single-call chain cannot express.
2. **Authorization is policy/approval, not middleware.** Middleware runs after
   preflight and the permission gate for tools and never rewrites approved
   tool arguments or execution identity. It may short-circuit execution only
   with a typed result whose provenance is visible to the loop.
3. **Durable mutations are hooks, execution effects, or core ports — not
   middleware.** Middleware operates on owned request/attempt values. It never
   writes the canonical transcript, session JSONL, context epoch, or extension
   state. Durable operation write-ahead (`OperationIntent` / `OperationOutcome`)
   lives on `OperationCommitPort` invoked at the loop/batch boundary (all batch
   intents in assistant source order before any sibling executes, outcomes as
   each call settles; see [Session Persistence](session-persistence.md)), never
   inside `tool_call` middleware.
4. **No parallel middleware and no fail-open middleware.** Around points are
   serial and fail-closed; liveness comes from explicit fallback middleware or
   from the host omitting the middleware, never from silently skipping a
   failing layer.
5. **One interception family per operation.** A feature does not get both a
   hook and a middleware at the same logical point; the catalog below maps
   each around point to exactly one callable operation.

### Position in the request pipeline

The unified projection pipeline from [Hooks](hooks.md#5-hook-points-in-the-request-pipeline)
and [Context Engineering](context-engineering.md) places middleware at the
call sites where `next` is meaningful:

```mermaid
flowchart TD
    Proj["RequestProjector + flat hooks: context.transform, context.inject, model.convert, model.request"] --> MW["model_call middleware onion"]
    MW --> Stream["provider.stream() (one attempt)"]
    Stream --> Resp["model.response hook (adopted complete Message)"]
    Resp --> Pre["tool preflight: validate, tool.before, permission gate"]
    Pre --> TMW["tool_call middleware onion"]
    TMW --> Body["tool body (one attempt)"]
    Body --> After["tool.after hook (adopted result)"]
    Gate["compact.before Gate"] --> CMW["compaction middleware onion"]
    CMW --> Summ["compact.summary claim or default summarizer"]
    Summ --> CompactNotify["compact.after / compact.failed Notify"]
    PA["prompt.assemble hook"] --> SMW["system_prompt middleware onion"]
    SMW --> Prompt["final SystemPrompt"]
```

Ordering invariants that middleware must preserve:

- `model_call` middleware runs **after** request projection hooks and
  `model.request`/`before_provider_request`, and **before** the provider call;
  the terminal `Message` still passes the `model.response` hook before it
  enters the transcript.
- `tool_call` middleware runs **after** sequential preflight (argument
  coercion, schema validation, `tool.before`, re-validation, and the
  fail-closed permission/approval gate) and **before** the tool body;
  `tool.after` runs once on the adopted result only.
- `compaction` middleware wraps only the summarization operation. Durable
  history replacement and re-projection belong to `Agent`'s re-projection loop
  and `RequestProjector` ([Context Engineering](context-engineering.md)); no
  middleware may bypass the projector with a raw `next(request)`.
- `system_prompt` middleware wraps the final prompt value; ordinary section
  transformation stays in `prompt.assemble`.

---

## 3. Around Point Catalog

The catalog is closed. A new around point requires a concrete operation that a
single-call chain cannot express and a secondary-host proof
(`loom-secondary-host` / `loom-embed`).

| Point | Wraps | Request view | Response | `next` repetition | Built-in slot order (outermost → innermost) |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `model_call` | One provider streaming attempt | `ModelRequest` (+ `ModelAttemptContext`) | `ModelStream` | Host retry/fallback middleware only, capped | `Media -> Retry -> Compaction -> Budget -> Extension` |
| `tool_call` | One tool body invocation | Approved `ToolCallContext` (immutable arguments) | `ToolResult` | Host opt-in only, idempotent/read-only tools, capped | `OutputBudget -> Retry? -> Extension` |
| `compaction` | One summarization call | `Vec<Message>` preparation view | `Result<String, LoomError>` | Host retry/fallback only, capped | `Retry -> Extension` |
| `system_prompt` | Final prompt assembly value | `SystemPrompt` | `Result<SystemPrompt, LoomError>` | Single call (except host cache/fallback), capped | `Extension` |

### 3.1 `model_call`

- **Input** is the complete `ModelRequest` after projection hooks, including
  tools, `system`, messages, `ephemeral_tail`, params, and the
  `ModelAttemptContext` supplied by [Execution Context](execution-context.md).
- **Output** is a `ModelStream`. A middleware may rewrite the request, call
  `next` once, wrap or filter the returned stream, or short-circuit with a
  synthetic stream. A synthetic stream must be well-formed: it ends with
  exactly one terminal `ModelEvent::Message` or `ModelEvent::Error`, and
  honors the cancellation token.
- **Rewrites are request-only and re-validated.** Mutating `messages`, `tools`,
  `system`, `params`, or `ephemeral_tail` affects this attempt only; it never
  persists to canonical history and never changes execution identity. Outbound
  request headers belong exclusively to the `model.headers` hook, never to
  `model_call` middleware. If a `model_call` middleware rewrites `model`,
  `tools`, or `messages` after `model.request`, the runtime must re-run catalog
  validation and final gate digest verification so middleware cannot bypass
  `model.request` (closing post-gate TOCTOU).
- **Retry ownership stays singular.** `RetryMiddleware` remains the sole retry
  owner around the provider call and keeps its invariant: only a first
  non-metadata `Error` with no emitted content and a retryable classification
  is retried; cancellation during backoff yields `RetryEnd(cancelled)` plus a
  cancelled error. Other host middleware may request the host-granted
  `allow_multiple_next` capability; extension middleware cannot.
- **Stream handling modes** are declared per registration:
  - `passthrough` — forward the downstream stream untouched;
  - `wrap_stream` (in-process Rust only) — return a transformed stream; the
    middleware must propagate cancellation by dropping the upstream stream;
  - `requires_complete_response` — the host buffers the complete terminal
    response before invoking the middleware; the time-to-first-token cost is
    reported, never silent.
- **Hooks around it:** projection hooks and `model.request` run before the
  onion; `model.response` runs on the adopted terminal `Message`; per-attempt
  observation uses `model.attempt_start` / `model.attempt_end` notify hooks
  (or the attempt report) and never appends abandoned attempts to history.

### 3.2 `tool_call`

- **Input** is the approved `ToolCallContext`: call id, tool name, validated
  arguments, origin, approval digest, cancellation, and execution context. The
  arguments are immutable inside middleware. Argument rewrites belong to
  `tool.before` because any rewrite must be re-resolved, re-validated, and
  re-approved against the canonical argument digest; allowing middleware to
  rewrite after approval would reopen the TOCTOU hole the approval system
  closes.
- **Output** is a `ToolResult`. In-process Rust host middleware (such as
  `OutputBudgetMiddleware`) may short-circuit, wrap or modify the adopted
  result, and time out the call. Extension wire middleware (Lua/RPC) on
  `tool_call` is strictly pre-call (`Proceed | ShortCircuit | Error`);
  post-execution tool result rewriting belongs to the `tool.after` hook
  (Section 6.2).
- **Retries and side effects.** Extension middleware is single-call. Host
  middleware may call `next` more than once only when the host grants
  `allow_multiple_next` and the tool is safe to repeat
  (`idempotent_hint` or `read_only_hint`, host-verified); otherwise the second
  call is refused structurally. Tool retries belong to host policy, never to
  an untrusted extension.
- **Short-circuit provenance.** A short-circuit result is marked
  `synthetic` with the middleware name. It skips `tool.after` (no tool body
  returned), and emits the normal terminal tool notifications so call/result
  pairing and UI state stay consistent.
- **Hooks around it:** preflight and `tool.before` (including re-validation and
  permission) run before the onion; `tool.after` runs once on the adopted
  result; `tool.progress` notifications from the body flow through untouched.

### 3.3 `compaction`

- **Input** is the prepared `Vec<Message>` view; **output** is a summary
  string. The point exists for retry, fallback model selection, caching, and
  custom summarization control flow around the summarization call.
- **Hook coordination:** `compact.before` (`Gate`) runs before the onion and
  may cancel this compaction; `compact.summary` (`Claim`) is consulted at the
  terminal summarizer, so middleware can wrap, retry, or bypass it;
  `compact.after` / `compact.failed` notifications fire after the adopted
  outcome.
- **Durable replacement is outside middleware.** The middleware returns a
  summary; the caller (compaction handler / projector) performs the durable
  transition with inclusive `first_kept_entry_id` and an epoch bump. No
  middleware may replace the history directly.

### 3.4 `system_prompt`

- **Input and output** are `SystemPrompt` values; failure is fail-closed. This
  point exists only for around control flow (host prompt cache, fallback
  assembly); section transforms stay in `prompt.assemble` (`Transform`).
- It wraps the terminal prompt value produced after `prompt.assemble` hooks.
  Middleware may short-circuit or call `next` once (host cache/fallback may
  repeat within its cap); it never mutates the transcript.

### 3.5 Points deliberately not Around

| Candidate | Why not Around | Where the need lives |
| :--- | :--- | :--- |
| `run` / `turn` | The loop is a stream, not a repeatable call; forcing continuation is a bounded action, not retry | Hooks `turn.end` (`ForceContinue`, capped), `run.before_settle` / `run.settled`, `input.claim` |
| `stream` as a separate point | A stream is the response type of `model_call`; a separate point would duplicate request/attempt context | `model_call` stream modes (`wrap_stream`, `requires_complete_response`) |
| `input` | Input consumption is a claim and transform, not a repeatable call | `input.transform` / `input.claim` hooks |
| `provider_request` | Wire shaping is a fail-closed transform/gate at a fixed pipeline position | `model.request` hook (`before_provider_request`) |
| `subagent` | Delegation is a lifecycle with a child runtime, not an in-process call wrapper | `subagent.*` hooks and subagent result contracts |
| `summarizer` | Same operation as `compaction` under another name | `compaction` |

---

## 4. Context, Continuation, Attempts, and Commit Semantics

### 4.1 `MiddlewareContext`

Every middleware method receives a lightweight read-only view pointing to
the active [Execution Context](execution-context.md) plus point metadata and
`Next` call budget — never duplicating a second `cancel`, `deadline`, or
`attempt` carrier:

```rust
pub struct MiddlewareContext<'a> {
    pub execution: &'a ExecutionRef,         // session, invocation, branch; never middleware-rewritable
    pub control: &'a ExecutionControl,       // single source of truth for cancel, deadline, budget, trace
    pub attempt: Option<&'a ModelAttemptContext>, // present on model_call; derived per attempt
    pub point: MiddlewarePoint,
    pub next_budget: u32,                    // remaining Next call budget for this registration
}
```

Middlewares that take a request/response value keep it as their first
argument; `system_prompt`, `compaction`, and any new point receive
`&MiddlewareContext` explicitly
([Execution Context §7.2](execution-context.md)). Execution identity, approval
digests, cancellation, and deadlines are read-only borrows from the active
Execution Context.

### 4.2 Typed `Next`

`next` becomes a typed, cloneable continuation instead of raw callback
aliases:

```rust
pub struct Next<Req, Resp> { /* point, attempt counter, call limit, context */ }

impl<Req, Resp> Next<Req, Resp> {
    pub async fn call(&mut self, request: Req) -> Resp;
    pub fn attempts(&self) -> u32;
    pub fn remaining(&self) -> u32;          // call budget left
    pub fn context(&self) -> &MiddlewareContext;
}
```

- `call` increments the attempt counter, derives the next `ModelAttemptContext`
  / operation attempt, emits the attempt span, and enforces the registration's
  `max_next_calls` ceiling. Exceeding the ceiling returns the point's typed
  limit error; it never panics or silently repeats.
- Supporting `next` zero times (short-circuit), once (pass-through or wrap),
  and more than once (only where the host grants multiple calls) makes the
  around contract uniform across points.
- `next` is authenticated to its owning registration: a middleware cannot
  reuse another layer's continuation or bypass the remaining chain.

### 4.3 Attempts, adoption, and commit

- **Adopted attempt rule.** Only the attempt whose response the middleware
  returns becomes observable: its terminal `Message` enters the transcript,
  triggers `model.response`, and updates `ContextReport`; its `ToolResult`
  runs `tool.after`; its summary is persisted by the compaction handler.
- **Abandoned attempts still count spend.** Provider usage for every attempt
  is recorded in the shared budget/usage ledger and reported as attempt
  telemetry, so retries cannot hide token cost.
- **No partial state leak.** Middleware never writes durable state; because
  requests are owned values, an abandoned attempt cannot leave a half-applied
  mutation visible to the adopted attempt or the canonical log. Host
  middleware that maintains caches or counters must key them by attempt or
  commit only on adoption; the runtime provides the adopted/abandoned signal
  in the attempt report.
- **Request-only projection.** `model_call` and `system_prompt` rewrites are
  scratch values. Durable actions (injecting items, forcing continuation,
  editing session state) stay in hooks and execution effects with their own
  provenance rules.

### 4.4 Cancellation, deadlines, and timeouts

- Every middleware invocation receives the invocation/attempt child token and
  the remaining deadline from `ExecutionControl`. Host orchestration selects on
  the token around in-process awaits; provider streams and tool bodies already
  honor cancellation.
- Lua and RPC adapters receive both the token-derived cancellation and the
  remaining deadline serialized as duration. On abandon (timeout or parent
  cancellation), the adapter **always** sends `$/cancel` for the in-flight
  middleware call, matching the hooks contract.
- A middleware timeout fails the call closed for its point; in-process Rust
  middleware that spawns work must stop it on cancellation itself (the host
  cannot kill a thread), while adapters enforce the deadline across process
  boundaries and drop late responses.
- Requests are moved into `next`, so a timed-out middleware cannot keep
  mutating a shared request value; shared interior state is the middleware's
  own responsibility and is covered by its declared scope.

---

## 5. Registration, Ordering, and Lifecycle

### 5.1 Registration descriptor

```rust
pub struct MiddlewareRegistration {
    pub name: String,                    // unique per point; tracing, blame, disable-by-name
    pub point: MiddlewarePoint,          // closed catalog
    pub slot: MiddlewareSlot,            // host-assigned; extensions get an extension slot
    pub stage: i32,                      // default 0; lower runs earlier within a slot
    pub matcher: Option<MiddlewareMatcher>, // host-evaluated predicate
    pub max_next_calls: u8,              // clamped by the point ceiling and host policy
    pub stream_mode: StreamMode,         // passthrough | wrap_stream | requires_complete_response
    pub scope: ScopeId,                  // host, session, extension generation, named group
}
```

### 5.2 Ordering

- Order is a total key: `(slot_order, stage, registration_seq)`. Ties are FIFO.
  There is deliberately no `before: <name>` / `after: <name>` constraint;
  name-relative insertion produces ordering quirks and is not portable across
  runtimes.
- **Slot order is host-owned.** Built-in middleware slots encode composition
  rules that must not be reordered by plugins (for example media resolution
  before retry so media errors are never retried; retry outside budget so a
  retried call stays inside one budget; output budgeting inside extension
  tool wrapping). Extension registrations are confined to host-exposed
  extension slots and bands; they cannot request a slot above the host
  ceiling.
- **Built-in replacement.** A same-name registration in a higher-precedence
  layer (Lua/package over built-in, as today) replaces the built-in
  deterministically and inherits its slot position; other extensions remain in
  the extension band ordered by `(stage, registration_seq)`. Built-in names
  are reserved; non-replacement collisions fail at load.
- **Per-point order example (`model_call`):**
  `Media (-200) -> Retry (-100) -> Compaction (-50) -> Budget (0) ->
  Extension (100)`; `OutputBudget` belongs strictly to `tool_call`
  (`OutputBudget -> Retry? -> Extension`), and `compaction` wraps summarization
  only (`Retry -> Extension`). A host may disable by name or add host slots,
  but cannot move an extension above `Media`.

### 5.3 Matchers

- Matchers are closed, host-evaluated predicates over typed facts; non-matching
  calls are never dispatched to Lua or RPC.
  - `tool_call`: tool name, namespace, and annotation-derived facts (reusing
    `loom-policy` globs: `read_only_hint`, `idempotent_hint`, `destructive_hint`,
    `shell_command_arg`, `path_arg`).
  - `model_call`: provider id and model id (optional); no argument-level
    payload expressions.
  - `compaction` / `system_prompt`: no matcher (single callable operation).
- Arbitrary regex over message payloads and argument-level expression
  languages are rejected: they fail open on unparseable input and force every
  event across the runtime boundary.

### 5.4 Snapshots, scopes, and generation

- Registration changes compile immutable per-point dispatch plans. Each
  dispatch holds a snapshot; registering or revoking mid-dispatch affects only
  later dispatches.
- Registration returns an idempotent `Subscription`. Scopes revoke in bulk on
  reload, session end, or RPC connection death. `once` is not offered for
  middleware: wrapping is a session- or generation-scoped behavior, not a
  one-shot event.
- Extension generations map onto plans: reload swaps the plan atomically, a
  callback or continuation holding a stale generation fails with `stale
  extension generation`, and missing capability requirements fail closed at
  load.
- **Disable switch.** Host-wide disable (`without_extensions`,
  `[extensions] enabled = false`, or per-name middleware configuration) filters
  registrations before plan compilation. A disabled extension middleware is
  never constructed and never called; in-process host middleware disabled by
  name is skipped without calling its methods.

---

## 6. Typed Wire Protocol for Lua and RPC Extensions

The pre-existing ad-hoc payloads (Lua table patches with optional model/
messages/params keys; RPC request/response phases with action strings and a
`wrap_response` boolean) are replaced by one typed schema shared by both
runtimes.

### 6.1 Supported extension points

Extensions may register middleware for **`model_call`** and **`tool_call`**
over the wire. `system_prompt` and `compaction` around behavior remains
in-process Rust host middleware; extensions shape prompts through
`prompt.assemble` and compaction through `compact.before` / `compact.summary`.
Unsupported points or stream modes are rejected at RPC handshake / load time,
not ignored at runtime.

### 6.2 Decision types

Typed per-point serde enums mirror the hooks decision protocol; the same types
serialize to Lua tables and RPC JSON:

```rust
pub enum ModelCallDecision {
    Proceed { request: Option<ModelRequestPatch> }, // continue down the chain
    ShortCircuit { message: Message },              // synthetic terminal response
    Error { error: WireError },                     // typed failure, fail-closed
    // Complete-response phase only:
    Accept,
    Replace { message: Message },
}

pub enum ToolCallDecision {
    Proceed,
    ShortCircuit { result: WireToolResult },        // synthetic, provenance-tagged
    Error { error: WireError },
}

pub enum StreamMode { Passthrough, RequiresCompleteResponse } // wrap_stream is Rust-only
```

- `ModelRequestPatch` is a typed, field-specific replacement (model, system,
  messages, tools, params) — not an arbitrary JSON merge. Outbound headers
  belong exclusively to `model.headers`. Rewrites of `model`, `tools`, or
  `messages` re-run catalog validation and final gate digest verification before
  dispatch.
- `tool_call` wire middleware is strictly pre-call (`Proceed | ShortCircuit |
  Error`): payloads carry immutable approved tool name/arguments and never
  accept argument rewrites or response-phase mutation. Post-execution tool
  result rewriting belongs to `tool.after` (only in-process Rust host
  middleware such as `OutputBudgetMiddleware` wraps `ToolResult`). An extension
  returning an argument rewrite or response patch is a protocol error.
- Complete-response interception is explicit (`RequiresCompleteResponse`):
  the host buffers the terminal response, invokes the response phase, and
  records the buffering/TTFT cost. A request-only middleware never buffers.
- `max_next_calls` for extension middleware is **1**; multi-call retry/fallback
  is host-granted in-process middleware only. This preserves the single retry
  owner invariant and keeps extension behavior deterministic.

### 6.3 Loop and cancellation

- Host → extension: typed `middleware/<point>` request with payload, scope,
  attempt index, remaining deadline, cancellation correlation id, and stream
  mode.
- Extension → host: a typed decision plus optional response-phase flag. The
  host validates the decision, applies it, and returns one typed result.
- Cancellation: the extension receives a cancellation notification
  (`$/cancel` over RPC, cancellation token in Lua), and the host always sends
  it on abandon. A cancelled invocation contributes no adopted result.
- Lua and RPC produce byte-identical decisions for the same scenario, using the
  same `MiddlewareDescriptor` / registration schema and typed enums.

### 6.4 Capabilities and trust

- `middleware:register` remains the base grant, augmented by data-plane
  capabilities declared in the manifest and enforced at load:
  - `model:request` — inspect/modify model request fields (not granted by
    default, including bundled extensions);
  - `tool:intercept` — intercept approved tool calls (independent of
    `context:read`);
  - `context:read` — view conversation content in payloads.
- Capability requirements fail closed at load; unsupported declarations are a
  load error, and a missing capability blocks registration rather than
  degrading behavior.
- Project-layer extensions carry a definition hash over script content and
  registration parameters; a changed hash re-triggers trust review, layered on
  `trust_project`. User-layer extensions are trusted by their installation.
- Middleware receives a generation-bound scope token; callbacks, `next`
  continuation handles, and cached payloads from an older generation are
  refused.

---

## 7. Failure, Timeouts, Limits, and Observability

### 7.1 Failure mapping

All around points fail closed. Middleware errors and panics are separate
channels: an `Err` is a failed layer, a returned value is an answer.

| Point | Middleware error | Middleware panic | Short-circuit |
| :--- | :--- | :--- | :--- |
| `model_call` | Terminal `ModelEvent::Error` with phase; outer retry/fallback may handle or the run ends with reason `error` | Guarded: `AgentEvent::Error` kind `internal`; run ends with reason `error` | Well-formed synthetic stream; `model.response` still runs on its terminal `Message` |
| `tool_call` | Error `ToolResult` with phase `Middleware` (model-visible sanitized text); loop continues | Guarded: `AgentEvent::Error` kind `internal`; run ends with reason `error` | Provenance-tagged synthetic result; `tool.after` skipped; terminal tool notifications emitted |
| `compaction` | Fails closed: `compact.failed` notification, compaction aborts, caller error path | Guarded run error | Summary returned to caller; durable transition still owned by caller |
| `system_prompt` | Fails closed: prompt assembly error, run does not start the model call | Guarded run error | Value returned; no durable mutation |

### 7.2 Limits and cancellation

- **Per-registration timeout** (optional, host-clamped) plus the shared point
  deadline in `MiddlewareContext`. Later layers see remaining budget, never a
  fresh full timeout.
- **`max_next_calls`** per registration, clamped by point and host ceilings.
  Defaults: `model_call` host retry/fallback 3, extension 1; `tool_call`
  output/extension 1, host idempotent retry 2; `compaction` 2; `system_prompt`
  1. The structured error carries the point, registration name, and limit.
- **Cancellation** propagates through `next`, streams (drop cancels upstream),
  tool bodies, Lua child tokens, and RPC `$/cancel` on abandon. Any middleware
  that holds work after cancellation must stop it before returning.
- **No quarantine and no fail-open.** Unlike `Notify` hooks, middleware is
  never skipped after repeated errors; a broken layer fails its point. A host
  that wants liveness composes an explicit fallback or omits the layer.

### 7.3 Observability

- Per invocation, the runtime records a `MiddlewareReport` (stored in
  `ContextReport` or emitted as tracing/diagnostic data; hashes and counts
  only, never message bodies):

```rust
pub struct MiddlewareReport {
    pub point: MiddlewarePoint,
    pub chain: Vec<String>,             // ordered layer names that ran
    pub next_calls: u32,                // calls made to the inner chain
    pub adopted_attempt: Option<u32>,   // attempt whose result was adopted
    pub short_circuited_by: Option<String>,
    pub buffered: bool,                 // requires_complete_response active
    pub ttft_cost_ms: Option<u64>,
    pub error: Option<WireError>,       // typed failure summary
    pub cancelled: bool,
}
```

- Tracing spans: `middleware.call` (per entry, child of `model.call` /
  `tool.call`), with attempt fields `middleware.attempt`, `middleware.adopted`,
  `middleware.next_calls`, and event fields for short-circuit and failure.
- Notify hooks `model.attempt_start` / `model.attempt_end` report every
  provider attempt (including abandoned ones) with frame identity; terminal
  `model.response` / `model.call_end` remain adopted-attempt-only. Tool
  notifications remain per call; retried tool bodies are visible through
  attempt spans and the adopted result.
- Payload capture follows the trace policy (omit/redact allowlist); observability
  records effective post-middleware request digests, not raw message bodies.

---

## 8. Built-in Middleware and Ownership

### 8.1 Current built-ins mapped to the target model

| Current implementation | Point | Slot | Target behavior |
| :--- | :--- | :--- | :--- |
| `MediaMiddleware` / `DynamicMediaMiddleware` (optional `loom-runtime`, currently [`media.rs`](../crates/loom-coding-agent/src/media.rs), [`host/hooks.rs`](../crates/loom-coding-agent/src/host/hooks.rs)) | `model_call` | `Media` (outermost) | Dereferences `MediaSource::Artifact -> Base64` **only** before retry so artifact resolution errors are never retried. Model media capability and protocol limit validation lives at the `loom-providers` request boundary (fails closed with `UnsupportedMedia` before network I/O). |
| `RetryMiddleware` ([`retry.rs`](../crates/loom-core/src/retry.rs)) | `model_call` | `Retry` | Sole retry owner; runs on first non-metadata retryable error with no content emitted; receives cancellation and attempt ledger; keep existing `RetryEnd` semantics. |
| `CompactionMiddleware` ([`loom-compaction/src/lib.rs`](../crates/loom-compaction/src/lib.rs)) | `model_call` (+ `compaction` for summarizer) | `Compaction` on `model_call`; `Retry -> Extension` on `compaction` | **No raw bypass on `main`:** `CompactionMiddleware` on `model_call` drives proactive threshold / overflow triggers and yields `ModelEvent::ContextReplaced` to re-enter `RequestProjector` ([Context Engineering](context-engineering.md)). The dedicated `compaction` around-point wraps summarization calls only (`compact.before` / `compact.summary` hooks). |
| `BudgetMiddleware` ([`budget.rs`](../crates/loom-coding-agent/src/budget.rs)) | `model_call` + usage ledger | `Budget` | Reminder injection stays a request rewrite; usage recording and exhaustion check move from linear `after_assistant_message` to the adopted-attempt usage path / `model.response` hook. |
| `OutputBudgetMiddleware` ([`loom-artifacts/src/lib.rs`](../crates/loom-artifacts/src/lib.rs)) | `tool_call` (strictly; never `model_call`) | `OutputBudget` | In-process Rust middleware that wraps adopted tool results; artifact receipt and `ContextHandle` retention are part of the result contract; host-optional. |
| `IsolatedMiddleware` ([`adapters.rs`](../crates/loom-script/src/isolated/adapters.rs)) | Lua bridge | `Extension` | Typed wire decisions for `model_call` / `tool_call`; no argument rewrite; real cancellation token and deadline; buffered response mode; scoped to generation. |
| `RpcAbiMiddleware` ([`contributions.rs`](../crates/loom-ext-rpc/src/adapter/contributions.rs)) | RPC bridge | `Extension` | Same typed schema and decision types as Lua; `$/cancel` on abandon; unsupported points rejected at handshake. |
| `SystemPromptCaptureMiddleware`, `ModelRequestCaptureMiddleware` ([`session/build.rs`](../crates/loom-runtime/src/session/build.rs)) | `system_prompt` / `model_call` | host diagnostic slot | Diagnostic capture, host-only, opt-in; records digests/effective requests under the trace policy. |
| `MarkerMiddleware` / `CountingMiddleware` (tests, secondary host) | tests | test slots | Used to prove enable/replace/disable and ordering without `loom-coding-agent`. |

`Middleware::after_assistant_message` is retired as a middleware method; it is a
flat post-response observation/transform. Usage accounting is part of the
attempt ledger, and other consumers use the `model.response` Transform hook or
`model.call_end` Notify hook.

### 8.2 Crate ownership and secondary-host composition

| Layer / Crate | Owned responsibility | Secondary-host enable / replace / disable |
| :--- | :--- | :--- |
| `loom-core` | `Middleware` trait, `MiddlewareContext`, typed `Next`, per-point `MiddlewareRegistry`/snapshot plan, attempt/adoption contract, limits, fail-closed/panic isolation, ordering relative to preflight/permission/hooks; zero I/O | Default empty registry; each point optional; no coding-agent concepts or tool names |
| `loom-compaction` | `CompactionHandler`, `CompactionMiddleware` (`ModelEvent::ContextReplaced` trigger on `model_call`), summarization contracts, and `compaction` around-point integration | Replace handler/summarizer; disable compaction middleware |
| `loom-artifacts` | `OutputBudgetMiddleware` as optional `tool_call` middleware (never `model_call`) and `ContextHandle` receipts | Omit middleware or set `output_budget_chars = None` |
| `loom-providers` | Media capability and protocol limit validation at the request boundary (`UnsupportedMedia` before network I/O) | Replaced or configured via catalog `ModelInfo` |
| `loom-runtime` | `MiddlewareSlot` host slot catalog, optional `MediaMiddleware` (`Artifact -> Base64` dereferencing only), `MiddlewareStack` compilation by `(slot, stage, seq)`, matchers, per-point budgets/limits, snapshot plans, extension-generation scoping, `MiddlewareReport`, Lua/RPC contribution wiring, `ModelAttemptContext` propagation | Host configures slots/limits/disable-by-name; omit or replace extension bridge; disable switch constructs no adapter |
| `loom-ext` | Shared typed middleware ABI: registration descriptor, decision enums, `WireError`, `StreamMode`, capabilities (`middleware:register`, `model:request`, `tool:intercept`, `context:read`), definition-hash trust hooks | Pure zero-I/O ABI; hosts implement or bypass adapters |
| `loom-script` | Lua middleware adapter over the shared schema: typed tables, cancellation token, deadline, generation scope, bounded payloads | Feature-gated `scripting`; host disable constructs no Lua VM adapter |
| `loom-ext-rpc` | RPC middleware adapter: typed JSON, request/response phases, `$/cancel` on abandon, handshake point/mode validation | Optional adapter; host disable constructs no process |
| `loom-coding-agent` | Registers host middleware (budget, compaction driver, output budget) and optional `loom-runtime` `MediaMiddleware` through `MiddlewareStack`; configures default slots/limits; no harness-level assumptions | Reference host only; never depended on by harness crates |
| `loom-secondary-host` / `loom-embed` | Tests proving enable, replace, and complete disable of every middleware point, ordering, limits, cancellation, and Lua/RPC equivalence without `loom-coding-agent` | Harness-only proof surface |
| `loom-testing` / `loom-evals` | Scripted provider middleware scenarios, attempt/adoption assertions, buffered TTFT reporting assertions | Deterministic offline verification |

### 8.3 Composition rules across the harness

- **Subagents** inherit the parent's effective middleware stack and slot
  ceilings through the same derivation path as hooks and policy; child
  derivation narrows (never widens) middleware capabilities and limits.
- **Extension reload** swaps middleware plans atomically with the extension
  generation; stale-generation callbacks fail; session-scoped middleware state
  resets on reload/switch.
- **Disable switch** wins over injected and preloaded middleware: a disabled
  middleware is not constructed or called, and the pipeline behaves as if the
  layer were absent.

---

## 9. Worked Traces

### 9.1 Retry with adopted-attempt accounting

```text
model_call chain: Media -> Retry -> Compaction -> Budget -> Extension("cache")
1. Media dereferences MediaSource::Artifact -> Base64 only (no retry for artifact resolution errors); provider boundary validates media capabilities before network I/O.
2. Retry calls next -> Compaction checks threshold/overflow (emitting ContextReplaced only if needed) -> Budget injects a reminder -> Extension cache miss -> provider attempt 0
3. Attempt 0 ends with retryable Error (no content emitted). RetryMiddleware classifies, backs off on cancel-aware timer.
4. Retry calls next again -> Extension cache miss -> provider attempt 1 -> terminal Message
5. Adopted attempt = 1. model.response runs on the Message. Usage ledger charges both attempts; MiddlewareReport lists chain and next_calls=2; attempt 0 is reported via model.attempt_end only.
```

### 9.2 Tool short-circuit without breaking pairing

```text
tool_call preflight: validate args -> tool.before -> permission/approval (digest bound)
1. tool_call chain: OutputBudget -> Extension("policy-cache")
2. Extension returns ShortCircuit(ToolResult { content, synthetic: true, middleware: "policy-cache" }).
3. Tool body never runs; tool.after is skipped; tool.end notification fires with synthetic provenance.
4. Loop records a paired ToolResult for the assistant's tool call; the model sees a policy-visible result.
```

---

## 10. Invariants Summary

- Middleware is Around only; flat transforms/gates/claims are hooks; authorization is policy/approval; identity/state/effects are execution context.
- Four closed around points: `model_call`, `tool_call`, `compaction`, `system_prompt`.
- Serial, totally ordered by `(slot, stage, registration_seq)`; host owns slot order; extensions are confined to extension slots; snapshot plans; generation-scoped.
- `next` is typed, bounded, and repeatable only where the host grants multi-call; retries around the provider stay owned by `RetryMiddleware`.
- Middleware runs after tool preflight/approval and cannot rewrite approved tool arguments or execution identity.
- Request-only mutations; only the adopted attempt commits observable output; abandoned attempts still count token spend.
- All around points fail closed; no parallel dispatch; no middleware quarantine; panics are isolated and end the run as internal errors.
- Cancellation and deadlines propagate through every runtime; remote adapters send `$/cancel` on abandon.
- Lua and RPC share one typed schema for `model_call` / `tool_call`; unsupported points or modes fail at load/handshake; capabilities fail closed.
- Every invocation reports the effective chain, attempt count, adoption, short-circuit, buffering cost, and failure without recording message bodies.
