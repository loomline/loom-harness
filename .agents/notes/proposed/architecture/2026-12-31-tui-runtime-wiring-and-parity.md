# Agent Note: TUI Runtime Wiring and End-to-End Parity

Status: proposed

## Problem

Commits `8f13f11a..45b2010c` hardened `loom-tui` and shipped the core building
blocks for parity with `pi` and `codex` without forking upstream `ratatui` or
`crossterm`:

- Terminal engine: Unix `StdinBuffer` and single-batch startup probing
  ([stdin_buffer.rs](../../../../crates/loom-tui/src/term/stdin_buffer.rs),
  [probe.rs](../../../../crates/loom-tui/src/term/probe.rs)), row-level inline
  diffing and multi-terminal `ScrollbackStrategy`
  ([inline.rs](../../../../crates/loom-tui/src/term/inline.rs)), side-table
  OSC 8 hyperlinks ([hyperlinks.rs](../../../../crates/loom-tui/src/term/hyperlinks.rs)),
  Kitty LRU/reuse/tmux `U=1` virtual placements and Sixel encoding
  ([image.rs](../../../../crates/loom-tui/src/term/image.rs),
  [sixel.rs](../../../../crates/loom-tui/src/term/sixel.rs)).
- Rendering and UI: pure-Rust LaTeX math, built-in Mermaid transform,
  proportional wrapped tables, streaming holdback
  ([math.rs](../../../../crates/loom-tui/src/markdown/math.rs),
  [mermaid.rs](../../../../crates/loom-tui/src/markdown/mermaid.rs),
  [blocks.rs](../../../../crates/loom-tui/src/markdown/blocks.rs)), bounded tool
  output and media cache
  ([live_output.rs](../../../../crates/loom-tui/src/transcript/live_output.rs),
  [media.rs](../../../../crates/loom-tui/src/transcript/media.rs)), OKLab
  `system` theme synthesis and `ThemePair`
  ([theme_system.rs](../../../../crates/loom-tui/src/theme_system.rs)),
  `/settings` modal
  ([settings_modal.rs](../../../../crates/loom-tui/src/app/settings_modal.rs)),
  and extended tree/picker helpers
  ([tree.rs](../../../../crates/loom-tui/src/app/tree.rs),
  [picker_fuzzy.rs](../../../../crates/loom-tui/src/app/picker_fuzzy.rs)).
- Protocol: capability-gated `session/set_label`, filtered `session/list`, and
  optional `save_as_default` flags on `session/set_model` and
  `session/set_thinking`.

Remediation Round 1 already landed the foundational safety and data-model fixes:
`AppState` preference backing fields and `preferences.rs` roundtrip, separated
`entry_label:` key prefix with `SessionTreeNode.user_label` and
`"session_metadata"` plumbing filtering, fail-closed `save_as_default`, LaTeX
depth and byte caps, pre-decode Base64 caps, Mermaid sequence message caps, and
`tool_images` preservation during `Transcript::prepend_messages`.

Six end-to-end runtime seams remain unwired, leaving several shipped modules
inactive during live TUI sessions:

1. **Runtime theme synthesis, startup ordering, and live Mermaid pipeline**:
   `preferences_store` is not yet loaded before `probe_terminal_startup`,
   `"system"` is absent from `effective_theme_list` and
   `resolve_effective_theme`, `RawTermEvent::PaletteColor` is ignored in
   [shell_loop/mod.rs](../../../../crates/loom-tui/src/run/shell_loop/mod.rs),
   `ColorSchemeChanged` does not re-query OSC 10/11/4 or resolve
   `ThemePairInfo`, changing `mermaid_mode` does not clone the existing
   `MarkdownTransformPipeline`, and `build_state_from_opened` does not copy
   session-local preferences to new tabs.
2. **Side-table OSC 8 hyperlinks and click-to-open**:
   `HyperlinkOverlay`, `render_buffer_with_hyperlinks`, `open_external_url`, and
   `AppState::take_stationary_click` exist, but link spans are not propagated
   through markdown rendering and transcript caching, `scene.overlays` are not
   clipped out of `HyperlinkOverlay`, `TerminalSession::draw_state` does not use
   a single unified fullscreen diff path when `osc8_hyperlinks` is active, and
   `run/shell_loop/mod.rs` does not disambiguate clicks or invoke
   `open_external_url`.
3. **Live inline tool images and lazy `artifact/read` fetching**:
   `Transcript::tool_images`, `TranscriptImageCache`, `KittyImageCache`, and
   `encode_sixel` exist, but `ToolImageSource::Artifact` does not yet retain
   the full `ArtifactRef`, tool and `CellKind::ActivityGroup` rendering do not
   size placeholders from decoded image rows, the runner does not paginate
   `methods::ARTIFACT_READ` on a bounded concurrent worker pool fenced by
   `(tab_id, session_id, connection_gen)`, and `draw_state` does not purge
   dynamic Kitty IDs on mode/pager/suspend/tab transitions.
4. **Interactive tree extras and `save_as_default` persistence seam**:
   `Modal::TreePicker` still uses the legacy view/key path instead of owned
   `h_offset` and `editing_label` state with paste routing and in-place
   `RpcOutcome::EntryLabelSet` updates; `ModelPicker` / `ThinkingPicker` do not
   yet emit `save_as_default`; and `ServerConfig` has no optional
   `DefaultPreferenceStore` hook covering both `ControlFacet` and the mid-turn
   `model_switch_handle()` path.
5. **Unified `TerminalFamily` and inline strategy wiring**:
   `capability::TerminalFamily` (private) and `inline::TerminalFamily` are
   duplicated, and `TerminalSession` does not automatically apply
   `scrollback_strategy_for_family` or `reflow_row_cap_for_family` from the
   detected `CapabilityProfile`.
6. **Optional pointer-motion hover for scrollbar and OSC 22**:
   Mouse capture does not emit explicit CSI sequences gated on local
   non-multiplexed terminals, `MouseAction::Moved` is not routed without
   flushing `paste_burst`, and OSC 22 pointer resets are not backed by static
   atomics for exit, suspend, and panic hooks.

## Proposal

Complete the end-to-end runtime wiring across six focused, independently
testable slices while preserving `AGENTS.md` harness boundaries.

### Layer Placement

- **`loom-tui` (generic terminal frontend)**: owns slices 1, 2, 3, 5, 6, and
  the UI half of slice 4 (zero `loom-core` or `loom-coding-agent` coupling).
- **`loom-session` + `loom-protocol` + `loom-app-server` (generic host/storage)**:
  owns the `ServerCapabilities` advertisement and optional, replaceable
  `DefaultPreferenceStore` hook on `ServerConfig` covering both
  `ControlFacet` and the mid-turn `model_switch_handle()` path (defaulting to
  fail-closed when absent so secondary hosts opt in explicitly, and keeping
  narrowed child sessions strictly opt-out via
  `runtime.shared.is_narrowed_child()`).
- **`loom-coding-agent` (reference host, optional follow-up)**: binds its
  settings file into the `DefaultPreferenceStore` hook and theme file watcher
  (`ThemesChanged`) without leaking host paths into harness crates.

### Slice Order and File-Size Budget

Execution order:

`(Slice 1 || Slice 5) -> (Slice 2, Slice 3, Slice 4) -> Slice 6`

Slices 1 and 5 have disjoint files and establish preference state and unified
terminal family capabilities. Slices 2, 3, and 4 build on those contracts in
parallel or sequentially. Slice 6 depends on Slice 2's clipped
`HyperlinkOverlay` and finalized mouse/draw paths.

To keep every `.rs` file at or below 1000 non-comment, non-blank lines, split
new runtime logic into dedicated helper submodules:

- `crates/loom-tui/src/term/draw_images.rs` (Kitty/Sixel placement diffing,
  occlusion erasure, and dynamic ID purging)
- `crates/loom-tui/src/run/shell_loop/hover.rs` (CSI hover gating, motion
  routing, and OSC 22 atomic tracking/reset)
- `crates/loom-tui/src/run/shell_loop/artifacts.rs` (bounded concurrent
  `artifact/read` worker pool and `(tab_id, session_id, connection_gen)`
  fencing)
- `crates/loom-tui/src/app/dispatch_modal.rs` (`Modal::TreePicker` owned
  `h_offset`/`editing_label` handling, paste routing, and in-place label
  updates)

In addition, five existing files touched by these slices are already near the
1000-line ratchet (non-comment, non-blank counts from
`tools/check_file_size.py --report`):

- `crates/loom-tui/src/app/settings_modal.rs` (986 lines: 610 production, 376
  tests): extract inline `#[cfg(test)] mod tests` to `settings_modal_tests.rs`
  before any follow-up editing change (Slice 1 keeps `ThemePairInfo` read-only).
- `crates/loom-tui/src/app/tree.rs` (934 lines: 682 production, 252 tests):
  extract inline `#[cfg(test)] mod tests` to `tree_tests.rs` before adding
  owned `h_offset`/`editing_label` helpers.
- `crates/loom-tui/src/term/capability.rs` (923 lines: 553 production, 370
  tests): extract inline `#[cfg(test)] mod tests` to `capability_tests.rs`
  when exporting `TerminalFamily` and populating `profile.family`.
- `crates/loom-tui/src/run/shell.rs` (913 lines: 913 production, 0 tests):
  extract startup probe / preference bootstrap helpers into a companion module
  (for example `crates/loom-tui/src/run/shell_startup.rs`) when loading
  `preferences_store` before `probe_terminal_startup`.
- `crates/loom-tui/src/run/shell_loop/dispatch.rs` (908 lines: 766 production,
  142 tests): extract inline `#[cfg(test)] mod tests` to
  `dispatch_tests.rs` (or move outcome/preference helpers into a companion
  module) before wiring `RpcOutcome::EntryLabelSet` and theme/pipeline updates.

### Slices

1. **AppState Preferences, `system` Theme Synthesis, & Live Mermaid (`loom-tui`)**:
   - Remediation already added the six `AppState` backing fields
     (`light_theme`, `dark_theme`, `mermaid_mode`, `show_inline_images`,
     `show_link_urls`, `tree_default_filter`) and wired their `preferences.rs`
     roundtrip.
   - Load `preferences_store` before `probe_terminal_startup` so initial
     `query_palette` decisions see persisted `ThemeMode::Auto` or `"system"`
     theme selection without a startup double-probe.
   - Add `"system"` to `effective_theme_list` and `resolve_effective_theme`,
     retain `TerminalPalette` on the runner, update it on
     `RawTermEvent::PaletteColor`, and re-query OSC 10/11/4 on live
     `ColorSchemeChanged` (and when switching to `/theme system` after startup)
     before resolving through `UiPreferences::theme_pair()` or
     `Theme::from_terminal_palette`.
   - Keep `SettingId::ThemePairInfo` read-only in `/settings` for Slice 1
     (displaying the active theme and resolved light/dark pair, already wired)
     because `SettingsItem.options` is `&'static [&'static str]` in
     [settings_modal.rs](../../../../crates/loom-tui/src/app/settings_modal.rs).
     Interactive editing of runtime theme pairs, if added in a follow-up,
     requires changing `SettingsItem.options` to owned strings (`Vec<String>`
     or `Cow<'static, str>`) and extracting `settings_modal.rs`'s inline tests
     to `settings_modal_tests.rs`.
   - Clone the existing `MarkdownTransformPipeline` when `mermaid_mode` changes
     so host-registered transforms survive instead of being replaced with a
     default pipeline, then invalidate cached assistant cells.
   - Copy session-local preferences (`mermaid_mode`, `show_inline_images`,
     `show_link_urls`, `tree_default_filter`, theme pair) into new tabs in
     `build_state_from_opened`.
2. **Side-Table OSC 8 Hyperlinks & Click-to-Open (`loom-tui`)**:
   - Propagate side-table link spans cleanly without embedding escape bytes in
     `ratatui::Buffer` cells across:
     `markdown/mod.rs` -> `blocks.rs` -> `MarkdownCache` ->
     `Cell::CachedLines` -> `TranscriptRow`, parameterized by
     `RenderOptions { show_link_urls, osc8_active }`.
   - Compose a per-frame `HyperlinkOverlay` in `view/scene.rs` and subtract/clip
     every rectangle in `scene.overlays` from `HyperlinkOverlay` so modals and
     popups never bleed OSC 8 runs visually or pass clicks through to obscured
     links.
   - Use a single unified fullscreen rendering path in
     `TerminalSession::draw_state` whenever `profile.osc8_hyperlinks` is true:
     render `Scene` into `Buffer`, diff each row against
     `(prev_buffer, prev_overlay)`, and emit coalesced OSC 8 runs plus cursor
     CUP and show/hide atomically inside the same `output.frame(...)`. Clear
     cached `(prev_buffer, prev_overlay)` on `set_mode`,
     `set_transcript_pager`, `reenter`, `resume_after_sigcont`, and `draw` so
     raw/mode-transition draws never diff against stale cells or hyperlink
     spans.
   - Enforce `open_external_url` to accept strictly `http://` and `https://`
     URLs only (no `file://` execution, fail-closed on any other scheme,
     control characters, or missing handler).
   - Commit to **`Ctrl+click`** (`KeyModifiers::CONTROL`, stationary,
     `click.count == 1`) as the sole in-TUI `open_external_url` gesture:
     update `pending_stationary_click` in
     [mouse.rs](../../../../crates/loom-tui/src/app/mouse.rs) (`mouse_left_up`)
     to require `KeyModifiers::CONTROL` and `click.count == 1` while keeping
     unmodified single/double/triple clicks strictly for selection, and update
     [selection_tests.rs](../../../../crates/loom-tui/src/app/selection_tests.rs)
     (`stationary_click_tracks_unmodified_transcript_release_only`). Native
     terminals (for example macOS `Cmd+click`) continue to handle emitted OSC 8
     hyperlinks directly without conflicting with TUI drag/word selection.
     Surface a flash notice on rejected/failed opens.
3. **Live Tool Inline Images & Lazy `artifact/read` (`loom-tui`)**:
   - **Scope split**:
     - Slice 3a ships local Kitty inline images (`a=p` reuse, `a=T` transmit,
       LRU eviction, overlay occlusion deletion).
     - Slice 3b adds Sixel (`InlineImageProtocol::Sixel`, DA1 `;4` parsing,
       cell-pixel scaling, dirty-row erasure) and `tmux U=1` (DCS passthrough
       plus capability plumbing) once local Kitty framing is verified.
   - Retain the full `ArtifactRef` in `ToolImageSource::Artifact` (preserving
     location, byte size, and optional sha256 metadata alongside the id).
   - Gate lazy fetches on `methods::ARTIFACT_READ` capability/method support.
     Paginate `artifact/read` across `next_offset` until EOF or a hard client
     byte cap matching `MAX_IMAGE_INPUT_BYTES`, feeding validated bytes into
     `insert_artifact_bytes`.
   - Execute artifact fetches on a bounded concurrent worker pool in
     `run/shell_loop/artifacts.rs`, fencing every completion by
     `(tab_id, session_id, connection_gen)` so stale responses are dropped and
     the `EffectScheduler` serial lane is never blocked by image I/O.
   - Size placeholder rows dynamically from `DecodedToolImage.rows` (preserving
     scroll anchor across async decode so viewport text does not jump) for both
     standalone tool cells and `CellKind::ActivityGroup`.
   - In `term/draw_images.rs`, composite text diff + deleted/evicted image IDs
     + moved/new placements + cursor inside one synchronized `output.frame(...)`,
     and purge all tracked dynamic Kitty IDs on `set_mode`,
     `set_transcript_pager`, `resume_after_sigcont`, and tab switch.
4. **Tree Extras, `SetEntryLabel`, and `save_as_default` (`loom-tui`, `loom-protocol`, `loom-app-server`)**:
   - Remediation already separated the `entry_label:` key prefix from session
     labels, added `SessionTreeNode.user_label`, filtered `"session_metadata"`
     plumbing entries from tree views, and made `save_as_default` fail-closed.
   - Store owned `h_offset` and `editing_label` fields directly on
     `Modal::TreePicker` (never borrowing `TreeUiExtras<'a>` across frames),
     route `Modal::handle_paste` into `editing_label`, and move dispatch into
     `app/dispatch_modal.rs`.
   - Handle `RpcOutcome::EntryLabelSet` by updating the tree model in place
     without resetting collapse state or horizontal pan.
   - Reuse the existing `Effect::CopySelection` for entry text copy (do not add
     a redundant `Effect::CopyText`).
   - Add `Ctrl+S` save-as-default support in `ModelPicker` / `ThinkingPicker`
     when advertised by `ServerCapabilities`, wired to
     `session_set_model_with_default` / `session_set_thinking_with_default`.
     Thread `save_default_supported: bool` (computed as
     `state.capabilities.<save_as_default_flag> && state.subsession.is_none()`)
     through `ModalRenderContext`
     ([scene.rs](../../../../crates/loom-tui/src/view/scene.rs) ->
     [modal.rs](../../../../crates/loom-tui/src/view/modal.rs) ->
     [pickers.rs](../../../../crates/loom-tui/src/view/pickers.rs)) into
     `model_picker_hints(save_default_supported)` and
     `thinking_picker_hints(save_default_supported)` instead of hardcoding
     `true`.
   - Place the optional `DefaultPreferenceStore` hook on `ServerConfig`,
     wiring it into both `ControlFacet` and the mid-turn
     `model_switch_handle()` path. In
     [model_and_mode.rs](../../../../crates/loom-app-server/src/handlers/control/model_and_mode.rs),
     use the existing harness seam `runtime.shared.is_narrowed_child()` to fail
     closed with `INVALID_PARAMS` before mutating the child session when
     `params.save_as_default` is true; `ChildCodingSessionBackend::is_narrowed_child()`
     already returns `true`, so both `loom-coding-agent` and any secondary
     host child backends are protected without leaking app-specific backend
     types into `loom-app-server`. Gate advertisement on a `ServerCapabilities`
     flag and define partial-failure semantics explicitly: if the session
     switch succeeds but persisting the default fails, keep the active session
     state unchanged and return a structured error/diagnostic indicating the
     default was not saved.
5. **Unified `TerminalFamily` & Inline Strategy (`loom-tui`)**:
   - Export `capability::TerminalFamily` with `#[default] Unknown` and attach
     `family: TerminalFamily` to `CapabilityProfile`, removing the duplicate
     enum in `term/inline.rs`.
   - Split family identity from protocol-capability application:
     - In `CapabilityProfile::detect_from`
       ([capability.rs](../../../../crates/loom-tui/src/term/capability.rs)):
       always populate `profile.family` from `detect_family(...)` (defaulting
       to `TerminalFamily::Unknown`) even when `multiplexer.is_some()` (still
       conservative under `ssh`), while keeping `profile.apply_family(family)`
       (protocol capability flags such as `synchronized_output` and
       `alternate_screen`) strictly gated on `multiplexer.is_none() && !ssh`.
     - In `TerminalSession::enter_with_profile`
       ([term/mod.rs](../../../../crates/loom-tui/src/term/mod.rs)):
       unconditionally wire
       `inline.set_scrollback_strategy(scrollback_strategy_for_family(profile.family, profile.multiplexer))`
       and
       `inline.set_reflow_row_cap(Some(reflow_row_cap_for_family(profile.family)))`
       so `ScrollbackStrategy::ScrollRegionUp` for Zellij
       ([inline.rs](../../../../crates/loom-tui/src/term/inline.rs)) remains
       reachable.
6. **Throttled Pointer Hover for Scrollbar & OSC 22 (`loom-tui`)**:
   - Decode SGR hover motion packets (`is_motion && code == 3`) into
     `MouseAction::Moved` in
     [stdin_buffer.rs](../../../../crates/loom-tui/src/term/stdin_buffer.rs)
     (`parse_sgr_mouse`) and map `CKind::Moved => Some(MouseAction::Moved)` in
     [input.rs](../../../../crates/loom-tui/src/input.rs)
     (`convert_mouse_kind`).
   - Parameterize `mouse_capture_bytes(enable, hover)` in
     [modes.rs](../../../../crates/loom-tui/src/term/modes.rs) to emit explicit
     CSI mouse capture sequences (`?1000h?1002h?1006h`, adding `?1003h` gated
     strictly on `profile.multiplexer.is_none() && !profile.ssh && profile.mouse_reporting`
     — never `crossterm::EnableMouseCapture`), and thread hover capture state
     consistently through `enable_input_modes`, `set_mode`,
     `set_transcript_pager`, `reenter`, and `resume_after_sigcont` in
     [term/mod.rs](../../../../crates/loom-tui/src/term/mod.rs) and
     [modes.rs](../../../../crates/loom-tui/src/term/modes.rs).
   - Route `MouseAction::Moved` in `run/shell_loop/hover.rs` without flushing
     `paste_burst` and without scheduling a redraw unless `scrollbar_hover`
     flips or the hovered hyperlink URL in the clipped `HyperlinkOverlay`
     changes.
   - Track active OSC 22 state with static atomics (`OSC22_ACTIVE`,
     `OSC22_GHOSTTY`) so exit, suspend, and panic hooks always emit the
     matching `encode_osc22_pointer(PointerShape::Default, ...)` reset.

## Alternatives considered

1. **Forking `ratatui` and `crossterm` (Codex model)**:
   Would simplify per-cell OSC 8 width tracking (`ForcedWidth`) and unified
   color-report handoff, but imposes permanent rebase maintenance across
   upstream releases. The side-table `HyperlinkOverlay` and Unix `StdinBuffer`
   already shipped in `loom-tui` achieve equivalent behavior on upstream crates.
2. **Running `artifact/read` through `EffectScheduler`'s serial lane**:
   Would reuse the existing queue directly, but a large paginated image read
   would head-of-line block interactive RPCs (`session/prompt`, cancel, picker
   queries). A bounded concurrent worker pool fenced by
   `(tab_id, session_id, connection_gen)` prevents head-of-line stalls and
   drops stale completions cleanly.
3. **Allowing `file://` URLs in `open_external_url`**:
   Would let links open local files, but lets untrusted model output launch
   arbitrary executables or local handlers via OS openers. Restricting strictly
   to `http://` and `https://` keeps click-to-open fail-closed.
4. **Eagerly decoding and fetching all image artifacts on snapshot load**:
   Avoids viewport-driven fetch coordination, but wastes bandwidth and memory on
   offscreen history. Viewport-driven lazy `artifact/read` bounded by
   `TranscriptImageCache` (16 MiB / 64 entries) keeps memory and RPC traffic
   proportional to visible cells.

## Acceptance criteria

- `preferences_store` loads before `probe_terminal_startup`, `"system"`
  resolves in `effective_theme_list` / `resolve_effective_theme`, live
  `ColorSchemeChanged` re-queries OSC 10/11/4 and updates `ThemePairInfo`
  (kept read-only in `/settings` for Slice 1), toggling `mermaid_mode`
  preserves host transforms in `MarkdownTransformPipeline`, and new tabs copy
  session-local preferences in `build_state_from_opened`.
- Fullscreen mode with `osc8_hyperlinks` uses one unified frame diff path over
  `(prev_buffer, prev_overlay)` (cleared on `set_mode`, `set_transcript_pager`,
  `reenter`, `resume_after_sigcont`, and `draw`), propagates link spans through
  markdown/cache/transcript cells, clips `scene.overlays` out of
  `HyperlinkOverlay`, and opens strictly `http://`/`https://` URLs only on
  stationary `Ctrl+click` (`KeyModifiers::CONTROL`, `click.count == 1`),
  keeping unmodified clicks strictly for selection and rejecting `file://` and
  all other schemes without spawning.
- Slice 3a renders local Kitty tool images (for standalone tools and
  `CellKind::ActivityGroup`) with full `ArtifactRef` retention, paginated
  `methods::ARTIFACT_READ` fetches on a bounded concurrent fenced worker pool,
  dynamic placeholder sizing preserving scroll anchor, and ID purging on
  `set_mode`, `set_transcript_pager`, `resume_after_sigcont`, and tab switch;
  Slice 3b adds Sixel and `tmux U=1` under their documented prerequisites.
- `Modal::TreePicker` owns `h_offset` and `editing_label`, routes paste into
  `editing_label`, updates labels in place on `RpcOutcome::EntryLabelSet`, and
  reuses `Effect::CopySelection`. `ModelPicker` / `ThinkingPicker` thread
  `save_default_supported = state.capabilities.<save_as_default_flag> && state.subsession.is_none()`
  through `ModalRenderContext` into `model_picker_hints` /
  `thinking_picker_hints`. `save_as_default` routes through `ServerConfig`'s
  optional `DefaultPreferenceStore` hook for both `ControlFacet` and mid-turn
  `model_switch_handle()`, fails closed with `INVALID_PARAMS` before mutating
  narrowed child sessions via `runtime.shared.is_narrowed_child()`, and reports
  partial failures explicitly.
- `capability::TerminalFamily` (`#[default] Unknown`) is the sole definition;
  `CapabilityProfile::detect_from` populates `profile.family` even when
  `multiplexer.is_some()` (staying conservative under `ssh`) while keeping
  `profile.apply_family(family)` gated on `multiplexer.is_none() && !ssh`, and
  `TerminalSession::enter_with_profile` unconditionally applies
  `scrollback_strategy_for_family(profile.family, profile.multiplexer)` and
  `reflow_row_cap_for_family(profile.family)`.
- SGR hover motion (`is_motion && code == 3`) decodes to `MouseAction::Moved`
  in `parse_sgr_mouse` and `convert_mouse_kind`; `mouse_capture_bytes(enable, hover)`
  gates `?1003h` on `profile.multiplexer.is_none() && !profile.ssh && profile.mouse_reporting`
  across `enable_input_modes`, `set_mode`, `set_transcript_pager`, `reenter`,
  and `resume_after_sigcont` without `crossterm::EnableMouseCapture`;
  `MouseAction::Moved` does not flush `paste_burst` unless hover state changes;
  and OSC 22 resets via `OSC22_ACTIVE` / `OSC22_GHOSTTY` on exit, suspend, and
  panic.
- Secondary-host usability is proven by harness-level tests in `loom-tui`,
  `loom-app-server`, and `loom-session` with zero dependency on
  `loom-coding-agent`, and all CI gates (`cargo fmt`, `cargo clippy`,
  `check_file_size.py`, `check_boundaries.py`, `verify_agent_notes.py`) pass.

## Risks

- **OSC 8 buffer diff synchronization and modal bleed**: Identical cell text
  with changed URLs can skip repainting, and unclipped overlays can leak clicks
  under modals. Mitigate by diffing `(prev_buffer, prev_overlay)` per row in
  the unified fullscreen path and clipping `scene.overlays` rectangles out of
  `HyperlinkOverlay`.
- **Image placement tearing or leaked Kitty IDs**: Rapid scrolling or mode
  transitions can leave orphaned Kitty placements. Mitigate by emitting deletes
  and placements inside one `DEC 2026` synchronized frame and purging tracked
  dynamic IDs on `set_mode`, `set_transcript_pager`, `resume_after_sigcont`,
  and tab switch.
- **Hover-motion redraw amplification and stuck pointer shapes**: Raw `?1003h`
  events can saturate CPU over SSH/tmux, and panics can leave a pointer cursor
  stuck. Mitigate by enabling `?1003h` only on local non-multiplexed terminals,
  ignoring motion events unless hover state flips without flushing
  `paste_burst`, and resetting OSC 22 using `OSC22_ACTIVE` / `OSC22_GHOSTTY`.
- **Partial failure on `save_as_default`**: Switching session model/thinking
  can succeed while writing host defaults fails. Mitigate by keeping the
  in-session switch applied, returning a structured error/diagnostic for the
  failed default write, and gating the feature behind `ServerCapabilities`
  with narrowed child sessions failing closed via
  `runtime.shared.is_narrowed_child()`.
