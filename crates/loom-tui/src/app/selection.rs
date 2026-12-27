//! Fullscreen mouse selection and keyboard select-mode transitions.

use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyModifiers};

use crate::action::Action;
use crate::input::{KeyStroke, MouseAction, MouseButton, MouseInput};
use crate::keymap::Context;
use crate::selection::{
    DocumentRow, SelectionPoint, document_rows, extract_text, find_point_index, line_text,
    step_grapheme, word_range,
};
use crate::term::TerminalMode;
use crate::transcript::Transcript;

use super::dispatch::DispatchOutcome;
use super::effects::Effect;
use super::state::AppState;

/// Maximum wheel rows scrolled per mouse wheel event.
const WHEEL_SCROLL_ROWS: usize = 3;
/// Maximum interval between clicks that still counts as a multi-click.
const MULTI_CLICK_INTERVAL: Duration = Duration::from_millis(400);

/// State for detecting double- and triple-clicks at one terminal position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ClickState {
    pub(crate) column: u16,
    pub(crate) row: u16,
    pub(crate) at: Instant,
    pub(crate) count: u8,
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
        if self.terminal_mode != TerminalMode::Fullscreen || !self.modals.is_empty() {
            return Vec::new();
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

    fn scroll_wheel_up(&mut self, column: u16, row: u16) -> Vec<Effect> {
        if self.wheel_targets_side_panel(column, row) {
            if let Some(panel) = self.side_panel.as_mut() {
                panel.transcript.scroll_up(WHEEL_SCROLL_ROWS);
            }
            Vec::new()
        } else if self.transcript_view.contains_cell(column, row) {
            self.transcript.scroll_up(WHEEL_SCROLL_ROWS);
            if self.transcript.viewport_offset() == 0 {
                self.request_history()
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        }
    }

    fn scroll_wheel_down(&mut self, column: u16, row: u16) {
        if self.wheel_targets_side_panel(column, row) {
            if let Some(panel) = self.side_panel.as_mut() {
                panel.transcript.scroll_down(WHEEL_SCROLL_ROWS);
            }
        } else if self.transcript_view.contains_cell(column, row) {
            self.transcript.scroll_down(WHEEL_SCROLL_ROWS);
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
        let count = self.next_click_count(mouse);
        match count {
            2 => self.select_word_at(point),
            3 => self.select_line_at(point),
            _ => self.selection.begin_drag(point),
        }
        Vec::new()
    }

    fn mouse_left_drag(&mut self, mouse: &MouseInput) {
        if !self.selection.is_dragging() || !self.transcript_view.contains_column(mouse.column) {
            return;
        }
        if let Some(point) = self.transcript_view.point_at(mouse.column, mouse.row) {
            self.selection.drag_to(point);
            return;
        }
        match self.transcript_view.row_direction(mouse.row) {
            -1 => {
                self.transcript.scroll_up(1);
                if let Some(point) = self.transcript_view.edge_point(false, mouse.column) {
                    self.selection.drag_to(point);
                }
            }
            1 => {
                self.transcript.scroll_down(1);
                if let Some(point) = self.transcript_view.edge_point(true, mouse.column) {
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
        if self.select_mode.is_active() || !self.mouse_settings.copy_on_select {
            return Vec::new();
        }
        let text = self.selection.text(&self.transcript);
        if text.is_empty() {
            Vec::new()
        } else {
            vec![Effect::CopySelection(text)]
        }
    }

    fn next_click_count(&mut self, mouse: &MouseInput) -> u8 {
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
        if self.terminal_mode != TerminalMode::Fullscreen {
            self.status_hint = Some(
                "transcript selection is only available in fullscreen mode; use terminal selection"
                    .to_string(),
            );
            return Vec::new();
        }
        if self.search.is_active() {
            return Vec::new();
        }
        let cursor = self.transcript_view.first_point().or_else(|| {
            document_rows(&self.transcript)
                .first()
                .map(|row| point_from_row(*row, 0))
        });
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

    pub(crate) fn copy_selection(&mut self) -> Vec<Effect> {
        if self.terminal_mode != TerminalMode::Fullscreen {
            self.status_hint = Some(
                "transcript selection is only available in fullscreen mode; use terminal selection"
                    .to_string(),
            );
            return Vec::new();
        }
        let text = extract_text(&self.transcript, &self.selection);
        if text.is_empty() {
            return Vec::new();
        }
        vec![Effect::CopySelection(text)]
    }

    /// Insert the current fullscreen selection into the composer as a Markdown
    /// blockquote (`> line\n`) and exit selection mode.
    pub(crate) fn quote_selection(&mut self) -> Vec<Effect> {
        if self.terminal_mode != TerminalMode::Fullscreen {
            self.status_hint = Some(
                "transcript selection is only available in fullscreen mode; use terminal selection"
                    .to_string(),
            );
            return Vec::new();
        }
        let text = extract_text(&self.transcript, &self.selection);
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
            KeyCode::Enter if !blocked => self.copy_selection(),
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

    fn move_select_cursor(&mut self, motion: SelectMotion) {
        let rows = document_rows(&self.transcript);
        if rows.is_empty() {
            self.exit_select_mode();
            return;
        }
        let cursor = self.select_mode.cursor();
        let current_index = cursor
            .and_then(|point| find_point_index(&rows, point))
            .unwrap_or(0);
        let current_col = cursor.map(|point| point.char_offset).unwrap_or(0);
        let page = self.page_rows().max(1);
        let (index, col) = match motion {
            SelectMotion::Up => (
                current_index.saturating_sub(1),
                current_col.min(rows[current_index.saturating_sub(1)].char_len),
            ),
            SelectMotion::Down => {
                let next = (current_index + 1).min(rows.len() - 1);
                (next, current_col.min(rows[next].char_len))
            }
            SelectMotion::PageUp => {
                let next = current_index.saturating_sub(page);
                (next, current_col.min(rows[next].char_len))
            }
            SelectMotion::PageDown => {
                let next = (current_index + page).min(rows.len() - 1);
                (next, current_col.min(rows[next].char_len))
            }
            SelectMotion::Top => (0, 0),
            SelectMotion::Bottom => {
                let last = rows.len() - 1;
                (last, rows[last].char_len)
            }
            SelectMotion::Left => {
                let text = row_text(&self.transcript, &rows[current_index]);
                let offset = step_grapheme(&text, current_col, false);
                (current_index, offset)
            }
            SelectMotion::Right => {
                let text = row_text(&self.transcript, &rows[current_index]);
                let offset = step_grapheme(&text, current_col, true);
                (current_index, offset)
            }
        };
        let point = point_from_row(rows[index], col);
        self.select_mode.move_cursor(Some(point));
        self.sync_select_selection();
        if !self.transcript_view.contains_point(point) {
            self.transcript
                .scroll_to_cell_line(point.cell_id, point.line_index);
        }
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

fn point_from_row(row: DocumentRow, char_offset: usize) -> SelectionPoint {
    SelectionPoint {
        cell_id: row.cell_id,
        line_index: row.line_index,
        char_offset,
    }
}

fn point_line_text(transcript: &Transcript, point: SelectionPoint) -> Option<String> {
    transcript
        .cell(point.cell_id)?
        .cached_lines()
        .get(point.line_index)
        .map(line_text)
}

fn row_text(transcript: &Transcript, row: &DocumentRow) -> String {
    transcript
        .cell(row.cell_id)
        .and_then(|cell| cell.cached_lines().get(row.line_index))
        .map(line_text)
        .unwrap_or_default()
}
