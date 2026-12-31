//! Search bar footer and visible-row match highlighting.

use std::collections::{HashMap, HashSet};

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;

use crate::app::AppState;
use crate::search::find_match_ranges;
use crate::theme::Theme;
use crate::transcript::{CellId, TranscriptRow};
use crate::width::display_width;

use super::format::{sanitize_inline, truncate_spans};

const SEARCH_PREFIX: &str = "find: ";

/// Footer line shown in place of the normal status line while search is open.
pub(crate) fn search_footer_line(state: &AppState, width: usize, theme: &Theme) -> Line<'static> {
    let query = sanitize_inline(state.search.query());
    let position = match state.search.selected_position() {
        Some((selected, total)) => format!("[{selected}/{total}]"),
        None => "[0/0]".to_string(),
    };
    let mut spans = vec![
        Span::styled(
            SEARCH_PREFIX.to_string(),
            theme.accent.add_modifier(Modifier::BOLD),
        ),
        Span::styled(query, theme.base),
        Span::styled(format!("  {position}"), theme.footer),
    ];
    if state.history_loading {
        spans.push(Span::styled(
            "  loading history...".to_string(),
            theme.warning,
        ));
    } else if !state.search.query().is_empty()
        && state.search.matches().is_empty()
        && state.history_cursor.is_none()
    {
        spans.push(Span::styled("  no matches".to_string(), theme.dim));
    }
    Line::from(truncate_spans(&spans, width))
}

/// Column of the query cursor within the search footer line.
pub(crate) fn search_footer_cursor(state: &AppState, width: usize) -> Option<usize> {
    if width == 0 {
        return None;
    }
    let query = sanitize_inline(state.search.query());
    let column = display_width(SEARCH_PREFIX) + display_width(&query);
    Some(column.min(width - 1))
}

/// Apply subtle highlight to all matches and emphasized highlight to the current
/// match across the visible transcript rows.
///
/// Matches that wrap across rendered lines are matched against the cell's
/// joined wrapped lines so earlier wrapped occurrences never skew subsequent
/// ordinals or trigger spurious whole-cell highlights. When the current match
/// still lives in hidden content (collapsed tool output or hidden thinking),
/// the whole visible cell is highlighted instead.
pub(crate) fn highlight_rows(rows: &mut [TranscriptRow], state: &AppState, theme: &Theme) {
    let search = &state.search;
    if !search.is_active() || search.query().is_empty() {
        return;
    }
    let query = search.query();
    let case_sensitive = search.case_sensitive();
    let selected = search.selected_match().copied();
    let current_cell = selected.map(|matched| matched.cell_id);
    let current_ordinal = selected.map(|matched| search.ordinal_in_cell(&matched));
    let subtle = theme.warning.add_modifier(Modifier::UNDERLINED);
    let current = theme.selection.add_modifier(Modifier::BOLD);
    let wrap_width =
        (state.transcript.viewport_width() > 0).then_some(state.transcript.viewport_width());

    type LineHighlight = (Vec<(usize, usize)>, Vec<Style>);
    let mut seen_cells: HashSet<CellId> = HashSet::new();
    let mut per_line: HashMap<(CellId, usize), LineHighlight> = HashMap::new();
    let mut current_hidden = false;

    for row in rows.iter() {
        let Some(cell_id) = row.cell_id else {
            continue;
        };
        if !seen_cells.insert(cell_id) {
            continue;
        }
        let Some(cell) = state.transcript.cell(cell_id) else {
            continue;
        };
        let cached = cell.cached_lines();
        if cached.is_empty() {
            continue;
        }
        let is_current_cell = Some(cell_id) == current_cell;
        let matches = find_matches_across_lines(cached, query, case_sensitive, wrap_width);
        if is_current_cell && current_ordinal.unwrap_or(0) >= matches.len() {
            current_hidden = true;
        }
        for (ordinal, slices) in matches.into_iter().enumerate() {
            let style = if is_current_cell && Some(ordinal) == current_ordinal {
                current
            } else {
                subtle
            };
            for (line_idx, start, end) in slices {
                let entry = per_line.entry((cell_id, line_idx)).or_default();
                entry.0.push((start, end));
                entry.1.push(style);
            }
        }
    }

    for row in rows.iter_mut() {
        let Some(cell_id) = row.cell_id else {
            continue;
        };
        let is_current_cell = Some(cell_id) == current_cell;
        if is_current_cell && current_hidden {
            highlight_whole_line(&mut row.line, current);
            continue;
        }
        if let Some(line_idx) = row.line_index
            && let Some((ranges, styles)) = per_line.get(&(cell_id, line_idx))
        {
            row.line = highlight_line_ranges(&row.line, ranges, styles);
            continue;
        }
        let has_cached = state
            .transcript
            .cell(cell_id)
            .is_some_and(|cell| !cell.cached_lines().is_empty());
        if has_cached {
            continue;
        }
        let text = line_text(&row.line);
        let ranges = find_match_ranges(&text, query, case_sensitive);
        if !ranges.is_empty() {
            let styles = vec![subtle; ranges.len()];
            row.line = highlight_line_ranges(&row.line, &ranges, &styles);
        }
    }
}

/// Locate the rendered line index containing the start of the
/// `ordinal_in_cell`-th visible match of `query` within a cell's rendered lines.
///
/// Returns `None` when the match is hidden (for example in collapsed tool
/// output or hidden thinking).
pub(crate) fn rendered_match_line(
    lines: &[Line<'_>],
    wrap_width: Option<usize>,
    query: &str,
    case_sensitive: bool,
    ordinal_in_cell: usize,
) -> Option<usize> {
    let matches = find_matches_across_lines(lines, query, case_sensitive, wrap_width);
    matches
        .get(ordinal_in_cell)
        .and_then(|slices| slices.first().map(|(line_idx, ..)| *line_idx))
}

enum MatchUnit {
    Char {
        ch: char,
        line: usize,
        char_idx: usize,
    },
    WrapBreak,
    HardBreak,
}

fn find_matches_across_lines(
    lines: &[Line<'_>],
    query: &str,
    case_sensitive: bool,
    wrap_width: Option<usize>,
) -> Vec<Vec<(usize, usize, usize)>> {
    if query.is_empty() || lines.is_empty() {
        return Vec::new();
    }
    let q: Vec<char> = if case_sensitive {
        query.chars().collect()
    } else {
        query.chars().flat_map(char::to_lowercase).collect()
    };
    if q.is_empty() {
        return Vec::new();
    }
    let line_texts: Vec<String> = lines.iter().map(line_text).collect();
    let mut units: Vec<MatchUnit> = Vec::new();
    for (line_idx, text) in line_texts.iter().enumerate() {
        for (char_idx, ch) in text.chars().enumerate() {
            if case_sensitive {
                units.push(MatchUnit::Char {
                    ch,
                    line: line_idx,
                    char_idx,
                });
            } else {
                for lowered in ch.to_lowercase() {
                    units.push(MatchUnit::Char {
                        ch: lowered,
                        line: line_idx,
                        char_idx,
                    });
                }
            }
        }
        if line_idx + 1 < line_texts.len() {
            let next_text = &line_texts[line_idx + 1];
            if text.is_empty() || next_text.is_empty() {
                units.push(MatchUnit::HardBreak);
            } else if let Some(vp_w) = wrap_width {
                let cur_w = display_width(text);
                let next_first_w = next_text.split_whitespace().next().map_or(0, display_width);
                if cur_w + 1 + next_first_w > vp_w {
                    units.push(MatchUnit::WrapBreak);
                } else {
                    units.push(MatchUnit::HardBreak);
                }
            } else {
                units.push(MatchUnit::WrapBreak);
            }
        }
    }

    let mut matches: Vec<Vec<(usize, usize, usize)>> = Vec::new();
    let mut start = 0usize;
    while start < units.len() {
        let MatchUnit::Char { ch, .. } = units[start] else {
            start += 1;
            continue;
        };
        if ch != q[0] {
            start += 1;
            continue;
        }
        let mut ui = start;
        let mut qi = 0usize;
        let mut after_wrap = false;
        let mut matched_chars: Vec<(usize, usize)> = Vec::with_capacity(q.len());
        while qi < q.len() && ui < units.len() {
            match units[ui] {
                MatchUnit::Char { ch, line, char_idx } => {
                    if after_wrap && ch == ' ' && q[qi] != ' ' {
                        ui += 1;
                        continue;
                    }
                    after_wrap = false;
                    if ch == q[qi] {
                        matched_chars.push((line, char_idx));
                        ui += 1;
                        qi += 1;
                    } else {
                        break;
                    }
                }
                MatchUnit::WrapBreak => {
                    if q[qi] == ' ' {
                        ui += 1;
                        qi += 1;
                    } else {
                        ui += 1;
                    }
                    after_wrap = true;
                }
                MatchUnit::HardBreak => break,
            }
        }
        if qi == q.len() && !matched_chars.is_empty() {
            let mut slices: Vec<(usize, usize, usize)> = Vec::new();
            for (line, char_idx) in matched_chars {
                if let Some((last_line, _, last_end)) = slices.last_mut()
                    && *last_line == line
                {
                    *last_end = (*last_end).max(char_idx + 1);
                } else {
                    slices.push((line, char_idx, char_idx + 1));
                }
            }
            for (line, s, e) in &mut slices {
                let (snapped_s, snapped_e) = snap_range_to_graphemes(&line_texts[*line], *s, *e);
                *s = snapped_s;
                *e = snapped_e;
            }
            matches.push(slices);
            start = ui;
        } else {
            start += 1;
        }
    }
    matches
}

fn snap_range_to_graphemes(text: &str, start: usize, end: usize) -> (usize, usize) {
    let mut char_cursor = 0usize;
    let mut snap_start = start;
    let mut snap_end = end;
    for (_, grapheme) in text.grapheme_indices(true) {
        let g_start = char_cursor;
        let g_end = char_cursor + grapheme.chars().count();
        if start >= g_start && start < g_end {
            snap_start = g_start;
        }
        if end > g_start && end <= g_end {
            snap_end = g_end;
        }
        char_cursor = g_end;
    }
    (snap_start, snap_end.max(snap_start + 1))
}

fn line_text(line: &Line<'_>) -> String {
    let mut text = String::new();
    for span in &line.spans {
        text.push_str(span.content.as_ref());
    }
    text
}

fn highlight_whole_line(line: &mut Line<'static>, style: Style) {
    for span in &mut line.spans {
        span.style = span.style.patch(style);
    }
}

fn highlight_line_ranges(
    line: &Line<'static>,
    ranges: &[(usize, usize)],
    styles: &[Style],
) -> Line<'static> {
    let mut out: Vec<Span<'static>> = Vec::new();
    let mut pending = String::new();
    let mut pending_style: Option<Style> = None;
    let mut char_cursor = 0usize;
    let mut range_index = 0usize;
    for span in &line.spans {
        for ch in span.content.chars() {
            while range_index < ranges.len() && ranges[range_index].1 <= char_cursor {
                range_index += 1;
            }
            let highlight = ranges
                .get(range_index)
                .filter(|(start, end)| char_cursor >= *start && char_cursor < *end)
                .map(|_| styles.get(range_index).copied().unwrap_or_default());
            let style = match highlight {
                Some(highlight) => span.style.patch(highlight),
                None => span.style,
            };
            if pending_style == Some(style) {
                pending.push(ch);
            } else {
                if let Some(previous) = pending_style
                    && !pending.is_empty()
                {
                    out.push(Span::styled(std::mem::take(&mut pending), previous));
                }
                pending_style = Some(style);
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
    use crate::transcript::Transcript;
    use loom_app_client::{Message, SessionInfo, SessionStatus, Snapshot, SnapshotMessage};

    fn state_with_text(text: &str, width: usize) -> AppState {
        let snap = Snapshot {
            session_id: "s-search".to_string(),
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
            messages: vec![SnapshotMessage {
                entry_id: None,
                message: Message::user(text),
            }],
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
        };
        let mut state = AppState::from_snapshot(&snap);
        let _ = state
            .transcript
            .render_rows(width, 20, &Theme::dark(), Default::default());
        state
    }

    #[test]
    fn wrapped_match_preserves_subsequent_ordinals_and_avoids_whole_cell_highlight() {
        let lines = vec![Line::from("xxhell"), Line::from("o yy hello")];
        assert_eq!(
            rendered_match_line(&lines, None, "hello", false, 0),
            Some(0)
        );
        assert_eq!(
            rendered_match_line(&lines, None, "hello", false, 1),
            Some(1)
        );

        let theme = Theme::dark();
        let mut state = state_with_text("xxhello hello", 8);
        state.search.open();
        state.search.set_query("hello");
        state.search.recompute(&state.transcript, true);
        assert_eq!(state.search.match_count(), 2);
        state.search.select_index(1);
        let mut rows = state
            .transcript
            .render_rows(8, 20, &theme, Default::default());
        highlight_rows(&mut rows, &state, &theme);
        // Whole-cell highlight would bold every span on row 0; only the second
        // match should receive the bold selection style.
        let row0_has_selection = rows[0]
            .line
            .spans
            .iter()
            .any(|s| s.style.bg == theme.selection.bg);
        assert!(
            !row0_has_selection,
            "row 0 should not be whole-cell highlighted: {:?}",
            rows[0].line
        );
        let _ = Transcript::new();
    }

    #[test]
    fn word_wrapped_match_spans_line_boundary() {
        let lines = vec![Line::from("hello"), Line::from("world")];
        let matches = find_matches_across_lines(&lines, "hello world", false, Some(8));
        assert_eq!(matches, vec![vec![(0, 0, 5), (1, 0, 5)]]);

        let indented = vec![
            Line::from("› xxhell"),
            Line::from("  o"),
            Line::from("  hello"),
        ];
        let matches = find_matches_across_lines(&indented, "hello", false, Some(8));
        assert_eq!(matches, vec![vec![(0, 4, 8), (1, 2, 3)], vec![(2, 2, 7)]]);
    }

    #[test]
    fn short_hard_newlines_do_not_form_false_wrapped_matches() {
        let lines = vec![Line::from("a"), Line::from("b"), Line::from("ab")];
        let matches = find_matches_across_lines(&lines, "ab", false, Some(40));
        assert_eq!(matches, vec![vec![(2, 0, 2)]]);
        assert_eq!(
            rendered_match_line(&lines, Some(40), "ab", false, 0),
            Some(2)
        );
    }
}
