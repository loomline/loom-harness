//! Search bar footer and visible-row match highlighting.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::app::AppState;
use crate::search::find_match_ranges;
use crate::theme::Theme;
use crate::transcript::TranscriptRow;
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
/// When the current match lives in hidden content (collapsed tool output or
/// hidden thinking), the whole visible cell is highlighted instead so the
/// selected cell remains identifiable.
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

    // Map rendered occurrence order within the current cell so only the
    // selected occurrence gets the emphasized style when several matches share
    // one cell.
    let mut line_offsets: Vec<usize> = Vec::new();
    let mut rendered_total = 0usize;
    if let Some(cell_id) = current_cell
        && let Some(cell) = state.transcript.cell(cell_id)
    {
        for line in cell.cached_lines() {
            line_offsets.push(rendered_total);
            let text = line_text(line);
            rendered_total += find_match_ranges(&text, query, case_sensitive).len();
        }
    }
    let current_hidden = selected.is_some()
        && current_cell.is_some()
        && current_ordinal.unwrap_or(0) >= rendered_total;

    for row in rows.iter_mut() {
        let Some(cell_id) = row.cell_id else {
            continue;
        };
        let is_current_cell = Some(cell_id) == current_cell;
        if is_current_cell && current_hidden {
            highlight_whole_line(&mut row.line, current);
            continue;
        }
        let text = line_text(&row.line);
        let ranges = find_match_ranges(&text, query, case_sensitive);
        if ranges.is_empty() {
            continue;
        }
        let offset = if is_current_cell {
            row.line_index
                .and_then(|index| line_offsets.get(index).copied())
                .unwrap_or(0)
        } else {
            0
        };
        let styles: Vec<Style> = (0..ranges.len())
            .map(|occurrence| {
                if is_current_cell && offset + occurrence == current_ordinal.unwrap_or(usize::MAX) {
                    current
                } else {
                    subtle
                }
            })
            .collect();
        row.line = highlight_line_ranges(&row.line, &ranges, &styles);
    }
}

/// Locate the rendered line index containing the `ordinal_in_cell`-th visible
/// match of `query` within a cell's rendered lines.
///
/// Returns `None` when the match is hidden (for example in collapsed tool
/// output or hidden thinking) or spans a line-wrap boundary.
pub(crate) fn rendered_match_line(
    lines: &[Line<'_>],
    query: &str,
    case_sensitive: bool,
    ordinal_in_cell: usize,
) -> Option<usize> {
    let mut seen = 0usize;
    for (index, line) in lines.iter().enumerate() {
        let text = line_text(line);
        let count = find_match_ranges(&text, query, case_sensitive).len();
        if ordinal_in_cell < seen + count {
            return Some(index);
        }
        seen += count;
    }
    None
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
