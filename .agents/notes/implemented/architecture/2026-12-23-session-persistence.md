# Agent Note: Session Persistence and Recovery

Status: implemented

## Problem

`loom-harness` already had a durable session skeleton: schema v2 JSONL entries and branch projection in `loom-session`, transactional store methods, resume in `loom-runtime`, durable pending interactions and a derived app-server event journal, content-addressed blobs, subagent records, and extension job records. The pieces were not yet a closed durability and recovery contract.

The concrete gaps interacted:

- Tool results were buffered until the end of a batch and committed as one tool message, so a crash lost successful sibling results and later normalization labeled every unresolved call as interrupted.
- The app-server emitted and journaled a user message before the session log accepted the input and kept a memory-only pending overlay; a crash or rejection in that window produced a snapshot that disagreed with the canonical log.
- A second connection loading a session rejected pending interactions belonging to a live runtime, while a plain runtime resume did not clean them up; session runtime ownership was per connection rather than server-wide.
- `log_epoch` and event `seq` lived beside the session log rather than on a canonical commit, so replay could drift from the truth.
- `FileSessionStore` wrote an entry and a separate leaf record without a cross-process lock or an atomic commit marker; non-Unix targets had a no-op lock stub.
- Extension job recovery used an unstable branch identity and could swallow write failures; background subagent records could remain `running` forever after a process died.

Conversation durability and execution durability are different contracts. A durable message log does not say whether an external side effect happened; a tool result does not say which branch a user was editing. Recovery must reconstruct conversation facts deterministically and decide execution explicitly instead of replaying the agent loop.

## Decision

`loom-harness` uses one canonical append-only session log with atomic commits, explicit writer ownership, and disposable projections, as specified in [Session Persistence Architecture](../../../../docs/session-persistence.md) and its [Chinese translation](../../../../docs/zh/session-persistence.md), aligned with [System Optimization Roadmap](../../proposed/architecture/2026-12-23-system-optimization-roadmap.md) (`C11`–`C14`).

- **Atomic commit protocol and cross-platform locking (`C12`).** `CURRENT_SCHEMA_VERSION` stays `2` and `PROTOCOL_VERSION` stays `1`, amended cleanly in place. Logical commits write immutable records plus branch head, monotonic `CommitSeq`, and `writer_epoch` under one atomic `CommitRecord` envelope (`DurabilityLevel::{Process, PowerLoss}`). Only committed records are visible; trailing partial commits are discarded on open, and corruption behind a commit fails closed. Cross-process single-writer locking in `crates/loom-session/src/store/lock.rs` uses `std::fs::File::try_lock()` and `File::unlock()` across Unix and Windows (no `unsafe` `libc::flock`, no non-Unix no-op stub), mapping contention to `session_active` and stale epochs to `writer_fenced`.
- **Required authoritative interaction correlation (`C12`).** `InteractionResolveParams` requires non-optional `invocation_id`, `operation_id`, `attempt`, and `argument_digest` alongside `session_id` and `interaction_id`. `ProtocolPermissionBroker` populates non-empty authoritative correlation on both `request_approval` and `ask_user_input`, `suspension_to_pending_interaction` supplies canonical digests for all suspension kinds, and `verify_interaction_correlation` fails closed on missing, blank, or mismatched correlation fields. `loom-app-client`, `loom-tui`, and `loom-acp` fail closed if correlation fields are absent.
- **Explicit identity and recovery entries (`C13`, `C14`).** Sessions, stable branches, logical operations, attempts, invocations, and interactions use the identities defined by [Execution Context](2026-12-23-execution-context.md). `CommitSeq` unifies `StateDelta.base_revision` and protocol `expected_revision`. Canonical entries include `SecurityErasure` (Tier 4 erasure with blob preflight and redaction in place), `PermissionMode`, and `InvocationEnded.error` (structured `FailureRecord`, redacted and filtered for `AuditOnly` on wire snapshots). Suspension resume reuses the same logical `invocation_id` and `operation_id` with a new `attempt`; crash `continue_work` closes an abandoned invocation as `Interrupted` and creates a new `invocation_id` linked via `parent_invocation_id` and `root_invocation_id`.
- **Post-commit write path (`C11`, `C14`).** Input admission follows `input.transform -> input.claim -> atomic PowerLoss commit of InvocationStarted + user message`. `loom-app-server` no longer eagerly emits `MessageStart`/`MessageEnd` or populates memory-only `pending_user_messages` for initial prompts or follow-ups; `RuntimeSession::run_turn_inner` buffers the user `MessageStart` envelope until `commit_batch` succeeds, so rejected, claimed, or fenced prompts emit zero fabricated user message events. Tool operations commit `OperationIntent` (carrying each tool's real `Tool::replay_safety()`, forwarded through `TimeoutTool`, `GuardedTool`, `DisambiguatedTool`, and `LeaseScopedTool`, with `McpToolAdapter` explicitly remaining `NotReplaySafe`) in batch source order after preflight validation and permission binding, and per-call `OperationOutcome` as each call settles through `OperationCommitPort` at the loop/batch boundary.
- **Ownership and pure projections.** Server-level ownership coordinates subscribers per session. `ModelProjection`, `ClientProjection`, and `AuditProjection` (`project_model`, `project_client`, `project_audit`) are pure functions over the canonical log; snapshots carry `commit_seq`, `writer_epoch`, and `branch_id`.
- **Explicit recovery modes and `ContinuationPolicy` (`C14`).** `read_only`, live attach, `resume_load`, and `continue_work` are distinct operations. Cold `resume_load` validates projections, closes orphan intents as `Interrupted { outcome_unknown: true }`, and collects pending suspensions with zero automatic tool or model execution. `RuntimeSession::continue_work` enforces `ContinuationPolicy.max_restarts` (when non-zero) against prior `continue_work` invocations in the logical root lineage, and when `allow_replay_safe_retry` is `true`, validates every eligible interrupted/orphan `ReplaySafe` intent (tool availability, current `Tool::replay_safety()`, canonical `argument_digest`, live `PermissionPolicy` + `ApprovalAuditEvent`) before executing retries with `attempt + 1` and the committed idempotency key.
- **Cross-document contracts.** Approval, background task, subagent, state, and handle details remain owned by [Approval System](../../proposed/architecture/2026-12-23-approval-system.md), [Background Tasks](2026-12-23-background-tasks.md), [Subagent System](2026-12-23-subagent-system.md), and [Execution Context](2026-12-23-execution-context.md); this note owns the log, commit, ownership, and recovery boundary.

## Alternatives considered

- **Make SQLite the canonical store.** Rejected: it would reverse the existing JSONL source-of-truth decision and make sessions less inspectable and host-portable. SQLite remains an optional rebuildable index.
- **Keep bare JSONL append with a trailing leaf record.** Rejected: entry and head can tear, multi-record commits are not atomic, and committed vs uncommitted tails are ambiguous.
- **Replay agent code or resume the old tool stack.** Rejected: extension generations, model sampling, and environment state are not deterministic; continued work must be a new invocation after validation.
- **Optimistic multi-writer sessions.** Rejected for the default contract: concurrent writers complicate callbacks, branch heads, and stale recovery. A host can expose its own optimistic model through the store seam if it needs one.
- **Automatic continuation on every resume.** Rejected: resume must be free of hidden model spending and side effects. Continuation is an explicit host policy.
- **Exactly-once external effects.** Rejected: a local log cannot guarantee external side effects happen once. The contract records intent and uncertainty and requires stable idempotency keys at tools whose external systems support them.

## Consequences

- Every host store implementation reproduces the `CommitRecord` envelope, monotonic `CommitSeq`, and writer-fencing semantics, validated by shared conformance tests across memory, file, and secondary-host stores.
- Two commits per tool operation increase I/O on fast tools, controlled through batch grouping and `DurabilityLevel::{Process, PowerLoss}` while keeping side-effect intents and terminal outcomes power-loss durable.
- Removing eager pre-commit user message emission means clients observe initial user prompts strictly after canonical commit succeeds; wake turns representing already-persisted backend entries retain explicit wake emission.
- Requiring correlation fields on `interaction/resolve` rejects legacy uncorrelated resolves with structured `INVALID_PARAMS` errors across server, client, TUI, and ACP.
- `ContinuationPolicy.max_restarts == 0` retains unlimited semantics so callers using `ContinuationPolicy::default()` are unaffected; opting into `max_restarts > 0` or `allow_replay_safe_retry: true` enforces strict fail-closed budgets, digest checks, and live policy re-evaluation.
- Secondary hosts can replace the store, lease provider, recovery policy, clock, and approval recorder, and disable persistence or extensions without `loom-coding-agent`.

## Verification

- `loom-session` store/lock/erasure/projection tests cover atomic `CommitRecord` visibility, crash-tail truncation, mid-file corruption rejection, `File::try_lock()` cross-process contention, `SecurityErasure` atomicity, and the three pure projections.
- `loom-core`, `loom-policy`, `loom-ext-host`, `loom-runtime`, and `loom-coding-agent` tests cover `Tool::replay_safety()` forwarding through wrappers (`TimeoutTool`, `GuardedTool`, `DisambiguatedTool`, `LeaseScopedTool`), write-ahead `OperationIntent`/`OperationOutcome` commits, `resume_load` zero auto-execution, and `continue_work` `max_restarts` and opt-in `ReplaySafe` retry policy/digest enforcement.
- `loom-protocol` schema validation (`docs/protocol/schema.json`) and `loom-app-server`, `loom-app-client`, `loom-tui`, and `loom-acp` tests verify required `C12` correlation fields on `interaction/resolve` (rejecting missing or mismatched values) and post-commit user message emission (zero fabricated events on pre-commit rejection/claim/fencing).
- Verified with `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets --all-features -- -D warnings`, targeted workspace tests, `python3 tools/check_file_size.py`, `python3 tools/check_boundaries.py`, and `python3 tools/verify_agent_notes.py`.

## Deferred

- Retiring `crates/loom-app-server/src/journal.rs`: kept as a stable durable event cursor alongside the canonical log rather than removing it in this phase.
- Optional rebuildable SQLite derived index for large-workspace session listing and search.
