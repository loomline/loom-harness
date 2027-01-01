//! Fullscreen mouse selection, scrollbar, composer click, and wheel scrolling handlers.

use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyModifiers};
use ratatui::layout::Rect;

use crate::action::Action;
use crate::input::{KeyStroke, MouseAction, MouseButton, MouseInput};
use crate::selection::{SelectionPoint, word_range};

use super::dispatch::DispatchOutcome;
use super::effects::Effect;
use super::modals::Modal;
use super::selection::point_line_text;
use super::state::{AppState, FlashNotice};

/// Base wheel rows scrolled per mouse wheel event on non-macOS/remote terminals.
pub(super) const WHEEL_SCROLL_ROWS: usize = 3;
/// Maximum accelerated wheel rows scrolled on rapid consecutive wheel events.
const WHEEL_SCROLL_MAX_ROWS: usize = 12;
/// Multiplier applied when `Alt` is held during wheel scrolling.
pub(super) const WHEEL_ALT_MULTIPLIER: usize = 5;
/// Maximum rows scrolled per `Alt+wheel` event.
const WHEEL_ALT_MAX_ROWS: usize = WHEEL_SCROLL_MAX_ROWS * WHEEL_ALT_MULTIPLIER;
/// Window within which consecutive same-direction wheel events accelerate.
const WHEEL_ACCEL_WINDOW: Duration = Duration::from_millis(120);
/// Maximum interval between clicks that still counts as a multi-click.
const MULTI_CLICK_INTERVAL: Duration = Duration::from_millis(400);
/// Idle duration before an auto-hide transcript scrollbar conceals itself.
pub(crate) const SCROLLBAR_IDLE_TIMEOUT: Duration = Duration::from_millis(1500);
/// Repeat interval while dragging a transcript selection outside the viewport.
pub(crate) const DRAG_AUTOSCROLL_INTERVAL: Duration = Duration::from_millis(50);
/// Default display duration for transient bottom-right flash notices.
pub(crate) const FLASH_NOTICE_TTL: Duration = Duration::from_millis(1500);

/// State for detecting double- and triple-clicks at one terminal position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ClickState {
    pub(crate) column: u16,
    pub(crate) row: u16,
    pub(crate) at: Instant,
    pub(crate) count: u8,
    pub(crate) point: Option<SelectionPoint>,
    pub(crate) dragged: bool,
}

/// Active timer state for auto-scrolling while dragging a selection past the
/// top or bottom edge of the transcript viewport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DragEdgeScroll {
    pub(crate) dir: isize,
    pub(crate) col: u16,
    pub(crate) row: u16,
    pub(crate) next_tick: Instant,
}

/// True when running locally on macOS where OS-level trackpad and wheel
/// acceleration is already active (SSH sessions still use app acceleration).
pub(crate) fn is_local_macos() -> bool {
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("SSH_CONNECTION").is_none() && std::env::var_os("SSH_TTY").is_none()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// Compute the scroll step for one wheel event, updating the pane's streak slot.
///
/// Local macOS uses a fixed 1-row step without extra velocity acceleration
/// because macOS already accelerates trackpad and mouse-wheel input. Other
/// platforms and SSH sessions accelerate across rapid same-direction ticks
/// (`3..=12` rows). Holding `Alt` applies a 5x multiplier, clamped to
/// [`WHEEL_ALT_MAX_ROWS`].
pub(crate) fn wheel_step_for_env(
    is_local_macos: bool,
    last_wheel: &mut Option<(Instant, bool, u8)>,
    up: bool,
    alt: bool,
    now: Instant,
) -> usize {
    let base = if is_local_macos {
        *last_wheel = Some((now, up, 0));
        1
    } else {
        let streak = match *last_wheel {
            Some((at, prev_up, prev_streak))
                if prev_up == up && now.duration_since(at) <= WHEEL_ACCEL_WINDOW =>
            {
                prev_streak.saturating_add(1).min(5)
            }
            _ => 0,
        };
        *last_wheel = Some((now, up, streak));
        (WHEEL_SCROLL_ROWS + (streak as usize) * 2).min(WHEEL_SCROLL_MAX_ROWS)
    };
    if alt {
        base.saturating_mul(WHEEL_ALT_MULTIPLIER)
            .min(WHEEL_ALT_MAX_ROWS)
    } else {
        base
    }
}

/// Map a terminal row on `scrollbar_rect` proportionally to `0..=max_offset`.
pub(crate) fn scrollbar_offset_for_row(
    scrollbar_rect: Rect,
    row: u16,
    total_rows: usize,
    viewport_rows: usize,
) -> usize {
    if total_rows <= viewport_rows || scrollbar_rect.height <= 1 {
        return 0;
    }
    let max_offset = total_rows - viewport_rows;
    let rel = row
        .saturating_sub(scrollbar_rect.y)
        .min(scrollbar_rect.height - 1) as u128;
    let span = (scrollbar_rect.height - 1) as u128;
    ((rel * max_offset as u128 + span / 2) / span) as usize
}

fn rect_contains(rect: Rect, column: u16, row: u16) -> bool {
    column >= rect.x
        && column < rect.x.saturating_add(rect.width)
        && row >= rect.y
        && row < rect.y.saturating_add(rect.height)
}

impl AppState {
    /// Display a transient bottom-right flash notice for [`FLASH_NOTICE_TTL`].
    pub fn show_flash(&mut self, text: impl Into<String>, is_error: bool) {
        self.show_flash_at(text, is_error, Instant::now());
    }

    pub(crate) fn show_flash_at(&mut self, text: impl Into<String>, is_error: bool, now: Instant) {
        self.flash = Some(FlashNotice {
            text: text.into(),
            is_error,
            expires_at: now + FLASH_NOTICE_TTL,
        });
    }

    /// Clear the transient flash notice if it has expired by `now`.
    /// Returns `true` when state changed and a redraw is warranted.
    pub fn prune_expired_flash(&mut self, now: Instant) -> bool {
        if self
            .flash
            .as_ref()
            .is_some_and(|flash| now >= flash.expires_at)
        {
            self.flash = None;
            true
        } else {
            false
        }
    }

    /// Disarm the scrollbar auto-hide timer when leaving fullscreen or after
    /// the scrollbar idle timeout expires. Returns `true` when state changed
    /// and a redraw is warranted.
    pub fn prune_expired_scrollbar(&mut self, now: Instant) -> bool {
        if !self.scrollbar_timer_armed {
            return false;
        }
        if self.terminal_mode != crate::term::TerminalMode::Fullscreen {
            self.scrollbar_timer_armed = false;
            self.scrollbar_rect = None;
            return true;
        }
        if !self.is_scrollbar_visible(now) {
            self.scrollbar_timer_armed = false;
            return true;
        }
        false
    }

    /// Whether the main transcript scrollbar should be drawn at `now`.
    pub fn is_scrollbar_visible(&self, now: Instant) -> bool {
        if self.scrollbar_rect.is_none() {
            return false;
        }
        if self.always_show_scrollbar || self.scrollbar_hover || self.scrollbar_dragging {
            return true;
        }
        self.scrollbar_last_active
            .is_some_and(|at| now.saturating_duration_since(at) < SCROLLBAR_IDLE_TIMEOUT)
    }

    /// Advance selection drag edge auto-scrolling when the 50ms tick is due.
    /// Returns `true` when the transcript scrolled and a redraw is warranted.
    pub fn tick_drag_autoscroll(&mut self, now: Instant) -> bool {
        if !self.selection.is_dragging() {
            self.drag_edge_scroll = None;
            return false;
        }
        let Some(mut edge) = self.drag_edge_scroll else {
            return false;
        };
        if now < edge.next_tick {
            return false;
        }
        if edge.dir < 0 {
            self.transcript.scroll_up(1);
            if let Some(point) = self.transcript_view.edge_point(false, edge.col) {
                self.selection.drag_to(point);
            }
        } else if edge.dir > 0 {
            self.transcript.scroll_down(1);
            if let Some(point) = self.transcript_view.edge_point(true, edge.col) {
                self.selection.drag_to(point);
            }
        } else {
            self.drag_edge_scroll = None;
            return false;
        }
        self.scrollbar_last_active = Some(now);
        edge.next_tick = now + DRAG_AUTOSCROLL_INTERVAL;
        self.drag_edge_scroll = Some(edge);
        true
    }

    /// Earliest instant at which a UI-only timer (drag auto-scroll, flash
    /// expiry, or scrollbar auto-hide) needs the event loop to wake up.
    pub fn next_ui_timer_deadline(&self) -> Option<Instant> {
        let mut earliest: Option<Instant> = None;
        let mut consider = |instant: Instant| {
            earliest = Some(match earliest {
                Some(prev) => prev.min(instant),
                None => instant,
            });
        };
        if self.selection.is_dragging()
            && let Some(edge) = self.drag_edge_scroll
        {
            consider(edge.next_tick);
        }
        if let Some(flash) = &self.flash {
            consider(flash.expires_at);
        }
        for (key, desc) in &self.ui_descriptors {
            if desc.slot == loom_app_client::UiSlot::Toast
                && let Some(&inserted_at) = self.toast_inserted_at.get(key)
            {
                let ttl_ms = desc
                    .ttl_ms
                    .unwrap_or(super::diagnostics_modal::DEFAULT_TOAST_TTL_MS);
                consider(inserted_at + Duration::from_millis(ttl_ms));
            }
        }
        if self.terminal_mode == crate::term::TerminalMode::Fullscreen
            && self.scrollbar_timer_armed
            && !self.always_show_scrollbar
            && !self.scrollbar_hover
            && !self.scrollbar_dragging
            && let Some(at) = self.scrollbar_last_active
        {
            consider(at + SCROLLBAR_IDLE_TIMEOUT);
        }
        earliest
    }

    /// Consume a stationary unmodified left-button release position recorded
    /// by [`Self::handle_mouse`] for hyperlink hit-testing.
    pub fn take_stationary_click(&mut self) -> Option<(u16, u16)> {
        self.pending_stationary_click.take()
    }

    pub(crate) fn handle_mouse(&mut self, mouse: MouseInput) -> Vec<Effect> {
        if !self.has_fullscreen_transcript() {
            return Vec::new();
        }
        if !self.modals.is_empty() {
            return match mouse.action {
                MouseAction::ScrollUp => self.scroll_modal_wheel(true),
                MouseAction::ScrollDown => self.scroll_modal_wheel(false),
                MouseAction::ScrollLeft => self.scroll_modal_horizontal(true),
                MouseAction::ScrollRight => self.scroll_modal_horizontal(false),
                _ => Vec::new(),
            };
        }
        match mouse.action {
            MouseAction::Down(MouseButton::Left) => self.mouse_left_down(&mouse),
            MouseAction::Drag(MouseButton::Left) => self.mouse_left_drag(&mouse),
            MouseAction::Up(MouseButton::Left) => self.mouse_left_up(&mouse),
            MouseAction::Moved => {
                self.mouse_moved(mouse.column, mouse.row);
                Vec::new()
            }
            MouseAction::ScrollUp => self.scroll_wheel(true, &mouse),
            MouseAction::ScrollDown => self.scroll_wheel(false, &mouse),
            MouseAction::ScrollLeft => self.scroll_horizontal(true, &mouse),
            MouseAction::ScrollRight => self.scroll_horizontal(false, &mouse),
            _ => Vec::new(),
        }
    }

    fn mouse_moved(&mut self, column: u16, row: u16) {
        let hovered = self.point_in_scrollbar(column, row);
        if hovered != self.scrollbar_hover {
            self.scrollbar_hover = hovered;
            if hovered {
                self.scrollbar_last_active = Some(Instant::now());
            }
        }
    }

    fn point_in_scrollbar(&self, column: u16, row: u16) -> bool {
        self.scrollbar_rect
            .is_some_and(|rect| rect_contains(rect, column, row))
    }

    fn scroll_modal_wheel(&mut self, up: bool) -> Vec<Effect> {
        let action = if up {
            Action::ModalUp
        } else {
            Action::ModalDown
        };
        let key = KeyStroke::new(
            if up { KeyCode::Up } else { KeyCode::Down },
            KeyModifiers::NONE,
        );
        // Step line-scrolling modals by wheel rows; keep list/picker modals at
        // one item per tick so selection stays controllable and artifact
        // previews do not burst RPCs.
        let steps = match self.modals.top() {
            Some(Modal::Info { .. } | Modal::Approval { .. }) => WHEEL_SCROLL_ROWS,
            _ => 1,
        };
        let mut effects = Vec::new();
        for _ in 0..steps {
            if self.modals.is_empty() {
                break;
            }
            if let DispatchOutcome::Handled(step_effects) =
                self.dispatch_modal_action(key, Some(action.clone()))
            {
                effects.extend(step_effects);
            }
        }
        effects
    }

    fn scroll_modal_horizontal(&mut self, left: bool) -> Vec<Effect> {
        let key = KeyStroke::new(
            if left { KeyCode::Left } else { KeyCode::Right },
            KeyModifiers::NONE,
        );
        match self.dispatch_modal_action(key, None) {
            DispatchOutcome::Handled(effects) => effects,
            DispatchOutcome::Declined => Vec::new(),
        }
    }

    fn scroll_horizontal(&mut self, left: bool, mouse: &MouseInput) -> Vec<Effect> {
        // Horizontal pan is currently used by modals; outside modals keep it a
        // clean no-op unless the cursor sits over the transcript (where line
        // wrapping avoids horizontal overflow) or side panel.
        let _ = (left, mouse);
        Vec::new()
    }

    /// Accelerated non-macOS wheel step for the main transcript (used directly
    /// by tests and callers exercising velocity scaling).
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn next_wheel_step_at(&mut self, up: bool, now: Instant) -> usize {
        wheel_step_for_env(false, &mut self.last_wheel_main, up, false, now)
    }

    fn scroll_wheel(&mut self, up: bool, mouse: &MouseInput) -> Vec<Effect> {
        let now = Instant::now();
        let alt = mouse.modifiers.contains(KeyModifiers::ALT);
        let local_macos = is_local_macos();
        if self.wheel_targets_side_panel(mouse.column, mouse.row) {
            let step = wheel_step_for_env(local_macos, &mut self.last_wheel_side, up, alt, now);
            if let Some(panel) = self.side_panel.as_mut() {
                if up {
                    panel.transcript.scroll_up(step);
                } else {
                    panel.transcript.scroll_down(step);
                }
            }
            Vec::new()
        } else if self.transcript_view.contains_cell(mouse.column, mouse.row)
            || self.point_in_scrollbar(mouse.column, mouse.row)
        {
            let step = wheel_step_for_env(local_macos, &mut self.last_wheel_main, up, alt, now);
            self.scrollbar_last_active = Some(now);
            if up {
                self.transcript.scroll_up(step);
                self.maybe_prefetch_history()
            } else {
                self.transcript.scroll_down(step);
                Vec::new()
            }
        } else {
            Vec::new()
        }
    }

    fn wheel_targets_side_panel(&self, column: u16, row: u16) -> bool {
        self.side_panel_visible()
            && self
                .side_panel_view
                .is_some_and(|area| rect_contains(area, column, row))
    }

    fn scroll_to_scrollbar_row(&mut self, row: u16) -> Vec<Effect> {
        let Some(rect) = self.scrollbar_rect else {
            return Vec::new();
        };
        let total = self.transcript.viewport_total();
        let height = self.transcript.viewport_height();
        let target = scrollbar_offset_for_row(rect, row, total, height);
        self.scroll_transcript_to_offset(target);
        self.scrollbar_last_active = Some(Instant::now());
        if target == 0 {
            self.maybe_prefetch_history()
        } else {
            Vec::new()
        }
    }

    fn scroll_transcript_to_offset(&mut self, target: usize) {
        let total = self.transcript.viewport_total();
        let height = self.transcript.viewport_height();
        let max_offset = total.saturating_sub(height);
        let clamped = target.min(max_offset);
        if clamped >= max_offset {
            self.transcript.scroll_bottom();
        } else if clamped == 0 {
            self.transcript.scroll_top();
        } else {
            let current = if self.transcript.is_following() {
                max_offset
            } else {
                self.transcript.viewport_offset().min(max_offset)
            };
            if clamped < current {
                self.transcript.scroll_up(current - clamped);
            } else if clamped > current {
                self.transcript.scroll_down(clamped - current);
            }
        }
    }

    /// Map a visual `(target_row, target_col)` coordinate inside the composer
    /// laid out at `width` cells to the corresponding editor atom index.
    pub(crate) fn composer_atom_at(
        &self,
        width: usize,
        target_row: usize,
        target_col: usize,
    ) -> usize {
        let layout = self.composer.layout(width);
        if layout.rows.is_empty() {
            return 0;
        }
        if target_row >= layout.rows.len() {
            return self.composer.atoms().len();
        }
        let row = &layout.rows[target_row];
        if row.cells.is_empty() {
            return layout
                .cursor_positions
                .iter()
                .position(|&(r, _)| r == target_row)
                .unwrap_or_else(|| self.composer.atoms().len());
        }
        let mut col = 0usize;
        for cell in &row.cells {
            if target_col < col.saturating_add(cell.width) {
                return cell.atom;
            }
            col = col.saturating_add(cell.width);
        }
        let last = row.cells.last().expect("row is non-empty");
        let after = last.atom.saturating_add(1);
        if layout
            .cursor_positions
            .get(after)
            .is_some_and(|&(r, _)| r == target_row)
        {
            after
        } else {
            last.atom
        }
    }

    fn mouse_left_down(&mut self, mouse: &MouseInput) -> Vec<Effect> {
        self.select_mode.exit();
        self.drag_edge_scroll = None;
        self.pending_stationary_click = None;
        self.mouse_down_pos = None;
        self.mouse_dragged = false;
        if let Some(effects) = self.agent_strip_mouse_click(mouse.column, mouse.row) {
            self.selection.clear();
            self.last_click = None;
            return effects;
        }
        if self.point_in_scrollbar(mouse.column, mouse.row) {
            self.selection.clear();
            self.last_click = None;
            self.scrollbar_dragging = true;
            self.scrollbar_hover = true;
            return self.scroll_to_scrollbar_row(mouse.row);
        }
        if let Some(rect) = self.composer_text_rect
            && rect_contains(rect, mouse.column, mouse.row)
        {
            self.selection.clear();
            self.last_click = None;
            let target_row = self
                .composer_scroll_offset
                .saturating_add((mouse.row - rect.y) as usize);
            let target_col = (mouse.column - rect.x) as usize;
            let atom_idx = self.composer_atom_at(rect.width as usize, target_row, target_col);
            self.composer.editor_mut().set_cursor(atom_idx);
            self.vim.reconcile(self.composer.editor_mut());
            return self.sync_file_search();
        }
        let Some(point) = self.transcript_view.point_at(mouse.column, mouse.row) else {
            self.selection.clear();
            self.last_click = None;
            return Vec::new();
        };
        self.mouse_down_pos = Some((mouse.column, mouse.row));
        self.mouse_dragged = false;
        let count = self.next_click_count(mouse, point);
        match count {
            2 => self.select_word_at(point),
            3 => self.select_line_at(point),
            _ => self.selection.begin_drag(point),
        }
        Vec::new()
    }

    fn mouse_left_drag(&mut self, mouse: &MouseInput) -> Vec<Effect> {
        if self
            .mouse_down_pos
            .is_some_and(|pos| pos != (mouse.column, mouse.row))
        {
            self.mouse_dragged = true;
        }
        if self.scrollbar_dragging {
            return self.scroll_to_scrollbar_row(mouse.row);
        }
        if !self.selection.is_dragging() || self.transcript_view.width == 0 {
            self.drag_edge_scroll = None;
            return Vec::new();
        }
        if self.wheel_targets_side_panel(mouse.column, mouse.row) {
            self.drag_edge_scroll = None;
            return Vec::new();
        }
        if let Some(click) = self.last_click.as_mut()
            && (click.column != mouse.column || click.row != mouse.row)
        {
            click.dragged = true;
        }
        let min_col = self.transcript_view.origin_x;
        let max_col = self
            .transcript_view
            .origin_x
            .saturating_add(self.transcript_view.width - 1);
        let column = mouse.column.clamp(min_col, max_col);
        if let Some(point) = self.transcript_view.point_at(column, mouse.row) {
            self.drag_edge_scroll = None;
            self.selection.drag_to(point);
            return Vec::new();
        }
        let dir = self.transcript_view.row_direction(mouse.row) as isize;
        if dir == 0 {
            self.drag_edge_scroll = None;
            return Vec::new();
        }
        let now = Instant::now();
        if let Some(existing) = self.drag_edge_scroll.as_mut()
            && existing.dir == dir
        {
            existing.col = column;
            existing.row = mouse.row;
            return Vec::new();
        }
        if dir < 0 {
            self.transcript.scroll_up(1);
            if let Some(point) = self.transcript_view.edge_point(false, column) {
                self.selection.drag_to(point);
            }
        } else {
            self.transcript.scroll_down(1);
            if let Some(point) = self.transcript_view.edge_point(true, column) {
                self.selection.drag_to(point);
            }
        }
        self.scrollbar_last_active = Some(now);
        self.drag_edge_scroll = Some(DragEdgeScroll {
            dir,
            col: column,
            row: mouse.row,
            next_tick: now + DRAG_AUTOSCROLL_INTERVAL,
        });
        Vec::new()
    }

    fn mouse_left_up(&mut self, mouse: &MouseInput) -> Vec<Effect> {
        self.drag_edge_scroll = None;
        let stationary = !self.mouse_dragged
            && self.mouse_down_pos == Some((mouse.column, mouse.row))
            && mouse.modifiers.is_empty();
        self.mouse_down_pos = None;
        self.mouse_dragged = false;
        if self.scrollbar_dragging {
            self.scrollbar_dragging = false;
            self.scrollbar_last_active = Some(Instant::now());
            return Vec::new();
        }
        if self.selection.is_dragging() {
            self.selection.finish_drag();
        }
        let click = self.last_click.take();
        if let Some(click) = click
            && click.count == 1
            && !click.dragged
            && let Some(press) = click.point
            && self
                .transcript
                .is_collapsible_header_line(press.cell_id, press.line_index)
        {
            self.selection.clear();
            self.transcript
                .toggle_cell_expanded(press.cell_id, self.options);
            return Vec::new();
        }
        if stationary {
            self.pending_stationary_click = Some((mouse.column, mouse.row));
        }
        // Restore last_click so double/triple clicks keep detecting consecutive taps.
        self.last_click = click;
        if self.select_mode.is_active() || !self.mouse_settings.copy_on_select {
            return Vec::new();
        }
        let text = self.extract_selection_text();
        if text.is_empty() {
            Vec::new()
        } else {
            self.show_flash("Copied!", false);
            vec![Effect::CopySelection(text)]
        }
    }

    fn next_click_count(&mut self, mouse: &MouseInput, point: SelectionPoint) -> u8 {
        let now = Instant::now();
        let count = match self.last_click {
            Some(previous)
                if previous.column == mouse.column
                    && previous.row == mouse.row
                    && now.duration_since(previous.at) <= MULTI_CLICK_INTERVAL =>
            {
                match previous.count {
                    1 => 2,
                    2 => 3,
                    _ => 1,
                }
            }
            _ => 1,
        };
        self.last_click = Some(ClickState {
            column: mouse.column,
            row: mouse.row,
            at: now,
            count,
            point: Some(point),
            dragged: false,
        });
        count
    }

    fn select_word_at(&mut self, point: SelectionPoint) {
        let Some(text) = point_line_text(&self.transcript, point) else {
            return;
        };
        let (start, end) = word_range(&text, point.char_offset);
        let anchor = SelectionPoint {
            char_offset: start,
            ..point
        };
        let head = SelectionPoint {
            char_offset: end,
            ..point
        };
        if start < end {
            self.selection.set_range(anchor, head);
        } else {
            self.selection.collapse(point);
        }
    }

    fn select_line_at(&mut self, point: SelectionPoint) {
        let Some(text) = point_line_text(&self.transcript, point) else {
            return;
        };
        let len = text.chars().count();
        if len == 0 {
            self.selection.collapse(point);
            return;
        }
        let anchor = SelectionPoint {
            char_offset: 0,
            ..point
        };
        let head = SelectionPoint {
            char_offset: len,
            ..point
        };
        self.selection.set_range(anchor, head);
    }
}
