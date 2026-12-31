//! Backend-neutral bordered box rendering shared by scene composition.
//!
//! The widget renderers produce full-region styled lines (borders, padding, and
//! content) so the same scene can be drawn to a ratatui frame or consumed by an
//! inline renderer without depending on a ratatui `Frame`.

use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::theme::Theme;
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

/// Compute `(thumb_start, thumb_len)` in rows for a vertical scrollbar track.
///
/// Returns `None` when the document fits in the viewport or `track_height` is
/// zero. Rounds thumb position to the nearest row so top maps to `0` and
/// bottom maps to `track_height - thumb_len`.
pub(crate) fn scrollbar_thumb_metrics(
    total_rows: usize,
    viewport_rows: usize,
    scroll_offset: usize,
    track_height: usize,
) -> Option<(usize, usize)> {
    if track_height == 0 || viewport_rows == 0 || total_rows <= viewport_rows {
        return None;
    }
    let max_offset = total_rows - viewport_rows;
    let clamped_offset = scroll_offset.min(max_offset);
    let thumb_len = ((viewport_rows as u128 * track_height as u128) / total_rows as u128)
        .max(1)
        .min(track_height as u128) as usize;
    let max_thumb_start = track_height - thumb_len;
    let thumb_start = if max_thumb_start == 0 {
        0
    } else {
        ((clamped_offset as u128 * max_thumb_start as u128 + (max_offset as u128 / 2))
            / max_offset as u128) as usize
    };
    Some((thumb_start.min(max_thumb_start), thumb_len))
}

/// Render a 1-column right-edge scrollbar rail occupying `area.height` rows.
///
/// Returns an empty vector when `total_rows <= viewport_rows` or `area` is
/// empty.
pub(crate) fn render_scrollbar_column(
    area: Rect,
    total_rows: usize,
    viewport_rows: usize,
    scroll_offset: usize,
    hovered_or_dragging: bool,
    theme: &Theme,
) -> Vec<Line<'static>> {
    if area.width == 0 || area.height == 0 {
        return Vec::new();
    }
    let track_height = area.height as usize;
    let Some((thumb_start, thumb_len)) =
        scrollbar_thumb_metrics(total_rows, viewport_rows, scroll_offset, track_height)
    else {
        return Vec::new();
    };
    let track_glyph = "▕";
    let thumb_glyph = if hovered_or_dragging { "█" } else { "┃" };
    let track_style = theme.dim;
    let thumb_style = if hovered_or_dragging {
        theme.accent
    } else {
        theme.border
    };
    let mut lines = Vec::with_capacity(track_height);
    for row in 0..track_height {
        let in_thumb = row >= thumb_start && row < thumb_start + thumb_len;
        let (glyph, style) = if in_thumb {
            (thumb_glyph, thumb_style)
        } else {
            (track_glyph, track_style)
        };
        lines.push(Line::from(Span::styled(glyph, style)));
    }
    lines
}

/// Render a compact transient flash pill anchored in the bottom-right corner
/// just above `anchor_bottom_y` inside `bounds`.
pub(crate) fn render_flash_pill(
    bounds: Rect,
    anchor_bottom_y: u16,
    text: &str,
    is_error: bool,
    theme: &Theme,
) -> Option<(Rect, Vec<Line<'static>>)> {
    if bounds.width < 4 || bounds.height == 0 || text.is_empty() {
        return None;
    }
    let padded = format!(" {text} ");
    let max_w = bounds.width as usize;
    let shown = if display_width(&padded) > max_w {
        format!(" {} ", truncate_to_width(text, max_w.saturating_sub(2)))
    } else {
        padded
    };
    let pill_w = (display_width(&shown) as u16).min(bounds.width);
    if pill_w == 0 {
        return None;
    }
    let y = anchor_bottom_y
        .saturating_sub(1)
        .clamp(bounds.y, bounds.y + bounds.height.saturating_sub(1));
    let x = bounds.x + bounds.width - pill_w;
    let accent = if is_error { theme.error } else { theme.success };
    let pill_style = theme.base.patch(accent).add_modifier(Modifier::REVERSED);
    Some((
        Rect::new(x, y, pill_w, 1),
        vec![Line::from(Span::styled(shown, pill_style))],
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrollbar_thumb_hides_when_content_fits_and_tracks_top_middle_bottom() {
        assert_eq!(scrollbar_thumb_metrics(10, 10, 0, 10), None);
        assert_eq!(scrollbar_thumb_metrics(5, 10, 0, 10), None);
        assert_eq!(scrollbar_thumb_metrics(100, 20, 0, 0), None);
        assert_eq!(scrollbar_thumb_metrics(100, 0, 0, 10), None);

        // 20/100 of 10-row track => thumb_len = 2, max_thumb_start = 8.
        assert_eq!(scrollbar_thumb_metrics(100, 20, 0, 10), Some((0, 2)));
        assert_eq!(scrollbar_thumb_metrics(100, 20, 40, 10), Some((4, 2)));
        assert_eq!(scrollbar_thumb_metrics(100, 20, 80, 10), Some((8, 2)));
        // Over-scrolled offsets clamp cleanly to bottom.
        assert_eq!(scrollbar_thumb_metrics(100, 20, 999, 10), Some((8, 2)));
    }

    #[test]
    fn scrollbar_column_uses_distinct_thumb_glyphs_for_idle_vs_active() {
        let theme = Theme::dark();
        let rect = Rect::new(79, 2, 1, 5);
        assert!(render_scrollbar_column(rect, 5, 5, 0, false, &theme).is_empty());

        let idle = render_scrollbar_column(rect, 50, 10, 0, false, &theme);
        assert_eq!(idle.len(), 5);
        assert_eq!(idle[0].spans[0].content.as_ref(), "┃");
        assert_eq!(idle[4].spans[0].content.as_ref(), "▕");

        let active = render_scrollbar_column(rect, 50, 10, 40, true, &theme);
        assert_eq!(active.len(), 5);
        assert_eq!(active[0].spans[0].content.as_ref(), "▕");
        assert_eq!(active[4].spans[0].content.as_ref(), "█");
        assert_eq!(active[4].spans[0].style, theme.accent);
    }

    #[test]
    fn flash_pill_anchors_bottom_right_and_truncates_narrow_bounds() {
        let theme = Theme::dark();
        let (rect, lines) =
            render_flash_pill(Rect::new(0, 0, 40, 20), 16, "Copied!", false, &theme).unwrap();
        assert_eq!(rect, Rect::new(31, 15, 9, 1));
        assert_eq!(lines[0].spans[0].content.as_ref(), " Copied! ");
        assert_eq!(lines[0].spans[0].style.fg, theme.success.fg);

        let (err_rect, err_lines) =
            render_flash_pill(Rect::new(0, 0, 40, 20), 16, "Failed", true, &theme).unwrap();
        assert_eq!(err_rect.y, 15);
        assert_eq!(err_lines[0].spans[0].style.fg, theme.error.fg);

        let (narrow_rect, _) =
            render_flash_pill(Rect::new(0, 0, 6, 10), 5, "Copied!", false, &theme).unwrap();
        assert!(narrow_rect.width <= 6);
        assert!(render_flash_pill(Rect::new(0, 0, 3, 10), 5, "Copied!", false, &theme).is_none());
        assert!(render_flash_pill(Rect::new(0, 0, 20, 10), 5, "", false, &theme).is_none());
    }
}
