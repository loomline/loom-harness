//! Incremental streaming Markdown cache and block boundary detection.

use ratatui::text::Line;

use crate::theme::Theme;

use super::render_markdown;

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
            rendered: Vec::new(),
        }
    }

    fn reset(&mut self, width: usize, theme: &Theme) {
        self.width = width;
        self.theme = Some(*theme);
        self.source.clear();
        self.committed_len = 0;
        self.committed_lines.clear();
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
        }
        let tail = if self.committed_len <= markdown.len() {
            &markdown[self.committed_len..]
        } else {
            markdown
        };
        let tail_lines = render_markdown(tail, width, theme);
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
}
