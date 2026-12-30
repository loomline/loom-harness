# Agent Note: Unified Hooks Architecture

Status: implemented

## Problem

`loom-harness` has a solid interception core — typed `Hook` methods, a correct
middleware onion, argument re-validation after rewrites, tool-timeout-bounded
`after_tool_call`, and isolated Lua/RPC runtimes — but the semantics *around*
those methods are unspecified or inconsistent, and several interception
families are missing entirely. Concretely:

1. **No shared dispatch vocabulary.** Each hook point implicitly invents its
   own composition rule: `before_tool_call` short-circuits on the first
   non-`Continue` decision, `request_context` accumulates, `emit` stops on
   the first error, and transform methods run to first error. Nothing names
   these semantics, so every new point re-litigates them and extension
   authors cannot predict composition without reading dispatcher source.
2. **Notification errors are fail-closed in core.** `HookRegistry::emit`
   stops on the first `Err` and aborts the run
   ([hooks.rs](../../../../crates/loom-core/src/hooks/mod.rs)), contradicting the
   architectural rule that notification/lifecycle errors are recorded and
   swallowed. Lua and RPC happen not to override `on_event`, so today only
   built-in Rust hooks are affected, but the contract is wrong for any
   future observer.
3. **Boundary points cannot act.** `TurnEnd`/`AgentEnd` are notification-only
   with no return channel. An extension cannot inject durable items at a turn
   boundary and request one more continuation (a `Stop`-hook equivalent), nor
   observe a true "settled" idle point. Hosts can emulate this with steering;
   Lua/RPC extensions cannot.
4. **Compaction is opaque to extensions.** Compaction exists only as a
   middleware slot. Extensions cannot veto a compaction, supply a custom
   summary, or observe completion/failure — a gap that becomes acute as the
   context engineering system lands more compression tiers.
5. **No progress or input-claim channels.** Tools cannot stream partial
   results to observers, and `transform_input` can rewrite but never consume
   an input.
6. **Cancellation and budget gaps.** Core non-tool hooks await without
   selecting on the run token ([guard.rs](../../../../crates/loom-core/src/guard.rs)
   catches panics only); Lua non-tool hooks receive a fresh uncancellable
   token ([isolated/hooks.rs](../../../../crates/loom-script/src/isolated/hooks.rs));
   RPC hook calls pass `cancel_call_id: None`, so abandoned calls never send
   cancellation ([contributions.rs](../../../../crates/loom-ext-rpc/src/adapter/contributions.rs)).
7. **Adapter drift.** RPC supports only 8 hooks, bridges tool hooks through
   the legacy untyped payload, lacks `Block` on `after_tool_call`, and uses
   singular `deny_namespace` where Lua uses plural `deny_namespaces`.
   `HookEvent::Custom` has no emitter in core.
8. **Registration is order-only.** No stages, no host-evaluated matchers, no
   `once`, no per-registration timeout, no quarantine for repeat offenders.

External review of production agent systems (Claude Code settings/mods/SDK,
Gemini CLI, OpenClaw, Cursor, Codex, opencode, Droid, Cline, Amp; LangChain,
OpenAI Agents SDK, Vercel AI SDK, Google ADK, Microsoft MAF; Tapable, VS
Code, Neovim, Emacs, git hooks) confirms these are exactly the corners where
hooks systems fail in the field: bypassed pipelines, truthiness/exit-code
decision protocols, fail-open security gates, approval-rewrite TOCTOU,
stop-hook infinite loops, and timeouts that abandon awaits without cancelling
work.

This proposal complements
[System Optimization Roadmap](../../proposed/architecture/2026-12-23-system-optimization-roadmap.md)
(authoritative conflict resolutions `C2`, `C6`, `C7` and 0.1.0 clean trait refactor),
[2026-12-21-microkernel-extension-architecture-redesign.md](2026-12-21-microkernel-extension-architecture-redesign.md)
(extension host boundary and capabilities, unchanged), and
[2026-12-23-context-engineering-system.md](2026-12-23-context-engineering-system.md)
(request projection and persistence model, which this design's payload rules
reference). No existing note owns dispatch semantics, so there is no full
supersession.

## Decision

Define a unified hooks architecture with five dispatch semantics shared by
every hook point, a typed decision protocol identical across Rust/Lua/RPC, a
complete named hook point catalog, deterministic registration and lifecycle
rules, and first-class failure, budget, cancellation, and quarantine
mechanics. The full catalog and per-point contracts live in
[docs/hooks.md](../../../../docs/hooks.md); this note records the decisions
and their rationale.

### Five dispatch semantics

Every flat hook point declares exactly one semantic as part of its contract:

| Dispatch | Return | Composition | Failure |
| :--- | :--- | :--- | :--- |
| `Notify` | `Result<(), HookError>` | All handlers, results ignored | FailOpen: record and continue |
| `Transform` | `Result<Option<T>, HookError>` | Waterfall; `None` = no opinion | FailClosed (tool domain: `ToolError`) |
| `Gate` | `Result<Verdict, HookError>` | First non-`Continue` short-circuits | FailClosed |
| `Claim` | `Result<Option<R>, HookError>` | First `Some` wins | FailClosed (exceptions: `turn.end`, `run.before_settle`, `compact.summary` explicitly `FailOpen`, `C7`) |
| `Around` | `next(req)` 0..N times | Existing middleware onion | FailClosed |

Decision and failure are separate channels: `Ok(Verdict::Deny)` is a policy
answer, `Err(HookError)` is a broken extension; they differ in audit,
persistence, and UI. `Option<T>` replaces truthiness sentinels. There is no
parallel bail and no general fixpoint loop primitive.

### Catalog and new points

Existing `Hook` methods map onto named points (`input.transform`,
`prompt.assemble`, `context.transform`, `context.inject`, `model.convert`,
`model.select`/`model.thinking`, `model.headers`, `model.request`,
`model.response`, `tool.loadout`, `tool.before`, `tool.after`, plus notify
events). New points:

- `turn.end` upgraded to an action point returning
  `TurnEndAction { items, control }` with capped `ForceContinue` (explicitly `FailOpen` by point contract, `C7`);
  `run.before_settle` (explicitly `FailOpen`, `C7`) / `run.settled`; `input.claim` (runs in `input.transform -> input.claim -> commit admission`, `C14`).
- `compact.before` (Gate), `compact.summary` (Claim, explicitly `FailOpen` fallback to
  default summarization, `C7`), `compact.after` / `compact.failed` (Notify) —
  contracts owned by `loom-compaction`.
- `model.attempt_start` / `model.attempt_end` (Notify, `loom-core`, formally admitted per `C6`) and
  `tool.progress` (Notify) from an optional tool update channel;
  `subagent.spawned` / `.ended` / `.progress` (Notify, `loom-subagent`);
  `task.spawned` / `.progress` / `.ended` (Notify, optional `loom-tasks`, symmetric with `subagent.*`, zero cost when disabled, formally admitted per `C6`).
- `custom.emit` repairs the never-emitted `HookEvent::Custom`.
- Per `C2`, `model.request` returning `Ask` routes through `SuspensionRequest::ConfirmationRequired` and fails closed without an approval broker or on denial.

`model.response` stays anchored to the complete terminal `Message`.
Stream-internal interception is an `Around` middleware capability; declaring
`requires_complete_response()` forces buffered output with the TTFT cost
reported, never silent per-delta redaction.

### Tool decisions and approval binding

`tool.before` uses `ToolGate { Allow, Rewrite, DenyToModel, Ask, AbortRun }`.
Rewrites re-resolve, re-validate, and re-approve before execution (existing
invariant, now written into the decision type); approvals bind the canonical
hash of final arguments. `DenyToModel` yields a sanitized model-visible
policy error and the loop continues; `AbortRun` is fatal. Every
short-circuit path synthesizes results for unexecuted calls so call/result
pairing can never break.

### Registration and lifecycle

`HookRegistration { name, point, stage, matcher, timeout, once, scope }`:

- Order by `(stage, registration_seq)`, FIFO ties; no `before: <name>`.
- Matchers evaluate **in the host** over tool name, namespace, and
  annotation-derived facts (reusing `loom-policy` globs); non-matching events
  are never dispatched to Lua/RPC. No arbitrary payload regex or
  argument-level expression language.
- Immutable snapshot dispatch plans compiled on registration change;
  mid-dispatch registration affects only later dispatches; extension
  generations swap plans atomically.
- Idempotent `Subscription`; `once` detaches before awaiting; scopes revoke
  in bulk on reload or RPC connection death; extensions cannot emit hook
  points themselves (`custom.emit` excepted).
- One action fires exactly one interception family — no overlapping event
  families that double-fire.

### Failure, budgets, cancellation, quarantine

- Per-handler timeout (model 30 s, `tool.before` 15 s, notify 5 s defaults)
  plus a shared dispatch deadline; `session.shutdown` drains under a 2 s
  global budget.
- Every invocation carries `CancellationToken` + deadline: core awaits
  `select` on the run token; Lua receives the run/turn child token; RPC
  serializes `timeout_ms` and re-materializes cancellation via a `$/cancel`
  notification, which is **always sent on abandon**.
- Consecutive-error quarantine (threshold 3) skips a registration for the
  session with a diagnostic — `Notify` and fail-open points only; gates
  never quarantine.
- `Around` retries buffer per-attempt side effects and commit only the
  adopted attempt; abandoned attempts still count token spend.
  `ForceContinue` refuses after 8 consecutive continuations without an
  intervening tool call (host-configurable).

### Capabilities and trust

`hook:register` remains the base grant, augmented by data-plane capabilities
declared in the manifest and enforced at load: `context:read` (conversation
content), `prompt:modify`, `model:request` (not granted by default, including
bundled extensions), and `tool:intercept` (independent of `context:read`).
Project-layer extensions carry a definition hash over script content and
registration parameters; a changed hash re-triggers trust review, in
interactive and headless modes alike, layered on `trust_project` (which stays
user-configuration-only).

### Delivery order

Tests-first throughout, with `loom-secondary-host` enable/replace/disable
proofs for each new seam:

1. Dispatch and failure unification on the existing surface (notify
   fail-open + quarantine, core cancellation `select`, Lua child tokens, RPC
   cancel-on-abandon).
2. Wire schema unification (shared serde decision enums; RPC typed payloads,
   `Block`, aligned supported set, loadout key drift removal).
3. Boundary action points (`turn.end`, `run.before_settle`/`run.settled`,
   `input.claim`).
4. Compaction and progress points (`compact.*`, `tool.progress`,
   `subagent.*`).
5. Registry upgrade (stages, matchers, `once`, snapshot plans, capability
   tiers, definition-hash trust).
6. Documentation updates in `docs/architecture.md`, including the stale
   `transform_context` and RPC hook descriptions.

## Alternatives considered

### Why not adopt Claude-Code-style subprocess `settings.json` hooks in core?

Shell-command hooks duplicate what Lua and RPC already provide, with worse
isolation, no cooperative cancellation, and a lossy exit-code protocol. They
also invite the trust failures seen in the field (untrusted repo hooks
running headless, command-name-keyed trust). A subprocess-hook adapter can
exist as an external extension package; the kernel keeps three runtimes with
one typed wire schema.

### Why not one universal JSON output bag per hook (Claude/Cursor style)?

A single bag with per-event fields causes silent field-placement bugs and
makes malformed returns indistinguishable from "no opinion" — the dominant
failure mode in those ecosystems. Typed per-point serde enums give
load-time/handshake-time validation and let `Option<T>` carry "no opinion"
unambiguously.

### Why not parallel fan-out with veto aggregation (Claude/Gemini settings model)?

Parallel gates make rewrite composition non-deterministic (`updatedInput`
conflicts are unresolved in those systems) and cannot honor the
transform-then-approve ordering that prevents TOCTOU. Serial chains are
deterministic across three runtimes; only `Notify` may parallelize, bounded.

### Why not a general fixpoint loop dispatch (Tapable `LoopHook`)?

Unbounded re-dispatch is a hang hazard across untrusted runtimes. The actual
requirement — "keep the agent running with a reason" — is narrower and is
served by capped `ForceContinue` on `turn.end`/`run.before_settle`, with the
cap as a loop invariant instead of a per-script convention.

### Why not fail open everywhere (VS Code liveness model) or fail closed everywhere?

Pure liveness models silently disable security gates; pure fail-closed models
let one broken observer kill every run. Declaring policy per point —
fail-closed interception, fail-open notification, `ToolError` in the tool
domain — matches each point's actual contract, and quarantine restores
liveness only where fail-open is already the rule.

### Why not let extensions register arbitrary matcher expressions?

Argument-level expression languages fail open on unparseable input and force
every event across the runtime boundary for evaluation. A closed, host-
evaluated predicate vocabulary over typed facts is testable and eliminates
most cross-runtime traffic; conditional logic beyond it belongs in handlers.

### Why not fold the onion into flat hooks (return-value-driven `next`)?

Mixing around-advice into flat chains conflates two mental models and breaks
retry isolation reasoning. `Around` stays as the existing middleware onion;
the proposal strengthens the flat-chain semantics instead of unifying the
two.

### Why not keep permanent legacy dual-method shims on `Hook`?

Because `0.1.0` is unreleased, the plan performs a clean breaking trait refactor — dropping legacy dual paths such as `before_tool_call` vs `before_tool_call_typed` rather than carrying permanent compatibility shims. Semantics and tests land together so the codebase converges on one typed `Hook` contract.

## Consequences

- Every hook point carries a declared dispatch semantic, failure policy, and
  default budget in one catalog table (`docs/hooks.md` and
  `docs/architecture.md`), with the existing `Hook` methods mapped.
- A failing `Notify` handler records an error and the run continues; a
  failing `Gate`/`Transform` handler fails closed (tool domain: error tool
  result); regression tests cover both, fixing the current `emit` behavior.
- Cancelling a run interrupts an in-flight core, Lua, and RPC hook; an
  abandoned RPC call emits `$/cancel` (asserted by transport test).
- An extension can, at `turn.end`, inject durable items and force one
  continuation; 8 consecutive continuations without a tool call are refused
  and recorded.
- An extension can veto compaction, supply a custom summary, and observe
  completion/failure; a failing `compact.summary` falls back to default
  summarization.
- RPC and Lua produce byte-identical decisions for the same scenario,
  including typed payloads and `Block`; unsupported points are rejected at
  RPC handshake.
- No transcript ever contains an unpaired tool call after any
  denial/abort/compaction path (core property test).
- `loom-secondary-host` tests enable, replace, and disable each new hook
  family without `loom-coding-agent`; `python tools/check_changes.py` and
  `python tools/verify_agent_notes.py` pass.

## Implemented Notes

- **`ReadonlyContext` propagation:** every `Hook` method and `HookRegistry::*_with_ctx`
  dispatch path receives `&ReadonlyContext` carrying the active invocation
  identity and cancellation token.
- **Host-evaluated `HookMatcher`:** `HookMatcher` (`crates/loom-core/src/hooks/matcher.rs`)
  filters `ToolBefore`, `ToolAfter`, `ToolStart`, `ToolEnd`, and `ToolProgress`
  inside `HookRegistry` before invoking handlers or consuming `once`, preventing
  unmatched Lua/RPC wake-ups. Exposed through `HookContribution::with_matcher`,
  Lua `loom.on(..., { matcher = ... })`, and RPC `RpcHookDescriptor::Object.matcher`.
- **Data-plane capability enforcement:** `validate_contribution_capabilities`
  enforces `context:read`, `prompt:modify`, `model:request`, and `tool:intercept`
  against declared hook points and middleware points, plus adapter
  `RuntimeSupportMatrix` hook and middleware support checks.

## Deferred

- **`custom.emit` production emitter:** `HookEvent::Custom` and `HookPoint::CustomEmit`
  are cataloged and dispatchable, while a built-in production emitter wiring in
  the loop/host remains deferred until a concrete host workflow requires it.
- **Project extension `definition_hash` trust review:** re-triggering trust
  review on content/registration hash changes for project-layer extensions
  beyond `trust_project` remains deferred to the trust-hardening follow-up.

## Risks

- **Notify fail-open changes current behavior.** Core `on_event` errors
  currently abort runs. Only built-in Rust hooks are affected today (Lua/RPC
  do not override `on_event`), but the change must be called out in
  `docs/architecture.md` and covered by regression tests so no built-in
  implicitly relied on abort-on-notify-error.
- **Buffered output can regress TTFT** when any
  `requires_complete_response()` interception is active. Mitigation:
  declaration is explicit, reported in run metadata, and never the default.
- **`ForceContinue` caps may cut legitimate long loops** (e.g. an extension
  driving many review passes). Mitigation: host-configurable cap, reset on
  any tool call, and refusal is recorded with the registration name.
- **Catalog breadth invites scope creep.** Mitigation: delivery order lands
  semantics before new points, each new point requires a secondary-host
  proof, and points without a concrete extension use case stay out.
- **Definition-hash trust adds review friction** for project extensions on
  every edit. Mitigation: hash review reuses the existing trust UI and
  applies only to project-layer extensions; user-layer extensions are
  already trusted.
- **Clean 0.1.0 trait refactor.** Because `0.1.0` is unreleased, legacy dual
  `Hook` methods are dropped in place rather than kept behind permanent shims;
  behavior-changing steps (notify fail-open, `C7` explicit `FailOpen`
  exceptions, cancellation) are isolated with regression tests so each can be
  reviewed independently.
