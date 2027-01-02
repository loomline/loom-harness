//! Vim operator execution, registers, paste, replace, and dot repeat.

use super::motion::{self, RangeSpec};
use super::{ChangeTarget, InsertEntry, LastChange, Operator, RegisterContent, VimMode, VimState};
use crate::editor::{Atom, Editor};
use crate::width::sanitize_text;

/// Maximum expanded byte size produced by a single Vim paste operation.
const MAX_PASTE_EXPANDED_BYTES: usize = 1024 * 1024;
/// Maximum expanded atom count produced by a single Vim paste operation.
const MAX_PASTE_EXPANDED_ATOMS: usize = 100_000;

fn bounded_paste_copies(
    unit_bytes: usize,
    unit_atoms: usize,
    sep_bytes: usize,
    sep_atoms: usize,
    requested: usize,
) -> usize {
    let requested = requested.clamp(1, super::MAX_VIM_COUNT);
    if unit_bytes > MAX_PASTE_EXPANDED_BYTES || unit_atoms > MAX_PASTE_EXPANDED_ATOMS {
        return 1;
    }
    let step_bytes = unit_bytes.saturating_add(sep_bytes);
    let max_by_bytes = (MAX_PASTE_EXPANDED_BYTES - unit_bytes)
        .checked_div(step_bytes)
        .map_or(requested, |extra| 1 + extra);
    let step_atoms = unit_atoms.saturating_add(sep_atoms);
    let max_by_atoms = (MAX_PASTE_EXPANDED_ATOMS - unit_atoms)
        .checked_div(step_atoms)
        .map_or(requested, |extra| 1 + extra);
    requested.min(max_by_bytes).min(max_by_atoms).max(1)
}

fn has_rich_atoms(atoms: &[Atom]) -> bool {
    atoms
        .iter()
        .any(|atom| matches!(atom, Atom::Paste(_) | Atom::Mention { .. }))
}

fn first_line_non_blank_offset_atoms(atoms: &[Atom]) -> usize {
    atoms
        .iter()
        .take_while(|atom| matches!(atom, Atom::Text(t) if t == " " || t == "\t"))
        .count()
}

fn atoms_slice(editor: &Editor, start: usize, end: usize) -> Vec<Atom> {
    let atoms = editor.atoms();
    let len = atoms.len();
    let start = start.min(len);
    let end = end.clamp(start, len);
    atoms[start..end].to_vec()
}

fn paste_atoms_at(editor: &mut Editor, insert_at: usize, inserted: Vec<Atom>, cursor_after: usize) {
    let at = insert_at.min(editor.atoms().len());
    editor.replace_range_with_atoms(at, at, inserted);
    editor.set_cursor(cursor_after);
}

fn insert_plain_text(editor: &mut Editor, text: &str) {
    for ch in text.chars() {
        if ch == '\n' {
            editor.newline();
        } else {
            editor.insert_char(ch);
        }
    }
}

fn first_line_non_blank_offset(text: &str) -> usize {
    let line = text.split('\n').next().unwrap_or("");
    line.chars()
        .take_while(|ch| *ch == ' ' || *ch == '\t')
        .count()
}

/// Move the cursor (and for `o`/`O`, open a line) before entering Insert mode.
pub(super) fn apply_insert_entry(editor: &mut Editor, entry: InsertEntry) {
    match entry {
        InsertEntry::Insert => editor.finish_change_group(),
        InsertEntry::Append => {
            let len = editor.atoms().len();
            let cursor = editor.cursor();
            let on_content = cursor < len && !motion::is_newline_atom(&editor.atoms()[cursor]);
            if on_content {
                editor.set_cursor(cursor + 1);
            } else {
                editor.finish_change_group();
            }
        }
        InsertEntry::InsertLineStart => {
            let (start, _) = motion::line_bounds(editor.atoms(), editor.cursor());
            editor.set_cursor(start);
        }
        InsertEntry::AppendLineEnd => {
            let (_, end) = motion::line_bounds(editor.atoms(), editor.cursor());
            editor.set_cursor(end);
        }
        InsertEntry::OpenBelow => {
            if editor.atoms().is_empty() {
                editor.finish_change_group();
                return;
            }
            let len = editor.atoms().len();
            let cursor = editor.cursor();
            let (_, line_end) = motion::line_bounds(editor.atoms(), cursor);
            let has_newline = line_end < len && motion::is_newline_atom(&editor.atoms()[line_end]);
            if has_newline {
                if line_end + 1 < len {
                    // There is a following line: insert an empty line before it.
                    let index = line_end + 1;
                    editor.insert_line_break(index, index);
                } else {
                    // The current line already ends with a trailing newline.
                    editor.set_cursor(len);
                }
            } else {
                let insert_at = line_end;
                editor.insert_line_break(insert_at, insert_at + 1);
            }
        }
        InsertEntry::OpenAbove => {
            if editor.atoms().is_empty() {
                editor.finish_change_group();
                return;
            }
            let (start, _) = motion::line_bounds(editor.atoms(), editor.cursor());
            editor.insert_line_break(start, start);
        }
    }
}

impl VimState {
    pub(super) fn replace_chars(&mut self, editor: &mut Editor, ch: char, count: usize) -> bool {
        let replacement = sanitize_text(&ch.to_string());
        if replacement.is_empty() {
            return false;
        }
        let (cursor, available) = {
            let atoms = editor.atoms();
            let cursor = editor.cursor();
            if cursor >= atoms.len() {
                return false;
            }
            let (_, line_end) = motion::line_bounds(atoms, cursor);
            (cursor, line_end.saturating_sub(cursor))
        };
        if available == 0 {
            return false;
        }
        let count = count.max(1).min(available);
        let start = cursor;
        let end = start + count;
        let text = replacement.repeat(count);
        editor.replace_range(start, end, &text);
        let after = editor.cursor();
        editor.set_cursor(after.saturating_sub(1));
        motion::clamp_normal_cursor(editor);
        true
    }

    pub(super) fn paste(
        &mut self,
        editor: &mut Editor,
        before: bool,
        register: Option<char>,
        count: usize,
    ) -> bool {
        let content = if let Some(name) = register {
            match self.registers.get(&name) {
                Some(content) => content.clone(),
                None => {
                    self.reset_pending();
                    return false;
                }
            }
        } else if let Some(content) = self.unnamed_register.clone() {
            content
        } else {
            self.reset_pending();
            return false;
        };
        let count = count.clamp(1, super::MAX_VIM_COUNT);
        if content.text.is_empty() && !content.linewise {
            self.reset_pending();
            return false;
        }
        let rich = has_rich_atoms(&content.atoms);
        let unit_bytes = content.text.len();
        let unit_atoms = if rich {
            content.atoms.len()
        } else {
            content.text.chars().count()
        };
        let (sep_bytes, sep_atoms) = if content.linewise { (1, 1) } else { (0, 0) };
        let count = bounded_paste_copies(unit_bytes, unit_atoms, sep_bytes, sep_atoms, count);
        let mut edited = false;
        if content.linewise {
            if rich {
                let cap = content
                    .atoms
                    .len()
                    .saturating_mul(count)
                    .saturating_add(count)
                    .min(MAX_PASTE_EXPANDED_ATOMS);
                let mut repeated = Vec::with_capacity(cap);
                for index in 0..count {
                    if index > 0 {
                        repeated.push(Atom::Text("\n".to_string()));
                    }
                    repeated.extend(content.atoms.iter().cloned());
                }
                let offset = first_line_non_blank_offset_atoms(&repeated);
                let len = editor.atoms().len();
                if len == 0 {
                    if !repeated.is_empty() {
                        let end = repeated.len();
                        paste_atoms_at(editor, 0, repeated, offset.min(end));
                        edited = true;
                    }
                } else if before {
                    let cursor = editor.cursor();
                    let (line_start, _) = motion::line_bounds(editor.atoms(), cursor);
                    repeated.push(Atom::Text("\n".to_string()));
                    paste_atoms_at(editor, line_start, repeated, line_start + offset);
                    edited = true;
                } else {
                    let cursor = editor.cursor();
                    let (_, line_end) = motion::line_bounds(editor.atoms(), cursor);
                    let has_newline =
                        line_end < len && motion::is_newline_atom(&editor.atoms()[line_end]);
                    if has_newline {
                        let insert_at = line_end + 1;
                        repeated.push(Atom::Text("\n".to_string()));
                        paste_atoms_at(editor, insert_at, repeated, insert_at + offset);
                    } else {
                        let insert_at = len;
                        let mut block = Vec::with_capacity(repeated.len() + 1);
                        block.push(Atom::Text("\n".to_string()));
                        block.extend(repeated);
                        paste_atoms_at(editor, insert_at, block, insert_at + 1 + offset);
                    }
                    edited = true;
                }
            } else {
                let repeated = if count == 1 {
                    content.text.clone()
                } else {
                    let mut joined = String::new();
                    for index in 0..count {
                        if index > 0 {
                            joined.push('\n');
                        }
                        joined.push_str(&content.text);
                    }
                    joined
                };
                let len = editor.atoms().len();
                if len == 0 {
                    if !repeated.is_empty() {
                        editor.replace_range(0, 0, &repeated);
                        let offset = first_line_non_blank_offset(&repeated);
                        editor.set_cursor(offset.min(editor.atoms().len()));
                        edited = true;
                    }
                } else if before {
                    let cursor = editor.cursor();
                    let (line_start, _) = motion::line_bounds(editor.atoms(), cursor);
                    let block = format!("{repeated}\n");
                    editor.replace_range(line_start, line_start, &block);
                    let new_cursor = line_start + first_line_non_blank_offset(&repeated);
                    editor.set_cursor(new_cursor);
                    edited = true;
                } else {
                    let cursor = editor.cursor();
                    let (_, line_end) = motion::line_bounds(editor.atoms(), cursor);
                    let has_newline =
                        line_end < len && motion::is_newline_atom(&editor.atoms()[line_end]);
                    if has_newline {
                        let insert_at = line_end + 1;
                        let block = format!("{repeated}\n");
                        editor.replace_range(insert_at, insert_at, &block);
                        let new_cursor = insert_at + first_line_non_blank_offset(&repeated);
                        editor.set_cursor(new_cursor);
                    } else {
                        let insert_at = len;
                        let block = format!("\n{repeated}");
                        editor.replace_range(insert_at, insert_at, &block);
                        let new_cursor = insert_at + 1 + first_line_non_blank_offset(&repeated);
                        editor.set_cursor(new_cursor);
                    }
                    edited = true;
                }
            }
        } else if rich {
            let cap = content
                .atoms
                .len()
                .saturating_mul(count)
                .min(MAX_PASTE_EXPANDED_ATOMS);
            let mut repeated = Vec::with_capacity(cap);
            for _ in 0..count {
                repeated.extend(content.atoms.iter().cloned());
            }
            let len = editor.atoms().len();
            let cursor = editor.cursor();
            let insert_at = if before {
                cursor.min(len)
            } else if len == 0 {
                0
            } else {
                (cursor + 1).min(len)
            };
            let inserted_len = repeated.len();
            paste_atoms_at(
                editor,
                insert_at,
                repeated,
                (insert_at + inserted_len).saturating_sub(1),
            );
            edited = inserted_len > 0;
        } else {
            let text = if count == 1 {
                content.text.clone()
            } else {
                content.text.repeat(count)
            };
            let len = editor.atoms().len();
            let cursor = editor.cursor();
            let insert_at = if before {
                cursor.min(len)
            } else if len == 0 {
                0
            } else {
                (cursor + 1).min(len)
            };
            editor.replace_range(insert_at, insert_at, &text);
            let after = editor.cursor();
            editor.set_cursor(after.saturating_sub(1));
            edited = !text.is_empty();
        }
        if edited {
            motion::clamp_normal_cursor(editor);
        }
        self.reset_pending();
        edited
    }

    pub(super) fn apply_operator(
        &mut self,
        editor: &mut Editor,
        operator: Operator,
        target: ChangeTarget,
        register: Option<char>,
        record: bool,
    ) -> bool {
        let for_change = operator == Operator::Change;
        let Some(spec) = motion::resolve_target(editor, &target, for_change) else {
            self.reset_pending();
            return false;
        };
        self.apply_operator_spec(editor, operator, spec, Some(target), register, record)
    }

    pub(super) fn apply_visual_operator(
        &mut self,
        editor: &mut Editor,
        operator: Operator,
    ) -> bool {
        let for_change = operator == Operator::Change;
        let Some((spec, target)) = self.resolve_visual_spec(editor, for_change) else {
            if self.visual_anchor.is_some() && editor.atoms().is_empty() {
                self.mode = VimMode::Normal;
                self.visual_anchor = None;
            }
            self.reset_pending();
            return false;
        };
        let register = self.selected_register.take();
        self.apply_operator_spec(editor, operator, spec, Some(target), register, true)
    }

    fn apply_operator_spec(
        &mut self,
        editor: &mut Editor,
        operator: Operator,
        spec: RangeSpec,
        target: Option<ChangeTarget>,
        register: Option<char>,
        record: bool,
    ) -> bool {
        let had_visual = matches!(self.mode, VimMode::Visual | VimMode::VisualLine);
        let text = editor.expanded_range(spec.text_start, spec.text_end);
        let atoms = atoms_slice(editor, spec.text_start, spec.text_end);
        let content = RegisterContent {
            text,
            atoms,
            linewise: spec.linewise,
        };
        match operator {
            Operator::Yank => {
                if !content.text.is_empty() || spec.linewise {
                    self.store_register(register, content);
                }
                if had_visual {
                    self.mode = VimMode::Normal;
                    self.visual_anchor = None;
                    editor.set_cursor(spec.start.min(editor.atoms().len()));
                    motion::clamp_normal_cursor(editor);
                }
                self.reset_pending();
                false
            }
            Operator::Delete => {
                if spec.start == spec.end {
                    if had_visual {
                        self.mode = VimMode::Normal;
                        self.visual_anchor = None;
                        motion::clamp_normal_cursor(editor);
                    }
                    self.reset_pending();
                    return false;
                }
                if !content.text.is_empty() || spec.linewise {
                    self.store_register(register, content);
                }
                let deleted = editor.delete_range(spec.start, spec.end, false);
                if deleted {
                    motion::clamp_normal_cursor(editor);
                } else {
                    editor.set_cursor(spec.start.min(editor.atoms().len()));
                }
                if had_visual {
                    self.mode = VimMode::Normal;
                    self.visual_anchor = None;
                }
                self.reset_pending();
                if deleted
                    && record
                    && let Some(target) = target
                {
                    self.last_change = Some(LastChange::Operator {
                        operator: Operator::Delete,
                        target,
                        register,
                        insert: None,
                    });
                }
                deleted
            }
            Operator::Change => {
                if !content.text.is_empty() || spec.linewise {
                    self.store_register(register, content);
                }
                let deleted = editor.delete_range(spec.start, spec.end, true);
                if !deleted {
                    editor.set_cursor(spec.start.min(editor.atoms().len()));
                }
                self.mode = VimMode::Insert;
                self.visual_anchor = None;
                self.insert_entry = None;
                self.insert_prefix = target.map(|target| (target, register));
                self.insert_capture.clear();
                self.escape_pending = None;
                self.reset_pending();
                deleted
            }
        }
    }

    pub(super) fn repeat_last_change(&mut self, editor: &mut Editor) -> bool {
        let Some(change) = self.last_change.clone() else {
            return false;
        };
        match change {
            LastChange::Operator {
                operator,
                target,
                register,
                insert,
            } => match operator {
                Operator::Yank => false,
                Operator::Delete => {
                    self.apply_operator(editor, Operator::Delete, target, register, false)
                }
                Operator::Change => {
                    let Some(spec) = motion::resolve_target(editor, &target, true) else {
                        self.reset_pending();
                        return false;
                    };
                    let text = editor.expanded_range(spec.text_start, spec.text_end);
                    let atoms = atoms_slice(editor, spec.text_start, spec.text_end);
                    let content = RegisterContent {
                        text,
                        atoms,
                        linewise: spec.linewise,
                    };
                    if !content.text.is_empty() || spec.linewise {
                        self.store_register(register, content);
                    }
                    let deleted = editor.delete_range(spec.start, spec.end, true);
                    if !deleted {
                        editor.set_cursor(spec.start.min(editor.atoms().len()));
                    }
                    let inserted = match insert {
                        Some(insert_text) if !insert_text.is_empty() => {
                            insert_plain_text(editor, &insert_text);
                            let cursor = editor.cursor().saturating_sub(1);
                            editor.set_cursor(cursor);
                            true
                        }
                        _ => {
                            editor.finish_change_group();
                            false
                        }
                    };
                    motion::clamp_normal_cursor(editor);
                    self.mode = VimMode::Normal;
                    self.visual_anchor = None;
                    self.reset_pending();
                    deleted || inserted
                }
            },
            LastChange::Insert { entry, text } => {
                apply_insert_entry(editor, entry);
                if !text.is_empty() {
                    insert_plain_text(editor, &text);
                    let cursor = editor.cursor().saturating_sub(1);
                    editor.set_cursor(cursor);
                }
                motion::clamp_normal_cursor(editor);
                self.reset_pending();
                !text.is_empty()
            }
            LastChange::Replace { ch, count } => self.replace_chars(editor, ch, count),
            LastChange::Paste {
                before,
                register,
                count,
            } => self.paste(editor, before, register, count),
        }
    }
}
