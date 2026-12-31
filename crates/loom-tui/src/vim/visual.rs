//! Visual-mode key handling.

use super::motion;
use super::{
    ChangeTarget, Motion, Operator, VimMode, VimState, find_kind, motion_for_char,
    parse_text_object,
};
use crate::editor::Editor;

impl VimState {
    /// Resolve the active Visual or VisualLine selection to its operator range
    /// and corresponding dot-repeat target.
    pub(super) fn resolve_visual_spec(
        &self,
        editor: &Editor,
        for_change: bool,
    ) -> Option<(motion::RangeSpec, ChangeTarget)> {
        if !self.enabled() {
            return None;
        }
        let anchor = self.visual_anchor?;
        let atoms = editor.atoms();
        let len = atoms.len();
        if len == 0 {
            return None;
        }
        let cursor = editor.cursor().min(len - 1);
        let anchor = anchor.min(len - 1);
        match self.mode {
            VimMode::VisualLine => {
                let anchor_line = motion::line_index_of(atoms, anchor);
                let cursor_line = motion::line_index_of(atoms, cursor);
                let (start, end, text_start, text_end) =
                    motion::linewise_range(atoms, anchor_line, cursor_line, for_change);
                let lines = anchor_line.abs_diff(cursor_line) + 1;
                Some((
                    motion::RangeSpec {
                        start,
                        end,
                        text_start,
                        text_end,
                        linewise: true,
                    },
                    ChangeTarget::Line { count: lines },
                ))
            }
            VimMode::Visual => {
                let start = anchor.min(cursor);
                let end = anchor.max(cursor) + 1;
                Some((
                    motion::RangeSpec {
                        start,
                        end,
                        text_start: start,
                        text_end: end,
                        linewise: false,
                    },
                    ChangeTarget::ForwardChars { count: end - start },
                ))
            }
            VimMode::Normal | VimMode::Insert => None,
        }
    }

    /// Return the active visual selection as an exclusive atom index range
    /// `(start_atom, end_atom)` matching visual operator resolution.
    pub fn visual_selection_range(&self, editor: &Editor) -> Option<(usize, usize)> {
        let (spec, _) = self.resolve_visual_spec(editor, true)?;
        Some((spec.text_start, spec.text_end))
    }

    pub(super) fn handle_visual_char(&mut self, ch: char, editor: &mut Editor) -> bool {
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
        if let Some(kind) = self.pending_find.take() {
            if ch.is_control() {
                self.reset_pending();
                return false;
            }
            self.last_find = Some((kind, ch));
            let count = self.total_count();
            self.reset_pending();
            if let Some(target) =
                motion::resolve_cursor_motion(editor, &Motion::Find { kind, ch }, count)
            {
                editor.set_cursor(target);
            }
            return false;
        }
        if let Some(prefix) = self.pending_text_prefix.take() {
            let Some(object) = parse_text_object(prefix, ch) else {
                self.reset_pending();
                return false;
            };
            let count = self.count.take().unwrap_or(1).max(1);
            let Some(range) = motion::resolve_text_object_with_count(editor, object, count) else {
                self.reset_pending();
                return false;
            };
            self.reset_pending();
            self.visual_anchor = Some(range.start);
            let end = if range.end > range.start {
                range.end - 1
            } else {
                range.start
            };
            editor.set_cursor(end);
            return false;
        }
        if self.pending_g {
            self.pending_g = false;
            if ch == 'g' {
                let count = self.count.take().unwrap_or(1).max(1);
                self.reset_pending();
                if let Some(target) =
                    motion::resolve_cursor_motion(editor, &Motion::FirstLine, count)
                {
                    editor.set_cursor(target);
                }
            } else {
                self.reset_pending();
            }
            return false;
        }
        if ch.is_ascii_digit() && !(ch == '0' && self.count.is_none()) {
            let digit = ch.to_digit(10).unwrap_or(0) as usize;
            let current = self.count.unwrap_or(0);
            self.count = Some(current.saturating_mul(10).saturating_add(digit));
            return false;
        }
        if ch == '"' {
            self.pending_register = true;
            return false;
        }
        match ch {
            'v' => {
                if self.mode == VimMode::Visual {
                    self.mode = VimMode::Normal;
                    self.visual_anchor = None;
                    self.reset_pending();
                    motion::clamp_normal_cursor(editor);
                } else {
                    self.mode = VimMode::Visual;
                    self.reset_pending();
                }
                false
            }
            'V' => {
                if self.mode == VimMode::VisualLine {
                    self.mode = VimMode::Normal;
                    self.visual_anchor = None;
                    self.reset_pending();
                    motion::clamp_normal_cursor(editor);
                } else {
                    self.mode = VimMode::VisualLine;
                    self.reset_pending();
                }
                false
            }
            'o' => {
                let cursor = editor.cursor();
                if let Some(anchor) = self.visual_anchor {
                    editor.set_cursor(anchor);
                    self.visual_anchor = Some(cursor);
                }
                self.reset_pending();
                false
            }
            'd' | 'x' => {
                self.reset_pending_for_visual_operator();
                self.apply_visual_operator(editor, Operator::Delete)
            }
            'c' | 's' => {
                self.reset_pending_for_visual_operator();
                self.apply_visual_operator(editor, Operator::Change)
            }
            'y' => {
                self.reset_pending_for_visual_operator();
                self.apply_visual_operator(editor, Operator::Yank);
                false
            }
            'i' | 'a' => {
                self.pending_text_prefix = Some(ch);
                false
            }
            'f' | 'F' | 't' | 'T' => {
                self.pending_find = Some(find_kind(ch));
                false
            }
            'g' => {
                self.pending_g = true;
                false
            }
            'G' => {
                let count = self.count.take().unwrap_or(0);
                self.reset_pending();
                if let Some(target) =
                    motion::resolve_cursor_motion(editor, &Motion::LastLine, count)
                {
                    editor.set_cursor(target);
                }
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
                }
                false
            }
            _ => {
                if let Some(motion) = motion_for_char(ch) {
                    let count = self.count.take().unwrap_or(1).max(1);
                    self.reset_pending();
                    if let Some(target) = motion::resolve_cursor_motion(editor, &motion, count) {
                        editor.set_cursor(target);
                    }
                } else {
                    self.reset_pending();
                }
                false
            }
        }
    }

    fn reset_pending_for_visual_operator(&mut self) {
        self.count = None;
        self.pending_g = false;
        self.pending_find = None;
        self.pending_text_prefix = None;
        self.pending_register = false;
        self.pending_replace = false;
    }
}
