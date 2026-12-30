# Agent Note: Place TUI status bar above subagent strip

Status: proposed

## Problem

In `loom-tui`, the bottom dock currently stacks the subagent strip (`agent_strip`) above the status bar (`footer`):

```text
composer
attachments
below_editor
agent_strip  (0..=3 rows: main + tracked subagents)
footer       (1 row: status bar)
```

When background subagents are active, this visually detaches the status bar (session path, git branch, model, permission mode, context/cache telemetry, and agent count) from the composer/transcript area and pushes it to the very bottom below dynamic subagent rows. Users expect the compact 1-row status bar to anchor directly beneath the editor chrome while the expandable subagent tree sits at the bottom edge.

Reordering `footer` and `agent_strip` is not a one-line swap because two layout couplings currently assume `agent_strip` sits above `footer`:

1. `crates/loom-tui/src/view/scene.rs` and `crates/loom-tui/src/view/inline.rs` piggyback `UiSlot::BelowEditor` onto `agent_strip_rows` and slice `below_editor_rect` off the top of `layout.agent_strip`. Moving `agent_strip` below `footer` without decoupling `BelowEditor` would push extension `BelowEditor` rows below the status bar, breaking the `composer -> below_editor -> footer` invariant tested in `crates/loom-tui/tests/ecosystem_and_overlays.rs`.
2. Docked modals compute `bottom_chrome_top` as `layout.agent_strip.or(layout.footer).map(|r| r.y)`. Once `footer` is above `agent_strip`, keeping that order would anchor docked modals onto `agent_strip.y` and overwrite `footer`.

## Proposal

### Placement gate

- **Owning layer**: `crates/loom-tui` only (generic terminal frontend).
- **No lower-layer or app-layer changes**: `loom-core`, `loom-protocol`, `loom-app-server`, `loom-runtime`, and `loom-coding-agent` are untouched. `loom-tui` remains domain-agnostic and driven solely by protocol events and `UiSlot` descriptors.

### Target layout order (fullscreen and inline)

Normal mode (top to bottom):

```text
tab_bar
transcript
above_editor
queued_inputs
composer
attachments
below_editor
footer       (1 row)
agent_strip  (0..=3 rows, flush with bottom edge)
```

Docked modal mode (top to bottom):

```text
tab_bar
transcript
docked modal
footer       (1 row)
agent_strip  (0..=3 rows)
```

Design invariants:

- **No separator line**: zero extra rows between `footer` and `agent_strip` to preserve vertical space in both inline and fullscreen modes.
- **Tiny-viewport priority**: when `content.height == 1`, `footer` is reserved first and `agent_strip` degrades to `None` so status and search input remain usable.
- **Zero-subagent parity**: when `agent_strip_rows == 0`, `footer` remains on the final row, preserving all existing single-agent layout snapshots.
- **Automatic interaction tracking**: `Ctrl+F` / `Ctrl+R` footer cursor positioning reads `layout.footer.y`, fullscreen mouse click hit-testing reads `state.agent_strip.last_rect` (populated from `layout.agent_strip`), and keyboard focus transitions (`Down` / `F9` / `Up`) are coordinate-independent.

### File-by-file changes

1. `crates/loom-tui/src/view/composer.rs`
   - Add `pub below_editor: Option<Rect>` to `FrameLayout`.
   - Add an explicit `below_editor_rows: usize` parameter to `compute_layout_with_queue` (with `compute_layout_full` passing `0`).
   - Allocate bottom chrome in order:
     - Reserve 1 row for `footer` when `content.height >= 1`.
     - Compute `strip_height = agent_strip_rows.min(content.height.saturating_sub(1) as usize) as u16`.
     - Place `agent_strip` at `content.y + content.height - strip_height` when `strip_height > 0`.
     - Place `footer` at `footer_y = content.y + content.height - strip_height - 1` (height 1) and set `bottom = footer_y`.
     - Allocate `below_editor` (up to `below_editor_rows`), `attachments`, `composer`, `queued_inputs`, and `transcript` bottom-up from `bottom`.
2. `crates/loom-tui/src/view/scene.rs`
   - Pass `strip_rows` and `below_lines.len()` separately to `compute_layout_with_queue`.
   - Remove manual slicing of `below_editor_rect` out of `layout.agent_strip`; read `layout.below_editor` directly.
   - Change docked modal `bottom_chrome_top` from `layout.agent_strip.or(layout.footer)` to `layout.footer.or(layout.agent_strip)` and clear `layout.below_editor = None` when a docked modal is open.
   - Update `Scene` doc comments to match the new stacking order.
3. `crates/loom-tui/src/view/inline.rs`
   - Pass `strip_rows` and `below_lines.len()` separately in both `compute_layout_with_queue` calls (height convergence loop and final composition).
   - Remove manual slicing of `below_editor_rect` out of `layout.agent_strip`; read `layout.below_editor` directly.
   - Change docked modal `bottom_chrome_top` to `layout.footer.or(layout.agent_strip)`.
   - Keep `chrome` height calculation in the convergence loop consistent (total height of `footer + strip_rows` is unchanged).
4. `crates/loom-tui/src/view/mod.rs`
   - Draw `scene.footer` before `scene.agent_strip` so draw order mirrors top-to-bottom layout order.

Related notes: [TUI frontend and app client](../../implemented/architecture/2026-12-17-tui-frontend-and-app-client.md), [Subagent and multi-agent collaboration](../../implemented/architecture/2026-12-24-subagent-and-multi-agent-collaboration.md).

## Alternatives considered

1. **Place `footer` directly beneath `composer`, above `attachments` and `below_editor`** (`composer -> footer -> attachments/below_editor -> agent_strip`): rejected because attachments and `UiSlot::BelowEditor` widgets belong to the editor chrome and existing overlay contracts expect `below_editor` between `composer` and `footer`.
2. **Add a 1-row horizontal separator (`───`) between `footer` and `agent_strip`**: rejected because it costs a vertical row in short terminals and inline mode, whereas `footer` styling vs. `agent_strip` indentation (`● main` / `└ ● ...`) already provides clear visual separation.
3. **Hide `agent_strip` whenever a docked modal is open**: rejected because keeping `agent_strip` visible below `footer` lets users monitor running background subagents and pending approvals while interacting with `/mode` pickers or approval modals.

## Acceptance criteria

- Unit tests in `crates/loom-tui/src/view/tests.rs` verify:
  - With `agent_strip_rows > 0` and `below_editor_rows > 0`: `composer.bottom() <= below_editor.y`, `below_editor.bottom() == footer.y`, `footer.bottom() == agent_strip.y`, and `agent_strip.bottom() == area.bottom()`.
  - With `area.height == 1` and `agent_strip_rows = 3`: `footer == Some(Rect(0, 0, w, 1))` and `agent_strip == None`.
- Integration tests in `crates/loom-tui/tests/` verify:
  - Fullscreen `compose` with active subsessions and `UiSlot::BelowEditor` places `footer` above `agent_strip` and routes mouse clicks on the bottom rows to `agent_strip`.
  - Docked modals in both fullscreen and inline modes sit above `footer` without overlapping `footer` or `agent_strip`.
  - Inline `compose_inline_live` with active subsessions and active `Ctrl+F` search renders `footer` above `agent_strip` and places `live.cursor.y` on `footer.y`.
- `cargo fmt --all -- --check`, `cargo clippy -p loom-tui --all-targets -- -D warnings`, `cargo test -p loom-tui`, `python tools/check_file_size.py`, and `python tools/check_boundaries.py` all pass.

## Risks

- **Docked modal vertical budget**: keeping both `footer` and `agent_strip` visible below a docked modal preserves up to 4 rows of bottom chrome (same total height as before), so available modal height is unchanged; however, any test asserting `modal.bottom() == agent_strip.y` must be checked and updated to `modal.bottom() == footer.y`.
- **Inline live-region convergence**: `compose_inline_live` iterates up to 4 times to converge `live_height`. Because `footer` + `agent_strip` total height is invariant and `below_editor` is now a first-class `FrameLayout` field, convergence behavior remains stable, but must be verified with both `below_editor` and `agent_strip` populated simultaneously.
