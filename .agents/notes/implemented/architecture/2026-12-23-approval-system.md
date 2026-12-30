# Agent Note: Approval System

Status: implemented

## Problem

Before this work, `loom-harness` had a synchronous approval skeleton — a policy contract in [permission.rs](../../../../crates/loom-core/src/permission.rs), a rule engine in `loom-policy`, ephemeral pending interactions in `loom-app-server`, and TUI/REPL/ACP frontends — with concrete gaps:

1. **No durable confirmation suspension or batch aggregation.** Preflight waited inline on `PermissionBroker` and failed closed without a broker; `model.request` `Verdict::Ask` could not suspend cleanly; multi-tool batches could not aggregate multiple preflight `Ask` calls into one suspension.
2. **Weak action binding and broad grants.** Raw unredacted, unbounded tool arguments were copied into `EntryKind::PendingInteraction` records; post-approval middleware rewrites could mutate arguments without digest checks; `PermissionRuleConfig` lacked `deny_unknown_fields`; unannotated tools could fall back to tool-wide rules; `always_allow_rule` could be bypassed by remembered command-only matches across workdirs.
3. **Rule evaluation and path-boundary gaps.** First-match ordering allowed broad allows to shadow narrow denies; path rules ignored symlinks; child snapshots dropped workspace root; `GuardedTool` dropped metadata; `destructive_hint` / `idempotent_hint` / `open_world_hint` were unused.
4. **Recovery and lifecycle defects.** `resolve_stale_pending` risked auto-denying pending state across reloads; `interaction/resolve` scanned all loaded runtimes instead of validating authoritative `(session_id, invocation_id, operation_id, attempt, argument_digest)` correlation; `PlanModeState` was not durably hydrated on resume when extensions were disabled or dropped immediately on a `current_thread` runtime; REPL truncated approval arguments at 200 characters; non-tool privileged commands and custom extension RPCs had no configurable policy gate seam.
5. **External-host isolation boundary.** OS/container/VM sandboxing carries platform-specific privilege assumptions outside a microkernel harness and belongs strictly to deploying hosts wrapping injectable execution seams.

## Decision

Approval is implemented as a durable, composable harness contract across `loom-core`, `loom-policy`, `loom-session`, `loom-runtime`, `loom-protocol`, `loom-app-server`, `loom-app-client`, `loom-tui`, `loom-acp`, `loom-embed`, `loom-subagent`, and `loom-coding-agent`:

### Core execution & durable confirmation suspensions (`loom-core`)
- **`PermissionRequest` carries canonical identity and digest.** Preflight stamps `ExecutionRef`, `operation_id`, `argument_digest`, `origin`, `reason` (`ApprovalReason`), `approval_mode` (`ApprovalMode::{Standard, UserOnce}`), `execution_scope` / `execution_scope_label`, and `suggestions`. `execute_tool_call` re-verifies `tool_name` and canonical `argument_digest` immediately before running the tool body so post-approval middleware mutations fail closed.
- **Durable `SuspensionRequest::ConfirmationRequired` opt-in.** `AgentConfig.durable_confirmations` (set via `AgentBuilder::durable_confirmations(bool)` or `Agent::with_durable_confirmations(bool)`) allows brokerless `Ask` decisions from preflight hooks/policy and `model.request` (`Verdict::Ask`) to emit durable `SuspensionRequest::ConfirmationRequired` records with redacted reasons, exact `operation_id`/`attempt`, and canonical `argument_digest` (failing closed with `ErrorKind::Permission` when neither a synchronous `PermissionBroker` nor durable confirmations are enabled).
- **Parallel batch suspension aggregation.** Sequential preflight in `run_tool_batch` evaluates every call in assistant source order, collects all `PreflightOutcome::Suspend` calls into `PreparedState::Suspend`, commits write-ahead `OperationIntentRecord`s and `OperationOutcomeStatus::Interrupted` outcomes for them alongside admitted siblings, commits completed siblings once, and aggregates all `ConfirmationRequired` suspensions atomically in one `EffectCommitPort::commit_effects` call and `ToolBatchEvent::Suspended`.

### Policy engine, grants & confirmed `bypass` ruling (`loom-policy`, `loom-runtime`)
- **Strict config and deny-first evaluation.** `PermissionRuleConfig` uses `deny_unknown_fields`; rules evaluate deny-first across sources; workspace root and host-configured `protected_paths` propagate into snapshots and subagent policies; `GuardedTool` preserves tool metadata (`result_compactability`, `annotations`, `execution_mode`, `timeout`).
- **Scoped, monotonic grants.** `SessionGrantCache` and `RuntimeApprovalRecorder` key reusable grants on `(policy_fingerprint, execution_scope, ...)`; `UserOnce` approvals are rejected from creating reusable grants and never match cached approvals; secondary matchers evaluate with `mode = DONT_ASK`, `is_read_only = false`, and `read_only_hint = false` so fallbacks never bypass explicit `Ask` rules.
- **Confirmed `bypass` ruling.** As documented in [Permission modes, shell classification, and approval ergonomics](2026-12-29-permission-modes-and-approval-ergonomics.md), `bypass` mode allows tool calls unconditionally **except** explicit `Deny` rules and host `PermissionOverlay` ceilings. It does **not** add automatic `protected_paths` prompts; hosts requiring interactive confirmation on protected paths use `guarded` or supply a `PermissionOverlay`.

### Redacted persistence, authoritative correlation & reload preservation (`loom-session`, `loom-app-server`)
- **Redacted and bounded `PendingInteraction` payloads.** `ProtocolPermissionBroker` computes `argument_digest` from the real preflight arguments before calling `sanitize_persisted_arguments`, which redacts secrets via `loom_core::redact_json` and caps serialized previews at `MAX_PERSISTED_APPROVAL_ARG_BYTES` (4096 bytes) with a `_truncated: true` marker.
- **Non-destructive durable reload.** `resolve_stale_pending` targets strictly orphan ephemeral `EntryKind::PendingInteraction` entries (skipping any ID backed by an unresolved durable `EntryKind::SuspensionRecord`). Unresolved durable `SuspensionRecord`s surface in `Snapshot.pending_interactions` across restarts and resume cleanly through `interaction/resolve` + `prepare_suspension_resume`.
- **Authoritative resolution.** `interaction/resolve` targets the owning session directly (including parent-hosted child brokers) and validates `(session_id, invocation_id, operation_id, attempt, argument_digest)` fail-closed via `verify_interaction_correlation`. `prepare_suspension_resume` re-checks argument digest, extension existence/generation, and policy before committing `SuspensionResolved`.

### Configurable non-tool privileged action gate (`loom-app-server`, `loom-runtime`, `loom-embed`)
- **`ActionAuthorizer` seam.** `loom-app-server` exposes `ActionAuthorizer`, `PrivilegedAction`, and `PrivilegedActionKind::{Command, CustomRpc}` on `ServerConfig` (defaulting to `None` / pass-through). `command/run`, `ext/*` custom RPC dispatch, and `ext/*` calls routed through `extension/ui/resource_message` invoke `authorize` before acquiring backend locks or running handlers.
- **Reusable policy adapter.** `loom-runtime` provides `PolicyPrivilegedActionAuthorizer`, adapting either a static `PermissionPolicy` or a live `LivePermissionSource` into generic `command:<name>` / `rpc:<method>` `PermissionRequest`s with zero hardcoded app names, failing closed on `Ask`/`Deny`/`UserRejected`/`TimedOut`. `loom-embed` exposes `with_action_authorizer` / `without_action_authorizer` so secondary hosts can enable, replace, or disable gating without `loom-coding-agent`.

### Reference host & frontend alignment (`loom-coding-agent`, `loom-tui`, `loom-acp`)
- **`PlanModeState` resume durability.** `PlanExtension` persists `plan/state` via `SERVICE_SESSION_LOG` and restores it on `SessionStart` / `SessionTreeNavigated`. `CodingSession::set_plan_mode` also persists `EntryKind::ExtensionState` synchronously when `plan_ext` is disabled or running on a `current_thread` runtime, `prepare_coding_host` hydrates `PlanModeState` on resume, and `new_session` / `switch_session` reset active state cleanly.
- **Full REPL approval argument display.** `repl.rs` renders complete formatted approval arguments without the 200-character truncation so tail flags and parameters are never hidden.
- **External-host isolation boundary.** `loom-harness` ships no `loom-sandbox` crate or `SandboxPolicy`/`SandboxBackend` seam; OS/container/VM isolation remains an external host responsibility wrapped around injectable execution seams.

Related notes: [System Optimization Roadmap](../../proposed/architecture/2026-12-23-system-optimization-roadmap.md), [Execution Context](2026-12-23-execution-context.md), [Session Persistence](2026-12-23-session-persistence.md), [Hooks System](2026-12-23-hooks-system.md), [Permission Model](2026-12-16-permission-model.md), [Permission modes, shell classification, and approval ergonomics](2026-12-29-permission-modes-and-approval-ergonomics.md). Full contract reference: [Approval Architecture](../../../../docs/approval.md) and [Chinese translation](../../../../docs/zh/approval.md).

## Alternatives considered

- **Keep inline broker waits in core preflight.** Rejected because crash-safe resume, parallel batch aggregation, and brokerless durable suspension require `SuspensionRequest::ConfirmationRequired` sharing Execution Context's batch commit semantics.
- **Auto-prompt on `protected_paths` inside `bypass` mode.** Rejected in favor of the confirmed ruling in [Permission modes, shell classification, and approval ergonomics](2026-12-29-permission-modes-and-approval-ergonomics.md): `bypass` enforces explicit `Deny` rules and host `PermissionOverlay` ceilings only, while `guarded` enforces `UserOnce` confirmation on dangerous commands, protected paths, and outside-workspace escalations.
- **Hardcode non-tool privileged action policies inside `loom-app-server`.** Rejected to preserve microkernel composability; exposing `ActionAuthorizer` (default `None`) lets secondary hosts enable (`PolicyPrivilegedActionAuthorizer`), replace, or disable gating.
- **Persist full unredacted arguments in `EntryKind::PendingInteraction`.** Rejected because secrets and oversized payloads were duplicated into JSONL, journals, and client UI; redacting/bounding the preview while preserving canonical `argument_digest` prevents secret leaks while retaining `C12` correlation.
- **Ship a built-in `loom-sandbox` crate.** Rejected because OS isolation carries platform-specific privilege assumptions that belong in the deploying host environment around injectable execution seams.

## Consequences

- **Crash-safe and multi-call durable confirmations.** Brokerless runs opting into `durable_confirmations` aggregate all preflight `Ask` calls and `model.request` `Ask` verdicts into atomic `ConfirmationRequired` suspensions without failing closed prematurely or losing pending state across restarts.
- **Reduced secret exposure and bounded wire/log payloads.** `PendingInteraction` previews are redacted and capped at 4096 bytes while keeping exact canonical `argument_digest` validation.
- **Composable non-tool gating.** Secondary hosts can enforce `PermissionPolicy` rules, custom authorizers, or open pass-through on `command/run` and `ext/*` RPCs (including `ui://` resource messages) without `loom-coding-agent`.
- **Honest `bypass` contract.** Callers wanting interactive confirmation on protected paths must select `guarded` (or supply a `PermissionOverlay`) rather than relying on `bypass`.
- **No built-in sandbox.** Deployments requiring OS/container/VM isolation must wrap host execution seams externally.

## Deferred

- **Automated approval reviewer (`AutoReviewer` / `auto` mode).** Deferred per [System Optimization Roadmap](../../proposed/architecture/2026-12-23-system-optimization-roadmap.md); deterministic policy, suspension, and grant foundations ship first. If added later, an `AutoReviewer` must stay blind to tool outputs and assistant prose, fail closed on error/timeout, and never satisfy human-only checkpoints.

## Verification

- `loom-core/tests/durable_confirmations.rs`: parallel batch aggregation of multiple `ConfirmationRequired` suspensions, redacted reasons, source-ordered intents/outcomes/effects, and `model.request` `Verdict::Ask` suspend-vs-fail-closed behavior.
- `loom-app-server/tests/durable_approval_reload.rs`: `ProtocolPermissionBroker` secret redaction and 4096-byte preview bounding with canonical `argument_digest` preservation; `session/load` preserving durable `SuspensionRecord`s while auto-denying orphan ephemeral `PendingInteraction`s and resuming cleanly via `interaction/resolve`.
- `loom-secondary-host/tests/action_authorizer.rs`: harness-only secondary host proof enabling (`PolicyPrivilegedActionAuthorizer`), replacing (custom `ActionAuthorizer`), and disabling (`without_action_authorizer`) gating for `command/run`, `ext/*` RPC, and `ui://` extension RPCs.
- `loom-coding-agent/tests/plan_extension.rs`: `set_plan_mode(true)` survival across `CodingSession::resume` (including with `plan` extension disabled) and reset on `new_session`.
- `loom-coding-agent/tests/repl_approval_display.rs`: full display of approval arguments > 200 chars without truncation.
