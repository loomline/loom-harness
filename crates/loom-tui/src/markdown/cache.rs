//! Incremental streaming Markdown cache and block boundary detection.

use ratatui::text::Line;

use crate::highlight::StreamingCodeHighlighter;
use crate::theme::Theme;

use super::math;
use super::render_markdown;
use super::render_markdown_with_code_cache;

fn is_list_marker(content: &str) -> bool {
    let bytes = content.as_bytes();
    if bytes.len() >= 2 && matches!(bytes[0], b'-' | b'*' | b'+') && bytes[1].is_ascii_whitespace()
    {
        return true;
    }
    let mut index = 0usize;
    while index < bytes.len() && bytes[index].is_ascii_digit() && index < 9 {
        index += 1;
    }
    index > 0
        && index + 1 < bytes.len()
        && matches!(bytes[index], b'.' | b')')
        && bytes[index + 1].is_ascii_whitespace()
}

fn looks_like_link_def(line: &str) -> bool {
    let trimmed = line.trim_start_matches([' ', '\t']);
    trimmed.starts_with('[') && trimmed.contains("]:")
}

fn fence_marker(trimmed: &str) -> Option<(char, usize)> {
    let first = trimmed.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let run = trimmed.chars().take_while(|ch| *ch == first).count();
    if run < 3 {
        return None;
    }
    if first == '`' && trimmed[run..].contains('`') {
        return None;
    }
    Some((first, run))
}

fn closes_fence(trimmed: &str, ch: char, len: usize) -> bool {
    let run = trimmed
        .chars()
        .take_while(|candidate| *candidate == ch)
        .count();
    run >= len && trimmed[run..].trim().is_empty()
}

fn commit_boundary(markdown: &str) -> usize {
    let mut fence: Option<(char, usize)> = None;
    let mut display_math: Option<&'static str> = None;
    let mut pending_blank_end: Option<usize> = None;
    let mut candidate = 0usize;
    let mut offset = 0usize;
    for raw in markdown.split_inclusive('\n') {
        let line = raw.strip_suffix('\n').unwrap_or(raw);
        let line = line.strip_suffix('\r').unwrap_or(line);
        let trimmed = line.trim_start_matches([' ', '\t']);
        if let Some((ch, len)) = fence {
            if closes_fence(trimmed, ch, len) {
                fence = None;
            }
            pending_blank_end = None;
            offset += raw.len();
            continue;
        }
        if let Some((ch, len)) = fence_marker(trimmed) {
            fence = Some((ch, len));
            pending_blank_end = None;
            offset += raw.len();
            continue;
        }
        if let Some(close_delim) = display_math {
            if trimmed.contains(close_delim) {
                display_math = None;
            }
            pending_blank_end = None;
            offset += raw.len();
            continue;
        }
        if let Some(open_delim) = unclosed_display_math_delim(trimmed) {
            display_math = Some(open_delim);
            pending_blank_end = None;
            offset += raw.len();
            continue;
        }
        if line.trim().is_empty() {
            pending_blank_end = Some(offset + raw.len());
            offset += raw.len();
            continue;
        }
        if looks_like_link_def(line) {
            return 0;
        }
        if let Some(blank_end) = pending_blank_end.take() {
            let indent: usize = line
                .chars()
                .take_while(|ch| *ch == ' ' || *ch == '\t')
                .map(|ch| if ch == '\t' { 4 } else { 1 })
                .sum();
            let continues_block =
                indent >= 2 || is_list_marker(trimmed) || trimmed.starts_with('>');
            if !continues_block {
                candidate = candidate.max(blank_end);
            }
        }
        offset += raw.len();
    }
    candidate
}

fn unclosed_display_math_delim(trimmed: &str) -> Option<&'static str> {
    if let Some(rest) = trimmed.strip_prefix("$$")
        && !rest.contains("$$")
    {
        return Some("$$");
    }
    if let Some(rest) = trimmed.strip_prefix("\\[")
        && !rest.contains("\\]")
    {
        return Some("\\]");
    }
    None
}

/// Strip a trailing incomplete closing backtick/tilde fence line inside an
/// open fenced code block during streaming.
///
/// Leaves complete closing fences, newline-terminated lines, and lines outside
/// open fences untouched so code blocks do not flicker mid-stream.
pub fn trim_partial_closing_fences(source: &str) -> &str {
    let mut fence: Option<(char, usize)> = None;
    let mut offset = 0usize;
    let mut last_line_start = 0usize;
    let mut last_line = "";
    let mut last_ended_with_nl = false;

    for raw in source.split_inclusive('\n') {
        last_line_start = offset;
        last_ended_with_nl = raw.ends_with('\n');
        let line = raw.trim_end_matches(['\r', '\n']);
        last_line = line;
        let spaces = line.bytes().take_while(|b| *b == b' ').count();
        let trimmed = if spaces <= 3 { &line[spaces..] } else { line };
        if let Some((ch, len)) = fence {
            if spaces <= 3 && closes_fence(trimmed, ch, len) {
                fence = None;
            }
        } else if spaces <= 3
            && let Some((ch, len)) = fence_marker(trimmed)
        {
            fence = Some((ch, len));
        }
        offset += raw.len();
    }

    let Some((ch, len)) = fence else {
        return source;
    };
    if last_ended_with_nl || last_line.is_empty() {
        return source;
    }
    let spaces = last_line.bytes().take_while(|b| *b == b' ').count();
    if spaces > 3 {
        return source;
    }
    let trimmed = &last_line[spaces..];
    let run = trimmed.chars().take_while(|c| *c == ch).count();
    if run >= 1 && run < len && trimmed[run..].trim().is_empty() {
        &source[..last_line_start]
    } else {
        source
    }
}

fn has_open_fence(source: &str) -> bool {
    let mut fence: Option<(char, usize)> = None;
    for raw in source.split_inclusive('\n') {
        let line = raw.trim_end_matches(['\r', '\n']);
        let spaces = line.bytes().take_while(|b| *b == b' ').count();
        if spaces > 3 {
            continue;
        }
        let trimmed = &line[spaces..];
        if let Some((ch, len)) = fence {
            if closes_fence(trimmed, ch, len) {
                fence = None;
            }
        } else if let Some((ch, len)) = fence_marker(trimmed) {
            fence = Some((ch, len));
        }
    }
    fence.is_some()
}

fn trim_incomplete_table_tail(source: &str) -> &str {
    if source.is_empty() || source.ends_with('\n') || has_open_fence(source) {
        return source;
    }
    let last_start = source.rfind('\n').map_or(0, |pos| pos + 1);
    let last_line = source[last_start..].trim_end_matches('\r');
    let trimmed = last_line.trim_start_matches([' ', '\t']);
    if !trimmed.starts_with('|') {
        return source;
    }
    let trimmed_end = trimmed.trim_end();
    let looks_like_separator = trimmed_end
        .chars()
        .all(|c| matches!(c, '|' | '-' | ':' | ' ' | '\t'));
    if looks_like_separator && !trimmed_end.ends_with('|') {
        return &source[..last_start];
    }
    if last_start > 0 && !trimmed_end.ends_with('|') {
        let prev_chunk = &source[..last_start - 1];
        let prev_start = prev_chunk.rfind('\n').map_or(0, |pos| pos + 1);
        let prev_trimmed = prev_chunk[prev_start..].trim_start_matches([' ', '\t']);
        if prev_trimmed.starts_with('|') {
            return &source[..last_start];
        }
    }
    source
}

/// Apply streaming holdback for partial closing fences, unclosed display math
/// blocks, and incomplete trailing table lines.
pub(crate) fn streaming_holdback(source: &str) -> &str {
    let mut view = trim_partial_closing_fences(source);
    if let Some(pending_start) = math::pending_display_start(view) {
        view = &view[..pending_start];
    }
    trim_incomplete_table_tail(view)
}

/// Incremental Markdown renderer for streaming assistant output.
///
/// Complete top-level blocks ending at a blank line outside a fenced code
/// block are cached per width and theme. Appends reuse committed lines and
/// re-parse only the unstable tail; shrinking, source changes, width changes,
/// and theme changes reset the cache. Output always equals
/// [`render_markdown`] on the full text.
#[derive(Debug)]
pub struct MarkdownCache {
    width: usize,
    theme: Option<Theme>,
    source: String,
    committed_len: usize,
    committed_lines: Vec<Line<'static>>,
    code_highlighters: Vec<StreamingCodeHighlighter>,
    rendered: Vec<Line<'static>>,
}

impl MarkdownCache {
    /// Create an empty cache.
    pub fn new() -> Self {
        Self {
            width: 0,
            theme: None,
            source: String::new(),
            committed_len: 0,
            committed_lines: Vec::new(),
            code_highlighters: Vec::new(),
            rendered: Vec::new(),
        }
    }

    fn reset(&mut self, width: usize, theme: &Theme) {
        self.width = width;
        self.theme = Some(*theme);
        self.source.clear();
        self.committed_len = 0;
        self.committed_lines.clear();
        self.code_highlighters.clear();
        self.rendered.clear();
    }

    /// Render `markdown`, reusing committed blocks from previous calls.
    pub fn render(&mut self, markdown: &str, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let compatible = self.theme.as_ref() == Some(theme)
            && self.width == width
            && markdown.starts_with(&self.source);
        if !compatible {
            self.reset(width, theme);
        } else if markdown == self.source {
            return self.rendered.clone();
        }

        let boundary = commit_boundary(markdown);
        if boundary < self.committed_len {
            self.committed_len = 0;
            self.committed_lines.clear();
            self.code_highlighters.clear();
        }
        if boundary > self.committed_len {
            let segment = &markdown[self.committed_len..boundary];
            let segment_lines = render_markdown(segment, width, theme);
            if !segment_lines.is_empty() {
                if !self.committed_lines.is_empty() {
                    self.committed_lines.push(Line::default());
                }
                self.committed_lines.extend(segment_lines);
            }
            self.committed_len = boundary;
            self.code_highlighters.clear();
        }
        let tail = if self.committed_len <= markdown.len() {
            &markdown[self.committed_len..]
        } else {
            markdown
        };
        let tail_lines = render_markdown_with_code_cache(
            tail,
            width,
            theme,
            false,
            Some(&mut self.code_highlighters),
        );
        let mut result = self.committed_lines.clone();
        if !tail_lines.is_empty() {
            if !result.is_empty() {
                result.push(Line::default());
            }
            result.extend(tail_lines);
        }

        self.source.clear();
        self.source.push_str(markdown);
        self.rendered = result.clone();
        result
    }

    /// Streaming-aware render that holds back partial closing fences, unclosed
    /// display math blocks, and incomplete trailing table lines while
    /// `!finalized`. Once `finalized` is `true`, renders the full `source`.
    pub fn render_streaming(
        &mut self,
        source: &str,
        finalized: bool,
        width: usize,
        theme: &Theme,
    ) -> Vec<Line<'static>> {
        let effective = if finalized {
            source
        } else {
            streaming_holdback(source)
        };
        self.render(effective, width, theme)
    }
}

impl Default for MarkdownCache {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_marker_detection() {
        assert!(is_list_marker("- item"));
        assert!(is_list_marker("* item"));
        assert!(is_list_marker("+ item"));
        assert!(is_list_marker("12. item"));
        assert!(is_list_marker("3) item"));
        assert!(!is_list_marker("-item"));
        assert!(!is_list_marker("---"));
        assert!(!is_list_marker("text"));
    }

    #[test]
    fn commit_boundary_skips_fences_and_continuing_blocks() {
        assert_eq!(commit_boundary("one\n\ntwo"), 5);
        assert_eq!(commit_boundary("one\n\n```\ncode\n\nmore\n```\n\n"), 0);
        assert_eq!(commit_boundary("one\n\n```\ncode\n```\n\ntwo"), 19);
        assert_eq!(commit_boundary("- a\n\n- b"), 0);
    }

    #[test]
    fn empty_input_renders_no_lines() {
        let theme = Theme::dark();
        assert!(render_markdown("", 40, &theme).is_empty());
        assert!(render_markdown("   \n\n", 40, &theme).is_empty());
    }

    #[test]
    fn trim_partial_closing_fences_strips_only_incomplete_open_fence_closers() {
        assert_eq!(
            trim_partial_closing_fences("```rust\nlet x = 1;\n`"),
            "```rust\nlet x = 1;\n"
        );
        assert_eq!(
            trim_partial_closing_fences("```rust\nlet x = 1;\n  ``"),
            "```rust\nlet x = 1;\n"
        );
        assert_eq!(
            trim_partial_closing_fences("~~~~\ncode\n~~~"),
            "~~~~\ncode\n"
        );
        // Complete closing fence stays intact.
        assert_eq!(
            trim_partial_closing_fences("```rust\nlet x = 1;\n```"),
            "```rust\nlet x = 1;\n```"
        );
        // Newline-terminated line inside fence stays intact.
        assert_eq!(
            trim_partial_closing_fences("```rust\nlet x = 1;\n`\n"),
            "```rust\nlet x = 1;\n`\n"
        );
        // Not inside a fence stays intact.
        assert_eq!(
            trim_partial_closing_fences("plain text\n``"),
            "plain text\n``"
        );
        // Code line starting with backtick stays intact.
        assert_eq!(
            trim_partial_closing_fences("```rust\nlet x = 1;\n`foo"),
            "```rust\nlet x = 1;\n`foo"
        );
    }

    #[test]
    fn render_streaming_holds_back_unclosed_math_and_partial_table_rows() {
        let theme = Theme::dark();
        let mut cache = MarkdownCache::new();

        let partial_math = "Intro\n\n$$\n\\frac{1}{2}";
        let streaming = cache.render_streaming(partial_math, false, 40, &theme);
        let text: String = streaming
            .iter()
            .flat_map(|l| l.spans.iter().map(|s| s.content.as_ref()))
            .collect();
        assert_eq!(text, "Intro");

        let partial_table = "| A | B |\n| --- | ---";
        let streaming_tbl = cache.render_streaming(partial_table, false, 40, &theme);
        let tbl_text: String = streaming_tbl
            .iter()
            .flat_map(|l| l.spans.iter().map(|s| s.content.as_ref()))
            .collect();
        assert!(!tbl_text.contains("---"), "{tbl_text:?}");

        let complete_table = "| A | B |\n| --- | --- |\n| 1 | 2 |";
        let final_tbl = cache.render_streaming(complete_table, true, 40, &theme);
        let final_text: String = final_tbl
            .iter()
            .flat_map(|l| l.spans.iter().map(|s| s.content.as_ref()))
            .collect();
        assert!(
            final_text.contains('1') && final_text.contains('2'),
            "{final_text:?}"
        );
    }

    #[test]
    fn commit_boundary_does_not_split_unclosed_display_math() {
        assert_eq!(commit_boundary("intro\n\n$$\na\n\nb\n$$\n\ntail"), 19);
        assert_eq!(commit_boundary("intro\n\n$$\na\n\nb\n"), 0);
    }
}
