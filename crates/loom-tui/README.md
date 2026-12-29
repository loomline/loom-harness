[中文文档](./README.zh-CN.md)

# loom-tui

Generic, domain-agnostic terminal frontend engine for `loom` app-server clients.

`loom-tui` renders server-provided descriptors, commands, and transcript events over `loom-app-client`, with dual fullscreen and inline rendering modes, synchronized output (DEC 2026), lazy viewport virtualization, syntax-highlighted diffs, modal inspectors, and pluggable host renderers.

## Architectural Boundary

`loom-tui` is strictly decoupled from agent internals and reference applications:

- Depends only on `loom-app-client` and `loom-protocol` (which carries pure zero-I/O `loom-ui-contract` types such as descriptors, documents, and slots).
- Zero dependency on `loom-core`, `loom-runtime`, or `loom-coding-agent`.
- Embeds no hardcoded tool names, coding workflows, domain slash commands, filesystem paths, or prompt templates.
- All domain behavior enters through server descriptors (`command/list`, `ui_descriptors`, `ui_render_descriptors`, `themes`), protocol RPCs, or host-injected Rust traits on `RunOptions`.

## Features

- **Dual Rendering Modes**: Alternate-screen `Fullscreen` mode (ratatui differential rendering + DEC 2026 synchronized output + mouse capture) and scrollback-preserving `Inline` mode (append-only committed rows + bounded live region + `Alt+T` alt-screen transcript pager + opt-in `InlineReflowMode`).
- **Lazy Virtualized Transcript**: Transcripts over 64 cells render only the visible window plus 2 buffer screens; offscreen finalized caches evict past 128 cached cells with `top_delta` anchor compensation.
- **Activity Coalescing & Disclosure**: Consecutive related tool calls fold into collapsible `ActivityGroup` cells (absorbing intervening thinking-only assistant cells), respecting the inline `committed_cell_count` boundary. Click, `Alt+E`, or `Ctrl+O` toggles disclosure.
- **Enhanced Diff Renderer**: Unified and 50/50 split (`>= 120` cols in `Auto`, `>= 80` cols in `Split`) diffs with dual line-number gutters, `syntect` dual-state hunk highlighting, intra-line LCS word diff, and gutter-free copy extraction.
- **Markdown & Narrow-Table Transposition**: Streaming-cached `pulldown-cmark` rendering with syntax-highlighted code blocks, Markdown inside expanded thinking blocks, and narrow tables transposed into `Header: Value` record blocks.
- **Responsive Composer & 4-Tier Footer**: Busy activity and risk badges live in the composer top border; the single-row footer degrades cleanly across `Critical > High > Normal > Low` tiers while preserving alerts, `ctx%`, `cache%`, and `tok/s`.
- **Input Ergonomics**: 4-tier `Ctrl+C` escalation with 2s quit-arm TTL, `Ctrl+R` reverse history search, unbracketed `PasteBurst` detection, drag-drop path attach, `Ctrl+V` clipboard image paste, per-chip removal, optional Vim modal editing, external `$VISUAL`/`$EDITOR` handoff, and `?` help overlay.
- **Blocking Prompts & Inspectors**: Guarded `Approval` dialogs (1s typing idle guard, `GrantScope`, child `p`/`m`, risk-tinted borders), `AskUser` wizard (`[1]`–`[9]`, `"Other"`, multi-select, draft preservation), floating read-only overlays (`Info`, `Artifacts`, `Board`, `Agents | Tasks`, `/diagnostics`), live-preview `/theme`, `/model`, `TreePicker`, and threaded `SessionPicker`.
- **Multi-Tab Shell**: Multiple connections/sessions per TUI via `run_tui_shell`, `Alt+1..9` switching, tab-bar mouse clicks, unread/error/approval badges, and dirty close confirmation.
- **Conservative Terminal Protocols**: Environment-driven `CapabilityProfile` detection with `ColorDepth`/`NO_COLOR`, OSC 11 + DA1 background probe, Kitty CSI u keyboard enhancement, OSC 52 clipboard, OSC 133 prompt zones, sanitized OSC 8 hyperlinks, OSC 7501 status, and Kitty/iTerm2 inline images.

## Layout Overview

### Fullscreen Mode (`TerminalMode::Fullscreen`)

```text
+----------------------------------------------------------------------+
| header / ui_widget / status / toast / capsule descriptors (optional) |
+----------------------------------------------------------------------+
| * session-a @ repo │ ! session-b @ api                     (tab bar) |
+----------------------------------------------------------------------+
|                                                 |                    |
|   Transcript viewport (lazy, mouse-scrollable)  |  SidePanel (opt.)  |
|   • user prompt / assistant markdown            |  child transcript  |
|   • ✓ Read 3 files (Alt+E / click to expand)    |  (read-only live)  |
|                                                 |                    |
+----------------------------------------------------------------------+
| ╭─ Queued (1) · Alt+Up / /dequeue to edit last                       |
| │ ↳ [follow-up] run the tests after editing                          |
+----------------------------------------------------------------------+
| ╭─ ⠋ working · 4s · 1 agent ───────────────────────────────────────╮ |
| │ > composer input (Vim / multiline / @mentions / paste chips)     │ |
| ╰──────────────────────────────────────────────────────────────────╯ |
| ▸ main (working) · researcher (approval!)              (agent strip) |
+----------------------------------------------------------------------+
| ◆ app · model-x · ctx 42k/200k 21% · cache 84% · 56 tok/s   (footer) |
+----------------------------------------------------------------------+
```

### Inline Mode (`TerminalMode::Inline`)

```text
  [native terminal scrollback — finalized rows committed once]
  • user prompt                                     (OSC 133 ; A/B)
  • assistant response and completed tool outputs   (OSC 133 ; C)
  ------------------------------------------------------------------
  [bounded live region — repainted in place below scrollback anchor]
  ⠋ streaming assistant output or active tool call...
  ╭─ ⠋ working · 2s ─────────────────────────────────────────────────╮
  │ > composer input                                                 │
  ╰──────────────────────────────────────────────────────────────────╯
  PgUp: older history · model-x · ctx 42k/200k 21%            (footer)
```

Mouse capture stays disabled in inline mode so native terminal selection and scrollback remain untouched. Press `Alt+T` to open the full transcript temporarily in an alternate-screen pager with search and selection.

## Quick Start

Connect an `AppClient` and its paired `EventStream` (from `loom-app-client`), build `RunOptions`, and call `run_tui`:

```rust
use loom_app_client::{AppClient, EventStream};
use loom_tui::{RunOptions, SessionTarget, ThemeMode, TuiError, run_tui};

pub async fn launch(client: AppClient, events: EventStream) -> Result<(), TuiError> {
    let options = RunOptions::new(SessionTarget::New)
        .with_workspace("my-app")
        .with_theme_mode(ThemeMode::Auto)
        .with_resume_hint_template("Resume with: my-app --resume {id}");

    run_tui(client, events, options).await
}
```

To host multiple connections/workspaces in one tabbed TUI, construct `Vec<Connection>` and call `run_tui_shell(connections, options)`. Each `Connection` owns its own `AppClient`, `EventStream`, optional `Reconnector`, and `SessionTarget`.

`run_tui` / `run_tui_shell` initializes the client, resolves the theme, and probes terminal capabilities **before** entering raw mode or the alternate screen, so startup errors leave the terminal untouched. Terminal modes are always restored on exit, `SIGTERM`/`SIGHUP`, `SIGTSTP`, and panic.

## Documentation Map

| Guide | Contents |
|-------|----------|
| [Architecture](./docs/en/architecture.md) | Dataflow diagram, fullscreen/inline modes, lazy transcript viewport, activity coalescing, truncation, diff renderer, markdown tables, border activity, and 4-tier footer. |
| [Extending](./docs/en/extending.md) | Secondary-host seams, `RunOptions` builder reference, `ToolRenderer` example, `TranscriptItemRenderer`, declarative extension UI, `InputPrefixSpec`, clipboard/history/preferences stores, and `WelcomeSpec`. |
| [Interactions](./docs/en/interactions.md) | Input ergonomics, `Ctrl+C` ladder, `PasteBurst`, queued/steer input, `Approval` and `AskUser` prompts, floating inspectors, multi-tab navigation, default keybindings, and local slash commands. |
| [Terminal Protocols](./docs/en/terminal-protocols.md) | `CapabilityProfile`, `ColorDepth`/`NO_COLOR`, OSC 11 + DA1 probe, Kitty CSI u, DEC 2026, signal restoration, OSC 52/133/8/7501, inline images, and compatibility matrix. |

## Development & Testing

```sh
# Unit and integration tests (includes insta snapshots)
cargo test -p loom-tui

# Review/update insta snapshot changes interactively
cargo insta review

# Format and lint
cargo fmt --all -- --check
cargo clippy -p loom-tui --all-targets -- -D warnings

# Repository gates
python tools/check_file_size.py
python tools/check_boundaries.py

# Optional tmux inline-mode smoke test (skips cleanly with exit 0 if tmux is absent)
python tools/tui_mux_smoke.py
```

Snapshot baselines live under `crates/loom-tui/tests/snapshots/` (markdown, footer metrics, modals, pickers, Vim footer, and narrow frames).

`tools/check_boundaries.py` enforces that `loom-tui` keeps zero dependency edges to `loom-core` or `loom-coding-agent` and contains no coding-agent defaults or hardcoded tool names.
