//! Word-boundary soft-wrapping layout, hit-testing, and styled rendering for
//! [`super::Editor`].

use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::theme::Theme;
use crate::width::display_width;

use super::Atom;

/// Kind of a laid-out cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutCellKind {
    /// A text grapheme.
    Text,
    /// A paste placeholder label.
    Paste,
    /// A typed mention atom.
    Mention,
}

/// One cell in a visual row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayoutCell {
    /// Atom index this cell belongs to.
    pub atom: usize,
    /// Rendered text (one grapheme or a paste label).
    pub text: String,
    /// Cell width via [`display_width`].
    pub width: usize,
    /// Whether the cell is text, a paste label, or a mention atom.
    pub kind: LayoutCellKind,
}

/// One visual row produced by soft wrapping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayoutRow {
    /// Cells left to right.
    pub cells: Vec<LayoutCell>,
}

/// Result of wrapping the editor at a given cell width.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorLayout {
    /// Visual rows; always contains at least one row.
    pub rows: Vec<LayoutRow>,
    /// Cursor position for every cursor index (`0..=atoms.len()`), capped to
    /// the last visible cell column of the layout width.
    pub cursor_positions: Vec<(usize, usize)>,
}

/// Rendered composer lines plus the cursor's visual position.
#[derive(Debug, Clone)]
pub struct ComposerRender {
    /// One line per visual row.
    pub lines: Vec<Line<'static>>,
    /// Zero-based visual row of the cursor.
    pub cursor_row: u16,
    /// Zero-based cell column of the cursor.
    pub cursor_col: u16,
}

/// True for CJK ideographs, kana, hangul, and fullwidth forms where wrapping
/// between adjacent characters is idiomatic.
pub(super) fn is_cjk_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0x1100..=0x115F
            | 0x2E80..=0x303E
            | 0x3040..=0x30FF
            | 0x3130..=0x318F
            | 0x3200..=0x33FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xA960..=0xA97F
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6F
            | 0xFF01..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x20000..=0x2FFFD
            | 0x30000..=0x3FFFD
    )
}

fn cell_is_whitespace(cell: &LayoutCell) -> bool {
    cell.kind == LayoutCellKind::Text && cell.text.chars().all(char::is_whitespace)
}

fn cell_has_cjk(cell: &LayoutCell) -> bool {
    cell.kind == LayoutCellKind::Text && cell.text.chars().any(is_cjk_char)
}

/// Find the cell index at which to start a new row when appending a non-blank,
/// non-CJK cell would overflow `width`. Keeps whitespace on the ending row and
/// avoids moving an entire row (which would emit an empty row).
fn soft_wrap_split_index(
    row: &[LayoutCell],
    next_width: usize,
    width: usize,
    next_is_ws: bool,
    next_is_cjk: bool,
) -> Option<usize> {
    if row.is_empty() {
        return None;
    }
    if next_is_ws || next_is_cjk {
        return Some(row.len());
    }
    let last = row.last()?;
    if cell_is_whitespace(last) || cell_has_cjk(last) {
        return Some(row.len());
    }
    for idx in (0..row.len()).rev() {
        if cell_is_whitespace(&row[idx]) || cell_has_cjk(&row[idx]) {
            let split = idx + 1;
            if split > 0 && split < row.len() {
                let moved_width: usize = row[split..].iter().map(|cell| cell.width).sum();
                if moved_width + next_width <= width {
                    return Some(split);
                }
                return Some(row.len());
            }
            break;
        }
    }
    None
}

/// Wrap `atoms` into visual rows at `width` cells (minimum 1).
///
/// Prefers wrapping at ASCII/Unicode whitespace and CJK character boundaries.
/// Hard-breaks an unbreakable word only when its display width exceeds `width`.
/// Paste blocks always occupy their own row, and mention atoms stay atomic.
pub(super) fn compute_layout(atoms: &[Atom], width: usize) -> EditorLayout {
    let width = width.max(1);
    let mut rows: Vec<Vec<LayoutCell>> = vec![Vec::new()];
    let mut row = 0usize;
    let mut col = 0usize;
    let mut starts: Vec<(usize, usize)> = Vec::with_capacity(atoms.len());

    for (index, atom) in atoms.iter().enumerate() {
        match atom {
            Atom::Text(text) if text == "\n" => {
                starts.push((row, col));
                // Reuse the empty row already emitted after a paste block so a
                // newline following a paste does not introduce a blank row.
                let after_paste_row = rows[row].is_empty()
                    && row > 0
                    && rows[row - 1]
                        .last()
                        .is_some_and(|cell| cell.kind == LayoutCellKind::Paste);
                if !after_paste_row {
                    rows.push(Vec::new());
                    row += 1;
                }
                col = 0;
            }
            Atom::Text(text) => {
                let cell_width = display_width(text);
                let is_ws = text.chars().all(char::is_whitespace);
                let is_cjk = text.chars().any(is_cjk_char);
                if !rows[row].is_empty() && col + cell_width > width {
                    wrap_before_cell(
                        &mut rows,
                        &mut row,
                        &mut col,
                        &mut starts,
                        cell_width,
                        width,
                        is_ws,
                        is_cjk,
                    );
                }
                starts.push((row, col));
                rows[row].push(LayoutCell {
                    atom: index,
                    text: text.clone(),
                    width: cell_width,
                    kind: LayoutCellKind::Text,
                });
                col += cell_width;
            }
            Atom::Paste(paste) => {
                if !rows[row].is_empty() {
                    rows.push(Vec::new());
                    row += 1;
                    col = 0;
                }
                let cell_width = display_width(&paste.label);
                starts.push((row, col));
                rows[row].push(LayoutCell {
                    atom: index,
                    text: paste.label.clone(),
                    width: cell_width,
                    kind: LayoutCellKind::Paste,
                });
                rows.push(Vec::new());
                row += 1;
                col = 0;
            }
            Atom::Mention { insert_text, .. } => {
                let cell_width = display_width(insert_text);
                if !rows[row].is_empty() && col + cell_width > width {
                    // Mention atoms are indivisible; wrap at the preceding
                    // boundary if one exists, otherwise right before the atom.
                    wrap_before_cell(
                        &mut rows,
                        &mut row,
                        &mut col,
                        &mut starts,
                        cell_width,
                        width,
                        false,
                        false,
                    );
                }
                starts.push((row, col));
                rows[row].push(LayoutCell {
                    atom: index,
                    text: insert_text.clone(),
                    width: cell_width,
                    kind: LayoutCellKind::Mention,
                });
                col += cell_width;
            }
        }
    }

    let max_col = width - 1;
    let mut cursor_positions: Vec<(usize, usize)> =
        starts.iter().map(|&(r, c)| (r, c.min(max_col))).collect();
    let end_col = if rows[row].is_empty() { 0 } else { col };
    cursor_positions.push((row, end_col.min(max_col)));

    EditorLayout {
        rows: rows.into_iter().map(|cells| LayoutRow { cells }).collect(),
        cursor_positions,
    }
}

#[allow(clippy::too_many_arguments)]
fn wrap_before_cell(
    rows: &mut Vec<Vec<LayoutCell>>,
    row: &mut usize,
    col: &mut usize,
    starts: &mut [(usize, usize)],
    next_width: usize,
    width: usize,
    next_is_ws: bool,
    next_is_cjk: bool,
) {
    let split = soft_wrap_split_index(&rows[*row], next_width, width, next_is_ws, next_is_cjk);
    let moved = match split {
        Some(idx) if idx < rows[*row].len() => rows[*row].split_off(idx),
        _ => Vec::new(),
    };
    rows.push(Vec::new());
    *row += 1;
    *col = 0;
    for cell in moved {
        starts[cell.atom] = (*row, *col);
        *col += cell.width;
        rows[*row].push(cell);
    }
}

/// Map a visual `(row, col)` cell coordinate back to the nearest atom cursor
/// index (`0..=atoms.len()`).
pub(super) fn atom_at_visual_pos_in_layout(
    atoms: &[Atom],
    layout: &EditorLayout,
    row: usize,
    col: usize,
) -> usize {
    if atoms.is_empty() || layout.rows.is_empty() {
        return 0;
    }
    let clamped_row = row.min(layout.rows.len() - 1);
    let cells = &layout.rows[clamped_row].cells;
    if cells.is_empty() {
        return layout
            .cursor_positions
            .iter()
            .position(|&(r, _)| r == clamped_row)
            .unwrap_or(atoms.len());
    }
    let mut cell_x = 0usize;
    for cell in cells {
        let cell_end = cell_x + cell.width;
        if col < cell_end {
            let past_midpoint = cell.width > 1 && col.saturating_sub(cell_x) >= cell.width / 2;
            let idx = if past_midpoint {
                cell.atom + 1
            } else {
                cell.atom
            };
            return idx.min(atoms.len());
        }
        cell_x = cell_end;
    }
    cells
        .last()
        .map(|cell| (cell.atom + 1).min(atoms.len()))
        .unwrap_or(atoms.len())
}

/// Render one styled line per visual row and the cursor position.
pub(super) fn render_layout(
    atoms: &[Atom],
    cursor: usize,
    width: usize,
    theme: &Theme,
) -> ComposerRender {
    let layout = compute_layout(atoms, width);
    let mut lines = Vec::with_capacity(layout.rows.len());
    for row in &layout.rows {
        let mut spans: Vec<Span<'static>> = Vec::new();
        for cell in &row.cells {
            let style: Style = match cell.kind {
                LayoutCellKind::Text => theme.base,
                LayoutCellKind::Paste => theme.tool,
                LayoutCellKind::Mention => theme.accent,
            };
            if let Some(last) = spans.last_mut()
                && last.style == style
            {
                last.content.to_mut().push_str(&cell.text);
                continue;
            }
            spans.push(Span::styled(cell.text.clone(), style));
        }
        let mut line = Line::from(spans);
        line.style = theme.base;
        lines.push(line);
    }

    let (row, col) = layout
        .cursor_positions
        .get(cursor)
        .copied()
        .unwrap_or((0, 0));
    let last_row = lines.len().saturating_sub(1) as u16;
    ComposerRender {
        lines,
        cursor_row: (row as u16).min(last_row),
        cursor_col: col.min(u16::MAX as usize) as u16,
    }
}
