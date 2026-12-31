#![allow(dead_code)]

use loom_tui::display_width;
use ratatui::text::Line;

pub fn line_text(line: &Line<'_>) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}

pub fn lines_to_text(lines: &[Line<'static>]) -> String {
    lines.iter().map(line_text).collect::<Vec<_>>().join("\n")
}

pub fn line_width(line: &Line<'_>) -> usize {
    line.spans
        .iter()
        .map(|span| display_width(span.content.as_ref()))
        .sum()
}

pub fn max_line_width(lines: &[Line<'static>]) -> usize {
    lines.iter().map(line_width).max().unwrap_or(0)
}

pub fn assert_fits(lines: &[Line<'static>], width: usize) {
    assert!(
        max_line_width(lines) <= width,
        "line exceeded width {width}: {:?}",
        lines_to_text(lines)
    );
}

pub fn assert_no_control(lines: &[Line<'static>]) {
    for line in lines {
        let text = line_text(line);
        assert!(
            !text.chars().any(|ch| ch.is_control()),
            "control character leaked: {text:?}"
        );
        assert!(!text.contains('\u{1b}'), "escape byte leaked: {text:?}");
    }
}
