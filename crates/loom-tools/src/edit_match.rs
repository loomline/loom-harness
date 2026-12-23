//! 4-tier deterministic fuzzy matching for file edits.

/// Matching tier selected for an edit hunk, ordered from strictest to loosest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchMode {
    Exact,
    TrailingWhitespace,
    WhitespaceNormalized,
    UnicodeNormalized,
}

impl MatchMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Exact => "exact",
            Self::TrailingWhitespace => "trailing_whitespace",
            Self::WhitespaceNormalized => "whitespace_normalized",
            Self::UnicodeNormalized => "unicode_normalized",
        }
    }
}

/// One matched byte range in LF-normalized file text paired with its replacement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchedReplacement {
    pub start: usize,
    pub end: usize,
    pub replacement: String,
    pub mode: MatchMode,
}

struct LineSpan<'a> {
    start: usize,
    content_end: usize,
    full_end: usize,
    text: &'a str,
}

fn split_line_spans(content: &str) -> Vec<LineSpan<'_>> {
    let mut spans = Vec::new();
    let mut offset = 0usize;
    let bytes = content.as_bytes();
    for (index, &byte) in bytes.iter().enumerate() {
        if byte == b'\n' {
            spans.push(LineSpan {
                start: offset,
                content_end: index,
                full_end: index + 1,
                text: &content[offset..index],
            });
            offset = index + 1;
        }
    }
    if offset < content.len() {
        spans.push(LineSpan {
            start: offset,
            content_end: content.len(),
            full_end: content.len(),
            text: &content[offset..],
        });
    }
    spans
}

fn split_pattern_lines(pattern: &str) -> (Vec<&str>, bool) {
    if let Some(stripped) = pattern.strip_suffix('\n') {
        (stripped.split('\n').collect(), true)
    } else {
        (pattern.split('\n').collect(), false)
    }
}

fn leading_horizontal_ws(line: &str) -> &str {
    let end = line
        .char_indices()
        .find(|(_, ch)| !matches!(ch, ' ' | '\t'))
        .map_or(line.len(), |(idx, _)| idx);
    &line[..end]
}

fn base_indent<'a>(lines: &[&'a str]) -> &'a str {
    for line in lines {
        if !line.trim_matches([' ', '\t']).is_empty() {
            return leading_horizontal_ws(line);
        }
    }
    lines.first().map_or("", |line| leading_horizontal_ws(line))
}

/// Re-indent replacement lines relative to the matched block's base indentation.
fn reindent_replacement(old_text: &str, matched_block: &str, new_text: &str) -> String {
    let (old_lines, _) = split_pattern_lines(old_text);
    let (matched_lines, _) = split_pattern_lines(matched_block);
    let old_base = base_indent(&old_lines);
    let matched_base = base_indent(&matched_lines);
    if old_base == matched_base {
        return new_text.to_string();
    }
    let old_base_len = old_base.len();
    let ends_with_lf = new_text.ends_with('\n');
    let body = if ends_with_lf {
        &new_text[..new_text.len() - 1]
    } else {
        new_text
    };
    let mut out_lines: Vec<String> = Vec::new();
    for line in body.split('\n') {
        if line.trim_matches([' ', '\t']).is_empty() {
            out_lines.push(String::new());
            continue;
        }
        let remainder = if let Some(rest) = line.strip_prefix(old_base) {
            rest
        } else {
            let ws_len = leading_horizontal_ws(line).len();
            let drop_len = ws_len.min(old_base_len);
            &line[drop_len..]
        };
        out_lines.push(format!("{matched_base}{remainder}"));
    }
    let mut out = out_lines.join("\n");
    if ends_with_lf {
        out.push('\n');
    }
    out
}

fn find_exact(content: &str, old_text: &str) -> Vec<(usize, usize)> {
    content
        .match_indices(old_text)
        .map(|(start, matched)| (start, start + matched.len()))
        .collect()
}

fn find_line_matches(
    content: &str,
    old_text: &str,
    normalize_line: impl Fn(&str) -> &str,
    allow_overlap: bool,
) -> Vec<(usize, usize)> {
    let spans = split_line_spans(content);
    let (pattern_lines, has_trailing_lf) = split_pattern_lines(old_text);
    let window = pattern_lines.len();
    if window == 0 || window > spans.len() {
        return Vec::new();
    }
    let norm_pattern: Vec<&str> = pattern_lines
        .iter()
        .map(|line| normalize_line(line))
        .collect();
    let mut matches = Vec::new();
    let mut i = 0usize;
    while i + window <= spans.len() {
        let all_match = (0..window).all(|j| normalize_line(spans[i + j].text) == norm_pattern[j]);
        if all_match {
            let start = spans[i].start;
            let last = &spans[i + window - 1];
            let end = if has_trailing_lf {
                last.full_end
            } else {
                last.content_end
            };
            matches.push((start, end));
            if allow_overlap {
                i += 1;
            } else {
                i += window;
            }
        } else {
            i += 1;
        }
    }
    matches
}

fn normalize_unicode_confusable(ch: char) -> char {
    match ch {
        '\u{2018}' | '\u{2019}' => '\'',
        '\u{201C}' | '\u{201D}' => '"',
        '\u{2013}' | '\u{2014}' | '\u{2212}' => '-',
        '\u{00A0}' => ' ',
        other => other,
    }
}

fn normalize_unicode_with_map(text: &str) -> (String, Vec<usize>) {
    let mut out = String::with_capacity(text.len());
    let mut map = Vec::with_capacity(text.len() + 1);
    for (orig_idx, ch) in text.char_indices() {
        let mapped = normalize_unicode_confusable(ch);
        let mut buf = [0u8; 4];
        let encoded = mapped.encode_utf8(&mut buf);
        for _ in 0..encoded.len() {
            map.push(orig_idx);
        }
        out.push_str(encoded);
    }
    map.push(text.len());
    (out, map)
}

fn find_unicode_normalized(content: &str, old_text: &str) -> Vec<(usize, usize)> {
    let (norm_content, map) = normalize_unicode_with_map(content);
    let (norm_old, _) = normalize_unicode_with_map(old_text);
    if norm_old.is_empty() {
        return Vec::new();
    }
    norm_content
        .match_indices(&norm_old)
        .map(|(start, matched)| (map[start], map[start + matched.len()]))
        .collect()
}

/// Find matches for one edit hunk using the deterministic 4-tier ladder:
/// 1. `exact`
/// 2. `trailing_whitespace`
/// 3. `whitespace_normalized` (re-indents replacement)
/// 4. `unicode_normalized`
///
/// The next tier is attempted only if the previous tier found zero matches.
/// Finding more than one match at any tier without `replace_all` fails
/// immediately.
pub fn match_hunk(
    content: &str,
    old_text: &str,
    new_text: &str,
    replace_all: bool,
    display_path: &str,
) -> Result<Vec<MatchedReplacement>, String> {
    let exact = find_exact(content, old_text);
    if !exact.is_empty() {
        return build_results(
            exact,
            MatchMode::Exact,
            replace_all,
            display_path,
            |_, _| new_text.to_string(),
        );
    }

    let trailing = find_line_matches(
        content,
        old_text,
        |line| line.trim_end_matches([' ', '\t']),
        !replace_all,
    );
    if !trailing.is_empty() {
        return build_results(
            trailing,
            MatchMode::TrailingWhitespace,
            replace_all,
            display_path,
            |_, _| new_text.to_string(),
        );
    }

    let ws_norm = find_line_matches(
        content,
        old_text,
        |line| line.trim_matches([' ', '\t']),
        !replace_all,
    );
    if !ws_norm.is_empty() {
        return build_results(
            ws_norm,
            MatchMode::WhitespaceNormalized,
            replace_all,
            display_path,
            |start, end| reindent_replacement(old_text, &content[start..end], new_text),
        );
    }

    let unicode = find_unicode_normalized(content, old_text);
    if !unicode.is_empty() {
        return build_results(
            unicode,
            MatchMode::UnicodeNormalized,
            replace_all,
            display_path,
            |_, _| new_text.to_string(),
        );
    }

    Err(format!("old_string not found in {display_path}"))
}

fn build_results(
    ranges: Vec<(usize, usize)>,
    mode: MatchMode,
    replace_all: bool,
    display_path: &str,
    make_replacement: impl Fn(usize, usize) -> String,
) -> Result<Vec<MatchedReplacement>, String> {
    let count = ranges.len();
    if count > 1 && !replace_all {
        return Err(format!(
            "old_string appears {count} times in {display_path}; provide more context or set replace_all"
        ));
    }
    let selected = if replace_all {
        &ranges[..]
    } else {
        &ranges[..1]
    };
    Ok(selected
        .iter()
        .map(|&(start, end)| MatchedReplacement {
            start,
            end,
            replacement: make_replacement(start, end),
            mode,
        })
        .collect())
}
