# Agent Note: JSON-RPC app-server protocol

Status: implemented

## Problem

Loom had no protocol boundary: the only JSON-RPC implementation in the tree was
the MCP client, and the coding agent was a REPL that rendered `AgentEvent`s in
process. A frontend (TUI, desktop, web shell) could not drive a loom session,
observe streaming thinking/text/tool events, answer permission approvals, or
resume after disconnect. The v2 baseline deferred a runtime-first protocol
boundary; this note defines it. It builds on the structured errors from
[Error taxonomy and retry](2026-12-16-error-taxonomy-and-retry.md), the media
and attachment contract from
[Multimodal media contract](2026-12-16-multimodal-media-contract.md), and the
framework baseline in
[Loom harness v2 architecture](2026-12-16-loom-harness-v2.md). The
[minimal core redesign](2026-12-16-minimal-core-redesign.md) extends the
protocol with command/extension discovery and reload methods and an `api_version`
field in the initialize result. The
[TUI frontend and app client](2026-12-17-tui-frontend-and-app-client.md) note
adds `session/set_thinking` and workspace file search (`files/search`,
`files/search/cancel`), plus `loom-app-client`, snapshot
`info`/`state_changed` and context usage, structured user-input options, and
`approved_always` persistence. Extension custom UI adds bounded declarative
`UiDocument` notifications (`extension/ui/show`, `update`, `close`) and
`extension/ui/resolve`; connection-scoped `session/unsubscribe` detaches a
session runtime from a connection (34 methods total).

## Decision

### Crate split

- **`loom-protocol`**: wire-only layer — JSON-RPC 2.0 envelope, LF-only line
  codec, method names, error codes and all params/result/event serde types. It
  carries no session, provider, or transport runtime logic. Its only domain
  dependency is `loom-core` (contracts only, for embedded core types such as
  `Message`, `ContentBlock`, `LoomError`, `ArtifactRef`, `PendingInteraction`,
  `CompactionTrigger`, `RetryOutcome`); other dependencies are serde,
  serde_json, thiserror, and optional tokio `io-util` behind the `io` feature.
  Wire fields are **snake_case** throughout, matching core serde output so core
  types embed without duplicate DTOs.
- **`loom-app-server`**: host library — connection/request dispatch, session
  registry, translation of core events to protocol events, permission and
  user-input broker bridge, attachment/blob plumbing, durable journal,
  bounded workspace file search (`search.rs`), `session/event` emission. It
  depends on `loom-core`, `loom-protocol`, and
  `loom-session` only, never on `loom-coding-agent`. Host integration is a
  `SessionBackend` trait (session id, model, store, permission broker,
  user-input broker, extension UI broker, steering handle, `run_turn`,
  `compact`, plus default control hooks `set_model`, `set_permission_mode`,
  `set_thinking_level`, `fork`, `plan`, `models`, `session_info`,
  `context_window`, `context_usage`, `usage_summary`, `list_commands`,
  `run_command`, `list_extensions`, `reload_extensions`, and
  `approval_recorder`) plus `SteerSink` and a `BackendFactory`.
  `ApprovalRecorder::remember_tool_approval` returns a `RememberedApproval`
  matcher that auto-allows matching calls in the same runtime.
- **Reference binary**: `loom --app-server [--workspace <dir>]` in
  `loom-coding-agent` (which depends on `loom-app-server`) through
  `app_server_factory`, reusing the existing config, session, tools,
  permissions, blob store and compaction. One workspace per process; the
  workspace defaults to the current directory and `--resume` is rejected in
  app-server mode. It shares `.loom/sessions`, layered TOML config and
  `.loom/blobs` with the REPL so sessions are mutually resumable. stdout
  carries protocol frames only; diagnostics go to stderr. `session/create { model? }`
  uses the config-resolved model when omitted and validates explicit models
  against the catalog (unknown model → `invalid_request`).

### Transport and framing

- Strict JSON-RPC 2.0 over stdin/stdout with the `"jsonrpc":"2.0"` member on
  every request, notification, and response.
- LF-only line framing: split on `0x0A`, strip only a trailing `\r`. Maximum
  frame size default 4 MiB (`DEFAULT_MAX_FRAME_BYTES`, configurable via
  `ServerConfig::max_frame_bytes`); a 512 KiB base64 attachment chunk fits well
  inside it.
- Invalid UTF-8 or JSON → `-32700 parse error` (with `RequestId::Null`
  serialized as `null` when no id is available) and reading continues; an
  oversized frame → error response then close the connection; blank/whitespace
  lines are skipped; batch arrays are rejected with `-32600`; unknown
  notifications are ignored; request `id` values (number or string) are
  preserved in responses.
- Error codes: standard `-32700/-32600/-32601/-32602/-32603` plus domain
  `-32001 not_initialized`, `-32002 session_not_found`, `-32003 invalid_state`,
  `-32004 cancelled`, `-32005 timed_out`, `-32006 unsupported_media`,
  `-32007 attachment_error`, `-32008 storage_error`; `error.data` is the
  structured `ErrorInfo` (`LoomError`). Runtime agent/model/tool failures are
  events, not JSON-RPC error responses.
- `serve(reader, writer, ServerConfig, factory)` takes any async reader/writer.
  `ServerConfig::new(blob_store)` defaults the bounded outbound queue to 1024,
  the event journal to 4096 events, and the per-response artifact read cap to
  1 MiB. Builders `with_journal_dir`, `with_store`, and `with_models` configure
  durable journal persistence, the store used by catalog operations without a
  registered runtime, and the fallback `model/list` source.

### Handshake

`initialize` must be the first request (anything earlier returns `-32001
not_initialized`); handshake and pre-initialize requests run inline, and
post-initialize requests are dispatched concurrently. Params
`{ client_info: { name, version }, protocol_version: u32, capabilities? }`;
result `{ server_info: { name, version }, protocol_version: 1, api_version,
capabilities: { attachments, streaming: { text, thinking, tool_input,
tool_output }, media: [image, audio, video, file], steering: ["steer",
"follow_up"], compaction_events, retry_events, methods, durable_journal,
ui_descriptors?, ui_rich_documents?, ui_resources?, permission_modes?,
approval_recorder? } }`.
`api_version` is the extension host API version supported by the server
(absent or zero from older servers that do not host extensions). `methods`
lists the registered request methods: built-ins in `loom_protocol::methods::ALL`
order (34 methods) plus sorted custom methods filtered by
`BackendCapabilities` and host method gates; `durable_journal` is true only
when `ServerConfig::journal_dir` is set. `permission_modes` advertises accepted
mode names (including host custom modes), and `approval_recorder` advertises
whether `approved_always` can persist. `BackendCapabilities` gates built-in
caps, custom methods (`MethodGate` predicates or named host capabilities), and
custom permission modes. Client `capabilities.extension_ui` is a top-level
boolean or `{ slots, rich_ui, ui_resources }` object: `true` enables extension
custom UI notifications; absent or false means unsupported.
`PROTOCOL_VERSION` remains 1; added fields/methods are advertised through
snapshot info and `capabilities.methods` for feature detection. A
mismatched version returns `-32600 invalid_request` with
`details.supported_protocol_versions: [1]`; a duplicate `initialize` returns
`-32003 invalid_state`; absent capability fields mean false.

### Session events

One server notification method, `session/event`, with params
`{ session_id, log_epoch, seq, event_id, timestamp, event: { type, ... } }`
where `timestamp` is Unix milliseconds and `event_id` is a protocol-level UUID.
`seq` is the durable per-session log sequence within `log_epoch`; it counts
persisted events only, and transient events carry the current durable `seq`
without advancing it. The protocol owns an 18-variant `SessionEvent` enum
decoupled from core `AgentEvent` (with core emitting the missing facts).
Event types, snake_case:

- lifecycle: `agent_start`, `agent_end { reason }`
- turn: `turn_start { turn_id, index }`, `turn_end { turn_id, index, usage?, context?, stop_reason?, reason? }`
- message: `message_start { message_id, role, turn_id }`,
  `message_delta { message_id, delta }`, `message_end { message_id, message, usage?, context? }`
- tools: `tool_start { tool_call_id, tool_name, arguments }`,
  `tool_update { tool_call_id, tool_name, update }`,
  `tool_end { tool_call_id, tool_name, result, is_error, error?, duration_ms?, truncated? }`
- interactions: `interaction_pending { interaction }`,
  `interaction_resolved { interaction_id, resolution }`
- retry: `retry_start { attempt, delay_ms, reason, status_code?, provider_code? }`,
  `retry_end { attempt, outcome: succeeded | exhausted | cancelled }`
- compaction: `compaction_start { trigger }`,
  `compaction_end { trigger, outcome: compacted | skipped | failed, context?, error? }`
- state: `state_changed { info }` when visible `SessionInfo` changes through
  control calls or the post-turn/manual-compaction refresh
- failure: `error { error, turn_id? }`

`ContextUsage { prompt_tokens, context_window }` is carried on `info.context`
and the optional `context` fields above for assistant `message_end`,
`turn_end`, and successful manual `compaction_end`.

Deltas are block-indexed: the protocol owns its `MessageDelta`:
`text_delta { index, delta }`, `thinking_delta { index, delta }`,
`thinking_signature_delta { index, delta }`, `tool_call_start { index, id, name }`,
`tool_call_args_delta { index, delta }`, `block_end { index }`. Core
`MessageDelta` mirrors the same shape with `SignatureDelta`, mapped to
`thinking_signature_delta` on the wire. `turn_id` and `message_id` are
protocol-level UUIDs (not stored in core `Message`); `usage` appears on
assistant `message_end` and `turn_end`; `turn_end.reason` is set only on the
terminal `turn_end` synthesized when the agent ends without emitting one
(cancel/error); `agent_end` is synthesized when a backend run returns `Ok`
without one, and per-turn usage/stop-reason state resets at `turn_start`.
`tool_update` (`stdout_delta` / `stderr_delta` / `progress`) is transient: it
streams live with the current durable `seq` without advancing it, is excluded
from in-memory and durable journals, and is never replayed or counted in replay
coverage; unknown tool update payloads fall back to `progress`. Compaction
trigger includes `manual`.

### Resume, replay and snapshots

- Each session runtime keeps an in-memory bounded event journal, a `log_epoch`,
  and a per-session monotonic durable `seq` starting at 1. `RuntimeShared::emit`
  assigns `seq` for persisted events (transient events reuse the current `seq`),
  records the event in the journal, and enqueues the `session/event`
  notification while holding the state lock across the awaited enqueue, so seq
  order, journal order, and outbound order stay identical and backpressure is
  applied without dropping events.
- `log_epoch` is fixed per session runtime from a process-global counter in
  memory-only hosts; a new runtime after reload or process restart gets a new
  epoch. When `ServerConfig::journal_dir` is set, the journal persists to
  `<dir>/<session_id>.jsonl` (one `SessionEventParams` per line) and the epoch
  to `<dir>/<session_id>.epoch`; a missing or zero epoch file generates a fresh
  non-zero epoch. A malformed journal line is treated as a truncated tail and
  the valid prefix is rewritten atomically. Appends flush while under
  `max_journal_events`; once the persisted count reaches the bound, each new
  event rewrites the file atomically with the retained tail. Journal write
  errors are ignored. Opening a journal restores the persisted epoch, the last
  journaled `seq`, and the bounded tail; transient events are not journaled.
- `session/unsubscribe { session_id }` removes the connection's runtime
  registration (`unsubscribed: true`) and suppresses later emits from that
  runtime; it is idempotent and connection-scoped, returning `unsubscribed:
  false` for unregistered or nonexistent ids without touching storage or other
  connections. It rejects `-32003` while a turn or compaction is active, closes
  pending extension UI with reason `"unsubscribed"` on success, leaves
  persisted pending interactions unresolved, and closes the runtime journal
  handle without deleting files; a later load/subscribe creates a fresh runtime.
- `session/subscribe` / `session/resume` with `{ after_seq, log_epoch }` replay
  missing persisted events after the response when the epoch matches and the
  journal still covers `after_seq + 1` contiguously through the current `seq`;
  transient events carry no durable sequence of their own and never affect
  coverage. A gap, stale epoch, or cursor beyond `seq` yields a fresh snapshot
  with the runtime's epoch and `replayed: false`. `session/resume` requires both
  cursor fields; `session/subscribe` accepts them as optional. `session/load`
  and `session/subscribe` pause an active turn around snapshot construction and
  replay so queued `message_end` events cannot duplicate messages already in the
  snapshot. Clients use `SessionCursor` over durable events and adopt the
  authoritative snapshot on `Gap` or `EpochChanged`, including when a
  subscribe response reports `replayed: true`.
- The JSONL session log remains the single source of truth for transcripts. The
  durable event journal is an opt-in, bounded replay cache derived from emitted
  events; when replay is impossible the snapshot from the session log is the
  fallback.
- Snapshot: `{ session_id, log_epoch, seq, status: idle | running,
  active_turn?, info: SessionInfo, messages: [{ entry_id?, message }],
  pending_interactions, usage? }`, where `info` holds optional name, model,
  permission mode, thinking level, plan state, context usage, and host-defined
  `metadata`; `messages` is the projected model-visible transcript (system-free,
  post-compaction) and pending synthesized messages have no `entry_id`; and
  `usage` is the optional `SessionUsageSummary` (input/output/cache-read/
  cache-creation tokens plus optional `cost_usd`) refreshed from the backend at
  runtime creation and after each turn. Visible metadata changes emit
  `state_changed`.

### Methods

`initialize`, `model/list`, `session/create { model?, cwd? }`, `session/load` (optional `cwd`),
`session/subscribe`, `session/unsubscribe`, `session/resume`,
`session/prompt { session_id, content:
[{ type: "text", text } | { type: "attachment", ... }], streaming_behavior:
"steer" | "follow_up" }`, `session/cancel`, `session/compact`, `session/list`,
`session/set_model`, `session/set_permission_mode`, `session/set_thinking`,
`session/fork`, `session/plan`, `session/set_name`, `session/delete`,
`interaction/resolve`,
`attachment/begin`, `attachment/chunk`, `attachment/commit`,
`attachment/abort`, `artifact/read`, `command/list`, `command/run`,
`extension/list`, `extension/reload`, `files/search`, `files/search/cancel`,
`extension/ui/resolve`, plus `session/event` and extension UI
(`extension/ui/show`, `extension/ui/update`, `extension/ui/close`)
notifications. A
prompt attachment item flattens `AttachmentRef` alongside its `type` tag; the
server verifies the referenced blob exists before building
`MediaSource::Artifact` input.

### Control methods

`loom-protocol` defines the control methods and `handlers/control.rs`
implements them through the default `SessionBackend` hooks:

- `model/list { session_id? }` returns `{ models: [{ id, provider,
  context_window, max_output_tokens }] }` from the selected session backend,
  the host's `models` source, the first registered runtime's backend, or an
  empty list.
- `session/list {}` returns stored session summaries with the latest
  `session`-namespaced custom entry name, leaf, entry/message counts,
  `updated_at` (Unix ms), latest branch `model`, and optional generic
  `relationship: { parent_session_id?, kind? }` populated by the host's
  `SessionListDecorator`, sorted newest first then by id; it requires a
  configured store or a registered runtime's store.
- `session/set_model { session_id, model }`, `session/set_permission_mode
  { session_id, mode }`, and `session/set_thinking { session_id, level }` load
  the session on demand, require an idle session, validate non-empty model /
  advertised permission mode (builtin modes plus host `permission_modes`, unknown
  modes fail closed) / thinking level (empty is `-32602`), and update
  per-session state; effective values are persisted and advertised through
  `state_changed`.
- `session/fork { session_id, from_entry_id? }` requires an idle session and
  returns the resulting `leaf`.
- `session/plan { session_id, active? }` queries or toggles plan mode and
  returns `{ session_id, active, plan? }`.
- `session/set_name { session_id, name }` rejects an empty name, verifies the
  session exists, appends a custom entry with namespace `session` and
  `data: {"name": ...}`, and returns the name.
- `session/delete { session_id }` verifies the session, removes the runtime,
  marks the session deleting so concurrent load/prompt requests fail closed,
  cancels an active turn, resolves pending interactions with `"cancelled"`,
  awaits/aborts the turn task, closes the journal, deletes the stored session,
  and removes durable journal files only on success; a missing session returns
  `-32002`. Connection shutdown similarly clears queued work, cancels active
  turns, resolves pending interactions, and awaits/aborts in-flight turn tasks
  with a bounded wait before returning.

`session/prompt`, `session/cancel`, and `session/compact` operate only on a
session already registered on the connection by create/load/subscribe/resume;
an unregistered session returns `session_not_found`. `session/set_model`,
`session/set_permission_mode`, `session/set_thinking`, `session/fork`, and
`session/plan` load the session on demand.

### Commands and extensions

`handlers/commands.rs` implements the command and extension methods through
`SessionBackend` hooks:

- `command/list { session_id }` returns `{ commands: [{ name, description,
  kind, source?, argument_hint?, output_action, action?, hidden?,
  overrides_local? }] }` where `kind` is an origin hint (`extension`, `skill`,
  `template`, or `builtin`). `output_action` is `display` or
  `submit_to_model`; `action` is an optional generic UI action kind
  (`pick_model`, `pick_session`, `pick_thinking` with `options`, `pick_fork`,
  `pick_tree`, `attach`, `show_usage`, `new_session`, `rename_session`,
  `compact`); `hidden` removes a descriptor from client palettes while keeping
  it runnable; `overrides_local` lets a server descriptor replace a same-named
  client-local command. It is read-only and loads the session on demand.
- `command/run { session_id, name, arguments? }` rejects an empty name,
  requires an idle session (`invalid_state` while a turn is running), and
  returns `{ output }` text from the backend's command path.
- `extension/list { session_id }` returns `{ generation, extensions }` with
  `ExtensionInfo { name, version, source?, api_version?, capabilities, errors }`,
  including failed extension loads and their errors. It is read-only and loads
  the session on demand.
- `extension/reload { session_id }` requires an idle session and returns
  `{ reloaded }`.

### Workspace file search

`loom-app-server::search` and `handlers/files.rs` implement session-free,
on-demand workspace path search through `ServerConfig.workspace.root`:

- `files/search { search_id, query, limit? }` validates non-empty
  `search_id`, query length at most 512 bytes, and `limit` 1..=200 (default
  50), returning structured `-32602` reasons `empty_search_id`,
  `query_too_long`, and `invalid_limit`. A whitespace query returns an empty
  success without walking; a missing or non-directory workspace returns
  `-32003` (`workspace_not_configured`, `workspace_root_invalid`).
- Traversal runs on a blocking worker thread with `SearchLimits` defaults of
  50,000 entries, depth 32, and 2 seconds; it never follows symlinks or reads
  file contents, skips `.git`, `.loom`, `node_modules`, `target`, and hidden
  entries unless the query starts with `.`, and applies workspace plus nested
  `.gitignore` rules (last match wins, negation, anchors, directory-only,
  `*`/`?`/`**`). Results are ranked by case-insensitive subsequence score with
  basename/prefix preference, sorted by score then path, carry character
  `indices` into workspace-relative `/` paths, and set `truncated` when
  bounded by `limit` or traversal limits.
- `ConnectionState.searches` tracks active ids per connection as
  `CancellationToken`s. `files/search/cancel { search_id }` removes and
  cancels an active token, returning `cancelled: true` (the in-flight search
  maps `LoomError::cancel` to `-32004`), and returns `cancelled: false`
  idempotently for unknown/finished ids. Duplicate active ids are rejected
  with `-32003` (`search_already_active`) rather than cancelling the prior
  search so a late cancel cannot target a newer one. A drop guard removes
  completed/failed searches and connection shutdown cancels all active ones.

### Extension custom UI

`loom-protocol::ui` carries bounded declarative UI documents (`UiDocument
{ title?, body }` with `type`-tagged `text`/`row`/`select`/`confirm`/`input`/
`form`/`list`/`progress` nodes, `deny_unknown_fields`), `ExtensionUiAction`
(`submitted`/`cancelled`), `ExtensionUiResponse { action, values }`, show/
update/close notification params, and `extension/ui/resolve { session_id,
request_id, action, values? }` -> `{ request_id, resolved }`.
`validate_ui_document` enforces bounded serialized bytes (64 KiB), nodes
(256), depth (8), text (4096 bytes), id syntax/uniqueness, http(s)-only links
with hosts, select defaults, list items, and progress bounds; response values
are scalar only with bounded keys, strings, and entries. Validation failures are
structured `InvalidRequest` (`invalid_ui_document`/`invalid_ui_values` with
`path`) and fail closed before emission or pending-state changes.

`loom-app-server::extension_ui` provides `ExtensionUiShared` and
`ProtocolExtensionUiBroker` implementing the `SessionBackend`-facing
`ExtensionUiBroker` trait (`show`, `update`, `close`, `wait`, `close_session`).
Each connection tracks the `initialize.capabilities.extension_ui` boolean in
`ConnectionState.extension_ui`; unsupported `show` returns `-32602`
(`extension_ui_unsupported`) immediately without pending state or notification.
Requests carry a UUID `request_id` bound to session id, extension name, and
generation. The broker registry is a private `std::sync::Mutex` never held
across awaits, so backends can show/update/wait from command or turn execution
while the resolve handler completes without taking backend or runtime locks.
`resolve` validates values before state changes and is idempotent: wrong
session, unknown, and already-resolved ids return `resolved: false` without
touching pending state. `show`/`update` emit `extension/ui/show`/`update`;
`close`, timeout (default 300 seconds, `ServerConfig::with_extension_ui_timeout`,
`-32005` with `details.reason: "timeout"`), `session/cancel`
(`cancelled`), `session/delete` (`session_deleted`), `session/unsubscribe`
(`unsubscribed`), `extension/reload` (`extensions_reloaded`), and connection
shutdown (`connection_closed`) emit
`extension/ui/close` and fail waiters with cancelled errors (timeout for
timeouts). The resolve handler and broker paths do not acquire backend or
runtime state locks; session delete and reload close pending UI after
releasing their backend lock.

The extension-facing half lives in `loom-ext`, `loom-script`, and the coding
agent without adding protocol methods. `loom-ext::capability` adds
`UI_REQUEST = "ui:request"` to `STANDARD_CAPABILITIES`; `loom-ext::ui` mirrors
the protocol `UiDocument`/`UiNode`/`UiListItem`/`ExtensionUiAction`/
`ExtensionUiResponse` JSON shapes without depending on `loom-protocol` and
defines the async `ExtensionUiBroker` trait (`show`, `update`, `close`,
`wait`) with `ExtensionUiRequest { extension, generation, document }` and
`ExtensionUiHandle { request_id, extension, generation }`.
`ExtensionContext::with_ui_broker` carries an optional
`Arc<dyn ExtensionUiBroker>` and exposes `show_ui`, `update_ui`, `close_ui`,
`wait_ui`, and `request_ui`, validating `ui:request`, the current generation,
broker presence, and handle ownership before broker calls; `ExtensionHost` and
`ExtensionOptions` propagate the broker to every extension context and reloads
preserve it. `loom-script` exposes `ctx.show_ui`, `ctx.update_ui`,
`ctx.close_ui`, `ctx.wait_ui`, and blocking `ctx.request_ui` on tool, command,
hook, event, and middleware context tables (hooks/events receive the context
as a second Lua argument); JSON-shaped document tables normalize empty tables
to empty lists in list fields, and each broker call is bridged onto a scoped
helper OS thread with its own current-thread Tokio runtime and joined so
synchronous Lua callbacks never block on the actor's current-thread runtime
(the actor still blocks for the call, bounded by broker wait timeouts; the Lua
instruction timeout hook cannot preempt it). `loom-runtime` carries the session
UI broker slot wired through `UiFacet::set_extension_ui_broker` (historically
`SessionBackend::set_extension_ui_broker`) and `RuntimeUiBrokerBridge`
implementing `loom_ext::abi::UiBrokerBackend` (historically
`loom_ext::ExtensionUiBroker`): it reads the
slot at call time, converts UI types via `loom-ui-contract`, binds
session/extension/generation/request ids, maps responses and errors, and fails
immediately with a structured `Config` error when no broker is installed
(headless/direct sessions fail closed). The app-server installs
`ProtocolExtensionUiBroker` after session creation, and stale generations fail
in the extension context before any broker call while reload still closes
pending session UI. `ui://` resource declarations are session-scoped metadata
held by `ExtensionUiShared`, validated and capability-filtered, and cleared on
session close, unsubscribe, extension reload, delete, and connection shutdown;
the protocol exposes declarations in snapshots without a message channel or
client rendering path.

### Concurrency, prompt, cancel and compaction semantics

- Multiple sessions may be active per connection; one active turn per session;
  turn execution holds the session backend lock while state mutations use the
  runtime state lock.
- Prompting an idle session starts a turn and returns `{ turn_id, queued: false }`;
  a prompt received while a turn is running with `steer` uses the backend's
  `SteerHandle` (steers issued before the turn task installs the handle are
  buffered in `pending_steers`), and `follow_up` allocates a new `turn_id`,
  queues the next user message and returns `queued: true`. At turn end the
  next queued follow-up is promoted atomically with clearing the active turn so
  a concurrent prompt cannot start a second turn in the gap. Prompting while
  compaction is in progress returns `invalid_state`.
- The turn task drives `SessionBackend::run_turn` through an unbounded callback
  channel plus a biased select: while it awaits an outbound enqueue for one
  event, the run future is not polled, so backpressure reaches the agent without
  dropping events. `Translator` maps core `AgentEvent`s: assistant
  message start/delta/end share one message id; user `message_start`/`message_end`
  are synthesized for prompts and promoted follow-ups; `turn_start`/`turn_end`
  carry a per-prompt `turn_id` and the core turn index; a running turn that ends
  without a core `TurnEnd` gets a terminal `turn_end` with `reason`;
  `tool_end.duration_ms` is measured from `tool_start`; `truncated` is parsed
  from the output-budget note text; oversized tool text blocks are previewed to
  a 32 KiB head+tail; `run_turn` errors emit `error`, a closing `turn_end` with
  reason `error` when a turn is open, and `agent_end` (synthesized when the
  backend returns `Ok` without one).
- `session/cancel` returns `{ status: "cancelling" | "no_active_turn" }`
  immediately; when a turn is active it also resolves all pending interactions
  as denied with reason `"cancelled"` (persisted and emitted). Terminal state is
  authoritative via the `turn_end` event (reason cancelled).
- `session/compact` rejects with `invalid_state` while a turn is running or
  another compaction is in progress; otherwise it emits a manual
  `compaction_start`/`compaction_end` pair synchronously and returns
  `{ status: "compacted" | "skipped" }`.

### Approvals and user input

- Pending interactions are a persisted, projected queue; clients call
  `interaction/resolve { interaction_id, resolution }` reusing core
  `InteractionResolution` (`Approved | ApprovedAlways | Denied | Answered`).
  Result
  `{ interaction_id, status: "resolved" | "already_resolved" | "unknown" }` is
  idempotent and never a JSON-RPC error. Resolution searches the connection's
  loaded session runtimes, resolves through `loom_session::resolve_interaction`
  (persisted once), and maps by kind: for tool approval `Approved` → allow,
  `ApprovedAlways` → require a backend `ApprovalRecorder` (otherwise
  `-32602`), call `remember_tool_approval` fail-closed before persisting the
  resolution, and allow; `Denied` → deny, `Answered` → deny ("unexpected answer
  for tool approval"); for user input `Answered` → answer, `Denied` → tool
  error, `Approved`/`ApprovedAlways` → tool error. `InteractionKind::UserInput`
  carries optional `options`, omitted on the wire when empty.
- `ProtocolPermissionBroker` implements both `PermissionBroker` and
  `UserInputBroker`. It registers a oneshot waiter and persists the
  `PendingInteraction` entry (`tool_approval` or `user_input`) before emitting
  `interaction_pending`; a persistence failure denies the approval or fails the
  user-input request (fail closed), and a dropped waiter also fails closed. No
  automatic timeout for tool approvals or user input. Snapshot includes
  `pending_interactions`; changes emit `interaction_pending` and
  `interaction_resolved`.
- On cancel, a turn ending, or connection shutdown, pending interactions are
  persisted as `Denied { reason: "cancelled" }` and resolved events emitted. On
  loading a session not yet in memory (`session/load`, `session/subscribe`,
  `session/resume`, or on-demand control methods), stale pending interactions
  inherited from a previous process are resolved as `Denied { reason: "session
  resumed after interruption" }` before the snapshot is returned; no historical
  events are emitted for those resolutions. `session/unsubscribe` does not
  resolve persisted pending interactions; they remain stored until resolved or
  cleared by load/subscribe/resume.

### Attachments and artifacts

- Upload staging state lives in a per-connection map. Limits: 20 MiB per file,
  512 KiB decoded per chunk, at most 64 chunks, sha256 verification on commit
  (`ring`); `begin` and `chunk` are idempotent/resumable; `commit` stores the
  bytes via the server's `BlobStore` (deduplicating by content address) and
  returns the `AttachmentRef`; `abort` drops the staging entry.
- `artifact/read { ref, offset, limit }` reads arbitrary slices from the blob
  store, capped at `max_artifact_read_bytes` (default 1 MiB) per response.

### Backpressure

Each connection has a bounded outbound queue (default 1024 messages, responses
and notifications sharing one ordered queue); when full, producers await
capacity rather than dropping events. High-frequency tool updates are coalesced
on the producer side (Bash output in ~30 ms windows).

## Alternatives considered

**ZCode V4 snapshot/delta row-projection state machine.** Topic subscriptions
with snapshot/delta frames and a closed set of row/state patch operations are a
heavy frontend state machine that no loom client needed; the shipped
`loom-app-client` consumes ordered events with `seq` plus snapshot replay,
which gives the same reconnect guarantees with a fraction of the surface.

**ZCode envelope without `jsonrpc` or pi's custom `{id?,type}` RPC lines.**
Both are JSON-RPC-shaped but non-standard, so standard tooling, error codes and
JSON-RPC clients do not apply. Strict JSON-RPC 2.0 with domain codes in
`error.data` keeps interoperability while preserving a business fault channel.

**Reverse-RPC approval requests (ZCode legacy).** A server→client request dies
with the connection or process; approvals are volatile. Projecting the pending
queue from session state and resolving via a client request is reconnect-safe
and matches loom's persisted `PendingInteraction` / `InteractionResolved`
entries.

**Durable separate event journal as the source of truth.** Making a second
append-only stream beside the JSONL session log authoritative would create two
sources of truth for what happened. The shipped durable journal is opt-in
(`ServerConfig::with_journal_dir`), bounded by `max_journal_events`, and
remains a derived replay cache with snapshot fallback; the JSONL session log
stays the transcript truth. In-memory hosts keep the original process-scoped
journal behavior.

**camelCase wire with duplicate DTOs.** ZCode-style camelCase requires a second
set of message/content/error types and a lossy translation layer. snake_case
matches core serde output and lets protocol types embed core types directly.

**One process per session / workspace switching at runtime.** A frontend
managing several sessions would spawn and track many processes and cannot
follow a session across workspaces. One connection with a session registry over
a single workspace is simpler; multi-workspace routing stays deferred.

## Consequences

- Frontends get a strict, testable stdio protocol with streaming deltas,
  approvals, attachments, cancellation, and snapshot-based reconnect without
  `loom-core` gaining protocol or I/O types; the host stays decoupled from the
  coding agent through `SessionBackend`.
- The protocol crate depends on `loom-core` contracts to embed core types
  directly instead of duplicating DTOs; the trade-off is that a breaking change
  in core serde shapes is also a wire change and needs a protocol version bump.
- stdio is single-client: two frontends cannot attach to the same server
  process; multi-client transport is out of scope.
- No mid-stream recovery: a provider failure after partial output ends the turn
  with an error event.
- Snapshot replay is process-scoped by default; opt-in durable journal hosts
  replay the retained bounded tail across restarts when the persisted epoch
  matches and the cursor is contiguous, and otherwise fall back to a snapshot.
- Session-mutating requests are serialized per session, so a very slow
  permission wait blocks that session's mutations until resolved or cancelled.
- Coalescing tool updates delays fine-grained stdout visibility by up to the
  coalescing window.
- New crates added files subject to the 1000-line Rust ratchet; the protocol
  and host modules were split up front (`handlers/`, `runtime.rs`, `turn.rs`,
  `translate.rs`, `broker.rs`, `attachments.rs`, `journal.rs`).
- Command execution and extension reload are serialized behind the same idle
  session rule as other mutations, so a running turn blocks them until it ends
  or is cancelled; read-only lists load sessions on demand and never block.

## Verification

- `crates/loom-protocol/tests/wire.rs`, `commands_wire.rs`,
  `session_list_entry.rs`, `session_history_wire.rs`, `extension_state_wire.rs`,
  `ui_descriptors.rs`, and unit tests round-trip the envelope, params, results
  (including `InitializeResult` `api_version`, command descriptors with
  `output_action`/action/hidden/overrides, session relationship, and
  extension UI descriptors/resources), and every `SessionEvent` variant as
  snake_case JSON; the LF codec enforces frame limits and malformed-input
  behavior (invalid UTF-8, batch arrays, blank lines, `RequestId::Null`).
- `crates/loom-app-server/tests/`: `handshake.rs` (ordering, version, duplicate
  rules, capabilities), `session_flow.rs` (create/prompt/streamed
  thinking/text/tool events, compact, cancel), `subscribe_resume.rs` (replay
  from `after_seq`, snapshot fallback on stale epoch/gap, durable journal and
  epoch replay, stale pending cleanup), `steering.rs` (steer and follow-up
  queuing), `approvals.rs` (persisted pending, idempotent resolution,
  cancel denial), `always_allow.rs` (`approved_always` recorder behavior,
  fail-closed without a recorder, same-runtime auto-allow), `user_input.rs`
  (persisted user-input interactions, options, fail-closed paths),
  `attachments.rs` (upload limits, sha256, commit, abort, `artifact/read`),
  `control.rs` (`model/list`, `session/list`, `set_model`,
  `set_permission_mode`, `set_thinking`, `fork`, `plan`, `set_name`, `delete`),
  `session_state.rs` (`state_changed` metadata, thinking updates),
  `commands.rs` (`command/list`,
  `command/run`, `extension/list`, `extension/reload` and idle-session rules),
  `usage_summary.rs` (snapshot usage totals), `search_loader.rs` (ranking,
  indices, gitignore and skip rules, symlink escapes, truncation, cancelled
  tokens), `workspace_search.rs` (wire results, limits, invalid params and
  workspace state, session-free/active-turn search, cancel registry), and
  `streaming.rs` (bounded outbound backpressure without drops),
  `extension_ui.rs` (submitted/cancelled resolution, wrong-session/unknown
  idempotence, capability gating, update/close, timeout, document validation
  rejection, session delete/reload/connection-shutdown cleanup); protocol
  `commands_wire`, `files_search_wire`, and `extension_ui_wire` tests round-trip
  the command/extension, file-search, and extension UI wire types.
- `crates/loom-app-client/tests/*` drive the typed client over in-memory duplex
  streams (client flow, cursors/state helpers, attachment upload, file
  search, extension UI notifications/resolve and capability advertisement,
  mock peer); `crates/loom-tui/tests/*` cover rendering snapshots and
  app state. `crates/loom-coding-agent/tests/app_server_components.rs` also
  exercises workspace file search through the in-process duplex.
- Extension UI extension-facing coverage: `crates/loom-ext/tests/extension_ui.rs`
  and `crates/loom-script/tests/extension_ui.rs` cover capability/broker/stale
  generation failures, document/response roundtrips, and Lua context UI calls;
  `crates/loom-coding-agent/tests/extension_ui.rs` (feature-gated) covers
  slot-installed brokers after session creation, missing-broker fail-closed,
  stale tools after reload, package capability gating, and a real app-server
  `command/run` flow issuing `extension/ui/show`/`update`, resolving, and
  returning the response, plus capability-unsupported failure; the coding
  agent's `extension_ui` unit tests cover the adapter and JSON conversions.
- `crates/loom-coding-agent/tests/app_server_e2e.rs`, `app_server_flows.rs`,
  `app_server_errors.rs`, and `app_server_usage.rs` drive the real `loom
  --app-server` binary/backend over in-memory duplex pipes with
  `ScriptedProvider` against a tempfile workspace, covering protocol flows,
  control methods, error mapping, usage summaries, and the REPL session-store
  sharing; `repl.rs` covers CLI argument parsing (`--app-server`,
  `--workspace`, `--resume` rejection, headless conflicts); `tui_frontend.rs`
  and `tui_e2e.rs` cover the in-process TUI connection and PTY flows.
- `loom-core` stays free of I/O and protocol types; `loom-app-server` does not
  depend on `loom-coding-agent`; `loom-protocol` stays wire-only,
  `loom-app-client` depends only on `loom-core`/`loom-protocol`, and
  `loom-tui` depends only on `loom-protocol`/`loom-app-client`.
  `docs/protocol.md` documents the user-facing protocol surface.

## Deferred

- Multi-workspace routing and multi-client transports.
- Server-initiated requests (approvals and user input are client-resolved
  pending state).
- Unbounded exact historical delta replay beyond the bounded durable journal
  tail; replay across restarts requires `ServerConfig::with_journal_dir`.
- Mid-stream recovery after partial model output.
