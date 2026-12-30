# Background Tasks Architecture in `loom-harness`

English | [中文](zh/background-tasks.md)

> Companion design record: [2026-12-23-background-tasks.md](../.agents/notes/implemented/architecture/2026-12-23-background-tasks.md)
>
> Status: proposed architecture. This document specifies target contracts, not APIs that already exist. Cross-cutting contracts, conflict resolutions, and delivery phases are governed by the [System Optimization Plan](system-optimization-plan.md). Task identity, lineage, control, state, and services follow [Execution Context](execution-context.md); durable commits and recovery follow [Session Persistence](session-persistence.md); authority re-review follows [Approval](approval.md); lifecycle hook points follow [Hooks](hooks.md) and [Middleware](middleware.md); notification projection follows [Context Engineering](context-engineering.md) and [Subagent Architecture](subagent.md); tool exposure follows [Tools, Skills, and MCP](tools-skills-mcp.md).

An agent often needs work that outlives one tool call: a build, a test suite, a development server, a watcher, a long download, an interactive session. A synchronous tool blocks the turn and the model's context; killing the process on timeout throws away useful work; and a process the model started behind a one-shot call cannot be observed, fed, or stopped later. A background task is the harness capability that starts such work explicitly, tracks it as a first-class record, delivers bounded results back to the conversation, and cleans it up under a clear ownership policy.

`loom-harness` makes that capability domain-agnostic. A task is a generic unit of long-running work: a child process, a shell session, a remote command, or a host job. Process and shell mechanics live in replaceable backends; the task contract owns identity, lifecycle, output, completion delivery, authority, persistence, and cleanup. Any secondary host can enable, replace, or disable it without `loom-coding-agent`.

The central rule is:

> Starting a task is an explicit detached invocation; it is never a fire-and-forget tool call, and it is never authorized implicitly after spawn.

---

## 1. Why Background Tasks Need an Explicit Contract

Consider a concrete trace:

```text
User asks the agent to run the test suite and keep a dev server running
  -> bash tool starts the test suite
  -> the test suite needs 4 minutes, longer than the tool timeout
  -> the tool times out and kills the process group
  -> the server process the model also started is killed when the turn ends
  -> the model retries the suite in the foreground, blocking the turn again
  -> when the user asks for results, nothing is running and no output remains
```

Each failure is a missing boundary:

- **Lifecycle:** `ToolContext.cancel` is a child of the run token, and tool updates exist only while the call is active. Any work that outlives the call must have its own cancellation token and registry entry, or it dies with the turn or leaks untracked.
- **Delivery:** a completed background command has nothing to return to when the call already finished. Completion must persist a durable notification before waking or steering the session, or finished work is stranded when the session is idle.
- **Output:** unbounded process output floods context and memory. A model needs incremental bounded reads; a UI needs status; a full log needs an artifact handle.
- **Authority:** approving a launch does not approve every later byte written to a running shell. Follow-up control is a new privileged action with its own execution identity and policy evaluation.
- **Ownership:** detached work raises questions a turn-scoped model cannot answer: what happens on interrupt, branch switch, fork, reload, disable, session delete, or process restart? Each needs a stated answer.

Background subagents already solve the delivery half for child sessions: they persist a notification entry, then steer, queue, or wake the parent, with RAII finalization and caps. This document generalizes that pattern to generic tasks and adds the parts subagents do not need: process backends, incremental output, interactive stdin, per-operation authority review, and a host-facing status and control surface.

### Relationship to current seams

The proposal extends existing contracts rather than replacing them:

- `ToolContext` carries call identity, cancellation, and live updates in `crates/loom-core/src/tool.rs`; `ToolResult` has `structured_output` for a machine-readable handle.
- `ShellBackend` in `crates/loom-tools/src/shell.rs` is already replaceable; `LocalShellBackend` owns process groups and kill-on-drop.
- `BackgroundInputHook`, `RuntimeSession::run_wake_turn`, and app-server `handle_wake_signal` in `crates/loom-runtime` and `crates/loom-app-server` already deliver wake inputs.
- `EntryKind::SubagentNotification` and its projection in `crates/loom-session` are the durable model-visible notification precedent.
- `ScopedJobService` and `RuntimeJobExecutor` provide durable record, idempotency, and recovery patterns for extension jobs.
- `UiDescriptor`, `SessionInfo.metadata`, `CommandFacet`, and host renderer registries provide generic presentation seams.

---

## 2. Terms and Boundaries

| Term | Meaning |
| :--- | :--- |
| **Task** | A generic long-running unit of work spawned from a tool or host, identified by `TaskId` and tracked in one session's task registry. |
| **Task backend** | Injected executor that actually spawns, writes, terminates, and streams work (local shell/PTY, remote command, host job, test fake). |
| **Task record** | Session-scoped state of a task: identity, lineage, state, clocks, output, authority descriptor, notification state. |
| **Task notification** | Durable, bounded, model-visible summary of a terminal task state, appended to the session log and projected as a synthetic user message. |
| **Background subagent** | A child agent session with its own transcript and tools; still owned by [Subagent Architecture](subagent.md), not a task. |
| **Extension job** | Extension-scoped model completion owned by `loom-ext-host`; unchanged and separate. |
| **Turn/invocation** | One input-to-final-response cycle from [Execution Context](execution-context.md); a task is a detached invocation linked to the invocation that spawned it. |

A task is not a shell, not a session, and not an agent. A shell command is the most common backend, so examples use commands, but the contract fields are generic.

---

## 3. Layering and Ownership

The capability is an optional capability crate plus a few generic host seams. `loom-core` does not change.

| Crate | Responsibility |
| :--- | :--- |
| `loom-core` | Unchanged. The loop returns structured tool results, runs control tools through normal preflight and middleware, and continues sessions through host wake turns. |
| `loom-tasks` (new, optional) | Sole new optional crate added by the roadmap. Task contracts, registry, lifecycle and clocks, output buffers, completion sink, cleanup, caps and pruning, optional durable record store, injectable `TaskBackend`/`TaskSpawner`, optional `task.*` notify points. |
| `loom-tools` | Detachable shell/PTY backend mechanics and generic task control tool implementations over the task service. Shell annotations stay on shell tools so policy discovers them. |
| `loom-session` | First-class `TaskNotification` and task record domains committed through the atomic `Commit` envelope (`CURRENT_SCHEMA_VERSION = 2` amended in place), projected to a synthetic user message in `S2`. |
| `loom-runtime` | Wake-notifier registration for `BackgroundInputHook`, background work in idle and summary reporting, task service injection through `RuntimeHooks` and `SessionOptions`. |
| `loom-app-server` | Wake listener independent of extension enablement; idle propagation; host command and descriptor plumbing. |
| `loom-protocol` | No required change. An optional generic task facet may be added later, additively, with `PROTOCOL_VERSION` unchanged. |
| `loom-ui-contract` | Reuses `UiSlot`, `UiDescriptor`, and `progress`; no task-specific descriptor types. |
| `loom-tui` | Unchanged. Status uses descriptors; notifications and task tools use host renderers; control uses host commands. |
| `loom-coding-agent` | Shell background tool wiring, defaults, approval annotations, host `BackgroundInputHook`, waker wiring, status descriptor, `tasks` command, transcript and tool renderers. |
| `loom-embed` / `loom-secondary-host` | Embedding convergence over task wake turns; secondary-host tests with injected backends and disable switches. |

Why `loom-tasks` and not a lower or higher layer:

- **Not `loom-core`:** the registry needs a spawner, timers, output storage, and wake delivery; core is zero-I/O and cannot depend on Tokio. The loop already exposes every needed primitive.
- **Not `loom-ext-host`:** extension jobs are routed through extension capabilities and generations and execute model completions only. Making them model-visible would give extensions an implicit doorway into the conversation.
- **Not `loom-subagent`:** the subagent registry is typed around child sessions, manifests, and return envelopes. A generic task has no transcript.
- **Not `loom-coding-agent`:** completion delivery, durable notification, authority re-review, and wake seams are generic contracts a secondary host would otherwise have to reimplement.

---

## 4. Task Identity, Record, and State Machine

### 4.1 Core types

Target contract types in `loom-tasks`:

```rust
pub struct TaskId(pub String);

pub enum TaskState {
    Queued,
    Running,
    Exited(TaskExit),
    Failed(TaskError),
    Cancelled(TaskCancelReason),
    TimedOut,
    Interrupted, // recovered after process restart
}

pub struct TaskRecord {
    pub id: TaskId,
    pub session_id: SessionId,
    pub branch_id: BranchId,
    pub execution: ExecutionRef,        // lineage from Execution Context
    pub origin_call_id: Option<CallId>, // spawning tool call, when any
    pub kind: TaskKind,                 // host-supplied label
    pub label: String,                  // bounded display label
    pub metadata: BTreeMap<String, Value>, // host extension data
    pub state: TaskState,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    pub clocks: TaskClocks,
    pub output: TaskOutputState,
    pub authority: LaunchAuthorityDescriptor,
    pub notified: bool,
}
```

`TaskKind` and `label` are supplied by the host or tool. `loom-tasks` never interprets command strings, working directories, or shell names; those are opaque metadata. `TaskRecord` contains no live process handles, cancellation tokens, secrets, or full permission snapshots; those live only in a live registry entry and are dropped at finalization.

`TaskRegistry` is addressed by `(session_id, task_id)`. The live registry is process-scoped and in-memory; durable status is optional and host-injected (Section 10). `TaskSpawner` executes a `BoxFuture` independently of the caller, matching the subagent spawner; `TaskBackend` provides the process-level operations:

```rust
pub trait TaskBackend: Send + Sync {
    fn spawn(&self, spec: TaskSpec, cancel: CancellationToken) -> BoxFuture<'static, Result<Box<dyn RunningTask>>>;
    fn list(&self) -> Vec<RunningTaskInfo>;
}

pub trait RunningTask: Send + Sync {
    fn read(&self, cursor: OutputCursor, wait: Option<Duration>) -> TaskRead;
    fn write(&self, input: TaskInput) -> Result<()>;
    fn interrupt(&self) -> Result<()>;
    fn terminate(&self) -> Result<()>;
    fn output_handle(&self) -> Option<OutputHandle>;
}
```

Backends own PTY versus pipe, stdin semantics (non-TTY sessions accept only an interrupt byte; TTY sessions accept raw input), process-group or Job Object teardown, platform differences, and post-exit drain caps. A backend that cannot provide an operation returns a structured unsupported error; it does not emulate it.

### 4.2 Identity and lineage

A spawned task carries the spawning invocation's `ExecutionRef` and a linked invocation under `ExecutionTrigger::BackgroundWake` or a host-supplied trigger label, per [Execution Context](execution-context.md). `parent_invocation_id` points to the invocation that spawned it; `root_invocation_id` stays the session root. The lineage is metadata for correlation, tracing, and cleanup; it is never authorization. A child subagent's task carries the child `session_id`, not the root session, so canceling the child cancels its tasks.

### 4.3 State machine

```text
spawn
  |
  v
Queued ---> Running ---> Exited | Failed | Cancelled | TimedOut
              ^   |                 |
              |   +--- write/poll --+   (still Running)
              |                     |
              +---------------------+
                        |
        terminal record retained until collected or retention TTL
                        |
                        +--> notification persisted once --> delivered once
                        |
                        +--> removed; later operations return unknown-task
```

- Finalization runs **exactly once** on every path. A RAII guard finalizes if a runner is dropped mid-flight; panics inside a backend or callback are converted to `Failed` with a structured error, never propagate into the session.
- A terminal record is readable once by `task_output` (or keeps its artifacts until retention expiry when the host configures retention). After removal, operations return `unknown task`.
- The transition to a terminal state persists the notification entry before any wake or steer. If the process dies between recording state and delivering, the notified marker plus entry identity makes resume delivery exactly once.
- Only terminal and `Interrupted` records are durable candidates. `Queued` and `Running` are live states.

---

## 5. Time, Cancellation, and Cleanup

### 5.1 Five clocks

The contract keeps five distinct clocks; conflating them produces the liveness and token-cost failures observed in poll-only designs.

| Clock | Question | Default source |
| :--- | :--- | :--- |
| **Spawn yield window** | How long may the spawning tool call wait before returning a handle? | Tool call parameter, clamped by host policy |
| **Wait window** | How long does one `task_output` wait for new output or terminal state? | Tool call parameter, clamped by host policy |
| **Idle timeout** | How long with no output before the task is considered stalled? | Optional host policy |
| **Wall-clock lifetime** | Maximum total task lifetime. | Optional; interactive hosts may leave unbounded, unattended hosts cap it |
| **Retention TTL** | How long a terminal record and its output remain readable? | Host policy |

`loom-tasks` defines the clocks and enforces them with the injected clock; hosts choose defaults. Coding-agent owns its own defaults (Section 13). A deadline propagating from the spawning invocation does not automatically cap the detached task: detaching is the explicit decision to outlive that invocation. A host may still pass a wall-clock cap derived from attendance mode.

### 5.2 Cancellation

- A task has an independent `CancellationToken::new()`, never derived from `ToolContext.cancel` or the run token.
- Parent turn cancellation, turn end, and turn interrupt do **not** cancel tasks (matching background subagent policy).
- Cancelling a **wait** (`task_output` cancelled or its wait window expiring) ends only the wait; the task keeps running.
- `task_stop` sends termination; the backend terminates the process group (Unix) or Job Object tree (Windows) and waits the host-configured teardown bound.
- Scoped cancellation cascades only to a task's own descendants. Session shutdown drains wake tasks with a bounded await, then cancels and terminates all tasks and their process groups.
- Branch switch or fork cancels active tasks created on the departing branch unless an explicit host lifecycle policy says otherwise, matching extension job behavior.
- Disabling the task service registers no tools, starts no tasks, and runs no recovery scans; disable wins over injected and preloaded services.

### 5.3 Cleanup and caps

- Caps are host-configured: maximum live tasks and maximum retained terminal records per session, with recency protection and pruning that prefers terminal records and never evicts a task whose interaction lock is held. Pruning terminates an evicted live task and writes its terminal state.
- Output buffers are bounded per task; a backend's post-exit drain wait is bounded so a detached descendant holding a pipe open cannot hang a poll or shutdown.
- Session deletion and host shutdown terminate every task and release artifacts according to the artifact store's retention rules.

---

## 6. Model-Facing Tools

The task contract is generic; the model-facing tools are host-registered and discoverable like any other tool: `ToolCatalog` entry, `ToolOrigin` stamped by the host, loadout exposure (direct or a deferred `tasks` group), and annotations evaluated by `loom-policy`.

### 6.1 Spawn

The reference shell tool keeps its synchronous behavior and adds a background mode, or the host registers a sibling spawn tool; either way it uses the injected `TaskBackend` when backgrounded.

- Spawn parameters include the task payload (for shell, the existing `command`, optional `workdir`, optional `timeout` in seconds, plus a background flag), an optional spawn yield window, an optional output token cap, and backend options such as PTY allocation. The spawn tool keeps the `shell_command_arg` and `workdir_arg` annotations so `loom-policy` rules and dangerous-command heuristics apply without tool-name knowledge.
- The call waits up to the spawn yield window while draining initial output. If the task finishes in the window, the result is terminal with exit metadata and no task id. If it is still running, the result returns its `task_id` and the output observed so far; structured output carries the handle and status, text carries the bounded summary.
- Spawn is a mutating tool and declares `ExecutionMode::Sequential`. It launches a new process per spawn; it is not a persistent shell interpreter. State preservation requires an interactive session (or a backend-defined session) explicitly, not shared shell state.
- Every task has an entry in the tool loadout only when the host enables the capability. The generic task control tools live in `loom-tools` over the task service and contain no shell concepts.

### 6.2 Control and observation

| Tool | Purpose | Mode |
| :--- | :--- | :--- |
| `task_output(task_id, cursor?, wait_ms?)` | Read output since cursor, optionally wait up to the wait window, return state and exit info when terminal. | Read-only; may run in parallel |
| `task_input(task_id, text, eof?)` | Write stdin to an interactive task. Non-TTY tasks accept only an interrupt control. | Sequential |
| `task_stop(task_id)` | Terminate the task and its process group. | Sequential |
| `task_list()` | List live and retained tasks with label, state, and age. | Read-only |

- Output reads are incremental and cursor-based; the model never re-receives bytes it already consumed unless it explicitly reads from the start up to a bounded cap.
- A completed task's final `task_output` returns the terminal state, exit code or failure reason, duration, and remaining output, then removes the record. An operation after removal returns `unknown task`, and the id is never reused.
- Control tool results and errors are structured: unknown task, not interactive, unsupported by backend, already terminal, denied by policy, permission expired, and so on.
- Task control tools are exposed via normal loadout narrowing: a child subagent inherits only what the parent's derived loadout grants it.

---

## 7. Output Model and Context Integration

A task produces output for three consumers: the model (bounded incremental tool results and a terminal notification), a UI (live status and optional deltas), and recovery (full log artifact).

### 7.1 Buffers and artifacts

- Each task has a bounded head/tail buffer for unread output and a retained buffer for the completion transcript, sized by host configuration (1 MiB is the reference default). Dropped middle bytes are counted and reported; reading past the cap returns a truncation marker with omission counts rather than silently losing the boundary.
- A full output log may be written to the artifact store by the backend or host; its handle is attached to the notification and exposed through [Execution Context](execution-context.md)'s artifact facade as a `ContextHandle::Artifact`. Large output is never copied into the transcript.
- Live output deltas are for UI consumers only and stop when the session no longer listens; the model receives tool results, not push deltas.
- Output read results are marked compactable (`ResultCompactability`) like other tool outputs, so output-budget middleware may compact them.

### 7.2 Notification projection

Terminal delivery follows [Context Engineering](context-engineering.md):

- Persisted `TaskNotification` entries live strictly in **`S2`** as append-only synthetic user messages under the unified return budget (6,000 characters across foreground, background, coordinator, and failure paths, with tail truncation and `BlobStore` spill when larger), carry untrusted provenance, and are excluded from microcompact batch eviction — identical to background `SubagentNotification` entries.
- Only ephemeral live running-task status summaries (and other per-call external items) count against the 600-token **`S3`** external sub-budget.
- Notification entries do not enter the system prompt and are not part of `ExecutionEnvelope` propagation.

---

## 8. Completion Delivery and Wake

Completion uses the same durable delivery path as background subagents, generalized to generic tasks:

1. A task reaching a terminal state builds a bounded `TaskNotification` (task id, kind, label, terminal state, exit summary, duration, output handle, origin call id, usage/cost metadata when applicable).
2. The host's `TaskCompletionSink` appends an `EntryKind::TaskNotification` to the owning session log. Persistence happens **before** any delivery attempt.
3. If the task's session is not owned by a live host, delivery stops at `Persisted`.
4. If the session is live: an active turn receives the notification as queued or steered input according to host policy (queued by default, matching subagent delivery); an idle session receives an entry-backed wake input and the session runs a wake turn with trigger `background` over the persisted projection.
5. Wake inputs reserve slots under the same bounded wake semantics as subagent notifications: consecutive wake cap, reserved slot accounting, and queue-only inputs for overload.

The notification is delivered once. `notified` is set when the entry is appended; a terminal record recovered without a notification entry is delivered once during recovery. This fixes the poll-only failure where a task finishing while the session is idle is never seen.

The model may still poll, wait, read stdin, and stop at any time. Push handles liveness; polling handles interaction and large or streaming output.

---

## 9. Approval and Authority

Background execution splits authorization into two moments, both governed by [Approval](approval.md).

### 9.1 Spawn

Spawning is an ordinary tool call. It passes sequential preflight in assistant source order: argument coercion and validation, `before_tool_call` rewrites with re-validation, the fail-closed permission gate, and an approval suspension when policy asks. The approval binds the final validated arguments, and `loom-policy` rule matching uses tool annotations (`shell_command_arg`, `workdir_arg`) rather than tool names. A command launched in background is approved as the command the user saw, exactly like a foreground one.

### 9.2 Control after spawn

Launch approval authorizes the **launch**, not arbitrary later interaction. `task_input`, `task_stop`, and other privileged control operations are non-tool privileged actions under [Approval](approval.md): each carries the task's execution identity, its own `operation_id` and attempt, and is evaluated against **current** policy.

- The task retains a `LaunchAuthorityDescriptor`: the permission profile used at launch, policy fingerprint, escalation flags, and granted capabilities needed to judge compatibility — never secrets, approval grants, live handles, or full policy snapshots.
- Each control operation compares the retained descriptor with current policy:
  - An escalation or retained grant that current policy no longer covers requires an approval suspension (`RequireEscalated` / `WithAdditionalPermissions`) before the input proceeds, subject to the ordinary grant scoping and single-use rules.
  - A tightening that the running process cannot satisfy, such as a denied-read restriction added after launch, cannot be retrofitted; control is refused and the model is told to start a new task.
  - A compatible policy allows the operation without a prompt when the session mode and grants permit it.
- In a host without an interactive broker (or in a child session with default-deny UI and input), an `Ask` resolves as a structured denial, fail closed. It never silently allows.
- Approval payloads bound the input to review; oversized or unrepresentable inputs are rejected before approval or execution.
- Cancellation of a pending approval resolves `Cancelled` and produces a terminal state; an expired approval deadline resolves `TimedOut`.
- Background task controls follow the same non-transitive rule: a child task or subagent cannot receive a grant the parent did not hold.

### 9.3 Execution-time boundary

Once launched, the process runs under the environment and working directory enforced by the backend at launch. `loom-harness` does not ship a sandbox contract, `SandboxPolicy`, or platform sandbox backend; OS/container/VM isolation is applied externally by the host around its `TaskBackend`. The harness only authorizes or refuses later input and termination, and `loom-tasks` never claims isolation enforcement it did not perform.

---

## 10. Persistence, Resume, and Branching

### 10.1 Durable records

Consistent with [Session Persistence](session-persistence.md), `loom-tasks` is the sole new optional crate added by the roadmap, and task persistence uses the canonical session log without introducing a separate storage engine or version bump:

- **Atomic `Commit` envelope (`CURRENT_SCHEMA_VERSION = 2`, amended in place):** both model-visible `TaskNotification` entries and durable task records commit through the atomic `Commit` envelope with monotonic `CommitSeq`, `writer_epoch` fencing, and payload hashing.
- **Model-visible completion:** `TaskNotification` is a first-class typed record domain in Schema v2, projected to a synthetic user message in `S2` with a stable frame, detected like the subagent notification frame, and rendered by a host transcript renderer. It is also searchable/readable through session history tools. Its fields are generic: task id, kind, label, state, text, output handle, origin call id, and optional metadata. No shell fields live in the session schema.
- **Task status:** durable task records commit atomically through the host-injected record store on the canonical session log. Records are branch-scoped, read along the active branch, and keyed by `(session_id, kind, branch_id, idempotency_key)` for spawn idempotency. `loom-tasks` and harness crates never hardcode an application namespace.
- `TaskNotification` stays outside `ExecutionEnvelope`; resume reconstructs identity, state, and effects from durable entries and recomputes services, exactly as [Execution Context](execution-context.md) requires.

### 10.2 Resume

- Default policy: no OS handle reattachment. On resume, the host scans current-branch non-terminal records and appends a terminal `Interrupted` record with reason `"resumed"`, mirroring extension job recovery and clearing stale handles in host world state.
- A host whose backend truly supports reattachment may enable it through an explicit lifecycle policy; reattachment revalidates authority and the backend must verify the handle belongs to the same task before granting control.
- A terminal record without a notification entry is notified once during recovery. The `notified` marker and entry identity prevent duplicate delivery when the crash happened after append.

### 10.3 Branch, fork, reload, delete

- Tasks are bound to session and branch identity. Leaving or forking a branch cancels active tasks created on the departing branch by default; notifications land on the branch where the task was created. A host lifecycle policy may choose to keep a task across branches, but then it must document where the notification projects.
- Extension host reload does not affect generic tasks; disabling the task capability does. Session shutdown drains and terminates tasks; session delete removes their durable records and artifacts according to retention.
- A child session's tasks are child-scoped: child finalization, cancel, or reload cancels them, and their notifications go to the child session, which forwards events to the parent under the existing child-event contract only if the host configured forwarding.

---

## 11. Hooks, Extensions, and Subagents

### 11.1 Lifecycle hooks

Optional notify points mirror the subagent family:

- `task.spawned` — after a task is registered and running, with task id, kind, lineage.
- `task.progress` — bounded progress or output summary updates, rate-limited.
- `task.ended` — after terminal state is determined and finalized, before delivery.

They are formally included in the closed hook catalog in [Hooks](hooks.md) as `Notify` points (`FailOpen`, owned by optional `loom-tasks`, symmetric with `subagent.*`, zero cost when disabled): errors are recorded and swallowed, with no rewriting, gating, or claiming, and no timeout budget of their own beyond the dispatch deadline. No around middleware point is added; task control tools pass through the ordinary `tool_call` middleware chain.

### 11.2 Extensions

Extensions keep their `JobService` for extension-scoped model jobs. An extension that needs model-visible long-running work uses the task service through `ScopedServiceRouter` with a capability grant; callbacks carry `ExecutionScope` and a call lease per [Execution Context](execution-context.md), and stale generations fail closed. Extension registrations are never required for tasks to work.

### 11.3 Subagents

Tasks inside a child session are owned by that child session: its policy and tool loadout determine which task tools it sees, its shared `RolloutBudget` accounts for model turns spent on task notifications, and child drop or reload cancels its tasks. A subagent completion notification and a task completion notification are distinct entry kinds with distinct kinds and framing; they share delivery mechanics but not semantics.

---

## 12. Protocol, App Server, and TUI

The first version adds no protocol method and no protocol version bump.

- **Wake:** the app-server creates the wake listener independently of `extensions_enabled`, and `BackgroundInputHook` accepts a wake notifier so the runtime aggregates extension and host wakes; a secondary host using `RuntimeSessionBackend` gets wake delivery without coding-agent wiring.
- **Idle:** `is_session_idle` and backend idle reporting include active background work so settled notifications and idle UI reflect running tasks.
- **Status:** hosts publish a status or footer `UiDescriptor` with text, level, and optional progress for running task counts; `SessionInfo.metadata` may carry counts for clients that prefer metadata. Descriptors keep their declarative, bounded, plain-text semantics.
- **Transcript:** the host registers a `TranscriptItemRenderer` that recognizes the task notification synthetic message and renders it as a task item, and `ToolRenderer` entries for task control tools. The TUI itself has no task, shell, or coding logic.
- **Control:** the host registers a `tasks` command through `CommandFacet` (`command/list` and `command/run`) to list and stop tasks. No TUI modal or action is added.
- **Future generic facet:** if more than one host needs first-class task listing, output streaming, or stop over the wire, add a generic `TaskFacet` with `task/list`, `task/output`, and `task/stop` plus a generic summary event. Fields stay generic (task id, state, timestamps, progress, host display metadata); shell commands and paths remain host metadata. Additions are optional and additive with `PROTOCOL_VERSION` unchanged.

---

## 13. Limits and Configuration

All limits and defaults are host configuration; `loom-tasks` supplies options and enforces the values it is given. The reference values below are coding-agent defaults, not harness constants:

| Setting | Reference default | Enforced by |
| :--- | :--- | :--- |
| Spawn yield window | 10 s; clamped 250 ms–30 s | Tool parameter clamp |
| Non-empty stdin wait | 250 ms; max 30 s | Wait clamp |
| Empty poll wait | min 5 s; max 300 s | Wait clamp |
| Maximum live tasks per session | 64 (soft cap), recent 8 protected | Registry pruning |
| Maximum retained terminal records | 64 per session | Registry pruning |
| Output buffer per task | 1 MiB head/tail for unread and retained | Task output buffers |
| Model output token cap | 10,000 default, policy-capped | Tool result truncation |
| Live delta size / count | 8 KiB per delta; capped per call | UI stream only |
| Control approval payload cap | 8,000 bytes | Approval pre-check |
| Notification text budget | 6,000 chars unified, blob spill | Return budget |
| Retention TTL | Host-configured | Record store |

Unattended hosts may set a wall-clock lifetime cap; interactive hosts leave interactive tasks unbounded. Hosts decide whether `task_input` requires TTY and how an interrupt maps in the backend.

---

## 14. Failure Semantics and Invariants

- **Fail closed on authority:** missing broker, expired approval, stale generation, or policy drift refuses control with a structured error; never silently allows.
- **Identity is host-stamped:** task lineage comes from the host invocation, not plugin-supplied claims; a task record is never trusted as authority.
- **Exactly-once finalization and delivery:** terminal state is recorded once; notification entry appended before delivery; notified marker plus entry identity prevents duplicates.
- **No secrets in records:** durable task records and notifications contain no tokens, raw credentials, live handles, or full policy snapshots.
- **Bounded propagation and storage:** notification text, output buffers, deltas, approval payloads, and persisted output are capped; omission is reported.
- **Scoped cancellation:** cancellation cascades only to own descendants; scope checks are enforced at every control call.
- **No ambient recovery:** resume restores identity and state from durable records, not from serialized services or in-memory maps; reattachment only under explicit policy.
- **No capability through visibility:** seeing a task id or notification never grants control; every control operation re-evaluates authority.
- **Deterministic effects:** spawned tasks and output effects commit in source order at spawn time; completions are delivered in record order per session.

---

## 15. Verification and Secondary-Host Proof

- **Core contract tests (`loom-tasks`):** state machine transitions; finalize-once on panics, drops, cancellation, and timeout; independent token survives run cancellation; interaction lock serializes same-task operations while tasks run in parallel; incremental cursor reads; bounded buffer omission counts; unknown task after collection; caps and pruning rules.
- **Backend tests:** process-group termination on stop; post-exit drain bound; non-TTY interrupt versus TTY input; platform teardown where supported; injected fake backend for deterministic tests.
- **Persistence tests (`loom-session`):** `TaskNotification` projection and synthetic frame; branch scoping; resume marks non-terminal records `Interrupted`; notify-once recovery; retention and delete.
- **Delivery tests:** persist-before-deliver ordering; idle wake turn through `BackgroundInputHook` and `EmbeddedSession::run_turn_with_settled`; steer/queue while active; wake cap and reserved slots; owner-bound persistence without wake.
- **Approval tests:** spawn binding to final arguments with annotation-based policy matching; control operations re-evaluated with own operation identity; policy drift refusal; missing broker denial; payload cap.
- **Secondary-host proof (`loom-secondary-host`):** without `loom-coding-agent`, inject a fake backend and spawner, run a task through completion, wake an idle session and produce a model-visible notification, recover `Interrupted` after simulated restart, replace the backend, and disable the task service (no tools registered, no tasks started, no scans run).
- **Reference-host tests (`loom-coding-agent`):** shell background spawn/output/input/stop end-to-end; status descriptor and `tasks` command; transcript renderer; child subagent task cancellation.
- **Gates:** focused crate tests and `python tools/check_changes.py --all`.

---

## 16. Deliberate Design Trade-Offs

- **Generic crate, shell backend separate:** tasks do not know what a shell is; coding-agent pays a small adapter cost to get a domain-agnostic contract other hosts can reuse.
- **Push plus poll, not one or the other:** durable push solves stranded work; explicit reads solve large and interactive output; the cost is two code paths that share one record.
- **Task retained until collected:** a completed task can still be read once after its terminal notification; ids are never reused; the cost is bounded retention and pruning.
- **No default reattachment:** restart reports `Interrupted` instead of pretending a process survived; hosts with real reattachment opt in explicitly.
- **Follow-up control always re-reviewed:** a long-lived process cannot drift into authority the user never approved; the cost is an approval check or retention comparison per control operation.
- **No first protocol facet or TUI task view:** existing generic seams cover one host without wire churn; the cost is that richer multi-host task UIs wait for a generic facet.
- **Detach binds to session and branch, not the turn:** background work outlives turns, but leaving a branch cancels its tasks by default; hosts needing cross-branch tasks must state the policy and projection target.
- **New capability crate instead of growing `loom-subagent` or `loom-ext-host`:** keeps subsystem boundaries and disable switches intact at the cost of a new crate and a shared delivery pattern rather than shared code.

---

## Appendix: Comparison with Codex `unified_exec`

Codex implements background command execution as poll-only process sessions:

| Dimension | Codex `unified_exec` | This design |
| :--- | :--- | :--- |
| Model API | `exec_command` returns `session_id` after yield; `write_stdin` writes stdin or polls | Background spawn returns `task_id`; `task_output` waits/reads; `task_input` writes; `task_stop`; `task_list` |
| Completion delivery | Pull only; exit while idle does not wake the session | Durable `TaskNotification` persisted then steer/queue/wake; poll still available |
| Output | 1 MiB head/tail buffers, incremental pending drain, 10k token cap | Same bounded incremental model plus artifact handle for full output |
| Process lifetime | Session-scoped, survives turn end and interrupt, killed on `/stop` and shutdown | Session/branch-scoped, survives turn end and interrupt, canceled by policy on branch leave/fork/shutdown |
| Follow-up authority | Per-write re-review against retained terminal permissions; "start a new terminal" on incompatible drift | Same re-review as privileged actions under the approval contract |
| Restart | Handles in memory only; restart clears stale world state; no reattach | Non-terminal records become `Interrupted`; explicit host policy may reattach |
| Capability gating | Disabling unified exec downgrades to a one-shot schema | Disabling the task capability registers no tools and starts no work |
| Host surface | `thread/backgroundTerminals/list|terminate|clean`, TUI `/ps` and `/stop` | Existing descriptors, commands, and renderers first; generic facet only when needed |
| Separation | Also ships connection-scoped `command/exec` and `process/spawn` APIs | Task service is session-model-bound; host-local process APIs remain a host concern |

The main deliberate divergence is push completion: Codex's pull-only model leaves finished work unseen while idle and costs tokens on polling. This design keeps Codex's incremental output and early-return handle model while adding the durable notification and wake path already proven by background subagents.

---

## References

- [System Optimization Plan](system-optimization-plan.md)
- [Execution Context](execution-context.md)
- [Session Persistence](session-persistence.md)
- [Approval and Permission](approval.md)
- [Hooks](hooks.md)
- [Middleware](middleware.md)
- [Context Engineering](context-engineering.md)
- [Subagent Architecture](subagent.md)
- [Tools, Skills, and MCP](tools-skills-mcp.md)
- [Architecture](architecture.md)
