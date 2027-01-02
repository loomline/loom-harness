//! Code block, table, and prefixed-line layout helpers for Markdown rendering.

use pulldown_cmark::Alignment;
use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::highlight::{StreamingCodeHighlighter, highlight_code};
use crate::theme::Theme;
use crate::width::{display_width, wrap_line};

use super::mermaid::MERMAID_DIAGRAM_LANG;

pub(super) const CODE_PADDING: &str = "  ";
pub(super) const QUOTE_MARKER: &str = "│ ";
pub(super) const RULE_CHAR: &str = "─";

pub(super) struct CodeBuf {
    pub(super) language: Option<String>,
    pub(super) text: String,
}

pub(super) struct TableRow {
    pub(super) header: bool,
    pub(super) cells: Vec<Vec<Span<'static>>>,
}

pub(super) struct TableState {
    pub(super) rows: Vec<TableRow>,
    pub(super) current_row: Vec<Vec<Span<'static>>>,
    pub(super) in_head: bool,
    pub(super) columns: usize,
    pub(super) alignments: Vec<Alignment>,
}

pub(super) fn spans_width(spans: &[Span<'_>]) -> usize {
    spans
        .iter()
        .map(|span| display_width(span.content.as_ref()))
        .sum()
}

pub(super) fn emit_code_block(
    out: &mut Vec<Line<'static>>,
    code: &CodeBuf,
    quote_depth: usize,
    width: usize,
    theme: &Theme,
    streaming: Option<&mut StreamingCodeHighlighter>,
) {
    let raw = code.text.strip_suffix('\n').unwrap_or(&code.text);
    let quote = QUOTE_MARKER.repeat(quote_depth);
    if code.language.as_deref() == Some(MERMAID_DIAGRAM_LANG) {
        let prefix_style = theme.dim;
        for line in raw.split('\n') {
            let styled = vec![Span::styled(line.to_string(), theme.base)];
            out.extend(emit_prefixed(styled, &quote, &quote, prefix_style, width));
        }
        return;
    }
    if let Some(highlighter) = streaming {
        let highlighted = highlighter.highlight(raw, code.language.as_deref(), theme);
        for line in highlighted {
            emit_code_line(out, line.clone(), &quote, width, theme);
        }
        return;
    }
    let highlight_lines = highlight_code(raw, code.language.as_deref(), theme);
    for line in highlight_lines {
        emit_code_line(out, line, &quote, width, theme);
    }
}

fn emit_code_line(
    out: &mut Vec<Line<'static>>,
    line: Line<'static>,
    quote: &str,
    width: usize,
    theme: &Theme,
) {
    let width = width.max(1);
    let quote_width = display_width(quote);
    let prefix_width = quote_width + CODE_PADDING.len();
    let mut spans = Vec::new();
    if !quote.is_empty() {
        spans.push(Span::styled(quote.to_string(), theme.dim));
    }
    spans.push(Span::styled(CODE_PADDING.to_string(), theme.code_block));

    if prefix_width >= width {
        let mut all = spans;
        all.extend(line.spans);
        let wrapped = wrap_line(Line::from(all).style(theme.code_block), width);
        out.extend(wrapped);
        return;
    }
    let mut content = line;
    content.style = theme.code_block;
    let rows = wrap_line(content, width - prefix_width);
    for row in rows {
        let mut row_spans = spans.clone();
        row_spans.extend(row.spans);
        let mut new_line = Line::from(row_spans);
        new_line.style = theme.code_block;
        new_line.alignment = row.alignment;
        out.push(new_line);
    }
}

fn align_cell_spans(
    cell: Vec<Span<'static>>,
    col_width: usize,
    alignment: Alignment,
) -> Vec<Span<'static>> {
    let cell_width = spans_width(&cell);
    let pad = col_width.saturating_sub(cell_width);
    if pad == 0 {
        return cell;
    }
    let (left, right) = match alignment {
        Alignment::None | Alignment::Left => (0, pad),
        Alignment::Right => (pad, 0),
        Alignment::Center => (pad / 2, pad - pad / 2),
    };
    let mut out = Vec::with_capacity(cell.len() + 2);
    if left > 0 {
        out.push(Span::raw(" ".repeat(left)));
    }
    out.extend(cell);
    if right > 0 {
        out.push(Span::raw(" ".repeat(right)));
    }
    out
}

/// Shrink column widths proportionally to fit `available` cells while keeping
/// narrow columns intact and enforcing a minimum floor when space permits.
fn allocate_proportional_widths(natural: &[usize], available: usize, min_col: usize) -> Vec<usize> {
    let cols = natural.len();
    if cols == 0 {
        return Vec::new();
    }
    let total_nat: usize = natural.iter().sum();
    if total_nat <= available {
        return natural.to_vec();
    }
    let floor = min_col.min(available / cols).max(1);
    let mut widths: Vec<usize> = natural.iter().map(|&w| w.min(floor).max(1)).collect();
    let used: usize = widths.iter().sum();
    if used >= available {
        // Extremely tight budget: ensure sum fits without going below 1.
        widths = vec![(available / cols).max(1); cols];
        let mut rem = available.saturating_sub(widths.iter().sum::<usize>());
        for w in &mut widths {
            if rem == 0 {
                break;
            }
            *w += 1;
            rem -= 1;
        }
        return widths;
    }

    let mut remaining = available - used;
    let demands: Vec<usize> = natural
        .iter()
        .zip(widths.iter())
        .map(|(&nat, &cur)| nat.saturating_sub(cur))
        .collect();
    let total_demand: usize = demands.iter().sum();
    if total_demand == 0 {
        return widths;
    }

    let mut remainders: Vec<(usize, usize)> = Vec::with_capacity(cols);
    let mut distributed = 0usize;
    for (idx, &demand) in demands.iter().enumerate() {
        if demand == 0 {
            continue;
        }
        let numer = remaining.saturating_mul(demand);
        let share = (numer / total_demand).min(demand);
        widths[idx] += share;
        distributed += share;
        if widths[idx] < natural[idx] {
            remainders.push((numer % total_demand, idx));
        }
    }
    remaining = remaining.saturating_sub(distributed);
    remainders.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    while remaining > 0 {
        let mut progressed = false;
        for &(_, idx) in &remainders {
            if remaining == 0 {
                break;
            }
            if widths[idx] < natural[idx] {
                widths[idx] += 1;
                remaining -= 1;
                progressed = true;
            }
        }
        if !progressed {
            break;
        }
    }
    widths
}

pub(super) fn emit_table(
    out: &mut Vec<Line<'static>>,
    table: &TableState,
    width: usize,
    theme: &Theme,
) {
    let cols = table
        .rows
        .iter()
        .map(|row| row.cells.len())
        .max()
        .unwrap_or(0)
        .max(table.columns);
    if cols == 0 {
        return;
    }
    let mut col_widths = vec![0usize; cols];
    for row in &table.rows {
        for (index, cell) in row.cells.iter().enumerate() {
            let width = spans_width(cell);
            if width > col_widths[index] {
                col_widths[index] = width;
            }
        }
    }
    let gap = 2usize;
    let total: usize = col_widths.iter().sum::<usize>() + gap * cols.saturating_sub(1);
    let width = width.max(1);
    const MIN_COLUMN_WIDTH: usize = 8;
    const MIN_SHRUNK_WIDTH: usize = 6;
    if total <= width {
        for (row_index, row) in table.rows.iter().enumerate() {
            let mut spans = Vec::new();
            for (col, col_width) in col_widths.iter().enumerate() {
                if col > 0 {
                    spans.push(Span::raw(" ".repeat(gap)));
                }
                let alignment = table
                    .alignments
                    .get(col)
                    .copied()
                    .unwrap_or(Alignment::None);
                let cell = row.cells.get(col).cloned().unwrap_or_default();
                spans.extend(align_cell_spans(cell, *col_width, alignment));
            }
            out.push(Line::from(spans));
            let last_header = row.header
                && table
                    .rows
                    .get(row_index + 1)
                    .is_none_or(|next| !next.header);
            if last_header {
                let mut sep = Vec::new();
                for (col, col_width) in col_widths.iter().enumerate() {
                    if col > 0 {
                        sep.push(Span::styled(" ".repeat(gap), theme.dim));
                    }
                    sep.push(Span::styled(RULE_CHAR.repeat(*col_width), theme.dim));
                }
                out.push(Line::from(sep));
            }
        }
    } else if cols >= 2 && width < cols.saturating_mul(MIN_COLUMN_WIDTH) {
        // Transpose narrow tables into readable `Header: Value` record blocks
        // separated by dim rules instead of crushing columns vertically.
        let header_row = table.rows.iter().find(|row| row.header);
        let body_rows: Vec<&TableRow> = table.rows.iter().filter(|row| !row.header).collect();
        if body_rows.is_empty() {
            for row in &table.rows {
                for col in 0..cols {
                    let mut spans = Vec::new();
                    if let Some(cell) = row.cells.get(col)
                        && !cell.is_empty()
                    {
                        spans.extend(cell.iter().cloned());
                    } else {
                        spans.push(Span::styled(format!("Column {}", col + 1), theme.accent));
                    }
                    out.extend(wrap_line(Line::from(spans), width));
                }
            }
        } else {
            let rule_len = width.clamp(1, 24);
            for (record_idx, row) in body_rows.iter().enumerate() {
                if record_idx > 0 {
                    out.push(
                        Line::from(Span::styled(RULE_CHAR.repeat(rule_len), theme.dim))
                            .style(theme.dim),
                    );
                }
                for col in 0..cols {
                    let mut spans = Vec::new();
                    if let Some(header) = header_row
                        && let Some(hcell) = header.cells.get(col)
                        && !hcell.is_empty()
                    {
                        spans.extend(hcell.iter().cloned());
                    } else {
                        spans.push(Span::styled(format!("Column {}", col + 1), theme.accent));
                    }
                    spans.push(Span::styled(": ".to_string(), theme.dim));
                    if let Some(cell) = row.cells.get(col) {
                        spans.extend(cell.iter().cloned());
                    }
                    out.extend(wrap_line(Line::from(spans), width));
                }
            }
        }
    } else {
        // Medium-width overflow: shrink columns proportionally and wrap each
        // cell independently inside its column budget with aligned padding.
        let sep_count = cols.saturating_sub(1);
        let sep = if cols
            .saturating_mul(MIN_SHRUNK_WIDTH)
            .saturating_add(sep_count.saturating_mul(3))
            <= width
        {
            " | "
        } else if cols.saturating_add(sep_count) <= width {
            "|"
        } else {
            ""
        };
        let sep_width = sep.len();
        let available = width.saturating_sub(sep_width.saturating_mul(sep_count));
        let shrunk_widths = allocate_proportional_widths(&col_widths, available, MIN_SHRUNK_WIDTH);

        for (row_index, row) in table.rows.iter().enumerate() {
            let wrapped_cols: Vec<Vec<Line<'static>>> = (0..cols)
                .map(|col| {
                    let cell = row.cells.get(col).cloned().unwrap_or_default();
                    wrap_line(Line::from(cell), shrunk_widths[col].max(1))
                })
                .collect();
            let row_height = wrapped_cols.iter().map(Vec::len).max().unwrap_or(1);

            for line_idx in 0..row_height {
                let mut spans = Vec::new();
                for col in 0..cols {
                    if col > 0 && !sep.is_empty() {
                        spans.push(Span::styled(sep.to_string(), theme.dim));
                    }
                    let alignment = table
                        .alignments
                        .get(col)
                        .copied()
                        .unwrap_or(Alignment::None);
                    let cell_spans = wrapped_cols[col]
                        .get(line_idx)
                        .map(|line| line.spans.clone())
                        .unwrap_or_default();
                    spans.extend(align_cell_spans(cell_spans, shrunk_widths[col], alignment));
                }
                out.push(Line::from(spans));
            }
            let last_header = row.header
                && table
                    .rows
                    .get(row_index + 1)
                    .is_none_or(|next| !next.header);
            if last_header {
                let rule =
                    Line::from(Span::styled(RULE_CHAR.repeat(width), theme.dim)).style(theme.dim);
                out.push(rule);
            }
        }
    }
}

pub(super) fn emit_prefixed(
    spans: Vec<Span<'static>>,
    first_prefix: &str,
    cont_prefix: &str,
    prefix_style: Style,
    width: usize,
) -> Vec<Line<'static>> {
    let width = width.max(1);
    let prefix_width = display_width(first_prefix).max(display_width(cont_prefix));
    if first_prefix.is_empty() && cont_prefix.is_empty() {
        return wrap_line(Line::from(spans), width);
    }
    if prefix_width >= width {
        let mut all = Vec::new();
        if !first_prefix.is_empty() {
            all.push(Span::styled(first_prefix.to_string(), prefix_style));
        }
        all.extend(spans);
        return wrap_line(Line::from(all), width);
    }
    let rows = wrap_line(Line::from(spans), width - prefix_width);
    rows.into_iter()
        .enumerate()
        .map(|(index, row)| {
            let prefix = if index == 0 {
                first_prefix
            } else {
                cont_prefix
            };
            let mut new_spans = Vec::new();
            if !prefix.is_empty() {
                new_spans.push(Span::styled(prefix.to_string(), prefix_style));
            }
            new_spans.extend(row.spans);
            let mut line = Line::from(new_spans);
            line.style = row.style;
            line.alignment = row.alignment;
            line
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::markdown::render_markdown;

    fn lines_text(lines: &[Line<'static>]) -> String {
        lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn table_respects_left_center_and_right_alignment_when_fitting() {
        let theme = Theme::dark();
        let md = "| L | C | R |\n| :--- | :---: | ---: |\n| a | b | c |\n| alpha | beta | gamma |";
        let lines = render_markdown(md, 40, &theme);
        assert_eq!(
            lines_text(&lines),
            "L       C        R\n\
             ─────  ────  ─────\n\
             a       b        c\n\
             alpha  beta  gamma"
        );
    }

    #[test]
    fn table_medium_overflow_shrinks_proportionally_and_wraps_cells_independently() {
        let theme = Theme::dark();
        // Narrow ID column stays compact while wide description wraps cleanly inside its column.
        let md = "| ID | Description |\n| --- | --- |\n| 1 | alpha beta gamma delta |";
        let lines = render_markdown(md, 20, &theme);
        let text = lines_text(&lines);
        assert!(text.contains("ID | Description"), "{text}");
        assert!(text.contains("1  | alpha beta"), "{text}");
        assert!(text.contains("   | gamma delta"), "{text}");
        for line in &lines {
            assert!(spans_width(&line.spans) <= 20, "overflowed line: {text}");
        }
    }

    #[test]
    fn proportional_allocator_preserves_narrow_columns_and_bounds_sum() {
        let widths = allocate_proportional_widths(&[2, 34], 22, 6);
        assert_eq!(widths, vec![2, 20]);

        let balanced = allocate_proportional_widths(&[12, 13], 13, 6);
        assert_eq!(balanced.iter().sum::<usize>(), 13);
        assert_eq!(balanced, vec![6, 7]);
    }
}
