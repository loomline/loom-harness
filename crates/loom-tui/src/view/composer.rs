//! Bottom-panel layout, composer windowing, and attachment line rendering.

use loom_app_client::PermissionModeRisk;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::app::AppState;
use crate::theme::Theme;
use crate::width::truncate_with_ellipsis;

use super::format::sanitize_inline;

/// Resolve composer border style and optional label from an active host input
/// prefix or the active permission mode descriptor. Domain-agnostic: only
/// inspects host-registered `InputPrefixSpec` entries and `PermissionModeRisk`.
pub(crate) fn composer_border(state: &AppState, theme: &Theme) -> (Style, Option<Line<'static>>) {
    let display = state.composer.display_text();
    if let Some((spec, rest)) =
        crate::input_prefix::match_input_prefix(&state.input_prefixes, &display)
        && !rest.trim().is_empty()
    {
        let label = sanitize_inline(&spec.label);
        let style = if spec.accent {
            theme.accent
        } else {
            theme.border
        };
        let title_style = if spec.accent { theme.accent } else { theme.dim };
        let title = (!label.trim().is_empty())
            .then(|| Line::from(Span::styled(format!(" {label} "), title_style)));
        return (style, title);
    }
    let Some(mode) = state.info.permission_mode.as_deref() else {
        return (theme.border, None);
    };
    let descriptor = state
        .capabilities
        .permission_mode_descriptors
        .iter()
        .find(|d| d.id == mode);
    match descriptor.and_then(|d| d.risk) {
        Some(PermissionModeRisk::High) => {
            let label = descriptor
                .and_then(|d| d.label.as_deref())
                .map(sanitize_inline)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| sanitize_inline(mode));
            let title = Line::from(Span::styled(
                format!(" ! {label} · high risk "),
                theme.error,
            ));
            (theme.error, Some(title))
        }
        Some(PermissionModeRisk::Medium) => (theme.warning, None),
        Some(PermissionModeRisk::Low) | None => (theme.border, None),
    }
}

/// Maximum number of composer content rows drawn at once.
const MAX_COMPOSER_ROWS: usize = 8;

/// Regions of the terminal frame produced by [`compute_layout`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FrameLayout {
    pub tab_bar: Option<Rect>,
    pub transcript: Rect,
    pub queued_inputs: Option<Rect>,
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
#[cfg(test)]
pub(crate) fn compute_layout_full(
    area: Rect,
    has_attachments: bool,
    composer_lines: usize,
    has_tab_bar: bool,
    agent_strip_rows: usize,
) -> FrameLayout {
    compute_layout_with_queue(
        area,
        has_attachments,
        composer_lines,
        has_tab_bar,
        agent_strip_rows,
        0,
    )
}

/// Split the frame while reserving optional tab bar, bottom agent strip, and
/// queued-input preview rows directly above the composer.
pub(crate) fn compute_layout_with_queue(
    area: Rect,
    has_attachments: bool,
    composer_lines: usize,
    has_tab_bar: bool,
    agent_strip_rows: usize,
    queued_input_rows: usize,
) -> FrameLayout {
    let empty = Rect::new(area.x, area.y, 0, 0);
    if area.width == 0 || area.height == 0 {
        return FrameLayout {
            tab_bar: None,
            transcript: empty,
            queued_inputs: None,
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
            queued_inputs: None,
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
            queued_inputs: None,
            attachments,
            composer: None,
            agent_strip,
            footer: Some(footer),
        };
    }

    let composer_top = bottom - composer_height;
    let avail_for_queue = composer_top.saturating_sub(content.y) as usize;
    let queue_height = queued_input_rows.min(avail_for_queue) as u16;
    let (queued_inputs, transcript_bottom) = if queue_height > 0 {
        let q_top = composer_top - queue_height;
        (
            Some(Rect::new(content.x, q_top, content.width, queue_height)),
            q_top,
        )
    } else {
        (None, composer_top)
    };
    FrameLayout {
        tab_bar,
        transcript: Rect::new(
            content.x,
            content.y,
            content.width,
            transcript_bottom - content.y,
        ),
        queued_inputs,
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
