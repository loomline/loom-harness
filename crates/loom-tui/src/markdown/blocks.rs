//! Code block, table, and prefixed-line layout helpers for Markdown rendering.

use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::highlight::highlight_code;
use crate::theme::Theme;
use crate::width::{display_width, wrap_line};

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
) {
    let raw = code.text.strip_suffix('\n').unwrap_or(&code.text);
    let highlight_lines = highlight_code(raw, code.language.as_deref(), theme);
    let quote = QUOTE_MARKER.repeat(quote_depth);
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
    if total <= width {
        for (row_index, row) in table.rows.iter().enumerate() {
            let mut spans = Vec::new();
            for (col, col_width) in col_widths.iter().enumerate() {
                if col > 0 {
                    spans.push(Span::raw(" ".repeat(gap)));
                }
                let cell = row.cells.get(col);
                let cell_width = cell.map_or(0, |cell| spans_width(cell));
                if let Some(cell) = cell {
                    spans.extend(cell.iter().cloned());
                }
                let pad = col_width.saturating_sub(cell_width);
                if pad > 0 {
                    spans.push(Span::raw(" ".repeat(pad)));
                }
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
        for (row_index, row) in table.rows.iter().enumerate() {
            let mut spans = Vec::new();
            for col in 0..cols {
                if col > 0 {
                    spans.push(Span::styled(" | ".to_string(), theme.dim));
                }
                if let Some(cell) = row.cells.get(col) {
                    spans.extend(cell.iter().cloned());
                }
            }
            out.extend(wrap_line(Line::from(spans), width));
            let last_header = row.header
                && table
                    .rows
                    .get(row_index + 1)
                    .is_none_or(|next| !next.header);
            if last_header {
                let sep =
                    Line::from(Span::styled(RULE_CHAR.repeat(width), theme.dim)).style(theme.dim);
                out.push(sep);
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
