//! Insert-mode key handling and escape-sequence buffering.

use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyModifiers};

use super::motion;
use super::operator;
use super::{
    InsertEntry, InsertPrepare, LastChange, Operator, VimMode, VimState, atom_expanded_text,
};
use crate::editor::Editor;
use crate::input::KeyStroke;
use crate::width::sanitize_text;

/// Maximum time to wait for the second character of a configured two-key
/// Insert-mode escape sequence before flushing the first character literally.
pub(crate) const ESCAPE_PENDING_TIMEOUT: Duration = Duration::from_millis(250);

impl VimState {
    /// Pre-process an Insert-mode key for Esc and the configured two-character
    /// escape sequence. Returns `Exit` when Insert mode was left.
    pub(crate) fn prepare_insert_key(
        &mut self,
        key: KeyStroke,
        editor: &mut Editor,
    ) -> InsertPrepare {
        self.prepare_insert_key_at(key, editor, Instant::now())
    }

    pub(crate) fn prepare_insert_key_at(
        &mut self,
        key: KeyStroke,
        editor: &mut Editor,
        now: Instant,
    ) -> InsertPrepare {
        let plain = !key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT);
        let is_escape = key.code == KeyCode::Esc && key.modifiers == KeyModifiers::NONE;
        if is_escape {
            self.flush_escape_pending(editor);
            self.exit_insert(editor);
            return InsertPrepare::Exit;
        }
        if let Some(sequence) = self.settings.escape_sequence.clone() {
            let chars: Vec<char> = sequence.chars().collect();
            if chars.len() == 2 {
                let (first, second) = (chars[0], chars[1]);
                if let Some((_pending, since)) = self.escape_pending {
                    let within_timeout =
                        now.saturating_duration_since(since) < ESCAPE_PENDING_TIMEOUT;
                    let completes = within_timeout
                        && plain
                        && matches!(key.code, KeyCode::Char(ch) if ch == second);
                    if completes {
                        self.escape_pending = None;
                        self.exit_insert(editor);
                        return InsertPrepare::Exit;
                    }
                    self.flush_escape_pending(editor);
                }
                if plain && matches!(key.code, KeyCode::Char(ch) if ch == first) {
                    self.escape_pending = Some((first, now));
                    return InsertPrepare::Buffered;
                }
            }
        } else if self.escape_pending.is_some() {
            self.flush_escape_pending(editor);
        }
        InsertPrepare::Continue
    }

    /// Process a plain Enter in Insert mode as a newline (never submit).
    pub(crate) fn insert_newline(&mut self, editor: &mut Editor) {
        if self.mode != VimMode::Insert {
            return;
        }
        editor.newline();
        self.insert_capture.push('\n');
    }

    /// Handle a generic editing key in Insert mode. Returns whether the editor
    /// consumed the key.
    pub(crate) fn handle_insert_key(
        &mut self,
        key: KeyStroke,
        editor: &mut Editor,
        width: usize,
    ) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        // Direct callers can still trigger redo with Ctrl+R; in AppState,
        // dispatch_vim_insert_key intercepts Ctrl+R for Action::HistorySearch.
        if ctrl && !alt && matches!(key.code, KeyCode::Char(ch) if ch.eq_ignore_ascii_case(&'r')) {
            let changed = editor.redo();
            if changed {
                self.insert_capture.clear();
            }
            return true;
        }
        let before_len = editor.atoms().len();
        let before_cursor = editor.cursor();
        let deleted_atom_text =
            if key.code == KeyCode::Backspace && !ctrl && !alt && before_cursor > 0 {
                editor
                    .atoms()
                    .get(before_cursor - 1)
                    .map(|atom| atom_expanded_text(atom).to_string())
            } else {
                None
            };
        let handled = editor.handle_edit_key(key, width);
        if !handled {
            return false;
        }
        match key.code {
            KeyCode::Char(ch) if !ctrl && !alt => {
                if ch == '\n' {
                    self.insert_capture.push('\n');
                } else if ch == '\t' || !ch.is_control() {
                    self.insert_capture
                        .push_str(&sanitize_text(&ch.to_string()));
                }
            }
            KeyCode::Backspace if !ctrl && !alt => {
                let deleted = editor.atoms().len() < before_len;
                if deleted {
                    if let Some(suffix) = deleted_atom_text
                        && let Some(prefix) = self.insert_capture.strip_suffix(suffix.as_str())
                    {
                        self.insert_capture.truncate(prefix.len());
                    } else {
                        self.insert_capture.clear();
                    }
                }
            }
            KeyCode::Backspace if alt => {
                self.insert_capture.clear();
            }
            KeyCode::Char(ch) if alt && !ctrl => {
                if matches!(ch.to_ascii_lowercase(), 'd' | 'b' | 'f' | 'y') {
                    self.insert_capture.clear();
                }
            }
            KeyCode::Delete if !ctrl => {
                if editor.atoms().len() < before_len {
                    self.insert_capture.clear();
                }
            }
            KeyCode::Left
            | KeyCode::Right
            | KeyCode::Up
            | KeyCode::Down
            | KeyCode::Home
            | KeyCode::End => {
                if editor.cursor() != before_cursor {
                    self.insert_capture.clear();
                }
            }
            KeyCode::Char(_) if ctrl => {
                if let KeyCode::Char(ch) = key.code {
                    let lower = ch.to_ascii_lowercase();
                    if matches!(lower, 'z' | 'k' | 'u' | 'w' | 'a' | 'e') {
                        self.insert_capture.clear();
                    } else if lower == 'y' {
                        let killed = editor.kill_buffer().to_string();
                        self.insert_capture.push_str(&sanitize_text(&killed));
                    }
                }
            }
            _ => {}
        }
        true
    }

    /// Flush a buffered escape-sequence prefix once its timeout has elapsed.
    pub(crate) fn flush_expired_escape(&mut self, editor: &mut Editor, now: Instant) -> bool {
        if let Some((_, since)) = self.escape_pending
            && now.saturating_duration_since(since) >= ESCAPE_PENDING_TIMEOUT
        {
            self.flush_escape_pending(editor);
            return true;
        }
        false
    }

    pub(super) fn flush_escape_pending(&mut self, editor: &mut Editor) {
        if let Some((ch, _)) = self.escape_pending.take() {
            self.insert_typed_char(editor, ch);
        }
    }

    fn insert_typed_char(&mut self, editor: &mut Editor, ch: char) {
        if ch == '\n' {
            editor.newline();
            self.insert_capture.push('\n');
            return;
        }
        let sanitized = sanitize_text(&ch.to_string());
        if sanitized.is_empty() {
            return;
        }
        editor.insert_char(ch);
        self.insert_capture.push_str(&sanitized);
    }

    pub(super) fn exit_insert(&mut self, editor: &mut Editor) {
        self.escape_pending = None;
        editor.finish_change_group();
        let cursor = editor.cursor().saturating_sub(1);
        editor.set_cursor(cursor);
        motion::clamp_normal_cursor(editor);
        let text = std::mem::take(&mut self.insert_capture);
        if let Some((target, register)) = self.insert_prefix.take() {
            self.last_change = Some(LastChange::Operator {
                operator: Operator::Change,
                target,
                register,
                insert: Some(text),
            });
        } else if let Some(entry) = self.insert_entry.take() {
            self.last_change = Some(LastChange::Insert { entry, text });
        }
        self.mode = VimMode::Normal;
        self.visual_anchor = None;
        self.reset_pending();
    }

    pub(super) fn enter_insert_entry(&mut self, editor: &mut Editor, entry: InsertEntry) {
        operator::apply_insert_entry(editor, entry);
        self.mode = VimMode::Insert;
        self.insert_entry = Some(entry);
        self.insert_prefix = None;
        self.insert_capture.clear();
        self.escape_pending = None;
        self.visual_anchor = None;
        self.reset_pending();
    }
}
