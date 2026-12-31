# loom app-server protocol

The app-server protocol lets a client drive a loom session over a single
bidirectional stdio connection. It is a strict JSON-RPC 2.0 protocol with
snake_case fields, defined by the wire-only `loom-protocol` crate and served by
the `loom-app-server` host library. The `loom-app-client` crate implements the
typed client over any async stream; the reference host is
`cargo run -p loom-coding-agent -- --app-server [--workspace DIR]`.

`PROTOCOL_VERSION` remains `1`; shapes such as `Snapshot` and
`SessionEvent` gained fields in place, and clients feature-detect methods
through `initialize` `capabilities.methods`.

The generated JSON Schema for the wire contracts is [docs/protocol/schema.json](protocol/schema.json),
documented in [Protocol schema](protocol-schema.md).

In app-server mode stdout carries protocol frames only; diagnostics go to
stderr. A malformed request is answered with a JSON-RPC error response, while
anything that goes wrong *during a turn* (model failure, tool failure, retry,
compaction, cancellation) is delivered as a `session/event` notification. The
only errors returned from `session/prompt`, `session/cancel`, and
`session/compact` are synchronous request-validation and state errors.

Related notes: [JSON-RPC app-server protocol](../.agents/notes/implemented/architecture/2026-12-16-app-server-protocol.md),
[Permission model](../.agents/notes/implemented/architecture/2026-12-16-permission-model.md),
[Error taxonomy and retry](../.agents/notes/implemented/architecture/2026-12-16-error-taxonomy-and-retry.md),
and [TUI frontend and app client](../.agents/notes/implemented/architecture/2026-12-17-tui-frontend-and-app-client.md).

## Transport and framing

- One UTF-8 JSON value per line, terminated by a single LF (`\n`). A trailing
  CR before the LF is tolerated and blank lines are skipped. Frames never
  contain embedded newlines.
- The default maximum frame size is 4 MiB (`DEFAULT_MAX_FRAME_BYTES`),
  configurable via `ServerConfig::max_frame_bytes`. An oversize frame produces
  a `-32600` invalid-request error and closes the connection; invalid UTF-8
  produces a `-32700` parse error with a null id.
- JSON-RPC batches are rejected with `-32600` ("batch requests are not
  supported").
- Request ids may be numbers, strings, or null. Notifications have no `id`.
- `initialize` and any request received before `initialize` are processed
  inline, in arrival order; post-handshake requests are handled concurrently.
- Responses and notifications share one bounded outbound queue (default 1024,
  `ServerConfig::outbound_capacity`). Under backpressure producers await queue
  capacity, so no session event is dropped.

## Envelope and errors

Requests use the standard envelope:

```json
{"jsonrpc":"2.0","id":1,"method":"session/create","params":{}}
```

Responses are `{"jsonrpc":"2.0","id":1,"result":{...}}` or
`{"jsonrpc":"2.0","id":1,"error":{"code":-32002,"message":"...","data":{...}}}`.

| Code | Name | Meaning |
| --- | --- | --- |
| `-32700` | parse error | Invalid JSON or invalid UTF-8 frame |
| `-32600` | invalid request | Malformed envelope, batch, unsupported `protocol_version`, oversize frame |
| `-32601` | method not found | Unknown method name or method disabled by host capabilities |
| `-32602` | invalid params | Params fail deserialization or validation (`parse_params`) |
| `-32603` | internal error | Unexpected server or backend failure |
| `-32001` | not initialized | Any non-`initialize` request before the handshake |
| `-32002` | session not found | Unknown session id, unregistered session, or missing resource such as an unknown command |
| `-32003` | invalid state | Duplicate `initialize`, mutation during a running turn, mutation against a killed session (`details.reason = "session_killed"`), prompt during compaction, unsubscribe during an active turn or compaction, duplicate active file search id, missing or invalid workspace |
| `-32004` | cancelled | Operation was cancelled |
| `-32005` | timed out | Operation timed out |
| `-32006` | unsupported media | Media type not supported |
| `-32007` | attachment error | Invalid upload, chunk, digest, or missing blob for a prompt attachment |
| `-32008` | storage error | Session store, journal, or blob-store failure |
| `-32009` | conflict | Optimistic-concurrency `expected_revision` mismatch or writer fencing conflict |

When an error originates from a `LoomError`, `error.data` carries the full
structured error object `{kind, message, retryable, retry_after_ms?,
provider_code?, request_id?, attempts?, phase?, details?}` so clients can
branch without parsing messages; provider and MCP HTTP status codes are attached
under `details.http_status`, and MCP HTTP 401 errors preserve the raw
`WWW-Authenticate` header under `details.www_authenticate`. Unsupported
protocol versions also include `details.supported_protocol_versions`.

`ErrorKind` uses `snake_case` with 26 variants: `auth`, `permission`,
`invalid_request`, `not_found`, `rate_limit`, `quota_exhausted`, `upstream`,
`network`, `timeout`, `context_overflow`, `unsupported_media`, `tool_error`,
`tool_timeout`, `tool_unavailable`, `compaction_thrashing`,
`policy_unavailable`, `content_filtered`, `approval_timeout`, `user_rejected`,
`suspension_expired`, `budget_exhausted`, `cancelled`, `conflict`, `config`,
`session`, and `internal`.

`ErrorPhase` uses `snake_case` with 12 variants: `setup`, `transport`,
`stream`, `tool`, `hook`, `middleware`, `compaction`, `policy`, `budget`,
`session`, `protocol`, and `unknown`.

`LoomError.request_id` carries the upstream request identifier (e.g. from
`x-request-id` / `request-id`) when available, and `LoomError.attempts` carries
the total number of attempts performed when reported by a retry loop.

## Handshake: `initialize`

`initialize` must be the first request and may be sent only once. Duplicate
calls fail with `-32003` invalid state; a mismatched `protocol_version` fails
with `-32600` invalid request and `details.supported_protocol_versions`.

Params:

```json
{
  "client_info": {"name": "my-client", "version": "1.0"},
  "protocol_version": 1,
  "capabilities": {}
}
```

`capabilities` is optional. The server parses the extension UI capability
through `parse_client_ui_capabilities`: the legacy boolean
`"extension_ui": true` enables every descriptor slot plus render descriptors,
while a structured object under `extension_ui` (or `ui`/root fields as
described in [Protocol schema](protocol-schema.md)) recognizes `slots`,
`rich_ui`, and `ui_resources`; absent, false, or omitted fields in a structured
object mean no support (fail closed).
Other capability fields are ignored. `protocol_version` is optional for the
client and defaults to the current `PROTOCOL_VERSION` (`1`). Any other value
fails with `-32600` invalid request and
`details.supported_protocol_versions: [1]`.

Result:

```json
{
  "server_info": {"name": "loom-app-server", "version": "0.1.0"},
  "protocol_version": 1,
  "api_version": 1,
  "capabilities": {
    "attachments": true,
    "streaming": {"text": true, "thinking": true, "tool_input": true, "tool_output": true},
    "media": ["image", "audio", "video", "file"],
    "steering": ["steer", "follow_up"],
    "compaction_events": true,
    "retry_events": true,
    "methods": ["initialize", "model/list", "session/create", "..."],
    "durable_journal": true,
    "ui_descriptors": ["status", "widget", "header", "footer", "toast", "render"],
    "ui_rich_documents": true,
    "ui_resources": true,
    "permission_modes": ["default", "accept-edits", "bypass", "dont-ask"]
  },
  "workspace": {"root": "/path/to/workspace", "name": "workspace"}
}
```

- `protocol_version` reports the accepted wire protocol version
  (`loom_protocol::PROTOCOL_VERSION`). `api_version` reports the host's
  advertised extension API version (`BackendCapabilities::api_version`,
  defaulting to `loom_protocol::EXTENSION_API_VERSION`) when extensions are
  enabled, and `0` when extensions are disabled; older servers that omit it
  deserialize as `0`.
- `server_info.name` defaults to `loom-app-server` and is configurable on
  `ServerConfig`; `server_info.version` is the crate version.
- `workspace` is optional (`WorkspaceInfo`): `root` is the workspace path
  string and `name` (optional) is a display name such as the directory
  basename. The server omits it when no workspace is configured, and clients
  deserialize an absent field as `None`. The reference CLI `--app-server` and
  the in-process TUI server report the workspace root and its basename.
- `media` lists `MediaKind` values accepted by the host; `steering` lists the
  accepted `streaming_behavior` values.
- `methods` enumerates the methods registered on this connection and enabled by
  host capabilities: built-in protocol methods in the
  `loom_protocol::methods::ALL` order (43 methods, including `session/read`,
  `session/continue`, `session/set_thinking`, `session/unsubscribe`,
  `command/list`, `command/run`, `command/complete`, `resource/reload`,
  `extension/list`, `extension/reload`, `extension/ui/resolve`, `board/*`,
  `artifact/list`, and `trigger/list`; the optional `files/search` and
  `files/search/cancel` methods appear only when a workspace is configured, and
  `resource/reload` is always available without requiring
  `BackendCapabilities::extensions`). `session/plan` and `SessionInfo.plan` have
  been removed — Plan Mode is implemented as a pure extension using
  `ext/plan/*`, `ExtensionState`, `UiDocument`, and `UiDescriptor`. Built-ins
  are followed by
  sorted custom methods registered with `ServerConfig::with_method`. Custom
  methods can carry host capability gates
  (`ServerConfig::with_method_capability` / `with_gated_method` or
  `BackendCapabilities::method_gates`); `extension/ui/resolve` requires both
  the `extensions` and `ui_descriptors` host capabilities. A custom handler
  with a built-in name replaces the built-in. Methods disabled by
  `BackendCapabilities` or gated out are omitted and requests for them fail
  with `-32601`.
- `durable_journal` is true only when the host capability enables it and the
  host configured a journal directory (`ServerConfig::with_journal_dir`). The
  reference CLI `--app-server` enables it under
  `<workspace>/.loom/sessions/journal` together with the file session store and
  model catalog, so it advertises `true`.
- `ui_descriptors` lists the descriptor capability slots supported by the host
  (`status`, `widget`, `header`, `footer`, `toast`, `render`) and is omitted
  when host UI descriptors are disabled. `ui_rich_documents` and `ui_resources`
  are present only when true and require host `ui_descriptors`; false values
  are omitted on the wire.
- Host capability flags (`ServerConfig::with_capabilities`) also gate the other
  fields: `attachments`, `streaming`, `compaction_events`, and `retry_events`
  reflect their flags; `steering` is `["steer", "follow_up"]` when enabled and
  empty otherwise; `media` is the connection's configured media kind list;
  `permission_modes` lists the accepted `session/set_permission_mode` mode
  names (built-in modes by default, customizable with
  `BackendCapabilities::with_permission_mode` / `with_permission_modes`), and
  `approval_recorder` is true only when the backend persists `approved_always`
  approvals.

## Sessions

A session must be registered on the connection before prompting, cancelling, or
compacting it: `session/create`, `session/load`, `session/subscribe`, or
`session/resume` register it, and `session/unsubscribe` removes that
connection-scoped registration. `session/set_model`,
`session/set_permission_mode`, `session/set_thinking`, `session/fork`,
`session/tree`, `session/history`, `session/switch_leaf`,
`command/list`, `command/run`, `command/complete`, `resource/reload`,
`extension/list`, and `extension/reload` load the session on demand through the
backend factory.
`session/prompt`, `session/cancel`, and `session/compact` do
not and return `-32002` for an unregistered session.

### `session/create`

Params: `{}`, `{"model": "claude-sonnet-4-5"}`, or with optional workspace
directory and host-defined profile:
`{"cwd": "/path/to/workspace", "profile": "architect"}` (`model`, `cwd`, and
`profile` optional; `cwd` and `profile` are passed to the backend factory in
`BackendRequest`). Hosts that enforce `main_agent` profiles fail closed when
`profile` is unknown, disabled, or not permitted as a root session profile.

Result: `{"session_id": "<id>"}`.

### `session/read`

Params: `{"session_id": "<id>"}`.

Result: `{"snapshot": Snapshot}`.

Pure cold read against the canonical session log: acquires no writer lease,
starts no live runtime owner, and performs no recovery mutations or side
effects.

### `session/continue`

Params: `{"session_id": "<id>", "recovery_note": "...", "client_request_id": "...", "expected_revision": 42}`
(`recovery_note`, `client_request_id`, and `expected_revision` optional).

Result: `{"session_id": "<id>", "invocation_id": "<new id>", "parent_invocation_id": "<prev id>"}`
(`parent_invocation_id` optional).

Explicit host-triggered crash continuation (C13/C14). Closes any abandoned
invocation as `Interrupted` and starts a new linked invocation carrying
`parent_invocation_id` / `root_invocation_id` without automatically re-running
side effects from cold `session/load`.

### `session/load`

Params: `{"session_id": "<id>"}` or `{"session_id": "<id>", "cwd": "<path>"}`
(`cwd` optional, passed to the backend factory).

Result: `{"snapshot": Snapshot}`.

Loads and registers the session. Pending interactions left in storage by a
prior process are resolved as denied with reason
`"session resumed after interruption"` before the snapshot is served; no
historical events are emitted for those resolutions. If a turn is active, the
server pauses it (draining queued core events until the pause acknowledgement)
before building the snapshot and releases it with the response, so pending
`message_end` events already reflected in the snapshot cannot be duplicated
afterwards.

### `session/subscribe`

Params: `{"session_id": "<id>", "after_seq": 0, "log_epoch": 123}`. Both cursor
fields are optional.

Result: `{"snapshot": Snapshot, "replayed": true|false}`.

Loads and registers the session if needed, then returns a snapshot. When both
`after_seq` and `log_epoch` are supplied and the cursor is still covered, the
server sets `replayed: true` and sends the missed `session/event` notifications
after the response, under the same lock so live events cannot interleave with
the replay. Replay succeeds only when `log_epoch` matches the server's current
epoch, `after_seq <= seq`, and the retained journal covers `after_seq + 1`
contiguously through the current durable `seq`; transient `tool_update` events
carry the current durable `seq` (without advancing it) and never affect replay
coverage. Otherwise the server
responds with `replayed: false` and the client must rebuild state from
`snapshot`. Active turns are paused around snapshot construction and replay the
same way `session/load` pauses them.

### `session/resume`

Params: `{"session_id": "<id>", "after_seq": 0, "log_epoch": 123}` (both cursor
fields are required). Same result and replay behavior as `session/subscribe`.
`session/resume` is the explicit reconnect call: pass the `log_epoch` and `seq`
from a previous snapshot, or use a cursor from a journal file. If replay is not
possible the server falls back to a fresh snapshot (`replayed: false`).

### `session/unsubscribe`

Params: `{"session_id": "<id>"}`.

Result: `{"session_id": "<id>", "unsubscribed": true|false}`.

Removes the session runtime registration from the connection and stops
`session/event` delivery for it. The call is idempotent and connection-scoped:
an id that is not registered on this connection, including a nonexistent id,
returns `unsubscribed: false` without touching storage or other connections,
and a repeated call after success also returns `false`. It is refused with
`-32003` invalid state while the session has an active turn or manual
compaction in progress; cancel the turn or wait for it to finish first. On
success, pending extension UI requests for the session are closed with reason
`"unsubscribed"` and their waiters fail, late events from the detached runtime
are suppressed, and the runtime's durable journal handle is closed without
deleting journal files. Persisted pending interactions are left as stored;
unsubscribe does not resolve them. A later `session/load`, `session/subscribe`,
or `session/resume` registers a fresh runtime normally.

### `session/prompt`

Params:

```json
{
  "session_id": "<id>",
  "parent_session_id": "<optional owning parent id>",
  "content": [
    {"type": "text", "text": "summarize this file"},
    {"type": "attachment", "ref": {"id": "...", "location": "...", "bytes": 123, "sha256": "..."},
     "name": "diagram.png", "media_type": "image/png", "bytes": 123,
     "sha256": "...", "kind": "image"}
  ],
  "streaming_behavior": "steer",
  "client_request_id": "req-1",
  "expected_revision": 42
}
```

- `parent_session_id` (optional) routes the prompt directly through the owning
  parent runtime's lock-free `SubsessionControl` handle without opening a
  standalone child session runtime. When set, it must differ from `session_id`
  and the parent must be live, expose `SubsessionControl`, and own `session_id`
  (otherwise the server fails closed with `-32002`). Permanently killed
  subsessions fail with `-32003` (`details.reason = "session_killed"`). When
  omitted, if `session_id` is not registered as a standalone owner (or its
  wrapper is idle while a parent-hosted run is active), the server resolves a
  live owning `SubsessionControl` handle automatically.
- `client_request_id` (optional) enables idempotent admission on
  `session/prompt`, `session/compact`, and `session/continue`.
- `expected_revision` (optional `CommitSeq`) enforces optimistic concurrency;
  stale revisions fail with `-32009` (`CONFLICT`).

- `content` must be non-empty. Text items become `ContentBlock::Text`;
  `attachment` items carry a committed `AttachmentRef` flattened alongside the
  `type` tag and must reference a readable blob (`-32007` otherwise). They are
  delivered as `ContentBlock::Media` with `MediaSource::Artifact`.
- `streaming_behavior` is `"steer"` or `"follow_up"`.
- When the session is idle, a new turn starts immediately:
  `{"turn_id": "<id>", "queued": false}`. A `turn_start` event follows.
- While a turn is running, `"steer"` injects the input into the active turn:
  `{"turn_id": "<active turn id>", "queued": true}`. If the running agent has
  not exposed its steering handle yet, the input is buffered and drained once it
  is. Once the active turn's agent has ended (`agent_end` observed or the
  backend run returned) the turn no longer accepts steers; a steer arriving
  while that turn's cleanup still occupies the active slot is queued as a
  follow-up turn with a new `turn_id` instead.
- While a turn is running, `"follow_up"` queues a new turn:
  `{"turn_id": "<new turn id>", "queued": true}`. It runs after the active turn
  ends.
- Prompting while compaction is in progress fails with `-32003`.

Runtime failures during the turn arrive as `session/event` notifications, not
as a second response.

### `session/cancel`

Params: `{"session_id": "<id>", "parent_session_id": "<optional owning parent id>"}`.

Result: `{"status": "cancelling"}` or `{"status": "no_active_turn"}`.

When `parent_session_id` is supplied, cancellation routes through the owning
parent runtime's lock-free `SubsessionControl` handle (failing closed with
`-32002` when the parent is absent, disables `SubsessionControl`, or does not
own `session_id`, and with `-32602` when `parent_session_id == session_id`).
If the parent reports `no_active_turn` while a standalone child runtime is open
with an active wrapper turn, the server cancels that wrapper turn as well. When
`parent_session_id` is omitted and `session_id` is not registered (or its
wrapper has no active turn), the server cancels through a live owning
`SubsessionControl` handle when present.

Cancellation propagates into the model stream, tools, and pending approvals.
Cancelling also denies every pending interaction with reason `"cancelled"`.

### `session/compact`

Params: `{"session_id": "<id>"}`.

Result: `{"status": "compacted"}` or `{"status": "skipped"}`.

Rejects with `-32003` while a turn is running or a compaction is already in
progress. Emits `compaction_start` and `compaction_end` with trigger `manual`
synchronously. A failed compaction emits `compaction_end` with outcome `failed`
and then returns an error response.

### `session/list`

Params: `{}`, or with optional child filtering:
`{"parent_session_id": "<id>", "include_children": false}`.

- When `parent_session_id` is set, returns only sessions whose parent matches
  that session id (from `relationship.parent_session_id` or
  `subsession.parent_session_id`).
- When `parent_session_id` is unset and `include_children` is `false`, excludes
  child sessions.

Result:

```json
{
  "sessions": [
    {"session_id": "<id>", "name": "optional", "leaf": "<entry id>",
     "entry_count": 12, "message_count": 8,
     "updated_at": 1760000000000, "model": "claude-sonnet-4-5",
     "relationship": {"parent_session_id": "<parent>", "kind": "subsession"},
     "subsession": {
       "child_session_id": "<id>",
       "parent_session_id": "<parent>",
       "label": "worker#1",
       "description": "runs checks",
       "state": "running",
       "phase": "running",
       "pending_approvals": 0,
       "interactive": true
     }}
  ]
}
```

`name` reflects the latest `session`-namespaced custom entry written by
`session/set_name`. `relationship` (optional) is a generic
`{"parent_session_id": "<id>", "kind": "<host kind>"}` populated by the host
`SessionListDecorator` (the coding agent sets `kind: "subagent"`) or merged
from live subsession descriptors (`kind: "subsession"`). `subsession`
(optional) carries the live or persisted `SubsessionDescriptor` after
`LiveSessionDecorator` runs. `model` is the latest model on the session's current branch
(most recent `ModelChange` entry, or the model on the latest usage record when
the session never switched models). `updated_at` is the store-reported last
modification time in Unix milliseconds. Both fields are optional and omitted
when unknown. Entries are sorted newest first by `updated_at` (entries with a
timestamp before those without), then by `session_id`. Requires a session store
(configured via `ServerConfig::with_store`, or inherited from any registered
runtime).

### `session/set_model`

Params: `{"session_id": "<id>", "model": "<model id>", "provider": "<provider id>"}`
(`provider` optional).

Requires a non-empty model id (and when `provider` is present, a non-empty
provider id) and rejects permanently `killed` sessions with `-32003`
(`details.reason = "session_killed"`). Passing `provider` disambiguates models
that share the same `id` across multiple configured providers. When the backend
exposes a lock-free `ModelSwitchHandle`, `session/set_model` succeeds while a
turn is running (queuing the switch for the next turn boundary without blocking
on the backend lock) and while a session is `paused` (applying immediately and
waking the pause). Backends without a `ModelSwitchHandle` require an idle
session. Result:
`{"session_id": "<id>", "model": "<model id>", "provider": "<provider id>"}`
(`provider` omitted when unknown). The backend validates the model (and provider
when supplied); backends without explicit provider selection fail closed when
`provider` is specified.

### `session/set_permission_mode`

Params: `{"session_id": "<id>", "mode": "default"|"accept-edits"|"bypass"|"dont-ask"}`.

Requires an idle session. Result:
`{"session_id": "<id>", "mode": "<mode>"}`. Unknown modes fail with `-32602`.

### `session/set_thinking`

Params: `{"session_id": "<id>", "level": "<level>"}` (for the coding agent:
`off`, `low`, `medium`, `high`).

Requires an idle session and a non-empty level (an empty or whitespace-only
level fails with `-32602`). Result:
`{"session_id": "<id>", "thinking_level": "<effective level>"}`. The backend
resolves and persists the effective level; the server reports it in `info`
through a `state_changed` event. Unknown levels are rejected by the backend.

### `session/fork`

Params: `{"session_id": "<id>", "from_entry_id": "<entry id>", "profile": "reviewer"}`
(`from_entry_id` and `profile` optional).

Requires an idle session. Result:
`{"session_id": "<id>", "leaf": "<optionally new leaf entry id>"}`. The coding
agent backend forks within the session and writes a branch summary when the
fork point abandons a tail. When `profile` is provided, the host resolves it
through `SessionBackend::fork_with_profile` (failing closed for unknown,
disabled, or non-`main_agent` profiles).

### `session/tree`

Params: `{"session_id": "<id>"}`.

Result:

```json
{
  "session_id": "<id>",
  "leaf": "<current leaf entry id>",
  "active_path": ["<root entry id>", "<...>", "<leaf entry id>"],
  "nodes": [
    {
      "id": "<entry id>",
      "parent_id": "<parent entry id>",
      "kind": "message",
      "role": "user",
      "label": "short preview",
      "summary": "full text for compaction and branch summaries",
      "on_path": true
    }
  ]
}
```

Loads the session on demand. `nodes` lists every entry in log order with its
entry `kind` (the JSONL `type` tag, such as `message`, `model_change`,
`compaction`, `branch_summary`), message `role` when applicable, a short
`label` preview (`summary` carries the full text for compaction and branch
summary entries), and `on_path` marking the root-to-leaf active branch.
`active_path` lists the active entry ids from root to leaf; `leaf` and optional
fields are omitted when absent. This is a read-only store query and can run
while a turn or compaction is active.

### `session/history`

Params:

```json
{"session_id": "<id>", "before_entry_id": "<entry id>", "limit": 100}
```

`before_entry_id` and `limit` are optional. `limit` defaults to `100`
(`loom_protocol::DEFAULT_SESSION_HISTORY_LIMIT`) and must be between `1` and
`500` (`loom_protocol::MAX_SESSION_HISTORY_LIMIT`); zero or larger values fail
with `-32602`.

Result:

```json
{
  "session_id": "<id>",
  "leaf": "<current leaf entry id>",
  "messages": [{"entry_id": "<entry id>", "message": {"role": "user", "content": []}}],
  "next_cursor": "<oldest entry id in this page>",
  "child_event_cursor": 12
}
```

Loads the session on demand and returns one bounded page of the projected
persisted transcript for the current leaf, in chronological order. Pages use
the same projection as `Snapshot.messages` (compaction and branch summaries
included, `System` messages excluded) and exclude pending synthesized user
messages that have not been persisted. `before_entry_id` is exclusive and must
name an entry present on the current projected transcript; a missing, stale,
or compacted-away entry fails with `-32602` (`kind: "invalid_request"`).
`next_cursor` is the `entry_id` of the oldest message in the page when older
projected messages exist and can be passed as `before_entry_id` for the next
page; it is omitted when the page reaches the start, including pages that
contain the synthetic compaction summary (which has no `entry_id`). `leaf` is
omitted when the session has no leaf. `child_event_cursor` is the server's
per-child forwarded-event sequence watermark for this session: the same
sequence stamped on forwarded child `session/event` notifications on every
connection (forwarded events carry the forwarding parent runtime's
`log_epoch`). Forwarded child events whose `seq` is at or below it are already
represented in `messages` and must not be applied again. The sequence lives as
long as the server process, so a client that reconnects must reload child
history to reseed it. It is omitted when no child events
have been forwarded for the session. This is a read-only store query that can
run while a turn or compaction is active and emits no events.

### `session/switch_leaf`

Params:
`{"session_id": "<id>", "entry_id": "<entry id>", "summarize": true|false}`
(`summarize` optional, default `false`).

Requires an idle session: a running turn or compaction fails with `-32003`.
Result:
`{"session_id": "<id>", "leaf": "<new leaf entry id>", "summary": "optional branch summary"}`.

Switches the active leaf append-only to `entry_id` and rebuilds the projected
context from that branch without filesystem rollback. With `summarize: true`
the backend appends a `branch_summary` entry under the target summarizing the
abandoned branch when it has content, and returns its text in `summary`; with
`summarize: false` no provider request or summary is made. Unknown target
entries and empty ids fail with `-32602`, and an unknown session fails with
`-32002`.

### `session/set_name`

Params: `{"session_id": "<id>", "name": "<name>", "client_request_id": "<optional id>", "expected_revision": <optional commit_seq>}`.
Trims surrounding whitespace and rejects blank names or names exceeding 256 characters.

Requires an idle session (`-32003` while a turn is running). Result:
`{"session_id": "<id>", "name": "<name>"}`. Appends an
`EntryKind::SessionMetadata` entry (`namespace: "session"`, `key: "name"`,
branch-aware); `session/list` reports the latest value on the active branch.
Supports optional `client_request_id` (cached across cold/live transitions via
the server idempotency cache) and `expected_revision` (atomic compare-and-swap
via `commit_batch`). For a registered session the append is serialized with
backend turn activity.

### `session/delete`

Params: `{"session_id": "<id>", "client_request_id": "<optional id>", "expected_revision": <optional commit_seq>}`.

Result: `{"session_id": "<id>", "deleted": true}`. Deletes the session from the
store, cancels any active turn, and resolves pending interactions with
`"cancelled"` (emitting `interaction_resolved`). Supports optional
`client_request_id` (cached and coalesced across concurrent in-flight retries)
and `expected_revision`. The server marks the session
deleting so concurrent `session/load` and `session/prompt` requests fail with a
state error until removal finishes, waits briefly for the cancelled turn task
to stop and aborts it if needed before marking the runtime deleted, deleting
the store entry, and closing and removing any durable journal files, so an
in-flight turn append cannot recreate the deleted session. On shutdown the
server clears queued work, cancels active turns, resolves pending interactions,
and awaits/aborts in-flight turn tasks with a bounded wait before returning. A
missing session returns `-32002`.

### `model/list`

Params: `{}` or `{"session_id": "<id>"}` (`session_id` optional).

Result:
`{"models": [{"id": "...", "provider": "...", "api": "openai_responses", "context_window": 200000, "max_output_tokens": 64000, "capabilities": {"input_modalities": ["text"], "output_modalities": ["text"], "tool_call": true, "reasoning": true, "reasoning_levels": ["low","medium","high"], "prompt_caching": true, "structured_output": "native"}, "pricing": {"input_per_million": 3.0, "output_per_million": 15.0}}]}`.

`api`, `capabilities`, and `pricing` are optional fields omitted when unknown.

With `session_id`, lists the models of that session's backend. Without it, uses
the host's configured model source (`ServerConfig::with_models`), then the
first registered runtime's backend, then an empty list.

## Commands, resources, and extensions

Command discovery, resource reload, and extension listing/reload are
session-scoped and load the session on demand through the backend factory (an
unknown session fails with `-32002`). `command/list` and `extension/list` are
read-only and do not require an idle session; `command/run`, `resource/reload`,
and `extension/reload` are mutations and require the session to be idle
(`-32003` while a turn is running). Backends expose these operations through
`SessionBackend` and its optional `CommandFacet` / `ExtensionFacet`; the
default hooks return empty listings, treat every command as unknown, return an
empty `ResourceReloadResult`, and report `reloaded: false` for extension
reloads.

### `command/list`

Params: `{"session_id": "<id>"}`.

Result:

```json
{
  "commands": [
    {"name": "review", "description": "Review the diff", "kind": "extension",
     "source": "review-ext", "output_action": "display"},
    {"name": "init", "description": "Initialize the workspace", "kind": "template",
     "argument_hint": "$1", "output_action": "submit_to_model"},
    {"name": "skill:rust-skill", "description": "Rust helper", "kind": "skill",
     "source": "project", "output_action": "submit_to_model",
     "aliases": ["rust-skill"]},
    {"name": "help", "description": "Built-in", "kind": "builtin",
     "output_action": "display"}
  ],
  "diagnostics": []
}
```

- `output_action` is `display` (show the returned text locally),
  `submit_to_model` (submit it as a user prompt), or `silent` (suppress
  transcript output while letting the client refresh state); clients branch on
  this field rather than on `kind`.
- `kind` is an optional hint: `extension`, `skill`, `template`, or `builtin`.
- `description` defaults to the empty string; `source` and `argument_hint` are
  optional and omitted when absent. `hidden: true` hides a descriptor from
  client palettes while keeping it runnable; `overrides_local: true` lets a
  server descriptor replace a same-named client-local command.
- `has_completions` (boolean, omitted when `false`) advertises that the command
  supplies dynamic argument completions via `command/complete`.
- `keybinding_hint` (optional `KeybindingHint { chord, description? }`, omitted
  when absent) carries an advisory chord hint; clients treat it strictly as a
  secondary hint so user-configured and reserved/built-in bindings always take
  precedence.
- `aliases` (optional array of strings, omitted when empty) carries
  non-canonical aliases that resolve to the same command when collision-free.
  For skills, the canonical command name is `skill:<name>`, and `<name>` is
  attached as an alias (`overrides_local: false`) when it does not collide with
  another server command or alias. Clients with local slash commands (such as
  `loom-tui`'s `display`, `keymap`, `vim`, `help`, `quit`) suppress any
  non-overriding server alias that collides with a local command while keeping
  the canonical `/skill:<name>` form accessible.
- `diagnostics` (optional array of `ResourceDiagnosticInfo`, omitted when
  empty) reports active resource discovery, validation, collision, and index
  degradation diagnostics.
- Descriptors may carry an optional generic `action: { kind, options? }` where
  `kind` is `pick_model`, `pick_session`, `pick_thinking` (with `options` such
  as thinking levels), `pick_fork`, `pick_tree`, `attach`, `show_usage`,
  `new_session`, `rename_session`, `compact`, `inspect_subsessions`,
  `jump_pending_approval`, `inspect_board`, `inspect_artifacts`,
  `pick_permission_mode`, `list_extensions`, `reload_extensions`,
  `reload_resources`, or `continue_session`; frontends implement only these
  generic actions and otherwise run the command through `command/run`.
- The coding-agent backend reports its built-in and extension-registered
  commands through the same unified listing — for example `skills`
  (`/skills list | show <name> | reload`, kind `builtin`, `output_action:
  "display"`), `mcp` (kind `extension`, source `builtin`), and `/agents` with
  action `inspect_subsessions` (keeping `/tasks` for non-agent background
  processes); `command/run` executes them through the same `CommandRegistry`
  path as the REPL and headless CLI.

### `command/run`

Params: `{"session_id": "<id>", "name": "<command>", "arguments": "<tail>", "client_request_id": "..."}`.
`arguments` defaults to the empty string; `client_request_id` is optional for
idempotent replay.

Result:

```json
{
  "output": "<text>",
  "command": {"name": "skill:rust-skill", "description": "Rust helper",
              "kind": "skill", "output_action": "submit_to_model",
              "aliases": ["rust-skill"]},
  "output_action": "submit_to_model"
}
```

- `command` is optional (omitted when absent) and carries the canonical
  `CommandInfo` that resolved the invocation (including when invoked via an
  alias).
- `output_action` (`display`, `submit_to_model`, or `silent`, defaulting to
  `display`) is the effective client action for `output`, incorporating any
  per-invocation override such as an extension command's
  `CommandOutcome.output_mode`. When `output_action` is `submit_to_model` and
  `output` is empty/whitespace, clients complete without submitting an empty
  prompt to the model. When `output_action` is `silent`, clients do not append
  output (or a completion placeholder) to the transcript, while still refreshing
  snapshot/command state.
- An empty or whitespace-only `name` fails with `-32602`.
- Unknown commands and skills with `disable-slash-command: true` map the
  backend's `LoomError` kind `not_found` to `-32002` (with `error.data`
  carrying the structured error); backend `invalid_request` errors map to
  `-32602`.
- Running a command while a turn is active fails with `-32003`.
- After `command/run` completes, the server refreshes its cached `commands` and
  `resource_diagnostics` for the session and emits a transient
  `commands_changed` session event when the command catalog changed (for
  example after `/skills reload` or an extension reload command).

### `command/complete`

Params (`CommandCompleteParams`):
`{"session_id": "<id>", "command": "<name>", "prefix": "<prefix>", "limit": 20}`
(`prefix` defaults to `""`; `limit` is optional).

Result (`CommandCompleteResult`):

```json
{
  "items": [
    {"id": "item-1", "label": "target", "insert_text": "target", "description": "optional"}
  ],
  "truncated": false
}
```

- `items` reuses `TriggerItem`. Completions are lock-free of active turns so
  clients can query argument completions while prompting or idle.
- Dispatched through the backend's `CommandFacet` / extension
  `AbiCommand::complete` and bounded to at most `MAX_COMMAND_COMPLETION_ITEMS`
  (50) items and `MAX_COMMAND_COMPLETION_TEXT_BYTES` (256) bytes per field.

### `resource/reload`

Params: `{"session_id": "<id>"}`.

Result:

```json
{
  "added": ["new-skill"],
  "updated": ["rust-skill"],
  "removed": ["old-skill"],
  "invalid": ["broken-skill"],
  "generation": 2,
  "diagnostics": [],
  "model_index_changed": true,
  "commands_changed": true
}
```

- Reloads disk roots, discovery manifests, package resources, and active
  extension resource contributions atomically without restarting the extension
  host. Unlike `extension/reload`, `resource/reload` is **not** gated on
  `BackendCapabilities::extensions`, so hosts without an extension runtime can
  still reload skills, prompt templates, and themes.
- Requires an idle session (`-32003` while a turn or active work is running);
  an unknown session fails with `-32002`.
- On fatal reload failure (for example a broken discovery manifest or failing
  resource loader), returns a structured JSON-RPC error and retains the full
  previous `ResourceSnapshot` and generation.
- On commit, refreshes cached `commands` and `resource_diagnostics` on the
  connection and emits a transient `commands_changed` `session/event` when
  `commands_changed` is `true`.

### `extension/list`

Params: `{"session_id": "<id>"}`.

Result:

```json
{
  "generation": 4,
  "extensions": [
    {"name": "review-ext", "version": "0.2.0",
     "source": "review-ext/manifest.toml", "api_version": "1",
     "capabilities": ["tool:review"], "errors": []},
    {"name": "broken", "version": "", "capabilities": [],
     "errors": ["missing manifest"]}
  ]
}
```

- `generation` is the host's extension reload generation (monotonic per
  session; `0` when the backend does not report extensions).
- `version` defaults to the empty string; `source` and `api_version` are
  optional declared metadata; `capabilities` and `errors` default to empty
  arrays. Failed extension loads appear with their `errors` populated.

### `extension/reload`

Params: `{"session_id": "<id>"}`.

Result:

```json
{
  "reloaded": true,
  "diagnostics": []
}
```

- Atomically prepares and commits a new extension generation together with
  refreshed package and disk resources. `reloaded` is `true` when a new
  generation committed and `false` when no extension host is active or nothing
  changed. `diagnostics` (omitted when empty) carries the active
  `ResourceDiagnosticInfo` list.
- Reload failures surface as structured JSON-RPC errors (mapped from
  `LoomError`) rather than being swallowed as `reloaded: false`; on failure the
  staged generation is aborted and the previous host, resources, and UI remain
  intact.
- Requires an idle session: reloading while a turn is active fails with
  `-32003`. An unknown session fails with `-32002`.
- Refreshes cached `commands`, `resource_diagnostics`, `extensions`, `models`,
  and UI resources on commit, and emits a transient `commands_changed` event
  when the command catalog changed.

### Extension packages

Installed packages are directories laid out as
`<scope_root>/<name>/<version>/manifest.toml`. User packages live under
`<config_dir>/packages`; project packages live under
`<workspace>/.loom/packages` and are discovered only when `trust_project` is
enabled in the user config layer.

- Packages may be code packages (declaring an extension `entry` or `runtime`)
  or **pure resource packages** (no `entry` and no `runtime`, declaring only
  `skills`, `prompts`, `themes`, or `subagents`). Pure resource packages are
  discovered and reloaded independently of whether the extension host is
  enabled.
- Lockfile-verified installed packages (`linked: false`) are hashed in a single
  pass (`package_tree_manifest`) during discovery, binding per-file SHA-256
  digests to their skill files and bundle subtrees; `linked: true` development
  packages and `extra_package_dirs` re-read from disk on demand.
- Manifest `skills`, `prompts`, and `themes` load into the session resource set
  with scoped origin (`UserPackage` / `ProjectPackage`) and are refreshed by
  both `resource/reload` and `extension/reload`; invalid, missing, or escaping
  paths record structured diagnostics without crashing the session.
- `[packages] registry = "<locator>"` in the user config layer configures the
  registry used by search/update. Locators may be `https://`/`http://` URLs,
  `file://` paths, `local:` paths, or plain filesystem paths to a local index
  file. Project config cannot set `packages`.
- The REPL exposes `/ext list|search|install|remove|update [--project]`; the
  CLI exposes `loom ext <list|search|install|remove|update> ... [--project]
  [--workspace <dir>]`. Installs/updates that add capabilities require consent:
  the REPL prompts interactively, while non-interactive `loom ext` fails closed
  unless `--approve-added-capabilities <comma-separated-tokens>` lists exactly
  the added tokens.
- Project-scope operations require `trust_project`; otherwise they fail
  without mutating state.

### Headless command invocation

`loom -p "<text>"` (or `--print`) treats a prompt starting with `/` as a
session command resolved through the same `CommandRegistry` path as the REPL
and app-server.

- `Display` commands (such as `/skills list`, `/ext list`, `/mcp`, and display
  extension commands) print their output without a model request:
  - `--output-format text` prints the command output followed by a newline.
  - `--output-format json` prints one JSON line:
    `{"type": "command_result", "name": "<name>", "output": "<text>"}`.
- `SubmitToModel` commands (skills, prompt templates, `/init`, and
  `submit_to_model` extension commands) expand and run a model turn. When a
  `SubmitToModel` command produces empty/whitespace output, headless completes
  without calling the model.
- Successful commands exit `0`; unknown commands (and skills with
  `disable-slash-command: true`) exit `1` with an error on stderr.

## Interactions (approvals and user input)

Tool calls that need approval and `ask_user` prompts are not server-initiated
JSON-RPC requests. They are persisted pending interactions:

1. The broker appends a `PendingInteraction` entry to the session store and
   then emits `session/event` with an `interaction_pending` event.
2. The tool call blocks until the client sends `interaction/resolve` or the
   interaction is cancelled.
3. Resolution appends an `InteractionResolved` entry and emits
   `interaction_resolved`.

The pending interaction shape:

```json
{"type": "interaction_pending", "interaction": {
  "id": "<interaction id>",
  "kind": {"type": "tool_approval", "call_id": "...", "tool_name": "bash",
           "arguments": {"command": "ls"}, "reason": "optional",
           "annotations": {"shell_command_arg": "command"}}
}}
```

or for user input:

```json
{"type": "interaction_pending", "interaction": {
  "id": "<interaction id>",
  "kind": {"type": "user_input", "prompt": "Which branch?", "options": ["main", "feature"]}
}}
```

`ToolApproval` optionally carries `annotations` (`ToolAnnotations` hints:
`read_only_hint`, `destructive_hint`, `idempotent_hint`, `open_world_hint`,
`file_edit_hint`, `shell_command_arg`, `path_arg`); it is omitted when default and is
propagated from the permission request by brokers so clients and remembered
approvals can scope by command or file-edit hints. `PendingInteraction` also
carries optional `session_id`, `parent_session_id`, and `source_label` fields
so bubbled child-session approvals remain attributed to their owning child and
parent sessions. `UserInput` has no
`call_id`/`tool_name`/`arguments`/`annotations` fields. `options` is
optional and omitted when empty; the coding-agent `ask_user` tool forwards its
structured `options` array so clients can render selectable choices alongside
free-form input. Brokers that only implement the plain prompt method compose
options into the prompt text as `- choice` lines.

When a narrowed child session (`SessionBackend::is_narrowed_child() == true`)
receives `{"type": "approved_always"}`, the server clamps it to single-use
`approved` and never persists a grant through `ApprovalRecorder`. Child
`interaction_pending` and `interaction_resolved` events are forwarded to both
child and parent subscribers without duplicating delivery on connections
subscribed to both.

### `interaction/resolve`

Params:

```json
{
  "session_id": "<id>",
  "interaction_id": "<id>",
  "resolution": {"type": "approved"},
  "invocation_id": "<inv-id>",
  "operation_id": "<op-id>",
  "attempt": 1,
  "argument_digest": "sha256:..."
}
```

All fields (`session_id`, `interaction_id`, `resolution`, `invocation_id`,
`operation_id`, `attempt`, and `argument_digest`) are required and verified
against the pending interaction; missing or mismatched correlation fields fail
closed without resolving. Cross-runtime broadcast scanning is not performed.

`resolution` is one of:

- `{"type": "approved"}` — allow a tool approval
- `{"type": "approved_always"}` — allow a tool approval and remember a matching
  allow rule
- `{"type": "denied", "reason": "optional reason"}` — deny a tool approval or user input
- `{"type": "answered", "answer": "text"}` — answer a user-input prompt

Result: `{"interaction_id": "<id>", "status": "resolved"|"already_resolved"|"unknown"}`.

Resolution is idempotent: the first resolve transitions the pending
interaction and emits `interaction_resolved`; repeated resolves return
`already_resolved`; an id not known to any loaded session returns `unknown`.
Resolution searches loaded session runtimes, so the session must be open on the
connection. Resolution semantics are fail-closed:

- For a tool approval, `answered` is treated as a denial.
- For user input, `approved` and `approved_always` are errors and `denied`
  becomes a tool error with the reason text.
- `approved_always` is valid only for a tool approval and requires the backend
  to implement `ApprovalRecorder` (`approval_recorder()`); otherwise the resolve
  fails with `-32602` and the interaction remains pending. Before resolving, the
  host calls `remember_tool_approval` to persist a rule and obtain a
  `RememberedApproval` matcher; a persistence failure returns an error without
  resolving or emitting `interaction_resolved` (fail-closed). The matcher is
  retained on the runtime so later permission requests that match it are
  auto-allowed before a pending interaction is created. The coding-agent
  recorder writes an allow rule to the user config, scoping a command glob
  from `annotations.shell_command_arg` (falling back to `"command"`), a path
  glob only for `annotations.file_edit_hint` with a `path` argument, and
  otherwise tool-name only, escaping glob metacharacters; it queues the rule
  for the next run, matching REPL `always` behavior, and repeated identical
  approvals do not duplicate the rule.
- Persistence failure before emitting `interaction_pending` denies the approval
  (or fails the user-input request) without emitting an event.
- A dropped waiter denies the approval (or fails the user-input request).
- Cancel and connection shutdown deny pending interactions with reason
  `"cancelled"`; load/subscribe/resume deny stale pending interactions from a
  prior process with reason `"session resumed after interruption"`.

## Extension custom UI

Extensions can ask the host to show a bounded declarative UI document and
wait for the client to submit or cancel it. The document is data only: no
markup, scripts, or server-initiated JSON-RPC requests.

Notification params (server to client):

- `extension/ui/show`: `{ session_id, request_id, extension, generation, document }`
- `extension/ui/update`: `{ request_id, document }`
- `extension/ui/close`: `{ request_id, reason? }`

`request_id` is bound to one `session_id`, `extension`, and extension
`generation`. A document is `{ title?, body }` where `body` is a tree of
`type`-tagged nodes (`deny_unknown_fields`):

- `text { text, link? }`
- `row { children }`
- `select { id, label, options, default? }` — `options` is a non-empty string
  list and `default` must be one of them
- `confirm { id, label, default? }`
- `input { id, label, placeholder?, default?, secret?, multiline? }`
- `form { fields, submit_label? }`
- `list { items: [{ label, detail?, link? }] }`
- `progress { label?, current, total? }` — `total` must be positive and
  `current` must not exceed it when `total` is present

Interactive `select`/`confirm`/`input` `id` values must match
`[A-Za-z][A-Za-z0-9_-]*` and be unique within a document. `link` values must
use `http://` or `https://`, include a host, and contain no whitespace or
control characters. Documents are validated against the limits below before
anything is emitted; invalid documents fail closed with `-32602` and
`details.reason: "invalid_ui_document"` plus `details.path`.

### `extension/ui/resolve`

Params:

```json
{
  "session_id": "<session id>",
  "request_id": "<request id>",
  "action": "submitted" | "cancelled",
  "values": {"<interactive id>": "scalar value"}
}
```

`values` is optional and omitted on the wire when empty. Keys must be id-shaped
and values must be scalar JSON (string, boolean, number, or null) within the
limits below. Invalid values fail closed with `-32602` and
`details.reason: "invalid_ui_values"` plus `details.path`; the request remains
pending. Result: `{ request_id, resolved: bool }`. Resolution is idempotent: it
returns `resolved: true` once for a pending request whose `session_id` matches,
and `resolved: false` for unknown, already-resolved, or wrong-session
`request_id` values without changing pending state.

### Capability, lifecycle, and cleanup

The client enables extension UI with `initialize` `capabilities.extension_ui:
true`. When the capability is absent or false, broker `show` fails immediately
with `-32602` and `details.reason: "extension_ui_unsupported"` without creating
pending state or emitting a notification.

`wait` blocks until the client resolves, the request is closed, or the
configured timeout elapses (default 300 seconds,
`ServerConfig::with_extension_ui_timeout`). On timeout the server emits
`extension/ui/close` with reason `"timeout"` and returns a `Timeout` error
(`-32005`, `details.reason: "timeout"`). Closing a pending request emits
`extension/ui/close` and fails the waiter with a cancelled error carrying the
close reason. Pending requests are also closed with notifications and failed
waiters on `session/cancel` (`"cancelled"`), `session/delete`
(`"session_deleted"`), `session/unsubscribe` (`"unsubscribed"`),
`extension/reload` (`"extensions_reloaded"`), and connection shutdown
(`"connection_closed"`). Late resolves for closed requests return
`resolved: false`.

## Attachments and artifacts

Attachments upload an arbitrary file in bounded base64 chunks, then commit it
into the host's `BlobStore` so it can be referenced by `session/prompt` and
later read with `artifact/read`.

Limits: at most 20 MiB per attachment (`MAX_ATTACHMENT_BYTES`), at most 512 KiB
decoded per chunk (`MAX_ATTACHMENT_CHUNK_BYTES`), and at most 64 chunks
(`MAX_ATTACHMENT_CHUNKS`). `total_bytes` must not exceed
`total_chunks * 512 KiB`; `sha256` must be 64 hex characters.

### `attachment/begin`

Params:

```json
{"upload_id": "<id>", "session_id": "<id>", "name": "diagram.png",
 "mime": "image/png", "total_bytes": 2048, "total_chunks": 1,
 "sha256": "<64 hex>"}
```

Result while staging:

```json
{"upload_id": "<id>", "state": "staging", "next_chunk_index": 0}
```

Result when the upload was already committed:

```json
{"upload_id": "<id>", "state": "committed",
 "ref": {"ref": {"id": "...", "location": "...", "bytes": 2048, "sha256": "..."},
         "name": "diagram.png", "media_type": "image/png",
         "bytes": 2048, "sha256": "...", "kind": "image"}}
```

`begin` is idempotent for identical metadata (same session, name, mime,
byte/chunk counts, and digest); calling it again returns the current state and
the next missing chunk index (or the committed ref). Reusing an `upload_id`
with different metadata returns `-32007`.

### `attachment/chunk`

Params: `{"upload_id": "<id>", "chunk_index": 0, "data_base64": "<base64>"}`.

Result: `{"upload_id": "<id>", "next_chunk_index": 1}`.

`next_chunk_index` is the first still-missing chunk, or `total_chunks` once all
are present. Re-sending an index with identical bytes is idempotent; a
different payload, an out-of-range index, invalid base64, an oversized chunk,
an unknown upload, or an already-committed upload fails with `-32007`.

### `attachment/commit`

Params: `{"upload_id": "<id>"}`.

Result: `{"ref": AttachmentRef}`. All chunks must be present, the assembled
length must equal `total_bytes`, and the assembled sha256 must match the
declared digest. The bytes are written to the blob store (storage failures map
to `-32008`). Committing an already-committed upload returns the same ref.
`kind` is inferred from `mime` (`image/`, `audio/`, `video/`, else `file`).

### `attachment/abort`

Params: `{"upload_id": "<id>"}`. Result: `{}`. Drops any staging state
(silently succeeds for unknown ids).

### `artifact/read`

Params: `{"ref": {"id": "...", "location": "...", "bytes": 4096, "sha256": "..."}, "offset": 0, "limit": 65536}`.

Result:

```json
{"data_base64": "<base64>", "total_bytes": 4096, "next_offset": 4096}
```

`limit` is clamped to `ServerConfig::max_artifact_read_bytes` (default 1 MiB).
`next_offset` is present while more bytes remain. Read failures and missing
blobs return `-32008`.

## Workspace file search

Workspace file search does not require a session and works while a turn is
running. It requires `ServerConfig.workspace` to be configured and point at an
existing directory; otherwise the request fails with `-32003` invalid state
whose `details.reason` is `workspace_not_configured` or
`workspace_root_invalid`. Search is an on-demand, bounded directory walk over
paths only: no persistent index is kept and file contents are never read.

### `files/search`

Params: `{"search_id": "<id>", "query": "<text>", "limit": 50}` (`limit` is
optional and defaults to `DEFAULT_FILE_SEARCH_LIMIT`, 50).

Result:

```json
{
  "search_id": "s1",
  "query": "main",
  "matches": [
    {"path": "src/main.rs", "score": 176, "indices": [4, 5, 6, 7]}
  ],
  "truncated": false
}
```

- `search_id` must be non-empty after trimming. While a search with that id is
  active on the connection, another `files/search` with the same id fails with
  `-32003` (`details.reason: "search_already_active"`) and leaves the active
  search running. Completed, cancelled, and failed ids can be reused.
- `query` must be at most 512 bytes (`MAX_FILE_SEARCH_QUERY_BYTES`). An empty
  or whitespace-only query returns an empty successful result (`matches: []`,
  `truncated: false`) without walking the workspace. The result echoes the
  original `query` string.
- `limit` must be 1..=200 (`MAX_FILE_SEARCH_LIMIT`); `0` and values over 200
  fail with `-32602` invalid params (`details.reason: "invalid_limit"`). A
  whitespace `search_id` fails with `details.reason: "empty_search_id"`, and an
  over-long query fails with `details.reason: "query_too_long"`; another
  invalid or missing field fails with `-32602`.
- `path` is workspace-relative with `/` separators. Only regular files are
  returned. Symlinks are never followed and symlinked files or directories are
  skipped, so results cannot escape the workspace root.
- `.git`, `.loom`, `node_modules`, and `target` entries are always skipped.
  Dotfiles and dot-directories are skipped unless the trimmed query starts with
  `.`. Workspace and nested `.gitignore` files are honored: parent rules come
  before nested rules and the last matching rule wins; `!` negates a pattern,
  a leading `/` or an embedded `/` anchors it to its `.gitignore` directory, a
  trailing `/` matches directories only, an unanchored pattern matches
  basenames, and `*`/`?` stay within a path segment while `**` crosses segments
  (`**/` also matches zero segments). Symlinked and oversized `.gitignore`
  files are ignored.
- Matching is a case-insensitive subsequence search over the path, preferring a
  basename match and scoring prefix, consecutive, and segment-start matches
  higher. `score` is the integer relevance rank; results are sorted by score
  descending then `path` ascending and bounded by `limit`. `indices` are
  character indices into `path` for the matched characters (for client
  highlighting), not byte offsets.
- `truncated` is true when more matches existed beyond `limit` or traversal
  hit a bound (50,000 visited entries, depth 32 below the root, or 2 seconds).
  Traversal checks the search token throughout and stops on cancellation.

### `files/search/cancel`

Params: `{"search_id": "<id>"}`.

Result: `{"search_id": "<id>", "cancelled": true}`.

- Cancels an active search with that id and returns `cancelled: true`. The
  cancelled search responds promptly with `-32004` cancelled and structured
  `error.data` kind `cancelled`.
- Returns `cancelled: false` idempotently when the id is unknown, already
  finished, or already cancelled. A whitespace `search_id` fails with `-32602`
  (`details.reason: "empty_search_id"`).
- Closing the connection cancels all active searches on it. Searches do not
  block or require a session, and their ids are scoped per connection.

## Trigger completion: `trigger/list`

`trigger/list` returns host-supplied completion groups (such as live child
sessions and selectable profiles) for inline triggers like `@`. It is gated by
the `triggers` capability in `BackendCapabilities`; when disabled, it is
omitted from `initialize` `capabilities.methods` and requests fail with
`-32601`.

Params:

```json
{"session_id": "<id>", "prefix": "@", "query": "work"}
```

`prefix` and `query` are optional. When `prefix` is supplied, only matching
groups are returned.

Result:

```json
{
  "groups": [
    {
      "prefix": "@",
      "kind": "subsession",
      "title": "Subsessions",
      "items": [
        {
          "id": "<child_session_id>",
          "label": "worker#1",
          "insert_text": "@worker#1 ",
          "description": "worker",
          "kind": "subsession",
          "group": "subsessions",
          "color": "info",
          "disambiguator": "#1"
        }
      ]
    }
  ]
}
```

- `TriggerKind` values are `subsession`, `profile`, `resource`, and `custom`.
- When a host installs `ServerConfig::with_trigger_provider`, `trigger/list`
  answers without acquiring the backend lock so completion remains responsive
  while a turn is streaming.
- The coding-agent host excludes permanently `killed` children from
  `subsession` items, disambiguates duplicate names by spawn order (`#1`, `#2`,
  ...), and populates `profile` items with enabled runnable subagent
  definitions.

## `session/event` notifications

Every session event is one notification:

```json
{
  "jsonrpc": "2.0",
  "method": "session/event",
  "params": {
    "session_id": "<id>",
    "log_epoch": 12345,
    "seq": 42,
    "event_id": "<uuid>",
    "timestamp": 1760000000000,
    "execution": {"session_id": "<id>", "agent_id": "runtime", "invocation_id": "<inv-id>"},
    "frame": {"type": "step", "index": 1},
    "event": {"type": "message_delta", "message_id": "...", "delta": {"type": "text_delta", "index": 0, "delta": "Hi"}}
  }
}
```

- Every `session/event` params object carries `log_epoch`, optional
  `execution: ExecutionRef`, and optional `frame: ExecutionFrame` stamped by
  the server; `seq` counts only
  persisted durable events per session within that epoch. Transient
  `tool_update` events carry the current durable `seq` (not a new number), do
  not advance it, and are never persisted or counted in replay coverage.
  Events with no dedicated variant travel as
  `{ "type": "custom", "data": <host value> }`; `timestamp` is Unix
  milliseconds; `event_id` is a unique id per notification.
- Events are immutable once emitted.

### Event variants

| `type` | Fields | Meaning |
| --- | --- | --- |
| `agent_start` | — | The backend run began |
| `agent_end` | `reason` | Run ended (`completed`, `cancelled`, `max_turns`, `error`) |
| `turn_start` | `turn_id`, `index` | A turn started |
| `turn_end` | `turn_id`, `index`, optional `usage`, `stop_reason`, `reason`, `context` | Turn terminal; `reason` appears only on the terminal `turn_end` of a cancelled or errored run; `context` is the latest slice of the context-window usage |
| `message_start` | `message_id`, `role`, `turn_id` | A message began (assistant messages, and synthesized user messages for prompts, accepted steers, and follow-ups) |
| `message_delta` | `message_id`, `delta` | Streaming delta for an assistant message |
| `message_end` | `message_id`, `message`, optional `context` | Completed transcript message; `context` appears on assistant messages when the backend reports context-window usage |
| `tool_start` | `tool_call_id`, `tool_name`, `arguments` | Tool call began |
| `tool_update` | `tool_call_id`, `tool_name`, `update` | Transient tool progress (`stdout_delta`, `stderr_delta`, `progress`), never persisted or replayed |
| `tool_end` | `tool_call_id`, `tool_name`, `result`, `is_error`, optional `error`, `duration_ms`, `truncated` | Tool call finished |
| `interaction_pending` | `interaction` | Persisted pending approval or user-input request |
| `interaction_resolved` | `interaction_id`, `resolution` | Interaction resolved |
| `retry_start` | `attempt`, `delay_ms`, `reason`, optional `status_code`, `provider_code` | Retry scheduled after a retryable leading model error |
| `retry_end` | `attempt`, `outcome` | Retry attempt finished (`succeeded`, `exhausted`, `cancelled`) |
| `compaction_start` | `trigger` | Compaction began; trigger is `{"type":"threshold","estimated_tokens":N}`, `{"type":"overflow","attempt":N}`, or `{"type":"manual"}` |
| `compaction_end` | `trigger`, `outcome`, optional `error`, `context` | Compaction finished (`compacted`, `skipped`, `failed`); `context` is present when the backend reports usage after a successful manual compaction |
| `state_changed` | `info` | Visible session metadata changed (see `SessionInfo` below) |
| `error` | `error`, optional `turn_id` | Runtime error (structured `LoomError`) |
| `extension_state` | `extension`, `key`, `revision`, `value`, optional `status` | Replayable extension state update |
| `ui_descriptors` | optional `descriptors`, `render_descriptors` | Full replacement of declarative UI descriptors |
| `commands_changed` | — | Transient notification indicating the session's slash-command catalog changed (never persisted or replayed); clients refresh `command/list` |
| `themes_changed` | optional `themes` (`Vec<ThemeDescriptor>`) | Transient notification emitted when the session's available UI themes change (never persisted or replayed) |
| `ui_prompt_state_changed` | `active_count`, `depth`, `waiting_for_input` | Transient notification carrying the authoritative active extension UI prompt wait state (never persisted or replayed) |
| `subsession_updated` | `descriptor` | Lifecycle update for one tracked child `SubsessionDescriptor` |
| `context_epoch_switched` | `epoch_id` (`u64`), `reason` (`String`), `tokens_before_est` (`usize`), `tokens_after_est` (`usize`), `saved_tokens_est` (`usize`), `compacted_batches` (`usize`), `omitted_media_delta` (`i64`), `invalidated_prefix_tokens_est` (`usize`) | Durable observability event emitted when request projection switches to a new non-initial context epoch (e.g. microcompact, system prompt change, tool schema change, or prefix divergence) |
| `cache_miss_diagnostic` | `context_epoch` (`u64`), `missed_tokens` (`u64`), `prev_prompt_tokens` (`u64`), `curr_prompt_tokens` (`u64`), `cache_read_tokens` (`u64`), optional `epoch_switch_reason` (`Option<String>`), optional `idle_gap_secs` (`Option<u64>`), `model_changed` (`bool`, default `false`) | Durable diagnostic event emitted when a main model call misses at least the diagnostic threshold of previously cached prompt tokens |
| `custom` | optional `data` | Opaque host-defined event payload |

`message_delta.delta` is block-indexed:

| `delta.type` | Fields |
| --- | --- |
| `text_delta` | `index`, `delta` |
| `thinking_delta` | `index`, `delta` |
| `thinking_signature_delta` | `index`, `delta` |
| `tool_call_start` | `index`, `id`, `name` |
| `tool_call_args_delta` | `index`, `delta` |
| `block_end` | `index` |

`tool_end.result` is the full `ToolResult` (carrying `synthetic` and optional
`failure: ToolFailure`). On `ContentBlock::ToolResult` inside `message_end` and
`Snapshot.messages`, optional `synthetic` distinguishes harness-generated
placeholders (`true`) from real tool results (`false`), and optional `failure`
carries sanitized `ToolFailure { origin, kind, phase?, retryable, side_effect,
code?, hint? }` metadata. Provider wire encoders ignore both fields so prompt
prefix caches stay invariant. Oversized tool text blocks are
previewed to a 32 KiB head+tail (`TOOL_PREVIEW_BYTES`) so a frame stays under
the frame limit; the same bounds apply to tool-result content in `message_end`.
Oversized inline base64 media blocks in `tool_end` and `message_end` are
replaced by a bounded text placeholder describing the media type and size; the
session transcript and artifact store keep the full text and media, and the
optional `truncated` field `{total_bytes, ref}` points to the stored artifact.
`tool_update` events are transient: they stream live with the current durable
`seq` (without advancing it), are excluded from the in-memory and durable
journals, and are never replayed or counted in replay coverage.

For a runtime failure the translator emits `error`, then a closing `turn_end`
with `reason: "error"` if a turn is open, then `agent_end` with reason `error`.
`agent_end` is synthesized when a backend turn returns `Ok` without emitting
one itself, and closes any open turn that the agent did not close itself.
Per-turn `usage` and `stop_reason` state is reset at `turn_start` so values do
not leak into the next turn.

## Snapshots and usage

`session/load`, `session/subscribe`, and `session/resume` return a `Snapshot`:

```json
{
  "session_id": "<id>",
  "log_epoch": 12345,
  "seq": 42,
  "commit_seq": 42,
  "writer_epoch": 1,
  "branch_id": "main",
  "head": "<entry id>",
  "status": "idle",
  "pause_reason": "quota_exhausted",
  "resumable": true,
  "subsession": {
    "child_session_id": "<id>",
    "parent_session_id": "<parent>",
    "label": "worker#1",
    "description": "runs checks",
    "state": "idle",
    "phase": "finished",
    "pending_approvals": 0,
    "interactive": true
  },
  "subsessions": [],
  "active_turn": {"turn_id": "...", "index": 2},
  "active_work": {"background_tasks": 0, "subagents": 0},
  "info": {
    "name": "optional",
    "model": "claude-sonnet-4-5",
    "permission_mode": "default",
    "thinking_level": "medium",
    "context": {"prompt_tokens": 1200, "context_window": 200000},
    "metadata": {"custom_key": "value"}
  },
  "messages": [
    {"entry_id": "<entry id>", "message": {"role": "user", "content": []}}
  ],
  "history_cursor": "<entry id>",
  "pending_interactions": [],
  "pending_ui_prompt_count": 0,
  "themes": [],
  "usage": {
    "input_tokens": 1200,
    "output_tokens": 300,
    "cache_read_input_tokens": 0,
    "cache_creation_input_tokens": 100,
    "cost_usd": 0.02
  }
}
```

- `info: SessionInfo` is `#[non_exhaustive]` and every field is optional:
  optional `name`, `model`, `provider`, `permission_mode`, `thinking_level`,
  `context: {prompt_tokens, context_window}`, `last_error: FailureRecord`
  (sanitized, redacted, and bounded latest turn/invocation failure with
  `origin`, `kind`, `phase?`, `retryable`, `disposition`, `side_effect`,
  `visibility`, `code?`, `provider_code?`, `http_status?`, `retry_after_ms?`,
  `request_id?`, `attempts`, `message`, and `hint?`), and `metadata` (a
  host-defined JSON object of session metadata). Absent fields and empty
  `metadata` are omitted,
  so hosts without coding-agent concepts can report only the metadata they
  support; clients must tolerate absent and unknown fields. `SessionInfo.plan`
  and `SessionPlanState` have been removed (Plan Mode uses `ext/plan/*`,
  `ExtensionState`, `UiDocument`, and `UiDescriptor`). `model` is no longer a
  top-level snapshot field; read it from `info.model` (and pair it with
  `info.provider` when present).
- `messages` is the newest page of the projected model-visible transcript
  (compaction applied, never containing `System` messages), each item as
  `{entry_id?: string, message}`. Persisted projected messages are capped to the
  newest `loom_protocol::SNAPSHOT_MESSAGE_LIMIT` (200), and pending synthesized
  user messages for prompts, steers, and follow-ups covered by `seq` but not yet
  persisted are appended after them with no `entry_id`. `entry_id` is the
  session-store entry backing a persisted message.
- `history_cursor` is the `entry_id` of the oldest persisted message included in
  `messages` when older persisted messages exist; pass it as
  `session/history` `before_entry_id` to backfill older transcript pages. It is
  omitted when `messages` already reaches the start of the projected persisted
  transcript.
- `active_turn` is present only while a turn is running.
- `commit_seq`, `writer_epoch`, `branch_id`, and `head` reflect the canonical
  session log commit represented by this snapshot.
- `active_work` (optional) reports detached `background_tasks` and `subagents`
  counts keeping the session busy while no turn is active.
- `status` is `idle`, `running`, `paused`, or `killed`. `pause_reason`
  (optional) explains why a session is `paused` (for example
  `"quota_exhausted"`). `resumable` (boolean, omitted when `false`) is `true`
  when the session can be explicitly continued via `session/continue` (paused,
  resumable subsession error state, or an abandoned invocation on the active
  branch), and always `false` while `running` or `killed`. Permanently `killed`
  sessions reject mutating RPCs
  (`session/prompt`, `session/continue`, `session/set_model`,
  `session/set_permission_mode`, `session/set_thinking`, `session/compact`,
  `session/switch_leaf`) with `-32003` and
  `data.details.reason: "session_killed"`, while `session/read` and
  `session/history` remain open.
- `subsession` (optional) carries a `SubsessionDescriptor` when the snapshot
  describes a child session; `subsessions` lists tracked child descriptors
  owned by the session. `SubsessionDescriptor` fields are `child_session_id`,
  `parent_session_id`, `label`, `description`, `state` (`running`, `idle`,
  `paused`, `failed`, `timed_out`, `interrupted`, `killed`), optional
  `pause_reason`, `phase` (`starting`, `running`, `returning`, `finished`),
  optional `started_at_ms`, `ended_at_ms`, `duration_ms`, `model`, `color`,
  `tool_use_id`, `pending_approvals`, and `interactive`.
- `pending_interactions` lists persisted unresolved interactions — including
  durable tool suspensions recorded as `EntryKind::SuspensionRecord` — which
  must be resolved (and, for durable suspensions, resumed) with
  `interaction/resolve`.
- `pending_ui_prompt_count` reports the current number of active extension UI
  prompts waiting on client input for the session; live changes arrive via the
  transient `ui_prompt_state_changed` event.
- `themes` lists the session's active `ThemeDescriptor { name, description?,
  data }` entries (empty when omitted); live updates arrive via the transient
  `themes_changed` event.
- `ui_render_descriptors` entries may carry optional `slots: UiRenderSlots {
  header?, summary?, body?, detail? }` overrides merged over default frontend
  renderer chrome.
- `context` (`ContextUsage`: `prompt_tokens`, `context_window`, plus optional
  `cache_read_input_tokens`, `cache_creation_input_tokens`,
  `session_cache_read_tokens`, `session_prompt_tokens`, `prev_prompt_tokens`,
  `missed_cache_tokens`, and `session_missed_cache_tokens` — all `Option<u64>`,
  omitted when `None`) reports the latest context-window and prompt-cache usage
  from the backend's latest usage record. It appears in `info.context` and on
  `message_end` (assistant), `turn_end`, and successful manual `compaction_end`
  events when both usage and window are known; the runtime also updates
  `info.context` from those events. It is distinct from the snapshot `usage`
  lifetime totals below.
- `usage` is the backend's session usage summary when available:
  aggregate input/output/cache-read/cache-creation tokens across the session's
  current branch, plus `cost_usd` when the backend can price them (the coding
  agent computes it from the model catalog). The summary is refreshed when the
  runtime is created and after each turn.

`state_changed` carries a fresh `SessionInfo` and is emitted only when visible
metadata changes on control calls and lifecycle refreshes: `session/set_model`,
`session/set_permission_mode`, `session/set_thinking`, `session/fork`,
`session/switch_leaf`, `session/set_name`, and the runtime
refresh after a turn or successful manual compaction. Clients apply it as a
replacement for their
stored `info`; context updates folded in from turn events may arrive without a
separate `state_changed`.

## Durable journal

The in-memory event journal is always maintained and is bounded by
`ServerConfig::max_journal_events` (default 4096) events. When the host also
configures a journal directory (`ServerConfig::with_journal_dir(dir)`), the
journal is persisted so replay survives process restarts:

- `<dir>/<session_id>.jsonl` holds one `SessionEventParams` object per line.
- `<dir>/<session_id>.epoch` holds the session's `log_epoch` (a non-zero u64).
  A missing or zero epoch file generates a fresh epoch.

On first use in a session the journal and epoch files are opened; the
persisted epoch, the last journaled `seq`, and the bounded event tail are
restored. Durable `seq` counts persisted events only; transient `tool_update`
events carry the current durable `seq` without advancing it and are never
journaled or counted in replay coverage. A malformed line is treated as a
truncated tail: parsing stops at the first bad line and the valid prefix is
rewritten atomically (`.jsonl.tmp` then rename). A non-empty file missing its
final LF is also rewritten so later appends keep one event per line. The file
is append-and-flush while under the limit; once the persisted count reaches
`max_journal_events`, each new event rewrites the file atomically with the
retained tail. Journal write errors are ignored (the in-memory journal remains
authoritative for the connection). `session/delete` closes the journal and
removes the `.jsonl`, `.epoch`, and `.tmp` files; `session/unsubscribe` closes
the detached runtime's journal handle without removing the files.

Replay via `session/subscribe`/`session/resume` uses `log_epoch` and `after_seq`
as described above. When the epoch does not match (a new server process
generated a new epoch, or the cursor was evicted from the bounded journal), the
server returns a fresh snapshot with `replayed: false` and the client resumes
from that snapshot. `durable_journal` in `initialize` capabilities reports
whether the host persists the journal.

## Host configuration and extension points

These are host-library knobs on `ServerConfig`, not wire fields:

- `blob_store` — `BlobStore` used by attachments and `artifact/read`.
- `max_frame_bytes` — default 4 MiB.
- `outbound_capacity` — bounded outbound queue size, default 1024.
- `max_artifact_read_bytes` — per-read cap, default 1 MiB.
- `max_journal_events` — in-memory and on-disk journal bound, default 4096.
- `journal_dir` — enables the durable journal; also sets `durable_journal`.
- `extension_ui_timeout` — extension custom UI response timeout, default 300
  seconds; set with `ServerConfig::with_extension_ui_timeout`.
- `store` — `SessionStore` used for catalog operations (`session/list`,
  `session/set_name`, `session/delete`) when no runtime owns the session.
- `models` — fallback model source for `model/list` without a session.
- `server_name` / `server_version` — reported in `initialize`.
- `workspace` — optional `WorkspaceInfo { root, name? }` reported in
  `initialize`; set with `ServerConfig::with_workspace` and omitted when unset.
  `files/search` requires it and uses `root` as its boundary.
- `capabilities` — `BackendCapabilities` advertised in `initialize` and used to
  gate method dispatch; set with `ServerConfig::with_capabilities` (defaults
  enable every capability and all four media kinds). Connection capabilities
  are also passed to backend factories in `BackendRequest.capabilities`.
- `method_handlers` — custom `MethodHandler` registrations added through
  `ServerConfig::with_method`; they dispatch in the same registry as built-ins,
  a custom handler with a built-in name replaces the built-in, and handlers
  return `MethodOutcome::Result(Value)` or `MethodOutcome::Responded` when they
  already sent their own response. Custom handlers are advertised after
  protocol methods in sorted order unless a registered capability gate
  disables them.
- `session_list_decorator` — optional host hook applied to each stored
  session when building `session/list` entries (for example to populate
  `relationship.parent_session_id` and `relationship.kind` from host records).
- `live_session_decorator` — optional host hook run after stored session
  metadata and owned `SubsessionDescriptor`s are merged into `session/list`.
- `trigger_provider` — optional lock-free provider backing `trigger/list`
  without acquiring `backend.lock()`.
- `board_provider` — optional `BoardProvider` backing `board/list`,
  `board/read`, `board/post`, and `board/mark_read` when
  `BackendCapabilities::boards` is `true` (default `false`).
- `artifact_list_provider` — optional `ArtifactListProvider` backing
  `artifact/list` when `BackendCapabilities::artifact_list` is `true` (default
  `false`).
- `SessionBackend::subsession_control` — optional lock-free
  `SubsessionControl` handle allowing `session/prompt` and `session/cancel` to
  route directly to parent-hosted child subsessions without materializing
  standalone child runtimes or blocking on the parent backend lock. Secondary
  hosts enable it by returning `Some(Arc<dyn SubsessionControl>)`, replace it
  with a custom implementation, or disable it by returning `None` (the
  default).

## Shared Boards and Named Artifact Index (Capability-Gated)

Single-agent hosts keep `BackendCapabilities::boards = false` and
`BackendCapabilities::artifact_list = false`, so the methods below are omitted
from `initialize.capabilities.methods` and rejected with `-32601`
(`method_not_found`).

### `board/list`

Params: `{"session_id": "<id>"}`.

Result: `{"boards": [{"board_id": "...", "scope_id": "...", "title": "...", "latest_seq": 0, "unread_count": 0}]}`.

### `board/read`

Params: `{"session_id": "<id>", "board_id": "<id>", "member_id": "?", "sender": "?", "mention": "?", "query": "?", "after_seq": 0, "limit": 100}`.

Result: `{"board_id": "<id>", "posts": [BoardPostDto], "unread_from_seq": 1, "unread_count": 1, "latest_seq": 1, "adjacency": [{"from": "...", "to": "...", "count": 1}]}`.

### `board/post`

Params: `{"session_id": "<id>", "board_id": "<id>", "sender": "?", "body": "...", "reply_to": 1}`.

Result: `{"post": BoardPostDto}`.

When a post succeeds, the server broadcasts a transient `session/event` with
`{"type": "board_posted", "board_id": "<id>", "post": BoardPostDto}` to live
subscribers of `session_id` without advancing the durable session journal
sequence.

### `board/mark_read`

Params: `{"session_id": "<id>", "board_id": "<id>", "member_id": "<member>", "last_read_seq": 1}`.

Result: `{"last_read_seq": 1}`.

### `artifact/list`

Params: `{"session_id": "<id>", "scope_id": "?", "kind": "?"}`.

Result: `{"artifacts": [{"id": "...", "scope_id": "...", "name": "...", "kind": "...", "artifact_id": "<sha256>", "byte_len": 42, "media_type": "text/markdown", "version": 1, "author": "?", "created_at_ms": 0}]}`.

Clients preview selected entries through the existing `artifact/read` RPC.

The host binds sessions through the decomposed `SessionBackend` trait and
`BackendFactory`: `SessionBackend` covers core identity, store, turn execution,
compaction, steering, and session/model metadata, while optional extension,
command, UI, and control capabilities are exposed through `ExtensionFacet`,
`CommandFacet`, `UiFacet`, and `ControlFacet` (missing facets fail closed via
`unsupported_facet_error`). Default implementations return empty metadata or
an unsupported-operation error (`approval_recorder` returns `None`, rejecting
`approved_always`, and `set_extension_ui_broker` is a no-op).
`ApprovalRecorder::remember_tool_approval` persists a remembered approval and
returns a `RememberedApproval` matcher.
`ExtensionUiBroker::show`/`update`/`close`/`wait` are installed by the host
runtime in `create_runtime` and keep their pending registry independent of
backend and runtime locks so backends can wait for client resolution from
command or turn execution without deadlock. Wire types live in `loom-protocol`;
the host runtime, journal, translator, broker bridge, extension UI broker, and
attachment staging live in `loom-app-server`.

## Limits at a glance

| Limit | Default |
| --- | --- |
| Frame size | 4 MiB |
| Outbound queue | 1024 messages |
| Journal events retained | 4096 |
| Artifact read bytes per request | 1 MiB |
| Attachment total size | 20 MiB |
| Attachment chunk decoded size | 512 KiB |
| Attachment chunks | 64 |
| Tool preview on the wire | 32 KiB head+tail |
| File search query bytes | 512 |
| File search matches | 50 default, 200 max |
| Extension UI document or values serialized bytes | 64 KiB |
| Extension UI nodes | 256 |
| Extension UI nesting depth | 8 |
| Extension UI text field bytes | 4096 |
| Extension UI id or value key bytes | 64 |
| Extension UI select options | 64 |
| Extension UI list items | 128 |
| Extension UI response value entries | 64 |
| Extension UI response string bytes | 4096 |
| File search traversal | 50,000 entries, depth 32, 2 seconds |
