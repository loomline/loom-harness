[中文](./../zh/interactions.md) | [Back to README](../../README.md)

# Interactions & Keybindings

## Input Ergonomics

### `Ctrl+C` 4-Tier Escalation Ladder

`Action::ClearOrQuit` (`handle_ctrl_c_at`) resolves unambiguously from innermost to outermost state:

1. **Active transcript selection**: copies the selected text (emitting `Effect::CopySelection`), clears the selection, and disarms quit.
2. **Non-empty composer or attachments**: clears composer text and pending attachments, resets palettes/file search, and disarms quit.
3. **Active running turn**: emits `Effect::Cancel` (`cancelling turn...`) and disarms quit.
4. **Idle & empty**: first press arms quit for `QUIT_ARM_TIMEOUT` (`2s`) with a footer hint; a second press within 2 seconds exits (`Effect::Quit`).

### Reverse History Search (`Ctrl+R`)

Press `Ctrl+R` in the composer to open `HistorySearchState`. The footer becomes `reverse-i-search: <query>  [selected/total]  <preview>`:

- Type characters to filter history case-insensitively (newest first).
- Press `Ctrl+R` or `Up` for older matches, `Down` for newer matches.
- Press `Enter` to load the selected entry into the composer.
- Press `Esc` or `Ctrl+C` to cancel and restore the exact saved draft atoms and cursor position.

### Unbracketed `PasteBurst` Detection

For terminals that drop bracketed-paste markers (`\x1b[200~` / `\x1b[201~`), `PasteBurst` buffers plain characters arriving faster than `PASTE_BURST_CHAR_INTERVAL` (`15ms`):

- Single-key `Enter` or `Tab` on an empty buffer passes through immediately with zero latency.
- Fast human typing below `PASTE_BURST_MIN_CHARS` (`3` printable chars), such as `ok<Enter>`, replays as normal keystrokes and submits.
- Once 3+ rapid characters arrive, a trailing `Enter` is held briefly (`trailing_enter`): if more burst characters follow within `15ms`, it converts into a literal `\n` (multi-line paste); if `PASTE_BURST_FLUSH_TIMEOUT` (`30ms`) elapses with no further input, the burst flushes as paste followed by `Enter` submit.

### Attachments, Drag-Drop & Clipboard Image Paste

- **Drag-drop file paths**: pasted paths referencing readable files attach as chips above the composer.
- **`Ctrl+V`**: calls the configured `ClipboardProvider::read_image()` and attaches PNG payloads as chips (up to `MAX_ATTACHMENT_BYTES`).
- **Per-chip removal**: press `Alt+Backspace` (`Action::RemoveLastAttachment`) to pop the last pending attachment chip.

### Vim Mode, External Editor & `?` Help

- **`Alt+V` or `/vim [on|off]`**: toggles modal Vim editing (`Normal`, `Insert`, `Visual`) in the composer. Motions and operators are built into `src/vim/`; the active mode label appears in the footer (`FooterTier::High`).
- **`Ctrl+G`**: suspends raw mode, opens the composer contents in `$VISUAL` or `$EDITOR`, reloads the edited buffer on exit, and re-enters the active terminal mode.
- **`?` (on empty composer), `Ctrl+?`, `Ctrl+/`, or `F1`**: opens the categorized keybinding and slash-command help overlay.

## Queued & Steer Input

While a turn is running:

- **`Enter`** submits with steer behavior.
- **`Alt+Enter`** (`Action::FollowUp`) queues a follow-up prompt.
- A live queue preview renders directly above the composer (`queued_inputs_lines`): up to `MAX_VISIBLE_ITEMS = 3` items (`↳ [steer]` / `↳ [follow-up]`) with `+N more` overflow; collapses to a single compact row on short viewports (`< 14` rows).
- **`Alt+Up` or `/dequeue`** calls `session/dequeue_input` to pop the last queued prompt back into the composer without discarding any newer draft already typed (prepending the restored text if the composer is non-empty).

## Blocking Prompts

### `Approval` Dialog

- **1-second typing idle guard (`APPROVAL_IDLE_GUARD = 1s`)**: if the user typed within the last second when an approval opens, `Enter`, `y`, and `a` are temporarily ignored so accidental keystrokes never approve an action. `n` and `Esc` deny immediately.
- **Selectable `GrantScope`**: when advertised by the host (`approval_recorder`), the dialog renders selectable grant scopes (`Once`, `Session`, `RuleAmendment`, `Persistent`, `Deny`) filtered by host capability.
- **Child approvals**: approvals bubbled from a child session (`is_child_approval`) hide `Always allow` / `Session` / persistent scopes so child grants cannot widen parent policy. Extra hotkeys:
  - `p`: toggle the child session's read-only `SidePanel`.
  - `m`: minimize the dialog back to the agent badge (`! N approvals`) without denying.
- **Risk border tinting**: permission modes with `PermissionModeRisk::High` (such as YOLO/unrestricted modes) tint the composer border `theme.error` with `! <label> · high risk`; `Medium` tints `theme.warning`. High-risk mode switches require confirmation in the picker.

### `AskUser` Dialog & Wizard

- **Hotkeys `[1]`–`[9]`**: select option 1–9 immediately in single-select mode, or toggle its checkbox in `multi_select` mode (`Space` toggles the highlighted row).
- **`"Other"` row**: follows the option rows and switches focus into the multiline free-text composer (`Alt+Enter` inserts newlines; arrow up from top returns to options).
- **Multi-question wizard**: `AskUserWizard` steps through `InteractionKind::UserInput::questions` with a final **Review** step submitting structured `{ "answers": [...] }` JSON.
- **Draft preservation**: if an `AskUser` modal is cancelled or interrupted while text is typed, `preserve_ask_user_draft` saves the text under the interaction id and restores it to the main composer (when empty) with status hint `ask-user draft preserved`.

## Fullscreen Floating Overlays & Inspectors

All read-only inspectors render as floating modals with scrollable content and `Esc` close:

- **`Info`**: generic scrollable key/value or markdown output (help, status, keymap, extension list).
- **`Artifacts`**: lists named artifacts (`artifact/list`) or truncated tool output blobs. Supports syntax-highlighted/markdown previews (`ARTIFACT_PREVIEW_BYTES = 32 KiB` per read), `m` to load the next page, `r` to refresh, `y` to copy preview content, and `PageUp`/`PageDown` scrolling.
- **`Board`**: shared message board (`board/list`, `board/read`) with modes for `Posts` (with `"--- New ---"` unread divider and Markdown rendering), `Adjacency` edges, `PickBoard`, `/` search, `s` sender filter, `@` mention filter, and `p` compose/reply.
- **`Agents | Tasks` Inspector (`Alt+K` / `/tasks`)**: tabbed modal covering tracked subsessions (`SubsessionListItem`: state, phase, model, duration, tokens, pending approvals) and background tasks (with output tail scrolling).
- **`AgentStrip` (`F9`)**: unified bottom vertical selector (max `AGENT_STRIP_MAX_VISIBLE_ROWS = 3` visible rows) showing `main` plus tracked subsessions and child sessions with pending approvals; supports keyboard focus and mouse clicks.
- **`SidePanel` (`Alt+O` / `Alt+Shift+O`)**: read-only live child-session transcript beside the main transcript (`SUBAGENT_HISTORY_LIMIT = 200`); `Alt+Shift+O` promotes it into its own tab.
- **Diagnostics (`/diagnostics` / `/warnings`)**: groups deduplicated diagnostics under `MCP`, `Extension`, `Resource`, `Model`, and `Runtime` with severity badges, counts, details, and remediation hints. Failed turns and tool errors also render structured error cards with `ErrorKind` badges (`auth`, `rate_limit`, `context_overflow`, etc.), `http_status`, and remediation hints.
- **Theme Picker (`/theme`)**: live-previews server-advertised themes (or built-in `dark`/`light`) as selection moves; `Esc` reverts to the original theme, `Enter` confirms and marks preferences dirty.
- **Model Picker (`/model`)**: filters models and displays pricing (`input/output per million`) and capability summaries.
- **`TreePicker`**: session entry tree with branch-only indentation (depth increments only when a parent has multiple visible children), filter modes (`default` skipping internal plumbing, `user`, `all`), `/` search, expand/collapse, and leaf switching/forking.
- **`SessionPicker` (`/resume`)**: orders entries into parent/child threads via `relationship.parent_session_id`. Shortcuts: `Enter` open, `Alt+Enter` open in new tab, `n`/`Ctrl+N` new, `r`/`Ctrl+R` rename, `d`/`Ctrl+D` delete (with confirmation), `Esc` close.

## Multi-Tab & Navigation

- **Tab bar**: shown whenever more than one tab exists (or `show_single` is set). Tabs display `<label> @ <connection>` with status badges: `!` (approval needed, warning), `✗` (error), `⟳` (reconnecting), spinner (running), `*` (unread output).
- **Tab switching**: `Alt+1`–`Alt+9`, `Alt+Left`/`Alt+Right`, or left-click directly on a tab label.
- **Tab lifecycle**: `Ctrl+N` opens a new tab on the active connection; `Alt+W` closes the active tab.
- **Dirty close guard**: `AppState::needs_close_confirm()` prompts before closing when a turn or compaction is running, the composer has unsent text, attachments are pending, or approvals are waiting.
- **Semantic jumps (select mode / pager)**: `[` previous user prompt, `]` next user prompt, `{` previous error cell, `}` next error cell, `g`/`G` top/bottom.
- **Wheel acceleration**: rapid same-direction wheel events within `WHEEL_ACCEL_WINDOW` (`120ms`) accelerate scroll steps from `WHEEL_SCROLL_ROWS = 3` up to `WHEEL_SCROLL_MAX_ROWS = 12` rows per tick, targeting whichever pane (main transcript or side panel) is under the pointer.

## Default Keybindings

All bindings below are verified against `src/keymap.rs` (`default_bindings()`). Resolution precedence is `Modal > Palette > Search > Vim > Composer > Transcript > Global`.

| Context | Key | Action | Description |
|---------|-----|--------|-------------|
| Global | `Esc` | `Cancel` | Cancel active turn or close dialog |
| Global | `Ctrl+C` | `ClearOrQuit` | 4-tier escalation (copy / clear / cancel / quit) |
| Global | `Ctrl+D` | `Quit` | Quit immediately |
| Global | `Ctrl+O` | `ToggleTools` | Toggle expanded tool output globally |
| Global | `Alt+E` | `ToggleFocusedCell` | Toggle focused or latest collapsible block |
| Global | `Alt+I` | `InspectToolArtifact` | Inspect truncated tool output artifact |
| Global | `Ctrl+T` | `ToggleThinking` | Toggle thinking blocks |
| Global | `Alt+T` | `OpenTranscriptPager` | Open alt-screen full transcript pager |
| Global | `Ctrl+Z` | `Suspend` | Undo input; suspend with `SIGTSTP` when empty |
| Global | `Ctrl+?`, `Ctrl+/`, `F1` | `Help` | Show help (`?` when composer is empty) |
| Global | `Alt+O` | `ToggleChildPanel` | Toggle read-only child-session side panel |
| Global | `Alt+Shift+O` | `PromoteSidePanel` | Promote side panel to its own tab |
| Global | `Alt+A` | `JumpPendingApproval` | Jump to pending child approval |
| Global | `Alt+K` | `OpenTasks` | Open Agents/Tasks inspector |
| Global | `F9` | `ToggleAgentStrip` | Focus bottom agent strip |
| Global | `Ctrl+F` | `FindInTranscript` | Search transcript |
| Global | `Ctrl+N` | `NewTab` | Open new tab on active connection |
| Global | `Alt+W` | `CloseTab` | Close active tab (with dirty guard) |
| Global | `Alt+Left` / `Alt+Right` | `PreviousTab` / `NextTab` | Switch adjacent tab |
| Global | `Alt+1`–`Alt+9` | `SelectTab(0..8)` | Jump to tab 1–9 |
| Composer | `Enter` | `Submit` | Submit prompt (steer when running) |
| Composer | `Alt+Enter` | `FollowUp` | Queue follow-up when running |
| Composer | `Shift+Enter`, `Ctrl+J` | `Newline` | Insert newline |
| Composer | `Up` / `Down` | `HistoryPrev` / `HistoryNext` | History navigation when empty; cursor move otherwise |
| Composer | `Alt+Up` | `DequeueLastInput` | Restore last queued prompt into composer |
| Composer | `Ctrl+R` | `HistorySearch` | Incremental reverse history search |
| Composer | `Alt+Backspace` | `RemoveLastAttachment` | Remove last attachment chip |
| Composer | `Ctrl+V` | `PasteClipboardImage` | Paste clipboard image as attachment |
| Composer | `Tab` | `Complete` | Complete slash command / mention / file |
| Composer | `Alt+V` | `ToggleVim` | Toggle Vim modal editing |
| Composer | `Ctrl+G` | `OpenExternalEditor` | Edit composer in `$VISUAL`/`$EDITOR` |
| Composer | `Ctrl+K`, `Ctrl+U`, `Ctrl+W`, `Ctrl+Y` | Built-in editing | Kill to EOL, kill to BOL, kill word, yank (when unshadowed) |
| Transcript | `PageUp` / `PageDown` | `ScrollUp` / `ScrollDown` | Scroll transcript (loads older history in inline mode) |
| Transcript | `Home` / `End` | `ScrollTop` / `ScrollBottom` | Transcript top/bottom when input is empty |
| Transcript | `F2` | `EnterSelectMode` | Enter keyboard select mode (fullscreen) |
| Transcript | `F4` | `CopySelection` | Copy active selection (fullscreen) |
| Palette | `Up` / `Down` | `PalettePrev` / `PaletteNext` | Move palette selection |
| Palette | `Tab`, `Enter`, `Ctrl+Enter` | `PaletteAccept` | Accept selected command |
| Palette | `Esc` | `PaletteDismiss` | Dismiss palette |
| Search | `Enter`, `Down` | `FindNext` | Jump to next match |
| Search | `Shift+Enter`, `BackTab`, `Up` | `FindPrevious` | Jump to previous match |
| Modal | `Esc`, `Ctrl+C` | `ModalCancel` | Cancel / close modal |
| Modal | `Enter` | `ModalConfirm` | Confirm selection |
| Modal | `Alt+Enter` | `ModalNewline` | Insert newline in modal editor |
| Modal | `Up` / `Down` | `ModalUp` / `ModalDown` | Move selection / scroll |
| Modal | `Left` / `Right`, `BackTab` / `Tab` | `ModalPrev` / `ModalNext` | Switch focus / tab / step |
| Modal | `PageUp` / `PageDown`, `Home` / `End` | `ModalPageUp` / `ModalPageDown`, `ModalTop` / `ModalBottom` | Page or jump inside modal |

Advisory extension keybinding hints advertised via `command/list` live in a secondary map and can never override user bindings, defaults, explicit unbind tombstones, or navigation keys.

## Local Slash Commands

Local commands (`builtin_commands()` in `src/slash.rs`) are terminal UI controls only. Domain commands arrive from the server via `command/list` and merge via `merge_commands` (server descriptors replace local entries only when `overrides_local` is set; the first visible `PickSession` command automatically gains the `/resume` alias if unused).

| Command | Aliases | Description |
|---------|---------|-------------|
| `/display` | — | Show or switch terminal display mode (`fullscreen`/`inline`) or inline reflow (`reflow off\|nonmux\|always`). |
| `/transcript` | — | Open the expanded full transcript viewer (`Alt+T`). |
| `/keymap` | — | Show effective resolved keybindings. |
| `/vim` | — | Toggle Vim modal editing or set `on`/`off`. |
| `/verbose` | — | Toggle compact/verbose view (thinking & tools together). |
| `/reveal` | — | Set streaming reveal mode (`smooth` \| `instant`). |
| `/diff` | — | Set diff layout mode (`auto` \| `unified` \| `split`). |
| `/theme` | — | Open the live-preview theme picker. |
| `/dequeue` | — | Restore the last queued prompt into the composer (`Alt+Up`). |
| `/tasks` | — | Inspect background tasks (`Agents \| Tasks` modal). |
| `/diagnostics` | `/warnings` | Inspect MCP, extension, resource, model, and runtime diagnostics. |
| `/help` | — | Show keybindings and slash-command help. |
| `/quit` | — | Exit the application. |
