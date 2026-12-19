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
  (`DEFAULT_MAX_FRAME_BYTES` = 4 MiB).
- `protocol`: ACP v1 payload types (`initialize`, `authenticate`, `session/new`,
  `session/load`, `session/prompt`, `session/cancel`, `session/update`,
  `session/request_permission`), content blocks, tool call updates, plans, and
  permission outcomes.
- `backend::AcpBackend`: adapter contract. `prompt` streams `AcpEvent::Update`
  (which become `session/update` notifications) and optional
  `AcpEvent::PermissionRequest` (which become agent-to-client
  `session/request_permission` requests).
- `server::{AcpServer, serve_acp}`: line reader, request dispatcher, writer,
  cancellation, permission correlation, and shutdown/EOF cleanup. Prompts run
  concurrently across sessions and serialize per session.
- `app_client::AppClientBackend`: connects to an app-server over any
  `AsyncRead`/`AsyncWrite` stream, creates/loads sessions, prompts with
  `FollowUp`, routes `SessionEvent` updates, and resolves permission requests
  through `interaction_resolve`.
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
| `session/new` | `session/create`. ACP `cwd` is validated but app-server workspace is fixed by the app-server process, and non-empty `mcpServers` is rejected as unsupported. |
| `session/load` | `session/load` (returns an empty result). App-server session-not-found maps to ACP `-32002`. |
| `session/prompt` (text) | `session/prompt` with `StreamingBehavior::FollowUp`; the adapter subscribes to the session event stream before prompting and waits for the target turn to end. |
| `session/prompt` (resource link) | Converted to a Markdown text block `[title-or-name](uri)`. |
| `session/prompt` (image) | Unsupported, fails closed with `-32004`. |
| `session/cancel` | `session/cancel`; also cancels the adapter-side active turn token. Unknown sessions are ignored. |
| `session/update` `agent_message_chunk` | `MessageDelta` text and `MessageEnd` text fallback (only when no delta was seen). |
| `session/update` `agent_thought_chunk` | `MessageDelta` thinking and `MessageEnd` thinking fallback. |
| `session/update` `tool_call` | `ToolExecutionStart` (title is the tool name, `kind: other`, `status: in_progress`, raw input is the arguments). |
| `session/update` `tool_call_update` | `ToolExecutionUpdate` content updates; `ToolExecutionEnd` renders result content and sets `completed` or `failed` with raw output metadata. |
| `session/update` `plan` | Emitted when the active plan changes: active plan lines become entries with medium priority; clearing the plan emits an empty entry list. |
| `session/request_permission` | `InteractionPending` with `ToolApproval`; client option ids map to `Approved`, `ApprovedAlways`, or `Denied`. `UserInput` interactions are auto-denied. A cancelled or failed request resolves as denied/cancelled. |
| Prompt result `stopReason` | `cancelled` for cancelled turns; `max_tokens` for `TurnEnd` max tokens; `refusal` for errored turns; otherwise `end_turn` (including `ToolUse`/completed and `MaxTurns`). |

### Session event coverage

`TurnStart`, `MessageStart`, `MessageDelta`, `MessageEnd`,
`ToolExecutionStart`, `ToolExecutionUpdate`, `ToolExecutionEnd`, `TurnEnd`,
`AgentEnd`, `InteractionPending`, and `StateChanged` plan updates are mapped.
`ExtensionState`, UI descriptors, compaction, retry, and notification events
are ignored by the ACP adapter.

## Limitations

- The app-server workspace is fixed by how the app-server was started; ACP
  `cwd` in `session/new` and `session/load` is not forwarded.
- `session/load` reattaches to the app-server session but does not replay the
  prior transcript as `session/update` notifications.
- No ACP session listing, model selection, slash commands, extension UI, or
  client filesystem/terminal callbacks.
- Standard permission option ids are used (`allow_once`, `allow_always`,
  `reject_once`, `reject_always`); app-server approval rules are not exposed as
  custom ACP options.
- `session/prompt` fails if the same session already has an active prompt
  subscription; the server serializes same-session prompts before dispatch.
- A client error response to `session/request_permission` resolves the
  interaction as denied/cancelled.

## Tests

```sh
cargo test -p loom-acp
```

Coverage includes codec round trips and malformed frames, protocol
serialization, mapper unit tests, fake-backend server dispatch (errors,
concurrency, cancellation, permissions, shutdown, oversized frames), and
end-to-end tests over a scripted app-server with real tool permission
round-trips, cancellation, max-tokens mapping, session loading, and disconnect
cleanup.
