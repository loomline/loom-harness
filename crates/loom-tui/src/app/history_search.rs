//! Incremental reverse prompt-history search (`Ctrl+R`) and host-injectable
//! history persistence contract.

use crossterm::event::{KeyCode, KeyModifiers};

use crate::action::Action;
use crate::editor::{Atom, HistoryEntry};
use crate::input::KeyStroke;
use crate::keymap::Context;

use super::dispatch::DispatchOutcome;
use super::effects::Effect;
use super::state::AppState;

/// Host-injectable storage for persistent composer prompt history.
///
/// Hosts pass an implementation via [`crate::RunOptions::with_history_store`]
/// or omit it to disable persistence.
pub trait PromptHistoryStore: Send + Sync {
    /// Load saved history entries in oldest-first order.
    fn load(&self) -> Vec<HistoryEntry>;
    /// Persist one submitted prompt entry.
    fn append(&self, entry: &HistoryEntry);
}

/// Interactive state for `Ctrl+R` incremental reverse history search.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HistorySearchState {
    active: bool,
    query: String,
    draft_atoms: Vec<Atom>,
    draft_cursor: usize,
    /// Indices into `composer.history()`, ordered newest first.
    matches: Vec<usize>,
    /// Zero-based index into `matches` (0 = newest match).
    selected: usize,
}

impl HistorySearchState {
    /// Create an inactive history-search state.
    pub fn new() -> Self {
        Self::default()
    }

    /// True while reverse history search owns the footer bar and input.
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Current case-insensitive substring query.
    pub fn query(&self) -> &str {
        &self.query
    }

    /// Matching history indices in reverse chronological order.
    pub fn matches(&self) -> &[usize] {
        &self.matches
    }

    /// One-based `(current, total)` position for display, or `None` on no match.
    pub fn selected_position(&self) -> Option<(usize, usize)> {
        if self.matches.is_empty() {
            None
        } else {
            Some((self.selected + 1, self.matches.len()))
        }
    }

    /// Currently selected history entry from `history`, if any.
    pub fn selected_entry<'a>(&self, history: &'a [HistoryEntry]) -> Option<&'a HistoryEntry> {
        let index = *self.matches.get(self.selected)?;
        history.get(index)
    }

    /// Open search, saving the composer draft atoms and cursor.
    pub fn open(&mut self, draft_atoms: Vec<Atom>, draft_cursor: usize, history: &[HistoryEntry]) {
        self.active = true;
        self.query.clear();
        self.draft_atoms = draft_atoms;
        self.draft_cursor = draft_cursor;
        self.selected = 0;
        self.recompute(history);
    }

    /// Reset search state and drop the saved draft.
    pub fn reset(&mut self) -> (Vec<Atom>, usize) {
        self.active = false;
        self.query.clear();
        self.matches.clear();
        self.selected = 0;
        let cursor = self.draft_cursor;
        self.draft_cursor = 0;
        (std::mem::take(&mut self.draft_atoms), cursor)
    }

    /// Append a character to the query and recompute matches.
    pub fn push_char(&mut self, ch: char, history: &[HistoryEntry]) {
        self.query.push(ch);
        self.selected = 0;
        self.recompute(history);
    }

    /// Remove the last character from the query and recompute matches.
    pub fn backspace(&mut self, history: &[HistoryEntry]) -> bool {
        if self.query.pop().is_none() {
            return false;
        }
        self.selected = 0;
        self.recompute(history);
        true
    }

    /// Cycle to the next older match (wrapping around).
    pub fn cycle_older(&mut self) {
        if !self.matches.is_empty() {
            self.selected = (self.selected + 1) % self.matches.len();
        }
    }

    /// Cycle to the next newer match (wrapping around).
    pub fn cycle_newer(&mut self) {
        if !self.matches.is_empty() {
            self.selected = (self.selected + self.matches.len() - 1) % self.matches.len();
        }
    }

    fn recompute(&mut self, history: &[HistoryEntry]) {
        let needle = self.query.to_lowercase();
        self.matches = history
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, entry)| {
                needle.is_empty() || entry.plain_text().to_lowercase().contains(&needle)
            })
            .map(|(index, _)| index)
            .collect();
        if self.selected >= self.matches.len() {
            self.selected = 0;
        }
    }
}

impl AppState {
    pub(crate) fn open_history_search(&mut self) -> Vec<Effect> {
        if self.history_search.is_active() {
            self.history_search.cycle_older();
            return Vec::new();
        }
        self.palette.reset();
        self.triggers.reset();
        self.command_completion.reset();
        let effects = self.reset_file_search();
        self.disarm_quit();
        self.status_hint = None;
        let atoms = self.composer.atoms().to_vec();
        let cursor = self.composer.cursor();
        self.history_search
            .open(atoms, cursor, self.composer.history());
        effects
    }

    pub(crate) fn cancel_history_search(&mut self) {
        let (atoms, cursor) = self.history_search.reset();
        if self.composer.atoms() != atoms.as_slice() {
            self.composer.set_atoms(atoms);
            self.composer.editor_mut().set_cursor(cursor);
            self.vim.reconcile(self.composer.editor_mut());
        }
        self.sync_palette();
    }

    pub(crate) fn accept_history_search(&mut self) -> Vec<Effect> {
        let accepted = self
            .history_search
            .selected_entry(self.composer.history())
            .cloned();
        let (atoms, cursor) = self.history_search.reset();
        if let Some(entry) = accepted {
            self.composer.set_atoms_undoable(entry.atoms);
            self.vim.reconcile(self.composer.editor_mut());
        } else if self.composer.atoms() != atoms.as_slice() {
            self.composer.set_atoms(atoms);
            self.composer.editor_mut().set_cursor(cursor);
            self.vim.reconcile(self.composer.editor_mut());
        }
        self.sync_palette();
        self.sync_mentions()
    }

    pub(super) fn dispatch_history_search_key(&mut self, key: KeyStroke) -> DispatchOutcome {
        if !self.history_search.is_active() {
            return DispatchOutcome::Declined;
        }
        let action = self
            .keymap
            .resolve_without_extension_hints(&[Context::Composer, Context::Global], key);
        if action == Some(Action::HistorySearch)
            || (key.code == KeyCode::Up && key.modifiers == KeyModifiers::NONE)
        {
            self.history_search.cycle_older();
            return DispatchOutcome::Handled(Vec::new());
        }
        if key.code == KeyCode::Down && key.modifiers == KeyModifiers::NONE {
            self.history_search.cycle_newer();
            return DispatchOutcome::Handled(Vec::new());
        }
        if key.code == KeyCode::Enter && key.modifiers == KeyModifiers::NONE {
            return DispatchOutcome::Handled(self.accept_history_search());
        }
        if (key.code == KeyCode::Esc && key.modifiers == KeyModifiers::NONE)
            || matches!(action, Some(Action::Cancel | Action::ClearOrQuit))
        {
            self.cancel_history_search();
            return DispatchOutcome::Handled(Vec::new());
        }
        if key.code == KeyCode::Backspace && !key.modifiers.contains(KeyModifiers::ALT) {
            self.history_search.backspace(self.composer.history());
            return DispatchOutcome::Handled(Vec::new());
        }
        if let KeyCode::Char(ch) = key.code
            && !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            self.history_search.push_char(ch, self.composer.history());
            return DispatchOutcome::Handled(Vec::new());
        }
        DispatchOutcome::Handled(Vec::new())
    }
}
