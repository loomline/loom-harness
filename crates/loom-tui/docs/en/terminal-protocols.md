[中文](./../zh/terminal-protocols.md) | [Back to README](../../README.md)

# Terminal Protocols & Compatibility

`loom-tui` detects terminal capabilities conservatively from environment variables and TTY state (`CapabilityProfile::detect_from`) so it never guesses unsupported escape sequences on unknown terminals, SSH links, or unconfirmed multiplexers.

## `CapabilityProfile` & Mode Auto-Selection

`CapabilityProfile::detect()` reads environment facts and `stdout.is_terminal()`. When `!is_tty`, `TERM` is empty/`dumb`, `SSH_CONNECTION`/`SSH_CLIENT`/`SSH_TTY` is set, or a multiplexer (`TMUX`, `ZELLIJ`/`ZELLIJ_SESSION_NAME`, `STY`, or `TERM=tmux*`/`screen*`) is detected without explicit passthrough confirmation, all advanced capability flags stay `false`.

`preferred_mode(profile, explicit)`:

1. If an explicit `TerminalMode` override is passed (via `RunOptions::with_terminal_mode` or saved `UiPreferences`), that mode wins.
2. Otherwise, if `profile.is_known_good_local()` (`is_tty && !ssh && multiplexer.is_none() && synchronized_output && alternate_screen`), auto-selects `TerminalMode::Fullscreen`.
3. Everything else (SSH, multiplexers, unknown/dumb/limited terminals, non-TTY) auto-selects `TerminalMode::Inline`.

## `ColorDepth` & `NO_COLOR`

`ColorDepth::detect_from_env` resolves independently of TTY/SSH/multiplexer gating in strict precedence order:

1. Non-empty `NO_COLOR` → `ColorDepth::None` (per `no-color.org`, an empty `NO_COLOR=""` does **not** disable color).
2. `COLORTERM` equal to `truecolor` or `24bit` (case-insensitive) → `ColorDepth::TrueColor`.
3. `TERM` containing `256color` → `ColorDepth::Ansi256`.
4. Otherwise → `ColorDepth::Ansi16`.

`Theme::adapt_for_color_depth(depth)` downgrades every palette style cleanly; under `ColorDepth::None`, all fg/bg/underline colors are stripped while bold/dim/italic/`REVERSED` modifiers remain so hierarchy and selection stay legible.

## Theme Resolution & OSC 11 + DA1 Sentinel Probe

When `ThemeMode::Auto` is active on a TTY, `resolve_theme` checks environment hints first and then runs `query_background_from_terminal(OSC11_PROBE_TIMEOUT)` (`100ms`):

1. Sends `\x1b]11;?\x07\x1b[c` (OSC 11 background query immediately followed by Primary Device Attributes DA1 as a sentinel).
2. `parse_osc11_probe_buffer` evaluates incoming chunks:
   - Decoded `rgb:RRRR/GGGG/BBBB` reply → `Osc11ProbeOutcome::Background(Dark | Light)`.
   - `contains_da1_response` matches `\x1b[?...c` → `Osc11ProbeOutcome::Done` immediately without waiting out the `100ms` timeout on terminals that ignore OSC 11.
   - Any other OSC terminator (`BEL` or `ST`) → `Osc11ProbeOutcome::Done`.
   - Incomplete chunk → `Osc11ProbeOutcome::Pending`.
3. Falls back to `Theme::dark()` when no background is detected.

## Keyboard Enhancement (Kitty CSI u)

When `profile.is_tty && !profile.ssh && profile.multiplexer.is_none() && profile.kitty_keyboard`, `TerminalSession` pushes:

```text
PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
```

This disambiguates chords such as `Shift+Enter`, `Ctrl+I` vs `Tab`, and `Alt`/`Ctrl` modified punctuation. `restore_terminal_io` pops the flags unconditionally on exit, suspend, or panic if they were enabled (`KEYBOARD_ENHANCEMENT_ENABLED`).

## Synchronized Output (DEC 2026) & Signal Restoration

- **Synchronized frames**: when `profile.synchronized_output` is true, `TerminalOutput::frame` brackets every frame with `SYNC_BEGIN` (`\x1b[?2026h`) and `SYNC_END` (`\x1b[?2026l`). An RAII `FrameGuard` writes `SYNC_END` even if drawing fails or panics, preventing terminals from freezing in synchronized-update mode.
- **Signal & panic restoration**:
  - `Drop for TerminalSession` calls `restore()` best-effort.
  - A chained panic hook installed once (`PANIC_HOOK`) checks `TERMINAL_ACTIVE` and invokes `restore_terminal_io(leave_alt)` before running the previous hook.
  - On Unix, `ShutdownSignals` awaits `SIGTERM` and `SIGHUP` inside the shell loop (`src/run/shell_loop/mod.rs`) so the event loop exits cleanly and drops `TerminalSession`.
  - `TerminalSession::suspend()` (`Ctrl+Z` on empty composer) restores the terminal before raising `SIGTSTP`, then re-enters raw mode and the active screen mode upon resume.
  - `restore_terminal_io` disables Kitty keyboard enhancement, focus reporting, mouse capture, bracketed paste, alternate screen (only in fullscreen/pager mode), raw mode, SGR colors, and shows the cursor.

## OSC 52 Clipboard

`TerminalOutput::copy_to_clipboard` emits write-only base64-encoded OSC 52 (`\x1b]52;c;<base64>\x07`) outside synchronized frames:

- Bounded to `MAX_CLIPBOARD_BYTES = 256 KiB`; never queries the terminal clipboard back.
- Returns deterministic `ControlOutcome` (`Emitted`, `Unsupported`, or `Rejected(TooLarge | Empty | InsideFrame | Inactive)`).
- Inside `tmux` without confirmed DCS passthrough, standard OSC 52 is still sent directly to tmux so `set-clipboard` can forward it; tmux silently ignores it if disabled.

## OSC 133 Prompt Zones

When `profile.osc133_prompt_zones` is true in `Inline` mode, `osc133_marker` wraps committed user prompt lines with semantic zone markers so terminals supporting shell integration can jump between prompts and select command output:

| Variant | Bytes | Meaning |
|---------|-------|---------|
| `Osc133Marker::PromptStart` | `\x1b]133;A\x07` | Start of prompt |
| `Osc133Marker::CommandStart` | `\x1b]133;B\x07` | Start of command input |
| `Osc133Marker::CommandExec` | `\x1b]133;C\x07` | Start of output / execution |

When `enabled` is false, `osc133_marker` returns empty bytes (`b""`).

## OSC 8 Hyperlinks

`format_osc8_hyperlink(url, label, enabled)` emits:

```text
\x1b]8;;<safe_url>\x07<safe_label>\x1b]8;;\x07
```

`url` is validated with `sanitize_hyperlink_url` (allowing only `http://`, `https://`, and local `file://` with empty or `localhost` authority, and rejecting control bytes, bidi controls, whitespace, ASCII quotes, and oversized URLs). Control characters are stripped from `label`. When `enabled` is false or `url` is rejected, `label` is returned plain.

OS link launching via `open_external_url` is stricter and permits only `http://` and `https://` URLs; all `file://` URLs are rejected with `InvalidInput`.

## OSC 7501 Program Status

When `profile.osc7501_status` is true, `TerminalSession::emit_program_status` sends ST-terminated `ESC ] 7501 ; state=<state> ESC \\` by default (or `state=<state>:app=<id>` when a host configures an identifier via `TerminalSession::set_program_app_id` / `encode_osc7501_with_app`, sanitized against `:`, `;`, whitespace, and control characters). On restore/suspend/drop it sends `ESC ] 7501 ; state=clear ESC \\`. Only state transitions are emitted. In inline mode, OSC 133 prompt zone markers are suppressed while OSC 7501 is active so `133;A` does not terminate program status:

| `ProgramStatus` | Payload | Trigger Condition |
|-----------------|---------|-------------------|
| `Blocked` | `state=blocked` | `is_waiting_for_input()`, pending interaction, or pending child approval |
| `Working` | `state=working` | `activity != Activity::Idle` or `running` |
| `Error` | `state=error` | Idle with `persistent_alert.is_some()` |
| `Done` | `state=done` | Idle without alert or pending input |
| `Clear` | `state=clear` | Session restore, suspend, or drop cleanup |

## Kitty & iTerm2 Inline Images

`src/term/image.rs` provides zero-I/O encoders gated by `profile.inline_images`:

- **Kitty** (`InlineImageProtocol::Kitty` — Kitty, Ghostty, WezTerm): chunks base64 PNG data at `4096` bytes using APC graphics sequences (`\x1b_Ga=T,f=100,i=1,c=<cols>,r=<rows>,q=2,m=<0|1>;<chunk>\x1b\\`). `q=2` suppresses OK replies. `encode_delete_image` emits `\x1b_Ga=d,d=I,i=1,q=2\x1b\\` to clear old placements.
- **iTerm2** (`InlineImageProtocol::Iterm2` — iTerm2): emits OSC 1337 inline image (`\x1b]1337;File=inline=1;preserveAspectRatio=1;width=<cols>;height=<rows>:<b64>\x07`). `encode_delete_image` returns `None` because iTerm2 lacks placement deletion.
- **Placement**: `format_image_placement` wraps the encoded image with cursor save (`\x1b7`), move (`\x1b[row;colH`), and restore (`\x1b8`).
- **Fallback**: `InlineImageProtocol::None` (SSH, multiplexers, unsupported terminals) returns `None`, so welcome logos fall back to RGB half-block spans (`logo_color`) or plain text (`logo_plain`). Inline images are only emitted in `Fullscreen` mode.

## Terminal, Multiplexer, SSH & Windows Compatibility Matrix

Values reflect `TerminalFamily::capabilities()` in `src/term/capability.rs` for local non-SSH, non-multiplexer TTY sessions:

| Terminal / Env | Auto Mode | DEC 2026 | OSC 52 | Notify | Kitty CSI u | OSC 133 | OSC 8 | OSC 7501 | Inline Images |
|----------------|-----------|----------|--------|--------|-------------|---------|-------|----------|---------------|
| iTerm2 | `Fullscreen` | Yes | Yes | OSC 777 / 9 / BEL | Yes | Yes | Yes | Yes | iTerm2 |
| Ghostty | `Fullscreen` | Yes | Yes | OSC 777 / 9 / BEL | Yes | Yes | Yes | Yes | Kitty |
| Kitty | `Fullscreen` | Yes | Yes | BEL | Yes | Yes | Yes | Yes | Kitty |
| WezTerm | `Fullscreen` | Yes | Yes | OSC 777 / BEL | Yes | Yes | Yes | Yes | Kitty |
| Foot | `Fullscreen` | Yes | Yes | BEL | Yes | Yes | Yes | Yes | None |
| Windows Terminal (`WT_SESSION`) | `Fullscreen` | Yes | Yes | OSC 9 / BEL | No | No | Yes | No | None |
| Alacritty | `Inline` | No | No | BEL | Yes | No | Yes | No | None |
| VS Code terminal | `Inline` | No | No | BEL | No | No | Yes | No | None |
| xterm | `Inline` | No | Yes | BEL | No | No | No | No | None |
| Apple Terminal | `Inline` | No | No | BEL | No | No | No | No | None |
| `tmux` / `screen` / `zellij` | `Inline` | No | tmux direct | No | No | No | No | No | None |
| SSH (`SSH_*` set) | `Inline` | No | No | No | No | No | No | No | None |
| `TERM=dumb` / non-TTY | `Inline` | No | No | No | No | No | No | No | None |

Notes:

- Explicit `RunOptions::with_terminal_mode(TerminalMode::Fullscreen)` or `/display fullscreen` still works on terminals whose auto-selected default is `Inline`.
- `Kitty` uses OSC 99 for notifications natively; `loom-tui` currently models OSC 777, OSC 9, and BEL.
- On Windows, `crossterm` routes mouse capture through the WinAPI console mode rather than ANSI escape sequences, and `suspend()` is a no-op outside Unix.
- Over `tmux`, `loom-tui` emits standard OSC 52 directly on copy even without confirmed DCS passthrough; all other outer-terminal sequences remain conservatively off until passthrough is explicitly confirmed.
