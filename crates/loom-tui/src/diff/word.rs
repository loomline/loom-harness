//! Intra-line word-diff computation and token/syntax span composition.

use ratatui::style::Style;
use ratatui::text::Span;

use crate::highlight::HighlightToken;
use crate::term::ColorDepth;
use crate::theme::Theme;

use super::{DiffLineKind, ParsedDiffLine};

/// Maximum contiguous equal-length `-`/`+` block size eligible for word diff.
pub(super) const MAX_WORD_DIFF_BLOCK: usize = 8;
/// Maximum byte length of either line before skipping word diff.
const MAX_WORD_DIFF_BYTES: usize = 4096;
/// Maximum token count on either line before skipping word diff.
const MAX_WORD_DIFF_TOKENS: usize = 512;
/// Maximum DP matrix area (`old_mid * new_mid`) before marking middle as changed.
const MAX_LCS_CELLS: usize = 16_384;

/// One contiguous word-diff segment within a line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct WordSpan {
    pub(super) text: String,
    pub(super) changed: bool,
}

/// Pair contiguous equal-length `Del` and `Add` blocks (up to
/// [`MAX_WORD_DIFF_BLOCK`]) and return optional word-diff spans indexed by
/// `parsed` position.
pub(super) fn compute_block_word_diffs(
    parsed: &[ParsedDiffLine],
    enabled: bool,
) -> Vec<Option<Vec<WordSpan>>> {
    let mut result: Vec<Option<Vec<WordSpan>>> = vec![None; parsed.len()];
    if !enabled {
        return result;
    }
    let mut idx = 0usize;
    while idx < parsed.len() {
        if parsed[idx].kind != DiffLineKind::Del {
            idx += 1;
            continue;
        }
        let del_start = idx;
        while idx < parsed.len() && parsed[idx].kind == DiffLineKind::Del {
            idx += 1;
        }
        let del_end = idx;
        let add_start = idx;
        while idx < parsed.len() && parsed[idx].kind == DiffLineKind::Add {
            idx += 1;
        }
        let add_end = idx;
        let del_len = del_end - del_start;
        let add_len = add_end - add_start;
        if del_len > 0 && del_len == add_len && del_len <= MAX_WORD_DIFF_BLOCK {
            for offset in 0..del_len {
                if let Some((old_spans, new_spans)) = compute_word_diff(
                    &parsed[del_start + offset].content,
                    &parsed[add_start + offset].content,
                ) {
                    result[del_start + offset] = Some(old_spans);
                    result[add_start + offset] = Some(new_spans);
                }
            }
        }
    }
    result
}

/// Compute intra-line word diff spans for a single old/new line pair.
///
/// Strips common leading whitespace first so indentation stays unhighlighted,
/// then diffs word/whitespace/punctuation tokens. Returns `None` if inputs are
/// identical or exceed size guards.
pub(super) fn compute_word_diff(old: &str, new: &str) -> Option<(Vec<WordSpan>, Vec<WordSpan>)> {
    if old == new || old.len() > MAX_WORD_DIFF_BYTES || new.len() > MAX_WORD_DIFF_BYTES {
        return None;
    }
    let prefix_bytes = common_leading_whitespace_bytes(old, new);
    let indent = &old[..prefix_bytes];
    let old_rest = &old[prefix_bytes..];
    let new_rest = &new[prefix_bytes..];

    let old_tokens = tokenize(old_rest);
    let new_tokens = tokenize(new_rest);
    if old_tokens.len() > MAX_WORD_DIFF_TOKENS || new_tokens.len() > MAX_WORD_DIFF_TOKENS {
        return None;
    }

    let common_prefix = old_tokens
        .iter()
        .zip(new_tokens.iter())
        .take_while(|(a, b)| a == b)
        .count();
    let old_rem = old_tokens.len() - common_prefix;
    let new_rem = new_tokens.len() - common_prefix;
    let max_suffix = old_rem.min(new_rem);
    let mut common_suffix = 0usize;
    while common_suffix < max_suffix
        && old_tokens[old_tokens.len() - 1 - common_suffix]
            == new_tokens[new_tokens.len() - 1 - common_suffix]
    {
        common_suffix += 1;
    }

    let old_mid_end = old_tokens.len() - common_suffix;
    let new_mid_end = new_tokens.len() - common_suffix;
    let old_mid = &old_tokens[common_prefix..old_mid_end];
    let new_mid = &new_tokens[common_prefix..new_mid_end];

    let (old_mid_flags, new_mid_flags) = lcs_changed_flags(old_mid, new_mid);

    let mut old_spans = Vec::new();
    let mut new_spans = Vec::new();
    push_word_span(&mut old_spans, indent, false);
    push_word_span(&mut new_spans, indent, false);

    for tok in &old_tokens[..common_prefix] {
        push_word_span(&mut old_spans, tok, false);
    }
    for (tok, changed) in old_mid.iter().zip(old_mid_flags) {
        push_word_span(&mut old_spans, tok, changed);
    }
    for tok in &old_tokens[old_mid_end..] {
        push_word_span(&mut old_spans, tok, false);
    }

    for tok in &new_tokens[..common_prefix] {
        push_word_span(&mut new_spans, tok, false);
    }
    for (tok, changed) in new_mid.iter().zip(new_mid_flags) {
        push_word_span(&mut new_spans, tok, changed);
    }
    for tok in &new_tokens[new_mid_end..] {
        push_word_span(&mut new_spans, tok, false);
    }

    Some((old_spans, new_spans))
}

fn common_leading_whitespace_bytes(a: &str, b: &str) -> usize {
    let mut len = 0usize;
    for (ca, cb) in a.chars().zip(b.chars()) {
        if ca == cb && ca.is_whitespace() {
            len += ca.len_utf8();
        } else {
            break;
        }
    }
    len
}

fn tokenize(text: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let mut iter = text.char_indices().peekable();
    while let Some((start, ch)) = iter.next() {
        let mut end = start + ch.len_utf8();
        if ch.is_alphanumeric() || ch == '_' {
            while let Some(&(_, next)) = iter.peek() {
                if next.is_alphanumeric() || next == '_' {
                    end += next.len_utf8();
                    iter.next();
                } else {
                    break;
                }
            }
        } else if ch.is_whitespace() {
            while let Some(&(_, next)) = iter.peek() {
                if next.is_whitespace() {
                    end += next.len_utf8();
                    iter.next();
                } else {
                    break;
                }
            }
        }
        tokens.push(&text[start..end]);
    }
    tokens
}

fn lcs_changed_flags(old_mid: &[&str], new_mid: &[&str]) -> (Vec<bool>, Vec<bool>) {
    let m = old_mid.len();
    let n = new_mid.len();
    if m == 0 || n == 0 || m.saturating_mul(n) > MAX_LCS_CELLS {
        return (vec![true; m], vec![true; n]);
    }
    let cols = n + 1;
    let mut dp = vec![0u16; (m + 1) * cols];
    for i in (0..m).rev() {
        for j in (0..n).rev() {
            dp[i * cols + j] = if old_mid[i] == new_mid[j] {
                dp[(i + 1) * cols + (j + 1)] + 1
            } else {
                dp[(i + 1) * cols + j].max(dp[i * cols + (j + 1)])
            };
        }
    }
    let mut old_changed = vec![true; m];
    let mut new_changed = vec![true; n];
    let mut i = 0usize;
    let mut j = 0usize;
    while i < m && j < n {
        if old_mid[i] == new_mid[j] {
            old_changed[i] = false;
            new_changed[j] = false;
            i += 1;
            j += 1;
        } else if dp[(i + 1) * cols + j] >= dp[i * cols + (j + 1)] {
            i += 1;
        } else {
            j += 1;
        }
    }
    (old_changed, new_changed)
}

fn push_word_span(spans: &mut Vec<WordSpan>, text: &str, changed: bool) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = spans.last_mut()
        && last.changed == changed
    {
        last.text.push_str(text);
    } else {
        spans.push(WordSpan {
            text: text.to_string(),
            changed,
        });
    }
}

/// Overlay syntax highlight tokens and intra-line word-diff emphasis onto a
/// single line's content, keeping exact character fidelity.
pub(super) fn compose_content_spans(
    content: &str,
    syntax: &[HighlightToken],
    word_diff: Option<&[WordSpan]>,
    base_style: Style,
    emphasis_style: Style,
    theme: &Theme,
) -> Vec<Span<'static>> {
    if content.is_empty() {
        return Vec::new();
    }
    let has_syntax = !syntax.is_empty() && theme.color_depth != ColorDepth::None;
    let has_word = word_diff.is_some_and(|w| w.iter().any(|s| s.changed));
    if !has_syntax && !has_word {
        return vec![Span::styled(content.to_string(), base_style)];
    }

    let chars: Vec<char> = content.chars().collect();
    let len = chars.len();
    let mut styles = vec![base_style; len];

    if has_syntax {
        let mut cursor = 0usize;
        for token in syntax {
            let count = token.text.chars().count();
            let end = (cursor + count).min(len);
            for slot in &mut styles[cursor..end] {
                if let Some(fg) = token.fg {
                    slot.fg = Some(fg);
                }
                if !token.modifiers.is_empty() {
                    *slot = slot.add_modifier(token.modifiers);
                }
            }
            cursor = end;
            if cursor >= len {
                break;
            }
        }
    }

    if let Some(spans) = word_diff {
        let mut cursor = 0usize;
        for seg in spans {
            let count = seg.text.chars().count();
            let end = (cursor + count).min(len);
            if seg.changed {
                for slot in &mut styles[cursor..end] {
                    if let Some(bg) = emphasis_style.bg {
                        slot.bg = Some(bg);
                    }
                    *slot = slot.add_modifier(emphasis_style.add_modifier);
                    if theme.color_depth == ColorDepth::None {
                        slot.fg = None;
                    }
                }
            }
            cursor = end;
            if cursor >= len {
                break;
            }
        }
    }

    let mut out: Vec<Span<'static>> = Vec::new();
    let mut cur_style = styles[0];
    let mut buf = String::new();
    for (ch, style) in chars.into_iter().zip(styles) {
        if style == cur_style {
            buf.push(ch);
        } else {
            out.push(Span::styled(std::mem::take(&mut buf), cur_style));
            cur_style = style;
            buf.push(ch);
        }
    }
    if !buf.is_empty() {
        out.push(Span::styled(buf, cur_style));
    }
    out
}
