# Agent Note: Goal-capable extension host

Status: implemented

## Problem

`loom-harness` is a library-first agent harness: `loom-core` owns the minimal
loop and provider-agnostic contracts, focused crates own extensions, packages,
sessions, providers, subagents, protocol, and UI, and `loom-coding-agent` is
the reference application. Runtime extensions exist in
[the scripting extension layer](2026-12-16-scripting-extension-layer.md)
and [Lua extension v2](2026-12-16-lua-extension-v2.md),
but the contract is too narrow to implement a long-running goal feature as an
extension.

Concrete failure traces when testing a `loom-goal` plugin:

- The plugin can register `get_goal`, `create_goal`, and `update_goal` tools
  and a `/goal` command, but it cannot trigger a continuation turn. The core
  `Agent` owns a private `SteeringQueue`; `CodingSession` owns wake inputs and
  turn submission; Lua callbacks only receive notification events and command
  results are text. There is no settled-idle hook or host-mediated input
  request path.
- `loom.append_entry` writes a `Custom` session entry, but there is no read or
  query API, no session id in extension context, and `session_start` carries
  only `{ reason }`. Goal state cannot be restored across reload, resume, or
  fork.
- `loom.register_tool` does not declare `execution_mode`, `timeout_ms`,
  `read_only`, or visibility. A state-mutating goal tool defaults to parallel,
  and extension tools are inherited by subagents with no main-only scope.
- Extension events have no session/agent identity or terminal error details;
  parent and child model/tool events are indistinguishable. A plugin cannot
  attribute descendant usage, map structured provider errors, or guard plan
  mode.
- There is no generic non-modal status surface or replayable state event. A
  goal can print text from `/goal` and open a modal `UiDocument`, but cannot
  keep a client status line without goal-specific protocol methods.
- There is no extension config injection, no capability-gated auxiliary model
  call for an independent verifier, and no structured input admission result.

The design must keep goal policy out of the minimal loop while giving any
extension enough generic capability to reach the behavior implemented by
Codex's `codex-rs/ext/goal` and ZCode's session target: durable per-session
goal state, strict user/runtime/model authority, idle-triggered continuation,
an independent verifier, budget accounting, cancellation/resume semantics, and
observable status. Broader plugin ecosystem and secondary-development surfaces
are proposed separately in
[Plugin ecosystem and secondary development](2026-12-19-plugin-ecosystem-and-secondary-development.md).

## Decision

### Layering invariants

- `loom-core` stays pure contracts and the minimal loop. It gains input
  metadata and provenance/context types only when they are provider-agnostic
  contracts; it owns no storage, clock, UI, model-call orchestration, or goal
  state machine.
- Host-controlled primitives are generic: settled-idle admission, input
  requests, durable extension entries, session reads, tool policy, accounting,
  auxiliary model jobs, extension state events, config, and UI slots. No goal
  status, goal command, or goal protocol method belongs in core, protocol, or
  the TUI.
- `loom-goal` is a bundled Lua extension package and the reference consumer of
  those primitives. It ships with `loom-coding-agent`, is enabled by default,
  can be disabled by config, and is not a dependency of harness library crates.
- Extensions are trusted in-process code. Capability tokens are authorization,
  consent, and attribution boundaries, not a sandbox.
- Frontends remain protocol clients. `loom-tui` depends only on
  `loom-protocol` and `loom-app-client`, never on `loom-coding-agent` or
  `loom-core`; other applications can embed harness crates directly or speak the
  app-server protocol through `loom-app-client`.
- `EXTENSION_API_VERSION` stays `1`: the contract is unreleased and additive
  capabilities are gated by capability tokens. Protocol version stays `1` for
  the same reason; new wire events are added in place and validated fail
  closed.

### Settled idle and host-mediated runtime input

Add an `agent_settled` extension lifecycle event. It fires only when the
session is truly idle: no active turn, no queued user input, no pending wake
input, and no runnable background work; it is distinct from `turn_end` and
`agent_end`. Its payload carries:

- `session_id`, `trigger` (`user`, `extension:<name>`, `background`,
  `subagent`, `resume`), and branch identity;
- terminal run `reason` and structured error data (kind, provider details,
  HTTP status) when the preceding run ended in error or cancellation;
- runtime context: model, permission mode, plan-mode flag, active/background
  work summary, and parent-session id for child sessions.

`agent_settled` is an actionable extension hook. Its callback may return a
continuation decision `{ action = "continue", input = { ... } }`; otherwise it
returns pass-through. At any callback point, an extension may call
`ctx.request_input` with:

```text
source              extension:<name>
trigger             free-form trigger label persisted with the input
delivery            "start_if_idle" | "steer" | "queue"
visibility          "user" | "model_only"
idempotency_key     extension-chosen key
input               AgentInput-compatible content
```

The host, not the extension, owns admission. It returns a `request_id`,
processes requests after the current callback returns, and emits
`extension_input_result { request_id, outcome, reason? }` where `outcome` is
`started`, `queued`, or `refused`.

Delivery semantics:

- `start_if_idle` starts a new turn only when the session is fully idle;
  otherwise it is refused with `busy`.
- `steer` injects into the active turn at the next provider-safe boundary;
  otherwise it is refused with `no_active_turn` or `turn_not_steerable`.
- `queue` appends to the session runtime queue and drains in order after the
  current work; it is accepted when idle or busy unless another gate refuses
  it.

Refusal codes are structured and stable through `InputRefusal`: `busy`,
`no_active_turn`, `turn_not_steerable`, `pending_user_input`,
`background_work`, `interrupted`, `disabled`, `config_limit`, `admission_limit`,
`duplicate`, `cancelled`, `capability_denied`, and `invalid_input`;
host-specific refusals use `InputRefusal::Host { code, message }`. Plan mode
refuses extension input with a `Host` refusal whose code is `plan_mode` and
message is `plan mode blocks extension input`.

Admission gates are owned by the host: extension enabled/config limits,
active turn/queued user input, pending background subagents or tasks, user
interrupt epoch, cancellation, plan mode, and a configured cap on consecutive
extension-initiated turns. After a user interrupt/cancel, automatic extension
input is refused with `interrupted` until the next user input or an explicit
resume. Idempotency keys are scoped to `(extension, session branch, key)`;
reusing a key returns the prior outcome and creates no new input.

Extensions never receive the core `Agent` handle or mutate `SteeringQueue`
directly. The host owns turn submission, queue ownership, cancellation, and
the durable record of admitted inputs.

`agent_settled` lives in `loom-ext`, not in core `HookEvent`: it is
`ExtensionEvent::AgentSettled` plus an actionable `SettledHandler` trait
returning `Result<Option<RuntimeInputRequest>, LoomError>`. `loom-script`
exposes it through `loom.on("agent_settled", fn)` and accepts a decision table
`{ action = "continue", input = { ... } }`; `loom-runtime` owns true-idle
dispatch through `dispatch_settled`/`notify_settled`, used by the app-server
backend and embedded run wrappers. The core hook event enum keeps its
notification shape.

`ctx.request_input` immediately returns a `request_id` string; after the
callback returns, the host processes the request and always emits
`extension_input_result { request_id, outcome, reason? }`. A continuation
returned by `agent_settled` gets a host-generated `request_id` and must carry
a non-empty `idempotency_key`; a missing key is refused with `invalid_input`.
The same result event is emitted for returned and imperative requests.

### Model-only extension input entries

Add a session-log entry kind:

```text
EntryKind::ExtensionInput {
    extension: String,
    source: String,
    trigger: String,
    visibility: "user" | "model_only",
    idempotency_key: String,
    message: Message,
}
```

`ExtensionInput` follows the existing JSONL tree's `parentId`/`leaf` and
compaction semantics. It projects into the model-visible transcript for the
active branch; `model_only` entries are filtered from client-visible history,
user transcript rendering, and `session/load` replay. The assistant output
produced in response remains a normal assistant message. The input entry
keeps provenance and idempotency data for audit, resume, and duplicate
suppression. Admitted `ExtensionInput` entries and receipts are written
before a continuation turn starts.

### Provenance and untrusted extension context

Add a generic request-context channel for extension-provided model context
with explicit provenance and untrusted/data classification. Extension goals,
continuation instructions, reminders, and verifier `next_action` values use
this channel instead of masquerading as system instructions or ordinary user
messages.

Goal objectives and other user-provided plugin data are injected as
`untrusted` data context. The host regenerates this request-only context on
every model request from the latest goal state on the active branch; it does
not bulk-copy stale objective text into the transcript. Compaction, resume,
and fork therefore see the current objective. Provenance is retained in
prompts/events for clients and audit, and compaction/resume rules are part of
the core contract rather than ad hoc in each hook.

Interface shape: `loom-core::Message` gains an optional
`provenance: Option<MessageProvenance>` with `source`, `trust`
(`trusted`/`untrusted`), and `kind`. Provider adapters ignore the field and
continue to encode role/content only. A dedicated `request_context` hook
returns context items; the host stamps provenance with
`source = extension:<name>` and `trust = untrusted` and materializes
request-only synthetic user messages in the request copy after
`transform_context`. Lua code cannot set `trusted` provenance; it only submits
text/context items. A separate `ModelRequest.context: Vec<ContextItem>` channel
is not introduced.

### Durable extension state and session reads

Add a second entry kind for replayable extension state:

```text
EntryKind::ExtensionState {
    extension: String,
    key: String,
    value: JsonValue,
    status: Option<{ text: String, level: "info" | "warning" | "error" | "success" }>,
}
```

The host folds the active branch's entries into the latest value per
`(extension, key)` with a monotonic revision derived from log order. State
entries are not clipped by compaction boundaries; reading a branch sees the
complete log path. `loom.set_state { key, value, status? }` appends an
`ExtensionState` entry and the host emits a generic replayable event and
snapshot.

Extension read surfaces:

- `ctx.read_entries { namespace?, after? }` reads the active branch's entries
  owned by the calling extension (custom entries and extension state entries).
  Other extensions' private namespaces are not visible. `after` permits
  incremental reads by entry id.
- `ctx.session.messages()` returns the active branch's projected messages with
  provenance and visibility metadata for verifier and context construction.
- `session_start` carries `session_id`, `reason`, and runtime context, not the
  full history. Extensions hydrate lazily through the read APIs in their
  lifecycle callback.
- `append_entry` remains available under `session:write`; reads require
  `session:read`.

These reads are branch-aware and fork-aware through the existing
[session v2 schema](2026-12-16-session-v2-schema.md)
and branch helpers. `CURRENT_SCHEMA_VERSION` remains `2`: new entry kinds and
the optional `Message.provenance` field are additive and require no migration.
`revision` in state snapshots and events is a monotonic `u64` in active-branch
log order. Protocol `Snapshot` gains
`extension_states: Vec<ExtensionStateSnapshot>` with the same
`{ extension, key, revision, value, status }` shape as the delta event;
`model_only` filtering happens in protocol projection/history output, while
`Session::project` and `ctx.session.messages()` keep the model-visible
projection.

### Tool semantics, identity, and subagent scope

Extend `loom.register_tool` with the metadata already represented by the core
tool contract:

```text
loom.register_tool {
    name, description, schema, execute,
    execution_mode = "parallel" | "sequential",
    timeout_ms = <positive integer, optional>,
    read_only = <boolean, optional>,
    scope = "all" | "main",
}
```

`scope = "main"` tools are visible only to the root session; the host policy
ceiling can further narrow visibility. Extension tools merge with built-in
tools using the existing deterministic replacement rules. Mutating extension
tools declare sequential execution explicitly, and the host remains the
authority for scheduling and policy.

Tool interface details: `loom_core::Tool` gains
`fn scope(&self) -> ToolScope { ToolScope::All }` with `All` and `Main`
variants; `ToolDefinition` stays free of scope because scope is host policy,
not model-visible schema. The toolkit/registration layer adds
`ToolOrigin` (`builtin`, `extension:<id>`, `package:<id>`, `mcp:<server>`)
for precedence, child filtering, and worktree rebinding. Lua
`register_tool` `scope = "main"` maps to `ToolScope::Main`, and the host
automatically stamps `origin`; scripts cannot supply or spoof it.

Extension event and context payloads gain a unified `ExecutionScope` /
`EventScope` with `session_id`, `agent_id`, `parent_session_id`, agent kind
(`main` or `subagent`), model, permission mode, plan-mode flag, trigger, and
background-work summary. The host builds scope-bound extension adapters per
session/agent; child agents no longer clone an unscoped parent Lua adapter.
Lua event tables expose both flat fields and `event.scope`, and tool/command
contexts expose the same scope fields; core `HookEvent` variants keep their
existing shape. Hooks and events for child sessions are attributable, and
child provider usage is visible to the parent's accounting path. Child goal
tools are hidden by `scope = "main"`, while child token/time usage still
counts toward the root goal's accounting. Verifier and automatic continuation
are deferred while background child work is active.

### Accounting, auxiliary model jobs, and verifier

The host exposes authoritative usage and elapsed-time snapshots at turn,
session, and subtree scope. Token accounting reuses the existing
`RolloutBudget` weighted-token semantics: provider-reported units take
precedence, cache tokens are normalized with loom's cache-exclusive
`input_tokens` convention, and compaction usage is charged.

Add a capability-gated asynchronous auxiliary model call:

```text
job_id = loom.model.complete {
    purpose,                 -- accounting/audit label, e.g. "goal.verifier"
    system = <optional>,
    messages = [ ... ],
    max_tokens = <optional>,
}
```

The host runs a tool-less model request with the session's model selection by
default, enforces request size limits and cancellation/timeout, attributes
usage to the session and purpose, and delivers
`model_complete { job_id, purpose, status: "completed" | "failed" | "cancelled", result?, error? }`
as an extension event. `loom.jobs.cancel(job_id)` cancels a pending job under
the capability required to submit it (`model:call` for model jobs).
Extensions build explicit `messages` from `ctx.session.messages()` and their
state. Jobs are bound to the extension generation and session; user interrupt,
cancel, session shutdown, reload, or timeout cancels a pending job.
Verification records persisted as `started` are marked `cancelled` on resume
if no completion was written.

The goal plugin uses this job for an independent verifier before every
model-requested completion and before every automatic continuation. Only a
successfully parsed `{ passed: true }` marks a goal complete. Malformed JSON,
attempts to call tools, provider failures, and cancellation never complete
the goal; bounded retries are configured by extension config and exhaustion
pauses/blocks the goal with an error reason and stops automatic continuation.
A failed verification with a `next_action` uses that action as the next
continuation guidance.

### Protocol, TUI, configuration, and capabilities

- Add `SessionEvent::ExtensionState { extension, key, revision, value, status }`
  to the app-server protocol. The host emits it when state is appended and
  sends the latest snapshot per `(extension, key)` on subscribe/load. Clients
  replay state from the session log.
- `session/load`, history replay, and user transcript filtering omit
  `model_only` `ExtensionInput` entries. No goal-specific RPC method is added.
- The TUI renders extension state entries that carry a `status` in the footer,
  alongside host footer/status descriptors from `UiDescriptors`, ordered
  deterministically by extension and key. Goal detail and verification
  timelines use the existing modal `UiDocument` flow.
- Add `config_schema = "config.schema.json"` to the extension manifest. The
  host merges user and trusted-project `[extensions.<name>]` config and
  validates non-`enabled` keys against the schema (JSON Schema draft
  2020-12). `enabled: bool` is reserved by the host outside the schema
  (`true` by default); without a schema only `enabled` is accepted, and
  unknown keys fail closed according to `additionalProperties` (default
  reject). Invalid config records a load error and disables the extension.
  The host injects validated `ctx.config` and does not auto-fill schema
  defaults; plugin code owns defaults. Workspace config follows existing
  `trust_project` rules.
- Capability tokens added: `turn:request`, `session:read`, `model:call`, and
  `state:write`. Existing `session:write`, `event:subscribe`,
  `tool:register`, `command:register`, `hook:register`, `middleware:register`,
  `provider:register`, `subagent:register`, `skill:register`,
  `template:register`, and `ui:request` keep their meanings. Manifests must
  declare new tokens; package install/update consent fails closed on added
  capabilities.
- Extension API version remains `1`; new operations and fields are additive
  and capability-gated.

### `loom-goal` extension contract

`loom-goal` is a bundled Lua package under the coding-agent distribution,
enabled by default and disabled through `[extensions.loom-goal].enabled`.
It requires `event:subscribe`, `hook:register`, `tool:register`,
`command:register`, `session:write`, `session:read`, `turn:request`,
`model:call`, `state:write`, and `ui:request`.

Goal state is stored as `ExtensionState`/custom entries on the active branch:
one goal per root session, with objective, goal id, status, token budget,
tokens used, time used, iteration count, blocker/pause reasons, and
verification timeline records. Statuses are `active`, `paused`, `blocked`,
`budget_limited`, `usage_limited`, and `complete`.

Authority split:

- User commands control set/replace/pause/resume/clear/budget and the final
  authority over completion when they choose to clear or replace.
- The runtime controls pause-on-cancel, budget-limit, usage-limit, and
  completion after verification.
- The model has `get_goal`, `create_goal`, and `update_goal`: it may create a
  goal when none is unfinished, and request `complete`, `blocked`, or `paused`
  under the tool contracts; every `complete` request is verified.
- `create_goal` fails while an unfinished goal exists; `replace` is a user
  command. `paused` through `update_goal` is accepted only as an explicit
  user-requested pause; `complete` requires verifier approval.

State transitions:

| From | Trigger | To |
|---|---|---|
| none / complete | user `/goal <objective>` or `/goal replace`; model `create_goal` on explicit user request | active |
| active | user pause / clear | paused / cleared |
| active | cancellation or user interrupt | paused |
| active | budget exhausted | budget_limited |
| active | provider usage-limit error | usage_limited |
| active | verified completion (auto-continuation or model request) | complete |
| active | blocked audit satisfied: same blocker for at least 3 consecutive goal turns | blocked |
| active | consecutive empty responses or repeated execution failures (configurable thresholds, defaults 2 and 3) | blocked |
| paused | user `/goal resume` (resets blocker/empty counters) | active |
| blocked | user `/goal resume` (fresh blocker audit) | active |
| budget_limited | user increases budget then resumes | active |
| usage_limited | user resumes after limit clears | active |
| paused / blocked | cold resume | unchanged; explicit resume required |

All goal-active turns count toward goal token/time/iteration usage, including
user-initiated turns, automatic continuations, verification calls, and
subagent work. Running verifier usage is charged to the same goal budget.
Automatic continuation turns with no tool calls suppress the next automatic
continuation while leaving the goal active. Cancellation first transitions an
active goal to `paused` before unwinding. Plan mode rejects mutating goal
commands (`/goal set|replace|resume|budget`) with zero side effects but allows
`status`, `pause`, and `clear`; an active goal skips verifier/automatic
continuation while plan mode is active, preserves `active`, and resumes on
the next `agent_settled` after leaving plan mode.

The plugin registers `/goal` subcommands and a modal UI document for editing
and status. Its hooks inject the objective and reminders through the
provenance/untrusted channel and persist continuation/verification records.
Its tools have `scope = "main"` (children cannot see or mutate goal state),
while child usage is counted into the root goal. Background work defers
verification/continuation until notifications are drained. Fork copies goal
state, continuation inputs, and verification entries while aligning goal ids
and not copying in-flight run fields; resume restores only `active` goals.
The plugin emits generic extension state/status events and never defines
goal-specific protocol methods.

## Alternatives considered

**Put goal behavior in `loom-core` or the coding-agent loop.** Rejected.
Goal policy is opinionated and long-running; keeping it in the minimal loop
would violate the [minimal core redesign](2026-12-16-minimal-core-redesign.md)
and make other harness consumers inherit goal semantics. Goal state, commands,
and continuation policy belong in the extension package; only generic
lifecycle, admission, state, accounting, and protocol primitives go in the
harness.

**Implement goal as a Rust built-in extension in `loom-coding-agent` only.**
Rejected as the first consumer. It would work with Rust traits but would not
exercise the runtime extension path, package consent, config schema, Lua
context, or external plugin authoring. The built-in extension layer remains
appropriate for plan mode and core coding features; `loom-goal` is the proof
that a third-party package can reach parity.

**Store goal state in a plugin-global database or keyed workspace file.**
Rejected. It would fork state ownership from the JSONL session log, lose
branch/fork/resume semantics, and conflict across sessions sharing a
workspace. Session entries with branch-aware reads and snapshots keep one
source of truth.

**Add goal-specific app-server methods and TUI renderers.** Rejected. A
`thread/goal/*` protocol would hard-code application semantics into
`loom-protocol`, and arbitrary TUI renderer registration would couple
extensions to `loom-tui`. Generic extension state/status events and bounded UI
documents preserve protocol/frontend independence.

**Run the verifier synchronously inside the idle callback.** Rejected. A Lua
model call in `agent_settled` would hold the session/turn path while waiting
on a provider, blocking user steering/cancel/new prompts and risking callback
timeouts. Async host jobs with completion events, cancellation, and persisted
verification records avoid that lock-hold and support crash/resume cleanup.

**Let the model own goal completion without a verifier.** Rejected.
Model-declared completion is vulnerable to premature self-declaration. The
model may still request `complete`, create goals, and report blockers, but
the host-driven verifier gates completion; malformed verifier output cannot
complete a goal.

**Make the model read-only and move all goal authority into a host verifier.**
Rejected for this design. It is a valid ZCode-style model, but the goal tools
are part of the user-visible Codex-like contract; giving the model
`get_goal`/`create_goal`/`update_goal` with verifier gating preserves that
experience without granting unilateral completion authority.

## Verification

The shipped behavior is covered by deterministic offline tests:

- `extensions/loom-goal/main.lua`, `manifest.toml`, and `config.schema.json`
  live in the repository-level `extensions/loom-goal/` package; the coding-agent
  embeds them through `include_str!` and materializes them safely under
  `<config_dir>/bundled/loom-goal/<version>/` for bundled loading.
  `extensions/loom-goal-tests/` (a workspace
  test package) covers bundled loading/config/disable, goal tools and commands,
  plan mode, blocker/empty/failure/budget/usage/cancel state transitions,
  verifier pass/fail/malformed/cancel paths and retries, request-context
  provenance, subagent scope and usage attribution, background deferral,
  fork/branch/resume hydration, and app-server `/goal` flows.
- `loom-session` tests cover `ExtensionInput`/`ExtensionState` serde, branch
  projection, model-only client filtering, compaction-boundary state reads,
  revisions/snapshots, fork semantics, and idempotency lookup.
- `loom-ext` tests cover the new capability tokens, manifest `config_schema`
  validation/injection (including host-owned `enabled` and unknown-key
  fail-closed behavior), runtime/event contracts, scoped dispatch, settled
  handlers, model/input sinks, and the extension admission gates with their
  refusal codes (historically `src/extension_session/tests/admission.rs`, now
  owned by `crates/loom-ext-host/src/services/admission.rs`, including
  `InputRefusal::Host { code: "plan_mode", ... }`); refusal serde shapes are
  covered in `tests/runtime_contracts.rs`.
- `loom-runtime` tests cover runtime extension input admission and plan-mode
  refusal (`tests/runtime_extension_runtime.rs`), extension host/session
  wiring, and extension turn behavior.
- `loom-script` tests cover Lua tool metadata, `set_state`/`read_entries`/
  `ctx.session.messages`, `ctx.request_input` + flush receipts, `model.complete`
  and `jobs.cancel`, config injection, `agent_settled` continuations,
  `request_context` untrusted provenance, scoped adapters/events, and
  protocol/existing suites.
- `loom-coding-agent` tests cover a subset of admission/refusal and settled
  behavior (`tests/extension_runtime_integration.rs`,
  `extension_runtime_scope.rs`, `extension_runtime_settled.rs`, including the
  `capability_denied` refusal, and `extension_runtime_app_server.rs`),
  idempotency, scoped adapters and tool hiding, session/job/UI-descriptor
  integration (`extension_ecosystem_*.rs`, `extension_ui_descriptors*.rs`),
  and TUI PTY end-to-end goal flows (`tests/tui_goal_e2e.rs`).
- `loom-protocol`, `loom-app-server`, `loom-app-client`, and `loom-tui` tests
  cover the `SessionEvent::ExtensionState` wire contract, snapshot replay,
  model-only history filtering, footer rendering of extension states/descriptors,
  and extension UI modal behavior, with no goal-specific protocol methods.

## Consequences

- **API surface growth.** Settled-idle hooks, input admission, state entries,
  async jobs, config schemas, tool metadata, and UI slots expand the extension
  contract; each addition stays generic and capability-gated, and goal-specific
  fields live only in the `loom-goal` package.
- **Async/session concurrency.** Model jobs, cancellation, user interrupts,
  background children, reload, and resume can interleave; admission and
  generation binding rely on explicit lock/ordering tests, and synchronous
  callbacks never hold session locks across provider or background work.
- **State log growth and fork semantics.** Extension entries live in the JSONL
  log and accumulate verification records; compaction does not hide state from
  branch reads, fork copies keep ids aligned and drop in-flight run fields, and
  bounded retention/fold checkpoints remain a possible future refinement.
- **Verifier cost and loops.** Independent verification adds tokens and latency;
  budgets charge it, malformed output never passes, and bounded
  retries/no-tool-call suppression/auto-continuation caps stop runaway loops.
- **Trust assumptions.** Extensions remain unsandboxed trusted code;
  capability tokens provide consent and attribution, not isolation. Workspace
  config and package installs stay fail-closed behind `trust_project` and exact
  capability consent.
- **Frontend/protocol coupling.** UI uses bounded protocol descriptors and modal
  documents rather than in-process renderers; headless and third-party clients
  degrade gracefully while rich custom components are intentionally limited.
- **Lua actor limits.** Lua callbacks remain synchronous actor invocations with
  timeouts; long-running extension work must use host jobs, and async completion
  callbacks observe generation staleness.

## Related

- [Microkernel extension architecture redesign](2026-12-21-microkernel-extension-architecture-redesign.md)
  supersedes the extension-host ABI, `loom-ext` runtime orchestration, and
  hardcoded `plan_mode` refusal described here; the `loom-goal` product
  contract, state transitions, verifier semantics, schema v2 entry kinds, and
  `config_schema` design remain active.
- [Extension host boundary remediation and secondary-host parity](2026-12-21-extension-host-boundary-remediation.md)
  records audited defects and partial supersession of this note.
