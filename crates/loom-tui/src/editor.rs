//! Grapheme-aware multiline editor, paste blocks, kill ring, and prompt history.
//!
//! The editor stores text as atoms: one atom per grapheme cluster (newlines
//! included), one atom per large paste block, and one atom per typed mention.
//! Navigation and editing never split a grapheme, paste block, or mention. All
//! inserted text is sanitized before it is stored, so control characters and
//! escape sequences cannot reach the terminal.

use crossterm::event::{KeyCode, KeyModifiers};
use loom_app_client::TriggerKind;
use serde::{Deserialize, Serialize};
use unicode_segmentation::UnicodeSegmentation;

use crate::input::KeyStroke;
use crate::theme::Theme;
use crate::width::sanitize_text;

#[path = "editor_composer.rs"]
mod composer;
#[path = "editor_kill_ring.rs"]
mod kill_ring;
#[path = "editor_layout.rs"]
mod layout;

pub use composer::{Composer, HistoryEntry, MAX_HISTORY};
pub use kill_ring::{KillRing, MAX_KILL_RING};
pub use layout::{ComposerRender, EditorLayout, LayoutCell, LayoutCellKind, LayoutRow};

use kill_ring::{KillDirection, LastYank};
use layout::is_cjk_char;

/// A paste becomes one atomic block when it has more than this many newlines.
pub const PASTE_MAX_NEWLINES: usize = 3;
/// A paste becomes one atomic block when it is longer than this many chars.
pub const PASTE_MAX_CHARS: usize = 400;
/// Maximum number of undo snapshots retained by one editor.
pub const MAX_UNDO: usize = 500;

/// One atomic paste block with its display label.
///
/// `label` is the short placeholder shown in the editor; `content` is the
/// sanitized expanded text used for submission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    pub(crate) fn expanded(&self) -> &str {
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

    fn word_class(&self) -> WordClass {
        match self {
            Self::Paste(_) | Self::Mention { .. } => WordClass::Word,
            Self::Text(text) if text == "\n" => WordClass::Newline,
            Self::Text(text) if text.chars().all(char::is_whitespace) => WordClass::Whitespace,
            Self::Text(text) if text.chars().any(is_cjk_char) => WordClass::Cjk,
            Self::Text(text) if text.chars().any(|c| c.is_alphanumeric() || c == '_') => {
                WordClass::Word
            }
            Self::Text(_) => WordClass::Punct,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WordClass {
    Newline,
    Whitespace,
    Word,
    Cjk,
    Punct,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum CoalesceState {
    #[default]
    None,
    /// Group the next single-character insert unconditionally (used by Vim change ops).
    Any,
    /// Group consecutive inserts sharing whitespace-ness (word-level undo).
    Word(bool),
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
/// `insert_char` calls coalesce while staying on the same side of the
/// whitespace boundary so one undo removes one word (or one whitespace run).
/// Any non-insert edit, cursor move, or undo/redo breaks coalescing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Editor {
    atoms: Vec<Atom>,
    cursor: usize,
    next_paste_id: usize,
    undo_stack: Vec<Snapshot>,
    redo_stack: Vec<Snapshot>,
    coalesce: CoalesceState,
    preferred_col: Option<usize>,
    kill_ring: KillRing,
    kill_buffer_cache: String,
    last_kill_op: Option<KillDirection>,
    last_yank: Option<LastYank>,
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
            coalesce: CoalesceState::None,
            preferred_col: None,
            kill_ring: KillRing::new(),
            kill_buffer_cache: String::new(),
            last_kill_op: None,
            last_yank: None,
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
    /// Breaks insert coalescing, sticky vertical column, kill accumulation,
    /// and yank-pop chaining.
    pub fn set_cursor(&mut self, cursor: usize) {
        self.break_transient_state();
        self.cursor = cursor.min(self.atoms.len());
    }

    /// Plain-string kill buffer (expanded top entry of the kill ring).
    pub fn kill_buffer(&self) -> &str {
        &self.kill_buffer_cache
    }

    /// Multi-slot kill ring storing killed atom sequences.
    pub fn kill_ring(&self) -> &KillRing {
        &self.kill_ring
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

    fn break_transient_state(&mut self) {
        self.coalesce = CoalesceState::None;
        self.preferred_col = None;
        self.last_kill_op = None;
        self.last_yank = None;
    }

    fn push_undo_snapshot(&mut self) {
        self.undo_stack.push(Snapshot {
            atoms: self.atoms.clone(),
            cursor: self.cursor,
        });
        if self.undo_stack.len() > MAX_UNDO {
            self.undo_stack.remove(0);
        }
    }

    fn begin_edit(&mut self, next_coalesce: CoalesceState) {
        let should_coalesce = match (self.coalesce, next_coalesce) {
            (CoalesceState::Any, CoalesceState::Word(_)) => true,
            (CoalesceState::Word(prev_ws), CoalesceState::Word(next_ws)) => prev_ws == next_ws,
            _ => false,
        };
        if !should_coalesce {
            self.push_undo_snapshot();
        }
        self.redo_stack.clear();
        self.coalesce = next_coalesce;
        self.preferred_col = None;
        self.last_kill_op = None;
        self.last_yank = None;
    }

    fn insert_atoms(&mut self, atoms: Vec<Atom>) {
        let count = atoms.len();
        self.atoms.splice(self.cursor..self.cursor, atoms);
        self.cursor += count;
    }

    fn record_kill(
        &mut self,
        atoms: Vec<Atom>,
        direction: KillDirection,
        prev: Option<KillDirection>,
    ) {
        if prev == Some(direction) {
            match direction {
                KillDirection::Backward => self.kill_ring.prepend_to_top(atoms),
                KillDirection::Forward => self.kill_ring.append_to_top(atoms),
            }
        } else {
            self.kill_ring.push(atoms);
        }
        self.last_kill_op = Some(direction);
        self.last_yank = None;
        self.kill_buffer_cache = self.kill_ring.top_expanded();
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
        let is_ws = sanitized.chars().all(char::is_whitespace);
        self.begin_edit(CoalesceState::Word(is_ws));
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
            self.begin_edit(CoalesceState::None);
            self.insert_atoms(vec![Atom::Paste(paste)]);
        } else {
            self.begin_edit(CoalesceState::None);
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
        let next = if coalesce_followup {
            CoalesceState::Any
        } else {
            CoalesceState::None
        };
        self.begin_edit(next);
        self.atoms.drain(start..end);
        self.cursor = start;
        true
    }

    /// Insert a line break at `index`, place the cursor at `cursor`, and leave
    /// the next plain insert coalesced into the same undo step.
    pub fn insert_line_break(&mut self, index: usize, cursor: usize) {
        let index = index.min(self.atoms.len());
        self.begin_edit(CoalesceState::Any);
        self.atoms.insert(index, Atom::Text("\n".to_string()));
        self.cursor = cursor.min(self.atoms.len());
    }

    /// Stop grouping subsequent inserts into the current undo snapshot.
    pub fn finish_change_group(&mut self) {
        self.coalesce = CoalesceState::None;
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
        self.begin_edit(CoalesceState::None);
        let inserted = replacement.len();
        self.atoms.splice(start..end, replacement);
        self.cursor = start + inserted;
        true
    }

    /// Replace the atom range `start..end` with explicit atoms as one undoable
    /// step, placing the cursor after the inserted atoms.
    pub(crate) fn replace_range_with_atoms(
        &mut self,
        start: usize,
        end: usize,
        atoms: Vec<Atom>,
    ) -> bool {
        let len = self.atoms.len();
        let start = start.min(len);
        let end = end.clamp(start, len);
        if start == end && atoms.is_empty() {
            return false;
        }
        self.begin_edit(CoalesceState::None);
        let inserted = atoms.len();
        self.atoms.splice(start..end, atoms);
        self.cursor = start + inserted;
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
        self.begin_edit(CoalesceState::None);
        let inserted = replacement.len();
        self.atoms.splice(start..end, replacement);
        self.cursor = start + inserted;
    }

    /// Insert a line break at the cursor.
    pub fn newline(&mut self) {
        self.begin_edit(CoalesceState::None);
        self.insert_atoms(vec![Atom::Text("\n".to_string())]);
    }

    /// Delete the atom before the cursor. Returns whether anything was deleted.
    pub fn backspace(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        self.begin_edit(CoalesceState::None);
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
        self.begin_edit(CoalesceState::None);
        self.atoms.remove(self.cursor);
        true
    }

    /// Move the cursor one atom left.
    pub fn move_left(&mut self) -> bool {
        self.break_transient_state();
        if self.cursor == 0 {
            return false;
        }
        self.cursor -= 1;
        true
    }

    /// Move the cursor one atom right.
    pub fn move_right(&mut self) -> bool {
        self.break_transient_state();
        if self.cursor >= self.atoms.len() {
            return false;
        }
        self.cursor += 1;
        true
    }

    fn prev_word_boundary(&self, from: usize) -> usize {
        let mut idx = from.min(self.atoms.len());
        while idx > 0 && self.atoms[idx - 1].is_spaces() {
            idx -= 1;
        }
        if idx > 0 && !self.atoms[idx - 1].is_newline() {
            let class = self.atoms[idx - 1].word_class();
            while idx > 0 && self.atoms[idx - 1].word_class() == class {
                idx -= 1;
            }
        }
        idx
    }

    fn next_word_boundary(&self, from: usize) -> usize {
        let len = self.atoms.len();
        let mut idx = from.min(len);
        while idx < len && self.atoms[idx].is_spaces() {
            idx += 1;
        }
        if idx < len && !self.atoms[idx].is_newline() {
            let class = self.atoms[idx].word_class();
            while idx < len && self.atoms[idx].word_class() == class {
                idx += 1;
            }
        }
        idx
    }

    /// Move left across whitespace and one word/punctuation/CJK run, stopping
    /// at a newline.
    pub fn move_word_left(&mut self) -> bool {
        self.break_transient_state();
        let target = self.prev_word_boundary(self.cursor);
        if target == self.cursor {
            return false;
        }
        self.cursor = target;
        true
    }

    /// Move right across whitespace and one word/punctuation/CJK run, stopping
    /// at a newline.
    pub fn move_word_right(&mut self) -> bool {
        self.break_transient_state();
        let target = self.next_word_boundary(self.cursor);
        if target == self.cursor {
            return false;
        }
        self.cursor = target;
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
        self.break_transient_state();
        let target = self.line_start();
        if target == self.cursor {
            return false;
        }
        self.cursor = target;
        true
    }

    /// Move to the end of the current logical line.
    pub fn move_end(&mut self) -> bool {
        self.break_transient_state();
        let target = self.line_end();
        if target == self.cursor {
            return false;
        }
        self.cursor = target;
        true
    }

    /// Wrap the buffer into visual rows at `width` cells (minimum 1).
    pub fn layout(&self, width: usize) -> EditorLayout {
        layout::compute_layout(&self.atoms, width)
    }

    /// Visual `(row, col)` of the cursor at `width`.
    pub fn cursor_position(&self, width: usize) -> (usize, usize) {
        self.layout(width)
            .cursor_positions
            .get(self.cursor)
            .copied()
            .unwrap_or((0, 0))
    }

    /// Map a visual `(row, col)` cell coordinate to the nearest atom cursor index.
    pub fn atom_at_visual_pos(&self, width: usize, row: usize, col: usize) -> usize {
        let layout = self.layout(width);
        layout::atom_at_visual_pos_in_layout(&self.atoms, &layout, row, col)
    }

    fn move_vertical(&mut self, width: usize, delta: isize) -> bool {
        self.coalesce = CoalesceState::None;
        self.last_kill_op = None;
        self.last_yank = None;
        let layout = self.layout(width);
        let Some(&(row, col)) = layout.cursor_positions.get(self.cursor) else {
            return false;
        };
        let target_col = self.preferred_col.unwrap_or(col);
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
            let diff = candidate_col.abs_diff(target_col);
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
        self.preferred_col = Some(target_col);
        true
    }

    /// Move the cursor up one visual row at `width`, preserving the sticky
    /// column across consecutive vertical moves. Returns false at the first row.
    pub fn move_up(&mut self, width: usize) -> bool {
        self.move_vertical(width, -1)
    }

    /// Move the cursor down one visual row at `width`, preserving the sticky
    /// column across consecutive vertical moves. Returns false at the last row.
    pub fn move_down(&mut self, width: usize) -> bool {
        self.move_vertical(width, 1)
    }

    /// Kill from the cursor to the logical line end; at line end, kill the
    /// newline when one follows. Consecutive forward kills append to the top
    /// kill-ring slot.
    pub fn kill_to_end_of_line(&mut self) -> bool {
        let start = self.cursor;
        let mut end = self.line_end();
        if end == start {
            if matches!(self.atoms.get(start), Some(atom) if atom.is_newline()) {
                end = start + 1;
            } else {
                return false;
            }
        }
        let prev = self.last_kill_op;
        self.begin_edit(CoalesceState::None);
        let killed: Vec<Atom> = self.atoms.drain(start..end).collect();
        self.record_kill(killed, KillDirection::Forward, prev);
        true
    }

    /// Kill from the logical line start to the cursor. Consecutive backward
    /// kills prepend to the top kill-ring slot.
    pub fn kill_to_start_of_line(&mut self) -> bool {
        let start = self.line_start();
        let end = self.cursor;
        if start == end {
            return false;
        }
        let prev = self.last_kill_op;
        self.begin_edit(CoalesceState::None);
        let killed: Vec<Atom> = self.atoms.drain(start..end).collect();
        self.cursor = start;
        self.record_kill(killed, KillDirection::Backward, prev);
        true
    }

    /// Kill the previous horizontal whitespace run and word/punctuation/CJK run,
    /// stopping at a newline. Paste and mention atoms are removed whole.
    /// Consecutive backward kills prepend to the top kill-ring slot.
    pub fn kill_prev_word(&mut self) -> bool {
        let end = self.cursor;
        let start = self.prev_word_boundary(end);
        if start == end {
            return false;
        }
        let prev = self.last_kill_op;
        self.begin_edit(CoalesceState::None);
        let killed: Vec<Atom> = self.atoms.drain(start..end).collect();
        self.cursor = start;
        self.record_kill(killed, KillDirection::Backward, prev);
        true
    }

    /// Kill the next horizontal whitespace run and word/punctuation/CJK run,
    /// stopping at a newline. Paste and mention atoms are removed whole.
    /// Consecutive forward kills append to the top kill-ring slot.
    pub fn kill_next_word(&mut self) -> bool {
        let start = self.cursor;
        let end = self.next_word_boundary(start);
        if start == end {
            return false;
        }
        let prev = self.last_kill_op;
        self.begin_edit(CoalesceState::None);
        let killed: Vec<Atom> = self.atoms.drain(start..end).collect();
        self.record_kill(killed, KillDirection::Forward, prev);
        true
    }

    /// Insert the top kill-ring entry at the cursor, preserving paste and
    /// mention atoms intact and recording the yanked range for [`Editor::yank_pop`].
    pub fn yank(&mut self) -> bool {
        let Some(atoms) = self.kill_ring.top().map(<[Atom]>::to_vec) else {
            return false;
        };
        if atoms.is_empty() {
            return false;
        }
        let start = self.cursor;
        let inserted = atoms.len();
        self.begin_edit(CoalesceState::None);
        self.insert_atoms(atoms);
        self.last_yank = Some(LastYank {
            start,
            end: start + inserted,
            ring_index: 0,
        });
        true
    }

    /// Replace the immediately preceding yank with the next older entry in the
    /// kill ring (`Alt+Y`). Returns false when no yank is active or the ring
    /// holds fewer than two entries.
    pub fn yank_pop(&mut self) -> bool {
        let Some(last) = self.last_yank.clone() else {
            return false;
        };
        if self.kill_ring.len() < 2 {
            return false;
        }
        if last.start > last.end || last.end > self.atoms.len() {
            self.last_yank = None;
            return false;
        }
        let next_index = (last.ring_index + 1) % self.kill_ring.len();
        let Some(atoms) = self.kill_ring.get(next_index).map(<[Atom]>::to_vec) else {
            return false;
        };
        let inserted = atoms.len();
        self.begin_edit(CoalesceState::None);
        self.atoms.splice(last.start..last.end, atoms);
        self.cursor = last.start + inserted;
        self.last_yank = Some(LastYank {
            start: last.start,
            end: self.cursor,
            ring_index: next_index,
        });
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
        self.break_transient_state();
        true
    }

    /// Redo the last undone edit. Returns false when nothing is left to redo.
    pub fn redo(&mut self) -> bool {
        let Some(snapshot) = self.redo_stack.pop() else {
            return false;
        };
        self.push_undo_snapshot();
        self.atoms = snapshot.atoms;
        self.cursor = snapshot.cursor;
        self.break_transient_state();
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
    /// the end. Clears undo and redo; keeps the kill ring and paste id counter.
    pub fn set_text(&mut self, text: &str) {
        let sanitized = sanitize_text(text);
        self.atoms = sanitized_atoms(&sanitized);
        self.cursor = self.atoms.len();
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.break_transient_state();
    }

    /// Replace the buffer with plain sanitized graphemes as a single undoable
    /// step, preserving existing atoms (including paste and mention blocks) on
    /// the undo stack.
    pub fn set_text_undoable(&mut self, text: &str) {
        let sanitized = sanitize_text(text);
        let replacement = sanitized_atoms(&sanitized);
        if replacement == self.atoms {
            self.cursor = self.atoms.len();
            self.break_transient_state();
            return;
        }
        self.begin_edit(CoalesceState::None);
        self.atoms = replacement;
        self.cursor = self.atoms.len();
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
        self.begin_edit(CoalesceState::None);
        self.atoms.splice(0..0, prefix_atoms);
        self.cursor += added;
    }

    /// Replace the buffer with explicit atoms as a single undoable step,
    /// preserving paste and mention blocks on both the buffer and undo stack.
    pub fn set_atoms_undoable(&mut self, atoms: Vec<Atom>) {
        if atoms == self.atoms {
            self.cursor = self.atoms.len();
            self.break_transient_state();
            return;
        }
        self.begin_edit(CoalesceState::None);
        self.atoms = atoms;
        self.cursor = self.atoms.len();
    }

    /// Replace the buffer atoms directly, placing the cursor at the end.
    pub(crate) fn set_atoms(&mut self, atoms: Vec<Atom>) {
        self.atoms = atoms;
        self.cursor = self.atoms.len();
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.break_transient_state();
    }

    /// Empties the text and moves the cursor to the start. The kill ring is
    /// kept. Clearing is undoable like any other edit.
    pub fn clear(&mut self) {
        if self.atoms.is_empty() {
            self.cursor = 0;
            self.break_transient_state();
            return;
        }
        self.begin_edit(CoalesceState::None);
        self.atoms.clear();
        self.cursor = 0;
    }

    /// Map a key stroke to an editing operation when the editor owns it.
    ///
    /// Handles printable characters, Backspace/Delete, arrows, Home/End,
    /// Readline shortcuts (`Ctrl+A/E/K/U/W/Y/Z`, `Ctrl+Shift+Z`, `Ctrl+Left/Right`,
    /// `Alt+B/F/D/Y`, `Alt+Backspace`). `Ctrl+F`, `Alt+Left`, `Alt+Right`, Enter,
    /// Tab, Esc, `Ctrl+C/D/O/T`, and unmapped keys return false for the app layer.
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
                    'a' => {
                        self.move_home();
                        true
                    }
                    'e' => {
                        self.move_end();
                        true
                    }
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
            KeyCode::Char(ch) if alt && !ctrl => match ch.to_ascii_lowercase() {
                'b' => {
                    self.move_word_left();
                    true
                }
                'f' => {
                    self.move_word_right();
                    true
                }
                'd' => {
                    self.kill_next_word();
                    true
                }
                'y' => {
                    self.yank_pop();
                    true
                }
                _ => false,
            },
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
            KeyCode::Backspace if alt && !ctrl => {
                self.kill_prev_word();
                true
            }
            KeyCode::Backspace if !ctrl => {
                self.backspace();
                true
            }
            KeyCode::Delete if !ctrl && !alt => {
                self.delete();
                true
            }
            KeyCode::Left if ctrl && !alt => {
                self.move_word_left();
                true
            }
            KeyCode::Right if ctrl && !alt => {
                self.move_word_right();
                true
            }
            KeyCode::Left if !ctrl && !alt => {
                self.move_left();
                true
            }
            KeyCode::Right if !ctrl && !alt => {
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
    pub fn render(&self, width: usize, theme: &Theme) -> ComposerRender {
        layout::render_layout(&self.atoms, self.cursor, width, theme)
    }
}

#[cfg(test)]
#[path = "editor_tests.rs"]
mod tests;
