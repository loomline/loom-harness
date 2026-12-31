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

Six end-to-end runtime seams remain unwired, leaving several shipped modules
inactive during live TUI sessions:

1. **Side-table OSC 8 hyperlinks and click-to-open**:
   `HyperlinkOverlay`, `render_buffer_with_hyperlinks`, `open_external_url`, and
   `AppState::take_stationary_click` exist, but markdown rendering, scene
   composition, `TerminalSession::draw_state`, and `run/shell_loop/mod.rs` do
   not populate or emit hyperlink overlays or open URLs on stationary click.
2. **Live inline tool images and lazy `artifact/read` fetching**:
   `Transcript::tool_images`, `TranscriptImageCache`, `KittyImageCache`, and
   `encode_sixel` exist, but tool rendering does not reserve image rows in
   visible frames, the runner does not drain `pending_artifact_fetches()` via
   `artifact/read`, and `draw_state` only composites the welcome logo rather
   than visible tool images with overlay occlusion cleanup.
3. **Runtime preference fields, `system` theme synthesis, and live theme pairs**:
   `UiPreferences` defines `light_theme`, `dark_theme`, `mermaid_mode`,
   `show_inline_images`, `show_link_urls`, and `tree_default_filter`, yet
   `AppState` lacks backing fields for those six settings. Startup probing
   passes `query_palette = false`, `RawTermEvent::PaletteColor` is ignored in
   [shell_loop/mod.rs](../../../../crates/loom-tui/src/run/shell_loop/mod.rs),
   `ColorSchemeChanged` only flips between built-in `Theme::dark()` and
   `Theme::light()`, and `BuiltinMermaidTransform` is not toggled live from
   `/settings`.
4. **Interactive tree extras and `save_as_default` persistence seam**:
   `Modal::TreePicker` still routes through the legacy `tree_picker_key` and
   `tree_picker_view` without wiring `TreeUiExtras` (horizontal pan, inline
   label edit, copy entry text) or `Effect::SetEntryLabel` / `Effect::CopyText`.
   `ModelPicker` / `ThinkingPicker` do not yet emit `save_as_default`, and
   `loom-app-server` accepts `save_as_default` as a no-op without an optional
   host persistence hook. Bookmark-label overlays also live only in
   `loom-app-server` rather than `loom-session::session_tree`.
5. **Unified `TerminalFamily` and inline strategy wiring**:
   `capability::TerminalFamily` (private) and `inline::TerminalFamily` are
   duplicated, so `TerminalSession` does not automatically apply
   `scrollback_strategy_for_family` or `reflow_row_cap_for_family` from the
   detected `CapabilityProfile`.
6. **Optional pointer-motion hover for scrollbar and OSC 22**:
   `input.rs` and `stdin_buffer.rs` drop hover motion events so scrollbar
   hover-reveal and OSC 22 link pointer changes (`PointerShape::Pointer`) only
   react to scroll/click rather than pointer hover.

## Proposal

Complete the end-to-end runtime wiring across six focused, independently
testable slices while preserving `AGENTS.md` harness boundaries.

### Layer Placement

- **`loom-tui` (generic terminal frontend)**: owns slices 1, 2, 3, 5, 6, and
  the UI half of slice 4 (zero `loom-core` or `loom-coding-agent` coupling).
- **`loom-session` + `loom-app-server` (generic host/storage)**: owns moving
  bookmark-label overlay into `loom-session::session_tree` and adding an
  optional, replaceable `DefaultModelStore` / `ControlFacet` callback for
  `save_as_default` (defaulting to a no-op so secondary hosts remain
  unaffected).
- **`loom-coding-agent` (reference host, optional follow-up)**: binds its
  settings file into the `ControlFacet` default-persistence hook and theme file
  watcher (`ThemesChanged`) without leaking host paths into harness crates.

### Slices

1. **AppState Preference Backing & Live Theme/Mermaid Engine (`loom-tui`)**:
   - Add backing fields on `AppState` for `light_theme`, `dark_theme`,
     `mermaid_mode`, `show_inline_images`, `show_link_urls`, and
     `tree_default_filter`; wire them in `preferences.rs` and
     `settings_modal.rs` so every `/settings` toggle takes effect live and
     persists cleanly.
   - Sync `AppState.mermaid_mode` into `Transcript`'s
     `MarkdownTransformPipeline::with_mermaid(mode)` and invalidate cached
     assistant cells on mode change.
   - Enable `query_palette = true` when `ThemeMode::Auto` or `"system"` theme
     is selected, retain `TerminalPalette` on the runner, update it on
     `RawTermEvent::PaletteColor`, and resolve `RawTermEvent::ColorSchemeChanged`
     through `UiPreferences::theme_pair()` (falling back to
     `Theme::from_terminal_palette` or built-in dark/light).
2. **Side-Table OSC 8 Hyperlinks & Click-to-Open (`loom-tui`)**:
   - Record visible hyperlink spans (`HyperlinkSpan`) alongside rendered
     transcript lines without embedding escape bytes in `ratatui::Buffer` cells.
   - Compose a per-frame `HyperlinkOverlay` in `view/scene.rs`, pass it to
     `TerminalSession::draw_state`, and emit coalesced OSC 8 runs inside the
     same synchronized frame when `profile.osc8_hyperlinks` is true (forcing a
     full buffer diff whenever the overlay changes).
   - In `run/shell_loop/mod.rs`, drain `state.take_stationary_click()`, hit-test
     the active `HyperlinkOverlay`, and invoke `open_external_url` (surfacing a
     flash notice on failure).
3. **Live Tool Inline Images & Lazy `artifact/read` (`loom-tui`)**:
   - When `state.show_inline_images` and a supported image protocol (`Kitty` or
     `Sixel`) are active, reserve tool image rows via
     `render_image_placeholder_rows` and emit visible `ImagePlacement` rects
     from `view/scene.rs` (omitting placements occluded by modals or overlays).
   - In `run/shell_loop/`, drain `transcript.image_cache_mut().pending_artifact_fetches()`
     through `EffectScheduler` using existing `artifact/read` RPC (respecting
     server `max_artifact_read_bytes`), feed decoded bytes into
     `insert_artifact_bytes`, and trigger a redraw.
   - In `TerminalSession::draw_state`, composite text diff + deleted/evicted
     image IDs + moved/new Kitty (`a=p` / `a=T` / tmux `U=1`) or Sixel
     placements + cursor inside a single synchronized `output.frame(...)`.
4. **Tree Extras, `SetEntryLabel`, and `save_as_default` (`loom-tui`, `loom-session`, `loom-app-server`)**:
   - Embed `TreeUiExtras` in `Modal::TreePicker`, route through
     `tree_picker_key_ext` and `tree_picker_view_ext`, and add
     `Effect::SetEntryLabel` (`client.session_set_label`) and `Effect::CopyText`
     (routing through the existing OSC 52 copy queue + `"Copied!"` flash).
   - Add `Ctrl+S` save-as-default support in `ModelPicker` / `ThinkingPicker`
     when advertised, wired to `session_set_model_with_default` /
     `session_set_thinking_with_default`, and switch `view/pickers.rs` to
     `model_picker_hints(true)` / `thinking_picker_hints(true)`.
   - Move `session` / `bookmark:<entry_id>` label overlay into
     `loom-session::session_tree` so direct store callers match app-server tree
     responses, and add an optional default-preference callback on
     `loom-app-server`'s `ControlFacet` so hosts can persist `save_as_default`.
5. **Unified `TerminalFamily` & Inline Strategy (`loom-tui`)**:
   - Export `capability::TerminalFamily` and attach `family: TerminalFamily` to
     `CapabilityProfile`, removing the duplicate enum in `term/inline.rs`.
   - Configure `InlineRenderer` automatically from `scrollback_strategy_for_family`
     and `reflow_row_cap_for_family` inside `TerminalSession::enter_with_profile`.
6. **Throttled Pointer Hover for Scrollbar & OSC 22 (`loom-tui`)**:
   - Add an opt-in, throttled hover path (never scheduling full redraws unless
     hover crosses a scrollbar rect or hyperlink span boundary) to drive
     scrollbar hover-reveal and `encode_osc22_pointer` (`Default` vs `Pointer`),
     resetting pointer shape on exit/suspend/panic.

## Alternatives considered

1. **Forking `ratatui` and `crossterm` (Codex model)**:
   Would simplify per-cell OSC 8 width tracking (`ForcedWidth`) and unified
   color-report handoff, but imposes permanent rebase maintenance across
   upstream releases. The side-table `HyperlinkOverlay` and Unix `StdinBuffer`
   already shipped in `loom-tui` achieve equivalent behavior on upstream crates.
2. **Leaving Phase 2/3 modules as library-only helpers for external hosts**:
   Keeps `loom-tui` smaller, but leaves `loom` users unable to benefit from
   already-implemented inline images, clickable links, live theme pairs,
   Mermaid rendering, and tree label editing.
3. **Eagerly decoding and fetching all image artifacts on snapshot load**:
   Avoids viewport-driven fetch coordination, but wastes bandwidth and memory on
   offscreen history. Viewport-driven lazy `artifact/read` bounded by
   `TranscriptImageCache` (16 MiB / 64 entries) keeps memory and RPC traffic
   proportional to visible cells.

## Acceptance criteria

- All six new `UiPreferences` fields round-trip between `AppState`,
  `/settings`, and `UiPreferencesStore`, and toggling `mermaid_mode` or
  `show_inline_images` updates the live transcript without restart.
- Clicking a rendered Markdown link in fullscreen mode with no drag opens a
  validated `http`/`https`/`file` URL; unsafe schemes are rejected and covered
  by unit tests; OSC 8 output closes cleanly at run and row boundaries.
- Tool results containing `Base64` or `Artifact` images render inline via Kitty
  (including `a=p` reuse, LRU eviction, and overlay occlusion deletion) or
  Sixel when enabled, and fall back to `[image: name]` when disabled or
  unsupported.
- Tree picker supports all 5 filter modes, fixed-gutter horizontal panning,
  entry copy, and capability-gated inline `session/set_label` editing; direct
  `loom-session::session_tree` callers observe persisted bookmark labels.
- `TerminalFamily` has a single definition in `term/capability.rs`, and
  `TerminalSession` wires `ScrollbackStrategy` and reflow row caps automatically.
- `ThemeMode::Auto` resolves `UiPreferences::theme_pair()` and `system`
  palette synthesis on both startup and live DEC 2031 `ColorSchemeChanged`
  events.
- Secondary-host usability is proven by harness-level tests in `loom-tui`,
  `loom-app-server`, and `loom-session` with zero dependency on
  `loom-coding-agent`, and all CI gates (`cargo fmt`, `cargo clippy`,
  `check_file_size.py`, `check_boundaries.py`, `verify_agent_notes.py`) pass.

## Risks

- **OSC 8 buffer diff synchronization**: If a hyperlink URL changes on identical
  cell text, a pure text diff will skip repainting that row. Mitigate by
  comparing the previous and current `HyperlinkOverlay` per row and forcing
  row emission whenever spans differ.
- **Image placement tearing or leaked Kitty IDs**: Rapid scrolling or modal
  transitions can leave orphaned Kitty placements. Mitigate by emitting deletes
  and new placements inside the same `DEC 2026` synchronized frame and purging
  all tracked dynamic IDs on mode switch, suspend, and restore.
- **Hover-motion redraw amplification**: Forwarding raw `?1003h` motion events
  on every pixel/cell step can saturate CPU over SSH or tmux. Mitigate by
  limiting hover capture to local non-multiplexed terminals (matching `pi` and
  `codex`) and dropping motion events that do not change scrollbar hover state
  or hovered hyperlink URL.
- **Protocol/host persistence coupling for `save_as_default`**: Persisting
  model/thinking defaults depends on host config format. Mitigate by exposing
  only a narrow optional trait hook on `ControlFacet` so hosts without config
  files ignore `save_as_default` cleanly without errors.
