//! Bounded multi-slot kill ring storing editor atoms so paste and mention
//! blocks survive kill/yank/yank-pop round-trips intact.

use std::collections::VecDeque;

use super::Atom;

/// Maximum number of entries retained by a [`KillRing`].
pub const MAX_KILL_RING: usize = 64;

/// Direction of the immediately preceding kill operation for accumulation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum KillDirection {
    /// Backward kill (`Ctrl+W`, `Ctrl+U`, `Alt+Backspace`): prepends to top slot.
    Backward,
    /// Forward kill (`Ctrl+K`, `Alt+D`): appends to top slot.
    Forward,
}

/// Atom range and ring slot of the immediately preceding yank for `yank_pop`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LastYank {
    pub(super) start: usize,
    pub(super) end: usize,
    pub(super) ring_index: usize,
}

/// Bounded ring of killed atom sequences with the newest entry at index `0`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct KillRing {
    entries: VecDeque<Vec<Atom>>,
}

impl KillRing {
    /// Create an empty kill ring.
    pub fn new() -> Self {
        Self::default()
    }

    /// True when no entries have been killed.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Number of stored kill entries (at most [`MAX_KILL_RING`]).
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Push a new entry to the front of the ring, ignoring empty sequences.
    pub fn push(&mut self, atoms: Vec<Atom>) {
        if atoms.is_empty() {
            return;
        }
        self.entries.push_front(atoms);
        while self.entries.len() > MAX_KILL_RING {
            self.entries.pop_back();
        }
    }

    /// Prepend atoms onto the most recent entry (used for consecutive backward kills).
    pub fn prepend_to_top(&mut self, mut atoms: Vec<Atom>) {
        if atoms.is_empty() {
            return;
        }
        if let Some(front) = self.entries.front_mut() {
            atoms.extend(std::mem::take(front));
            *front = atoms;
        } else {
            self.push(atoms);
        }
    }

    /// Append atoms onto the most recent entry (used for consecutive forward kills).
    pub fn append_to_top(&mut self, atoms: Vec<Atom>) {
        if atoms.is_empty() {
            return;
        }
        if let Some(front) = self.entries.front_mut() {
            front.extend(atoms);
        } else {
            self.push(atoms);
        }
    }

    /// Most recent kill entry, if any.
    pub fn top(&self) -> Option<&[Atom]> {
        self.entries.front().map(Vec::as_slice)
    }

    /// Entry at `index` (`0` is most recent).
    pub fn get(&self, index: usize) -> Option<&[Atom]> {
        self.entries.get(index).map(Vec::as_slice)
    }

    /// Expanded plain text of the most recent entry.
    pub fn top_expanded(&self) -> String {
        let Some(top) = self.top() else {
            return String::new();
        };
        let mut out = String::new();
        for atom in top {
            out.push_str(atom.expanded());
        }
        out
    }

    /// Clear all stored entries.
    pub fn clear(&mut self) {
        self.entries.clear();
    }
}
