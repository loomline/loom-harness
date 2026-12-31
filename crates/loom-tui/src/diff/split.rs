//! Side-by-side 50/50 split diff rendering with independent line-number gutters.

use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::theme::Theme;
use crate::width::{display_width, wrap_line};

use super::word::{compose_content_spans, compute_block_word_diffs};
use super::{
    DIFF_TRUNCATED_NOTICE, DiffLineKind, DiffRenderOptions, DiffStyles, ParsedDiffLine,
    diff_styles, highlight_parsed_lines, styled_wrapped,
};

const CENTER_DIVIDER: &str = " │ ";
const CENTER_DIVIDER_WIDTH: usize = 3;

struct SideSpec<'a> {
    line_num: Option<usize>,
    marker: &'a str,
    marker_style: Style,
    base_style: Style,
    gutter_style: Style,
    emphasis_style: Style,
    content: &'a str,
    syntax: &'a [crate::highlight::HighlightToken],
    word_diff: Option<&'a [super::word::WordSpan]>,
}

/// Render a side-by-side 50/50 split diff.
///
/// Returns `None` when the viewport is too narrow for independent gutters plus
/// meaningful code columns, signaling the caller to fall back to unified mode.
pub(super) fn render_split_enhanced(
    parsed: &[ParsedDiffLine],
    truncated: bool,
    theme: &Theme,
    width: usize,
    options: &DiffRenderOptions<'_>,
) -> Option<Vec<Line<'static>>> {
    if width < CENTER_DIVIDER_WIDTH + 2 {
        return None;
    }
    let usable = width - CENTER_DIVIDER_WIDTH;
    let left_col_width = usable / 2;
    let right_col_width = usable - left_col_width;

    let max_old = parsed
        .iter()
        .filter_map(|line| line.old_line)
        .max()
        .unwrap_or(0);
    let max_new = parsed
        .iter()
        .filter_map(|line| line.new_line)
        .max()
        .unwrap_or(0);
    let old_digits = max_old.to_string().len().max(2);
    let new_digits = max_new.to_string().len().max(2);
    let left_gutter_w = if options.line_numbers {
        old_digits + 3
    } else {
        0
    };
    let right_gutter_w = if options.line_numbers {
        new_digits + 3
    } else {
        0
    };

    if left_col_width < left_gutter_w + 8 || right_col_width < right_gutter_w + 8 {
        return None;
    }

    let left_code_w = left_col_width - left_gutter_w;
    let right_code_w = right_col_width - right_gutter_w;

    let styles = diff_styles(theme);
    let highlighted = highlight_parsed_lines(parsed, options, theme);
    let word_diffs = compute_block_word_diffs(parsed, options.word_diff);

    let layout = SplitRowLayout {
        left_col_width,
        left_code_w,
        right_code_w,
        old_digits,
        new_digits,
        show_gutter: options.line_numbers,
        styles: &styles,
        theme,
    };
    let mut out = Vec::new();
    let mut idx = 0usize;
    while idx < parsed.len() {
        let line = &parsed[idx];
        match line.kind {
            DiffLineKind::Header => {
                out.extend(styled_wrapped(&line.raw, theme.dim, width));
                idx += 1;
            }
            DiffLineKind::Hunk => {
                out.extend(styled_wrapped(&line.raw, theme.accent, width));
                idx += 1;
            }
            DiffLineKind::Context => {
                let left = SideSpec {
                    line_num: line.old_line,
                    marker: " ",
                    marker_style: styles.context_line,
                    base_style: styles.context_line,
                    gutter_style: styles.gutter,
                    emphasis_style: styles.context_line,
                    content: &line.content,
                    syntax: &highlighted[idx],
                    word_diff: None,
                };
                let right = SideSpec {
                    line_num: line.new_line,
                    marker: " ",
                    marker_style: styles.context_line,
                    base_style: styles.context_line,
                    gutter_style: styles.gutter,
                    emphasis_style: styles.context_line,
                    content: &line.content,
                    syntax: &highlighted[idx],
                    word_diff: None,
                };
                emit_split_row(&mut out, Some(&left), Some(&right), &layout);
                idx += 1;
            }
            DiffLineKind::Del | DiffLineKind::Add => {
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
                let rows = (del_end - del_start).max(add_end - add_start);
                for offset in 0..rows {
                    let left = (del_start + offset < del_end).then(|| {
                        let i = del_start + offset;
                        let item = &parsed[i];
                        SideSpec {
                            line_num: item.old_line,
                            marker: "-",
                            marker_style: styles.del_marker,
                            base_style: styles.del_line,
                            gutter_style: styles.gutter_del,
                            emphasis_style: styles.del_emphasis,
                            content: &item.content,
                            syntax: &highlighted[i],
                            word_diff: word_diffs[i].as_deref(),
                        }
                    });
                    let right = (add_start + offset < add_end).then(|| {
                        let i = add_start + offset;
                        let item = &parsed[i];
                        SideSpec {
                            line_num: item.new_line,
                            marker: "+",
                            marker_style: styles.add_marker,
                            base_style: styles.add_line,
                            gutter_style: styles.gutter_add,
                            emphasis_style: styles.add_emphasis,
                            content: &item.content,
                            syntax: &highlighted[i],
                            word_diff: word_diffs[i].as_deref(),
                        }
                    });
                    emit_split_row(&mut out, left.as_ref(), right.as_ref(), &layout);
                }
            }
        }
    }
    if truncated {
        out.extend(styled_wrapped(DIFF_TRUNCATED_NOTICE, theme.dim, width));
    }
    Some(out)
}

struct SplitRowLayout<'a> {
    left_col_width: usize,
    left_code_w: usize,
    right_code_w: usize,
    old_digits: usize,
    new_digits: usize,
    show_gutter: bool,
    styles: &'a DiffStyles,
    theme: &'a Theme,
}

fn emit_split_row(
    out: &mut Vec<Line<'static>>,
    left: Option<&SideSpec<'_>>,
    right: Option<&SideSpec<'_>>,
    layout: &SplitRowLayout<'_>,
) {
    let SplitRowLayout {
        left_col_width,
        left_code_w,
        right_code_w,
        old_digits,
        new_digits,
        show_gutter,
        styles,
        theme,
    } = *layout;
    let left_wrapped = wrap_side(left, left_code_w, theme);
    let right_wrapped = wrap_side(right, right_code_w, theme);
    let row_count = left_wrapped.len().max(right_wrapped.len()).max(1);

    let left_blank_gutter = format!("{} │ ", " ".repeat(old_digits));
    let right_blank_gutter = format!("{} │ ", " ".repeat(new_digits));

    for r in 0..row_count {
        let mut spans: Vec<Span<'static>> = Vec::new();
        let mut left_used = 0usize;

        if show_gutter {
            let (gutter, gutter_style) = match left {
                Some(spec) if r == 0 => {
                    let num = spec
                        .line_num
                        .map(|n| format!("{n:>old_digits$} │ "))
                        .unwrap_or_else(|| left_blank_gutter.clone());
                    (num, spec.gutter_style)
                }
                Some(spec) => (left_blank_gutter.clone(), spec.gutter_style),
                None => (left_blank_gutter.clone(), styles.gutter),
            };
            left_used += display_width(&gutter);
            spans.push(Span::styled(gutter, gutter_style));
        }

        if let Some(row) = left_wrapped.get(r) {
            for span in &row.spans {
                left_used += display_width(span.content.as_ref());
            }
            spans.extend(row.spans.clone());
        }
        let pad_len = left_col_width.saturating_sub(left_used);
        if pad_len > 0 {
            let pad_style = left.map_or(styles.context_line, |spec| spec.base_style);
            spans.push(Span::styled(" ".repeat(pad_len), pad_style));
        }

        spans.push(Span::styled(CENTER_DIVIDER.to_string(), styles.divider));

        if show_gutter {
            let (gutter, gutter_style) = match right {
                Some(spec) if r == 0 => {
                    let num = spec
                        .line_num
                        .map(|n| format!("{n:>new_digits$} │ "))
                        .unwrap_or_else(|| right_blank_gutter.clone());
                    (num, spec.gutter_style)
                }
                Some(spec) => (right_blank_gutter.clone(), spec.gutter_style),
                None => (right_blank_gutter.clone(), styles.gutter),
            };
            spans.push(Span::styled(gutter, gutter_style));
        }

        let mut right_used = 0usize;
        if let Some(row) = right_wrapped.get(r) {
            for span in &row.spans {
                right_used += display_width(span.content.as_ref());
            }
            spans.extend(row.spans.clone());
        }
        let right_pad_len = right_code_w.saturating_sub(right_used);
        if right_pad_len > 0 {
            let pad_style = right.map_or(styles.context_line, |spec| spec.base_style);
            spans.push(Span::styled(" ".repeat(right_pad_len), pad_style));
        }

        out.push(Line::from(spans));
    }
}

fn wrap_side(side: Option<&SideSpec<'_>>, code_width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let Some(spec) = side else {
        return Vec::new();
    };
    let mut spans = vec![Span::styled(spec.marker.to_string(), spec.marker_style)];
    spans.extend(compose_content_spans(
        spec.content,
        spec.syntax,
        spec.word_diff,
        spec.base_style,
        spec.emphasis_style,
        theme,
    ));
    wrap_line(Line::from(spans).style(spec.base_style), code_width.max(1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::{DiffLayout, DiffRenderOptions, render_unified_diff_with_options};

    #[test]
    fn split_diff_pads_right_column_with_added_line_tint() {
        let theme = Theme::dark();
        let diff = "@@ -1,1 +1,1 @@\n-old\n+new\n";
        let options = DiffRenderOptions {
            layout: DiffLayout::Split,
            file_path: None,
            line_numbers: true,
            syntax_highlight: false,
            word_diff: false,
        };
        let width = 80;
        let lines = render_unified_diff_with_options(diff, &theme, width, &options);
        let change_line = lines.get(1).expect("change row");
        let last_span = change_line.spans.last().expect("right padding span");
        assert!(
            last_span.content.as_ref().chars().all(|c| c == ' ') && !last_span.content.is_empty(),
            "expected trailing right-column padding, got {last_span:?}"
        );
        let styles = diff_styles(&theme);
        assert_eq!(last_span.style.bg, styles.add_line.bg);
        let total_w: usize = change_line
            .spans
            .iter()
            .map(|s| display_width(s.content.as_ref()))
            .sum();
        assert_eq!(total_w, width);
    }
}
