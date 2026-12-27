//! Bottom-panel layout, composer windowing, and attachment line rendering.

use ratatui::layout::Rect;
use ratatui::text::{Line, Span};

use crate::theme::Theme;
use crate::width::truncate_with_ellipsis;

use super::format::sanitize_inline;

/// Maximum number of composer content rows drawn at once.
const MAX_COMPOSER_ROWS: usize = 8;

/// Regions of the terminal frame produced by [`compute_layout`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FrameLayout {
    pub tab_bar: Option<Rect>,
    pub transcript: Rect,
    pub attachments: Option<Rect>,
    pub composer: Option<Rect>,
    pub agent_strip: Option<Rect>,
    pub footer: Option<Rect>,
}

/// Split the frame into transcript, attachments row, composer box, and footer.
///
/// The footer occupies the last row, the attachments row sits just above it
/// when present, and the composer box takes the remaining requested rows.
/// Tiny areas degrade to zero-height regions without panicking.
#[cfg(test)]
pub(crate) fn compute_layout(
    area: Rect,
    has_attachments: bool,
    composer_lines: usize,
) -> FrameLayout {
    compute_layout_full(area, has_attachments, composer_lines, false, 0)
}

/// Split the frame while reserving optional tab bar and bottom agent strip rows.
pub(crate) fn compute_layout_full(
    area: Rect,
    has_attachments: bool,
    composer_lines: usize,
    has_tab_bar: bool,
    agent_strip_rows: usize,
) -> FrameLayout {
    let empty = Rect::new(area.x, area.y, 0, 0);
    if area.width == 0 || area.height == 0 {
        return FrameLayout {
            tab_bar: None,
            transcript: empty,
            attachments: None,
            composer: None,
            agent_strip: None,
            footer: None,
        };
    }

    let (tab_bar, content) = if has_tab_bar {
        (
            Some(Rect::new(area.x, area.y, area.width, 1)),
            Rect::new(area.x, area.y + 1, area.width, area.height - 1),
        )
    } else {
        (None, area)
    };
    if content.height == 0 {
        return FrameLayout {
            tab_bar,
            transcript: Rect::new(content.x, content.y, content.width, 0),
            attachments: None,
            composer: None,
            agent_strip: None,
            footer: None,
        };
    }

    let footer = Rect::new(content.x, content.y + content.height - 1, content.width, 1);
    let mut bottom = content.y + content.height - 1;

    let available_for_strip = bottom.saturating_sub(content.y) as usize;
    let strip_height = agent_strip_rows.min(available_for_strip) as u16;
    let agent_strip = if strip_height > 0 {
        bottom -= strip_height;
        Some(Rect::new(content.x, bottom, content.width, strip_height))
    } else {
        None
    };

    let attachments = if has_attachments && bottom > content.y {
        bottom -= 1;
        Some(Rect::new(content.x, bottom, content.width, 1))
    } else {
        None
    };

    let max_rows = (content.height as usize / 4).clamp(1, MAX_COMPOSER_ROWS);
    let content_rows = composer_lines.max(1).min(max_rows);
    let desired_height = (content_rows + 2).min(u16::MAX as usize) as u16;
    let available = bottom.saturating_sub(content.y);
    let composer_height = desired_height.min(available);

    if composer_height == 0 {
        return FrameLayout {
            tab_bar,
            transcript: Rect::new(content.x, content.y, content.width, available),
            attachments,
            composer: None,
            agent_strip,
            footer: Some(footer),
        };
    }

    let composer_top = bottom - composer_height;
    FrameLayout {
        tab_bar,
        transcript: Rect::new(
            content.x,
            content.y,
            content.width,
            composer_top - content.y,
        ),
        attachments,
        composer: Some(Rect::new(
            content.x,
            composer_top,
            content.width,
            composer_height,
        )),
        agent_strip,
        footer: Some(footer),
    }
}

/// Compute the visible window of `total_lines` keeping `cursor_row` visible.
///
/// Returns `(offset, rows)`. `rows` is capped at `max_rows`, and the offset is
/// clamped so the window never extends past the last line.
pub(crate) fn composer_window(
    total_lines: usize,
    cursor_row: usize,
    max_rows: usize,
) -> (usize, usize) {
    if total_lines == 0 || max_rows == 0 {
        return (0, 0);
    }
    let rows = total_lines.min(max_rows);
    let cursor = cursor_row.min(total_lines - 1);
    let offset = if cursor >= rows { cursor + 1 - rows } else { 0 };
    (offset, rows)
}

/// One-line attachment summary shown between transcript and composer.
pub(crate) fn attachments_line(names: &[String], width: usize, theme: &Theme) -> Line<'static> {
    let joined = names
        .iter()
        .map(|name| sanitize_inline(name).trim().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    let text = format!("attached: {joined}  (Ctrl+C clears)");
    Line::from(Span::styled(
        truncate_with_ellipsis(&text, width),
        theme.dim,
    ))
}
