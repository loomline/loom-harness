# Agent Note: Middleware System

Status: implemented

## Problem

`loom-harness` already separates flat interception (`Hook`) from around-advice
(the `Middleware` onion), and the onion composition is correct. The middleware
side lacks the shared contract the hooks architecture defines for flat chains,
and several concrete defects follow from that gap:

1. **No explicit call context.** `Middleware` methods receive only their
   request ([middleware.rs](../../../../crates/loom-core/src/middleware/mod.rs));
   cancellation, deadlines, attempt identity, execution scope, and budget are
   ambient or absent. `IsolatedMiddleware` creates fresh
   `CancellationToken::new()` values for `model_call` and `compaction`
   ([adapters.rs](../../../../crates/loom-script/src/isolated/adapters.rs)),
   and RPC middleware cannot propagate a shared deadline.
2. **Continuation semantics are implicit.** `ModelCallNext` is repeatable while
   `ToolCallNext` is `FnOnce`; nothing bounds repeated `next` calls, separates
   abandoned attempts from the adopted one, or states whether retried tools may
   re-run side effects. `RetryMiddleware` is the sole retry owner around the
   provider call, but extension middleware can call `next` again without limit.
3. **Ordering and registration are split and order-only.** `loom-core` keeps a
   flat `Vec<Arc<dyn Middleware>>`; `loom-runtime` sorts by a six-variant
   `MiddlewareSlot` ([runtime/middleware.rs](../../../../crates/loom-runtime/src/middleware.rs));
   extensions are always innermost by registration order. There is no matcher,
   stage, scope, snapshot plan, or disable-by-name contract, and the ordering
   invariant exists only in a comment.
4. **Lua and RPC adapters drift.** Lua accepts ad-hoc table patches and can
   rewrite tool arguments
   ([adapters.rs](../../../../crates/loom-script/src/isolated/adapters.rs));
   RPC speaks `phase: "request"` / `phase: "response"` with `action` strings
   and `wrap_response`, and exposes only `model_call`
   ([contributions.rs](../../../../crates/loom-ext-rpc/src/adapter/contributions.rs)).
   The same scenario produces different decisions across runtimes.
5. **Historical `CompactionMiddleware` bypass (resolved on `main`).** Earlier
   revisions swapped in the projected session and called raw `next(request.clone())`,
   skipping media resolution, `transform_context`, `request_context`,
   `convert_to_llm`, `before_provider_request`, and normalization
   ([loom-compaction/src/lib.rs](../../../../crates/loom-compaction/src/lib.rs),
   analyzed in [Context Engineering](../../implemented/architecture/2026-12-23-context-engineering-system.md)).
   On `main`, `CompactionMiddleware` already emits `ModelEvent::ContextReplaced`
   to re-enter `RequestProjector` (`C1`).
6. **No attempt-level observability.** Multiple `next` calls yield one terminal
   message with no record of the chain, adopted attempt, short-circuit, or
   buffering cost; `after_assistant_message` is a linear method on an around
   trait, not a typed hook.

External review of LangChain v1 and LangGraph middleware, Claude Code /
Claude Agent SDK hooks, OpenAI Agents SDK hooks and guardrails, Microsoft Agent
Framework, Semantic Kernel filters, Google ADK plugins, Vercel AI SDK,
Pydantic AI, AgentScope, Strands, NOOA, and agent-kit confirms these exact
failure modes: retry attempts discarding earlier state updates, hooks firing
once around a retried call, concurrent hook rewrite races and last-wins
selection, response-only interceptors with ad-hoc composition, fail-open
defaults, truthiness decision protocols, and transforms leaking into durable
state or traces.

This note complements [System Optimization Roadmap](../../proposed/architecture/2026-12-23-system-optimization-roadmap.md)
(authoritative conflict resolutions `C1`, `C3`, `C5`, `C8`, `C11`),
[Unified Hooks Architecture](2026-12-23-hooks-system.md)
(which keeps `Around` as the middleware onion and owns flat dispatch
semantics), [Execution Context](2026-12-23-execution-context.md) (identity,
cancellation, deadlines, scopes), [Approval](../../proposed/architecture/2026-12-23-approval-system.md)
(argument-digest binding and permission ownership), and [Context Engineering](2026-12-23-context-engineering-system.md)
(projection and compaction re-projection). No existing note owns the middleware
contract, so there is no full supersession.

## Decision

Define a complete middleware contract built on the existing onion: a closed
around-point catalog, explicit `MiddlewareContext`, a typed and bounded `Next`
continuation, attempt/adoption commit semantics, host-owned slot ordering with
extension bands, one typed wire schema for Lua and RPC, fail-closed mechanics,
and per-invocation reports. The full contract, diagrams, and worked traces
live in [Middleware](../../../../docs/middleware.md) and its
[Chinese translation](../../../../docs/zh/middleware.md); this note records
the decisions and rejected alternatives.

### Four surfaces, one owner per question

- **Hooks** own named point observation, transforms, gates, and claims
  (`Notify` / `Transform` / `Gate` / `Claim`).
- **Middleware** owns around control flow only (`Around`): retry, fallback,
  caching, short-circuit, timeout, stream wrapping, substitution.
- **Policy/Approval** owns authorization and exact-action binding.
- **Execution Context** owns identity, cancellation, deadlines, scopes,
  services, and effects.

A layer that calls `next` once is a `Transform` hook, not middleware.
Middleware never performs authorization, never rewrites approved tool
arguments or execution identity, and never writes durable state. Durable
`OperationIntent` / `OperationOutcome` write-ahead commits belong strictly to
an explicit core/runtime **`OperationCommitPort`** invoked at the loop/batch
boundary (`C11`), never `tool_call` middleware.

### Closed around-point catalog

| Point | Wraps | Response | Multi-call policy |
| :--- | :--- | :--- | :--- |
| `model_call` | One provider streaming attempt | `ModelStream` | Host retry/fallback only; extension single-call |
| `tool_call` | One tool body after preflight/approval | `ToolResult` | Host opt-in, idempotent/read-only tools only |
| `compaction` | One summarization call | `Result<String, LoomError>` | Host retry/fallback only |
| `system_prompt` | Final assembled prompt value | `Result<SystemPrompt, LoomError>` | Single call, host cache/fallback within cap |

`run`, `turn`, `input`, `provider_request`, `subagent`, and an independent
`stream` point are explicitly not Around: loop boundaries are hooks'
bounded action points (`turn.end`, `run.before_settle`, `input.claim`),
request shaping is `model.request` / `tool.before`, and stream wrapping is a
`model_call` stream mode.

### Context, continuation, and attempt commit

- Every method receives `MiddlewareContext` as a **lightweight read-only view**
  referencing the active Execution Context plus point metadata and `Next`
  budget (`C8`) — never a second copy of `cancel`, `deadline`, or `attempt`.
- `Next<Req, Resp>` is typed, cloneable, and enforced: each `call` increments
  the attempt counter, derives attempt context, emits attempt spans, and
  enforces `max_next_calls` (exceeding it returns a typed error). Calling zero
  (short-circuit), once, or more times (host-granted) is uniform.
- Only the adopted attempt commits observable output: terminal `Message`,
  `tool.after`, compaction persistence, `ContextReport`. Abandoned attempts
  still charge provider usage to the budget ledger and are reported through
  attempt telemetry.
- `RetryMiddleware` remains the sole retry owner around the provider call;
  extension middleware has `max_next_calls = 1`. Tool argument rewrites stay in
  `tool.before` so re-validation and re-approval always bind the canonical
  argument digest; `tool_call` middleware sees immutable approved arguments.
- Stream modes are declared: `passthrough`, `wrap_stream` (in-process Rust
  only), and `requires_complete_response` (buffered, with the TTFT cost
  reported, never silent).

### Ordering, registration, and lifecycle

- Order is the total key `(slot_order, stage, registration_seq)`; no
  `before: <name>` constraints. Host owns built-in slot order: `model_call` is
  **`Media -> Retry -> Compaction -> Budget -> Extension`** (`C1`), and
  `tool_call` is **`OutputBudget -> Retry? -> Extension`**. Extensions are
  confined to host-exposed extension slots/bands.
- Per **`C3`**, outbound request headers belong exclusively to `model.headers`.
  If a `model_call` middleware rewrites `model`, `tools`, or `messages` after
  `model.request`, the runtime must re-run catalog validation and final gate
  digest verification so middleware cannot bypass `model.request`.
- Same-name built-in replacement inherits the built-in slot position; reserved
  names and non-replacement collisions fail at load.
- Matchers are closed, host-evaluated predicates over typed facts (tool
  name/namespace/annotations; provider/model) so non-matching calls never
  cross Lua/RPC.
- Immutable per-point dispatch plans swap atomically with extension
  generations; stale-generation callbacks and continuations fail; scopes
  revoke in bulk; disable-by-name filters before compilation so a disabled
  middleware or adapter is never constructed or called.
- `once` is not offered for middleware; wrapping is session-/generation-scoped
  behavior.

### Wire protocol, failure, and observability

- Lua and RPC share typed decision enums for `model_call` and pre-call
  `tool_call` (`Proceed` / `ShortCircuit` / `Error`, plus complete-response
  `Accept` / `Replace` on `model_call`); per **`C8`**, extension (Lua/RPC)
  `tool_call` middleware stays pre-call only, and post-execution tool result
  rewriting belongs to `tool.after` (in-process Rust host middleware such as
  `OutputBudgetMiddleware` may still wrap return values). Unsupported points
  and stream modes fail at handshake/load. `system_prompt` and `compaction`
  around behavior is in-process Rust host middleware, with extension
  prompt/compaction needs served by hooks.
- Capabilities are data-plane-specific: `middleware:register`,
  `model:request`, `tool:intercept`, `context:read`; missing capabilities fail
  closed. Project extensions use definition-hash trust review.
- All around points fail closed with per-point error mapping; panics are
  isolated by the core guard and end the run as internal errors. No parallel
  middleware, no fail-open middleware, no middleware quarantine. Timeouts and
  deadlines propagate; remote adapters always send `$/cancel` on abandon.
- Every invocation emits a `MiddlewareReport` (chain, `next_calls`,
  adopted attempt, short-circuit source, buffered/TTFT, error, cancelled) and
  `middleware.call` spans; notify hooks `model.attempt_start` / `.attempt_end`
  report every provider attempt without appending abandoned attempts to
  history.

### Built-in migration

- Optional `MediaMiddleware` moves to **`loom-runtime`** (no longer
  `loom-coding-agent`-private) and stays the outermost `model_call` slot
  before retry, performing **`MediaSource::Artifact -> Base64` dereferencing
  only** (`C5`). Media capability and limit validation moves down to
  `loom-providers` at the request boundary (failing closed with
  `UnsupportedMedia` before network I/O).
- `RetryMiddleware` keeps sole retry ownership and `RetryEnd` semantics.
- `CompactionMiddleware` keeps its `model_call` slot in
  `Media -> Retry -> Compaction -> Budget -> Extension` (`C1`), emitting
  `ModelEvent::ContextReplaced` (already landed on `main`, removing the raw
  `next(request)` bypass) so `Agent` re-enters `RequestProjector`. The
  `compaction` around-point wraps summarization calls only.
- `BudgetMiddleware` keeps request-reminder injection; usage recording moves
  from `after_assistant_message` to the adopted-attempt ledger /
  `model.response` hook.
- `OutputBudgetMiddleware` belongs strictly to **`tool_call`**
  (`OutputBudget -> Retry? -> Extension`), preserving artifact receipts and
  `ContextHandle`s (`C1`).
- `Middleware::after_assistant_message` is retired; its consumers use
  `model.response` / `model.call_end` or the attempt ledger.
- Lua and RPC adapters are rebuilt on the shared typed schema; Lua tool
  argument rewrite and ad-hoc table patches are removed.

## Alternatives considered

### Why not merge middleware into one flat hooks chain?

Mixing around-advice into flat chains conflates two mental models and breaks
retry isolation reasoning (hooks fire once around an adopted outcome; around
middleware owns call multiplicity). The hooks note already rejected a
return-value-driven `next`; the research survey shows the same conflation
causing hidden short-circuits and retry-visibility gaps.

### Why not make everything a single LangChain-style middleware class?

A single class with before/after/wrap methods duplicates the flat hooks
catalog, gives every transform two homes, and invites callers to pick the
wrong one. The four-surface rule (hooks / middleware / policy / execution
context) keeps each feature in exactly one family.

### Why not expose approved tool argument rewriting in `tool_call` middleware?

Permission evaluation and approval bind the canonical argument digest. A
middleware rewrite after approval is the TOCTOU hole approval systems close.
Rewrites belong to `tool.before`, where they are re-resolved, re-validated,
and re-approved; middleware sees immutable approved arguments and may only
short-circuit or wrap the result.

### Why not allow extension middleware to retry or loop `next`?

Concurrent or multi-call extension behavior breaks the single retry owner
invariant, makes side-effecting tool retries unsafe, and lets a plugin produce
nondeterministic attempt counts across Lua and RPC. Multi-call is host-granted
in-process Rust middleware with ceilings; extension middleware is single-call.

### Why not allow per-registration fail-open or quarantine for middleware?

Every around point sits on a security-relevant path (provider request, tool
body, prompt, compaction). Fail-open or quarantine silently disables a layer
whose contract is fail-closed. Liveness is provided by explicit fallback
middleware or by the host omitting the layer.

### Why not support arbitrary streaming interception across Lua and RPC?

Per-delta cross-process round trips destroy throughput and cancellation
properties; existing systems show buffered redaction is required anyway
because matches span chunks. In-process Rust may `wrap_stream`; remote
runtimes declare `requires_complete_response`, and the TTFT cost is reported.

### Why not keep ad-hoc per-runtime middleware payloads?

Lua table patches and RPC phase/action payloads have already drifted in points
supported, tool rewrite semantics, and response wrapping. Typed serde decisions
shared by both runtimes give load/handshake validation and byte-identical
decisions, mirroring the hooks wire schema.

### Why not add Around points for run, turn, input, or subagent?

The loop is a stream and lifecycle, not a repeatable call. Forcing
continuation is a bounded action, input claiming is a claim, and delegation is
a child lifecycle; all are already owned by hooks and execution effects. New
around points require a concrete callable operation plus a secondary-host
proof.

### Why not let extensions choose slots or name-relative ordering?

Slot order encodes safety and cost composition (media before retry, retry
outside budget). Allowing plugins to reorder breaks invariants; name-relative
insertion is fragile and non-portable. Host-owned slots with extension bands
and `(stage, registration_seq)` ties are deterministic and inspectable.

## Consequences

- Every middleware method receives explicit `MiddlewareContext`; cancelling a
  run interrupts in-flight Rust, Lua, and RPC middleware, and abandoned RPC
  calls emit `$/cancel` (transport test).
- `Next` enforces `max_next_calls`; exceeding it returns the point's typed
  limit error; extension middleware cannot call `next` twice.
- `tool_call` middleware cannot rewrite approved arguments by construction;
  argument rewrites occur only in `tool.before` and re-run validation and
  approval against the canonical digest.
- `RetryMiddleware` remains the only provider retry owner; abandoned attempts
  are charged to the usage ledger and never enter the transcript or trigger
  `model.response`; the adopted attempt triggers it once.
- Ordering is deterministic by `(slot, stage, registration_seq)`; snapshot
  plans isolate mid-dispatch changes; stale-generation callbacks fail;
  disable-by-name constructs and calls no disabled middleware or adapter.
- Lua and RPC produce byte-identical decisions for the same `model_call` /
  `tool_call` scenario; unsupported points and stream modes are rejected at
  handshake; capability requirements fail closed.
- `CompactionMiddleware` stays in `model_call` (`Media -> Retry -> Compaction -> Budget -> Extension`)
  and re-enters `RequestProjector` via `ModelEvent::ContextReplaced` with no raw
  `next(request)` bypass (`C1`); `OutputBudgetMiddleware` runs strictly on
  `tool_call`; `compaction` middleware wraps summarization only, and
  `compact.before` / `compact.summary` / `compact.after` / `compact.failed`
  coordinate with it.
- `MiddlewareReport` records chain, `next_calls`, adopted attempt,
  short-circuit, buffered/TTFT cost, error, and cancellation without message
  bodies; buffered interception reports TTFT cost.
- `loom-secondary-host` and `loom-embed` prove enabling, replacing, and
  completely disabling every middleware point and slot policy without
  `loom-coding-agent`; `python tools/check_changes.py` and
  `python tools/verify_agent_notes.py` pass.

## Implemented Notes

- **Unified `Middleware` signature:** all four methods on `loom_core::Middleware`
  take `(&MiddlewareContext<'_>, Req, Next<Req, Resp>)`, dropping legacy
  `ModelCallNext`/`ToolCallNext`/`CompactionNext`/`SystemPromptNext` aliases.
- **Immutable `ToolCallContext` arguments:** `arguments` is private behind
  `ToolCallContext::arguments(&self)` and `ToolCallContext::new(...)`, while
  keeping the post-approval digest check in `tool_exec.rs` as defense-in-depth.
- **`NextBudget`, `MiddlewareReport`, and `ttft_cost_ms`:** enforced across all
  four points (including `DEFAULT_COMPACTION_MAX_NEXT_CALLS = 2` for compaction
  retries and `SPAN_MIDDLEWARE_CALL` spans). `StreamMode::RequiresCompleteResponse`
  buffers stream events before forwarding and records `ttft_cost_ms`.
- **Per-point ordering & scoping:** `MiddlewareRegistry` orders by
  `(slot_order, stage, registration_seq)` and supports `scope`/`revoke_scope`.
  `RuntimeSession::build_middlewares` registers each point via
  `order_middlewares_for_point_with_rank`.
- **Strict Lua/RPC wire parity:** `compaction` and `system_prompt` middleware
  are strictly in-process Rust host-only (rejected at `loom.register_middleware`
  and `AbiInitializeResult::validate`, and excluded from both adapters'
  `RuntimeSupportMatrix`). Legacy ad-hoc table patches and `phase`+`wrap_response`
  fallbacks are removed; `ModelCallDecision`, `ModelRequestPatch`, and
  `ToolCallDecision` enforce `#[serde(deny_unknown_fields)]`.

## Risks

- **Trait and adapter breaking change.** Adding context, replacing callback
  aliases with `Next`, and retiring `after_assistant_message` touches every
  built-in middleware, test double, Lua adapter, and RPC adapter. Mitigation:
  land the contract and adapters together with focused regression tests per
  point; keep built-in behavior (media-before-retry, single retry owner,
  output receipts) covered by existing tests.
- **Lua tool middleware rewrite removal.** Existing Lua middleware that
  rewrites tool arguments must move to `tool.before`, where re-validation and
  re-approval are mandatory anyway. Mitigation: document the migration in
  `docs/hooks.md` / `docs/lua-api.md` and ship a failing-first test for the
  rejected rewrite.
- **Buffered response interception can regress TTFT.** Mitigation: buffering
  is explicit per registration, reported with its cost, and never the default;
  in-process Rust stream wrapping remains available.
- **Multi-call host middleware can still multiply cost or side effects.**
  Mitigation: host-granted capability, per-registration `max_next_calls`,
  idempotent/read-only tool constraint, and attempt-ledger accounting for every
  attempt.
- **Ordering migration bugs.** Ensuring `CompactionMiddleware` re-enters
  `RequestProjector` via `ModelEvent::ContextReplaced` and moving usage
  recording out of `after_assistant_message` can change behavior subtly.
  Mitigation: preserve the slot table (`model_call`:
  `Media -> Retry -> Compaction -> Budget -> Extension`; `tool_call`:
  `OutputBudget -> Retry? -> Extension`) as an explicit invariant with tests for
  each composition rule.
- **Extension capability friction.** Requiring `model:request` /
  `tool:intercept` data-plane capabilities can break existing permissive
  middleware. Mitigation: fail closed at load with clear diagnostics, keep
  bundled extensions explicit, and reuse the hooks capability review flow.
- **File-size ratchet pressure.** `loom-core` middleware/tool-exec modules and
  runtime build files are near the 1,000-line limit. Mitigation: split
  `MiddlewareContext`, `Next`, and per-point registries into dedicated
  submodules rather than growing existing files.
