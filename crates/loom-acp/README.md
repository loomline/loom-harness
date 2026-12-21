# loom-acp

Agent Client Protocol (ACP) adapter over the loom harness.

ACP is a separate external adapter boundary. This crate owns ACP wire types and
JSON-RPC 2.0 newline-delimited framing; it is not the internal app-server
protocol and does not change it. `loom-acp` does not depend on
`loom-coding-agent` or `loom-app-server` as libraries. The library uses
`loom-app-client` only in `AppClientBackend` to translate ACP calls to
app-server methods and events.

## Components

- `wire`: JSON-RPC 2.0 requests, notifications, responses, error replies,
  malformed-frame recovery, and a bounded newline frame codec
  (`DEFAULT_MAX_FRAME_BYTES` = 4 MiB). Responses must carry exactly one of
  `result` or `error`; a missing pair or `error: null` without `result` is
  rejected instead of decoding as a null success.
- `protocol`: ACP v1 payload types (`initialize`, `authenticate`, `session/new`,
  `session/load`, `session/prompt`, `session/cancel`, `session/update`,
  `session/request_permission`), content blocks, tool call updates, plans, and
  permission outcomes.
- `backend::AcpBackend`: adapter contract. `prompt` streams `AcpEvent::Update`
  (which become `session/update` notifications) and optional
  `AcpEvent::PermissionRequest` (which become agent-to-client
  `session/request_permission` requests). `supports_always_allow` controls
  whether permission options include `allow_always`.
- `server::{AcpServer, serve_acp}`: line reader, request dispatcher, writer,
  cancellation, permission correlation, and shutdown/EOF cleanup. Prompts run
  concurrently across sessions and serialize per session. A failed permission
  resolution removes the pending request, reports the failure as a
  `session/update` text chunk, and falls back to cancelling the interaction
  (and the active turn if cancellation also fails) so the turn cannot hang.
- `app_client::AppClientBackend`: connects to an app-server over any
  `AsyncRead`/`AsyncWrite` stream, captures the advertised workspace, validates
  and forwards `cwd` on create/load, subscribes with a per-session event cursor
  before prompting, recovers gaps through `session/resume`, maps extension UI
  documents to plain-text fallbacks and cancelled resolutions, resolves
  permission requests through `interaction_resolve`, and cancels/unsubscribes
  registered sessions on shutdown.
- `loom-acp` binary: serves ACP on stdin/stdout and spawns an app-server child
  process via `sh -c` (`cmd /C` on Windows).

## Binary

```sh
loom-acp --app-server-cmd "loom --app-server --workspace /path/to/workspace"
```

The child's stdin/stdout carry the app-server protocol; the child's stderr is
inherited. When the ACP connection ends or the child exits, the process exits
with a status derived from the served session.

## Mapping to app-server

| ACP | App-server |
| --- | --- |
| `initialize` | No app-server call. Returns protocol version 1, `authMethods: []`, `promptCapabilities` with all flags false, and `loadSession` from `supports_load_session`. |
| `authenticate` | No mapping; always fails with `-32004` unsupported. |
| `session/new` | `session/create` with a forward-compatible `cwd` parameter; `cwd` is validated against the `initialize` workspace root when the server advertises one, and non-empty `mcpServers` is rejected as unsupported. |
| `session/load` | `session/load` with the same `cwd` validation/forwarding when supplied (returns an empty ACP result). App-server session-not-found maps to ACP `-32002`. |
| `session/prompt` (text) | `session/prompt` with `StreamingBehavior::FollowUp`. The adapter first calls `session/subscribe` with the session's stored cursor (or no cursor on first use), adopts the returned snapshot as the authoritative cursor, and waits for the target turn to end. Sequence gaps or epoch changes trigger `session/resume`; the snapshot is adopted even when `replayed` is true (replayed events at or below it are skipped), and a snapshot whose target turn is no longer active completes the prompt instead of hanging. |
| `session/prompt` (resource link) | Converted to a Markdown text block `[title-or-name](uri)`. |
| `session/prompt` (image) | Unsupported, fails closed with `-32004`. |
| `session/cancel` | `session/cancel`; also cancels the adapter-side active turn token. Unknown sessions are ignored. |
| `session/update` `agent_message_chunk` | `MessageDelta` text and `MessageEnd` text fallback (only when no delta was seen). |
| `session/update` `agent_thought_chunk` | `MessageDelta` thinking and `MessageEnd` thinking fallback. |
| `session/update` `tool_call` | `ToolExecutionStart` (title is the tool name, `kind: other`, `status: in_progress`, raw input is the arguments). |
| `session/update` `tool_call_update` | `ToolExecutionUpdate` content updates; `ToolExecutionEnd` renders result content and sets `completed` or `failed` with raw output metadata. |
| `session/update` `plan` | Emitted when the active plan changes: active plan lines become entries with medium priority; clearing the plan emits an empty entry list. |
| `session/update` error text | `SessionEvent::Error` surfaces as an `agent_message_chunk` with `error: <message>`. Extension UI show/update documents surface as an `agent_message_chunk` plain-text fallback and the request is resolved as cancelled. |
| `session/request_permission` | `InteractionPending` with `ToolApproval`; client option ids map to `Approved`, `ApprovedAlways`, or `Denied`. `UserInput` interactions are auto-denied. A cancelled or failed request resolves as denied/cancelled; a backend resolution failure surfaces a `session/update` text chunk and falls back to cancelling the interaction. |
| Prompt result `stopReason` | `cancelled` for cancelled turns; `max_tokens` for `TurnEnd` max tokens; `refusal` for errored turns; otherwise `end_turn` (including `ToolUse`/completed and `MaxTurns`). |

### Session event coverage

`TurnStart`, `MessageStart`, `MessageDelta`, `MessageEnd`,
`ToolExecutionStart`, `ToolExecutionUpdate`, `ToolExecutionEnd`, `TurnEnd`,
`AgentEnd`, `InteractionPending`, `StateChanged` plan updates, and `Error`
are mapped. Extension UI show/update notifications use the plain-text fallback
above. `ExtensionState`/`UiDescriptors` events, compaction, retry, and unknown
notifications are ignored by the ACP adapter. The adapter does not advertise
`extension_ui` in its client capabilities, so a conforming app-server rejects
extension UI requests before emitting them.

## Limitations

- The app-server protocol currently has no per-session `cwd` field: the adapter
  validates `cwd` against the `initialize` workspace metadata when present and
  forwards it on `session/create` and `session/load`, but the current
  app-server still uses its configured workspace. Once the protocol adds the
  field, the forwarded parameter will take effect.
- `session/load` reattaches to the app-server session but does not replay the
  prior transcript as `session/update` notifications.
- No ACP session listing, model selection, slash commands, interactive
  extension UI, or client filesystem/terminal callbacks. Extension UI
  documents degrade to plain text and are cancelled.
- Standard permission option ids are used (`allow_once`/`reject_once`/
  `reject_always`, plus `allow_always` only when the backend supports
  remembered approvals); app-server approval rules are not exposed as custom
  ACP options. `AppClientBackend` defaults to omitting `allow_always` because
  the app-server protocol does not yet advertise an approval-recorder
  capability; hosts that know the backend records approvals call
  `AppClientBackend::with_always_allow(true)`.
- `session/prompt` fails if the same session already has an active prompt
  subscription; the server serializes same-session prompts before dispatch.
- A client error response to `session/request_permission` resolves the
  interaction as denied/cancelled.
- `AppClientBackend::shutdown` requests cancellation and unsubscription for
  registered sessions before stopping the event router; the app-client library
  has no reconnection API, so a disconnected stream fails active prompts with a
  transport error.

## Tests

```sh
cargo test -p loom-acp
```

Coverage includes codec round trips and malformed frames (including missing
`result`/`error` responses), protocol serialization, mapper unit tests (error
events, permission option gating, extension UI fallback), fake-backend server
dispatch (errors, concurrency, cancellation, permission failure fallback,
shutdown, oversized frames), fake app-server protocol tests (cwd forwarding and
validation, cursor subscribe/resume recovery, extension UI events, shutdown
cancellation/unsubscription), and end-to-end tests over a scripted app-server
with real tool permission round-trips, remembered `allow_always` approvals,
cancellation, max-tokens mapping, session loading, and disconnect cleanup.
