//! Prompt composer combining [`super::Editor`] with bounded input history and
//! draft preservation.

use serde::{Deserialize, Serialize};

use crate::input::KeyStroke;
use crate::theme::Theme;
use crate::width::sanitize_text;

use super::{Atom, ComposerRender, Editor, EditorLayout, MentionAtom, PasteBlock, sanitized_atoms};

/// Maximum number of history entries retained by one composer.
pub const MAX_HISTORY: usize = 200;

/// Structured prompt history entry preserving paste and mention atoms.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEntry {
    /// Atom sequence recorded for this prompt submission.
    pub atoms: Vec<Atom>,
}

impl HistoryEntry {
    /// Build a history entry from explicit atoms, sanitizing text/labels.
    pub fn from_atoms(atoms: Vec<Atom>) -> Self {
        Self {
            atoms: sanitize_atoms(atoms),
        }
    }

    /// Build a plain-text history entry from sanitized graphemes.
    pub fn from_plain_text(text: &str) -> Self {
        let sanitized = sanitize_text(text);
        Self {
            atoms: sanitized_atoms(&sanitized),
        }
    }

    /// Expanded plain text for submission, deduplication, search, and preview.
    pub fn plain_text(&self) -> String {
        let mut out = String::new();
        for atom in &self.atoms {
            out.push_str(atom.expanded());
        }
        out
    }

    /// True when the expanded text is empty or whitespace-only.
    pub fn is_blank(&self) -> bool {
        self.plain_text().trim().is_empty()
    }
}

fn sanitize_atoms(atoms: Vec<Atom>) -> Vec<Atom> {
    let mut out = Vec::with_capacity(atoms.len());
    for atom in atoms {
        match atom {
            Atom::Text(text) => {
                let clean = sanitize_text(&text);
                if !clean.is_empty() {
                    out.extend(sanitized_atoms(&clean));
                }
            }
            Atom::Paste(paste) => {
                out.push(Atom::Paste(PasteBlock::new(paste.id, &paste.content)));
            }
            Atom::Mention {
                kind,
                id,
                label,
                insert_text,
            } => {
                out.push(Atom::Mention {
                    kind,
                    id,
                    label: sanitize_text(&label),
                    insert_text: sanitize_text(&insert_text),
                });
            }
        }
    }
    out
}

/// Prompt composer: an [`Editor`] plus input history with draft preservation.
///
/// History stores structured [`HistoryEntry`] values so paste and mention atoms
/// survive Up/Down recall and draft restoration. Consecutive duplicate pushes
/// are ignored and the oldest entries are dropped beyond [`MAX_HISTORY`]. The
/// first `history_prev` saves the current atoms as the draft and pushes an undo
/// snapshot so `Ctrl+Z` can recover the draft; `history_next` past the newest
/// entry restores that draft.
#[derive(Debug, Clone, Default)]
pub struct Composer {
    editor: Box<Editor>,
    history: Vec<HistoryEntry>,
    history_index: Option<usize>,
    pub(super) draft: Vec<Atom>,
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
    pub fn history(&self) -> &[HistoryEntry] {
        &self.history
    }

    /// Current history browsing index, or `None` while editing the draft.
    pub fn history_index(&self) -> Option<usize> {
        self.history_index
    }

    /// Append a plain-text submission to history, ignoring consecutive duplicates.
    pub fn push_history(&mut self, text: &str) {
        self.push_history_entry(HistoryEntry::from_plain_text(text));
    }

    /// Append a structured atom submission to history, ignoring consecutive duplicates.
    pub fn push_history_atoms(&mut self, atoms: Vec<Atom>) {
        self.push_history_entry(HistoryEntry::from_atoms(atoms));
    }

    /// Append a structured history entry, ignoring consecutive duplicates.
    pub fn push_history_entry(&mut self, entry: HistoryEntry) {
        self.history_index = None;
        self.draft.clear();
        let entry = HistoryEntry::from_atoms(entry.atoms);
        if self.history.last() == Some(&entry) {
            return;
        }
        self.history.push(entry);
        if self.history.len() > MAX_HISTORY {
            let excess = self.history.len() - MAX_HISTORY;
            self.history.drain(0..excess);
        }
    }

    /// Recall the previous history entry, saving the unsent draft first and
    /// preserving it on the undo stack.
    pub fn history_prev(&mut self) -> bool {
        if self.history.is_empty() {
            return false;
        }
        match self.history_index {
            None => {
                self.draft = self.editor.atoms().to_vec();
                let index = self.history.len() - 1;
                self.history_index = Some(index);
                self.editor
                    .set_atoms_undoable(self.history[index].atoms.clone());
                true
            }
            Some(0) => false,
            Some(index) => {
                let next = index - 1;
                self.history_index = Some(next);
                self.editor
                    .set_atoms_undoable(self.history[next].atoms.clone());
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
                self.editor
                    .set_atoms_undoable(self.history[next].atoms.clone());
                true
            }
            Some(_) => {
                self.history_index = None;
                let draft = std::mem::take(&mut self.draft);
                self.editor.set_atoms_undoable(draft);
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
            .then(|| self.editor.atoms().to_vec())
    }

    fn exit_history_if_changed(&mut self, before: Option<Vec<Atom>>) {
        if let Some(before) = before
            && self.editor.atoms() != before.as_slice()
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

    /// Replace the buffer with explicit atoms as an undoable step and exit history browsing.
    pub fn set_atoms_undoable(&mut self, atoms: Vec<Atom>) {
        let before = self.snapshot_if_browsing();
        self.editor.set_atoms_undoable(atoms);
        self.exit_history_if_changed(before);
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

    /// Run a closure directly against the underlying editor, exiting history
    /// browsing if buffer content changes.
    pub fn edit_editor<R>(&mut self, f: impl FnOnce(&mut Editor) -> R) -> R {
        let before = self.snapshot_if_browsing();
        let result = f(&mut self.editor);
        self.exit_history_if_changed(before);
        result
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

    /// Map a visual `(row, col)` cell coordinate to the nearest atom cursor index.
    pub fn atom_at_visual_pos(&self, width: usize, row: usize, col: usize) -> usize {
        self.editor.atom_at_visual_pos(width, row, col)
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

    /// Last kill buffer content (top entry of the kill ring).
    pub fn kill_buffer(&self) -> &str {
        self.editor.kill_buffer()
    }

    /// Kill the previous word, exiting history browsing if changed.
    pub fn kill_prev_word(&mut self) -> bool {
        let changed = self.editor.kill_prev_word();
        if changed {
            self.clear_history_browsing();
        }
        changed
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
