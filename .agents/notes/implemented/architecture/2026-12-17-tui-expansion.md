# Agent Note: TUI expansion (inline mode, tabs, reconnect, protocol additions)

Status: implemented

## Problem

The terminal frontend was a single fullscreen view over one session with no
inline scrollback mode, no tab or workspace dimension, no reconnect story, and
no protocol surface for session history paging, branch trees, workspace file
search, or extension-owned UI. Adding those features only inside `loom-tui`
would have duplicated logic the app-server and session crates already own
(history projection, tree leaves, workspace trust boundaries, extension
lifecycle) and would have left remote and non-TUI clients without the same
capabilities. The same features also have hard terminal constraints: mouse
capture competes with native selection, many terminals swallow key chords or
OSC sequences, and multiplexers alter passthrough semantics.

## Decision

- **Workspace is the connection boundary.** Each `Connection` owns an
  `AppClient` and event stream; a tab is a session on one connection. Tabs on
  the same connection open different sessions, and reopening a session focuses
  its existing tab. Cross-workspace behavior is connection switching, never a
  session-scoped workspace field, so trust, config, provider, MCP, and
  extension state cannot leak across workspaces.
- **Protocol-first primitives.** Session history paging (`session/history`),
  entry-tree queries and leaf switching (`session/tree`, `session/switch_leaf`),
  workspace metadata in `initialize`, bounded on-demand workspace file search
  with cancel (`files/search`, `files/search/cancel`), extension UI
  show/update/close/resolve, and connection-scoped `session/unsubscribe` live
  in `loom-protocol`, `loom-app-server`, and `loom-app-client`. `loom-tui`
  keeps rendering, input, selection, search state, notifications, and config.
  `PROTOCOL_VERSION` stays 1; clients feature-detect via advertised methods.
- **Shared state, two renderers, per-capability degradation.** Inline and
  fullscreen modes compose from the same `AppState` and scene model.
  Fullscreen owns scrolling, selection, mouse, and search; inline commits
  finalized cells once to native scrollback and leaves terminal-native search
  and selection in charge. `CapabilityProfile` is conservative: SSH,
  multiplexers, and unknown terminals claim no mouse, focus, clipboard, or
  passthrough support unless configured, and each capability degrades
  independently. Inline is the default outside known-good local terminals.
- **Tabs keep background work alive.** Switching tabs only changes focus;
  background tabs stay subscribed, keep independent transcript/composer/
  search/modal state, accumulate unread markers, and treat notifications as
  unfocused. Closing a tab unsubscribes and preserves the session log; closing
  a busy tab requires confirmation (cancel-run-then-close or leave-running)
  and a detach watcher retries the idle-only unsubscribe when the session
  becomes idle.
- **Reconnect resumes by cursor, not by blind resend.** A reconnectable
  connection keeps its tabs, retries with exponential backoff, and resubscribes
  each tab with its stored cursor. A contiguous journal replay applies only the
  missing durable events; the subscribe snapshot is authoritative for the
  cursor and transcript regardless of `replayed`, and a cursor gap or epoch
  change reloads the snapshot (rebuilding pending interactions and preserving
  the composer). In-flight or submitted prompts are never auto-resent, effects
  fail immediately while disconnected, and connections owned in-process stay
  fatal on loss instead of silently restarting.
- **CLI exposes the model through repeatable flags.** Repeatable `--workspace`
  starts one in-process app-server connection per directory;
  repeatable `--connect <command>` spawns a shell command speaking the
  app-server protocol over stdio and attaches a reconnector that kills and
  respawns the child. Non-TUI modes accept at most one workspace and no
  connect. `--resume` targets only the first connection; `--model` overrides
  all connections.
- **Extension UI is declarative and bounded.** Extensions submit validated,
  size- and depth-bounded `UiDocument` trees; the protocol carries show/update/
  close notifications and a scalar-valued response. Only the active tab shows
  an extension UI request; background tabs mark it unread and notify. No-render
  hosts fail closed, while the REPL offers a text fallback and the TUI renders
  the document as modals.
- **Keymap, Vim, selection, and notifications follow terminal limits.** Tab
  actions are named, context-resolved, and rebindable like all other actions;
  Vim is composer-local (Insert/Normal/Visual with registers, repeat, undo)
  with optional two-character escape. Fullscreen selection and transcript
  search operate on complete cell content rendered through a cell-id anchored
  selection; inline rejects both with a hint. Clipboard uses write-only OSC 52
  through the serialized output arbiter; notifications use OSC 777/9/BEL chosen
  by capability with tmux/screen passthrough only when confirmed.
- **Cross-platform CI gate.** The workflow runs app-client and TUI tests on
  macOS and Windows in addition to the full Linux workspace gate.

## Alternatives considered

- **Per-session workspace field** — rejected because config, trust, tools,
  extensions, and MCP initialize per process/workspace; moving workspace into a
  session would either duplicate those layers or leak them across workspaces.
- **TUI-local history, tree, and search logic** — rejected because it would
  fork session semantics and leave other clients (REPL, headless, future hosts)
  without them; protocol primitives keep one source of truth.
- **Arbitrary extension component trees / local rendering callbacks** —
  rejected because they cannot be validated, bounded, or rendered
  consistently across local, remote, and text-only fronts; declarative
  documents keep the protocol wire-only and fail-closed.
- **Inline mode with application-owned mouse/selection** — rejected because
  committed scrollback lines are outside application control; inline relies on
  the terminal's native selection and search instead of fighting them.
- **Network listener and built-in auth for remote workspaces** — rejected in
  favor of duplex streams over existing transports (SSH forwarding, stdio
  child processes), which reuse the transport's authentication and avoid a new
  server security surface.
- **Reconnect by resending the last prompt or snapshot-only reload** — rejected
  because a resend can double-execute a turn, and snapshot-only discards
  fine-grained streaming updates the journal can replay when contiguous. The
  shipped reconnect treats the subscribe snapshot as authoritative even when
  replay events are also returned.
- **Implicit current-directory connection alongside `--connect`** — rejected
  because explicit connects should define the tab set; users can still add
  `--workspace .` explicitly when they want both.

## Consequences

- The TUI depends only on `loom-app-client` and `loom-protocol` (not on
  `loom-core`); new features need server changes first, which keeps remote and
  in-process behavior identical but makes `loom-tui` changes span
  protocol/app-server/client when a capability crosses the wire. Domain
  commands and presentation fields come from server descriptors and session
  metadata, not built-in application commands.
- `session/unsubscribe` remains idle-only, so tab close and leave-running
  detach paths use a watcher instead of forcing cancellation server-side.
- In-process connection loss is fatal by design; only connections with a
  reconnector (remote `--connect`) get the degraded reconnect UX.
- Terminal compatibility relies on conservative capability detection with
  explicit `[ui]` overrides; unsupported terminals fall back to inline or the
  line REPL instead of failing into a half-initialized terminal.
- User-layer `[ui]` settings (`theme`, `mode`, notifications, keymap, vim,
  mouse, copy-on-select) are the only tuning surface; project config cannot
  override UI presentation.

## Related

- [TUI frontend and app client](2026-12-17-tui-frontend-and-app-client.md)
- [App-server protocol](2026-12-16-app-server-protocol.md)
- [Session v2 schema](2026-12-16-session-v2-schema.md)
