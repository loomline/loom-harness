[中文](./../zh/architecture.md) | [Back to README](../../README.md)

# Architecture

`loom-tui` separates protocol state, layout composition, and terminal I/O into three distinct layers:

1. **State (`app/`)**: `AppState` applies `loom-app-client` snapshots, live events, user input actions, and modal transitions, returning typed `Effect` values for async RPCs.
2. **Scene (`view/`)**: `compose(&AppState, area, &Theme)` produces a backend-neutral `Scene` with positioned regions, overlays, cursor coordinates, and transcript row metadata.
3. **Terminal (`term/`)**: `TerminalSession` renders the `Scene` either through `ratatui` differential buffers in `Fullscreen` mode or through `InlineRenderer` into native scrollback + a live region in `Inline` mode.

## Dataflow

```mermaid
flowchart LR
    Client["AppClient + EventStream"] -->|"Snapshot / SessionEvent"| State["AppState"]
    Input["Terminal Input (keys / mouse / paste)"] -->|"Action / KeyStroke"| State
    State -->|"Effect (RPC / clipboard / cancel)"| Client
    State -->|"compose()"| Scene["Scene (regions, overlays, cursor)"]
    Scene -->|"TerminalMode::Fullscreen"| Full["ratatui Buffer Diff + DEC 2026"]
    Scene -->|"TerminalMode::Inline"| Inline["InlineRenderer (scrollback + live region)"]
    Full -->|"TerminalOutput"| TTY["TTY stdout"]
    Inline -->|"TerminalOutput"| TTY
```

All terminal writes pass through `TerminalOutput`, which serializes synchronized frames (`SYNC_BEGIN` / `SYNC_END`) and out-of-frame control sequences (OSC 52, notifications, OSC 7501) so control bytes can never interleave inside a frame.

## Dual Rendering Modes

| Aspect | `TerminalMode::Fullscreen` | `TerminalMode::Inline` |
|--------|----------------------------|------------------------|
| Screen buffer | Alternate screen (`CSI ? 1049 h`) | Normal screen; native scrollback preserved |
| Rendering strategy | `ratatui` cell-diff frames wrapped in DEC 2026 | Finalized rows committed once with newlines; bounded live region repainted relative to a tracked home anchor |
| Mouse capture | Enabled when `profile.mouse_reporting` is true | Always disabled so terminal-native selection works |
| Transcript scrolling | App-owned viewport + wheel + `PageUp`/`PageDown` | Terminal-owned scrollback; `PageUp` loads older server history when needed |
| Inline reflow | Not applicable | Opt-in via `InlineReflowMode::{Off, NonMux, Always}` |
| Fullscreen transcript pager | Already in fullscreen | `Alt+T` or `/transcript` temporarily enters alternate screen (`set_transcript_pager`) with search, selection, and copy |

### `InlineReflowMode`

Because committed inline rows live in native terminal scrollback, changing terminal width normally leaves already-committed lines as originally wrapped. `InlineReflowMode` controls opt-in re-emission on width change:

- `Off` (default): never clear or re-emit committed scrollback.
- `NonMux`: clear (`\x1b[H\x1b[2J\x1b[3J`), reset commit watermarks, and re-emit all cells at the new width only when `profile.multiplexer.is_none()`.
- `Always`: reflow on every width change in inline mode.

Switch modes or reflow policy live with `/display fullscreen|inline` or `/display reflow off|nonmux|always`.

### Alt-Screen Transcript Pager (`Alt+T`)

While in `Inline` mode, pressing `Alt+T` (or running `/transcript`) calls `TerminalSession::set_transcript_pager(true)`. It clears the inline live region, enters the alternate screen, enables mouse capture if supported, and exposes fullscreen search (`Ctrl+F`), selection (`F2`), and semantic jumps (`[` / `]` / `{` / `}`). Closing (`Esc` / `q`) exits the alternate screen and resets the inline anchor without losing committed history.

## Transcript Cell Model & Lazy Viewport Rendering

`Transcript` stores ordered `Cell` entries (`User`, `Assistant`, `Tool`, `ActivityGroup`, `CompactionSummary`, `BranchSummary`, `CustomItem`, `SubsessionCard`, `Notice`, `Rendered`, `Error`). Each cell caches its rendered `Vec<Line<'static>>` keyed by `(width, theme, RenderOptions)` along with `last_known_height` and optional diff chrome metadata.

When a transcript has **64 or fewer cells** (`LAZY_RENDER_THRESHOLD = 64`), `prepare_eager_viewport` ensures all cells upfront. Above 64 cells, `prepare_lazy_viewport` switches to virtualized rendering:

- **Active window**: renders only visible rows plus `VIEWPORT_BUFFER_SCREENS = 2` viewport heights above and below.
- **`top_delta` anchor compensation**: when non-follow mode ensures an uncached cell strictly above the current viewport `start` and its true wrapped height differs from `last_known_height`, `self.top` shifts by `new_h - prev_h` so visible content does not jump. The layout converges in up to 3 passes plus a final guarantee loop for `[final_start, final_end)`.
- **Offscreen cache eviction**: once cached cells exceed `MAX_CACHED_CELLS = 128`, `evict_offscreen_caches` evicts finalized cells outside `[win_start, win_end)` furthest from the viewport center first.
- **Selection hydration**: copying across evicted cells calls `ensure_selection_cells` to re-render only the selected cell range without evicting visible cells.

## Activity Coalescing & Per-Block Disclosure

### `ActivityGroup` Coalescing

Hosts opt related tool calls into coalescing by returning a `ToolGroupHint` from `ToolRenderer::activity_group` (or setting `group_key` / `group_label` on a `UiRenderDescriptor`). No tool names are hardcoded in `loom-tui`.

- Adjacent tool calls sharing the same `ToolGroupHint::key` merge into a single `CellKind::ActivityGroup`.
- A standalone `CellKind::Tool` cell is promoted in place to preserve its `CellId` and cell index.
- If a finalized assistant cell containing only thinking/whitespace sits between two matching tool calls, `try_coalesce_tool` absorbs that thinking text into the group so the collapsed header stays contiguous.
- Collapsed groups show a live spinner/elapsed timer (after `100ms`), status glyph (`✓` / `✗`), and up to `MAX_COLLAPSED_GROUP_ITEMS = 3` compact summaries.
- **Inline commit boundary**: coalescing refuses to merge into or absorb any cell whose index is `< committed_cell_count`. Once a cell is committed to native scrollback in inline mode, it is immutable.

### Per-Block Disclosure

Each collapsible cell supports an independent override in `expanded_overrides` layered over the global `tools_expanded` setting:

- **Left-click** on a collapsible tool, activity group, summary, or custom item toggles that cell.
- **`Alt+E`** (`Action::ToggleFocusedCell`) toggles the focused cell in select mode, or the latest collapsible cell otherwise.
- **`Ctrl+O`** (`Action::ToggleTools`) toggles global expanded output for all tool cells.
- **`Ctrl+T`** (`Action::ToggleThinking`) toggles thinking blocks independently; `/verbose` toggles both thinking and tools together.

## Visual-Line Truncation & 16 KiB Pre-Truncation

Tool output helpers (`render_output_text` and `render_output_text_tail` in `src/tool.rs`) truncate by **visual wrapped lines**, not raw newline count:

- **`MAX_TOOL_LINE_BYTES = 16 * 1024` (16 KiB)**: before wrapping, `pretruncate_line` trims any single logical line longer than 16 KiB to head + ` … ` + tail on valid UTF-8 char boundaries. This prevents layout stalls on minified JSON or base64 blobs.
- **Collapsed vs expanded caps**: `GenericToolRenderer` collapses to `GENERIC_COLLAPSED_LINES = 4` visual lines; expanded output caps at `EXPANDED_LINE_CAP = 400` visual lines.
- **Tail mode**: `render_output_text_tail` keeps the last `collapsed_lines` visual lines for streaming outputs while still truncating errors from the head so the `error: ` prefix remains visible.
- **Bounded remaining-line count**: after the display limit is reached, up to `VISUAL_COUNT_LOGICAL_LIMIT = 2000` remaining logical lines are wrapped to report accurate visual-line counts; lines beyond that contribute 1 each.

## Enhanced Diff Renderer & Gutter-Free Copy

The diff module (`src/diff/{mod,unified,split,word}.rs`) supports both legacy plain output (`render_unified_diff`, `render_file_diff`) and enhanced rendering (`render_unified_diff_with_options`, `render_file_diff_with_options`).

- **Responsive layout (`DiffLayout`)**:
  - `Auto` (default): 50/50 split when `width >= SPLIT_AUTO_MIN_WIDTH` (`120` cols), unified otherwise.
  - `Split`: 50/50 split when `width >= SPLIT_FORCE_MIN_WIDTH` (`80` cols), unified otherwise.
  - `Unified`: always single-column.
  - `split::render_split_enhanced` also returns `None` (falling back to unified) if either column lacks room for its gutter plus 8 code columns.
- **Cap**: diffs stop at `MAX_DIFF_LINES = 2000` input lines with a dim `… diff truncated` notice.
- **Dual-state `syntect` highlighting**: `highlight_parsed_lines` keeps separate `old_hl` and `new_hl` `LineHighlighter` states reset at every hunk/header so an unterminated string or comment on a deleted line cannot corrupt syntax highlighting on following added lines.
- **Intra-line word diff**: equal-length contiguous `-`/`+` blocks up to `MAX_WORD_DIFF_BLOCK = 8` lines compute token-level LCS diffs (`MAX_WORD_DIFF_BYTES = 4096`, `MAX_WORD_DIFF_TOKENS = 512`, `MAX_LCS_CELLS = 16_384`). Common leading indentation stays unhighlighted.
- **Color-depth adaptation**: `diff_styles` emits RGB tint backgrounds in `TrueColor`/`Ansi256`, ANSI fg + `REVERSED` emphasis in `Ansi16`, and `DIM`/`REVERSED` monochrome styling in `ColorDepth::None`.
- **Gutter-free copy (`selection.rs`)**: when caching a tool cell, `detect_diff_chrome` records `LineChrome::Unified` or `LineChrome::Split` offsets (line-number gutters ending in ` │ ` and center split dividers). Copy extraction strips gutters and, for split diffs, keeps only the selected side when dragging within one column.

## Markdown, Narrow-Table Transposition & Thinking Markdown

`src/markdown/` renders `pulldown-cmark` events directly into styled, width-wrapped `ratatui::text::Line` values without intermediate HTML. Untrusted text is sanitized via `sanitize_text` before layout.

- **Incremental cache**: `MarkdownCache` avoids re-parsing finalized prefixes during token streaming. Host-registered `MarkdownTransform` hooks run before parsing (bounded by `MAX_MARKDOWN_TRANSFORM_BYTES`).
- **Narrow-table transposition**: in `markdown/blocks.rs`, tables with `cols >= 2` and `width < cols * MIN_COLUMN_WIDTH` (`MIN_COLUMN_WIDTH = 8`) transpose into stacked `Header: Value` record blocks separated by dim horizontal rules instead of crushing columns vertically.
- **Thinking Markdown**: collapsed thinking renders a single `▸ Thought (N chars): <snippet> · Ctrl+T` preview (or `Thinking…` while streaming). Expanded thinking renders full Markdown inside a `▸ ` / `  ` prefixed block patched with `theme.thinking`.

## Composer-Border Activity & 4-Tier Priority Footer

To prevent duplicating busy status on both the composer and footer, `composer_border_for_width` embeds active work inside the composer top border while `activity.is_busy()` and the composer is visible:

- **Left border title**: spinner + activity label + elapsed seconds + compact active work (`· 1 agent`), combined with any active input-prefix label or high-risk permission badge (`! <label> · high risk`). When space is tight, the risk/prefix badge takes priority.
- **Right border title**: `↑ N more` when composer lines scroll above the visible box.
- **Border tint**: `theme.accent` for active accented `InputPrefixSpec`, `theme.error` for `PermissionModeRisk::High`, `theme.warning` for `PermissionModeRisk::Medium`, and `theme.border` otherwise.

The single-row footer (`view/footer_priority.rs`) assigns every segment a `FooterTier` and drops lower tiers wholesale before truncating:

| Tier | Priority | Segments |
|------|----------|----------|
| `Critical` (0) | Highest | Select-mode hint, `! N approvals`, connection-lost/reconnect banner, persistent alert, status hint, pager/paused/read-only labels, `waiting for input`, `↓ new output`, fallback busy spinner when composer is hidden |
| `High` (1) | Second | Diagnostics badge (`⚠ N`), Vim mode label, footer `UiDescriptor` segments (model/permission/plan/thinking), `ctx <used>/<window> <percent>%` (warning `>= 70%`, error `>= 90%`) |
| `Normal` (2) | Third | `cache <percent>%`, `<N> tok/s`, idle background work (`N tasks · M agents`), `SessionInfo.metadata["footer"]`, `extension_states`, inline `PgUp: older history` |
| `Low` (3) | Lowest | Welcome `brand_label`, session id/name (when `show_session_id` is true), fullscreen scroll percentage (`↑ N%`) |

USD cost is intentionally excluded from the single-row footer and surfaced in server info/status views instead.
