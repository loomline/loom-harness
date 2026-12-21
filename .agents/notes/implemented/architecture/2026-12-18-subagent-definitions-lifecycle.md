# Agent Note: Subagent definitions, lifecycle, and shared budget

Status: implemented

## Problem

The original `delegate` tool was a single hard-coded synchronous call. The
child agent used a fixed six-tool list, no hooks, no middleware, and a
`PermissionMode::BYPASS` policy that turned the parent's `ask` rules into
`allow` and ignored the parent's plan mode, so a child could do more than its
parent. The parent could not pick a model or tool subset, could not see the
child's activity in the TUI, could not run children in the background or resume
them, and had no shared budget across the agent tree. `ChildSessionMode::Fork`,
`AgentMailbox`, and `AgentMessage` were exported contracts that nothing
implemented or called.

## Decision

The harness owns generic contracts and invariants: `loom-subagent` owns
lifecycle, budget, host derivation helpers, notification delivery, child-event
forwarding, and the `[subagent]`/`[subagents.<name>]` settings schema;
`loom-coding-agent` owns TOML wiring, child construction, worktrees, and
bundled tools; `loom-tui` owns generic presentation and accepts host-registered
tool and transcript item renderers.

### Permissions: child is never broader than parent

`loom-policy` provides `PolicySnapshot` and `NarrowedPolicy` (with
`intersect_decisions`): a child policy is derived from the parent's effective
coding permission snapshot (`CodingPermissionSnapshot`: base mode, user rules,
shared live `PlanModeState`), with generic narrowing composition in
`loom-subagent::SubagentPermissionSnapshot`. Snapshot evaluation never widens
`Ask` to `Allow` under bypass, `dont-ask` narrows `Ask` to `Deny`, and the
intersection keeps the most restrictive decision (`Deny` > `Ask` > `Allow`).
Definitions may add a narrowing `permission_mode` restriction but cannot widen
the parent snapshot. Child runs with no approval broker fail closed on `Ask`,
and plan mode blocks child writes and mutations.

### Definitions

`loom-subagent` defines `SubagentDefinition` (name, description, prompt
appended to the child base prompt, opaque `model` reference,
`tools`/`disallowed_tools` with deny precedence, narrowing `permission_mode`,
`max_turns`, per-run `timeout_ms`) and `SubagentRegistry` with precedence
built-in < extension < application config (same-name later registration
replaces earlier). Structural validation (empty name, leading/trailing
whitespace, zero limits, non-builtin permission mode) fails closed.
Extensions register definitions through the `subagent:register` capability
(`ExtensionApi::register_subagent` / Lua `loom.register_subagent`) under the
same generation and capability checks as other registrations. `loom-coding-agent`
loads `[subagents.<name>]` from layered TOML with unknown fields denied; both
the project `[subagents.<name>]` layer and project `[subagent]` settings are
gated by `trust_project`. Config load validates structure, explicit
`provider/model` references, and catalog existence of bare models without
assuming the config provider beats env/CLI; session creation and model switches
validate full model and provider ownership against the resolved parent
provider. Tool allow/deny names resolve at spawn: missing tools are simply
absent and an empty resulting toolset fails the delegation. Definitions are
pinned into the child's `Custom("subagent")` metadata as JSON with
`"record":"child_metadata"` (legacy untagged entries remain readable), depth,
and worktree path; parent-side `ParentChildRecord` entries require both
`parent_session_id` and `child_session_id`.

### Lifecycle

`ChildSessionMode::Fork`, `AgentMailbox`, and `AgentMessage` are removed;
`ParentChildRecord` is retained and persisted. `SubagentRuntime` supports
foreground `delegate*` and background `delegate_background` through a host
`TaskSpawner`: foreground and background children share the `max_concurrent`
semaphore permit until terminal state, enforce `max_depth` before acquiring a
permit, apply definition `max_turns`, and race per-run `timeout_ms` against the
run (timeout cancels the child token, emits a failed event, returns a
`ToolTimeout` error). Every run invokes the host `ChildAgentRunner::finalize_child`
callback exactly once on completion, failure, timeout, cancellation, and
abandoned/dropped futures before permit release and terminal notification;
returning a diff summary fills an absent success diff or supplies a failure
notification diff. Background children live in a process-lifetime registry
with `send_input`/`send_input_with_outcome` (steer running via
`ChildAgentRunner::steer_child`, resume finished via `resume_child`, including
cold resume registered from persisted child metadata after `ParentChildRecord`
ownership check; a `steer_child` returning `false` rechecks state under the
lock and either resumes immediately or queues one FIFO pending resume that
starts after the active run publishes its terminal state, so input is never
dropped and no second run writes the same child concurrently), silent
`stop_child`, `child_status`, and `shutdown`/drop cancellation. Terminal state,
terminal event, and notification publication are serialized under the children
lock so shutdown racing completion cannot emit `Completed` without its
notification; sink panics are caught. Coding-agent
tools `send_message` and `stop_subagent` are available to root and non-leaf
agents and removed at `max_depth` alongside `delegate`;
`respond_to_coordinator {summary, message}` is injected after definition tool
filtering so allow/deny lists cannot remove it, and is absent from root
toolsets. `CodingSession` drop shuts the host runtime down so unloading a
session cancels running background children. Child events forward through a
shared sink with the child session id (translating child user messages);
`loom-subagent::host` provides child-context and permission narrowing helpers,
and the coding-host registry derives each child context from the immediate
parent's effective tools, narrowed permission snapshot, workspace/worktree, and
resolved model, rebuilding session/workspace-bound middleware (media,
compaction, output-budget) and `ContextPromptHook` per child while sharing
extension middlewares/hooks and retry, then removing `ask_user`, plan tools,
and depth-limited coordination tools; cold resume rebuilds the pinned ancestor
chain from root. `loom-subagent::notifications` owns the shared notification
delivery and child-event forwarding seam. Per-child finish serialization and
shutdown-aware launch rollback prevent terminal-event reordering and orphaned
sessions. Foreground and nested children steer between turns only, so a
foreground child's mid-task report reaches a busy parent at its next turn
boundary.

### Notifications and persistence

Schema v2 gains an additive `EntryKind::SubagentNotification { child_session_id,
kind, text, definition?, tool_use_id?, usage? }` with `kind` in
`completed|failed|stopped|message`; `CURRENT_SCHEMA_VERSION` stays 2 and
`migrate_entry` passes it through. Projection renders a synthetic `Role::User`
message framed `[subagent notification: <kind>]\nchild: <id>\n...`, and
`is_subagent_notification_message` is the shared prefix predicate. Parent
sessions get a `ParentChildRecord` `Custom("subagent")` entry at spawn;
status records share the namespace with `{"record":"status",...}`. The canonical frame
puts the `[subagent notification: <kind>]` line first, optional trimmed
`child:` and `definition:` lines next (header values may contain interior
whitespace), then a blank line and the verbatim body; the coding host's
`SubagentNotificationRenderer` reads canonical and legacy no-blank-line frames
while keeping header-like body lines intact, so `loom-tui` never parses domain
notification text. Delivery is
one path in `SubagentNotifications::deliver`: append the notification entry to
the parent session, then only when the parent is the live runtime owner session
reserve an advisory wake slot under the queue lock and queue the framed
`AgentInput` as an entry-backed wake input before invoking the waker. The
app-server installs a wake notifier on backends; its runtime listener drains
`take_wake_inputs`, promotes only slot-reserved inputs, and steers an active
steerable turn or queues/starts a wake turn (`SessionBackend::run_wake_turn`).
An entry-backed input steered into an active turn releases its reservation and
decrements the consecutive wake-turn count because it is not a wake turn.
Entry-backed wake inputs reconcile pending snapshot messages against persisted
`SubagentNotification` entries and skip synthetic user messages when steering;
snapshots contain each notification at most once. The coding-agent wake turn
consumes the updated projection with an empty agent input and never appends a
duplicate user message; notification-framed steered messages skip echo
persistence. Because
the runtime holds the backend lock for a whole turn, notifications arriving
during an active turn are promoted as a follow-up wake turn after the turn
ends rather than injected mid-turn. Nested-child notifications append to the
intermediate parent child session log without waking the root runtime. Child
events are persisted to the child session before being forwarded, translated
per child session synchronously in the child-event sink, and assigned a
per-child seq; the connection's child-event serializer wraps each persistence
plus forwarding critical section (`SessionBackend::set_child_event_serializer`)
and `session/history` holds the same lock while loading the store and reading
the cursor, so a history snapshot observes a child message and its forwarded
cursor together or not at all. Forwarded events emit as `session/event`
notifications with the child session id without registering a child runtime or
journaling. `session/history` reads the store directly via `resolve_store_for`
and never creates a runtime; its additive `SessionHistoryResult.child_event_cursor`
reports the connection's per-child forwarded-event watermark so the side panel
can seed its cursor and drop replayed events already covered by history.
`SessionListEntry` gains optional generic `relationship { parent_session_id?,
kind? }`; the coding host's `SessionListDecorator` derives the parent from the
earliest pinned child-metadata entry (discriminator absent or
`"child_metadata"`, excluding entries carrying `child_session_id`) and sets
`kind = "subagent"`, without changing `PROTOCOL_VERSION`.
`stop_subagent` cancels silently with no notification entry; status event
sinks may still record a failed status.

### Shared budget

`loom-subagent` provides a session-lifetime `RolloutBudget` (`Arc` accumulator
held by `SubagentRuntime` and shared with the parent middleware stack and all
children): weighted cost is `output_tokens * sampling_token_weight +
input_tokens * prefill_token_weight` using loom's cache-exclusive
`input_tokens` convention, with optional provider-supplied `Usage.budget_units`
(parsed by provider adapters when reported) and `record_units` taking
precedence per call; accounting is monotonic, saturates overflow, ignores
NaN/infinite/negative units, charges compaction, and never resets until the
root session ends or restarts. `[subagent.budget]` configures `enabled`,
`enforce_limit` (default true), `limit_tokens`, `reminder_at_remaining_tokens`,
and weights, validated fail-closed. `BudgetMiddleware` sits inside
`RetryMiddleware` and after compaction: it records usage after each model
response and, when enforced exhaustion is reached, replaces the terminal
`ModelEvent::Message` with the non-retryable `InvalidRequest` budget error
(`with_retryable(false)`) so the triggering turn ends. It never cancels
siblings or blocks spawn; other agents fail on their own responses.
`ProviderSummarizer` charges compaction usage to the same budget. Reminders are
request-only user messages with `<rollout_budget>` tags computed from current
remaining tokens each request (no acknowledgement state; absent from JSONL;
recomputed after compaction). Advisory mode (`enforce_limit = false`) keeps
recording and reminding and caps consecutive notification wake turns at
`ADVISORY_WAKE_TURN_LIMIT = 8`; a normal user turn resets the counter and
entries beyond the cap are still appended without queuing wake inputs.

### Worktree and TUI

Worktrees are created before child metadata, with rollback deleting the child
session and worktree on metadata or parent-record failure and launcher
`abort_child` rollback removing spawned resources after runtime refusal. Diff
summaries use a temporary `GIT_INDEX_FILE` under the worktree git dir (real
index untouched) and fall back to `git diff --stat HEAD` with a warning on
staging failure; `[subagent] worktree_cleanup` is `keep` (default),
`clean_on_success`, or `clean`, applied through `ChildAgentRunner::finalize_child`
on every exit path including timeout and dropped/abandoned runs, with failure
and timeout diff summaries attached to failure notifications; the finalizer
runs before cleanup removes the worktree. `[subagent] child_session_cleanup`
is `keep` (default) or `delete_on_failure`, deleting the child session on
`Failed` and `TimedOut` exits only (append-only parent records remain).
Extension/MCP tools reused inside
a child worktree remain bound to the parent workspace; built-in workspace tools
are rebound by recorded tool origin. `loom-tui` renders `ToolUpdate::Progress` as a bounded transient
progress block, renders host-classified custom transcript items from the
configured `TranscriptItemRendererRegistry` (the coding host registers
`SubagentNotificationRenderer`) as dedicated cells in snapshots and live
events, and adds a per-tab read-only child side
panel (`Alt+O` default, remappable; `Esc` or toggle closes; scroll actions
target the panel while open; horizontal split only at width >= 80 with the side
at 2/5 clamped 24..60). Opening loads history through read-only
`session/history` and seeds the panel event cursor from
`child_event_cursor` before replaying buffered events; unmatched child-session
events route to the matching ready panel on the same connection; closing emits
no unsubscribe and never touches the parent subscription.

## Alternatives considered

**Sync-only delegate (defer background forever).** Rejected: background
children, notifications, and resumable sessions close the main capability gap
against Codex, ZCode, and AgentScope; the definition layer alone still blocked
the parent for the whole child run.

**ZCode-style markdown frontmatter definitions.** Rejected: loom already has
layered TOML with `trust_project`; a second file format would duplicate config
loading and trust rules. The framework abstraction still lets another host
implement markdown definitions.

**Keep `Fork` and `AgentMailbox` contracts.** Rejected: the mailbox trait does
not model steer-while-running, resume-from-store, and parent notification;
unimplemented contracts mislead other hosts. Fork remains unimplemented.

**USD cost budget.** Rejected: Codex counts weighted tokens and optional
provider budget units; cost depends on catalog pricing that may be absent.

**Side panel via independent `session/subscribe` on the child session id.**
Rejected: `load_or_get` would create a second server runtime writing the same
child JSONL. Forwarding child events through the parent runtime and reading
history directly from the store keeps a single writer.

**Text-prefix synthetic notifications.** Rejected for storage: a dedicated
entry kind keeps history filtering structural. The projection still emits a
fixed `[subagent notification: <kind>]` text prefix because protocol events
carry user messages; the coding host's `TranscriptItemRenderer` recognizes
that prefix so `loom-tui` still renders generic custom items.

**Mid-turn steer for notifications arriving during an active turn.** Rejected:
the app-server runtime holds the backend lock across a whole turn, so the wake
listener cannot drain inputs until the turn ends; the wake input is promoted as
a follow-up wake turn, which still delivers the notification at the next model
call boundary.

## Consequences

Benefits: child permissions are provably a subset of the parent's; named
definitions select model, tools, narrowing mode, and limits; children inherit
parent tools, middlewares, and hooks with recursive/interactive tools trimmed
by depth; foreground and background delegations share concurrency slots and
timeouts; background completion, child reports, and cold resume work through
persisted notifications and a process-lifetime registry; the shared budget
bounds parent and descendant tokens; the TUI shows child progress and a live
read-only child transcript without a second runtime.

Costs and limits: app-server active-turn wake delivery happens after the
current turn ends rather than mid-turn; nested-child notifications append to
the immediate parent session without waking the root runtime; background
children and their registry are lost when the parent process exits (only
finished children can cold-resume from persisted metadata); extension/MCP
tools bound to the parent workspace are not rebound for worktrees; the
budget-exceeded response is replaced by an error event, so its assistant
message is not persisted and session usage summaries omit that final response's
tokens while the budget accumulator still charges them; reminders are
request-only rather than persisted history items; worktree resume fails clearly
if the worktree was cleaned after a successful run; background start
requires a tokio runtime (a fallback thread runtime is used when none is
ambient).

## Verification

Covered by `crates/loom-policy/tests/narrowing.rs`;
`crates/loom-subagent/tests/{definitions,tool_filter,subagent_runtime,parent_child,background,budget,lifecycle_races,limits_and_timeout,runtime_hardening,runtime_publication,send_input_false_steer,host_integration,notifications,settings,background_bounds}.rs`;
`crates/loom-session/tests/subagent_notification.rs`;
`crates/loom-protocol/tests/{session_list_entry,session_history_wire,wire}.rs`;
`crates/loom-app-server/tests/{wake,child_events,session_parent}.rs`;
`crates/loom-coding-agent/tests/{subagent_definitions,subagent_delegate,subagent_parallel,subagent_worktree,subagent_finalization,subagent_host,subagent_records,subagent_background,subagent_send_outcomes,subagent_messaging,subagent_budget,subagent_child_events,subagent_bindings,subagent_context_derivation,subagent_extension_definitions}.rs`;
and `crates/loom-tui/tests/{transcript_events,transcript_subagent,app_subagent_panel,view_subagent_panel,keymap_subagent,app_selection}.rs`.
