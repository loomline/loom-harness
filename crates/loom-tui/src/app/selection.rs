//! Fullscreen mouse selection and keyboard select-mode transitions.

use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyModifiers};

use crate::action::Action;
use crate::input::{KeyStroke, MouseAction, MouseButton, MouseInput};
use crate::keymap::Context;
use crate::selection::{SelectionPoint, extract_text, line_text, step_grapheme, word_range};
use crate::transcript::Transcript;

use super::dispatch::DispatchOutcome;
use super::effects::Effect;
use super::modals::Modal;
use super::state::AppState;

/// Base wheel rows scrolled per mouse wheel event.
const WHEEL_SCROLL_ROWS: usize = 3;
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

enum SelectMotion {
    Up,
    Down,
    PageUp,
    PageDown,
    Top,
    Bottom,
    Left,
    Right,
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

    pub(crate) fn enter_select_mode(&mut self) -> Vec<Effect> {
        if !self.has_fullscreen_transcript() {
            self.status_hint = Some(
                "transcript selection is only available in fullscreen mode; use terminal selection"
                    .to_string(),
            );
            return Vec::new();
        }
        if self.search.is_active() {
            return Vec::new();
        }
        let cursor = self
            .transcript_view
            .first_point()
            .or_else(|| self.first_select_point());
        let Some(cursor) = cursor else {
            return Vec::new();
        };
        self.palette.reset();
        let effects = self.file_search.reset();
        self.selection.clear();
        self.select_mode.enter(Some(cursor));
        self.status_hint = None;
        if !self.transcript_view.contains_point(cursor) {
            self.transcript
                .scroll_to_cell_line(cursor.cell_id, cursor.line_index);
        }
        effects
    }

    pub(crate) fn extract_selection_text(&mut self) -> String {
        self.transcript
            .ensure_selection_cells(&self.selection, self.viewport_width, self.options);
        extract_text(&self.transcript, &self.selection)
    }

    pub(crate) fn copy_selection(&mut self) -> Vec<Effect> {
        if !self.has_fullscreen_transcript() {
            self.status_hint = Some(
                "transcript selection is only available in fullscreen mode; use terminal selection"
                    .to_string(),
            );
            return Vec::new();
        }
        let text = self.extract_selection_text();
        if text.is_empty() {
            return Vec::new();
        }
        vec![Effect::CopySelection(text)]
    }

    /// Insert the current fullscreen selection into the composer as a Markdown
    /// blockquote (`> line\n`) and exit selection mode.
    pub(crate) fn quote_selection(&mut self) -> Vec<Effect> {
        if !self.has_fullscreen_transcript() {
            self.status_hint = Some(
                "transcript selection is only available in fullscreen mode; use terminal selection"
                    .to_string(),
            );
            return Vec::new();
        }
        let text = self.extract_selection_text();
        if text.is_empty() {
            return Vec::new();
        }
        let quoted = format_markdown_quote(&text);
        self.composer.insert_str(&quoted);
        self.vim.note_non_vim_edit(self.composer.editor_mut());
        self.exit_select_mode();
        self.sync_palette();
        self.sync_mentions()
    }

    fn exit_select_mode(&mut self) {
        self.select_mode.exit();
        self.selection.clear();
    }

    pub(super) fn dispatch_select_key(&mut self, key: KeyStroke) -> DispatchOutcome {
        if !self.select_mode.is_active() {
            return DispatchOutcome::Declined;
        }
        let action = self
            .keymap
            .resolve(&[Context::Transcript, Context::Global], key);
        if matches!(action, Some(Action::ClearOrQuit)) && !self.selection.is_empty() {
            let text = self.extract_selection_text();
            self.exit_select_mode();
            if !text.is_empty() {
                self.disarm_quit();
                self.status_hint = Some("copied selection".to_string());
                return DispatchOutcome::Handled(vec![Effect::CopySelection(text)]);
            }
            return DispatchOutcome::Handled(Vec::new());
        }
        if plain_escape(key)
            || matches!(
                action,
                Some(Action::Cancel | Action::ClearOrQuit | Action::EnterSelectMode)
            )
        {
            self.exit_select_mode();
            return DispatchOutcome::Handled(Vec::new());
        }
        if matches!(action, Some(Action::CopySelection)) {
            return DispatchOutcome::Handled(self.copy_selection());
        }
        if matches!(action, Some(Action::QuoteSelection)) {
            return DispatchOutcome::Handled(self.quote_selection());
        }
        let blocked = key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        let effects = match key.code {
            KeyCode::Enter if !blocked => {
                if self.selection.is_empty()
                    && let Some(cursor) = self.select_mode.cursor()
                    && self.transcript.is_cell_collapsible(cursor.cell_id)
                {
                    self.transcript
                        .toggle_cell_expanded(cursor.cell_id, self.options);
                    Vec::new()
                } else {
                    self.copy_selection()
                }
            }
            KeyCode::Char(' ') if !blocked => {
                if let Some(cursor) = self.select_mode.cursor()
                    && self.transcript.is_cell_collapsible(cursor.cell_id)
                {
                    self.transcript
                        .toggle_cell_expanded(cursor.cell_id, self.options);
                }
                Vec::new()
            }
            KeyCode::Char('y') if !blocked => self.copy_selection(),
            KeyCode::Char('q') if !blocked => self.quote_selection(),
            KeyCode::Char('v') if !blocked => {
                self.toggle_select_anchor();
                Vec::new()
            }
            KeyCode::Char('g') if !blocked => {
                self.move_select_cursor(SelectMotion::Top);
                Vec::new()
            }
            KeyCode::Char('G') if !blocked => {
                self.move_select_cursor(SelectMotion::Bottom);
                Vec::new()
            }
            KeyCode::Char('[') if !blocked => {
                self.jump_select_cell(false, is_user_prompt_cell);
                Vec::new()
            }
            KeyCode::Char(']') if !blocked => {
                self.jump_select_cell(true, is_user_prompt_cell);
                Vec::new()
            }
            KeyCode::Char('{') if !blocked => {
                self.jump_select_cell(false, is_error_cell);
                Vec::new()
            }
            KeyCode::Char('}') if !blocked => {
                self.jump_select_cell(true, is_error_cell);
                Vec::new()
            }
            KeyCode::Up if !blocked => {
                self.move_select_cursor(SelectMotion::Up);
                Vec::new()
            }
            KeyCode::Down if !blocked => {
                self.move_select_cursor(SelectMotion::Down);
                Vec::new()
            }
            KeyCode::Left if !blocked => {
                self.move_select_cursor(SelectMotion::Left);
                Vec::new()
            }
            KeyCode::Right if !blocked => {
                self.move_select_cursor(SelectMotion::Right);
                Vec::new()
            }
            KeyCode::PageUp if !blocked => {
                self.move_select_cursor(SelectMotion::PageUp);
                Vec::new()
            }
            KeyCode::PageDown if !blocked => {
                self.move_select_cursor(SelectMotion::PageDown);
                Vec::new()
            }
            KeyCode::Home if !blocked => {
                self.move_select_cursor(SelectMotion::Top);
                Vec::new()
            }
            KeyCode::End if !blocked => {
                self.move_select_cursor(SelectMotion::Bottom);
                Vec::new()
            }
            _ => Vec::new(),
        };
        DispatchOutcome::Handled(effects)
    }

    fn toggle_select_anchor(&mut self) {
        let extending = self.select_mode.toggle_anchor();
        if extending {
            if let Some(cursor) = self.select_mode.cursor() {
                self.selection.collapse(cursor);
            }
        } else {
            self.selection.clear();
        }
    }

    fn sync_select_selection(&mut self) {
        match (self.select_mode.anchor(), self.select_mode.cursor()) {
            (Some(anchor), Some(cursor)) => self.selection.set_range(anchor, cursor),
            _ => self.selection.clear(),
        }
    }

    fn first_select_point(&mut self) -> Option<SelectionPoint> {
        let len = self.transcript.cells().len();
        for idx in 0..len {
            self.transcript
                .ensure_cell_for_select(idx, self.viewport_width, self.options);
            let cell = &self.transcript.cells()[idx];
            if !cell.cached_lines().is_empty() {
                return Some(SelectionPoint {
                    cell_id: cell.id(),
                    line_index: 0,
                    char_offset: 0,
                });
            }
        }
        None
    }

    fn last_select_point(&mut self) -> Option<SelectionPoint> {
        let len = self.transcript.cells().len();
        for idx in (0..len).rev() {
            self.transcript
                .ensure_cell_for_select(idx, self.viewport_width, self.options);
            let cell = &self.transcript.cells()[idx];
            let lines = cell.cached_lines();
            if !lines.is_empty() {
                let last = lines.len() - 1;
                return Some(SelectionPoint {
                    cell_id: cell.id(),
                    line_index: last,
                    char_offset: crate::selection::line_char_len(&lines[last]),
                });
            }
        }
        None
    }

    fn step_select_row(
        &mut self,
        from: SelectionPoint,
        forward: bool,
        steps: usize,
    ) -> Option<(SelectionPoint, usize)> {
        let len = self.transcript.cells().len();
        let mut cell_idx = self
            .transcript
            .cells()
            .iter()
            .position(|c| c.id() == from.cell_id)?;
        self.transcript
            .ensure_cell_for_select(cell_idx, self.viewport_width, self.options);
        let mut line_idx = from.line_index.min(
            self.transcript.cells()[cell_idx]
                .cached_lines()
                .len()
                .saturating_sub(1),
        );
        for _ in 0..steps {
            if forward {
                let lines_len = self.transcript.cells()[cell_idx].cached_lines().len();
                if line_idx + 1 < lines_len {
                    line_idx += 1;
                } else {
                    let mut found = None;
                    for next in (cell_idx + 1)..len {
                        self.transcript.ensure_cell_for_select(
                            next,
                            self.viewport_width,
                            self.options,
                        );
                        if !self.transcript.cells()[next].cached_lines().is_empty() {
                            found = Some(next);
                            break;
                        }
                    }
                    let Some(next_idx) = found else { break };
                    cell_idx = next_idx;
                    line_idx = 0;
                }
            } else if line_idx > 0 {
                line_idx -= 1;
            } else {
                let mut found = None;
                for prev in (0..cell_idx).rev() {
                    self.transcript
                        .ensure_cell_for_select(prev, self.viewport_width, self.options);
                    let plen = self.transcript.cells()[prev].cached_lines().len();
                    if plen > 0 {
                        found = Some((prev, plen - 1));
                        break;
                    }
                }
                let Some((prev_idx, prev_line)) = found else {
                    break;
                };
                cell_idx = prev_idx;
                line_idx = prev_line;
            }
        }
        let cell = &self.transcript.cells()[cell_idx];
        let char_len = cell
            .cached_lines()
            .get(line_idx)
            .map(crate::selection::line_char_len)
            .unwrap_or(0);
        Some((
            SelectionPoint {
                cell_id: cell.id(),
                line_index: line_idx,
                char_offset: 0,
            },
            char_len,
        ))
    }

    fn move_select_cursor(&mut self, motion: SelectMotion) {
        let Some(cursor) = self
            .select_mode
            .cursor()
            .or_else(|| self.first_select_point())
        else {
            self.exit_select_mode();
            return;
        };
        let current_col = cursor.char_offset;
        let page = self.page_rows().max(1);
        let point = match motion {
            SelectMotion::Up
            | SelectMotion::PageUp
            | SelectMotion::Down
            | SelectMotion::PageDown => {
                let forward = matches!(motion, SelectMotion::Down | SelectMotion::PageDown);
                let steps = if matches!(motion, SelectMotion::PageUp | SelectMotion::PageDown) {
                    page
                } else {
                    1
                };
                let Some((dest, char_len)) = self.step_select_row(cursor, forward, steps) else {
                    self.exit_select_mode();
                    return;
                };
                SelectionPoint {
                    char_offset: current_col.min(char_len),
                    ..dest
                }
            }
            SelectMotion::Top => match self.first_select_point() {
                Some(p) => p,
                None => {
                    self.exit_select_mode();
                    return;
                }
            },
            SelectMotion::Bottom => match self.last_select_point() {
                Some(p) => p,
                None => {
                    self.exit_select_mode();
                    return;
                }
            },
            SelectMotion::Left | SelectMotion::Right => {
                if let Some(idx) = self
                    .transcript
                    .cells()
                    .iter()
                    .position(|c| c.id() == cursor.cell_id)
                {
                    self.transcript
                        .ensure_cell_for_select(idx, self.viewport_width, self.options);
                }
                let text = point_line_text(&self.transcript, cursor).unwrap_or_default();
                let offset =
                    step_grapheme(&text, current_col, matches!(motion, SelectMotion::Right));
                SelectionPoint {
                    char_offset: offset,
                    ..cursor
                }
            }
        };
        self.select_mode.move_cursor(Some(point));
        self.sync_select_selection();
        if !self.transcript_view.contains_point(point) {
            self.transcript
                .scroll_to_cell_line(point.cell_id, point.line_index);
        }
    }

    pub(crate) fn jump_transcript_cell(
        &mut self,
        forward: bool,
        predicate: fn(&crate::transcript::CellKind) -> bool,
    ) {
        let cells = self.transcript.cells();
        if cells.is_empty() {
            return;
        }
        let anchor_id = self.transcript_view.rows.iter().find_map(|row| row.cell_id);
        let start = anchor_id
            .and_then(|id| cells.iter().position(|cell| cell.id() == id))
            .unwrap_or_else(|| {
                if forward {
                    0
                } else {
                    cells.len().saturating_sub(1)
                }
            });
        if let Some(target_id) = find_neighbor_cell(cells, start, forward, predicate) {
            self.transcript.scroll_to_cell(target_id);
        }
    }

    fn jump_select_cell(
        &mut self,
        forward: bool,
        predicate: fn(&crate::transcript::CellKind) -> bool,
    ) {
        let cells = self.transcript.cells();
        if cells.is_empty() {
            return;
        }
        let start = self
            .select_mode
            .cursor()
            .and_then(|point| cells.iter().position(|cell| cell.id() == point.cell_id))
            .unwrap_or_else(|| {
                if forward {
                    0
                } else {
                    cells.len().saturating_sub(1)
                }
            });
        if let Some(target_id) = find_neighbor_cell(cells, start, forward, predicate) {
            let point = SelectionPoint {
                cell_id: target_id,
                line_index: 0,
                char_offset: 0,
            };
            self.select_mode.move_cursor(Some(point));
            self.sync_select_selection();
            self.transcript.scroll_to_cell(target_id);
        }
    }
}

pub(crate) fn is_user_prompt_cell(kind: &crate::transcript::CellKind) -> bool {
    matches!(kind, crate::transcript::CellKind::User { .. })
}

fn is_error_cell(kind: &crate::transcript::CellKind) -> bool {
    matches!(
        kind,
        crate::transcript::CellKind::Error { .. }
            | crate::transcript::CellKind::Tool { is_error: true, .. }
    ) || matches!(
        kind,
        crate::transcript::CellKind::ActivityGroup { entries, .. }
            if entries.iter().any(|entry| matches!(
                entry,
                crate::transcript::ActivityEntry::Tool { tool, .. } if tool.is_error
            ))
    )
}

fn find_neighbor_cell(
    cells: &[crate::transcript::Cell],
    start: usize,
    forward: bool,
    predicate: fn(&crate::transcript::CellKind) -> bool,
) -> Option<crate::transcript::CellId> {
    if forward {
        cells
            .iter()
            .skip(start.saturating_add(1))
            .find(|cell| predicate(cell.kind()))
            .map(|cell| cell.id())
    } else {
        cells
            .iter()
            .take(start)
            .rev()
            .find(|cell| predicate(cell.kind()))
            .map(|cell| cell.id())
    }
}

fn format_markdown_quote(text: &str) -> String {
    let mut out = String::new();
    for line in text.lines() {
        if line.is_empty() {
            out.push_str(">\n");
        } else {
            out.push_str("> ");
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

fn plain_escape(key: KeyStroke) -> bool {
    key.code == KeyCode::Esc && key.modifiers == KeyModifiers::NONE
}

fn point_line_text(transcript: &Transcript, point: SelectionPoint) -> Option<String> {
    transcript
        .cell(point.cell_id)?
        .cached_lines()
        .get(point.line_index)
        .map(line_text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::artifact_modal::ArtifactModalState;
    use crate::editor::Composer;
    use crate::selection::SelectionViewport;
    use crate::term::TerminalMode;
    use crate::transcript::TranscriptRow;
    use loom_app_client::{ModelSummary, NamedArtifactEntry, SessionInfo, SessionStatus, Snapshot};
    use ratatui::text::Line;

    fn test_state() -> AppState {
        let mut state = AppState::from_snapshot(&Snapshot {
            session_id: "s1".to_string(),
            log_epoch: 1,
            seq: 1,
            commit_seq: Default::default(),
            writer_epoch: 0,
            branch_id: None,
            head: None,
            status: SessionStatus::Idle,
            pause_reason: None,
            resumable: false,
            subsession: None,
            subsessions: Vec::new(),
            active_turn: None,
            active_work: None,
            tasks: Vec::new(),
            info: SessionInfo::default(),
            messages: Vec::new(),
            history_cursor: None,
            pending_interactions: Vec::new(),
            pending_ui_prompt_count: 0,
            pending_extension_ui: Vec::new(),
            usage: None,
            extension_states: Vec::new(),
            ui_descriptors: Vec::new(),
            ui_render_descriptors: Vec::new(),
            ui_resources: Vec::new(),
            themes: Vec::new(),
            queued_inputs: Vec::new(),
            diagnostics: Vec::new(),
        });
        state.terminal_mode = TerminalMode::Fullscreen;
        state
    }

    fn wheel(action: MouseAction) -> MouseInput {
        MouseInput {
            action,
            column: 10,
            row: 5,
            modifiers: KeyModifiers::NONE,
        }
    }

    #[test]
    fn mouse_wheel_scrolls_topmost_info_picker_and_artifact_modals() {
        let mut state = test_state();
        state.modals.push(Modal::Info {
            title: "Help".to_string(),
            body: (0..20)
                .map(|i| format!("line {i}"))
                .collect::<Vec<_>>()
                .join("\n"),
            scroll: 0,
        });
        let _ = state.handle_mouse(wheel(MouseAction::ScrollDown));
        match state.modals.top() {
            Some(Modal::Info { scroll, .. }) => assert_eq!(*scroll, WHEEL_SCROLL_ROWS),
            other => panic!("expected info modal, got {other:?}"),
        }
        let _ = state.handle_mouse(wheel(MouseAction::ScrollUp));
        match state.modals.top() {
            Some(Modal::Info { scroll, .. }) => assert_eq!(*scroll, 0),
            other => panic!("expected info modal, got {other:?}"),
        }

        state.modals.clear();
        state.modals.push(Modal::ModelPicker {
            models: (0..4)
                .map(|i| ModelSummary {
                    id: format!("m-{i}"),
                    provider: "p".to_string(),
                    api: None,
                    context_window: 1000,
                    max_output_tokens: 256,
                    capabilities: None,
                    pricing: None,
                    base_url_override: None,
                    context_window_overridden: None,
                })
                .collect(),
            selected: 0,
            filter: Composer::new(),
            current: None,
            current_provider: None,
        });
        let _ = state.handle_mouse(wheel(MouseAction::ScrollDown));
        match state.modals.top() {
            Some(Modal::ModelPicker { selected, .. }) => assert_eq!(*selected, 1),
            other => panic!("expected model picker, got {other:?}"),
        }

        state.modals.clear();
        let mut artifacts = ArtifactModalState::new(None, false);
        artifacts.artifacts = (0..2)
            .map(|i| NamedArtifactEntry {
                id: format!("a-{i}"),
                scope_id: "s1".to_string(),
                name: format!("artifact-{i}"),
                kind: "text".to_string(),
                artifact_id: format!("blob-{i}"),
                byte_len: 10,
                media_type: "text/plain".to_string(),
                version: 1,
                author: None,
                created_at_ms: 0,
            })
            .collect();
        state.modals.push(Modal::Artifacts(artifacts));
        let effects = state.handle_mouse(wheel(MouseAction::ScrollDown));
        assert!(matches!(
            effects.as_slice(),
            [Effect::LoadArtifactPreview { entry, .. }] if entry.id == "a-1"
        ));
        match state.modals.top() {
            Some(Modal::Artifacts(art)) => assert_eq!(art.selected, 1),
            other => panic!("expected artifact modal, got {other:?}"),
        }
    }

    #[test]
    fn mouse_left_drag_clamps_column_to_transcript_viewport_bounds() {
        let mut state = test_state();
        let cell_id = crate::transcript::CellId::new(1);
        state.transcript_view = SelectionViewport {
            origin_x: 4,
            origin_y: 2,
            width: 6,
            height: 2,
            rows: vec![TranscriptRow {
                line: Line::from("abcdef"),
                cell_id: Some(cell_id),
                line_index: Some(0),
                document_row: 0,
                finalized: true,
            }],
        };
        let anchor = SelectionPoint {
            cell_id,
            line_index: 0,
            char_offset: 2,
        };
        state.selection.begin_drag(anchor);

        // Dragging past the right edge clamps to origin_x + width - 1 (= 9 -> col 5).
        let _ = state.handle_mouse(MouseInput {
            action: MouseAction::Drag(MouseButton::Left),
            column: 50,
            row: 2,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(state.selection.head().map(|p| p.char_offset), Some(5));

        // Dragging left of origin_x clamps to origin_x (= 4 -> col 0).
        let _ = state.handle_mouse(MouseInput {
            action: MouseAction::Drag(MouseButton::Left),
            column: 0,
            row: 2,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(state.selection.head().map(|p| p.char_offset), Some(0));
    }

    #[test]
    fn wheel_acceleration_scales_smoothly_and_resets_after_pause_or_reversal() {
        let mut state = test_state();
        let t0 = Instant::now();
        assert_eq!(state.next_wheel_step_at(true, t0), 3);
        assert_eq!(
            state.next_wheel_step_at(true, t0 + Duration::from_millis(40)),
            5
        );
        assert_eq!(
            state.next_wheel_step_at(true, t0 + Duration::from_millis(80)),
            7
        );
        assert_eq!(
            state.next_wheel_step_at(true, t0 + Duration::from_millis(120)),
            9
        );
        assert_eq!(
            state.next_wheel_step_at(true, t0 + Duration::from_millis(160)),
            11
        );
        assert_eq!(
            state.next_wheel_step_at(true, t0 + Duration::from_millis(200)),
            12
        );
        assert_eq!(
            state.next_wheel_step_at(true, t0 + Duration::from_millis(240)),
            12
        );
        assert_eq!(
            state.next_wheel_step_at(false, t0 + Duration::from_millis(260)),
            3
        );
        assert_eq!(
            state.next_wheel_step_at(false, t0 + Duration::from_millis(500)),
            3
        );
    }
}
