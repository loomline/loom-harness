# Agent Note: Environment error handling

Status: implemented

## Problem

Before this design shipped, `loom-harness` had partial error primitives (`ErrorKind`, `ErrorPhase`, `OperationOutcomeStatus::Interrupted { outcome_unknown }`, `SuspensionRequest`, approval auditing, subagent failure notifications, extension diagnostics, and Tier 4 security erasure), but lacked a unified error record, explicit disposition routing, recoverable context evidence, and consistent failure semantics across layers:

1. **Structured tool errors were discarded before context or JSONL.** `tool_result_block`, `turn.rs`, `child.rs`, and `suspension.rs` copied only `content`/`is_error` and dropped structured error metadata.
2. **`synthetic` tagging was inconsistent across interruption paths.** Only `normalize.rs` emitted `synthetic: true`; batch, turn, child, and suspension interruption paths emitted `synthetic: false`.
3. **Model and run failures did not enter recoverable context or durable records.** `InvocationEnded` stored only status, and `S3` had priority rules for `"error_evidence"` with no production contributor.
4. **Anti-loop detection was narrow and advisory-only.** It hashed `output_digest` on errors, detected only consecutive identical calls (missing interleaved `A-B-A-B`), and had no nudge budget or escalation.
5. **Temporary tool unavailability was missing; plan mode mutated `S0`.** Hiding non-read-only tools via `ToolLoadout` and mutating `S0` sections invalidated prompt caches on mode toggle.
6. **Provider classification, retry, and header parsing had gaps.** Attempt-0 empty streams were unretried; `stream_protocol_error` conflated transport faults with terminal semantic stops; Anthropic `model_context_window_exceeded` fell through; response headers beyond `Retry-After` were ignored; and `ProviderSummarizer` bypassed retry.
7. **Truncation, finalization, approval timeouts, and telemetry lost evidence.** Nested error results flattened to `Text`, turn errors exited before flushing/backfilling `pending_calls`, approval deadlines were checked only lazily on `interaction/resolve`, and `ContextReport` dropped pre-content errors.

## Decision

`loom-harness` uses a single, typed, pluggable error architecture spanning `loom-core`, `loom-providers`, `loom-session`, `loom-artifacts`, `loom-runtime`, `loom-protocol`, `loom-app-server`, `loom-tui`, `loom-acp`, and `loom-coding-agent`.

### 1. Principles and Invariants

1. **Errors are typed context facts**: real tool failures, harness interruptions, provider failures, and policy denials retain explicit origin, kind, phase, retryability, and side-effect state.
2. **Route first, format second**: every failure maps to an `ErrorDisposition` before rendering text for the model or user.
3. **Structured metadata stays off provider wire**: provider encoders emit only `content` + `is_error` (plus `tool_name` where configured); `ToolFailure` never enters provider wire bytes or prefix-cache digests.
4. **Bounded, non-erased evidence**: `S0`/`S1` contain zero dynamic error state; `S2` holds call-bound results with `ToolFailure` (`synthetic: false` for real tool failures, `synthetic: true` for harness placeholders); `S3` holds only active, bounded error/health/mode/loop items.
5. **Side-effect uncertainty beats retries**: non-read-only calls that entered execution and failed, timed out, or cancelled without explicit confirmation default to `SideEffectState::Unknown` and are never automatically replayed by harness/recovery code.
6. **Composable and domain-agnostic**: every policy is optional, replaceable, or disableable by secondary hosts without `loom-coding-agent`.
7. **Erasure and provenance stay fail-closed**: Tier 4 security erasure scrubs `ToolResult.failure`, `InvocationEnded.error`, and in-memory error/loop/thrash caches; untrusted MCP/extension error text never enters a `Trusted` `S3` envelope.

### 2. Unified Error Taxonomy and Core Contracts (`loom-core`)

`loom-core` defines and re-exports the canonical error contracts ([lib.rs](../../../../crates/loom-core/src/lib.rs)):

- **All 8 new `ErrorKind` variants**: `ToolUnavailable`, `CompactionThrashing`, `PolicyUnavailable`, `ContentFiltered`, `ApprovalTimeout`, `UserRejected`, `SuspensionExpired`, and `BudgetExhausted` (distinct from billing `QuotaExhausted`).
- **`ErrorPhase::{Policy, Budget}`** alongside the existing phases.
- **`LoomError`** extended with optional `request_id` and `attempts` metadata (preserving `Display` as `message` only).
- **Failure dimensions and records**: `FailureOrigin`, `ErrorDisposition`, `SideEffectState`, `ErrorVisibility`, `ToolFailure`, and `FailureRecord` (constructed via `FailureRecord::from_error(...)` with `redact_text` / `redact_json` scrubbing URL userinfo and credential prefixes before persistence, `S3` projection, or wire emission).
- **`ToolResult.{synthetic, failure}`** and matching fields on `ContentBlock::ToolResult`: preserves raw text in `content` while carrying structured metadata in `failure`. Shared builders keep in-memory events and JSONL identical. Provider encoders ignore `failure` and `synthetic`, preserving wire bytes and prompt-cache keys.
- **`ToolGate::Unavailable { state, reason }`** ([dispatch.rs](../../../../crates/loom-core/src/hooks/dispatch.rs), [tool_exec.rs](../../../../crates/loom-core/src/tool_exec.rs)): converts to `ErrorKind::ToolUnavailable` with `SideEffectState::NotStarted` and keeps `S0` tool schemas stable across mode changes. Propagated across native, Lua, and RPC extension runtimes.
- **Conservative `SideEffectState` and `OperationOutcomeStatus`**: preflight rejections (`Permission`, `PolicyUnavailable`, `ToolUnavailable`, `ApprovalTimeout`, `UserRejected`, `SuspensionExpired`) yield `NotStarted` and `OperationOutcomeStatus::Denied`; non-read-only in-body failures without explicit outcome yield `Unknown` and are never auto-replayed.
- **Reusable async retry helper (`retry_with_backoff`)** ([retry.rs](../../../../crates/loom-core/src/retry.rs)): shared by `RetryMiddleware` and `ProviderSummarizer`. Attempt-0 empty streams are retried only when `!cancel.is_cancelled() && !attempt_replaced_context`. Cancel-vs-error races preserve `ErrorKind::Cancelled` with a redacted, bounded `details.interrupted_error` summary.

### 3. Provider Classification and `RetryHeaders` (`loom-providers`)

- **Split stream errors**: `stream_protocol_error` is split into retryable pre-content `stream_transport_error` (`Upstream`, `phase=Stream`), non-retryable `stream_content_filtered_error` (`ContentFiltered`), and non-retryable `stream_terminal_error` (`Upstream`).
- **Anthropic `model_context_window_exceeded`**: zero-content overflow emits `ContextOverflow` for `CompactAndRetry`; post-content overflow maps to `StopReason::MaxTokens` to preserve partial output and answer partial tool calls synthetically.
- **`RetryHeaders` from raw `HeaderMap`** ([retry_after.rs](../../../../crates/loom-providers/src/retry_after.rs), [errors.rs](../../../../crates/loom-providers/src/errors.rs), [transport.rs](../../../../crates/loom-providers/src/transport.rs)): quota/billing/spend-cap tokens force `QuotaExhausted` (`retryable=false`) even when `Retry-After` is present; `x-should-retry: false` blocks identical-request transient retries while still allowing state-changing single-shot 401 refresh and `ContextOverflow` compaction; delay order checks `retry-after-ms`, `Retry-After`, then vendor reset headers (OpenAI Go-duration and Anthropic RFC 3339 / epoch timestamps); `request_id` populates from `x-request-id` / `request-id`.

### 4. Durable Ledger, Tier 4 Erasure, Finalization, and Truncation (`loom-session`, `loom-runtime`, `loom-artifacts`)

- **`EntryKind::InvocationEnded.error: Option<FailureRecord>`** (`#[serde(default, skip_serializing_if = "Option::is_none")]`) keeps existing schema v2 records compatible.
- **Tier 4 security erasure**: redacts `ToolResult.failure` to `None`, clears `InvocationEnded.error` on erased entries and entries sharing the same `execution.invocation_id`, and purges in-memory error-evidence, `FailureLoopGuard`, capability-health snippet, and compaction-thrash state.
- **Turn finalization** ([turn.rs](../../../../crates/loom-runtime/src/session/turn.rs)): registers `pending_calls` strictly after assistant append succeeds; on `loop_result.is_err()`, performs best-effort flush of `turn_tool_results`, best-effort synthetic closing of `pending_calls` (skipping live pending suspensions), and best-effort `InvocationEnded { status: Error, error: Some(failure_record) }`.
- **Nested error truncation** (`loom-artifacts`): recursively preserves nested `ToolResult` structures (`tool_call_id`, `tool_name`, `is_error`, `synthetic`, `failure`) and zero-cost `Media` blocks when `is_error == true` instead of flattening to `Text`.

### 5. `S3` Evidence, Loop Guard, Approval Timeouts, Summarizer, and Protocol

- **`RuntimeErrorEvidenceHook`** ([error_evidence.rs](../../../../crates/loom-runtime/src/context/error_evidence.rs)): runs at **`PRIORITY_ERROR_EVIDENCE = 90`** (`ContextItem::PRIORITY_GOAL - 10`), strictly below real goals (`100`) so user goals survive tight `S3` budgets, with tail-batch attribution per [Context management and cache stability](./2026-12-29-context-management-and-cache-stability.md). Splits `ContextTrust::Trusted` host/provider summaries from `ContextTrust::Untrusted` tool/MCP/extension snippets wrapped by `DefaultProvenanceFormatter`.
- **Capability-health `S3` contributor**: uses a non-destructive read-only snapshot (`CompositeExtensionHost::runtime_error_summary()` plus MCP state transitions), gated behind `#[cfg(feature = "mcp")]` and `#[cfg(feature = "extensions")]`.
- **`FailureLoopGuard`** ([loop_guard.rs](../../../../crates/loom-runtime/src/context/loop_guard.rs)): replaces `AntiLoop*` with sliding-window detection (including interleaved `A-B-A-B`), error fingerprinting on `(tool_name, canonical_args_hash, outcome_class)`, nudge budgets, and `NudgeOnly | DenyToModel | Ask | AbortRun` escalation.
- **Active approval timeouts** (`loom-app-server`): `ProtocolPermissionBroker` actively expires silent approvals with `ErrorKind::ApprovalTimeout`; explicit denies emit `UserRejected`; expired durable suspensions emit `SuspensionExpired`.
- **Warm-cache summarizer retry and thrash detection** ([summarizer.rs](../../../../crates/loom-runtime/src/summarizer.rs)): shares `retry_with_backoff`, preserves `[synthetic]`, `arguments_error`, and `ToolFailure` metadata within `max_chars`, aligns with warm-cache summarization per [Context management and cache stability](./2026-12-29-context-management-and-cache-stability.md), and trips `ErrorKind::CompactionThrashing` when repeated compactions fail to achieve net reduction.
- **`ContextReport` telemetry** ([report.rs](../../../../crates/loom-runtime/src/context/report.rs), [projector_commit.rs](../../../../crates/loom-runtime/src/context/projector_commit.rs)): records error, retry, loop, synthetic, and compaction-failure/thrash counters, including on pre-content provider errors and compaction failures.
- **Protocol, TUI, and `loom-acp` parity**: `loom-protocol` / `loom-app-server` / `loom-tui` carry sanitized `ToolFailure` and `InvocationEnded.error` error cards. `loom-acp` ([app_client.rs](../../../../crates/loom-acp/src/app_client.rs), [mapper.rs](../../../../crates/loom-acp/src/mapper.rs)) surfaces sanitized `ToolResult.{synthetic, failure}` in `raw_output` and `SessionInfo.last_error` via `EventMapper` and resync snapshots.
- **Reference host plan mode** (`loom-coding-agent`): removes `PlanToolLoadoutHook` schema hiding so `S0` stays byte-stable across plan-mode toggles, returns `ToolGate::Unavailable` for disallowed calls using `read_only && read_only_hint && !destructive_hint`, and moves plan-mode guidance to a bounded `S3` hint.

## Alternatives considered

- **Keep `ErrorKind` closed and encode new errors solely in `details.code`**: rejected because callers, UI, evals, and secondary hosts need exhaustive typed matching.
- **Keep `AntiLoop*` aliases and `"runtime:anti_loop"`**: rejected in favor of a clean breaking rename to `FailureLoopGuard` / `"runtime:loop_guard"` with no compatibility shims.
- **Map Anthropic `model_context_window_exceeded` uniformly to `StopReason::MaxTokens` or uniformly to `ContextOverflow`**: rejected because pre-content overflow can safely `CompactAndRetry`, while post-content overflow must preserve partial output and reject partial tool calls instead of discarding the stream.
- **Have `x-should-retry: false` block 401 refresh and `ContextOverflow` compaction**: rejected because that header forbids blindly resending the identical request, not state-changing recovery.
- **Block model-initiated re-calls after `SideEffectState::Unknown` by default**: rejected because guessing which tool serves as a valid state check is domain-specific; harness/recovery auto-replay stays banned while hosts may add stricter `before_tool_call` rules.
- **Reuse `CompositeExtensionHost::take_runtime_errors()` for capability health**: rejected because draining starves host diagnostics and causes `S3` hints to flicker off after one request.

## Consequences

- **Benefits:**
  - Every environment failure produces a redacted, bounded `FailureRecord` with explicit disposition, side-effect state, and visibility without leaking structured metadata onto provider wire bytes or breaking prefix caches.
  - `S0` stays stable across mode toggles (`ToolGate::Unavailable`), Tier 4 erasure scrubs structured error state everywhere, and silent approvals expire actively instead of stalling turns.
  - Secondary hosts can enable, replace, or disable `RuntimeErrorEvidenceHook`, `FailureLoopGuard`, retry policy, `ToolGate::Unavailable`, and capability health without `loom-coding-agent`.
  - Protocol, TUI, and ACP clients receive consistent sanitized failure metadata and `last_error` state on live events and resync snapshots.
- **Costs and trade-offs:**
  - Breaking contract updates (`ErrorKind` variants, `ToolResult.{synthetic, failure}`, `FailureLoopGuard`, `InvocationEnded.error`) required coordinated updates across workspace crates.
  - Stateful `FailureLoopGuard`, `error_evidence`, and compaction-thrash state must stay strictly wired into session reset, branch switch, fork, and security-erasure lifecycles.
  - Active approval timers must cancel cleanly on resolution, turn cancellation, and shutdown to prevent spurious `ApprovalTimeout` emissions.

## Verification

- `crates/loom-runtime/tests/loop_guard_lifecycle.rs` and `crates/loom-runtime/tests/security_erasure.rs`: loop guard reset matrix, escalation, and Tier 4 scrubbing of `ToolResult.failure` / `InvocationEnded.error` / in-memory caches.
- `crates/loom-runtime/src/context/s3_budget_tests.rs` and `crates/loom-runtime/src/context/loop_guard_tests.rs`: `PRIORITY_ERROR_EVIDENCE` ordering below goals, trust separation, and interleaved loop detection.
- Provider, core, protocol, TUI, ACP, and secondary-host test suites cover `RetryHeaders`, `stream_protocol_error` split, attempt-0 empty stream retry, `ToolGate::Unavailable` 3-runtime parity, `raw_output` / `last_error` ACP parity, and full disable/replace without `loom-coding-agent`.

## Related

- [Context management and cache stability](./2026-12-29-context-management-and-cache-stability.md)
- [Context engineering system](./2026-12-23-context-engineering-system.md)
- [System Optimization Roadmap](../../proposed/architecture/2026-12-23-system-optimization-roadmap.md)
