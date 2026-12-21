# Agent Note: TUI frontend and app client

Status: implemented

## Problem

The harness has an app-server protocol, a reference CLI, and a line-based REPL,
but no rich terminal interface. Users need an interactive surface that shows
streamed assistant text, thinking, tool calls and diffs, modals for approvals
and user input, slash-command completion, session/model pickers, and a status
footer with model/context information.

The interface must not reach into the coding-agent runtime directly: the
protocol is the durable client boundary for future external clients, and the
TUI is the first real consumer that proves the protocol is complete. At the
same time, the coding agent must not depend on terminal UI libraries, and
`loom-protocol` must stay wire-only so it can be embedded by servers and
clients without pulling an async runtime or UI stack.

Product positioning also matters: `loom-coding-agent` is the only application
in this repository. Future hosts are separate projects built on the harness
crates, not additional in-repo frontends.

## Decision

### Client library and wire additions

`loom-app-client` is the typed client for the app-server protocol. It depends
only on `loom-core` and `loom-protocol` (plus serde/tokio/futures), never on
the app-server host or coding agent. `connect_stream(stream, ClientConfig)`
splits any async duplex stream and spawns one reader task and one writer task;
requests are multiplexed by id and protocol notifications are delivered through
`EventStream`. The client covers initialize, session create/load/subscribe/
resume/delete/fork/plan/rename/prompt/cancel/compact, model/session/command/
extension queries and mutations, interaction resolution, and bounded chunked
attachment upload. `SessionCursor` tracks per-session durable sequence
continuity within `log_epoch` (transient events do not advance it; gaps and
epoch changes require an authoritative snapshot), and `PendingInteractions`
tracks unresolved approval/user-input requests.

Protocol additions required by the TUI carry types rather than UI state:
`SessionInfo` in snapshots and `state_changed` events (optional name, model,
permission mode, thinking level, plan state, context usage, and host-defined
`metadata`); `ContextUsage` on `info.context`, assistant `message_end`,
`turn_end`, and successful manual `compaction_end`; `session/set_thinking`;
`session/list` entries with `updated_at`, latest branch `model`, and optional
generic `relationship`, sorted newest first; snapshot
`SnapshotMessage { entry_id?, message }` with pending synthetic messages
lacking an entry id; `InteractionKind::UserInput` optional `options` forwarded
by `ask_user` through `request_user_input_with_options`; and
`InteractionResolution::ApprovedAlways`, which calls the backend's
`ApprovalRecorder` before resolving, fails closed when no recorder is present,
and retains a `RememberedApproval` matcher that auto-allows matching requests
in the same runtime. Command descriptors carry `output_action`, optional
generic UI actions, `source`, `argument_hint`, `hidden`, and `overrides_local`
so the frontend branches on descriptors rather than command kinds.

### Terminal frontend

`loom-tui` is a generic terminal frontend over the app-server protocol. It
depends only on `loom-app-client` and `loom-protocol`, never on `loom-core` or
`loom-coding-agent`; every runtime effect goes through typed client calls, and
all session state is derived from the initial subscribe snapshot, server
descriptors/metadata, and the event stream. Sessions open from the subscribe
snapshot without requiring `command/list`; optional command/model lists are
requested only when the server advertises them. Domain commands, footer/status
slots, thinking options, and transcript items come from server descriptors,
`SessionInfo.metadata`, and host-registered `ToolRenderer`/
`TranscriptItemRenderer` registries; coding-specific commands, footer fields,
thinking levels, branding, and subagent notification parsing live in the
coding host.

The crate is layered for testability:

- Terminal layer: `term` owns alternate screen, raw mode, bracketed paste,
  synchronized frame output, and restore on drop/panic; `frame` coalesces
  redraws; `width` handles display width, sanitization, truncation, and
  wrapping; `input` converts crossterm events into key actions and a default
  keymap; `theme` resolves `dark`/`light`/`auto` (with a bounded OSC 11 probe)
  into a semantic palette.
- Rendering layer: `editor`/`composer` implement the multi-line composer,
  undo/redo, history, and large-paste atoms; `markdown` handles cached
  rendered markdown; `highlight` lazily loads syntect defaults for fenced and
  indented code; `diff`, `tool`, `slash`, `transcript`, and `view` render
  cells, tool output, diffs, the slash palette, modals, pickers, footer, and
  composer.
- Application layer: `app` owns deterministic `AppState`, effects, modal
  stacks, and modal key handling; `run` owns the async event loop that
  multiplexes terminal input, client events, command/model/session loading,
  RPC effects, and frame ticks.

The `loom` CLI enters the TUI only when stdin and stdout are both terminals and
none of `--repl`, `--app-server`, `--print`, `--help`, or `--version` is set.
`--repl` or redirected streams use the existing line REPL; `--resume`,
`--model`, and `--permission-mode` apply to both interactive paths. The TUI
resolves `[ui] theme` (user config layer only; project `[ui]` is ignored)
before entering the terminal, starts the app server in-process over a duplex
stream with the same `app_server_components` as `--app-server`, connects
`loom-app-client`, and awaits the server task for a bounded timeout before
aborting it on exit so no server task outlives the process. TUI errors are
reported ahead of a server error, and the terminal is always restored.

## Alternatives considered

- **Talk to `CodingSession` directly from the TUI.** Simpler in-process calls,
  but it would couple the UI to the coding agent, skip the protocol boundary,
  duplicate approval/event translation, and leave the app-server untested as a
  client boundary. The in-process app server keeps one host path for both
  `--app-server` and the TUI.
- **Spawn `loom --app-server` as a child process.** Gives process isolation
  but adds IPC framing, lifecycle, signal, and startup-cost complexity with no
  benefit for a single-user terminal frontend. A duplex stream over
  `loom-app-client` exercises the same wire code without subprocess management.
- **Put client helpers in `loom-protocol`.** Blurs the wire-only contract and
  pulls async runtime/multiplexing concerns into the protocol crate every
  server and embedding depends on. A separate `loom-app-client` keeps the
  protocol dependency-light.
- **Use a full-screen alternate-screen TUI from the start.** Accepted for the
  interactive surface because modals, pickers, diff views, and streaming
  tool output need stable layout and synchronized redraws; line REPL remains
  available for scripts, pipes, and minimal terminals.
- **Use third-party editor/input/widget crates for the composer and modals.**
  Rejected in favor of a small own composer/editor and explicit `AppState`
  because paste atoms, slash completion, modal key routing, undo/history, and
  modal-incompatible keymaps were easier to make deterministic and testable
  directly.
- **Render syntax highlighting without syntect.** Rejected: syntect provides
  broad language coverage offline; defaults are loaded lazily in `OnceLock`
  and oversized code falls back to plain styled lines, keeping startup and
  pathological payloads bounded.
- **Client-side always-allow tracking only.** Rejected because approvals must
  survive restarts and match the coding-agent's escaped user-config rules.
  Making `approved_always` a resolution backed by `ApprovalRecorder` keeps
  persistence, fail-closed behavior, and same-runtime auto-allow at the server.
- **Free-form user input prompt only.** `ask_user` choices were already part
  of the tool contract; carrying optional `options` on `InteractionKind::
  UserInput` lets the TUI present selections while text-only brokers keep the
  composed prompt format.
- **Allow project config to set `[ui] theme`.** Rejected for the same reason
  as other UI/trust-sensitive settings: a repository should not control the
  user's terminal appearance. The key is user-layer only.

## Consequences

- The TUI is another protocol client, so protocol fixes benefit both the TUI
  and external clients; any UI need must be expressed in protocol methods,
  events, descriptors, or snapshot metadata rather than reaching into the
  runtime. Domain commands, footer/status fields, and thinking options are
  server descriptors or `SessionInfo.metadata`; `loom-tui` embeds no
  application command list or branding.
- The protocol grew to 34 methods (extension custom UI adds
  `extension/ui/resolve` with bounded show/update/close notifications, and
  connection-scoped `session/unsubscribe` detaches a session runtime); this
  work added `SessionInfo`/`state_changed`, context usage, structured
  user-input options, `approved_always`, workspace file search
  (`files/search`, `files/search/cancel`), and richer session-list metadata;
  `PROTOCOL_VERSION` remains 1 because clients feature-detect methods from
  `initialize` capabilities.
- The in-process server implementation shares `app_server_components` with
  `--app-server`; shutdown ordering is explicit (drop client/events, bounded
  wait, abort) so an exited TUI never leaves a detached server task.
- `loom-tui` owns terminal lifecycle and rendering; it must restore raw mode,
  alternate screen, and cursor state on error/panic, and tests pin dark theme
  to avoid terminal background probes.
- Test coverage is split: `loom-app-client` tests drive a mock peer over
  in-memory duplex streams; `loom-tui` tests cover render snapshots/TestBackend
  frames, editor/input, renderers, descriptor-driven commands/footer/status
  slots, thinking options, transcript item renderers, modal keys, and app
  state; coding-agent tests include an in-process connect/shutdown test and a
  `portable-pty` + `vt100` + wiremock end-to-end PTY test for default TUI,
  `--repl` fallback, model response rendering, and alternate-screen restore.

## Verification

- `cargo test -p loom-app-client`
- `cargo test -p loom-tui`
- `cargo test -p loom-coding-agent --features scripting` (includes
  `tui_frontend` and `tui_e2e` PTY tests)
- `cargo test -p loom-app-server -p loom-protocol`

## Related

- [App-server protocol](2026-12-16-app-server-protocol.md)
- [Permission model](2026-12-16-permission-model.md)
- [Harness completion](2026-12-16-harness-completion.md)
- [Minimal core redesign](2026-12-16-minimal-core-redesign.md)
