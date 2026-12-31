//! Vim motions, text objects, and operator target range resolution.
//!
//! Ranges are atom indices (`start..end`) in the editor buffer. Atoms are
//! grapheme clusters or paste blocks, so motions and operators never split a
//! grapheme or a paste block.

use super::{Bracket, ChangeTarget, Motion, TextObject};
use crate::editor::{Atom, Editor};

/// Result of resolving a motion for both cursor movement and operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MotionOutcome {
    /// Cursor position in Normal/Visual mode (may equal `atoms.len()` and is
    /// clamped by the caller when moving the cursor).
    pub target: usize,
    /// Inclusive start atom index for an operator range.
    pub start: usize,
    /// Exclusive end atom index for an operator range.
    pub end: usize,
    /// Start of the register text range.
    pub text_start: usize,
    /// Exclusive end of the register text range.
    pub text_end: usize,
    /// Whether the range is linewise.
    pub linewise: bool,
}

/// Resolved operator range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RangeSpec {
    pub start: usize,
    pub end: usize,
    pub text_start: usize,
    pub text_end: usize,
    pub linewise: bool,
}

impl RangeSpec {
    fn charwise(start: usize, end: usize) -> Self {
        Self {
            start,
            end,
            text_start: start,
            text_end: end,
            linewise: false,
        }
    }
}

impl MotionOutcome {
    fn charwise(target: usize, start: usize, end: usize) -> Self {
        Self {
            target,
            start,
            end,
            text_start: start,
            text_end: end,
            linewise: false,
        }
    }
}

pub(crate) fn is_newline_atom(atom: &Atom) -> bool {
    matches!(atom, Atom::Text(text) if text == "\n")
}

fn is_space_atom(atom: &Atom) -> bool {
    match atom {
        Atom::Text(text) => text == "\n" || text.chars().all(char::is_whitespace),
        Atom::Paste(_) | Atom::Mention { .. } => false,
    }
}

fn is_horizontal_space_atom(atom: &Atom) -> bool {
    match atom {
        Atom::Text(text) => text != "\n" && text.chars().all(char::is_whitespace),
        Atom::Paste(_) | Atom::Mention { .. } => false,
    }
}

pub(crate) fn atom_is_char(atom: &Atom, ch: char) -> bool {
    match atom {
        Atom::Text(text) => {
            let mut chars = text.chars();
            chars.next() == Some(ch) && chars.next().is_none()
        }
        Atom::Paste(_) | Atom::Mention { .. } => false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WordClass {
    Space,
    Word,
    Punct,
    Paste,
}

fn word_class(atom: &Atom, big: bool) -> WordClass {
    match atom {
        Atom::Paste(_) => {
            if big {
                WordClass::Word
            } else {
                WordClass::Paste
            }
        }
        Atom::Mention { .. } => WordClass::Word,
        Atom::Text(text) => {
            if text == "\n" || text.chars().all(char::is_whitespace) {
                WordClass::Space
            } else if big {
                WordClass::Word
            } else {
                let ch = text.chars().next().unwrap_or(' ');
                if ch.is_alphanumeric() || ch == '_' {
                    WordClass::Word
                } else {
                    WordClass::Punct
                }
            }
        }
    }
}

fn same_class(left: WordClass, right: WordClass, big: bool) -> bool {
    if big {
        matches!(left, WordClass::Space) == matches!(right, WordClass::Space)
    } else {
        left == right
    }
}

/// Logical line bounds containing `index`: `(start, end)` where `end` is the
/// newline atom index or `atoms.len()`.
pub(crate) fn line_bounds(atoms: &[Atom], index: usize) -> (usize, usize) {
    let len = atoms.len();
    let mut start = index.min(len);
    while start > 0 && !is_newline_atom(&atoms[start - 1]) {
        start -= 1;
    }
    let mut end = start;
    while end < len && !is_newline_atom(&atoms[end]) {
        end += 1;
    }
    (start, end)
}

pub(crate) fn line_count(atoms: &[Atom]) -> usize {
    atoms.iter().filter(|atom| is_newline_atom(atom)).count() + 1
}

pub(crate) fn line_index_of(atoms: &[Atom], cursor: usize) -> usize {
    let (start, _) = line_bounds(atoms, cursor);
    atoms[..start]
        .iter()
        .filter(|atom| is_newline_atom(atom))
        .count()
}

pub(crate) fn line_bounds_by_index(atoms: &[Atom], line_index: usize) -> (usize, usize) {
    let len = atoms.len();
    let mut current = 0usize;
    let mut start = 0usize;
    for (index, atom) in atoms.iter().enumerate() {
        if is_newline_atom(atom) {
            if current == line_index {
                return (start, index);
            }
            current += 1;
            start = index + 1;
        }
    }
    (start.min(len), len)
}

pub(crate) fn first_non_blank(atoms: &[Atom], start: usize, end: usize) -> usize {
    let mut index = start;
    while index < end && is_space_atom(&atoms[index]) {
        index += 1;
    }
    index
}

/// Keep the Normal/Visual cursor on an atom, preferring the last content atom
/// when the cursor sits on a line break.
pub(crate) fn clamp_normal_cursor(editor: &mut Editor) {
    let len = editor.atoms().len();
    if len == 0 {
        editor.set_cursor(0);
        return;
    }
    let mut cursor = editor.cursor().min(len - 1);
    if is_newline_atom(&editor.atoms()[cursor]) {
        let (start, _) = line_bounds(editor.atoms(), cursor);
        if start < cursor {
            cursor -= 1;
        }
    }
    editor.set_cursor(cursor);
}

fn motion_line_target(atoms: &[Atom], cursor: usize, target_line: usize) -> usize {
    let (current_start, _) = line_bounds(atoms, cursor);
    let column = cursor.saturating_sub(current_start);
    let (target_start, target_end) = line_bounds_by_index(atoms, target_line);
    let length = target_end.saturating_sub(target_start);
    if length > 0 {
        target_start + column.min(length - 1)
    } else {
        target_start
    }
}

pub(crate) fn linewise_range(
    atoms: &[Atom],
    current_line: usize,
    target_line: usize,
    for_change: bool,
) -> (usize, usize, usize, usize) {
    let first = current_line.min(target_line);
    let last = current_line.max(target_line);
    let (first_start, _) = line_bounds_by_index(atoms, first);
    let (_, last_end) = line_bounds_by_index(atoms, last);
    let text_start = first_start;
    let text_end = last_end;
    if for_change {
        return (first_start, last_end, text_start, text_end);
    }
    let len = atoms.len();
    let mut start = first_start;
    let mut end = last_end;
    if last_end < len && is_newline_atom(&atoms[last_end]) {
        end = last_end + 1;
    } else if first_start > 0 && is_newline_atom(&atoms[first_start - 1]) {
        start = first_start - 1;
    }
    (start, end, text_start, text_end)
}

fn find_char_in_line(
    atoms: &[Atom],
    cursor: usize,
    kind: super::FindKind,
    ch: char,
    count: usize,
) -> Option<usize> {
    let (start, end) = line_bounds(atoms, cursor);
    let forward = matches!(
        kind,
        super::FindKind::FindForward | super::FindKind::TillForward
    );
    if forward {
        let mut remaining = count.max(1);
        let mut found = None;
        let mut index = cursor + 1;
        while index < end {
            if atom_is_char(&atoms[index], ch) {
                remaining -= 1;
                if remaining == 0 {
                    found = Some(index);
                    break;
                }
            }
            index += 1;
        }
        let position = found?;
        match kind {
            super::FindKind::FindForward => Some(position),
            super::FindKind::TillForward => Some(position.saturating_sub(1).max(cursor)),
            _ => unreachable!(),
        }
    } else {
        let mut remaining = count.max(1);
        let mut found = None;
        let mut index = cursor;
        while index > start {
            index -= 1;
            if atom_is_char(&atoms[index], ch) {
                remaining -= 1;
                if remaining == 0 {
                    found = Some(index);
                    break;
                }
            }
        }
        let position = found?;
        match kind {
            super::FindKind::FindBackward => Some(position),
            super::FindKind::TillBackward => Some((position + 1).min(end)),
            _ => unreachable!(),
        }
    }
}

fn word_forward(atoms: &[Atom], cursor: usize, count: usize, big: bool) -> usize {
    let len = atoms.len();
    let mut index = cursor.min(len);
    for _ in 0..count.max(1) {
        if index >= len {
            break;
        }
        let class = word_class(&atoms[index], big);
        if class != WordClass::Space {
            while index < len && same_class(word_class(&atoms[index], big), class, big) {
                index += 1;
            }
        }
        while index < len && word_class(&atoms[index], big) == WordClass::Space {
            index += 1;
        }
    }
    index.min(len)
}

fn word_backward(atoms: &[Atom], cursor: usize, count: usize, big: bool) -> usize {
    let mut index = cursor.min(atoms.len());
    for _ in 0..count.max(1) {
        if index == 0 {
            break;
        }
        index -= 1;
        while index > 0 && word_class(&atoms[index], big) == WordClass::Space {
            index -= 1;
        }
        let class = word_class(&atoms[index], big);
        if class != WordClass::Space {
            while index > 0 && same_class(word_class(&atoms[index - 1], big), class, big) {
                index -= 1;
            }
        }
    }
    index
}

fn word_end(atoms: &[Atom], cursor: usize, count: usize, big: bool) -> usize {
    let len = atoms.len();
    if len == 0 {
        return 0;
    }
    let mut index = cursor.min(len - 1);
    for _ in 0..count.max(1) {
        let mut probe = index;
        if probe + 1 < len {
            probe += 1;
        } else {
            break;
        }
        while probe < len && word_class(&atoms[probe], big) == WordClass::Space {
            probe += 1;
        }
        if probe >= len {
            break;
        }
        let class = word_class(&atoms[probe], big);
        while probe + 1 < len && same_class(word_class(&atoms[probe + 1], big), class, big) {
            probe += 1;
        }
        index = probe;
    }
    index
}

fn charwise_range(cursor: usize, target: usize, inclusive: bool, len: usize) -> (usize, usize) {
    if target >= cursor {
        let end = if inclusive {
            (target + 1).min(len)
        } else {
            target.min(len)
        };
        (cursor.min(len), end.max(cursor.min(len)))
    } else {
        let start = target.min(len);
        let end = if inclusive {
            (cursor + 1).min(len)
        } else {
            cursor.min(len)
        };
        (start, end.max(start))
    }
}

pub(crate) fn resolve_motion(
    editor: &Editor,
    motion: &Motion,
    count: usize,
    for_change: bool,
) -> Option<MotionOutcome> {
    let atoms = editor.atoms();
    let len = atoms.len();
    let cursor = editor.cursor().min(len);
    let max_line = line_count(atoms).saturating_sub(1);
    match motion {
        Motion::Left => {
            let (line_start, _) = line_bounds(atoms, cursor);
            let target = cursor.saturating_sub(count.max(1)).max(line_start);
            let (start, end) = charwise_range(cursor, target, false, len);
            Some(MotionOutcome::charwise(target, start, end))
        }
        Motion::Right => {
            let (line_start, line_end) = line_bounds(atoms, cursor);
            let max = if line_end > line_start {
                line_end - 1
            } else {
                line_start
            };
            let base = cursor.min(max);
            let target = base.saturating_add(count.max(1)).min(max);
            let (start, end) = charwise_range(cursor, target, false, len);
            Some(MotionOutcome::charwise(target, start, end))
        }
        Motion::Up | Motion::Down | Motion::FirstLine | Motion::LastLine => {
            let current_line = line_index_of(atoms, cursor);
            let target_line = match motion {
                Motion::Up => current_line.saturating_sub(count.max(1)),
                Motion::Down => current_line.saturating_add(count.max(1)).min(max_line),
                Motion::FirstLine => count.max(1).saturating_sub(1).min(max_line),
                Motion::LastLine => {
                    if count == 0 {
                        max_line
                    } else {
                        count.saturating_sub(1).min(max_line)
                    }
                }
                _ => unreachable!(),
            };
            let target = match motion {
                Motion::FirstLine | Motion::LastLine => {
                    let (start, end) = line_bounds_by_index(atoms, target_line);
                    first_non_blank(atoms, start, end)
                }
                _ => motion_line_target(atoms, cursor, target_line),
            };
            let (start, end, text_start, text_end) =
                linewise_range(atoms, current_line, target_line, for_change);
            Some(MotionOutcome {
                target,
                start,
                end,
                text_start,
                text_end,
                linewise: true,
            })
        }
        Motion::WordForward | Motion::BigWordForward => {
            let big = matches!(motion, Motion::BigWordForward);
            let target = word_forward(atoms, cursor, count.max(1), big);
            let (start, end) = charwise_range(cursor, target, false, len);
            Some(MotionOutcome::charwise(target, start, end))
        }
        Motion::WordBackward | Motion::BigWordBackward => {
            let big = matches!(motion, Motion::BigWordBackward);
            let target = word_backward(atoms, cursor, count.max(1), big);
            let (start, end) = charwise_range(cursor, target, false, len);
            Some(MotionOutcome::charwise(target, start, end))
        }
        Motion::WordEnd | Motion::BigWordEnd => {
            let big = matches!(motion, Motion::BigWordEnd);
            let target = word_end(atoms, cursor, count.max(1), big).min(len);
            let inclusive = target < len;
            let (start, end) = charwise_range(cursor, target, inclusive, len);
            Some(MotionOutcome::charwise(target, start, end))
        }
        Motion::LineStart => {
            let (line_start, _) = line_bounds(atoms, cursor);
            let (start, end) = charwise_range(cursor, line_start, false, len);
            Some(MotionOutcome::charwise(line_start, start, end))
        }
        Motion::FirstNonBlank => {
            let (line_start, line_end) = line_bounds(atoms, cursor);
            let target = first_non_blank(atoms, line_start, line_end);
            let (start, end) = charwise_range(cursor, target, false, len);
            Some(MotionOutcome::charwise(target, start, end))
        }
        Motion::LineEnd => {
            let current_line = line_index_of(atoms, cursor);
            let target_line = current_line
                .saturating_add(count.max(1).saturating_sub(1))
                .min(max_line);
            let (line_start, line_end) = line_bounds_by_index(atoms, target_line);
            let has_content = line_end > line_start;
            let target = if has_content {
                line_end - 1
            } else {
                line_start
            };
            let (start, end) = if target >= cursor {
                let end = if has_content {
                    (target + 1).min(line_end).min(len)
                } else {
                    target.min(len)
                };
                (cursor.min(len), end.max(cursor.min(len)))
            } else {
                let end = (cursor + 1).min(len);
                (target.min(len), end.max(target.min(len)))
            };
            Some(MotionOutcome::charwise(target, start, end))
        }
        Motion::Find { kind, ch } => {
            let target = find_char_in_line(atoms, cursor, *kind, *ch, count.max(1))?;
            let (start, end) = charwise_range(cursor, target, true, len);
            Some(MotionOutcome::charwise(target, start, end))
        }
    }
}

fn bracket_chars(bracket: Bracket) -> (char, char) {
    match bracket {
        Bracket::Paren => ('(', ')'),
        Bracket::Square => ('[', ']'),
        Bracket::Curly => ('{', '}'),
        Bracket::Angle => ('<', '>'),
    }
}

fn find_bracket_pair(
    atoms: &[Atom],
    cursor: usize,
    open: char,
    close: char,
    exclude_close_at_cursor: bool,
) -> Option<(usize, usize)> {
    if atoms.is_empty() || cursor >= atoms.len() {
        return None;
    }
    let mut depth = 0usize;
    let mut open_index = None;
    let mut index = cursor;
    loop {
        if atom_is_char(&atoms[index], close) && !(exclude_close_at_cursor && index == cursor) {
            depth += 1;
        } else if atom_is_char(&atoms[index], open) {
            if depth == 0 {
                open_index = Some(index);
                break;
            }
            depth -= 1;
        }
        if index == 0 {
            break;
        }
        index -= 1;
    }
    let open_index = open_index?;
    let mut depth = 0usize;
    for (index, atom) in atoms.iter().enumerate().skip(open_index + 1) {
        if atom_is_char(atom, open) {
            depth += 1;
        } else if atom_is_char(atom, close) {
            if depth == 0 {
                return Some((open_index, index));
            }
            depth -= 1;
        }
    }
    None
}

fn find_quote_pair(atoms: &[Atom], cursor: usize, quote: char) -> Option<(usize, usize)> {
    let (line_start, line_end) = line_bounds(atoms, cursor);
    let mut positions = Vec::new();
    for (index, atom) in atoms.iter().enumerate().take(line_end).skip(line_start) {
        if atom_is_char(atom, quote) {
            positions.push(index);
        }
    }
    for pair in positions.chunks_exact(2) {
        let (open, close) = (pair[0], pair[1]);
        if open <= cursor && cursor <= close {
            return Some((open, close));
        }
    }
    None
}

fn resolve_word_object(
    atoms: &[Atom],
    cursor: usize,
    big: bool,
    around: bool,
) -> Option<RangeSpec> {
    let len = atoms.len();
    if cursor >= len {
        return None;
    }
    let class = word_class(&atoms[cursor], big);
    let mut start = cursor;
    while start > 0 && same_class(word_class(&atoms[start - 1], big), class, big) {
        start -= 1;
    }
    let mut end = cursor + 1;
    while end < len && same_class(word_class(&atoms[end], big), class, big) {
        end += 1;
    }
    if around {
        if class != WordClass::Space {
            let mut after = end;
            while after < len && is_horizontal_space_atom(&atoms[after]) {
                after += 1;
            }
            if after > end {
                end = after;
            } else {
                let mut before = start;
                while before > 0 && is_horizontal_space_atom(&atoms[before - 1]) {
                    before -= 1;
                }
                start = before;
            }
        } else {
            let mut after = end;
            if after < len && !is_space_atom(&atoms[after]) {
                let next_class = word_class(&atoms[after], big);
                while after < len && same_class(word_class(&atoms[after], big), next_class, big) {
                    after += 1;
                }
                end = after;
            }
        }
    }
    Some(RangeSpec::charwise(start, end))
}

pub(crate) fn resolve_text_object_with_count(
    editor: &Editor,
    object: TextObject,
    count: usize,
) -> Option<RangeSpec> {
    let atoms = editor.atoms();
    let len = atoms.len();
    let cursor = editor.cursor();
    let count = count.max(1);
    if len == 0 {
        return None;
    }
    match object {
        TextObject::InnerWord
        | TextObject::AroundWord
        | TextObject::InnerBigWord
        | TextObject::AroundBigWord => {
            let big = matches!(object, TextObject::InnerBigWord | TextObject::AroundBigWord);
            let around = matches!(object, TextObject::AroundWord | TextObject::AroundBigWord);
            let first = resolve_word_object(atoms, cursor, big, around)?;
            let start = first.start;
            let mut end = first.end;
            for _ in 1..count {
                let mut next = end;
                while next < len && is_horizontal_space_atom(&atoms[next]) {
                    next += 1;
                }
                if next >= len || is_newline_atom(&atoms[next]) {
                    break;
                }
                let next_class = word_class(&atoms[next], big);
                while next < len && same_class(word_class(&atoms[next], big), next_class, big) {
                    next += 1;
                }
                if around {
                    while next < len && is_horizontal_space_atom(&atoms[next]) {
                        next += 1;
                    }
                }
                end = next;
            }
            Some(RangeSpec::charwise(start, end))
        }
        TextObject::InnerBracket(bracket) | TextObject::AroundBracket(bracket) => {
            let (open, close) = bracket_chars(bracket);
            let mut search_from = cursor;
            let mut pair = None;
            for step in 0..count {
                let found = find_bracket_pair(atoms, search_from, open, close, step == 0)?;
                pair = Some(found);
                if step + 1 < count {
                    if found.0 == 0 {
                        return None;
                    }
                    search_from = found.0 - 1;
                }
            }
            let (open_index, close_index) = pair?;
            if matches!(object, TextObject::InnerBracket(_)) {
                Some(RangeSpec::charwise(open_index + 1, close_index))
            } else {
                Some(RangeSpec::charwise(open_index, close_index + 1))
            }
        }
        TextObject::InnerQuote(quote) | TextObject::AroundQuote(quote) => {
            let (open_index, close_index) = find_quote_pair(atoms, cursor, quote)?;
            if matches!(object, TextObject::InnerQuote(_)) {
                Some(RangeSpec::charwise(open_index + 1, close_index))
            } else {
                Some(RangeSpec::charwise(open_index, close_index + 1))
            }
        }
    }
}

pub(crate) fn resolve_target(
    editor: &Editor,
    target: &ChangeTarget,
    for_change: bool,
) -> Option<RangeSpec> {
    match target {
        ChangeTarget::Motion { motion, count } => {
            let effective = if for_change {
                let atoms = editor.atoms();
                let cursor = editor.cursor();
                let on_word =
                    cursor < atoms.len() && word_class(&atoms[cursor], false) != WordClass::Space;
                match motion {
                    // Vim treats cw/cW on a word like ce/cE so trailing
                    // whitespace is preserved.
                    Motion::WordForward if on_word => Motion::WordEnd,
                    Motion::BigWordForward if on_word => Motion::BigWordEnd,
                    _ => motion.clone(),
                }
            } else {
                motion.clone()
            };
            let outcome = resolve_motion(editor, &effective, *count, for_change)?;
            Some(RangeSpec {
                start: outcome.start,
                end: outcome.end,
                text_start: outcome.text_start,
                text_end: outcome.text_end,
                linewise: outcome.linewise,
            })
        }
        ChangeTarget::Line { count } => {
            let atoms = editor.atoms();
            let current_line = line_index_of(atoms, editor.cursor());
            let max_line = line_count(atoms).saturating_sub(1);
            let target_line = current_line
                .saturating_add((*count).max(1).saturating_sub(1))
                .min(max_line);
            let (start, end, text_start, text_end) =
                linewise_range(atoms, current_line, target_line, for_change);
            Some(RangeSpec {
                start,
                end,
                text_start,
                text_end,
                linewise: true,
            })
        }
        ChangeTarget::TextObject { object, count } => {
            resolve_text_object_with_count(editor, *object, *count)
        }
        ChangeTarget::ForwardChars { count } => {
            let atoms = editor.atoms();
            let (_, line_end) = line_bounds(atoms, editor.cursor());
            let start = editor.cursor();
            let end = start.saturating_add((*count).max(1)).min(line_end);
            Some(RangeSpec::charwise(start, end))
        }
        ChangeTarget::BackwardChars { count } => {
            let atoms = editor.atoms();
            let (line_start, _) = line_bounds(atoms, editor.cursor());
            let end = editor.cursor();
            let start = end.saturating_sub((*count).max(1)).max(line_start);
            Some(RangeSpec::charwise(start, end))
        }
    }
}

/// Resolve a single motion target without an operator, returning the clamped
/// Normal-mode cursor position (or `None` when the motion does not apply).
pub(crate) fn resolve_cursor_motion(
    editor: &Editor,
    motion: &Motion,
    count: usize,
) -> Option<usize> {
    let outcome = resolve_motion(editor, motion, count, false)?;
    let len = editor.atoms().len();
    if len == 0 {
        return Some(0);
    }
    Some(outcome.target.min(len - 1))
}
