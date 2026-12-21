# Agent Note: Subagent defect remediation

Status: implemented

## Problem

The shipped subagent definitions, lifecycle, notifications, shared budget, and
worktree work described in
[the subagent design record](../architecture/2026-12-18-subagent-definitions-lifecycle.md)
met its design in the tested paths, but an implementation audit found
functional defects that violated its invariants. The failures clustered into
defects where a nested child escaped its parent's state, where inherited
stateful components remained bound to the wrong session or workspace, where
lifecycle transitions raced shutdown or terminal publication, and where the
notification and TUI delivery paths lost or duplicated messages.

Concrete failure traces:

- Root delegated to child A with narrowed tools, permissions, model, and a
  worktree; A delegated to child B. The single host context made B run with
  root tools, permission snapshot, workspace, and model instead of A's state.
- A child triggered threshold or overflow compaction; the inherited
  `CompactionMiddleware` carried the root session id and store, so it
  compacted the parent session and replaced the child request history with the
  parent projection.
- A child that spawned a grandchild was resumed; reverse-scanning
  `Custom("subagent")` entries accepted the grandchild `ParentChildRecord`, so
  resume lost pinned definition/depth/worktree and `report_to_parent`
  delivered to the wrong session.
- A background child completed; delivery appended the `SubagentNotification`
  entry and queued the same framed `AgentInput`. Snapshot emission recorded the
  framed message as pending because the store projection already contained the
  notification message, reconciliation never dropped it, and the TUI rendered
  the notification twice after a snapshot refresh.
- With an advisory budget, several notifications arrived during one active
  turn. Every delivery saw the wake counter below 8 because the counter only
  advanced when a wake turn started; the listener then promoted all queued
  inputs, exceeding `ADVISORY_WAKE_TURN_LIMIT`. Steering entry-backed inputs
  into the active turn also left reservations and the counter leaked at the cap.
- The worktree rebind replaced any parent tool named `read`, `write`, `edit`,
  `bash`, `glob`, or `grep` with a stock built-in, silently discarding an
  extension override, and the inherited `ContextPromptHook` still loaded the
  parent workspace's instruction files in a child worktree.
- A different-target child model cloned the parent's generation parameters
  without resolving top-level thinking or clamping to the target model; an
  empty built-in tool-origin set was treated as "all built-in"; extension
  reload with an invalid subagent definition silently kept the old registry;
  and worktree spawn rollback left dangling parent-child records.

## Decision

Each class is fixed at its owning layer without changing the recorded design
decision: `loom-subagent` owns lifecycle, budget, host derivation, settings,
notification delivery, and child-event forwarding invariants;
`loom-coding-agent` owns worktree/tool bindings and host wiring, `loom-session`
and `loom-app-server` own notification persistence and wake delivery, and
`loom-tui` owns generic presentation state driven by host renderers.

### Per-parent child context

`SubagentHost` keeps a context registry keyed by session id. Child
construction resolves the immediate parent's context from the caller session
id, and child runs register their derived context before starting and remove
it on every terminal state. A child context derives from the parent's
effective values: active tools after definition filtering and depth removal
with built-in/extension origin preserved; the parent's narrowed
`CodingPermissionSnapshot` narrowed again by the definition's
`permission_mode`; the child workspace/worktree and session id/store; the
parent's or definition's resolved provider/model with target-model catalog
defaults, resolved top-level thinking, and target-limit clamping; and rebuilt
session-bound middleware/hooks. Cold resume rebuilds the pinned ancestor chain
from root and reapplies the pinned definition's narrowing.

### Session-bound middleware and hooks

Stateless inherited components (extension middlewares/hooks, retry) are
shared. `CompactionMiddleware`, media middleware, output-budget middleware,
and `ContextPromptHook` are constructed per child from the child's own session,
resolved model capabilities, workspace, and blob store. Only built-in tools
recorded by origin are rebound to a child worktree; extension and MCP tools
keep their parent workspace binding. An explicit origin-tracking sentinel
distinguishes "no built-in tools" from legacy contexts without tracking.

### Child metadata identification

`child_metadata` requires a `Custom("subagent")` entry with no
`child_session_id`, accepts untagged legacy entries or `"record":
"child_metadata"`, and returns the earliest pinned spawn entry. New metadata
carries the discriminator. `report_to_parent`, warm resume, cold resume, and
`session/list` parent derivation share the same semantics; parent-side
`ParentChildRecord` lookups keep requiring both `parent_session_id` and
`child_session_id`.

### Notification delivery and wake turns

- The canonical frame is `[subagent notification: <kind>]`, optional trimmed
  `child:` and `definition:` header lines (interior whitespace allowed), a
  blank line, then the verbatim body. The coding host's
  `SubagentNotificationRenderer` consumes headers only in canonical header
  position, preserves body lines starting with `definition:` or `child:`, keeps
  the body of malformed frames, and still reads legacy no-blank-line frames;
  `loom-tui` only renders the resulting generic custom transcript item.
- Entry-backed wake inputs are reconciled against notification entries rather
  than a plain user-message count, so snapshots and `session/history` contain
  each notification at most once and steering skips a second synthetic user
  message.
- Advisory wake slots are reserved under the wake queue lock when the input is
  queued. An entry-backed input steered into an active steerable turn releases
  its reservation and decrements the counter because it is not a wake turn; a
  normal user turn resets the counter; entries beyond the cap are still
  appended without queueing wake inputs and the app-server promotes only
  slot-reserved inputs.
- Child events are persisted to the child session before forwarding and use a
  per-child forwarded-event sequence. A connection-level child-event
  serializer (`SessionBackend::set_child_event_serializer`) wraps each child
  message persistence plus synchronous translation/forwarding, and
  `session/history` holds the same lock while loading the store and reading
  the cursor, so a history snapshot observes a child message and its forwarded
  cursor together or not at all. `SessionHistoryResult` carries an additive
  `child_event_cursor` watermark; the TUI seeds the side panel cursor from it
  before replaying buffered events and ignores events at or below the applied
  cursor. Child `Role::User` messages are translated on forwarding; suppression
  stays on the parent echo path that needs it.

### Runtime lifecycle

- Terminal state, terminal event, and notification publication are serialized
  under the children lock; shutdown racing completion yields a coherent
  `Stopped`/`Failed` outcome or a published notification, never `Completed`
  without its notification. Event/notification sink panics and spawner panics
  are caught so lifecycle state is not stranded. Stale completions stay silent.
- `ChildAgentRunner::finalize_child` is the host finalizer contract invoked
  exactly once per run on completion, failure, timeout, cancellation, and
  abandoned/dropped futures, before permit release and terminal notification,
  panic-guarded, returning an optional diff summary used for failure
  notifications and absent success diffs.
- Shutdown and duplicate child ids are rechecked under the children lock after
  launcher awaits; shutdown is shutdown-aware while waiting on the semaphore;
  refused/aborted launches roll back child session and worktree without
  leaving a dangling parent record.
- `send_input_with_outcome` reports `Steered` versus `Resumed`. When
  `steer_child` returns `false`, the runtime rechecks under the lock and either
  resumes a finished child immediately or queues one FIFO pending resume that
  starts after the active run publishes its terminal state; queued resumes are
  cleared by stop/cancel/shutdown. Child steering is rejected as soon as the
  agent loop stops consuming input, before tail persistence.
- Depth 0 is rejected; zero `max_concurrent`, `max_turns`, or `max_depth` are
  rejected at config load and at runtime instead of clamped.

### Shared budget and definitions

- Optional provider `Usage.budget_units` take precedence per call and fall
  back to weighted tokens; overflow saturates and exhausts an enforced budget;
  invalid units are ignored.
- Definition names with leading/trailing whitespace fail validation; extension
  definitions register through the extension layer with
  built-in < extension < config precedence and generation/capability checks;
  project `[subagent]` settings and `[subagents.<name>]` are `trust_project`
  gated.
- Extension reload validates candidate definitions before swapping the live
  extension host and subagent registry; invalid definitions fail the reload
  atomically while keeping the previous generation and registry active.

### Worktree finalization and cleanup policy

The worktree rebind is origin-based. Finalization runs through the host
finalizer on every exit path, computes diff summaries before cleanup removes
the worktree (including failure and timeout), applies `worktree_cleanup`, and
removes an already-removed worktree without double warnings. `[subagent]
child_session_cleanup` is `keep` (default) or `delete_on_failure`; the latter
deletes failed or timed-out child sessions only, not completed, stopped,
cancelled, or abandoned ones. Deletion leaves append-only parent records in
place. Extension and MCP tools remain bound to the parent workspace inside a
child worktree.

### TUI presentation

Finalized inline lines commit at main-area width while the side panel is open;
hidden side panels below width 80 do not capture scroll keys; mouse selection
and wheel hit-testing follow the scene's side-panel columns; host-classified
custom transcript items carry structured `child_session_id` and metadata;
latest-child lookup reads only custom-item and host tool-renderer cells; late
`ToolUpdate::Progress` does not unfinalize terminal tool cells.

## Alternatives considered

**Rewrite the subagent runtime and host around a session-scoped context tree.**
Rejected: the defects were localized contract violations; targeted fixes kept
the shipped public contracts and existing tests meaningful, while a rewrite
re-opened already verified lifecycle behavior.

**Keep one root host context and re-narrow from root at each level.**
Rejected: re-deriving from root loses child-local model selection, worktree
workspace, and already-filtered tools; the design requires children to derive
from the immediate parent's effective state.

**Add a `record` tag to `ParentChildRecord` and rely on it.**
Rejected as the sole fix: existing persisted logs lack the tag, so the lookup
already excludes entries carrying `child_session_id`. A new discriminator on
child metadata is additive and old metadata stays readable.

**Enforce the advisory wake cap in the app-server listener.**
Rejected: delivery is the single owner that decides whether to queue a wake
input; entries beyond the cap must be appended without queueing at all. A
listener-side check would still enqueue inputs that later cannot be promoted,
and other hosts that install a waker would not inherit the cap.

**Make the notification entry a regular user message instead of a dedicated
entry.** Rejected: the dedicated `SubagentNotification` kind is what keeps
history filtering structural; the duplicate came from treating the wake input
as a second persistence source, not from the entry itself.

**Trim definition names on registration instead of rejecting whitespace.**
Rejected: two names that differ only by whitespace are ambiguous and hide
configuration mistakes; structural validation elsewhere fails closed.

**Deduplicate TUI child events by comparing rendered text.**
Rejected: identical messages are legitimate (for example a resumed prompt
repeating text). Deduplication has to use the event cursor.

**Return a still-stopping error when a running child refuses steering.**
Rejected: the caller's input would be lost until a retry; queueing one FIFO
pending resume after terminal publication preserves input and avoids a second
concurrent writer to the same child session.

**Reuse `worktree_cleanup` for child session deletion.**
Rejected: worktree removal and child session record retention are separate
lifecycle decisions; a dedicated `child_session_cleanup` key keeps `keep` as
the default for inspectability.

## Consequences

Benefits: nested children derive from the immediate parent; compaction and
other stateful components target the child session/workspace; resumed
grandchildren keep pinned metadata and parent ownership; notifications appear
at most once in snapshots, history, and the TUI side panel; advisory wake caps
hold under bursts and steering; terminal state and notification publication
are coherent under shutdown and sink panics; timeout/abandoned worktree cleanup
and optional failed-session deletion are explicit; extension reload and config
limits fail closed.

Costs and limits: deleting a failed child session under `delete_on_failure`
leaves the append-only parent-side `ParentChildRecord` pointing at the removed
session; failed child sessions remain inspectable by default (`keep`).
Extension reload validation previews a candidate generation before committing;
Lua preview uses inert sinks, never publishes, and dispatches no lifecycle
events. Steered notification inputs release their
reserved wake slot but are delivered as part of the active turn rather than as
wake turns. The canonical blank-line frame changes projected notification text
for new entries; legacy frames remain readable but cannot represent header
values with interior whitespace unambiguously. Inline scrollback cannot re-wrap
already committed lines when the side panel opens or closes. Project
`[subagent]` gating behind `trust_project`, the additive
`SessionHistoryResult.child_event_cursor` field, and additive provider
`Usage.budget_units` keep `PROTOCOL_VERSION` and schema v2 unchanged.

## Verification

Covered by `crates/loom-policy/tests/narrowing.rs`;
`crates/loom-subagent/tests/{definitions,tool_filter,subagent_runtime,parent_child,background,budget,lifecycle_races,limits_and_timeout,runtime_hardening,runtime_publication,send_input_false_steer,host_integration,notifications,settings,background_bounds}.rs`;
`crates/loom-session/tests/subagent_notification.rs`;
`crates/loom-protocol/tests/{session_list_entry,session_history_wire,wire}.rs`;
`crates/loom-app-server/tests/{wake,child_events,session_parent}.rs`;
`crates/loom-coding-agent/tests/{subagent_definitions,subagent_delegate,subagent_parallel,subagent_worktree,subagent_finalization,subagent_host,subagent_records,subagent_background,subagent_send_outcomes,subagent_messaging,subagent_budget,subagent_child_events,subagent_bindings,subagent_context_derivation,subagent_extension_definitions}.rs`;
and `crates/loom-tui/tests/{transcript_events,transcript_subagent,app_subagent_panel,view_subagent_panel,keymap_subagent,app_selection}.rs`.
