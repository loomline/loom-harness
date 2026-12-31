//! Grapheme-aware multiline editor, paste blocks, and prompt history.
//!
//! The editor stores text as atoms: one atom per grapheme cluster (newlines
//! included) and one atom per large paste block. Navigation and editing never
//! split a grapheme or a paste block. All inserted text is sanitized before it
//! is stored, so control characters and escape sequences cannot reach the
//! terminal.

use crossterm::event::{KeyCode, KeyModifiers};
use loom_app_client::TriggerKind;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;

use crate::input::KeyStroke;
use crate::theme::Theme;
use crate::width::{display_width, sanitize_text};

/// A paste becomes one atomic block when it has more than this many newlines.
pub const PASTE_MAX_NEWLINES: usize = 3;
/// A paste becomes one atomic block when it is longer than this many chars.
pub const PASTE_MAX_CHARS: usize = 400;
/// Maximum number of undo snapshots retained by one editor.
pub const MAX_UNDO: usize = 200;
/// Maximum number of history entries retained by one composer.
pub const MAX_HISTORY: usize = 200;

/// One atomic paste block with its display label.
///
/// `label` is the short placeholder shown in the editor; `content` is the
/// sanitized expanded text used for submission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasteBlock {
    /// Monotonic paste identifier, unique per composer instance.
    pub id: usize,
    /// Short placeholder such as `[paste #1 +4 lines]`.
    pub label: String,
    /// Sanitized full pasted text.
    pub content: String,
}

impl PasteBlock {
    /// Build a paste block, sanitizing the content and deriving its label.
    pub fn new(id: usize, content: &str) -> Self {
        let content = sanitize_text(content);
        let label = paste_label(id, &content);
        Self { id, label, content }
    }
}

/// Placeholder label for a paste block.
///
/// Multiline content reports the number of newlines (`+N lines`); single-line
/// content reports its character count (`N chars`). Callers pass sanitized
/// content, and singular forms are used for one line or one char.
pub fn paste_label(id: usize, content: &str) -> String {
    let newlines = content.matches('\n').count();
    if newlines > 0 {
        let unit = if newlines == 1 { "line" } else { "lines" };
        format!("[paste #{id} +{newlines} {unit}]")
    } else {
        let chars = content.chars().count();
        let unit = if chars == 1 { "char" } else { "chars" };
        format!("[paste #{id} {chars} {unit}]")
    }
}

/// One typed mention atom inserted from the unified `@` completion popup.
///
/// Storing trigger selections as dedicated atoms keeps them structurally
/// distinct from plain text such as `@src/lib.rs:42`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MentionAtom {
    /// Host-supplied trigger classification.
    pub kind: TriggerKind,
    /// Stable target identifier (for example child session id or profile id).
    pub id: String,
    /// Display label shown in the popup and composer.
    pub label: String,
    /// Inserted/expanded wire text (for example `@worker#1:`).
    pub insert_text: String,
}

/// One editor atom: a single grapheme cluster, paste block, or mention atom.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Atom {
    /// One grapheme cluster, including `"\n"` as an explicit line break.
    Text(String),
    /// One atomic paste block.
    Paste(PasteBlock),
    /// One typed mention atom selected from `@` autocomplete.
    Mention {
        /// Host-supplied trigger classification.
        kind: TriggerKind,
        /// Stable target identifier.
        id: String,
        /// Human-readable label.
        label: String,
        /// Text emitted on expansion and display.
        insert_text: String,
    },
}

impl Atom {
    fn expanded(&self) -> &str {
        match self {
            Self::Text(text) => text,
            Self::Paste(paste) => &paste.content,
            Self::Mention { insert_text, .. } => insert_text,
        }
    }

    fn is_newline(&self) -> bool {
        matches!(self, Self::Text(text) if text == "\n")
    }

    fn is_spaces(&self) -> bool {
        match self {
            Self::Text(text) => text != "\n" && text.chars().all(char::is_whitespace),
            Self::Paste(_) | Self::Mention { .. } => false,
        }
    }
}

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
    /// Whether the cell is text or a paste label.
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

#[derive(Debug, Clone, PartialEq, Eq)]
struct Snapshot {
    atoms: Vec<Atom>,
    cursor: usize,
}

fn sanitized_atoms(text: &str) -> Vec<Atom> {
    text.graphemes(true)
        .map(|grapheme| Atom::Text(grapheme.to_string()))
        .collect()
}

/// Self-contained multiline editor buffer.
///
/// Undo snapshots are taken before edits, capped at [`MAX_UNDO`]. Consecutive
/// printable `insert_char` calls coalesce into one undo step until a non-insert
/// edit, a cursor move, or an undo/redo happens. A new edit clears redo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Editor {
    atoms: Vec<Atom>,
    cursor: usize,
    next_paste_id: usize,
    undo_stack: Vec<Snapshot>,
    redo_stack: Vec<Snapshot>,
    coalesce_insert: bool,
    kill_buffer: String,
}

impl Default for Editor {
    fn default() -> Self {
        Self::new()
    }
}

impl Editor {
    /// Create an empty editor.
    pub fn new() -> Self {
        Self {
            atoms: Vec::new(),
            cursor: 0,
            next_paste_id: 1,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            coalesce_insert: false,
            kill_buffer: String::new(),
        }
    }

    /// Atoms currently in the buffer.
    pub fn atoms(&self) -> &[Atom] {
        &self.atoms
    }

    /// Cursor atom index (`0..=atoms.len()`).
    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// Move the cursor to `cursor`, clamped to the buffer bounds.
    ///
    /// Moving the cursor also breaks insert-coalescing so the next edit starts
    /// a new undo step.
    pub fn set_cursor(&mut self, cursor: usize) {
        self.coalesce_insert = false;
        self.cursor = cursor.min(self.atoms.len());
    }

    /// Plain-string kill buffer (last kill; yank keeps it).
    pub fn kill_buffer(&self) -> &str {
        &self.kill_buffer
    }

    /// True when the buffer holds no content. Paste blocks count as content.
    pub fn is_empty(&self) -> bool {
        self.atoms.is_empty()
    }

    /// Alias for [`Editor::is_empty`] matching prompt terminology.
    pub fn text_is_empty(&self) -> bool {
        self.is_empty()
    }

    /// Full text with paste blocks expanded, used for submission and history.
    pub fn expanded_text(&self) -> String {
        let mut out = String::new();
        for atom in &self.atoms {
            out.push_str(atom.expanded());
        }
        out
    }

    /// Visible text where paste blocks use their labels, used for display,
    /// wrapping, and slash-command detection.
    pub fn display_text(&self) -> String {
        let mut out = String::new();
        for atom in &self.atoms {
            match atom {
                Atom::Text(text) => out.push_str(text),
                Atom::Paste(paste) => out.push_str(&paste.label),
                Atom::Mention { insert_text, .. } => out.push_str(insert_text),
            }
        }
        out
    }

    /// Expanded text for the atom range `start..end`, clamped to the buffer.
    pub fn expanded_range(&self, start: usize, end: usize) -> String {
        let len = self.atoms.len();
        let start = start.min(len);
        let end = end.clamp(start, len);
        let mut out = String::new();
        for atom in &self.atoms[start..end] {
            out.push_str(atom.expanded());
        }
        out
    }

    fn begin_edit(&mut self, coalesce: bool) {
        if !(coalesce && self.coalesce_insert) {
            self.undo_stack.push(Snapshot {
                atoms: self.atoms.clone(),
                cursor: self.cursor,
            });
            if self.undo_stack.len() > MAX_UNDO {
                self.undo_stack.remove(0);
            }
        }
        self.redo_stack.clear();
        self.coalesce_insert = coalesce;
    }

    fn insert_atoms(&mut self, atoms: Vec<Atom>) {
        let count = atoms.len();
        self.atoms.splice(self.cursor..self.cursor, atoms);
        self.cursor += count;
    }

    /// Insert one character. Newlines become line breaks, tabs become four
    /// spaces, and other control characters are dropped by sanitization.
    pub fn insert_char(&mut self, ch: char) {
        if ch == '\n' {
            self.newline();
            return;
        }
        let sanitized = sanitize_text(&ch.to_string());
        if sanitized.is_empty() {
            return;
        }
        self.begin_edit(true);
        self.insert_atoms(sanitized_atoms(&sanitized));
    }

    /// Insert text, sanitizing it first. Large pastes become one paste block:
    /// more than [`PASTE_MAX_NEWLINES`] newlines or more than
    /// [`PASTE_MAX_CHARS`] chars of sanitized text. Smaller text inserts into
    /// grapheme atoms. Paste ids increment monotonically per editor.
    pub fn insert_str(&mut self, text: &str) {
        let sanitized = sanitize_text(text);
        if sanitized.is_empty() {
            return;
        }
        let newlines = sanitized.matches('\n').count();
        if newlines > PASTE_MAX_NEWLINES || sanitized.chars().count() > PASTE_MAX_CHARS {
            let id = self.next_paste_id;
            self.next_paste_id += 1;
            let paste = PasteBlock::new(id, &sanitized);
            self.begin_edit(false);
            self.insert_atoms(vec![Atom::Paste(paste)]);
        } else {
            self.begin_edit(false);
            self.insert_atoms(sanitized_atoms(&sanitized));
        }
    }

    /// Delete the atom range `start..end` as one undo step and put the cursor
    /// at the range start. When `coalesce_followup` is true, a subsequent plain
    /// `insert_char` is grouped into the same undo step (used by Vim change
    /// operators).
    pub fn delete_range(&mut self, start: usize, end: usize, coalesce_followup: bool) -> bool {
        let len = self.atoms.len();
        let start = start.min(len);
        let end = end.clamp(start, len);
        if start == end {
            return false;
        }
        self.begin_edit(false);
        self.atoms.drain(start..end);
        self.cursor = start;
        self.coalesce_insert = coalesce_followup;
        true
    }

    /// Insert a line break at `index`, place the cursor at `cursor`, and leave
    /// the next plain insert coalesced into the same undo step.
    pub fn insert_line_break(&mut self, index: usize, cursor: usize) {
        let index = index.min(self.atoms.len());
        self.begin_edit(false);
        self.atoms.insert(index, Atom::Text("\n".to_string()));
        self.cursor = cursor.min(self.atoms.len());
        self.coalesce_insert = true;
    }

    /// Stop grouping subsequent inserts into the current undo snapshot.
    pub fn finish_change_group(&mut self) {
        self.coalesce_insert = false;
    }

    /// Replace the atom range `start..end` with sanitized plain text and put
    /// the cursor after the replacement. Indices are clamped to the buffer and
    /// an inverted range becomes empty. The replacement is one undo step;
    /// surrounding atoms and paste blocks are preserved.
    pub fn replace_range(&mut self, start: usize, end: usize, text: &str) -> bool {
        let len = self.atoms.len();
        let start = start.min(len);
        let end = end.clamp(start, len);
        let sanitized = sanitize_text(text);
        let replacement = sanitized_atoms(&sanitized);
        self.begin_edit(false);
        let inserted = replacement.len();
        self.atoms.splice(start..end, replacement);
        self.cursor = start + inserted;
        self.coalesce_insert = false;
        true
    }

    /// Replace the atom range `start..end` with a typed [`Atom::Mention`]
    /// followed by a trailing space when `insert_text` does not already end
    /// with whitespace.
    pub fn replace_range_with_mention(&mut self, start: usize, end: usize, mention: MentionAtom) {
        let len = self.atoms.len();
        let start = start.min(len);
        let end = end.clamp(start, len);
        let insert_text = sanitize_text(&mention.insert_text);
        let label = sanitize_text(&mention.label);
        let needs_space = !insert_text.chars().last().is_some_and(char::is_whitespace);
        let mut replacement = vec![Atom::Mention {
            kind: mention.kind,
            id: mention.id,
            label,
            insert_text,
        }];
        if needs_space {
            replacement.push(Atom::Text(" ".to_string()));
        }
        self.begin_edit(false);
        let inserted = replacement.len();
        self.atoms.splice(start..end, replacement);
        self.cursor = start + inserted;
        self.coalesce_insert = false;
    }

    /// Insert a line break at the cursor.
    pub fn newline(&mut self) {
        self.begin_edit(false);
        self.insert_atoms(vec![Atom::Text("\n".to_string())]);
    }

    /// Delete the atom before the cursor. Returns whether anything was deleted.
    pub fn backspace(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        self.begin_edit(false);
        let index = self.cursor - 1;
        self.atoms.remove(index);
        self.cursor = index;
        true
    }

    /// Delete the atom at the cursor. Returns whether anything was deleted.
    pub fn delete(&mut self) -> bool {
        if self.cursor >= self.atoms.len() {
            return false;
        }
        self.begin_edit(false);
        self.atoms.remove(self.cursor);
        true
    }

    /// Move the cursor one atom left.
    pub fn move_left(&mut self) -> bool {
        self.coalesce_insert = false;
        if self.cursor == 0 {
            return false;
        }
        self.cursor -= 1;
        true
    }

    /// Move the cursor one atom right.
    pub fn move_right(&mut self) -> bool {
        self.coalesce_insert = false;
        if self.cursor >= self.atoms.len() {
            return false;
        }
        self.cursor += 1;
        true
    }

    /// Logical line start before the cursor.
    pub fn line_start(&self) -> usize {
        let mut index = self.cursor;
        while index > 0 {
            index -= 1;
            if self.atoms[index].is_newline() {
                return index + 1;
            }
        }
        0
    }

    /// Logical line end at or after the cursor (index of the newline or end).
    pub fn line_end(&self) -> usize {
        for index in self.cursor..self.atoms.len() {
            if self.atoms[index].is_newline() {
                return index;
            }
        }
        self.atoms.len()
    }

    /// Move to the start of the current logical line.
    pub fn move_home(&mut self) -> bool {
        self.coalesce_insert = false;
        let target = self.line_start();
        if target == self.cursor {
            return false;
        }
        self.cursor = target;
        true
    }

    /// Move to the end of the current logical line.
    pub fn move_end(&mut self) -> bool {
        self.coalesce_insert = false;
        let target = self.line_end();
        if target == self.cursor {
            return false;
        }
        self.cursor = target;
        true
    }

    /// Wrap the buffer into visual rows at `width` cells (minimum 1).
    ///
    /// Wrapping is hard at the exact cell width (no word boundaries), explicit
    /// newlines start a new row, and a paste block always occupies its own row
    /// even when wider than `width` (leaving a following row for the cursor or
    /// subsequent text). An empty document yields one empty row.
    ///
    /// Cursor positions are the start of the atom at the cursor, so a cursor
    /// at a soft-wrap boundary reports the next row column 0 when the next atom
    /// exists. At the end of the document it reports the end column of the
    /// last row, capped to `width - 1` (the trailing cell of a full row).
    pub fn layout(&self, width: usize) -> EditorLayout {
        let width = width.max(1);
        let mut rows: Vec<Vec<LayoutCell>> = vec![Vec::new()];
        let mut row = 0usize;
        let mut col = 0usize;
        let mut starts: Vec<(usize, usize)> = Vec::with_capacity(self.atoms.len());

        for (index, atom) in self.atoms.iter().enumerate() {
            match atom {
                Atom::Text(text) if text == "\n" => {
                    starts.push((row, col));
                    // A paste block already leaves an empty cursor row after
                    // it; reuse that row for the newline instead of emitting a
                    // spurious blank line before the following content.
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
                    if !rows[row].is_empty() && col + cell_width > width {
                        rows.push(Vec::new());
                        row += 1;
                        col = 0;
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
                        rows.push(Vec::new());
                        row += 1;
                        col = 0;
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
        let mut cursor_positions: Vec<(usize, usize)> = starts
            .iter()
            .map(|&(row, col)| (row, col.min(max_col)))
            .collect();
        let end_col = if rows[row].is_empty() { 0 } else { col };
        cursor_positions.push((row, end_col.min(max_col)));

        EditorLayout {
            rows: rows.into_iter().map(|cells| LayoutRow { cells }).collect(),
            cursor_positions,
        }
    }

    /// Visual `(row, col)` of the cursor at `width`.
    pub fn cursor_position(&self, width: usize) -> (usize, usize) {
        self.layout(width)
            .cursor_positions
            .get(self.cursor)
            .copied()
            .unwrap_or((0, 0))
    }

    fn move_vertical(&mut self, width: usize, delta: isize) -> bool {
        self.coalesce_insert = false;
        let layout = self.layout(width);
        let Some(&(row, col)) = layout.cursor_positions.get(self.cursor) else {
            return false;
        };
        let target_row = if delta < 0 {
            match row.checked_sub(1) {
                Some(target) => target,
                None => return false,
            }
        } else {
            row + 1
        };
        if target_row >= layout.rows.len() {
            return false;
        }
        let mut best: Option<(usize, usize, usize)> = None;
        for (index, &(candidate_row, candidate_col)) in layout.cursor_positions.iter().enumerate() {
            if candidate_row != target_row {
                continue;
            }
            let diff = candidate_col.abs_diff(col);
            let better = match best {
                None => true,
                Some((best_diff, best_col, best_index)) => {
                    diff < best_diff
                        || (diff == best_diff
                            && (candidate_col < best_col
                                || (candidate_col == best_col && index < best_index)))
                }
            };
            if better {
                best = Some((diff, candidate_col, index));
            }
        }
        let Some((_, _, index)) = best else {
            return false;
        };
        if index == self.cursor {
            return false;
        }
        self.cursor = index;
        true
    }

    /// Move the cursor up one visual row at `width`, preserving the column
    /// where possible. Returns false at the first visual row.
    pub fn move_up(&mut self, width: usize) -> bool {
        self.move_vertical(width, -1)
    }

    /// Move the cursor down one visual row at `width`, preserving the column
    /// where possible. Returns false at the last visual row.
    pub fn move_down(&mut self, width: usize) -> bool {
        self.move_vertical(width, 1)
    }

    /// Kill from the cursor to the logical line end; at line end, kill the
    /// newline when one follows. Last kill replaces the kill buffer.
    pub fn kill_to_end_of_line(&mut self) -> bool {
        self.coalesce_insert = false;
        let start = self.cursor;
        let mut end = self.line_end();
        if end == start {
            if matches!(self.atoms.get(start), Some(atom) if atom.is_newline()) {
                end = start + 1;
            } else {
                return false;
            }
        }
        let killed = self.expanded_range(start, end);
        self.begin_edit(false);
        self.atoms.drain(start..end);
        self.kill_buffer = killed;
        true
    }

    /// Kill from the logical line start to the cursor.
    pub fn kill_to_start_of_line(&mut self) -> bool {
        self.coalesce_insert = false;
        let start = self.line_start();
        let end = self.cursor;
        if start == end {
            return false;
        }
        let killed = self.expanded_range(start, end);
        self.begin_edit(false);
        self.atoms.drain(start..end);
        self.cursor = start;
        self.kill_buffer = killed;
        true
    }

    /// Kill the previous horizontal whitespace run and word, stopping at a
    /// newline. Paste atoms count as words and are removed whole.
    pub fn kill_prev_word(&mut self) -> bool {
        self.coalesce_insert = false;
        let end = self.cursor;
        let mut start = end;
        while start > 0 && self.atoms[start - 1].is_spaces() {
            start -= 1;
        }
        while start > 0 && !self.atoms[start - 1].is_newline() && !self.atoms[start - 1].is_spaces()
        {
            start -= 1;
        }
        if start == end {
            return false;
        }
        let killed = self.expanded_range(start, end);
        self.begin_edit(false);
        self.atoms.drain(start..end);
        self.cursor = start;
        self.kill_buffer = killed;
        true
    }

    /// Insert the kill buffer at the cursor. Text is inserted with
    /// [`Editor::insert_str`] semantics, so a very large kill may become a new
    /// paste block; the kill buffer itself is retained.
    pub fn yank(&mut self) -> bool {
        self.coalesce_insert = false;
        if self.kill_buffer.is_empty() {
            return false;
        }
        let content = self.kill_buffer.clone();
        self.insert_str(&content);
        true
    }

    /// Undo the last edit step. Returns false when nothing is left to undo.
    pub fn undo(&mut self) -> bool {
        let Some(snapshot) = self.undo_stack.pop() else {
            return false;
        };
        let current = Snapshot {
            atoms: self.atoms.clone(),
            cursor: self.cursor,
        };
        self.redo_stack.push(current);
        if self.redo_stack.len() > MAX_UNDO {
            self.redo_stack.remove(0);
        }
        self.atoms = snapshot.atoms;
        self.cursor = snapshot.cursor;
        self.coalesce_insert = false;
        true
    }

    /// Redo the last undone edit. Returns false when nothing is left to redo.
    pub fn redo(&mut self) -> bool {
        let Some(snapshot) = self.redo_stack.pop() else {
            return false;
        };
        self.undo_stack.push(Snapshot {
            atoms: self.atoms.clone(),
            cursor: self.cursor,
        });
        if self.undo_stack.len() > MAX_UNDO {
            self.undo_stack.remove(0);
        }
        self.atoms = snapshot.atoms;
        self.cursor = snapshot.cursor;
        self.coalesce_insert = false;
        true
    }

    /// True when the first non-whitespace atom is a paste block.
    pub fn starts_with_paste_atom(&self) -> bool {
        self.atoms
            .iter()
            .find(|atom| match atom {
                Atom::Text(text) => !text.chars().all(char::is_whitespace),
                Atom::Paste(_) | Atom::Mention { .. } => true,
            })
            .is_some_and(|atom| matches!(atom, Atom::Paste(_)))
    }

    /// Contiguous leading `Atom::Text` prefix before the first non-text atom.
    pub fn leading_typed_text(&self) -> String {
        let mut out = String::new();
        for atom in &self.atoms {
            match atom {
                Atom::Text(text) => out.push_str(text),
                Atom::Paste(_) | Atom::Mention { .. } => break,
            }
        }
        out
    }

    /// Replace the text with plain sanitized graphemes and put the cursor at
    /// the end. Clears undo and redo; keeps the kill buffer and paste id
    /// counter. Used by history recall and slash-command completion.
    pub fn set_text(&mut self, text: &str) {
        let sanitized = sanitize_text(text);
        self.atoms = sanitized_atoms(&sanitized);
        self.cursor = self.atoms.len();
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.coalesce_insert = false;
    }

    /// Replace the buffer with plain sanitized graphemes as a single undoable
    /// step, preserving existing atoms (including paste and mention blocks) on
    /// the undo stack.
    pub fn set_text_undoable(&mut self, text: &str) {
        let sanitized = sanitize_text(text);
        let replacement = sanitized_atoms(&sanitized);
        if replacement == self.atoms {
            self.cursor = self.atoms.len();
            self.coalesce_insert = false;
            return;
        }
        self.begin_edit(false);
        self.atoms = replacement;
        self.cursor = self.atoms.len();
        self.coalesce_insert = false;
    }

    /// Prepend sanitized text before existing atoms as a single undoable step,
    /// keeping existing paste and mention atoms intact and advancing the cursor.
    pub fn prepend_text_preserving_atoms(&mut self, prefix: &str) {
        let sanitized = sanitize_text(prefix);
        if sanitized.is_empty() {
            return;
        }
        let prefix_atoms = sanitized_atoms(&sanitized);
        let added = prefix_atoms.len();
        self.begin_edit(false);
        self.atoms.splice(0..0, prefix_atoms);
        self.cursor += added;
        self.coalesce_insert = false;
    }

    /// Replace the buffer atoms directly, placing the cursor at the end.
    pub(crate) fn set_atoms(&mut self, atoms: Vec<Atom>) {
        self.atoms = atoms;
        self.cursor = self.atoms.len();
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.coalesce_insert = false;
    }

    /// Empties the text and moves the cursor to the start. The kill buffer is
    /// kept. Clearing is undoable like any other edit.
    pub fn clear(&mut self) {
        self.coalesce_insert = false;
        if self.atoms.is_empty() {
            self.cursor = 0;
            return;
        }
        self.begin_edit(false);
        self.atoms.clear();
        self.cursor = 0;
    }

    /// Map a key stroke to an editing operation when the editor owns it.
    ///
    /// Handles printable characters, Backspace/Delete, arrows, Home/End,
    /// Ctrl+Z undo, Ctrl+Shift+Z redo, Ctrl+K/U/W kill, and Ctrl+Y yank.
    /// Enter, Tab, Esc, Ctrl+C/D/O/T, and unmapped keys return false so the
    /// app layer can act on them.
    pub fn handle_edit_key(&mut self, key: KeyStroke, width: usize) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        match key.code {
            KeyCode::Char(ch) if ctrl && !alt => {
                if ch.eq_ignore_ascii_case(&'z') {
                    if shift {
                        self.redo();
                    } else {
                        self.undo();
                    }
                    return true;
                }
                match ch.to_ascii_lowercase() {
                    'k' => {
                        self.kill_to_end_of_line();
                        true
                    }
                    'u' => {
                        self.kill_to_start_of_line();
                        true
                    }
                    'w' => {
                        self.kill_prev_word();
                        true
                    }
                    'y' => {
                        self.yank();
                        true
                    }
                    _ => false,
                }
            }
            KeyCode::Char(ch) if !ctrl && !alt => {
                if ch == '\n' || ch == '\t' {
                    self.insert_char(ch);
                    true
                } else if ch.is_control() {
                    false
                } else {
                    self.insert_char(ch);
                    true
                }
            }
            KeyCode::Backspace if !ctrl => {
                self.backspace();
                true
            }
            KeyCode::Delete if !ctrl => {
                self.delete();
                true
            }
            KeyCode::Left if !ctrl => {
                self.move_left();
                true
            }
            KeyCode::Right if !ctrl => {
                self.move_right();
                true
            }
            KeyCode::Up if !ctrl => {
                self.move_up(width);
                true
            }
            KeyCode::Down if !ctrl => {
                self.move_down(width);
                true
            }
            KeyCode::Home if !ctrl => {
                self.move_home();
                true
            }
            KeyCode::End if !ctrl => {
                self.move_end();
                true
            }
            _ => false,
        }
    }

    /// Render one styled line per visual row and the cursor position.
    ///
    /// Text spans use `theme.base`; paste labels use `theme.tool`. The cursor
    /// row/col always lie inside the rendered lines and the layout width.
    pub fn render(&self, width: usize, theme: &Theme) -> ComposerRender {
        let layout = self.layout(width);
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
            .get(self.cursor)
            .copied()
            .unwrap_or((0, 0));
        let last_row = lines.len().saturating_sub(1) as u16;
        ComposerRender {
            lines,
            cursor_row: (row as u16).min(last_row),
            cursor_col: col.min(u16::MAX as usize) as u16,
        }
    }
}

/// Prompt composer: an [`Editor`] plus input history with draft preservation.
///
/// History stores sanitized plain text. Consecutive duplicate pushes are
/// ignored and the oldest entries are dropped beyond [`MAX_HISTORY`]. The
/// first `history_prev` saves the current expanded text as the draft;
/// `history_next` past the newest entry restores that draft. `set_text`
/// replaces the buffer and exits history browsing.
#[derive(Debug, Clone, Default)]
pub struct Composer {
    editor: Editor,
    history: Vec<String>,
    history_index: Option<usize>,
    draft: String,
}

impl Composer {
    /// Create an empty composer.
    pub fn new() -> Self {
        Self::default()
    }

    /// Access the underlying editor.
    pub fn editor(&self) -> &Editor {
        &self.editor
    }

    /// Mutable access to the underlying editor.
    pub fn editor_mut(&mut self) -> &mut Editor {
        &mut self.editor
    }

    /// Stored history entries, oldest first.
    pub fn history(&self) -> &[String] {
        &self.history
    }

    /// Current history browsing index, or `None` while editing the draft.
    pub fn history_index(&self) -> Option<usize> {
        self.history_index
    }

    /// Append a submission to history, ignoring consecutive duplicates.
    pub fn push_history(&mut self, text: &str) {
        self.history_index = None;
        self.draft.clear();
        let entry = sanitize_text(text);
        if self.history.last() == Some(&entry) {
            return;
        }
        self.history.push(entry);
        if self.history.len() > MAX_HISTORY {
            let excess = self.history.len() - MAX_HISTORY;
            self.history.drain(0..excess);
        }
    }

    /// Recall the previous history entry, saving the unsent draft first.
    pub fn history_prev(&mut self) -> bool {
        if self.history.is_empty() {
            return false;
        }
        match self.history_index {
            None => {
                self.draft = self.editor.expanded_text();
                let index = self.history.len() - 1;
                self.history_index = Some(index);
                self.editor.set_text(&self.history[index]);
                true
            }
            Some(0) => false,
            Some(index) => {
                let next = index - 1;
                self.history_index = Some(next);
                self.editor.set_text(&self.history[next]);
                true
            }
        }
    }

    /// Recall the next history entry, restoring the draft past the newest.
    pub fn history_next(&mut self) -> bool {
        match self.history_index {
            None => false,
            Some(index) if index + 1 < self.history.len() => {
                let next = index + 1;
                self.history_index = Some(next);
                self.editor.set_text(&self.history[next]);
                true
            }
            Some(_) => {
                self.history_index = None;
                let draft = std::mem::take(&mut self.draft);
                self.editor.set_text(&draft);
                true
            }
        }
    }

    fn clear_history_browsing(&mut self) {
        self.history_index = None;
        self.draft.clear();
    }

    fn snapshot_if_browsing(&self) -> Option<Vec<Atom>> {
        self.history_index
            .is_some()
            .then(|| self.editor.atoms.clone())
    }

    fn exit_history_if_changed(&mut self, before: Option<Vec<Atom>>) {
        if let Some(before) = before
            && self.editor.atoms != before
        {
            self.clear_history_browsing();
        }
    }

    /// Replace the buffer text and exit history browsing.
    pub fn set_text(&mut self, text: &str) {
        self.clear_history_browsing();
        self.editor.set_text(text);
    }

    /// Replace the buffer with plain sanitized graphemes as an undoable step
    /// and exit history browsing.
    pub fn set_text_undoable(&mut self, text: &str) {
        let before = self.snapshot_if_browsing();
        self.editor.set_text_undoable(text);
        self.exit_history_if_changed(before);
    }

    /// Prepend sanitized text before existing atoms as an undoable step,
    /// preserving paste and mention atoms and exiting history browsing.
    pub fn prepend_text_preserving_atoms(&mut self, prefix: &str) {
        let before = self.snapshot_if_browsing();
        self.editor.prepend_text_preserving_atoms(prefix);
        self.exit_history_if_changed(before);
    }

    /// True when the first non-whitespace atom is a paste block.
    pub fn starts_with_paste_atom(&self) -> bool {
        self.editor.starts_with_paste_atom()
    }

    /// Contiguous leading `Atom::Text` prefix before the first non-text atom.
    pub fn leading_typed_text(&self) -> String {
        self.editor.leading_typed_text()
    }

    /// Replace the buffer atoms (preserving paste and mention atoms) and exit history browsing.
    pub(crate) fn set_atoms(&mut self, atoms: Vec<Atom>) {
        self.clear_history_browsing();
        self.editor.set_atoms(atoms);
    }

    /// Handle an editing key through the underlying editor, exiting history
    /// browsing only when buffer content changes.
    pub fn handle_edit_key(&mut self, key: KeyStroke, width: usize) -> bool {
        let before = self.snapshot_if_browsing();
        let handled = self.editor.handle_edit_key(key, width);
        self.exit_history_if_changed(before);
        handled
    }

    /// Render the composer at `width` with `theme`.
    pub fn render(&self, width: usize, theme: &Theme) -> ComposerRender {
        self.editor.render(width, theme)
    }

    /// Wrap the composer at `width`.
    pub fn layout(&self, width: usize) -> EditorLayout {
        self.editor.layout(width)
    }

    /// Visual cursor position at `width`.
    pub fn cursor_position(&self, width: usize) -> (usize, usize) {
        self.editor.cursor_position(width)
    }

    /// Full expanded text for submission.
    pub fn expanded_text(&self) -> String {
        self.editor.expanded_text()
    }

    /// Visible text with paste placeholders.
    pub fn display_text(&self) -> String {
        self.editor.display_text()
    }

    /// Whether the composer is empty.
    pub fn is_empty(&self) -> bool {
        self.editor.is_empty()
    }

    /// Alias for [`Composer::is_empty`].
    pub fn text_is_empty(&self) -> bool {
        self.editor.is_empty()
    }

    /// Cursor atom index.
    pub fn cursor(&self) -> usize {
        self.editor.cursor()
    }

    /// Atoms in the buffer.
    pub fn atoms(&self) -> &[Atom] {
        self.editor.atoms()
    }

    /// Last kill buffer content.
    pub fn kill_buffer(&self) -> &str {
        self.editor.kill_buffer()
    }

    /// Insert text with large-paste handling, exiting history browsing if changed.
    pub fn insert_str(&mut self, text: &str) {
        let before = self.snapshot_if_browsing();
        self.editor.insert_str(text);
        self.exit_history_if_changed(before);
    }

    /// Insert one character, exiting history browsing if changed.
    pub fn insert_char(&mut self, ch: char) {
        let before = self.snapshot_if_browsing();
        self.editor.insert_char(ch);
        self.exit_history_if_changed(before);
    }

    /// Replace an atom range with plain text, exiting history browsing if changed.
    pub fn replace_range(&mut self, start: usize, end: usize, text: &str) -> bool {
        let before = self.snapshot_if_browsing();
        let changed = self.editor.replace_range(start, end, text);
        self.exit_history_if_changed(before);
        changed
    }

    /// Replace an atom range with a typed mention atom, exiting history browsing if changed.
    pub fn replace_range_with_mention(&mut self, start: usize, end: usize, mention: MentionAtom) {
        let before = self.snapshot_if_browsing();
        self.editor.replace_range_with_mention(start, end, mention);
        self.exit_history_if_changed(before);
    }

    /// Insert a line break and exit history browsing.
    pub fn newline(&mut self) {
        self.editor.newline();
        self.clear_history_browsing();
    }

    /// Delete the atom before the cursor, exiting history browsing if changed.
    pub fn backspace(&mut self) -> bool {
        let changed = self.editor.backspace();
        if changed {
            self.clear_history_browsing();
        }
        changed
    }

    /// Delete the atom at the cursor, exiting history browsing if changed.
    pub fn delete(&mut self) -> bool {
        let changed = self.editor.delete();
        if changed {
            self.clear_history_browsing();
        }
        changed
    }

    /// Undo one edit step, exiting history browsing if changed.
    pub fn undo(&mut self) -> bool {
        let changed = self.editor.undo();
        if changed {
            self.clear_history_browsing();
        }
        changed
    }

    /// Redo one edit step, exiting history browsing if changed.
    pub fn redo(&mut self) -> bool {
        let changed = self.editor.redo();
        if changed {
            self.clear_history_browsing();
        }
        changed
    }

    /// Clear the text, keeping the kill buffer and exiting history browsing if non-empty.
    pub fn clear(&mut self) {
        if !self.editor.is_empty() {
            self.clear_history_browsing();
        }
        self.editor.clear();
    }
}

#[cfg(test)]
#[path = "editor_tests.rs"]
mod tests;
