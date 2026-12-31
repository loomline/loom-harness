# Protocol schema

[`docs/protocol/schema.json`](protocol/schema.json) is a deterministic JSON
Schema (draft 2020-12) for the app-server wire contracts. The schema is
generated from `loom_protocol::protocol_schema()` and
`loom_protocol::protocol_schema_json()`; do not edit the JSON by hand.

```sh
cargo run -q -p loom-protocol --example protocol_schema > docs/protocol/schema.json
```

`crates/loom-protocol/tests/integration/schema.rs` fails when the committed document differs
from `protocol_schema_json()`, when `methods` differs from
`loom_protocol::methods::ALL`, or when sample envelopes/params/snapshots do
not validate against the definitions.

## Document layout

Top-level keys:

- `$schema` (`https://json-schema.org/draft/2020-12/schema`), `$id`, `title`,
  and a short `description`.
- `protocol_version` (`1`, `PROTOCOL_VERSION`), `extension_api_version`
  (`1`), and `snapshot_message_limit` (`200`, the persisted message cap in
  `Snapshot.messages`).
- `methods`: the 43 protocol request method names from
  `loom_protocol::methods::ALL`. The runtime `initialize` result's
  `capabilities.methods` is filtered by host capabilities and can additionally
  list sorted custom methods registered with `ServerConfig::with_method`; the
  static schema's `ServerCapabilities.methods` / `RequestMethod` enum covers
  the protocol method set.
- `notifications`: `session/event`, `extension/ui/show`,
  `extension/ui/update`, `extension/ui/close`.
- `definitions`: all referenced wire types keyed by name and referenced with
  `#/definitions/<Name>`.

`definitions` covers the JSON-RPC envelopes and errors (`JsonRpcRequest`,
`JsonRpcResponse`, `JsonRpcNotification`, `JsonRpcSuccessResponse`,
`JsonRpcErrorResponse`, `RequestId`, `RpcError`, `LoomError` including
optional `request_id` and `attempts` plus expanded 26-variant `ErrorKind` and
12-variant `ErrorPhase` with `policy` and `budget`, `ToolFailure`,
`FailureRecord`, `RequestMethod`, `NotificationMethod`, `ProtocolVersion`),
handshake and capabilities (`InitializeParams`, `InitializeCapabilities`,
`ClientInfo`, `InitializeResult`, `ServerCapabilities`, `ServerInfo`,
`ClientUiCapabilities`, `WorkspaceInfo`), snapshots and session info
(`SessionLoadResult`, `SessionSubscribeResult`, `Snapshot`, `SnapshotMessage`,
`ActiveTurn`, `SessionInfo` including optional `last_error: FailureRecord`,
`SessionUsageSummary`, `ThemeDescriptor`, `Usage`, `ContextUsage` — `prompt_tokens`/`context_window` plus optional `u64` fields `cache_read_input_tokens`, `cache_creation_input_tokens`, `session_cache_read_tokens`, `session_prompt_tokens`, `prev_prompt_tokens`, `missed_cache_tokens`, and `session_missed_cache_tokens`),
transcript and events (`Message`, `Role`, `ContentBlock::ToolResult` with
optional `synthetic` and `failure: ToolFailure`, `MessageDelta`, `ToolUpdate`,
`TruncatedOutput`, `SessionEvent` including durable `ContextEpochSwitched` and
`CacheMissDiagnostic`,
`SessionEventParams`, reason/trigger/outcome enums, `StopReason`,
`CompactionTrigger`, `CompactionOutcome`, `RetryOutcome`,
`InteractionResolution`), extension state
(`ExtensionStateSnapshot`, `ExtensionStateStatus`), command and resource reload
contracts (`CommandInfo` including `aliases`, `action`, `has_completions`, and
`keybinding_hint`, `KeybindingHint`, `CommandCompleteParams`,
`CommandCompleteResult` reusing `TriggerItem`, `CommandRunResult` with
`command` and `output_action`, `ResourceReloadResult`,
`ResourceDiagnosticInfo`), and UI contracts
(`UiDescriptor`, `UiDescriptorProgress`, `UiRenderDescriptor` including
optional `UiRenderSlots`, `UiResourceDeclaration`, `UiCspPolicy`).

## Snapshot and replay semantics

- `session/load` registers the session and returns `Snapshot` after resolving
  previously persisted pending interactions as denied with reason
  `"session resumed after interruption"` (no historical events are emitted for
  those resolutions). An active turn is paused around snapshot construction
  and replay so buffered `message_end` events reflected in the snapshot cannot
  be delivered twice.
- `session/subscribe` accepts optional `after_seq` and `log_epoch` and returns
  `{snapshot, replayed}`. When both cursor fields are supplied, `log_epoch`
  matches the server's current epoch, `after_seq <= seq`, and the retained
  journal covers `after_seq + 1` contiguously through the current durable `seq`,
  the server sets `replayed: true` and sends missed `session/event`
  notifications after the response under the same lock, so live events cannot
  interleave. Durable `seq` counts persisted events only; transient events (such
  as `tool_update`, `board_posted`, and `commands_changed`) carry the current
  durable `seq` without advancing it and never affect replay coverage (including
  `themes_changed` and `ui_prompt_state_changed`). Otherwise
  the server returns a fresh snapshot with `replayed: false`, and the client
  adopts the snapshot as authoritative even when `replayed: true`.
- `session/resume` requires both cursor fields and has the same result and
  replay behavior. Pass the `log_epoch` and `seq` from a previous snapshot or a
  durable journal cursor; if replay is impossible the response falls back to a
  fresh snapshot (`replayed: false`).
- `Snapshot.seq` is the durable monotonic per-session sequence within `Snapshot.log_epoch` (persisted events only).
  `Snapshot.messages` holds the newest page of the projected model-visible
  transcript (up to `snapshot_message_limit` persisted entries, compaction
  applied, no `System` entries; pending synthesized user prompts covered by
  `seq` are appended without `entry_id`). `Snapshot.history_cursor` is the
  entry id of the oldest included persisted message when older pages exist;
  pass it as `session/history` `before_entry_id` to backfill.
- `Snapshot.active_turn` is present only while a turn runs.
  `Snapshot.pending_interactions` lists unresolved persisted interactions
  (including durable `EntryKind::SuspensionRecord` tool suspensions) for
  `interaction/resolve`. `Snapshot.pending_ui_prompt_count` reports the active
  extension UI prompt wait count (live updates arrive via transient
  `ui_prompt_state_changed`).
- `Snapshot.extension_states` contains the latest state per
  `(extension, key)` folded along the active branch.
  `Snapshot.ui_descriptors`, `Snapshot.ui_render_descriptors` (supporting
  optional `UiRenderSlots`), and `Snapshot.ui_resources` describe
  connection-visible extension UI and are filtered to the client's negotiated
  capabilities. `Snapshot.themes` lists active `ThemeDescriptor` entries (live
  updates arrive via transient `themes_changed`).
- `SessionInfo` is `#[non_exhaustive]` with every field optional:
  `name`, `model`, `provider`, `permission_mode`, `thinking_level`, optional
  `context`, optional `last_error: FailureRecord` (sanitized redacted/bounded
  latest failure record), and `metadata` (host-defined JSON object omitted when
  empty). `session/plan` and
  `SessionInfo.plan` / `SessionPlanState` have been removed; Plan Mode runs as a
  pure extension over `ext/plan/*`, `ExtensionState`, `UiDocument`, and
  `UiDescriptor`. Hosts without coding-agent concepts can report only supported
  fields, and clients must tolerate unknown or absent fields.

## Client capability negotiation

`initialize` `capabilities` accepts the extension UI shape under
`extension_ui` (or `ui` / root fields for compatibility) and recognizes legacy
boolean `extension_ui: true` as enabling extension UI. The structured form
supports `slots` (subset of `status`, `widget`, `header`, `footer`, `toast`,
`render`), `rich_ui`, and `ui_resources`; omitted fields mean no support. The server advertises extension UI
support through `ServerCapabilities`; absent or false client support rejects
broker `show` with `-32602` and `details.reason:
"extension_ui_unsupported"`. Host `BackendCapabilities` can disable UI
descriptor advertisement and related `ui_rich_documents`/`ui_resources` flags.
Resource declarations use `ui://<extension>/<path>`
URIs, CSP HTTPS origins, required `fallback_text`, and permissions from
`read_session`, `write_session`, `clipboard_read`, `clipboard_write`, and
`network`. Declarations are session-scoped and cleared when the session
closes, unsubscribes, deletes, or reloads extensions.

See [app-server protocol](protocol.md) for method behavior and event
streaming.
