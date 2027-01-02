//! Composer-local Vim modal editing state machine.
//!
//! The state machine keeps the mode, pending count/operator/motion/text
//! object, registers, visual anchor, and last change. Motions and operators
//! are fixed here; only `toggle_vim` and `open_external_editor` are keymap
//! actions. The buffer stays in [`Editor`], which supplies grapheme/paste
//! atom storage and undo/redo snapshots.

mod insert;
mod motion;
mod operator;
mod visual;

#[cfg(test)]
mod bounds_tests;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::time::Instant;

use crossterm::event::{KeyCode, KeyModifiers};

use crate::editor::{Atom, Editor};
use crate::input::KeyStroke;
use crate::width::sanitize_text;

/// Active Vim modal mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VimMode {
    /// Command mode: keys drive the Vim state machine and keymap actions.
    Normal,
    /// Text entry mode: generic editor keys apply, with Enter inserting a
    /// newline and Esc (or the configured escape sequence) returning to Normal.
    Insert,
    /// Characterwise visual selection.
    Visual,
    /// Linewise visual selection.
    VisualLine,
}

impl VimMode {
    /// Footer label for the mode.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Normal => "NORMAL",
            Self::Insert => "INSERT",
            Self::Visual | Self::VisualLine => "VISUAL",
        }
    }
}

/// Resolved user-layer Vim settings passed through `RunOptions`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VimSettings {
    /// Whether composer modal editing is enabled.
    pub enabled: bool,
    /// Optional two-character Insert-mode escape sequence (for example `jj`).
    pub escape_sequence: Option<String>,
}

impl VimSettings {
    /// Settings with Vim enabled or disabled.
    pub fn enabled(enabled: bool) -> Self {
        Self {
            enabled,
            ..Self::default()
        }
    }

    /// Set the optional two-character Insert-mode escape sequence.
    pub fn with_escape_sequence(mut self, sequence: Option<String>) -> Self {
        self.escape_sequence = sequence;
        self
    }
}

/// Validate a configured Insert-mode escape sequence.
///
/// The sequence must be exactly two printable, non-whitespace characters so
/// Insert-mode interception stays bounded and deterministic.
pub fn validate_vim_escape_sequence(value: &str) -> Result<String, String> {
    let trimmed = value.trim();
    let mut chars = trimmed.chars();
    let (Some(first), Some(second), None) = (chars.next(), chars.next(), chars.next()) else {
        return Err(
            "ui vim_escape must be exactly two printable non-whitespace characters".to_string(),
        );
    };
    if first.is_control() || second.is_control() || first.is_whitespace() || second.is_whitespace()
    {
        return Err(
            "ui vim_escape must be exactly two printable non-whitespace characters".to_string(),
        );
    }
    Ok(trimmed.to_string())
}

/// Maximum numeric count accepted by Vim motions, operators, and paste.
pub(super) const MAX_VIM_COUNT: usize = 10_000;

pub(super) fn push_count_digit(current: Option<usize>, ch: char) -> usize {
    let digit = ch.to_digit(10).unwrap_or(0) as usize;
    current
        .unwrap_or(0)
        .saturating_mul(10)
        .saturating_add(digit)
        .min(MAX_VIM_COUNT)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Operator {
    Delete,
    Change,
    Yank,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InsertEntry {
    Insert,
    Append,
    InsertLineStart,
    AppendLineEnd,
    OpenBelow,
    OpenAbove,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FindKind {
    FindForward,
    FindBackward,
    TillForward,
    TillBackward,
}

impl FindKind {
    fn reversed(self) -> Self {
        match self {
            Self::FindForward => Self::FindBackward,
            Self::FindBackward => Self::FindForward,
            Self::TillForward => Self::TillBackward,
            Self::TillBackward => Self::TillForward,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Motion {
    Left,
    Right,
    Up,
    Down,
    WordForward,
    WordBackward,
    WordEnd,
    BigWordForward,
    BigWordBackward,
    BigWordEnd,
    LineStart,
    FirstNonBlank,
    LineEnd,
    FirstLine,
    LastLine,
    Find { kind: FindKind, ch: char },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Bracket {
    Paren,
    Square,
    Curly,
    Angle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TextObject {
    InnerWord,
    AroundWord,
    InnerBigWord,
    AroundBigWord,
    InnerBracket(Bracket),
    AroundBracket(Bracket),
    InnerQuote(char),
    AroundQuote(char),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ChangeTarget {
    Motion { motion: Motion, count: usize },
    Line { count: usize },
    TextObject { object: TextObject, count: usize },
    ForwardChars { count: usize },
    BackwardChars { count: usize },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LastChange {
    Operator {
        operator: Operator,
        target: ChangeTarget,
        register: Option<char>,
        insert: Option<String>,
    },
    Insert {
        entry: InsertEntry,
        text: String,
    },
    Replace {
        ch: char,
        count: usize,
    },
    Paste {
        before: bool,
        register: Option<char>,
        count: usize,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RegisterContent {
    pub text: String,
    pub atoms: Vec<Atom>,
    pub linewise: bool,
}

pub(super) fn atom_expanded_text(atom: &Atom) -> &str {
    match atom {
        Atom::Text(text) => text,
        Atom::Paste(paste) => &paste.content,
        Atom::Mention { insert_text, .. } => insert_text,
    }
}

/// Composer-local Vim state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VimState {
    settings: VimSettings,
    mode: VimMode,
    count: Option<usize>,
    pending_operator: Option<Operator>,
    operator_count: usize,
    pending_g: bool,
    pending_find: Option<FindKind>,
    pending_text_prefix: Option<char>,
    pending_register: bool,
    selected_register: Option<char>,
    pending_replace: bool,
    last_find: Option<(FindKind, char)>,
    visual_anchor: Option<usize>,
    registers: BTreeMap<char, RegisterContent>,
    unnamed_register: Option<RegisterContent>,
    last_change: Option<LastChange>,
    insert_entry: Option<InsertEntry>,
    insert_prefix: Option<(ChangeTarget, Option<char>)>,
    insert_capture: String,
    escape_pending: Option<(char, Instant)>,
}

impl Default for VimState {
    fn default() -> Self {
        Self {
            settings: VimSettings::default(),
            mode: VimMode::Normal,
            count: None,
            pending_operator: None,
            operator_count: 1,
            pending_g: false,
            pending_find: None,
            pending_text_prefix: None,
            pending_register: false,
            selected_register: None,
            pending_replace: false,
            last_find: None,
            visual_anchor: None,
            registers: BTreeMap::new(),
            unnamed_register: None,
            last_change: None,
            insert_entry: None,
            insert_prefix: None,
            insert_capture: String::new(),
            escape_pending: None,
        }
    }
}

/// Result of offering a Normal/Visual key to the Vim state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct VimKeyOutcome {
    pub handled: bool,
    pub edited: bool,
}

/// Result of pre-processing an Insert-mode key for escape handling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InsertPrepare {
    /// Key is not an escape sequence prefix; process normally.
    Continue,
    /// First character of the configured escape sequence was buffered.
    Buffered,
    /// Escape or the escape sequence completed and Insert mode exited.
    Exit,
}

impl VimState {
    /// Current settings.
    pub fn settings(&self) -> &VimSettings {
        &self.settings
    }

    /// Whether modal editing is enabled.
    pub fn enabled(&self) -> bool {
        self.settings.enabled
    }

    /// Current mode.
    pub fn mode(&self) -> VimMode {
        self.mode
    }

    /// Footer mode label when Vim is enabled.
    pub fn mode_label(&self) -> Option<&'static str> {
        self.enabled().then(|| self.mode.label())
    }

    /// Replace settings and reset transient modal state.
    pub fn set_settings(&mut self, settings: VimSettings) {
        self.settings = settings;
        self.reset_transients();
        self.mode = VimMode::Normal;
    }

    /// Enable or disable Vim while starting in Normal mode.
    pub fn set_enabled(&mut self, enabled: bool) {
        self.settings.enabled = enabled;
        self.reset_transients();
        self.mode = VimMode::Normal;
    }

    /// Toggle Vim and return the new enabled state.
    pub fn toggle(&mut self) -> bool {
        self.set_enabled(!self.settings.enabled);
        self.settings.enabled
    }

    /// Clear pending state after the composer is submitted or replaced.
    pub fn after_submit(&mut self) {
        self.reset_transients();
        self.mode = VimMode::Normal;
    }

    /// Reconcile the modal cursor after non-Vim composer changes.
    pub(crate) fn reconcile(&mut self, editor: &mut Editor) {
        if !self.enabled() {
            return;
        }
        if self.mode == VimMode::Insert {
            return;
        }
        self.reset_transients();
        if matches!(self.mode, VimMode::Visual | VimMode::VisualLine) {
            self.mode = VimMode::Normal;
        }
        motion::clamp_normal_cursor(editor);
    }

    /// Flush any buffered escape-prefix character before a bracketed paste.
    pub(crate) fn prepare_paste(&mut self, editor: &mut Editor) {
        if self.enabled() && self.mode == VimMode::Insert {
            self.flush_escape_pending(editor);
        }
    }

    /// Record a bracketed paste after the editor inserted the text.
    pub(crate) fn note_paste(&mut self, editor: &mut Editor, text: &str) {
        if !self.enabled() {
            return;
        }
        if self.mode == VimMode::Insert {
            self.insert_capture.push_str(&sanitize_text(text));
        } else {
            self.reset_pending();
            self.visual_anchor = None;
            self.mode = VimMode::Normal;
            motion::clamp_normal_cursor(editor);
        }
    }

    /// Reset modal state after text is replaced from outside the editor.
    pub(crate) fn after_external_change(&mut self, editor: &mut Editor) {
        if !self.enabled() {
            return;
        }
        self.reset_transients();
        self.mode = VimMode::Normal;
        motion::clamp_normal_cursor(editor);
    }

    /// Reset pending state after a non-Vim edit (palette, file search, or
    /// history insertion) while preserving Insert mode when active.
    pub(crate) fn note_non_vim_edit(&mut self, editor: &mut Editor) {
        if !self.enabled() {
            return;
        }
        self.reset_pending();
        self.insert_capture.clear();
        if self.mode != VimMode::Insert {
            self.mode = VimMode::Normal;
            self.visual_anchor = None;
            motion::clamp_normal_cursor(editor);
        }
    }

    /// Whether an Insert-mode escape-sequence prefix is currently buffered.
    pub(crate) fn has_escape_pending(&self) -> bool {
        self.escape_pending.is_some()
    }

    /// Whether a Normal/Visual command is partially entered.
    pub(crate) fn has_pending(&self) -> bool {
        self.count.is_some()
            || self.pending_operator.is_some()
            || self.pending_g
            || self.pending_find.is_some()
            || self.pending_text_prefix.is_some()
            || self.pending_register
            || self.selected_register.is_some()
            || self.pending_replace
    }

    /// Handle Esc in Normal or Visual mode; Insert Esc is handled by
    /// [`VimState::prepare_insert_key`].
    pub(crate) fn escape(&mut self, editor: &mut Editor) -> bool {
        match self.mode {
            VimMode::Insert => {
                self.flush_escape_pending(editor);
                self.exit_insert(editor);
                false
            }
            VimMode::Visual | VimMode::VisualLine => {
                self.mode = VimMode::Normal;
                self.visual_anchor = None;
                self.reset_pending();
                motion::clamp_normal_cursor(editor);
                false
            }
            VimMode::Normal => {
                let had_pending = self.has_pending();
                self.reset_transients();
                motion::clamp_normal_cursor(editor);
                had_pending
            }
        }
    }

    /// Handle one key in Normal or Visual mode.
    pub(crate) fn handle_normal_key(
        &mut self,
        key: KeyStroke,
        editor: &mut Editor,
    ) -> VimKeyOutcome {
        if !self.enabled() || self.mode == VimMode::Insert {
            return VimKeyOutcome {
                handled: false,
                edited: false,
            };
        }
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if alt {
            return VimKeyOutcome {
                handled: true,
                edited: false,
            };
        }
        if ctrl {
            if matches!(key.code, KeyCode::Char(ch) if ch.eq_ignore_ascii_case(&'r')) {
                let edited = editor.redo();
                if edited {
                    self.mode = VimMode::Normal;
                    self.visual_anchor = None;
                    self.reset_pending();
                    motion::clamp_normal_cursor(editor);
                }
                return VimKeyOutcome {
                    handled: true,
                    edited,
                };
            }
            return VimKeyOutcome {
                handled: true,
                edited: false,
            };
        }
        let edited = match key.code {
            KeyCode::Char(ch) => self.handle_char(ch, editor),
            KeyCode::Left => self.handle_char('h', editor),
            KeyCode::Right => self.handle_char('l', editor),
            KeyCode::Up => self.handle_char('k', editor),
            KeyCode::Down => self.handle_char('j', editor),
            KeyCode::Home => self.handle_char('0', editor),
            KeyCode::End => self.handle_char('$', editor),
            KeyCode::Delete => self.handle_char('x', editor),
            KeyCode::Backspace => self.handle_char('h', editor),
            KeyCode::Esc => {
                self.escape(editor);
                false
            }
            _ => false,
        };
        VimKeyOutcome {
            handled: true,
            edited,
        }
    }

    fn reset_pending(&mut self) {
        self.count = None;
        self.operator_count = 1;
        self.pending_operator = None;
        self.pending_g = false;
        self.pending_find = None;
        self.pending_text_prefix = None;
        self.pending_register = false;
        self.selected_register = None;
        self.pending_replace = false;
    }

    fn reset_transients(&mut self) {
        self.reset_pending();
        self.visual_anchor = None;
        self.insert_entry = None;
        self.insert_prefix = None;
        self.insert_capture.clear();
        self.escape_pending = None;
    }

    fn take_count(&mut self) -> usize {
        self.count.take().unwrap_or(1).clamp(1, MAX_VIM_COUNT)
    }

    fn total_count(&mut self) -> usize {
        let motion_count = self.take_count();
        if self.pending_operator.is_some() {
            self.operator_count
                .max(1)
                .saturating_mul(motion_count)
                .min(MAX_VIM_COUNT)
        } else {
            motion_count
        }
    }

    fn enter_visual(&mut self, editor: &mut Editor, linewise: bool) {
        let cursor = editor.cursor();
        self.mode = if linewise {
            VimMode::VisualLine
        } else {
            VimMode::Visual
        };
        self.visual_anchor = Some(cursor);
        self.reset_pending();
    }

    fn handle_char(&mut self, ch: char, editor: &mut Editor) -> bool {
        if matches!(self.mode, VimMode::Visual | VimMode::VisualLine) {
            return self.handle_visual_char(ch, editor);
        }
        if self.mode != VimMode::Normal {
            return false;
        }
        if self.pending_register {
            self.pending_register = false;
            if ch.is_ascii_lowercase() {
                self.selected_register = Some(ch);
            } else if ch == '"' {
                self.selected_register = None;
            } else {
                self.reset_pending();
            }
            return false;
        }
        if self.pending_replace {
            self.pending_replace = false;
            if ch.is_control() {
                self.reset_pending();
                return false;
            }
            let count = self.count.take().unwrap_or(1).max(1);
            self.reset_pending();
            let edited = self.replace_chars(editor, ch, count);
            if edited {
                self.last_change = Some(LastChange::Replace { ch, count });
            }
            return edited;
        }
        if let Some(kind) = self.pending_find.take() {
            if ch.is_control() {
                self.reset_pending();
                return false;
            }
            self.last_find = Some((kind, ch));
            let count = self.total_count();
            return self.execute_motion_command(editor, Motion::Find { kind, ch }, count);
        }
        if let Some(prefix) = self.pending_text_prefix.take() {
            let Some(object) = parse_text_object(prefix, ch) else {
                self.reset_pending();
                return false;
            };
            let Some(operator) = self.pending_operator else {
                self.reset_pending();
                return false;
            };
            let register = self.selected_register.take();
            let count = self.total_count();
            let target = ChangeTarget::TextObject { object, count };
            self.reset_pending();
            return self.apply_operator(editor, operator, target, register, true);
        }
        if self.pending_g {
            self.pending_g = false;
            if ch != 'g' {
                self.reset_pending();
                return false;
            }
            if self.pending_operator.is_some() {
                let register = self.selected_register.take();
                let count = self.total_count();
                let operator = self.pending_operator.take().expect("checked operator");
                let target = ChangeTarget::Motion {
                    motion: Motion::FirstLine,
                    count,
                };
                self.reset_pending();
                return self.apply_operator(editor, operator, target, register, true);
            }
            let count = self.count.take().unwrap_or(1).max(1);
            self.reset_pending();
            return self.execute_motion_command(editor, Motion::FirstLine, count);
        }
        if ch.is_ascii_digit() && !(ch == '0' && self.count.is_none()) {
            self.count = Some(push_count_digit(self.count, ch));
            return false;
        }
        if ch == '"' {
            self.pending_register = true;
            return false;
        }
        if let Some(operator) = self.pending_operator {
            match ch {
                'd' | 'c' | 'y' if operator_matches(operator, ch) => {
                    let register = self.selected_register.take();
                    let count = self.total_count();
                    let target = ChangeTarget::Line { count };
                    self.reset_pending();
                    return self.apply_operator(editor, operator, target, register, true);
                }
                'i' | 'a' => {
                    self.pending_text_prefix = Some(ch);
                    return false;
                }
                'f' | 'F' | 't' | 'T' => {
                    self.pending_find = Some(find_kind(ch));
                    return false;
                }
                'g' => {
                    self.pending_g = true;
                    return false;
                }
                'G' => {
                    let register = self.selected_register.take();
                    let explicit = self.count.take();
                    let count = match explicit {
                        Some(motion_count) => motion_count
                            .saturating_mul(self.operator_count)
                            .clamp(1, MAX_VIM_COUNT),
                        None => {
                            if self.operator_count > 1 {
                                self.operator_count.min(MAX_VIM_COUNT)
                            } else {
                                0
                            }
                        }
                    };
                    self.reset_pending();
                    let target = ChangeTarget::Motion {
                        motion: Motion::LastLine,
                        count,
                    };
                    return self.apply_operator(editor, operator, target, register, true);
                }
                ';' | ',' => {
                    let Some((kind, find_ch)) = self.last_find else {
                        self.reset_pending();
                        return false;
                    };
                    let effective = if ch == ',' { kind.reversed() } else { kind };
                    let register = self.selected_register.take();
                    let count = self.total_count();
                    self.reset_pending();
                    let target = ChangeTarget::Motion {
                        motion: Motion::Find {
                            kind: effective,
                            ch: find_ch,
                        },
                        count,
                    };
                    return self.apply_operator(editor, operator, target, register, true);
                }
                _ => {
                    if let Some(motion) = motion_for_char(ch) {
                        let register = self.selected_register.take();
                        let count = self.total_count();
                        self.reset_pending();
                        let target = ChangeTarget::Motion { motion, count };
                        return self.apply_operator(editor, operator, target, register, true);
                    }
                    self.reset_pending();
                    return false;
                }
            }
        }
        match ch {
            'i' | 'a' | 'I' | 'A' | 'o' | 'O' => {
                let entry = match ch {
                    'i' => InsertEntry::Insert,
                    'a' => InsertEntry::Append,
                    'I' => InsertEntry::InsertLineStart,
                    'A' => InsertEntry::AppendLineEnd,
                    'o' => InsertEntry::OpenBelow,
                    'O' => InsertEntry::OpenAbove,
                    _ => unreachable!(),
                };
                self.enter_insert_entry(editor, entry);
                false
            }
            'v' => {
                self.enter_visual(editor, false);
                false
            }
            'V' => {
                self.enter_visual(editor, true);
                false
            }
            'd' | 'c' | 'y' => {
                self.pending_operator = Some(match ch {
                    'd' => Operator::Delete,
                    'c' => Operator::Change,
                    'y' => Operator::Yank,
                    _ => unreachable!(),
                });
                self.operator_count = self.take_count();
                self.pending_g = false;
                self.pending_find = None;
                self.pending_text_prefix = None;
                self.pending_replace = false;
                false
            }
            'x' | 'X' => {
                let count = self.count.take().unwrap_or(1).max(1);
                let register = self.selected_register.take();
                let target = if ch == 'x' {
                    ChangeTarget::ForwardChars { count }
                } else {
                    ChangeTarget::BackwardChars { count }
                };
                self.reset_pending();
                self.apply_operator(editor, Operator::Delete, target, register, true)
            }
            's' => {
                let count = self.count.take().unwrap_or(1).max(1);
                let register = self.selected_register.take();
                let target = ChangeTarget::ForwardChars { count };
                self.reset_pending();
                self.apply_operator(editor, Operator::Change, target, register, true)
            }
            'S' => {
                let count = self.count.take().unwrap_or(1).max(1);
                let register = self.selected_register.take();
                let target = ChangeTarget::Line { count };
                self.reset_pending();
                self.apply_operator(editor, Operator::Change, target, register, true)
            }
            'D' => {
                let count = self.count.take().unwrap_or(1).max(1);
                let register = self.selected_register.take();
                let target = ChangeTarget::Motion {
                    motion: Motion::LineEnd,
                    count,
                };
                self.reset_pending();
                self.apply_operator(editor, Operator::Delete, target, register, true)
            }
            'C' => {
                let count = self.count.take().unwrap_or(1).max(1);
                let register = self.selected_register.take();
                let target = ChangeTarget::Motion {
                    motion: Motion::LineEnd,
                    count,
                };
                self.reset_pending();
                self.apply_operator(editor, Operator::Change, target, register, true)
            }
            'Y' => {
                let count = self.count.take().unwrap_or(1).max(1);
                let register = self.selected_register.take();
                let target = ChangeTarget::Line { count };
                self.reset_pending();
                self.apply_operator(editor, Operator::Yank, target, register, true);
                false
            }
            'r' => {
                self.pending_replace = true;
                false
            }
            'p' | 'P' => {
                let count = self.count.take().unwrap_or(1).max(1);
                let register = self.selected_register.take();
                let before = ch == 'P';
                self.reset_pending();
                let edited = self.paste(editor, before, register, count);
                if edited {
                    self.last_change = Some(LastChange::Paste {
                        before,
                        register,
                        count,
                    });
                    motion::clamp_normal_cursor(editor);
                }
                edited
            }
            'u' => {
                self.reset_pending();
                self.visual_anchor = None;
                self.mode = VimMode::Normal;
                let edited = editor.undo();
                motion::clamp_normal_cursor(editor);
                edited
            }
            '.' => {
                self.reset_pending();
                let edited = self.repeat_last_change(editor);
                motion::clamp_normal_cursor(editor);
                edited
            }
            'g' => {
                self.pending_g = true;
                false
            }
            'f' | 'F' | 't' | 'T' => {
                self.pending_find = Some(find_kind(ch));
                false
            }
            ';' | ',' => {
                let Some((kind, find_ch)) = self.last_find else {
                    self.reset_pending();
                    return false;
                };
                let count = self.count.take().unwrap_or(1).max(1);
                let effective = if ch == ',' { kind.reversed() } else { kind };
                self.reset_pending();
                if let Some(target) = motion::resolve_cursor_motion(
                    editor,
                    &Motion::Find {
                        kind: effective,
                        ch: find_ch,
                    },
                    count,
                ) {
                    editor.set_cursor(target);
                    motion::clamp_normal_cursor(editor);
                }
                false
            }
            'G' => {
                let count = self.count.take().unwrap_or(0);
                self.reset_pending();
                self.execute_motion_command(editor, Motion::LastLine, count)
            }
            _ => {
                if let Some(motion) = motion_for_char(ch) {
                    let count = self.count.take().unwrap_or(1).max(1);
                    self.reset_pending();
                    self.execute_motion_command(editor, motion, count)
                } else {
                    self.reset_pending();
                    false
                }
            }
        }
    }

    fn execute_motion_command(
        &mut self,
        editor: &mut Editor,
        motion: Motion,
        count: usize,
    ) -> bool {
        if let Some(operator) = self.pending_operator.take() {
            let register = self.selected_register.take();
            let target = ChangeTarget::Motion { motion, count };
            self.reset_pending();
            return self.apply_operator(editor, operator, target, register, true);
        }
        self.reset_pending();
        let Some(target) = motion::resolve_cursor_motion(editor, &motion, count) else {
            return false;
        };
        editor.set_cursor(target);
        motion::clamp_normal_cursor(editor);
        false
    }

    pub(super) fn store_register(&mut self, register: Option<char>, content: RegisterContent) {
        self.unnamed_register = Some(content.clone());
        if let Some(name) = register {
            self.registers.insert(name, content);
        }
    }
}

fn operator_matches(operator: Operator, ch: char) -> bool {
    matches!(
        (operator, ch),
        (Operator::Delete, 'd') | (Operator::Change, 'c') | (Operator::Yank, 'y')
    )
}

fn find_kind(ch: char) -> FindKind {
    match ch {
        'f' => FindKind::FindForward,
        'F' => FindKind::FindBackward,
        't' => FindKind::TillForward,
        'T' => FindKind::TillBackward,
        _ => unreachable!(),
    }
}

fn motion_for_char(ch: char) -> Option<Motion> {
    Some(match ch {
        'h' => Motion::Left,
        'j' => Motion::Down,
        'k' => Motion::Up,
        'l' => Motion::Right,
        'w' => Motion::WordForward,
        'b' => Motion::WordBackward,
        'e' => Motion::WordEnd,
        'W' => Motion::BigWordForward,
        'B' => Motion::BigWordBackward,
        'E' => Motion::BigWordEnd,
        '0' => Motion::LineStart,
        '^' => Motion::FirstNonBlank,
        '$' => Motion::LineEnd,
        _ => return None,
    })
}

fn parse_text_object(prefix: char, ch: char) -> Option<TextObject> {
    let around = prefix == 'a';
    Some(match ch {
        'w' if around => TextObject::AroundWord,
        'w' => TextObject::InnerWord,
        'W' if around => TextObject::AroundBigWord,
        'W' => TextObject::InnerBigWord,
        '(' | ')' | 'b' if around => TextObject::AroundBracket(Bracket::Paren),
        '(' | ')' | 'b' => TextObject::InnerBracket(Bracket::Paren),
        '[' | ']' if around => TextObject::AroundBracket(Bracket::Square),
        '[' | ']' => TextObject::InnerBracket(Bracket::Square),
        '{' | '}' | 'B' if around => TextObject::AroundBracket(Bracket::Curly),
        '{' | '}' | 'B' => TextObject::InnerBracket(Bracket::Curly),
        '<' | '>' if around => TextObject::AroundBracket(Bracket::Angle),
        '<' | '>' => TextObject::InnerBracket(Bracket::Angle),
        '\'' if around => TextObject::AroundQuote('\''),
        '\'' => TextObject::InnerQuote('\''),
        '"' if around => TextObject::AroundQuote('"'),
        '"' => TextObject::InnerQuote('"'),
        '`' if around => TextObject::AroundQuote('`'),
        '`' => TextObject::InnerQuote('`'),
        _ => return None,
    })
}
