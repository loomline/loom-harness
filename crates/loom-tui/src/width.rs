//! Display width, truncation, sanitization, and wrapping helpers.
//!
//! Width is measured in terminal cells with `unicode-width`. Tabs count as
//! four columns, and control characters other than newline contribute zero
//! width. All slicing and wrapping operates on grapheme clusters so combining
//! marks and emoji sequences stay intact.

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const TAB_WIDTH: usize = 4;
const ELLIPSIS: &str = "…";
const ELLIPSIS_WIDTH: usize = 1;

fn grapheme_width(grapheme: &str) -> usize {
    if grapheme == "\t" {
        return TAB_WIDTH;
    }
    if grapheme == "\n" {
        return 0;
    }
    if !grapheme.chars().any(char::is_control) {
        return UnicodeWidthStr::width(grapheme);
    }
    grapheme
        .chars()
        .map(|ch| {
            if ch == '\t' {
                TAB_WIDTH
            } else if ch.is_control() {
                0
            } else {
                UnicodeWidthChar::width(ch).unwrap_or(0)
            }
        })
        .sum()
}

/// Terminal cell width of a single line of text.
///
/// Tabs count as four columns. Control characters, including newline, count as
/// zero; callers split multi-line text before measuring each line.
pub fn display_width(text: &str) -> usize {
    text.graphemes(true).map(grapheme_width).sum()
}

/// Longest prefix of `text` whose display width fits in `width` cells.
///
/// Never splits a grapheme cluster. If the first grapheme is wider than
/// `width`, returns an empty string.
pub fn truncate_to_width(text: &str, width: usize) -> &str {
    let mut used = 0usize;
    let mut end = 0usize;
    for grapheme in text.graphemes(true) {
        let current = grapheme_width(grapheme);
        if used + current > width {
            break;
        }
        used += current;
        end += grapheme.len();
    }
    &text[..end]
}

/// Truncate `text` to `width` cells, appending `…` when text is cut.
///
/// `width == 0` yields an empty string. When `width == 1`, any wider text
/// becomes a single ellipsis. A wide grapheme that does not fit in the space
/// left for the ellipsis is dropped rather than overflowing.
pub fn truncate_with_ellipsis(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if display_width(text) <= width {
        return text.to_string();
    }
    if width <= ELLIPSIS_WIDTH {
        return ELLIPSIS.to_string();
    }
    let mut out = String::from(truncate_to_width(text, width - ELLIPSIS_WIDTH));
    out.push_str(ELLIPSIS);
    out
}

/// Replace tabs with four spaces and strip control and bidi override characters.
///
/// ANSI CSI/OSC/DCS/APC/PM/SOS escape sequences, NUL, carriage returns, C1
/// controls, and bidi embedding/override controls are removed so untrusted text
/// cannot manipulate the terminal or reorder rendered text. Newlines are
/// preserved.
pub fn sanitize_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\n' => out.push('\n'),
            '\t' => out.push_str("    "),
            '\u{1b}' => match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for next in chars.by_ref() {
                        if ('\u{40}'..='\u{7e}').contains(&next) {
                            break;
                        }
                    }
                }
                // OSC (`]`), DCS (`P`), APC (`_`), PM (`^`), and SOS (`X`)
                // payloads run until ST (`\x1b\\`), BEL (`\x07`), or EOF.
                Some(']' | 'P' | '_' | '^' | 'X') => {
                    chars.next();
                    while let Some(next) = chars.next() {
                        if next == '\u{07}' {
                            break;
                        }
                        if next == '\u{1b}' {
                            if chars.peek() == Some(&'\\') {
                                chars.next();
                            }
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            },
            '\r' => {}
            ch if ch.is_control() => {}
            ch if is_bidi_control(ch) => {}
            ch => out.push(ch),
        }
    }
    out
}

fn is_bidi_control(ch: char) -> bool {
    matches!(
        ch,
        '\u{061C}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
    )
}

/// Wrap plain text to `width` cells.
///
/// Explicit newlines always start a new row. Each line soft-wraps greedily at
/// spaces, dropping spaces at wrap points; words wider than `width` break by
/// grapheme cluster. Leading indentation stays on the first row. `width == 0`
/// behaves like width 1. Empty text returns one empty row.
pub fn wrap_text(text: &str, width: usize) -> Vec<String> {
    let mut rows = Vec::new();
    for line in text.split('\n') {
        let cells: Vec<StyledGrapheme> = line
            .graphemes(true)
            .map(|grapheme| StyledGrapheme {
                text: grapheme.to_string(),
                style: Style::default(),
            })
            .collect();
        for row in wrap_cells(&cells, width) {
            rows.push(row.into_iter().map(|cell| cell.text).collect());
        }
    }
    rows
}

/// Wrap a styled line to `width` cells, preserving span styles per fragment.
///
/// Uses the same width rules as [`wrap_text`]: spaces are wrap opportunities,
/// long words break by grapheme cluster, and `\n` inside a span starts a new
/// row. Adjacent fragments with identical styles are merged into one span.
pub fn wrap_line(line: Line<'static>, width: usize) -> Vec<Line<'static>> {
    let line_style = line.style;
    let alignment = line.alignment;
    let mut rows = Vec::new();
    let mut cells: Vec<StyledGrapheme> = Vec::new();

    for span in line.spans {
        for grapheme in span.content.graphemes(true) {
            if grapheme == "\n" {
                for row in wrap_cells(&cells, width) {
                    rows.push(row_to_line(row, line_style, alignment));
                }
                cells.clear();
            } else {
                cells.push(StyledGrapheme {
                    text: grapheme.to_string(),
                    style: span.style,
                });
            }
        }
    }
    for row in wrap_cells(&cells, width) {
        rows.push(row_to_line(row, line_style, alignment));
    }
    rows
}

#[derive(Debug, Clone)]
struct StyledGrapheme {
    text: String,
    style: Style,
}

fn is_break_space(text: &str) -> bool {
    text == " "
}

fn trim_trailing_spaces(row: &mut Vec<StyledGrapheme>) {
    if row.iter().any(|cell| !is_break_space(&cell.text)) {
        while row.last().is_some_and(|cell| is_break_space(&cell.text)) {
            row.pop();
        }
    }
}

fn wrap_cells(cells: &[StyledGrapheme], width: usize) -> Vec<Vec<StyledGrapheme>> {
    let width = width.max(1);
    if cells.is_empty() {
        return vec![Vec::new()];
    }

    let mut rows = Vec::new();
    let total = cells.len();
    let mut start = 0usize;

    while start < total {
        let mut end = start;
        let mut used = 0usize;
        while end < total {
            let current = grapheme_width(&cells[end].text);
            if used + current > width {
                break;
            }
            used += current;
            end += 1;
        }

        if end == total {
            rows.push(cells[start..].to_vec());
            break;
        }
        if end == start {
            // A single grapheme wider than the row still has to be emitted;
            // refusing it would loop forever.
            rows.push(vec![cells[start].clone()]);
            start += 1;
            continue;
        }

        if is_break_space(&cells[end].text) {
            // The overflowing grapheme is a space: the row fits as-is and the
            // space run at the wrap point is dropped.
            let mut row = cells[start..end].to_vec();
            trim_trailing_spaces(&mut row);
            rows.push(row);
            let mut next = end;
            while next < total && is_break_space(&cells[next].text) {
                next += 1;
            }
            start = next;
            continue;
        }

        let break_at = (start + 1..end).rev().find(|&index| {
            is_break_space(&cells[index].text)
                && cells[start..index]
                    .iter()
                    .any(|cell| !is_break_space(&cell.text))
        });

        match break_at {
            Some(index) => {
                let mut row = cells[start..index].to_vec();
                trim_trailing_spaces(&mut row);
                rows.push(row);
                let mut next = index;
                while next < total && is_break_space(&cells[next].text) {
                    next += 1;
                }
                start = next;
            }
            None => {
                // No usable space in the prefix: split the word by grapheme.
                rows.push(cells[start..end].to_vec());
                start = end;
            }
        }
    }

    rows
}

fn row_to_line(
    row: Vec<StyledGrapheme>,
    line_style: Style,
    alignment: Option<ratatui::layout::Alignment>,
) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    for cell in row {
        if let Some(last) = spans.last_mut()
            && last.style == cell.style
        {
            last.content.to_mut().push_str(&cell.text);
            continue;
        }
        spans.push(Span::styled(cell.text, cell.style));
    }
    let mut line = Line::from(spans);
    line.style = line_style;
    line.alignment = alignment;
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::{Color, Modifier};

    #[test]
    fn widths_for_ascii_cjk_emoji_combining_and_controls() {
        assert_eq!(display_width("hello"), 5);
        assert_eq!(display_width(""), 0);
        assert_eq!(display_width("你好"), 4);
        assert_eq!(display_width("a你b"), 4);
        assert_eq!(display_width("😀"), 2);
        assert_eq!(display_width("e\u{301}"), 1);
        assert_eq!(display_width("a\tb"), 6);
        assert_eq!(display_width("\x07"), 0);
        assert_eq!(display_width("a\nb"), 2);
        // ZWJ emoji sequence stays a single two-cell cluster.
        assert_eq!(display_width("👨‍👩‍👧‍👦"), 2);
    }

    #[test]
    fn truncate_respects_graphemes_and_wide_boundaries() {
        assert_eq!(truncate_to_width("hello", 3), "hel");
        assert_eq!(truncate_to_width("hello", 0), "");
        assert_eq!(truncate_to_width("hello", 10), "hello");
        assert_eq!(truncate_to_width("你好", 1), "");
        assert_eq!(truncate_to_width("你好", 2), "你");
        assert_eq!(truncate_to_width("你好", 3), "你");
        assert_eq!(truncate_to_width("你好", 4), "你好");
        assert_eq!(truncate_to_width("e\u{301}abc", 1), "e\u{301}");
        assert_eq!(truncate_to_width("e\u{301}abc", 2), "e\u{301}a");
        assert_eq!(truncate_to_width("a\tb", 4), "a");
        assert_eq!(truncate_to_width("a\tb", 5), "a\t");
    }

    #[test]
    fn ellipsis_truncation_edge_widths() {
        assert_eq!(truncate_with_ellipsis("hello", 0), "");
        assert_eq!(truncate_with_ellipsis("hello", 1), "…");
        assert_eq!(truncate_with_ellipsis("hello", 4), "hel…");
        assert_eq!(truncate_with_ellipsis("hello", 5), "hello");
        assert_eq!(truncate_with_ellipsis("hello", 10), "hello");
        assert_eq!(truncate_with_ellipsis("你", 1), "…");
        assert_eq!(truncate_with_ellipsis("你好", 2), "…");
        assert_eq!(truncate_with_ellipsis("你好", 3), "你…");
        assert_eq!(truncate_with_ellipsis("a你b", 2), "a…");
        assert_eq!(truncate_with_ellipsis("a你b", 3), "a…");
        assert_eq!(truncate_with_ellipsis("a你b", 4), "a你b");
        assert_eq!(truncate_with_ellipsis("e\u{301}xyz", 2), "e\u{301}…");
    }

    #[test]
    fn sanitize_text_strips_controls_and_escapes() {
        assert_eq!(sanitize_text("a\tb"), "a    b");
        assert_eq!(sanitize_text("a\x00b\x07c"), "abc");
        assert_eq!(sanitize_text("a\x1b[31mred\x1b[0m"), "ared");
        assert_eq!(sanitize_text("a\x1b]0;title\x07b"), "ab");
        assert_eq!(sanitize_text("a\x1b]0;title\x1b\\b"), "ab");
        assert_eq!(sanitize_text("a\x1bP1$rpayload\x1b\\b"), "ab");
        assert_eq!(sanitize_text("a\x1bPdcs\x07b"), "ab");
        assert_eq!(sanitize_text("a\x1b_Ga=T,f=100;AAAA\x1b\\b"), "ab");
        assert_eq!(sanitize_text("a\x1b^pm payload\x1b\\b"), "ab");
        assert_eq!(sanitize_text("a\x1bXsos payload\x07b"), "ab");
        assert_eq!(sanitize_text("a\x1b_unterminated payload"), "a");
        assert_eq!(sanitize_text("a\r\nb"), "a\nb");
        assert_eq!(sanitize_text("\u{202e}abc"), "abc");
        assert_eq!(sanitize_text("plain"), "plain");
    }

    #[test]
    fn wrap_empty_and_explicit_newlines() {
        assert_eq!(wrap_text("", 10), vec![String::new()]);
        assert_eq!(wrap_text("\n", 10), vec!["".to_string(), "".to_string()]);
        assert_eq!(
            wrap_text("a\nb", 10),
            vec!["a".to_string(), "b".to_string()]
        );
        assert_eq!(
            wrap_text("a\n\nb", 10),
            vec!["a".to_string(), "".to_string(), "b".to_string()]
        );
        assert_eq!(wrap_text("a\n", 10), vec!["a".to_string(), "".to_string()]);
    }

    #[test]
    fn wrap_paragraphs_and_long_words() {
        assert_eq!(
            wrap_text("hello world", 5),
            vec!["hello".to_string(), "world".to_string()]
        );
        assert_eq!(
            wrap_text("hello world", 7),
            vec!["hello".to_string(), "world".to_string()]
        );
        assert_eq!(
            wrap_text("hello world", 11),
            vec!["hello world".to_string()]
        );
        assert_eq!(
            wrap_text("abcdefgh", 3),
            vec!["abc".to_string(), "def".to_string(), "gh".to_string()]
        );
        assert_eq!(
            wrap_text("a b c", 3),
            vec!["a b".to_string(), "c".to_string()]
        );
        assert_eq!(
            wrap_text("hello   world", 7),
            vec!["hello".to_string(), "world".to_string()]
        );
    }

    #[test]
    fn wrap_preserves_leading_indent_and_drops_wrap_spaces() {
        assert_eq!(
            wrap_text("  hello world", 10),
            vec!["  hello".to_string(), "world".to_string()]
        );
        assert_eq!(
            wrap_text("    hello", 8),
            vec!["    hell".to_string(), "o".to_string()]
        );
        assert_eq!(wrap_text("hello   ", 20), vec!["hello   ".to_string()]);
    }

    #[test]
    fn wrap_wide_and_combining_text() {
        assert_eq!(
            wrap_text("你好世界", 4),
            vec!["你好".to_string(), "世界".to_string()]
        );
        assert_eq!(
            wrap_text("你好世界", 3),
            vec![
                "你".to_string(),
                "好".to_string(),
                "世".to_string(),
                "界".to_string()
            ]
        );
        assert_eq!(
            wrap_text("e\u{301}x", 1),
            vec!["e\u{301}".to_string(), "x".to_string()]
        );
        assert_eq!(
            wrap_text("😀😀", 2),
            vec!["😀".to_string(), "😀".to_string()]
        );
        assert_eq!(wrap_text("😀😀", 4), vec!["😀😀".to_string()]);
    }

    #[test]
    fn wrap_zero_width_behaves_like_one() {
        assert_eq!(
            wrap_text("abc", 0),
            vec!["a".to_string(), "b".to_string(), "c".to_string()]
        );
        assert_eq!(
            wrap_text("你好", 0),
            vec!["你".to_string(), "好".to_string()]
        );
    }

    #[test]
    fn wrap_line_preserves_styles_across_rows() {
        let red = Style::default().fg(Color::Red);
        let blue = Style::default().fg(Color::Blue);
        let line = Line::from(vec![
            Span::styled("hello ", red),
            Span::styled("world", blue),
        ]);
        let rows = wrap_line(line, 5);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].spans.len(), 1);
        assert_eq!(rows[0].spans[0].content, "hello");
        assert_eq!(rows[0].spans[0].style, red);
        assert_eq!(rows[1].spans.len(), 1);
        assert_eq!(rows[1].spans[0].content, "world");
        assert_eq!(rows[1].spans[0].style, blue);
    }

    #[test]
    fn wrap_line_splits_word_across_span_boundary() {
        let red = Style::default().fg(Color::Red);
        let blue = Style::default()
            .fg(Color::Blue)
            .add_modifier(Modifier::BOLD);
        let line = Line::from(vec![Span::styled("abc", red), Span::styled("def", blue)]);
        let rows = wrap_line(line, 4);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].spans.len(), 2);
        assert_eq!(rows[0].spans[0].content, "abc");
        assert_eq!(rows[0].spans[0].style, red);
        assert_eq!(rows[0].spans[1].content, "d");
        assert_eq!(rows[0].spans[1].style, blue);
        assert_eq!(rows[1].spans.len(), 1);
        assert_eq!(rows[1].spans[0].content, "ef");
        assert_eq!(rows[1].spans[0].style, blue);
    }

    #[test]
    fn wrap_line_handles_newlines_and_line_style() {
        let red = Style::default().fg(Color::Red);
        let line =
            Line::from(Span::styled("one\ntwo", red)).style(Style::default().bg(Color::Black));
        let rows = wrap_line(line, 20);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].spans[0].content, "one");
        assert_eq!(rows[1].spans[0].content, "two");
        assert_eq!(rows[0].style, Style::default().bg(Color::Black));
        assert_eq!(rows[1].style, Style::default().bg(Color::Black));
        assert_eq!(rows[0].spans[0].style, red);
    }

    #[test]
    fn wrap_line_empty_line_yields_one_empty_row() {
        let rows = wrap_line(Line::default(), 10);
        assert_eq!(rows.len(), 1);
        assert!(rows[0].spans.is_empty());
    }
}
