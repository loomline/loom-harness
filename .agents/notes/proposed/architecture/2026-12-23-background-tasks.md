# Agent Note: Background Tasks

Status: proposed

## Problem

`loom-harness` can run work outside a turn only through two narrow paths: background subagents in `loom-subagent` and extension-scoped model jobs in `loom-ext-host`/`loom-runtime`. Long-running commands, servers, watchers, and other detached work have no generic contract. The current seams actively prevent it:

1. **Tool work is turn-bound.** `ToolContext.cancel` is a child of the run cancellation token in [tool_exec.rs](../../../../crates/loom-core/src/tool_exec.rs), and [RunHandle](../../../../crates/loom-core/src/run.rs) cancels that token when the run ends. `ToolUpdateSender` only exists for the active call, so a tool cannot deliver output after `ToolExecutionEnd`. The shell backend kills its whole process group on drop, timeout, or cancellation in [shell.rs](../../../../crates/loom-tools/src/shell.rs).
2. **Extension jobs live at the wrong boundary.** [JobService](../../../../crates/loom-ext/src/abi/service.rs) is resolved through extension-host capabilities and executes only tool-less model completions in [jobs.rs](../../../../crates/loom-runtime/src/extensions/abi_services/jobs.rs). It has useful durable records, per-branch idempotency, generation cancellation, and abandoned-start recovery, but it is not model-visible, not process-capable, and tied to extension generations.
3. **Subagent background is the right pattern at the wrong scope.** [notifications.rs](../../../../crates/loom-subagent/src/notifications.rs) already persists a notification entry, then steers, queues, or wakes the parent through a `BackgroundInputHook`, with RAII finalization, caps, and pruning. It is specialized to child sessions and has no generic task record, status, or control surface.
4. **Proposed contracts leave the lifecycle open.** [Execution Context](../../../../docs/execution-context.md) names detached background jobs, `BackgroundWake`, drain of background workers, lineage, and "background work resumes only under an explicit host lifecycle policy", but defines no registry, state machine, or host lifecycle policy. [Subagent Architecture](../../../../docs/subagent.md) has no residency contract; [Approval](../../../../docs/approval.md) does not enumerate background task control as a privileged action; [Context Engineering](../../../../docs/context-engineering.md) budgets background notifications but has no generic task notification entry.
5. **Host wake and idle surfaces have gaps.** `BackgroundInputHook` has no waker registration; `RuntimeSession::set_wake_notifier` only wires extension hosts; the app-server creates the wake listener only when extensions are enabled; `CodingSessionBackend` does not report background work through `is_session_idle`.
6. **The protocol has no task surface.** `SessionEvent` has no task variant, `SessionStatus` describes turns only, and `SessionInfo` metadata, `UiDescriptor`, and command descriptors are the only generic host-to-client channels.

The closest external design, Codex `unified_exec`, is poll-only: an idle session is never woken when a process exits, and repeated empty polls burn full-context inference. A generic design must keep explicit waiting and incremental output while making completion delivery durable and push-capable.

## Proposal

Define a domain-agnostic **Background Tasks** capability owned by a new optional capability crate, working name `loom-tasks`. A task is a generic long-running unit of work spawned by a tool or host: a child process, shell session, remote command, or host job. Process and shell mechanics stay in replaceable backends (`loom-tools` for shell, host adapters for other runtimes); the task contract owns identity, lifecycle, output, completion delivery, authority, persistence, and cleanup.

The full architecture lives in [Background Tasks Architecture](../../../../docs/background-tasks.md); this note records the structural decisions and rejected alternatives.

### Capability outside core

`loom-core` does not change. The loop already supports returning an immediate handle through `ToolResult.structured_output`, running task control tools through normal preflight and middleware, and continuing a session through host wake turns. The registry and lifecycle must live outside the run, because any token derived from `ToolContext.cancel` dies with the turn; they must live outside `loom-ext-host`, because they are model-visible and not extension-generation-scoped; and they cannot live only in `loom-coding-agent`, because a secondary host must be able to enable, replace, or disable them. A host-provided `BackgroundInputHook` plus a wake notifier is the existing continuation path.

### Explicit detached lifecycle

Every background task creates an independent `CancellationToken` and is an explicitly detached invocation under [Execution Context](../../../../docs/execution-context.md) with `ExecutionRef` lineage (`session_id`, `branch_id`, `agent_id`, `invocation_id`, `parent_invocation_id`, `root_invocation_id`, `BackgroundWake` trigger). A fresh root control is legal only under this explicit detach policy. Parent turn cancellation, turn end, and interrupt do not stop a background task; only explicit stop, scoped cancellation, or a host lifecycle policy (session shutdown, leave/fork of the creating branch, reload, disable) cleans it. Tasks cascade only to their own descendants. On process restart no OS handle is adopted by default: non-terminal durable records recover as `Interrupted` with reason `"resumed"`, mirroring extension job recovery; only an explicit host lifecycle policy may reattach through a backend.

### One task record, injectable execution backends

`loom-tasks` owns `TaskId`, `TaskKind` (host-supplied label, never a shell or tool name), `TaskState`, `TaskRecord`, `TaskRegistry`, `TaskSpawner`, `TaskCompletionSink`, and `TaskBackend`. Backends spawn, write stdin, terminate a process group, and stream output; the registry owns the per-`(session_id, task_id)` record, one interaction lock per task (writes, polls, and termination serialize per task; different tasks run in parallel), caps and pruning, and finalization exactly once. Hosts inject the backend, durable record store, output artifact store, and limits; there is no built-in shell concept in `loom-tasks`. Process-group teardown, PTY/pipe ownership, and post-exit drain caps stay in the backend.

### Push completion with explicit polling

Completion is delivered like background subagents: bound the notification text, append a durable `EntryKind::TaskNotification` to the parent session first, then dispatch — steer or queue for an active turn, or add an entry-backed wake input for an idle session that runs a wake turn with trigger `background`. Delivery is idempotent through a notified marker and entry identity; a recovered terminal record notifies once on resume. Waiting and output collection remain explicit: incremental `task_output` (with cursor and optional wait window), `task_input` for TTY sessions, `task_stop` (kill the task), and `task_list`. Cancelling a wait never kills a task; only `task_stop` or lifecycle cleanup does.

`loom-session` gains a generic `TaskNotification` entry kind projected to a synthetic user message, following the `SubagentNotification` precedent. Per `C4`, persisted `TaskNotification` entries live strictly in **`S2`** (append-only synthetic user messages under the unified 6,000-char return budget + `BlobStore` spill + untrusted provenance + excluded from microcompact batch eviction). Only ephemeral per-call items (such as live running-task status summaries) count against the 600-token **`S3`** external sub-budget.

### Re-reviewed authority per operation

Spawning is an ordinary tool call: validated, rewritten, re-validated, and approved through the existing preflight and [Approval](../../../../docs/approval.md) suspension contract, with command and workdir discovery driven by tool annotations. Starting a background process does not authorize later control. `task_input` and `task_stop` are privileged actions under [Approval](../../../../docs/approval.md) with their own execution identity and are re-evaluated against current policy; a task retains a launch authority descriptor (permission profile, fingerprint, escalation flags — no secrets or live handles) so policy drift is detected, and an incompatible tightening refuses control and requires a new task rather than retrofitting a running process. Without a broker, an `Ask` fails closed. Persistent records never contain secrets, live waiters, or process handles.

### Generic host seams before protocol surface

Three existing generic seams must be fixed at their owning layer before background work works for secondary hosts: give `BackgroundInputHook` a wake-notifier registration method so the runtime aggregates wakes without a coding-agent-specific bridge; create the app-server wake listener independently of `extensions_enabled`; count background work in `is_session_idle` and backend idle reporting so `notify_settled` is not emitted while tasks run. Status and control surface first through existing generic channels: host `UiDescriptor` slots with progress, `SessionInfo.metadata`, host commands through `CommandFacet` (`tasks`), host `TranscriptItemRenderer`/`ToolRenderer` for notifications and task tools, and child-event forwarding where a task owns a session. A first-class generic `TaskFacet`/protocol method set is deferred until more than one host needs wire-level task listing and output streaming; any such addition is generic and amends `PROTOCOL_VERSION = 1` cleanly in place (`C12`). `loom-tui` gains no task-specific code.

Per `C6`, `Notify` hook points `task.spawned`, `task.progress`, and `task.ended` are formally admitted to the closed hook catalog in [docs/hooks.md](../../../../docs/hooks.md) (symmetric with `subagent.spawned`/`.progress`/`.ended`, zero cost when `loom-tasks` is disabled); there is no new around middleware point because a task lifecycle is not a single-call wrapper.

### Crate ownership

| Crate | Responsibility |
| :--- | :--- |
| `loom-core` | Unchanged: loop, tool, result, cancellation, and event contracts already suffice |
| `loom-tasks` (new, optional) | Task contracts, registry, lifecycle, clocks, output buffering, completion sink, cleanup, optional durable record store, injectable task backend/spawner |
| `loom-tools` | Detachable shell/PTY backend mechanics and generic task control tool implementations over `TaskService`; shell annotations preserved for policy |
| `loom-session` | Generic durable `TaskNotification` entry and projection |
| `loom-runtime` | Generic wake-notifier registration for `BackgroundInputHook`, background work in idle/summary reporting, task service injection through `RuntimeHooks`/`SessionOptions` |
| `loom-app-server` / `loom-protocol` | Wake listener independent of extensions, idle propagation; optional generic task facet only when justified |
| `loom-ui-contract` | Existing `UiDescriptor` slots and progress; no task-specific descriptor types |
| `loom-tui` | Unchanged: renders descriptors, commands, and host renderer registrations |
| `loom-coding-agent` | Shell background tool wiring, watch/task config defaults, approval annotations, host hook, status descriptor, `tasks` command, transcript/tool renderers |
| `loom-secondary-host` / `loom-embed` | Secondary-host proofs with injected fake backends and disable/replace behavior |

### Relationship to existing proposals

- [System Optimization Roadmap](2026-12-23-system-optimization-roadmap.md): authoritative conflict resolutions (`C4`, `C6`, `C12`) and Phase 5/6 sequencing; `loom-tasks` is the only new optional crate added to the workspace.
- [Execution Context](2026-12-23-execution-context.md): this note fills the open detached-work lifecycle, drain scope, and restart policy; tasks use its lineage, control, services, state, and effects unchanged.
- [Session Persistence](2026-12-23-session-persistence.md): durable task records and `TaskNotification` entries use atomic `Commit` envelopes, `CommitSeq`, and explicit `Interrupted` recovery on cold `Resume load`.
- [Approval System](2026-12-23-approval-system.md): task control is a privileged non-tool action consuming the same permission service and suspension contract.
- [Hooks System](2026-12-23-hooks-system.md): `task.spawned`/`.progress`/`.ended` are formally admitted `Notify` points (`C6`); [Middleware System](2026-12-23-middleware-system.md) adds no around point because task control tools already pass through `tool_call`.
- [Context Engineering System](../../implemented/architecture/2026-12-23-context-engineering-system.md): persisted `TaskNotification` follows the `SubagentNotification` `S2` projection, 6,000-char budget, provenance, and microcompact-exclusion rules (`C4`); only ephemeral running-task status summaries use the 600-token `S3` external sub-budget.
- [Subagent Architecture](../../../../docs/subagent.md) and [Tools, Skills, and MCP](../../../../docs/tools-skills-mcp.md): tasks inside a child session are child-scoped and cancel on child drop/reload; task tools participate in catalog, loadout, origin, annotations, and `tool_search`.

## Alternatives considered

### Why not put the task registry in `loom-core`?

The loop has no I/O, storage, or background thread model, and the registry needs a spawner, timers, output storage, and host wake delivery. Core also cannot depend on Tokio. The loop already expresses everything needed: a tool returns a structured handle, control tools run normally, and completion re-enters through a host wake turn. Putting lifecycle in core would force every host and capability crate to depend on one process model.

### Why not generalize `loom-ext-host`'s `JobService`?

`JobService` is routed through extension capabilities and generations, persists under extension namespaces, and runs only tool-less model completions. Making it model-visible would give extensions an implicit doorway into the conversation and tie a session capability to extension reloads. Its durable-record, idempotency, and recovery patterns are reused; its ownership is not.

### Why not extend the subagent background registry?

The subagent registry is typed around child sessions, launchers, manifests, return envelopes, and parent-child records. A generic task has no transcript and no child definition. Generalizing it in place would burden `loom-subagent` with process backends and output buffers and force every task to look like a session. The reusable parts (`TaskSpawner`, RAII finalization, caps, notification delivery) are ported rather than shared through new coupling.

### Why not implement background mode only in `loom-coding-agent`?

Shell background is a coding-agent feature, but the completion delivery, durable notification, authority re-review, and wake seams are generic harness contracts a secondary host would otherwise have to fork or re-implement. The capability crate plus host wiring keeps the shell-specific parts in the reference app and the reusable contract testable without it.

### Why not follow Codex `unified_exec` with poll-only sessions?

Poll-only delivery strands finished work when the session is idle, burns full-context inference on repeated empty polls, and relies on the model noticing completion. The task record still supports explicit waiting and incremental output, but terminal states always produce a durable notification and a wake opportunity.

### Why not push only, with no polling tools?

Push notifications are bounded summaries; models need incremental output, exit codes, stdin for interactive processes, and explicit termination. Without cursor-based reads, a large log can only be truncated or spilled. Polling and push are complementary: push signals completion, tools read and control.

### Why not expose a protocol task facet and task widgets first?

That would add wire and TUI surface before any generic host semantics exist, and would invite coding-agent fields onto the wire. Existing `UiDescriptor`, metadata, command, and renderer seams cover the reference host without protocol churn. A generic facet is added only when multiple hosts need first-class list/output/stop streaming, and it carries generic fields only.

### Why not reattach OS processes after restart by default?

Process handles, PTYs, and process groups are not portable across restarts, and pretending a record is still running is worse than reporting it. Default recovery marks non-terminal records `Interrupted`; a host whose backend genuinely supports reattachment can opt in through an explicit lifecycle policy.

### Why not kill tasks when their turn ends or is interrupted?

That would erase the capability background tasks exist for: builds, servers, and watchers outliving one turn. Turn-bound work already exists as synchronous tools with timeouts. Detached work instead binds to session/branch/host lifetime with explicit cleanup, matching background subagent cancellation policy.

### Why not store task records as ad-hoc `Custom` entries only?

Durable status records fit `Custom` under a host-chosen namespace, but model-visible completion needs a typed projection. Hiding it in `Custom` or `ExtensionInput` would make the transcript depend on ad-hoc host parsing and would mix extension provenance with harness notifications. A generic entry kind makes projection and resume explicit.

## Acceptance criteria

1. **Layering:** `loom-core`, `loom-protocol`, and `loom-tui` contain no task, process, shell, or coding-agent concepts; `loom-tasks` has no shell dependency and is optional and disableable.
2. **Lifecycle:** a task started by a tool survives turn end and interrupt, has an independent cancellation token and `ExecutionRef` lineage, finalizes exactly once on every exit path, and stops only on explicit stop, scoped cancellation, or host lifecycle policy.
3. **Time semantics:** spawn yield, wait window, idle timeout, wall-clock lifetime, and retention TTL are distinct configurable values; cancelling a wait does not kill a task; `task_stop` terminates the process group.
4. **Output:** incremental reads return only new output; per-task buffers are bounded head/tail with omission counts; full output is reachable as an artifact handle; a completed task yields its terminal result once and is then unknown.
5. **Completion delivery:** terminal states append a durable `TaskNotification` before delivery, wake an idle session through a generic waker, respect the wake cap, deliver exactly once, and survive resume for records not yet notified.
6. **Authority:** spawn uses normal preflight and approval binding; `task_input`/`task_stop` are re-evaluated as privileged actions with own execution identity; incompatible policy drift refuses control; missing brokers fail closed; records contain no secrets or live handles.
7. **Persistence:** task notifications project to synthetic user messages within budget, with untrusted provenance and the same eviction exclusion as subagent notifications; durable records are branch-aware; resume marks non-terminal records `Interrupted` unless an explicit host policy reattaches.
8. **Branching and reload:** leaving or forking a branch cancels tasks created on the departing branch; session shutdown drains and terminates tasks; disabled task service registers no tools, starts no tasks, and runs no recovery scans.
9. **Context integration:** persisted `TaskNotification` entries live strictly in `S2` under the unified 6,000-char return budget with `BlobStore` spill, untrusted provenance, and microcompact-eviction exclusion (`C4`); only ephemeral live running-task status summaries count against the 600-token `S3` external sub-budget; no task state leaks into system prompts or execution envelopes.
10. **Subagents and extensions:** tasks spawned by a child session are child-scoped and cancel on child drop/reload; extension callbacks carry execution scope and call leases and fail closed on stale generations; extension jobs remain separate.
11. **Host and protocol surfaces:** a task status descriptor with progress, metadata counts, and a `tasks` command work through existing protocol seams without a version bump; TUI renders them without task-specific code.
12. **Secondary-host proof:** `loom-secondary-host` exercises spawn, incremental output, stop, completion wake of an idle session, resume recovery, replacement of the task backend, and full disable without `loom-coding-agent`; `loom-embed` drains wake turns produced by task completion.
13. **Repository gates:** focused tests and `python tools/check_changes.py --all` pass, including formatting, clippy, workspace tests, file-size, boundaries, agent notes, and tool self-tests.

## Risks

- **Registry lifetime ambiguity:** detached work can outlive its owner and leak processes. Mitigation: explicit detach policy, branch and session binding, scoped cancellation, caps and pruning, shutdown drain, and reattachment only by explicit host policy.
- **Approval drift:** approving the launch of a long-lived process does not approve everything it later receives. Mitigation: retain only a non-secret authority descriptor, re-evaluate every control action, and require a new task when policy tightening makes the running process non-compliant.
- **Output and token pressure:** background output can flood context or persisted logs. Mitigation: bounded head/tail buffers, incremental cursors, artifact spill, unified 6,000-char `S2` notification budget (excluded from microcompact eviction), and 600-token `S3` external sub-budget accounting for ephemeral live running-task status summaries only (`C4`).
- **Wake storms:** many completions in a short window could start many turns. Mitigation: reserved wake slots, consecutive wake cap, queueing into an active turn, and batched notification summaries.
- **Durable schema growth:** a new entry kind and task records touch `loom-session` and resume. Mitigation: keep the entry generic, branch-aware, additive to schema v2, and covered by resume/fork/conflict tests.
- **Duplicate delivery on resume:** a crash between persistence and wake can re-notify. Mitigation: notified marker plus entry identity, notify-once recovery, and tests that simulate the crash point.
- **Secondary-host coupling reappears:** fixes limited to `loom-coding-agent` would break composability. Mitigation: land the generic waker, idle, and wake-listener seams with `loom-secondary-host` tests before adding the reference shell tools.
- **Premature protocol surface:** a task RPC added early would freeze coding-agent assumptions. Mitigation: start with existing generic channels and introduce a generic facet only after a second host needs it.
- **Process backends vary by platform:** process groups, PTYs, and termination differ across Unix and Windows. Mitigation: keep process mechanics behind `TaskBackend`, require process-group or Job Object teardown in the backend, and test both termination paths where the platform supports them.
