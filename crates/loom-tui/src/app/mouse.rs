//! Fullscreen mouse selection and wheel scrolling handlers.

use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyModifiers};

use crate::action::Action;
use crate::input::{KeyStroke, MouseAction, MouseButton, MouseInput};
use crate::selection::{SelectionPoint, word_range};

use super::dispatch::DispatchOutcome;
use super::effects::Effect;
use super::modals::Modal;
use super::selection::point_line_text;
use super::state::AppState;

/// Base wheel rows scrolled per mouse wheel event.
pub(super) const WHEEL_SCROLL_ROWS: usize = 3;
/// Maximum accelerated wheel rows scrolled on rapid consecutive wheel events.
const WHEEL_SCROLL_MAX_ROWS: usize = 12;
/// Window within which consecutive same-direction wheel events accelerate.
const WHEEL_ACCEL_WINDOW: Duration = Duration::from_millis(120);
/// Maximum interval between clicks that still counts as a multi-click.
const MULTI_CLICK_INTERVAL: Duration = Duration::from_millis(400);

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

impl AppState {
    pub(crate) fn handle_mouse(&mut self, mouse: MouseInput) -> Vec<Effect> {
        if !self.has_fullscreen_transcript() {
            return Vec::new();
        }
        if !self.modals.is_empty() {
            return match mouse.action {
                MouseAction::ScrollUp => self.scroll_modal_wheel(true),
                MouseAction::ScrollDown => self.scroll_modal_wheel(false),
                _ => Vec::new(),
            };
        }
        match mouse.action {
            MouseAction::Down(MouseButton::Left) => self.mouse_left_down(&mouse),
            MouseAction::Drag(MouseButton::Left) => {
                self.mouse_left_drag(&mouse);
                Vec::new()
            }
            MouseAction::Up(MouseButton::Left) => self.mouse_left_up(),
            MouseAction::ScrollUp => self.scroll_wheel_up(mouse.column, mouse.row),
            MouseAction::ScrollDown => {
                self.scroll_wheel_down(mouse.column, mouse.row);
                Vec::new()
            }
            _ => Vec::new(),
        }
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

    pub(crate) fn next_wheel_step_at(&mut self, up: bool, now: Instant) -> usize {
        let streak = match self.last_wheel {
            Some((at, prev_up, prev_streak))
                if prev_up == up && now.duration_since(at) <= WHEEL_ACCEL_WINDOW =>
            {
                prev_streak.saturating_add(1).min(5)
            }
            _ => 0,
        };
        self.last_wheel = Some((now, up, streak));
        (WHEEL_SCROLL_ROWS + (streak as usize) * 2).min(WHEEL_SCROLL_MAX_ROWS)
    }

    fn scroll_wheel_up(&mut self, column: u16, row: u16) -> Vec<Effect> {
        let step = self.next_wheel_step_at(true, Instant::now());
        if self.wheel_targets_side_panel(column, row) {
            if let Some(panel) = self.side_panel.as_mut() {
                panel.transcript.scroll_up(step);
            }
            Vec::new()
        } else if self.transcript_view.contains_cell(column, row) {
            self.transcript.scroll_up(step);
            self.maybe_prefetch_history()
        } else {
            Vec::new()
        }
    }

    fn scroll_wheel_down(&mut self, column: u16, row: u16) {
        let step = self.next_wheel_step_at(false, Instant::now());
        if self.wheel_targets_side_panel(column, row) {
            if let Some(panel) = self.side_panel.as_mut() {
                panel.transcript.scroll_down(step);
            }
        } else if self.transcript_view.contains_cell(column, row) {
            self.transcript.scroll_down(step);
        }
    }

    fn wheel_targets_side_panel(&self, column: u16, row: u16) -> bool {
        self.side_panel_visible()
            && self.side_panel_view.is_some_and(|area| {
                column >= area.x
                    && column < area.x.saturating_add(area.width)
                    && row >= area.y
                    && row < area.y.saturating_add(area.height)
            })
    }

    fn mouse_left_down(&mut self, mouse: &MouseInput) -> Vec<Effect> {
        self.select_mode.exit();
        if let Some(effects) = self.agent_strip_mouse_click(mouse.column, mouse.row) {
            self.selection.clear();
            self.last_click = None;
            return effects;
        }
        let Some(point) = self.transcript_view.point_at(mouse.column, mouse.row) else {
            self.selection.clear();
            self.last_click = None;
            return Vec::new();
        };
        let count = self.next_click_count(mouse, point);
        match count {
            2 => self.select_word_at(point),
            3 => self.select_line_at(point),
            _ => self.selection.begin_drag(point),
        }
        Vec::new()
    }

    fn mouse_left_drag(&mut self, mouse: &MouseInput) {
        if !self.selection.is_dragging()
            || self.transcript_view.width == 0
            || self.wheel_targets_side_panel(mouse.column, mouse.row)
        {
            return;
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
            self.selection.drag_to(point);
            return;
        }
        match self.transcript_view.row_direction(mouse.row) {
            -1 => {
                self.transcript.scroll_up(1);
                if let Some(point) = self.transcript_view.edge_point(false, column) {
                    self.selection.drag_to(point);
                }
            }
            1 => {
                self.transcript.scroll_down(1);
                if let Some(point) = self.transcript_view.edge_point(true, column) {
                    self.selection.drag_to(point);
                }
            }
            _ => {}
        }
    }

    fn mouse_left_up(&mut self) -> Vec<Effect> {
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
        // Restore last_click so double/triple clicks keep detecting consecutive taps.
        self.last_click = click;
        if self.select_mode.is_active() || !self.mouse_settings.copy_on_select {
            return Vec::new();
        }
        let text = self.extract_selection_text();
        if text.is_empty() {
            Vec::new()
        } else {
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
