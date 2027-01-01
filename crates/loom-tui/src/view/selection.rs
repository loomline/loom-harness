//! Fullscreen transcript selection and select-mode cursor highlighting.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::app::AppState;
use crate::selection::{line_char_len, line_text, row_selection_range, step_grapheme};
use crate::theme::Theme;
use crate::transcript::TranscriptRow;

/// Patch selection backgrounds and the select-mode cursor onto visible rows.
///
/// Called after search highlighting so selected text stays visible over
/// search matches while preserving the search match modifiers.
pub(crate) fn highlight_rows(rows: &mut [TranscriptRow], state: &AppState, theme: &Theme) {
    if !state.has_fullscreen_transcript() {
        return;
    }
    let selection_active = !state.selection.is_empty();
    let cursor = state
        .select_mode
        .is_active()
        .then(|| state.select_mode.cursor())
        .flatten();
    if !selection_active && cursor.is_none() {
        return;
    }

    let selection_style = theme.selection;
    let cursor_style = theme
        .accent
        .add_modifier(Modifier::REVERSED | Modifier::BOLD);
    for row in rows.iter_mut() {
        let (Some(cell_id), Some(line_index)) = (row.cell_id, row.line_index) else {
            continue;
        };
        let text = line_text(&row.line);
        let line_len = line_char_len(&row.line);
        if selection_active
            && let Some((from, to)) = row_selection_range(
                &state.transcript,
                &state.selection,
                cell_id,
                line_index,
                line_len,
            )
        {
            row.line = patch_line_range(&row.line, from, to, selection_style);
        }
        if let Some(point) = cursor
            && point.cell_id == cell_id
            && point.line_index == line_index
        {
            let from = point.char_offset.min(line_len);
            if from < line_len {
                let to = step_grapheme(&text, from, true).max(from + 1);
                row.line = patch_line_range(&row.line, from, to, cursor_style);
            }
        }
    }
}

fn patch_line_range(line: &Line<'static>, from: usize, to: usize, style: Style) -> Line<'static> {
    if from >= to {
        return line.clone();
    }
    let mut out: Vec<Span<'static>> = Vec::new();
    let mut pending = String::new();
    let mut pending_style: Option<Style> = None;
    let mut char_cursor = 0usize;
    for span in &line.spans {
        for ch in span.content.chars() {
            let next = span
                .style
                .patch(if char_cursor >= from && char_cursor < to {
                    style
                } else {
                    Style::default()
                });
            if pending_style == Some(next) {
                pending.push(ch);
            } else {
                if let Some(previous) = pending_style
                    && !pending.is_empty()
                {
                    out.push(Span::styled(std::mem::take(&mut pending), previous));
                }
                pending_style = Some(next);
                pending.push(ch);
            }
            char_cursor += 1;
        }
    }
    if let Some(previous) = pending_style
        && !pending.is_empty()
    {
        out.push(Span::styled(pending, previous));
    }
    let mut highlighted = Line::from(out);
    highlighted.style = line.style;
    highlighted.alignment = line.alignment;
    highlighted
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::term::TerminalMode;
    use crate::transcript::CellId;
    use loom_app_client::{SessionInfo, SessionStatus, Snapshot};

    #[test]
    fn highlight_rows_applies_in_inline_transcript_pager_mode() {
        let theme = Theme::dark();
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
        state.terminal_mode = TerminalMode::Inline;
        state.transcript_pager_active = true;
        let point = crate::selection::SelectionPoint {
            cell_id: CellId::new(1),
            line_index: 0,
            char_offset: 0,
        };
        state.select_mode.enter(Some(point));
        let mut rows = vec![TranscriptRow {
            line: Line::from("hello"),
            cell_id: Some(CellId::new(1)),
            line_index: Some(0),
            document_row: 0,
            finalized: true,
        }];
        highlight_rows(&mut rows, &state, &theme);
        assert!(
            rows[0].line.spans[0]
                .style
                .add_modifier
                .contains(Modifier::REVERSED),
            "expected select-mode cursor highlight in inline pager: {:?}",
            rows[0].line.spans
        );
    }
}
