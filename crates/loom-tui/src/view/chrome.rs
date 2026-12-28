//! Backend-neutral bordered box rendering shared by scene composition.
//!
//! The widget renderers produce full-region styled lines (borders, padding, and
//! content) so the same scene can be drawn to a ratatui frame or consumed by an
//! inline renderer without depending on a ratatui `Frame`.

use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::width::{display_width, truncate_to_width};

/// Inner content area of a bordered box with one column of horizontal padding.
///
/// Matches `Block::bordered().padding(Padding::horizontal(1)).inner(rect)`.
pub(crate) fn box_inner(rect: Rect) -> Rect {
    Rect::new(
        rect.x.saturating_add(2),
        rect.y.saturating_add(1),
        rect.width.saturating_sub(4),
        rect.height.saturating_sub(2),
    )
}

/// Render a bordered box occupying exactly `rect` rows of `rect.width` cells.
///
/// `inner_lines` are placed in the inner content area from the top; rows past
/// the inner height are ignored and missing rows stay blank. Any content wider
/// than the inner width is clipped without an ellipsis, matching the default
/// ratatui paragraph and block title behavior.
pub(crate) fn framed_box(
    rect: Rect,
    title: Option<&Line<'static>>,
    border_style: Style,
    inner_lines: &[Line<'static>],
) -> Vec<Line<'static>> {
    framed_box_with_titles(rect, title, None, border_style, inner_lines)
}

/// Render a bordered box with optional left-aligned and right-aligned titles
/// embedded in the top border row.
pub(crate) fn framed_box_with_titles(
    rect: Rect,
    left_title: Option<&Line<'static>>,
    right_title: Option<&Line<'static>>,
    border_style: Style,
    inner_lines: &[Line<'static>],
) -> Vec<Line<'static>> {
    if rect.width == 0 || rect.height == 0 {
        return Vec::new();
    }
    let width = rect.width as usize;
    let height = rect.height as usize;
    let inner_width = rect.width.saturating_sub(4) as usize;
    let inner_height = rect.height.saturating_sub(2) as usize;
    let mut lines = Vec::with_capacity(height);
    lines.push(top_row_with_titles(
        width,
        left_title,
        right_title,
        border_style,
    ));
    for row in 1..height.saturating_sub(1) {
        let content = if inner_width > 0 && row - 1 < inner_height {
            inner_lines.get(row - 1)
        } else {
            None
        };
        lines.push(middle_row(width, inner_width, content, border_style));
    }
    if height >= 2 {
        lines.push(bottom_row(width, border_style));
    }
    lines
}

fn collect_title_spans(title: &Line<'static>, budget: usize) -> (Vec<Span<'static>>, usize) {
    let mut spans = Vec::new();
    let mut used = 0usize;
    for span in &title.spans {
        if used >= budget {
            break;
        }
        let piece = truncate_to_width(span.content.as_ref(), budget - used);
        if piece.is_empty() {
            break;
        }
        used += display_width(piece);
        spans.push(Span::styled(
            piece.to_string(),
            title.style.patch(span.style),
        ));
    }
    (spans, used)
}

fn top_row_with_titles(
    width: usize,
    left_title: Option<&Line<'static>>,
    right_title: Option<&Line<'static>>,
    border_style: Style,
) -> Line<'static> {
    if width == 1 {
        return Line::from(Span::styled("┌", border_style));
    }
    let inner_width = width - 2;
    let mut spans = vec![Span::styled("┌", border_style)];
    let (right_spans, right_used) = match right_title {
        Some(title) if inner_width > 0 => collect_title_spans(title, inner_width),
        _ => (Vec::new(), 0),
    };
    let left_budget = if right_used > 0 {
        inner_width.saturating_sub(right_used + 1)
    } else {
        inner_width
    };
    let (left_spans, left_used) = match left_title {
        Some(title) if left_budget > 0 => collect_title_spans(title, left_budget),
        _ => (Vec::new(), 0),
    };
    spans.extend(left_spans);
    let fill = inner_width.saturating_sub(left_used + right_used);
    if fill > 0 {
        spans.push(Span::styled("─".repeat(fill), border_style));
    }
    spans.extend(right_spans);
    spans.push(Span::styled("┐", border_style));
    Line::from(spans)
}

fn middle_row(
    width: usize,
    inner_width: usize,
    content: Option<&Line<'static>>,
    border_style: Style,
) -> Line<'static> {
    if width == 1 {
        return Line::from(Span::styled("│", border_style));
    }
    let mut spans = vec![Span::styled("│", border_style)];
    let interior_width = width - 2;
    if interior_width > 0 {
        spans.push(Span::raw(" "));
        if inner_width > 0 {
            match content {
                Some(line) => spans.extend(clipped_spans(line, inner_width)),
                None => spans.push(Span::raw(" ".repeat(inner_width))),
            }
        }
        let right_padding = interior_width.saturating_sub(1 + inner_width);
        if right_padding > 0 {
            spans.push(Span::raw(" ".repeat(right_padding)));
        }
    }
    spans.push(Span::styled("│", border_style));
    Line::from(spans)
}

fn bottom_row(width: usize, border_style: Style) -> Line<'static> {
    if width == 1 {
        return Line::from(Span::styled("└", border_style));
    }
    let inner_width = width - 2;
    Line::from(vec![
        Span::styled("└", border_style),
        Span::styled("─".repeat(inner_width), border_style),
        Span::styled("┘", border_style),
    ])
}

/// Clip a line to `width` cells and pad the remainder with unstyled spaces.
fn clipped_spans(line: &Line<'static>, width: usize) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut used = 0usize;
    for span in &line.spans {
        if used >= width {
            break;
        }
        let piece = truncate_to_width(span.content.as_ref(), width - used);
        if piece.is_empty() {
            break;
        }
        used += display_width(piece);
        spans.push(Span::styled(
            piece.to_string(),
            line.style.patch(span.style),
        ));
    }
    if used < width {
        spans.push(Span::raw(" ".repeat(width - used)));
    }
    spans
}
