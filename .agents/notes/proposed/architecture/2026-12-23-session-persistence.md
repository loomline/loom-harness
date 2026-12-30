# Agent Note: Session Persistence and Recovery

Status: proposed

## Problem

`loom-harness` already has a durable session skeleton: schema v2 JSONL entries and branch projection in `loom-session`, transactional store methods, resume in `loom-runtime`, durable pending interactions and a derived app-server event journal, content-addressed blobs, subagent records, and extension job records. The pieces are not yet a closed durability and recovery contract.

The concrete gaps interact:

- Tool results are buffered until the end of a batch and committed as one tool message, and an early error or abort can skip pairing completion, so a crash loses successful sibling results and later normalization labels every unresolved call as interrupted.
- The app-server emits and journals a user message before the session log accepts the input and keeps a memory-only pending overlay; a crash in that window produces a snapshot that disagrees with the canonical log.
- A second connection loading a session rejects pending interactions belonging to a live runtime, while a plain runtime resume does not clean them up at all; session runtime ownership is per connection rather than server-wide.
- `log_epoch` and event `seq` live beside the session log rather than on a canonical commit, so replay can drift from the truth.
- `FileSessionStore` writes an entry and a separate leaf record without a cross-process lock or an atomic commit marker; schema v2 adds record variants without a reader-compatibility rule.
- Extension job recovery uses an unstable branch identity and can swallow write failures; background subagent records can remain `running` forever after a process dies.

Conversation durability and execution durability are different contracts. A durable message log does not say whether an external side effect happened; a tool result does not say which branch a user was editing. Recovery must reconstruct conversation facts deterministically and decide execution explicitly instead of replaying the agent loop.

## Proposal

Adopt one canonical append-only session log with atomic commits, explicit writer ownership, and disposable projections, as specified in [Session Persistence Architecture](../../../../docs/session-persistence.md) and its [Chinese translation](../../../../docs/zh/session-persistence.md), aligned with [System Optimization Roadmap](2026-12-23-system-optimization-roadmap.md) (`C11`–`C14`).

- **Commit protocol (`C12`).** `CURRENT_SCHEMA_VERSION` stays `2` and `PROTOCOL_VERSION` stays `1`, both amended cleanly in place (with a minimal offline reader/converter for pre-envelope local dev logs, no artificial version bumps or optional-field workarounds). A logical commit writes immutable records plus branch head, `commit_seq`, and `writer_epoch` under one atomic `Commit` marker. Only committed records are visible; a trailing partial commit is discarded on open, and corruption behind a commit fails closed. Migrations are atomic temp-write and rename. Durability levels distinguish process-crash visibility from power-loss durability.
- **Explicit identity (`C13`, `C14`).** Sessions, stable branches, logical operations, attempts, invocations, and interactions use the identities defined by [Execution Context](../../implemented/architecture/2026-12-23-execution-context.md). `CommitSeq` unifies `StateDelta.base_revision` and protocol `expected_revision`, replacing path-index revisions; branch identity never derives from the most recent entry. Suspension resume (resolving `ConfirmationRequired` / `CredentialRequired` / `UserInput`) reuses the same logical `invocation_id` and `operation_id` with a new `attempt`. Crash continuation (`Continue work`) after closing an abandoned invocation as `Interrupted` creates a new `invocation_id` linked via `parent_invocation_id` / `root_invocation_id`.
- **Write path (`C11`, `C14`).** Input admission follows `input.transform -> input.claim -> commit admission` (claimed inputs acknowledge without persisting a model-bound turn). Completed assistant messages commit before dependent work. Tool operations commit `OperationIntent` (batch source-order after final validation and permission binding) and per-call `OperationOutcome` as each call settles through an explicit core/runtime **`OperationCommitPort`** invoked at the loop/batch boundary — never from `tool_call` middleware. Suspensions, state deltas, notifications, and compaction follow the same commit rules.
- **Ownership.** One server-level owner per session; multiple connections subscribe and route commands through it. A writer lease plus fencing epoch coordinates processes; a second writer attaches, reads only, or fails with `SessionAlreadyActive`. Client disconnect does not cancel a shared turn by default.
- **Recovery modes (`C14`).** Pure `read`, live `attach`, cold `resume load`, and explicit `continue work` are separate. Cold `resume load` validates, reconstructs projections, closes orphan intents, and re-checks suspensions with zero automatic tool execution or side effects. Optional `replay-safe` idempotent retry runs **only** inside an explicit host-triggered `continue work` invocation and re-runs current policy + digest validation.
- **Projections.** Model, client, and audit projections are explicitly named and pure; snapshots carry commit identity; list/search indexes are rebuildable; event deltas carry correlation rather than durable sequence numbers; gaps and epoch changes force snapshot replacement.
- **Cross-document contracts.** Approval, background task, subagent, state, and handle details remain owned by [Approval System](2026-12-23-approval-system.md), [Background Tasks](../../implemented/architecture/2026-12-23-background-tasks.md), [Subagent System](../../implemented/architecture/2026-12-23-subagent-system.md), [Execution Context](../../implemented/architecture/2026-12-23-execution-context.md), and their companion documents; this note owns the log, commit, ownership, and recovery boundary.

## Alternatives considered

- **Make SQLite the canonical store.** Rejected: it would reverse the existing JSONL source-of-truth decision and make sessions less inspectable and host-portable. SQLite remains an optional rebuildable index.
- **Keep bare JSONL append with a trailing leaf record.** Rejected: entry and head can tear, multi-record commits are not atomic, and committed vs uncommitted tails are ambiguous.
- **Replay agent code or resume the old tool stack.** Rejected: extension generations, model sampling, and environment state are not deterministic; continued work must be a new invocation after validation.
- **Optimistic multi-writer sessions.** Rejected for the default contract: concurrent writers complicate callbacks, branch heads, and stale recovery. A host can expose its own optimistic model through the store seam if it needs one.
- **Automatic continuation on every resume.** Rejected: resume must be free of hidden model spending and side effects. Continuation is an explicit host policy.
- **Exactly-once external effects.** Rejected: a local log cannot guarantee external side effects happen once. The contract records intent and uncertainty and requires stable idempotency keys at tools whose external systems support them.

## Acceptance criteria

- Memory, file, and an alternate host store pass one conformance suite covering atomic commit visibility, crash-tail truncation, mid-file corruption rejection, migration atomicity, and monotonic commit sequence.
- Fault injection at every commit point proves accepted input (`input.transform -> input.claim -> commit admission`) and completed outcomes via `OperationCommitPort` are not lost, cold `Resume load` never runs tools or side effects automatically, `replay-safe` retry runs only inside explicit `Continue work` with current policy/digest re-check and a stable idempotency key, non-replay-safe operations never rerun, and synthetic outcomes skip `Hook::after_tool_call`.
- Suspension resume reuses the same logical `invocation_id` and `operation_id` with a new `attempt`; crash `Continue work` creates a new `invocation_id` linked via `parent_invocation_id` / `root_invocation_id` (`C13`).
- Concurrent writers either attach, read only, or fail with a structured active-session conflict; a takeover fences the old epoch on its next write.
- Snapshot, cursor, branch switch, compaction, and state-delta tests show no cross-branch revision rollback, no client/model/audit projection confusion, and no stale pending resolution against a live owner.
- Pending approval and input records replay to live owners, re-check policy and digest on resume, and cannot be satisfied by a late grant.
- Task, subagent, and extension job recovery correctly reconciles interrupted work without duplicate spawns, lost wakes, or swallowed record write failures.
- A secondary host can replace the store, lease provider, recovery policy, clock, and approval recorder, and can disable persistence or extensions while turns still run.

## Risks

- The commit envelope and writer fencing add format and protocol surface that every host store implementation must reproduce; a shared conformance suite is the main mitigation.
- Two commits per tool operation increase I/O on fast tools; grouping batches and tuning durability levels for non-critical progress are the levers, but side-effect intents and terminal outcomes must not be weakened.
- Moving session ownership from connections to a server registry changes app-server connection semantics and requires an explicit policy for last-disconnect cancellation in single-client hosts.
- Splitting resume load from continuation changes existing resume behavior; hosts relying on implicit wake or queue delivery must migrate to an explicit continue request.
- Keeping JSONL canonical while derived indexes are optional weakens search without an index; hosts that need indexed browsing must maintain and rebuild their index or accept degraded listing.
