# Agent Note: Environment error handling

Status: proposed

## Problem

`loom-harness` already has partial error primitives (`ErrorKind`, `ErrorPhase`, `OperationOutcomeStatus::Interrupted { outcome_unknown }`, `SuspensionRequest::{CredentialRequired, ConfirmationRequired}`, approval auditing, subagent failure notifications, extension diagnostics, and Tier 4 security erasure), but it lacks a unified error record, explicit disposition routing, recoverable context evidence, and consistent failure semantics across layers.

Verified audit gaps against the current codebase (line numbers verified on this workspace):

| ID | Defect | Codebase Evidence |
| :--- | :--- | :--- |
| P1-1 | Structured tool errors are discarded before entering context or JSONL | `crates/loom-core/src/tool_batch.rs:129-136` (`tool_result_block`), `crates/loom-runtime/src/session/turn.rs:568-581`, `crates/loom-coding-agent/src/subagent/child.rs:793-799`, and `crates/loom-runtime/src/session/recovery/suspension.rs:773` copy only `content`/`is_error` and drop `ToolResult.error`. |
| P1-2 | `synthetic` tagging is inconsistent across interruption paths | `tool_batch.rs:130, 198-219, 868-891`, `turn.rs:843-848, 979-984`, `child.rs:865`, and `suspension.rs:644, 750` emit `ContentBlock::tool_result(...)` (`synthetic: false`). Only `crates/loom-core/src/normalize.rs:38-45` emits `synthetic: true`. |
| P1-3 | Model/run failures do not enter recoverable context or durable records | `crates/loom-core/src/agent/loop_runner.rs:571-578` ends on `ModelEvent::Error`; `normalize.rs:18-24, 88-90` drops `StopReason::Error \| Cancelled`; `turn.rs:885-888` persists only `InvocationEnded { execution, status }`; `crates/loom-runtime/src/context/s3_budget.rs:487-489, 529, 644` only defines priority/comment rules for `"error_evidence"` with no production contributor (only test hook `ErrorEvidenceS3Hook` in `crates/loom-evals/tests/context_benchmarks/isolation_and_eval.rs:603-645`). |
| P1-4 | Anti-loop detection is too narrow and advisory-only | `crates/loom-runtime/src/context/anti_loop.rs:140-260` hashes `output_digest` on errors, detects only consecutive identical calls (misses interleaved A-B-A-B), and has no nudge budget or escalation. |
| P1-5 | `tool_unavailable_in_state` is unimplemented; plan mode mutates `S0` | `crates/loom-coding-agent/src/builtins/plan_ext/hooks.rs:43-62` hides non-read-only tools via `PlanToolLoadoutHook` and lines `126-142` mutate `S0` system sections, causing epoch/cache invalidation on mode toggle. `PlanBeforeToolCallHook` (`hooks.rs:89-92`) checks only `annotations.read_only_hint` (no `read_only`), and `crates/loom-coding-agent/src/permission.rs:396-400` uses `\|\|` without checking `!destructive_hint`. |
| P2-1 | Initial empty stream is unretried; `stream_protocol_error` conflates transport and semantic stops | `crates/loom-core/src/retry.rs:326-346` synthesizes empty-stream errors only when `attempt > 0` (locked by `crates/loom-core/tests/retry_empty_stream.rs:96-102`). `crates/loom-providers/src/shared.rs:215-219` marks `stream_protocol_error` `retryable=false` for both malformed/truncated SSE and terminal semantic stops (`refusal`, `sensitive`, `content_filter`, `response.cancelled`). Anthropic `model_context_window_exceeded` falls through `crates/loom-providers/src/anthropic/stream.rs:133-146, 343-349`. |
| P2-2 | Provider header classification and quota parsing are incomplete | `crates/loom-providers/src/errors.rs:73-77` reads only `Retry-After`. `x-should-retry`, `retry-after-ms`, `x-ratelimit-reset*`, `anthropic-ratelimit-*-reset`, and `request-id`/`x-request-id` are only captured in `redacted_headers` (`crates/loom-providers/src/hooks.rs:90-103`) and never drive classification or `LoomError`. `maybe_refresh_on_401_for_spec` (`crates/loom-providers/src/transport.rs:95-119`) ignores `x-should-retry: false`. |
| P2-3 | `ProviderSummarizer` bypasses retry and loses error fidelity | `crates/loom-runtime/src/summarizer.rs:155-213` calls `provider.stream` directly; `render_block` (`416-453`) ignores `synthetic` and `arguments_error`; `truncate_summary_text` (`349-362`) omits the marker and `[handles: ...]` from the budget. |
| P2-4 | Oversized nested error results are flattened | `crates/loom-artifacts/src/lib.rs:172-251` flattens nested `ToolResult` blocks to a single `Text` when `is_error == true`, losing `tool_call_id`, `tool_name`, `is_error`, and `synthetic`. |
| P2-5 | Turn finalization and cancellation races drop evidence | `turn.rs:807` (`loop_result?`) exits before `turn_tool_results` flush, `pending_calls` backfill (`824-859`), and `InvocationEnded` persistence (`885`). `retry.rs:353-373` discards the raced provider error when `cancel.is_cancelled()` (lines `390-405` handle backoff cancel; `433-460` are post-content). |
| P2-6 | Observability and evaluation gaps | `crates/loom-runtime/src/context/report.rs:13-69` lacks error, retry, loop, synthetic, and compaction-failure fields; `ProjectionCommitMiddleware` (`crates/loom-runtime/src/context/projector_commit.rs:519-528`) drops reports on pre-content errors; request IDs are not recorded on `LoomError`. |
| P2-7 | Lazy-only approval timeout | `crates/loom-app-server/src/broker.rs:299-325` checks `interaction_deadlines` only when `interaction/resolve` arrives; silent clients stall approvals until turn cancellation. |

Additional error surfaces not yet covered systematically: safety classifier/guardrail unavailability and no-verdict fail-closed denials, OAuth/credential/quota recovery, approval timeouts/user rejections/expired suspensions, cross-turn and intra-turn compaction thrashing, disk/storage/lease/log-corruption errors, MCP/extension/RPC connection and auth health (distinct from MCP tool errors), subagent failure unification across both hosts, budget/deadline terminations, protocol/reconnect errors, and unknown side effects.

## Proposal

This design establishes a single, pluggable, breaking-contract error architecture across `loom-harness`. It deliberately upgrades core contracts rather than layering compatibility shims.

### 1. Principles and Invariants

1. **Errors are typed context facts**: real tool failures, harness interruptions, provider failures, and policy denials retain explicit origin, kind, phase, retryability, and side-effect state.
2. **Route first, format second**: every failure maps to an `ErrorDisposition` before rendering text for the model or user.
3. **Structured metadata stays off provider wire**: all three provider encoders continue to emit only `content` + `is_error` (plus `tool_name` where configured); `ToolFailure` never enters provider wire bytes or prefix-cache digests.
4. **Bounded, non-erased evidence**: `S0`/`S1` contain zero dynamic error state; `S2` holds call-bound results with `ToolFailure` (real `synthetic=false` vs harness placeholder `synthetic=true`); `S3` holds only active, bounded error/health/mode/loop items.
5. **Side-effect uncertainty beats retries**: non-read-only calls that entered execution and failed/timed out/cancelled without explicit confirmation default to `SideEffectState::Unknown` and are never automatically replayed by harness/recovery code.
6. **Composable and domain-agnostic**: every policy is optional, replaceable, or disableable by secondary hosts without `loom-coding-agent`; no coding-agent concepts (`.loom`, `bash`, `plan_mode`, git) enter harness crates.
7. **Erasure and provenance stay fail-closed**: Tier 4 security erasure scrubs `ToolResult.failure`, `InvocationEnded.error`, and in-memory error/loop/thrash caches; untrusted MCP/extension error text never enters a `trust="trusted"` `S3` envelope.

### 2. Unified Error Taxonomy and Core Contracts (`loom-core`)

Placement: Layer 1 (`loom-core`, zero I/O). Re-export all new types from `loom-core/src/lib.rs` in Phase 1 so `loom-session`, `loom-runtime`, `loom-app-server`, `loom-protocol`, and secondary hosts share one canonical definition.

#### Expanded `ErrorKind`, `ErrorPhase`, and `LoomError`

`ErrorKind` (breaking expansion) adds first-class variants for previously conflated environment failures:

- `ToolUnavailable` — temporary state/mode restriction (`tool_unavailable_in_state`); keeps `S0` schema stable.
- `CompactionThrashing` — repeated compaction without sufficient net reduction or immediate re-hit of soft/hard limit.
- `PolicyUnavailable` — safety classifier or guardrail service unavailable / returned no verdict (fail-closed `DenyAction`).
- `ContentFiltered` — provider terminal refusal / sensitive / `content_filter` (strictly non-retryable).
- `ApprovalTimeout` — active approval deadline expired with action not executed.
- `UserRejected` — explicit user denial of an approval or confirmation request.
- `SuspensionExpired` — durable suspension record expired before resolution.
- `BudgetExhausted` — turn/continuation/rollout/wall-clock execution budget exhausted (distinct from provider billing `QuotaExhausted`).

`ErrorPhase` adds `Policy` and `Budget` (plus existing `Setup`, `Transport`, `Stream`, `Tool`, `Hook`, `Middleware`, `Compaction`, `Session`, `Protocol`, `Unknown`).

`LoomError` adds two optional metadata fields (preserving `Display` as `message` only):

```rust
pub struct LoomError {
    pub kind: ErrorKind,
    pub message: String,
    #[serde(default)]
    pub retryable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempts: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<ErrorPhase>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<serde_json::Value>,
}
```

#### Unified Failure Dimensions and Records

```rust
pub enum FailureOrigin {
    Provider,
    Tool,
    Environment,
    Harness,
    Policy,
    Session,
    Extension,
    Delegation,
    Protocol,
    User,
}

pub enum ErrorDisposition {
    RespondToModel,
    RetryTransient,
    CompactAndRetry,
    AskUser,
    DenyAction,
    AbortTurn,
    HostOnly,
}

pub enum SideEffectState {
    NotStarted,
    None,
    Committed,
    Unknown,
}

pub enum ErrorVisibility {
    Model,
    User,
    Both,
    AuditOnly,
}

pub struct ToolFailure {
    pub origin: FailureOrigin,
    pub kind: ErrorKind,
    pub phase: Option<ErrorPhase>,
    pub retryable: bool,
    pub side_effect: SideEffectState,
    pub code: Option<String>,   // e.g. "tool_unavailable_in_state", "invalid_arguments", "repeated_failure_loop"
    pub hint: Option<String>,   // domain-agnostic next step, <= 240 chars, redacted
}

pub struct FailureRecord {
    pub origin: FailureOrigin,
    pub kind: ErrorKind,
    pub phase: Option<ErrorPhase>,
    pub retryable: bool,
    pub disposition: ErrorDisposition,
    pub side_effect: SideEffectState,
    pub visibility: ErrorVisibility,
    pub code: Option<String>,
    pub provider_code: Option<String>,
    pub http_status: Option<u16>,
    pub retry_after_ms: Option<u64>,
    pub request_id: Option<String>,
    pub attempts: u32,
    pub message: String,        // redacted + truncated, <= 1000 chars
    pub hint: Option<String>,   // redacted + truncated, <= 240 chars
}
```

`FailureRecord::from_error(...)` is the single constructor used across `loom-core`, `loom-runtime`, `loom-session`, `loom-subagent`, and `loom-app-server`. Every `message` and `hint` passes through `loom_core::observability::redact_text` (extended to scrub URL userinfo `://user:pass@` and common cloud/SCM prefixes such as `AKIA`, `AIza`, `glpat-`, `ghs_`, `xoxs-`) and `redact_json` **before** persistence to JSONL, projection into `S3`, or emission on protocol events.

#### Conservative `SideEffectState` Derivation and `ReplaySafety` Integration

`SideEffectState` reuses and aligns with existing `ReplaySafety` and `OperationOutcomeStatus::Interrupted { outcome_unknown }` rather than introducing a parallel replay system:

| Execution Stage & Tool Properties | `SideEffectState` | `OperationOutcomeStatus` | Harness Auto-Replay |
| :--- | :--- | :--- | :--- |
| Rejected in preflight (validation, unknown tool, permission, policy unavailable, `ToolGate::Unavailable`, `MaxTokens`) | `NotStarted` | `Denied` (for permission/policy/`Unavailable`) or `Failed` / `Completed` as appropriate | Not applicable (never ran) |
| Entered body, `read_only && annotations.read_only_hint && !annotations.destructive_hint` | `None` | `Completed` / `Interrupted { outcome_unknown: false }` | Allowed only when explicitly configured (`ReplaySafety::ReplaySafe`) |
| Entered body, non-read-only, tool explicitly reports committed/no-op state | Tool-reported (`Committed` / `None`) | `Completed` | Never auto-replayed if `Committed` |
| Entered body, non-read-only, error / timeout / cancel / panic without explicit outcome | `Unknown` | `Interrupted { outcome_unknown: true }` | **Forbidden** |

Model-initiated re-invocation after `SideEffectState::Unknown` is **not** hard-blocked by default (to avoid brittle read-only-check heuristics); instead, `S2`/`S3` explicitly surface `"outcome unknown — verify current state before retrying"`. Hosts may attach a stricter `before_tool_call` policy if desired.

Update `status_for_result` in `crates/loom-core/src/tool_batch.rs:148-153` and `crates/loom-core/src/agent/mod.rs:648-652` so `Permission`, `PolicyUnavailable`, `ToolUnavailable`, `ApprovalTimeout`, `UserRejected`, and `SuspensionExpired` all map to `OperationOutcomeStatus::Denied` rather than `Completed`.

#### Single Source of Truth for `ToolResult`, `synthetic`, and `ContentBlock::ToolResult`

- Add `pub synthetic: bool` and `pub failure: Option<ToolFailure>` (both `#[serde(default, ...)]`) directly onto `ToolResult` (`crates/loom-core/src/message.rs:348-361`) and onto `ContentBlock::ToolResult` (updating both manual `RawContentBlock` and `SerializedContentBlock` serde implementations in `message.rs:108-192, 575-632`).
- `AgentEvent::ToolExecutionEnd` carries the finalized `ToolResult` (with `synthetic` and `failure` already populated).
- Provide a single shared builder (`ContentBlock::from_tool_result` / `ToolResult::synthetic_error_kind(...)`) used by `tool_batch.rs`, `turn.rs`, `crates/loom-coding-agent/src/subagent/child.rs`, and `crates/loom-runtime/src/session/recovery/suspension.rs`, eliminating memory-vs-JSONL drift (which otherwise breaks `projector_overrides.rs::align_message_entry_ids` `PartialEq` checks).
- Model-visible error text uses compact actionable prose without giant JSON envelopes:
  ```text
  error[invalid_request/invalid_arguments] (retryable: no): ...
  next: ...
  ```
  where `invalid_request` is `ErrorKind` (snake_case) and optional `/<code>` is `details.code`. Formatting applies at `ToolResult` construction; existing assertions that match raw error bodies are updated deliberately as part of Phase 1.
- `crates/loom-runtime/src/model_rewrite.rs:972-990` classifies any rewrite of `ContentBlock::ToolResult.failure` or `synthetic` as `MessageDiffClass::SemanticallyChanged`.
- `crates/loom-session/src/microcompact.rs:387-427` preserves `failure` and `synthetic` when reconstructing `ContentBlock::ToolResult`.
- Provider encoders (`anthropic/request.rs:372`, `openai/chat/request.rs:338`, `openai/responses/request.rs:231`) ignore `failure` and `synthetic`, preserving wire bytes and prompt-cache keys identically.

#### `ToolGate::Unavailable` and 3-Runtime Parity

- Add `ToolGate::Unavailable { state: String, reason: String }` to `crates/loom-core/src/hooks/decisions.rs`.
- Carry `pub read_only: bool` on `ToolCallPayload` so state-restriction hooks can enforce `read_only && annotations.read_only_hint && !annotations.destructive_hint` without losing the tool's real `read_only` flag.
- Handle `ToolGate::Unavailable` in `crates/loom-core/src/hooks/dispatch.rs:308-315` (removing the `unreachable!()` panic) and `crates/loom-core/src/tool_exec.rs:348` (converting to `ErrorKind::ToolUnavailable`, `details.code = "tool_unavailable_in_state"`, `SideEffectState::NotStarted`, actionable `hint`).
- Propagate through `loom-ext/src/abi/wire.rs`, `loom-ext-host`, `loom-script/src/isolated/hook_parse.rs`, `loom-ext-rpc/src/adapter/contributions_hooks.rs`, and `loom-testing/src/extension_conformance.rs` to preserve 3-runtime parity.
- Security revocations, uninstalls, and `Hook::tool_loadout` removals continue to remove tool schemas immediately and open a new `context_epoch`.

### 3. Routing Matrix

| Category | Typical Errors | Disposition | Visibility | Context Placement |
| :--- | :--- | :--- | :--- | :--- |
| Provider transport / 429 / 5xx | connect, timeout, 408/409/429/5xx, 529, pre-content empty/EOF/invalid SSE | `RetryTransient`; after exhaustion `AbortTurn` | `Both` / `HostOnly` | `InvocationEnded.error`; next-turn `S3` `error_evidence` |
| Auth / credentials / billing / quota | API key, OAuth refresh fail, MCP re-auth, spend-cap / `QuotaExhausted` | `AskUser` or `HostOnly`, non-retryable | `User` / `AuditOnly` | User diagnostic / session status; never pollutes model |
| Content refusal | `refusal`, `sensitive`, `content_filter` (`ErrorKind::ContentFiltered`) | `AbortTurn` (non-retryable) | `Both` | `InvocationEnded.error` + concise user message |
| Context overflow | `prompt too long`, 413, pre-content `model_context_window_exceeded` | `CompactAndRetry` (bounded) | Hidden on success | Compaction event + `ContextReport` |
| Post-content window limit | Anthropic `model_context_window_exceeded` after deltas | `StopReason::MaxTokens` + next-turn compaction flag | `Model` | Partial preserved; partial `tool_use` gets synthetic error |
| Compaction failure / thrashing | summarizer exhausted, repeated low-gain compaction (`CompactionThrashing`) | `AbortTurn` | `Both` | `InvocationEnded.error` + `ContextReport` + user notice |
| Tool args / business failure | validation, unknown tool, precondition, MCP `isError` | `RespondToModel` | `Model` | `S2` `ToolResult` with `ToolFailure` (`synthetic=false`) |
| Tool timeout / cancel / panic | timeout, cancel, panic | `RespondToModel` (or `AbortTurn` on run cancel) | `Model` / `Both` | `S2` `ToolResult` (`synthetic=true` for harness stops) |
| Unknown side effects | non-read-only body fail/timeout/cancel | `RespondToModel` + `SideEffectState::Unknown` | `Model` | `S2` + `S3` warning; no auto-replay |
| Permission / approval needed | `ask`, credential, confirmation | `AskUser` | `Both` | Suspension / `PermissionBroker` interaction |
| Approval timeout / reject / expired | `ApprovalTimeout`, `UserRejected`, `SuspensionExpired` | `DenyAction` (not executed) | `Both` | Structured `ToolResult` (`NotStarted`) + `FailureRecord` |
| Safety / policy / guardrail | classifier unavailable / no verdict (`PolicyUnavailable`), tripwire | `DenyAction` (fail-closed) | `Both` | Non-retryable `ToolResult` + `S3` 1-line; internal detail user-only |
| Temporary state restriction | `ToolGate::Unavailable` (`ToolUnavailable`) | `RespondToModel` | `Model` | `S0` schema unchanged; `S3` 1-line mode hint |
| Extension / MCP / RPC health | handshake, OAuth, protocol, stale generation, RPC crash | `HostOnly` + optional capability-health line | `User` / bounded `S3` | Host diagnostic; `S3` `Untrusted`/sanitized 1-line |
| Subagent / background failure | spawn, policy inherit, crash, timeout, cancel, budget, spill | `RespondToModel` / `HostOnly` | `Both` | Parent `S2` failure notification (6,000-char cap + spill) |
| Session / storage | disk full, append fail, lease conflict, writer fenced, corruption | `AbortTurn` / `HostOnly` | `User` / `AuditOnly` | `InvocationEnded.error` (best-effort) + resume report; never fake model msg |
| Budget / turns / loop | `BudgetExhausted`, `FailureLoopGuard` escalation | S3 nudge -> `DenyToModel` / `Ask` / `AbortRun` | `Model` / `Both` | `S3` warning + terminal `FailureRecord` |
| Input / media / config / protocol | `UnsupportedMedia`, config error, reconnect gap/epoch | `HostOnly` (pre-turn) or `RespondToModel` (tool) | `User` / `Model` / `AuditOnly` | Validation error or snapshot adoption; never in `S0`/`S1` |
| User / client | cancel, disconnect, steer loss | `AbortTurn` / `HostOnly` | `Both` | Structured cancel + `FailureRecord` |

### 4. Provider Classification and Retry Contract (`loom-core`, `loom-providers`)

1. **Attempt-0 empty stream retry (`loom-core/src/retry.rs:326-346`)**: synthesize a retryable `Upstream` empty-stream error on `attempt >= 0` **only when `!cancel.is_cancelled() && !attempt_replaced_context`**. This preserves `CompactionMiddleware`'s clean re-projection exit (`crates/loom-compaction/tests/compaction_middleware.rs:1015`). Populate `LoomError.attempts`. Replace `initial_empty_stream_behavior_is_unchanged` in `crates/loom-core/tests/retry_empty_stream.rs:96-102`.
2. **Cancel-vs-error race (`loom-core/src/retry.rs:353-373`)**: when `cancel.is_cancelled()` wins over a leading retryable `ModelEvent::Error(err)`, keep `ErrorKind::Cancelled` and attach a redacted, bounded `details.interrupted_error` summary (`kind`, `provider_code`, `request_id`, truncated redacted `message`).
3. **Reusable async retry helper (`loom-core/src/retry.rs`)**: expose a lightweight `retry_stream_with_backoff` / retry helper (reusing `RetryConfig` and `backoff_delay`) in Phase 1 so `ProviderSummarizer` shares one retry engine with `RetryMiddleware`.
4. **Split `stream_protocol_error` (`loom-providers/src/shared.rs:215-219`)**:
   - `stream_transport_error` (`ErrorKind::Upstream`, `phase=Stream`, `retryable=true`): truncated SSE, missing terminal event, malformed SSE JSON (retried only pre-content by `RetryMiddleware`).
   - `stream_content_filtered_error` (`ErrorKind::ContentFiltered`, `phase=Stream`, `retryable=false`): Anthropic `refusal`/`sensitive`, OpenAI Chat `content_filter`, OpenAI Responses `incomplete_details.reason == "content_filter"`.
   - `stream_terminal_error` (`ErrorKind::Upstream`, `phase=Stream`, `retryable=false`): unknown stop/finish reason, `response.cancelled`, unattributed `response.failed`.
5. **Anthropic `model_context_window_exceeded` (`loom-providers/src/anthropic/stream.rs:133-146`)**:
   - Zero-content phase (no text/thinking/tool deltas emitted yet): emit `ModelEvent::Error(LoomError::context_overflow(...))` so `CompactionMiddleware` triggers `CompactAndRetry`.
   - Post-content phase (deltas already emitted): map to `StopReason::MaxTokens` (preserving partial content, answering partial `tool_use` with synthetic `InvalidRequest`, and flagging the session for a next-turn compaction check).
6. **Raw response-header parsing (`loom-providers/src/errors.rs`, `retry_after.rs`, `transport.rs`)**:
   - Pass raw `&reqwest::header::HeaderMap` (parsed into `RetryHeaders`) into `classify_http_error` — never parse from comma-joined `redacted_headers` (`hooks.rs:117-121`). Update all 4 call sites: `errors.rs:84`, `auth.rs:612`, `anthropic/count_tokens.rs:90`, `catalog/mod.rs:670`.
   - Precedence:
     1. Explicit quota/billing/spend-cap tokens -> unconditionally `QuotaExhausted` (`retryable=false`), **even when `Retry-After` is present** (preserves `error_classification_defects.rs:154-175`).
     2. `x-should-retry: false` (case-insensitive trim; duplicate headers fail closed if any value is `false`) -> disables all identical-request transient retries (429/5xx/408/409/pre-content transport stream errors). It does **not** block state-changing recoveries: single-shot 401 OAuth credential refresh (`transport.rs:95-119`) and `ContextOverflow` compaction re-projection.
     3. Backoff delay order: `retry-after-ms` (finite non-negative integer ms) -> `Retry-After` (delta-seconds or HTTP-date) -> vendor reset headers (OpenAI `x-ratelimit-reset-requests` / `x-ratelimit-reset-tokens` Go durations like `6m0s`, Anthropic `anthropic-ratelimit-requests-reset` / `anthropic-ratelimit-tokens-reset` RFC 3339 timestamps, `anthropic-ratelimit-unified-reset` Unix epoch seconds). Clamp parsed delays against hostile far-future timestamps.
   - Populate `LoomError.request_id` from `x-request-id` (fallback `request-id`) and keep `details.http_status`.

### 5. Durable Ledger, Security Erasure, and Turn Finalization (`loom-session`, `loom-runtime`, `loom-artifacts`)

1. **`EntryKind::InvocationEnded.error: Option<FailureRecord>`** (`crates/loom-session/src/entry.rs:216-219`): uses `#[serde(default, skip_serializing_if = "Option::is_none")]` so existing v2 records deserialize as `None` (no reliance on `migrate_entry`, which returns early on `CURRENT_SCHEMA_VERSION == 2` at `entry.rs:344-346`). Update exhaustive matches in `crates/loom-session/src/erasure.rs:520`, `crates/loom-session/src/tree.rs:183`, `crates/loom-runtime/src/session/turn_helpers.rs:36`, and `crates/loom-runtime/src/session/recovery/mod.rs:426`.
2. **Tier 4 Security Erasure (`loom-session/src/erasure.rs`, `loom-runtime/src/session/erasure.rs`)**:
   - `redact_tool_result_block` (`erasure.rs:184-198`) sets `failure: None`.
   - `redact_entry_kind` (`erasure.rs:520-522`) sets `error: None` when an `InvocationEnded` entry itself is erased **or** when any erased entry belongs to the same `execution.invocation_id`.
   - `RuntimeSession::erase_for_security` clears cached in-memory `error_evidence`, `FailureLoopGuard` state, capability-health error snippets, and compaction thrash counters.
3. **Turn finalization ordering (`loom-runtime/src/session/turn.rs`)**:
   - Register `(tool_call_id, tool_name)` in `pending_calls` strictly **after** `store.append(assistant)?` succeeds (`turn.rs:688-715`).
   - On `loop_result.is_err()`, run best-effort (`let _ = ...`) flush of `turn_tool_results`, best-effort synthetic closing of `pending_calls` (skipping any `tool_call_id` that already has a live pending `SuspensionRecord` on disk), and best-effort `InvocationEnded { status: Error, error: Some(failure_record) }` — never masking the original error.
   - Apply the same `ToolResult` / `synthetic` / `InvocationEnded` discipline to `crates/loom-coding-agent/src/subagent/child.rs:793, 865, 956` and `crates/loom-runtime/src/session/recovery/suspension.rs:644, 750, 773`.
4. **Nested error truncation (`loom-artifacts/src/lib.rs:172-251`)**:
   - In `truncate_blocks_with_strategy` for `is_error == true`, recursively preserve nested `ToolResult` structures (`tool_call_id`, `tool_name`, `is_error`, `synthetic`, `failure`) and zero-cost `Media` blocks instead of flattening to `Text`.
   - Reserve `EARLIER_OMITTED_MARKER` inside the total character budget, handle the small-budget branch symmetrically for `is_error == true`, and split `remaining` deterministically from the trailing root cause backward across nested `ToolResult`s.
5. **Storage/disk failures**: `AbortTurn` / `HostOnly`; never synthesize fake model messages to represent storage errors; surface recovery state on `resume` / `continue_work`.

### 6. `S3` Error Evidence, Capability Health, Loop Guard, Compaction, and Protocol (`loom-runtime`, `loom-app-server`, `loom-protocol`, `loom-coding-agent`)

1. **`RuntimeErrorEvidenceHook` (`loom-runtime/src/context/error_evidence.rs`)**:
   - Config: `ErrorEvidenceConfig { enabled, max_items: 2, max_tokens: 400, retain_turns: 2 }`.
   - Priority: **`PRIORITY_GOAL - 5` (`95`)** — still inside `S3Category::GoalOrError` (`priority >= 90` in `s3_budget.rs:514`), strictly below real user goals (`100`) so `trim_goal_items_to_budget` (`s3_budget.rs:1049-1054`) always drops `error_evidence` before evicting `ext:goal`.
   - Add `"error_evidence"` to `singleton_dedupe_key` (`s3_budget.rs:472-478`) and emit explicit `dedupe_key` per trust tier.
   - **Trust split**: emit host/provider/runtime failure summaries with `ContextTrust::Trusted`; emit untrusted tool/MCP/extension error text or `hint` as **separate** `ContextItem`s with `ContextTrust::Untrusted` (`source: "tool:<name>"` / `"mcp:<server>"` / `"ext:<id>"`) so `DefaultProvenanceFormatter` wraps them as `trust="untrusted"` and escapes literal `[/context-item]`.
   - `continue_work` recovery notes derive from the latest `FailureRecord` (`kind`, `retryable`, redacted root-cause tail, handle), still overridable by `ContinuationPolicy`.
2. **Capability-health `S3` contributor**:
   - Add non-destructive `runtime_error_summary()` on `CompositeExtensionHost` (do **not** call draining `take_runtime_errors()` at `composite.rs:673`).
   - Maintain a read-only `Arc<Mutex<CapabilityHealthSnapshot>>` updated on MCP state transitions / `rebuild_agent` / extension errors. Gate feeds behind `#[cfg(feature = "mcp")]` and `#[cfg(feature = "extensions")]` so `loom-runtime --no-default-features` and single-feature builds compile cleanly.
   - Emit at most 1 bounded line per unavailable capability; hide internal protocol/auth details.
3. **`FailureLoopGuard` (`loom-runtime/src/context/loop_guard.rs`, breaking rename from `AntiLoop*`)**:
   - Rename `AntiLoopConfig` / `AntiLoopHook` / `PRIORITY_ANTI_LOOP` -> `FailureLoopConfig` / `FailureLoopGuard` / `PRIORITY_LOOP_GUARD`, source `"runtime:loop_guard"`.
   - Error fingerprint: `(tool_name, canonical_args_hash, outcome_class)` where `outcome_class` derives from `ToolFailure.{kind, phase, code}` (normalized first error line when unstructured), excluding full output digest/text. Non-error fingerprint retains `output_digest`. Skips `synthetic == true`.
   - Sliding window (`window_size: 16`) detects interleaved `A-B-A-B` patterns; defaults: `error_threshold: 2`, `non_error_threshold: 4`, `max_nudges: 3`, `escalate_after: 4`, `escalation: NudgeOnly | DenyToModel | Ask | AbortRun`.
   - `Ask` reuses `ToolGate::Ask` (`PermissionBroker`, fail-closed when unset); approval resets that fingerprint's counter.
   - `DenyToModel` returns `ErrorKind::Conflict` / `details.code = "repeated_failure_loop"` (`SideEffectState::NotStarted`).
   - `AbortRun` terminates the current turn with a `FailureRecord` (`origin=Harness`, `disposition=AbortTurn`).
   - **Hook precedence fix**: run `FailureLoopGuard`'s escalation gate at a deterministic harness priority (or let `DenyToModel`/`AbortRun` override earlier extension `Ask` gates in `dispatch.rs`) so extension hooks cannot silently mask loop escalation.
   - Define parallel-batch rule: count completed `ToolResult`s against the window; intra-batch identical calls are evaluated sequentially during preflight.
4. **Active approval timeouts and structured denials (`loom-app-server/src/broker.rs`, `loom-runtime/src/session/recovery/suspension.rs`)**:
   - Spawn `tokio::time::timeout_at` per pending interaction in `ProtocolPermissionBroker` so silent clients expire into `ErrorKind::ApprovalTimeout` + `FailureRecord`.
   - Emit `ErrorKind::UserRejected` on explicit user deny and `ErrorKind::SuspensionExpired` on expired durable suspensions; all map to `OperationOutcomeStatus::Denied` / `SideEffectState::NotStarted`.
5. **Compaction retry, fidelity, and thrash detection (`loom-runtime/src/summarizer.rs`, `loom-runtime/src/session/compaction.rs`, `loom-runtime/src/services.rs`)**:
   - Inject `RetryConfig` via `SessionServices::summarizer` (and update direct callers `crates/loom-coding-agent/src/subagent/{derive_runtime.rs:367, child_lifecycle.rs:192}`); retry transient `429`/`5xx`/transport failures using the Phase 1 `loom-core` retry helper while preserving pre-commit cancellation inside `append_transaction`. On exhaustion, attach `details.compaction_error`.
   - `render_block` outputs `[synthetic]`, `arguments_error`, and `ToolFailure.{kind, code, hint}`. `truncate_summary_text` accounts for both truncation marker and `[handles: ...]` inside `max_chars`.
   - **Cross-turn + intra-turn compaction thrash**: track consecutive compactions whose net token reduction falls below threshold or where the next request immediately re-hits soft/hard limit inside `RuntimeSession` (default threshold `2`); trip `ErrorKind::CompactionThrashing` + `FailureRecord`.
6. **`ContextReport` and terminal failure telemetry (`loom-runtime/src/context/report.rs`, `projector_commit.rs`)**:
   - Add metadata-only fields: `error_evidence_count`, `last_error_kind`, `retry_count`, `loop_nudge_count`, `loop_escalation_count`, `synthetic_tool_result_count`, `compaction_failure_count`, `compaction_thrash_count`.
   - Emit a terminal `ContextReport` (or `DiagnosticSnapshot` + `ContextReportObserver` notification) on pre-content provider errors and compaction failures instead of dropping pending state silently in `CommitTelemetryStream` (`projector_commit.rs:519-528`).
7. **Protocol event propagation (`loom-protocol`, `loom-app-server/src/translate.rs`, `snapshot.rs`, `loom-tui`, `loom-acp`)**:
   - Carry sanitized `ToolFailure` on `ContentBlock::ToolResult` wire events and sanitized `FailureRecord` on `InvocationEnded` / `SessionInfo` snapshots. Never carry internal auth/billing/storage secrets. Update `docs/protocol.md` and `docs/protocol-schema.md` during Phase 5.
8. **Reference host plan-mode decoupling (`loom-coding-agent/src/builtins/plan_ext/`, `permission.rs`)**:
   - Remove `PlanToolLoadoutHook` schema hiding; keep `S0` tool schemas and system prompt byte-stable across plan-mode toggles.
   - `PlanBeforeToolCallHook` returns `ToolGate::Unavailable { state: "plan_mode", reason }` using `call.read_only && call.annotations.read_only_hint && !call.annotations.destructive_hint`; align `permission.rs:396-400` and `subagent/tool_host.rs:512` to the same predicate.
   - Move plan-mode guidance from `S0` to a bounded 1-line `S3` hint. Update `crates/loom-coding-agent/tests/plan_extension.rs:302-307`.

#### Session Lifecycle Reset Matrix

| New Runtime State | `new_session` | `switch_session` (`id != old`) | `switch_leaf` / `fork` | `continue_work` | `compact` | `erase_for_security` |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| `RuntimeErrorEvidenceHook` buffer | Clear | Reload from target log | Re-derive from branch | Retain (feeds recovery note) | Retain `InvocationEnded.error` / summary | **Purge immediately** |
| `FailureLoopGuard` window & counters | Clear | Clear | Clear | Retain | Clear (re-evaluate fresh baseline) | **Purge immediately** |
| `CapabilityHealthSnapshot` | Keep (process-level) | Keep | Keep | Keep | Keep | Purge any session-bound snippets |
| Compaction thrash counter | Clear | Clear | Clear | Reset on meaningful progress | Increment / reset by net gain | **Purge immediately** |
| Turn error / retry counters | Reset per turn | Reset per turn | Reset per turn | Reset per turn | Reset per turn | Reset |

### 7. Implementation Phases and File-Size Decomposition

Because `turn.rs` (990/1000 non-comment lines), `tool_batch.rs` (948/1000), `loop_runner.rs` (900/1000), `s3_budget.rs`, and `projector.rs` are at or near the 1000-line ratchet (`tools/check_file_size.py`), Phase 1 splits helper logic into new modules (`turn_reconcile.rs`, `error_records.rs`, `tool_failure.rs`) before adding behavior.

1. **Phase 1 — Core Contracts, `ToolResult`, `synthetic`, Retry Helper**:
   - `loom-core`: `error.rs`, `message.rs` (incl. `RawContentBlock`/`SerializedContentBlock`), `tool_batch.rs` (split if needed), `tool_exec.rs`, `retry.rs` (attempt-0 empty stream w/ `!attempt_replaced_context`, cancel-race redacted `interrupted_error`, reusable retry helper), `normalize.rs`, `agent/mod.rs:648`, `agent/loop_runner.rs`, `observability.rs` (userinfo + prefixes), `lib.rs` re-exports.
   - All `ToolResult` / `ContentBlock::ToolResult` sites updated cleanly: `loom-runtime/src/session/turn.rs`, `loom-runtime/src/session/recovery/suspension.rs`, `loom-runtime/src/model_rewrite.rs`, `loom-coding-agent/src/subagent/child.rs`, `loom-session/src/erasure.rs` (stub `failure: None`), `loom-session/src/microcompact.rs`, `loom-artifacts/src/lib.rs:293`, `loom-app-server/src/translate.rs`.
   - Wire invariance snapshot tests for Anthropic, OpenAI Chat, OpenAI Responses.
2. **Phase 2 — Durable Error Ledger, Erasure, `S3` Evidence & Recovery**:
   - `loom-session`: `entry.rs` (`InvocationEnded.error`), `erasure.rs` (`error: None` on self/same `invocation_id`), `tree.rs:183`.
   - `loom-runtime`: `session/turn.rs` (split `turn_reconcile.rs`: `pending_calls` after assistant append, suspension guard, best-effort backfill & `InvocationEnded.error`), `session/turn_helpers.rs:36`, `session/recovery/mod.rs:426`, `session/erasure.rs`, `session/mutations.rs`, `session/extensions.rs`, `context/error_evidence.rs`, `context/s3_budget.rs` (`singleton_dedupe_key` + priority `95`), capability-health snapshot (`loom-ext-host/src/composite.rs` + `#[cfg]` gates).
3. **Phase 3 — `ToolGate::Unavailable`, `FailureLoopGuard`, Approvals & Plan Mode**:
   - `loom-core/src/hooks/{decisions,dispatch}.rs`, `loom-core/src/tool_exec.rs`, `loom-core/src/tool_batch.rs`, `loom-ext`, `loom-ext-host`, `loom-script`, `loom-ext-rpc`, `loom-testing/src/extension_conformance.rs`.
   - `loom-runtime/src/context/loop_guard.rs` (rename from `anti_loop.rs`, update `lib.rs`, `context/mod.rs`, `session/build.rs`, `session/hooks.rs`, `session/mod.rs`, and dependent tests in `loom-secondary-host`, `loom-embed`, `loom-evals`, `loom-providers`).
   - `loom-app-server/src/broker.rs` (active `timeout_at` + `ApprovalTimeout` / `UserRejected`), `loom-runtime/src/session/recovery/suspension.rs` (`SuspensionExpired`).
   - `loom-coding-agent/src/builtins/plan_ext/*`, `permission.rs:396-400`, `subagent/tool_host.rs:512`, `tests/plan_extension.rs`.
4. **Phase 4 — Provider Classification, Compaction, Nested Truncation & Protocol**:
   - `loom-providers`: `shared.rs`, `errors.rs`, `retry_after.rs`, `transport.rs`, `hooks.rs`, `auth.rs:612`, `anthropic/{stream,count_tokens}.rs`, `openai/chat/stream.rs`, `openai/responses/stream/{mod,events}.rs`, `catalog/mod.rs:670`.
   - `loom-runtime`: `summarizer.rs`, `services.rs:909`, `session/compaction.rs` (thrash counter), `context/{report,projector_commit}.rs`; `loom-coding-agent/src/subagent/{derive_runtime,child_lifecycle}.rs`.
   - `loom-artifacts/src/lib.rs` (recursive `is_error == true` truncation).
   - `loom-protocol`, `loom-app-server/src/{translate,runtime/snapshot}.rs`, `loom-tui`, `loom-acp`.
5. **Phase 5 — Evals, Secondary-Host Proof & Docs**:
   - `loom-evals` new offline scenarios (behavior-named tests only, no phase/slice/version labels).
   - `loom-secondary-host` enable/replace/disable tests for `ErrorEvidenceHook`, `FailureLoopGuard`, retry policy, `ToolGate::Unavailable`, and capability health without `loom-coding-agent`.
   - Update `docs/protocol.md`, `docs/protocol-schema.md`, and promote `docs/context-engineering.md` / `docs/zh/context-engineering.md` sections from proposed to implemented once landed.

## Alternatives considered

- **Keep `ErrorKind` closed and encode new errors solely in `details.code`**: rejected because callers, UI, evals, and secondary hosts need exhaustive typed matching, and breaking contracts are explicitly acceptable here.
- **Keep `AntiLoop*` aliases and `"runtime:anti_loop"`**: rejected in favor of a clean breaking rename to `FailureLoopGuard` / `"runtime:loop_guard"` per repository policy against unrequested compatibility shims.
- **Map Anthropic `model_context_window_exceeded` uniformly to `StopReason::MaxTokens` or uniformly to `ContextOverflow`**: rejected because pre-content overflow can safely `CompactAndRetry`, while post-content overflow must preserve partial output and reject partial tool calls instead of discarding the stream.
- **Have `x-should-retry: false` block 401 refresh and `ContextOverflow` compaction**: rejected because that header instructs clients not to blindly resend the identical request, not to refuse state-changing recovery.
- **Block model-initiated re-calls after `SideEffectState::Unknown` by default**: rejected because guessing which tool serves as a valid "state check" is domain-specific; harness/recovery auto-replay stays strictly banned while hosts may add stricter `before_tool_call` rules.
- **Reuse `CompositeExtensionHost::take_runtime_errors()` for capability health**: rejected because draining starves host diagnostics and causes `S3` hints to flicker off after one request.

## Acceptance criteria

- Every environment error produces a redacted, bounded `FailureRecord` with explicit `origin`, `kind`, `phase`, `retryable`, `disposition`, `side_effect`, and `visibility`, routed per the matrix above.
- Provider wire snapshots (Anthropic, OpenAI Chat, OpenAI Responses) and prefix-cache simulation remain byte-identical with `ToolFailure` / `synthetic` populated.
- All harness-generated placeholder tool results carry `synthetic: true` identically in memory, JSONL, `turn.rs`, `child.rs`, and `suspension.rs`; real tool failures carry `synthetic: false` and `failure: Some(...)`.
- Tier 4 `erase_for_security` scrubs `ToolResult.failure`, `InvocationEnded.error` (self and matching `invocation_id`), and in-memory `error_evidence` / `FailureLoopGuard` / thrash caches.
- `ErrorEvidenceHook` sits strictly below `PRIORITY_GOAL` (real goals survive tight `S3` budgets), separates `Trusted` vs `Untrusted` envelopes via `DefaultProvenanceFormatter`, and escapes literal `[/context-item]`.
- `stream_protocol_error` split ensures zero-content `refusal`/`sensitive`/`content_filter`/`response.cancelled` are never retried, while pre-content EOF/invalid-SSE and attempt-0 empty streams (when `!attempt_replaced_context`) are retried.
- `429` explicit quota exhaustion stays `QuotaExhausted` even with `Retry-After`; `x-should-retry: false` blocks identical-request retries while allowing single-shot 401 refresh and `ContextOverflow` compaction; OpenAI Go-duration and Anthropic RFC 3339 reset headers parse cleanly from raw `HeaderMap`.
- `ToolGate::Unavailable` passes 3-runtime parity tests (Native, Lua, RPC) without panicking; plan-mode toggle keeps `S0` tool schemas and system digest byte-stable with zero epoch switch and enforces `read_only && read_only_hint && !destructive_hint`.
- `ProtocolPermissionBroker` actively expires silent approvals with `ErrorKind::ApprovalTimeout`; explicit denies emit `UserRejected`; expired suspensions emit `SuspensionExpired`.
- `ProviderSummarizer` retries transient failures, preserves `[synthetic]`, `arguments_error`, and `ToolFailure` metadata within `max_chars`; nested `is_error == true` artifact truncation preserves structure; cross-turn and intra-turn compaction thrash trips `ErrorKind::CompactionThrashing`.
- `ContextReport` exposes all error/retry/loop/synthetic/compaction counters including on failed/aborted turns.
- `loom-protocol` / `loom-app-server` / `loom-tui` / `loom-acp` carry and handle sanitized `ToolFailure` and `InvocationEnded.error`.
- `loom-secondary-host` enables, replaces, and disables every new policy without `loom-coding-agent`, and `loom-runtime` passes `--no-default-features`, single-feature (`mcp`, `extensions`), and `--all-features` builds.
- `python3 tools/check_changes.py --all` passes (`fmt`, `clippy`, `test`, `check_file_size.py`, `check_boundaries.py`, `verify_agent_notes.py`, tool tests).

## Risks

- **Breaking-contract blast radius**: expanding `ErrorKind`, renaming `AntiLoop*`, changing `ToolResult` / `AgentEvent::ToolExecutionEnd`, changing `InvocationEnded`, and extending `loom-protocol` affect many crates and external hosts. Mitigate by freezing Phase 1 types in `loom-core` before downstream phases and keeping every phase independently green.
- **File-size ratchet**: `turn.rs`, `tool_batch.rs`, `loop_runner.rs`, `s3_budget.rs`, and `projector.rs` are near or over 1000 non-comment lines; failing to extract modules first will stall Phase 1/2 CI gates.
- **Prefix-cache regression from error-text formatting**: prefixing `error[<kind>]` onto `ToolResult.content` is intentional once at creation time (before the `S2` block is frozen), but must never change retroactively across requests or during `normalize_request_messages`.
- **Cross-session leakage or stale lockouts**: stateful `FailureLoopGuard` counters, `error_evidence` buffers, and thrash counters can leak across sessions if any reset seam (`new_session`, `switch_session`, `switch_leaf`, `fork`, `erase_for_security`) is missed. Enforce via dedicated lifecycle tests in `loom-secondary-host`.
- **Active approval timer leaks**: `tokio::time::timeout_at` tasks in `ProtocolPermissionBroker` must abort/drop cleanly on resolution, turn cancellation, or shutdown to avoid leaked tasks or spurious `ApprovalTimeout` emissions.
- **Context-engineering doc drift**: `docs/context-engineering.md` and `docs/zh/context-engineering.md` carry proposed sections until Phase 5 lands; update status tags atomically with the final phase.
