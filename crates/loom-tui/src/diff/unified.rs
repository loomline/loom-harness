//! Unified diff rendering (both legacy plain and enhanced gutter/syntax/word modes).

use ratatui::text::{Line, Span};

use crate::theme::Theme;
use crate::width::{sanitize_text, wrap_line};

use super::word::{compose_content_spans, compute_block_word_diffs};
use super::{
    DIFF_TRUNCATED_NOTICE, DiffLineKind, DiffRenderOptions, MAX_DIFF_LINES, ParsedDiffLine,
    diff_styles, highlight_parsed_lines, style_for_line, styled_wrapped,
};

/// Legacy compact unified diff renderer without line-number gutters.
pub(super) fn render_unified_plain(diff: &str, theme: &Theme, width: usize) -> Vec<Line<'static>> {
    if diff.is_empty() {
        return Vec::new();
    }
    let cleaned = sanitize_text(diff);
    let body = cleaned.trim_end_matches('\n');
    if body.is_empty() {
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut truncated = false;
    for (index, line) in body.split('\n').enumerate() {
        if index >= MAX_DIFF_LINES {
            truncated = true;
            break;
        }
        let style = style_for_line(line, theme);
        out.extend(styled_wrapped(line, style, width));
    }
    if truncated {
        out.extend(styled_wrapped(DIFF_TRUNCATED_NOTICE, theme.dim, width));
    }
    out
}

/// Enhanced unified diff renderer with dual line-number gutters, whole-hunk
/// syntax highlighting, and intra-line word-diff emphasis.
pub(super) fn render_unified_enhanced(
    parsed: &[ParsedDiffLine],
    truncated: bool,
    theme: &Theme,
    width: usize,
    options: &DiffRenderOptions<'_>,
) -> Vec<Line<'static>> {
    let styles = diff_styles(theme);
    let highlighted = highlight_parsed_lines(parsed, options, theme);
    let word_diffs = compute_block_word_diffs(parsed, options.word_diff);

    let max_num = parsed
        .iter()
        .flat_map(|line| [line.old_line, line.new_line])
        .flatten()
        .max()
        .unwrap_or(0);
    let num_width = max_num.to_string().len().max(2);
    // Gutter format: "<old> <new> │ "
    let gutter_cols = num_width * 2 + 4;
    let show_gutter = options.line_numbers && width >= gutter_cols + 4;
    let content_width = if show_gutter {
        width - gutter_cols
    } else {
        width.max(1)
    };
    let blank_gutter = format!("{} │ ", " ".repeat(num_width * 2 + 1));

    let mut out = Vec::new();
    for (idx, line) in parsed.iter().enumerate() {
        match line.kind {
            DiffLineKind::Header => {
                out.extend(styled_wrapped(&line.raw, theme.dim, width));
            }
            DiffLineKind::Hunk => {
                out.extend(styled_wrapped(&line.raw, theme.accent, width));
            }
            DiffLineKind::Context | DiffLineKind::Del | DiffLineKind::Add => {
                let (line_style, marker, marker_style, gutter_style, emphasis_style) =
                    match line.kind {
                        DiffLineKind::Add => (
                            styles.add_line,
                            "+",
                            styles.add_marker,
                            styles.gutter_add,
                            styles.add_emphasis,
                        ),
                        DiffLineKind::Del => (
                            styles.del_line,
                            "-",
                            styles.del_marker,
                            styles.gutter_del,
                            styles.del_emphasis,
                        ),
                        _ => (
                            styles.context_line,
                            " ",
                            styles.context_line,
                            styles.gutter,
                            styles.context_line,
                        ),
                    };

                let mut spans = vec![Span::styled(marker.to_string(), marker_style)];
                let content_spans = compose_content_spans(
                    &line.content,
                    &highlighted[idx],
                    word_diffs[idx].as_deref(),
                    line_style,
                    emphasis_style,
                    theme,
                );
                spans.extend(content_spans);
                let wrapped = wrap_line(Line::from(spans).style(line_style), content_width);

                if !show_gutter {
                    out.extend(wrapped);
                    continue;
                }

                let old_str = line
                    .old_line
                    .map(|n| format!("{n:>num_width$}"))
                    .unwrap_or_else(|| " ".repeat(num_width));
                let new_str = line
                    .new_line
                    .map(|n| format!("{n:>num_width$}"))
                    .unwrap_or_else(|| " ".repeat(num_width));
                let gutter = format!("{old_str} {new_str} │ ");

                for (row_idx, row) in wrapped.into_iter().enumerate() {
                    let prefix = if row_idx == 0 {
                        gutter.clone()
                    } else {
                        blank_gutter.clone()
                    };
                    let mut row_spans = Vec::with_capacity(row.spans.len() + 1);
                    row_spans.push(Span::styled(prefix, gutter_style));
                    row_spans.extend(row.spans);
                    out.push(Line::from(row_spans).style(line_style));
                }
            }
        }
    }
    if truncated {
        out.extend(styled_wrapped(DIFF_TRUNCATED_NOTICE, theme.dim, width));
    }
    out
}
