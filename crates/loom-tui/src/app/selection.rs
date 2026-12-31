//! Fullscreen keyboard select-mode transitions and transcript navigation.

use crossterm::event::{KeyCode, KeyModifiers};

use crate::action::Action;
use crate::input::KeyStroke;
use crate::keymap::Context;
use crate::selection::{SelectionPoint, extract_text, line_text, step_grapheme};
use crate::transcript::Transcript;

use super::dispatch::DispatchOutcome;
use super::effects::Effect;
use super::state::AppState;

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
        self.show_flash("Copied!", false);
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
                self.show_flash("Copied!", false);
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

pub(super) fn point_line_text(transcript: &Transcript, point: SelectionPoint) -> Option<String> {
    transcript
        .cell(point.cell_id)?
        .cached_lines()
        .get(point.line_index)
        .map(line_text)
}

#[cfg(test)]
#[path = "selection_tests.rs"]
mod tests;
