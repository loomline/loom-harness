# Agent Note: Place TUI status bar above subagent strip

Status: implemented

## Problem

In `loom-tui`, the bottom dock previously stacked the subagent strip (`agent_strip`) above the status bar (`footer`):

```text
composer
attachments
below_editor
agent_strip  (0..=3 rows: main + tracked subagents)
footer       (1 row: status bar)
```

When background subagents were active, this visually detached the status bar (session path, git branch, model, permission mode, context/cache telemetry, and agent count) from the composer/transcript area and pushed it to the very bottom below dynamic subagent rows. Users expect the compact 1-row status bar to anchor directly beneath the editor chrome while the expandable subagent tree sits at the bottom edge.

Reordering `footer` and `agent_strip` was not a one-line swap because two layout couplings assumed `agent_strip` sat above `footer`:

1. `crates/loom-tui/src/view/scene.rs` and `crates/loom-tui/src/view/inline.rs` piggybacked `UiSlot::BelowEditor` onto `agent_strip_rows` and sliced `below_editor_rect` off the top of `layout.agent_strip`. Moving `agent_strip` below `footer` without decoupling `BelowEditor` would have pushed extension `BelowEditor` rows below the status bar, breaking the `composer -> below_editor -> footer` invariant tested in `crates/loom-tui/tests/ecosystem_and_overlays.rs`.
2. Docked modals computed `bottom_chrome_top` as `layout.agent_strip.or(layout.footer).map(|r| r.y)`. Once `footer` moved above `agent_strip`, keeping that order would have anchored docked modals onto `agent_strip.y` and overwritten `footer`.

## Decision

### Placement gate

- **Owning layer**: `crates/loom-tui` only (generic terminal frontend).
- **No lower-layer or app-layer changes**: `loom-core`, `loom-protocol`, `loom-app-server`, `loom-runtime`, and `loom-coding-agent` are untouched. `loom-tui` remains domain-agnostic and driven solely by protocol events and `UiSlot` descriptors.

### Shipped layout order (fullscreen and inline)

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
- **Zero-subagent parity**: when `agent_strip_rows == 0`, `footer` remains on the final row, preserving all single-agent layout snapshots.
- **Automatic interaction tracking**: `Ctrl+F` / `Ctrl+R` footer cursor positioning reads `layout.footer.y`, fullscreen mouse click hit-testing reads `state.agent_strip.last_rect` (populated from `layout.agent_strip`), and keyboard focus transitions (`Down` / `F9` / `Up`) are coordinate-independent.

### Shipped changes

1. `crates/loom-tui/src/view/composer.rs`
   - Added `pub below_editor: Option<Rect>` to `FrameLayout`.
   - Added explicit `below_editor_rows: usize` to `compute_layout_with_queue` (`compute_layout_full` passes `0`).
   - Allocates bottom chrome in order: reserves 1 row for `footer` when `content.height >= 1`, computes `strip_height = agent_strip_rows.min(content.height.saturating_sub(1) as usize) as u16`, places `agent_strip` flush at the bottom when `strip_height > 0`, places `footer` immediately above it, and allocates `below_editor`, `attachments`, `composer`, `queued_inputs`, and `transcript` bottom-up from `footer_y`.
2. `crates/loom-tui/src/view/scene.rs`
   - Passes `strip_rows` and `below_lines.len()` separately to `compute_layout_with_queue`.
   - Reads `layout.below_editor` directly instead of slicing from `layout.agent_strip`.
   - Uses `layout.footer.or(layout.agent_strip)` for docked modal `bottom_chrome_top` and clears `layout.below_editor = None` when a docked modal is open.
3. `crates/loom-tui/src/view/inline.rs`
   - Passes `strip_rows` and `below_lines.len()` separately in both `compute_layout_with_queue` calls (height convergence loop and final composition).
   - Reads `layout.below_editor` directly and uses `layout.footer.or(layout.agent_strip)` for docked modal `bottom_chrome_top`.
4. `crates/loom-tui/src/view/mod.rs`
   - Draws `scene.footer` before `scene.agent_strip` so draw order mirrors top-to-bottom layout order.

Related notes: [TUI frontend and app client](../architecture/2026-12-17-tui-frontend-and-app-client.md), [Subagent and multi-agent collaboration](../architecture/2026-12-24-subagent-and-multi-agent-collaboration.md).

## Alternatives considered

1. **Place `footer` directly beneath `composer`, above `attachments` and `below_editor`** (`composer -> footer -> attachments/below_editor -> agent_strip`): rejected because attachments and `UiSlot::BelowEditor` widgets belong to the editor chrome and existing overlay contracts expect `below_editor` between `composer` and `footer`.
2. **Add a 1-row horizontal separator (`───`) between `footer` and `agent_strip`**: rejected because it costs a vertical row in short terminals and inline mode, whereas `footer` styling vs. `agent_strip` indentation (`● main` / `└ ● ...`) already provides clear visual separation.
3. **Hide `agent_strip` whenever a docked modal is open**: rejected because keeping `agent_strip` visible below `footer` lets users monitor running background subagents and pending approvals while interacting with `/mode` pickers or approval modals.

## Consequences

- **Cleaner visual hierarchy with zero vertical overhead**: the status bar stays anchored beneath the editor chrome while `agent_strip` expands downward at the bottom edge with no added separator rows; single-agent layouts remain unchanged.
- **Explicit `below_editor` layout slot**: decoupling `UiSlot::BelowEditor` from `agent_strip` removes a fragile layout assumption in both fullscreen and inline rendering paths.
- **Docked modal vertical budget**: keeping both `footer` and `agent_strip` visible below a docked modal preserves up to 4 rows of bottom chrome (same total height as before), anchored at `modal.bottom() == footer.y`.
- **Inline convergence stability**: because `footer` + `agent_strip` total height is invariant and `below_editor` is a first-class `FrameLayout` field, the `compose_inline_live` convergence loop remains stable with both populated simultaneously.

## Verification

- Unit tests in `crates/loom-tui/src/view/tests.rs` verify `composer.bottom() <= below_editor.y`, `below_editor.bottom() == footer.y`, `footer.bottom() == agent_strip.y`, `agent_strip.bottom() == area.bottom()`, and tiny-viewport degradation (`area.height == 1` preserves `footer` with `agent_strip == None`).
- Integration tests in `crates/loom-tui/tests/` verify fullscreen `compose` with active subsessions and `UiSlot::BelowEditor` (including bottom-row click routing to `agent_strip`), docked modals above `footer` in both fullscreen and inline modes, and inline `compose_inline_live` with `Ctrl+F` cursor placement on `footer.y`.
