# Agent Note: Background Tasks

Status: implemented

## Problem

Before `loom-tasks`, `loom-harness` could run work outside a turn only through two narrow paths: background subagents in `loom-subagent` and extension-scoped model jobs in `loom-ext-host`/`loom-runtime`. Long-running commands, servers, watchers, and other detached work had no generic contract:

1. **Tool work was turn-bound.** `ToolContext.cancel` is a child of the run cancellation token in [tool_exec.rs](../../../../crates/loom-core/src/tool_exec.rs), and [RunHandle](../../../../crates/loom-core/src/run.rs) cancels that token when the run ends. `ToolUpdateSender` only exists for the active call, so a tool cannot deliver output after `ToolExecutionEnd`.
2. **Extension jobs lived at the wrong boundary.** [JobService](../../../../crates/loom-ext/src/abi/service.rs) is resolved through extension-host capabilities and executes only tool-less model completions in [jobs.rs](../../../../crates/loom-runtime/src/extensions/abi_services/jobs.rs). It is not model-visible, not process-capable, and tied to extension generations.
3. **Subagent background was the right pattern at the wrong scope.** [notifications.rs](../../../../crates/loom-subagent/src/notifications.rs) persists a notification entry and steers, queues, or wakes the parent through `BackgroundInputHook`, with RAII finalization, caps, and pruning, but it is specialized to child sessions and has no generic task record, status, or control surface.
4. **Host wake and idle surfaces had gaps.** `BackgroundInputHook` had no waker registration, branch-change hook, or resume hook; the app-server only listened for wakes when extensions were enabled; and backend idle reporting did not account for background tasks.
5. **The protocol had no task surface.** `SessionEvent` had no task event variant, `Snapshot` had no task list, and `ActiveWork` did not report running background tasks.

Poll-only designs (such as Codex `unified_exec`) leave idle sessions unnotified when a process exits and burn full-context inference on repeated empty polls. The harness needs explicit waiting and incremental output paired with durable, push-capable completion delivery.

## Decision

Background tasks are implemented as a domain-agnostic optional capability crate (`loom-tasks`) paired with generic lifecycle seams in `loom-runtime`, capability-gated wire support in `loom-protocol`/`loom-app-server`/`loom-app-client`, descriptor/modal rendering in `loom-tui`, and shell/host wiring in `loom-coding-agent`.

The full architecture lives in [Background Tasks Architecture](../../../../docs/background-tasks.md); this note records the shipped structural decisions and rejected alternatives.

### Capability outside `loom-core`

`loom-core` is unchanged. The loop returns immediate handles through `ToolResult.structured_output`, runs task control tools through normal preflight and middleware, and continues idle sessions through host wake turns. Keeping the registry and lifecycle in `loom-tasks` avoids binding tasks to `ToolContext.cancel` or extension generations, and lets secondary hosts enable, replace, or completely disable background tasks without modifying `loom-coding-agent`.

### Generic `loom-tasks` crate

`loom-tasks` owns the reusable task contract without any shell, PTY, or coding-agent concepts:

- **Core types and five clocks** ([types.rs](../../../../crates/loom-tasks/src/types.rs)): `TaskId`, `TaskKind` (host-supplied label), `TaskState`, `TaskRecord`, `TaskCancelReason` (including `TaskCancelReason::BranchChanged`), and five distinct configurable clocks (spawn yield, wait window, idle timeout, wall-clock lifetime, and retention TTL).
- **Output buffering and spill** ([registry.rs](../../../../crates/loom-tasks/src/registry.rs), [backend.rs](../../../../crates/loom-tasks/src/backend.rs)): bounded head/tail buffers with omission counts, cursor-based incremental reads, and `BlobStore` spill so full output remains reachable as an artifact handle.
- **Registry and supervisor** ([registry.rs](../../../../crates/loom-tasks/src/registry.rs), [supervisor.rs](../../../../crates/loom-tasks/src/supervisor.rs)): per-`(session_id, task_id)` record tracking, one interaction lock per task, exactly-once finalization, caps and pruning, `cancel_branch` / `cancel_branch_sync` using `TaskCancelReason::BranchChanged`, and injectable `TaskControlAuthorizer` via `set_authorizer`.
- **Restart reconciliation** ([reconciliation.rs](../../../../crates/loom-tasks/src/reconciliation.rs)): pure, idempotent `reconcile_orphan_running_task_entries` marks non-terminal durable records as interrupted on cold resume rather than adopting OS handles by default.
- **Four generic control tools** ([lib.rs](../../../../crates/loom-tasks/src/lib.rs)): `TaskOutputTool`, `TaskInputTool`, `TaskStopTool`, and `TaskListTool`. Cancelling a wait never kills a task; only `TaskStopTool` or lifecycle cleanup terminates it.

### Generic `loom-runtime` lifecycle seams

`loom-runtime` exposes external-extension lifecycle seams through `BackgroundInputHook` ([background.rs](../../../../crates/loom-runtime/src/session/background.rs), [seams.rs](../../../../crates/loom-runtime/src/session/seams.rs)):

- `set_wake_notifier`: aggregates background wakeups into `RuntimeSession` without a coding-agent-specific bridge.
- `on_branch_changed`: fires on leaf switch, fork, and session switch so attached task registries cancel tasks on the departing branch.
- `on_resume`: fires on atomic `resume_load` commit so orphan running records are reconciled against the loaded session log.

The app-server wake listener runs independently of `extensions_enabled`, and background work counts toward idle reporting so `notify_settled` is not emitted while tasks run. These seams let `loom-tasks` and future out-of-repo task or orchestration extensions plug into `RuntimeSession` with no hardcoding in `loom-core` or `loom-session`.

### Push completion with explicit polling

Terminal task states bound the notification text, persist a durable `TaskNotification` entry to the parent session first, then dispatch — steering or queueing into an active turn, or waking an idle session via `BackgroundInputHook`. Delivery is idempotent via a notified marker and entry identity; recovered terminal records notify once on resume.

Persisted `TaskNotification` entries live strictly in **`S2`** (append-only synthetic user messages under the unified 6,000-char return budget, `BlobStore` spill, untrusted provenance, and excluded from microcompact batch eviction). Only ephemeral live running-task status summaries count against the 600-token **`S3`** external sub-budget.

### Re-reviewed authority per operation

Spawning is an ordinary tool call validated and approved through normal preflight and [Approval](../../../../docs/approval.md). Control operations (`task_input`, `task_stop`) are re-evaluated against current policy through `TaskControlAuthorizer`; missing brokers fail closed, incompatible policy drift refuses control rather than retrofitting a running process, and durable records never store secrets, live waiters, or OS handles.

### Reference host wiring (`loom-coding-agent`)

`loom-coding-agent` wires the shell-specific implementation onto the generic seams:

- `ShellTaskBackend` ([shell_backend.rs](../../../../crates/loom-coding-agent/src/tasks/shell_backend.rs)) handles process-group teardown and pipe/PTY mechanics.
- `BackgroundBashTool` and `TaskNotifications::with_blob_store` ([tasks/mod.rs](../../../../crates/loom-coding-agent/src/tasks/mod.rs)) connect shell execution and spilled output notifications.
- `CodingTaskControlAuthorizer` ([task_authorizer.rs](../../../../crates/loom-coding-agent/src/host/task_authorizer.rs)) enforces reference-host control authorization.
- `/tasks` command and host wiring ([host/hooks.rs](../../../../crates/loom-coding-agent/src/host/hooks.rs), [host/mod.rs](../../../../crates/loom-coding-agent/src/host/mod.rs)) delegate `set_wake_notifier` through `RuntimeSession`.

### Capability-gated protocol, client, and TUI surfaces

Beyond the original proposal's descriptor-only deferral, first-class capability-gated task control shipped across the wire and frontend stack:

- **Protocol** ([tasks.rs](../../../../crates/loom-protocol/src/tasks.rs), [methods.rs](../../../../crates/loom-protocol/src/methods.rs), [events.rs](../../../../crates/loom-protocol/src/events.rs)): `task/list`, `task/read_output`, `task/stop`, `task/send_input`, `SessionEvent::TaskUpdated`, `Snapshot.tasks`, and `ActiveWork.background_tasks`.
- **App-server and client** ([handlers/task.rs](../../../../crates/loom-app-server/src/handlers/task.rs), [runtime/snapshot.rs](../../../../crates/loom-app-server/src/runtime/snapshot.rs), [methods_impl.rs](../../../../crates/loom-app-client/src/client/methods_impl.rs)): capability-gated dispatch, snapshot hydration, and typed client methods.
- **TUI** ([task_modal.rs](../../../../crates/loom-tui/src/app/task_modal.rs), [effects.rs](../../../../crates/loom-tui/src/app/effects.rs), [footer.rs](../../../../crates/loom-tui/src/view/footer.rs)): generic task modal and active-work footer indicator driven strictly by `loom-protocol` / `loom-app-client`.

### Crate ownership

| Crate | Responsibility |
| :--- | :--- |
| `loom-core` | Unchanged: loop, tool, result, cancellation, and event contracts suffice |
| `loom-tasks` (optional) | Task contracts, five clocks, bounded head/tail buffers + `BlobStore` spill, `TaskRegistry`, `cancel_branch`/`cancel_branch_sync`, `TaskControlAuthorizer`, `reconcile_orphan_running_task_entries`, and 4 generic control tools |
| `loom-runtime` | `BackgroundInputHook::{set_wake_notifier, on_branch_changed, on_resume}` wired into `RuntimeSession` wakeups, leaf/fork/session switch, and atomic `resume_load` commit; background work in idle reporting |
| `loom-session` | Durable `TaskNotification` entry kind and projection |
| `loom-protocol` / `loom-app-server` / `loom-app-client` | Capability-gated `task/list`, `task/read_output`, `task/stop`, `task/send_input`, `SessionEvent::TaskUpdated`, `Snapshot.tasks`, `ActiveWork.background_tasks`, wake listener independent of extensions |
| `loom-tui` | Generic task modal and active-work indicator over protocol contracts |
| `loom-coding-agent` | `ShellTaskBackend`, `BackgroundBashTool`, `TaskNotifications::with_blob_store`, `CodingTaskControlAuthorizer`, `/tasks`, and `RuntimeSession` wake delegation |
| `loom-secondary-host` / `loom-embed` | Secondary-host proofs with injected fake backends, branch cancel, resume recovery, and disable/replace behavior |

## Alternatives considered

### Why not put the task registry in `loom-core`?

The loop has no I/O, storage, or background thread model, and the registry needs a spawner, timers, output storage, and host wake delivery. Core also cannot depend on Tokio. Putting lifecycle in core would force every host and capability crate to depend on one process model.

### Why not generalize `loom-ext-host`'s `JobService`?

`JobService` is routed through extension capabilities and generations, persists under extension namespaces, and runs only tool-less model completions. Making it model-visible would give extensions an implicit doorway into the conversation and tie a session capability to extension reloads.

### Why not extend the subagent background registry?

The subagent registry is typed around child sessions, launchers, manifests, return envelopes, and parent-child records. A generic task has no transcript and no child definition. Generalizing it in place would burden `loom-subagent` with process backends and output buffers.

### Why not implement background mode only in `loom-coding-agent`?

Shell background is a coding-agent feature, but completion delivery, durable notification, authority re-review, branch cancellation, resume reconciliation, and wake seams are generic harness contracts a secondary host would otherwise have to fork or re-implement.

### Why not follow Codex `unified_exec` with poll-only sessions?

Poll-only delivery strands finished work when the session is idle, burns full-context inference on repeated empty polls, and relies on the model noticing completion. Explicit waiting and incremental output complement push completion rather than replacing it.

### Why not reattach OS processes after restart by default?

Process handles, PTYs, and process groups are not portable across restarts, and pretending a record is still running is worse than reporting it. Default recovery reconciles non-terminal records as interrupted; hosts whose backends support reattachment can opt in explicitly.

### Why not kill tasks when their turn ends or is interrupted?

That would erase the capability background tasks exist for: builds, servers, and watchers outliving one turn. Detached work binds to session/branch/host lifetime with explicit cleanup, matching background subagent cancellation policy.

### Why not store task records as ad-hoc `Custom` entries only?

Model-visible completion needs a typed projection. Hiding it in `Custom` or `ExtensionInput` would mix extension provenance with harness notifications and rely on ad-hoc host parsing.

## Consequences

- **Benefits:**
  - Any host can enable, replace, or disable background tasks through `loom-tasks` and `BackgroundInputHook` without patching `loom-core`, `loom-session`, or `loom-coding-agent`.
  - Detached tasks survive turn end and interrupt, cancel cleanly on branch change/fork/session switch, reconcile idempotently on cold resume, and wake idle sessions with durable once-only notifications.
  - Protocol clients and the TUI get capability-gated live listing, output reading, stop, and stdin control without coding-agent fields on the wire.
- **Costs and trade-offs:**
  - Adds one optional workspace crate (`loom-tasks`) and additive capability-gated methods/events in `loom-protocol`/`loom-app-server`/`loom-app-client`.
  - Re-evaluating authority on `task_input` and `task_stop` adds approval friction when policy tightens, requiring a new task when a running process becomes non-compliant.
  - Process backends remain platform-specific behind `TaskBackend`, requiring process-group or Job Object teardown in host backends.

## Verification

- `crates/loom-tasks/tests/task_registry.rs`: registry lifecycle, clocks, output buffering, `cancel_branch`/`cancel_branch_sync`, authorizer enforcement, and `reconcile_orphan_running_task_entries`.
- `crates/loom-runtime/tests/runtime_tasks_bridge.rs` and `crates/loom-runtime/tests/wake_isolation_and_idle.rs`: `BackgroundInputHook::{set_wake_notifier, on_branch_changed, on_resume}`, wake isolation, and idle reporting.
- `crates/loom-protocol/tests/task_wire.rs`, `crates/loom-app-server/tests/task_protocol.rs`, and `crates/loom-tui/tests/app_tasks_and_lifecycle.rs`: capability-gated wire contract, snapshot hydration, and modal lifecycle.
- `crates/loom-coding-agent/tests/background_tasks.rs` and `crates/loom-secondary-host/tests/background_tasks.rs`: reference shell wiring and secondary-host enable/replace/disable proofs.

## Related

- [System Optimization Roadmap](../../proposed/architecture/2026-12-23-system-optimization-roadmap.md)
- [Execution Context](../../proposed/architecture/2026-12-23-execution-context.md)
- [Session Persistence](../../proposed/architecture/2026-12-23-session-persistence.md)
- [Approval System](../../proposed/architecture/2026-12-23-approval-system.md)
- [Hooks System](../../proposed/architecture/2026-12-23-hooks-system.md)
- [Context Engineering System](./2026-12-23-context-engineering-system.md)
