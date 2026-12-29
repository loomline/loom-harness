//! Bottom-panel layout, composer windowing, and attachment line rendering.

use loom_app_client::{ActiveBackgroundWork, PermissionModeRisk};
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::app::{Activity, AppState};
use crate::theme::Theme;
use crate::width::truncate_with_ellipsis;

use super::format::{activity_label, sanitize_inline, spans_width, spinner_frame};

/// Resolve composer border style plus optional left (activity + risk/prefix)
/// and right (`↑ N more`) top-border titles fitted to `box_width`.
pub(crate) fn composer_border_for_width(
    state: &AppState,
    theme: &Theme,
    box_width: usize,
    hidden_above: usize,
) -> (Style, Option<Line<'static>>, Option<Line<'static>>) {
    let (border_style, badge_spans) = resolve_border_badge(state, theme);
    let right_title = (hidden_above > 0)
        .then(|| Line::from(Span::styled(format!(" ↑ {hidden_above} more "), theme.dim)));
    let inner_width = box_width.saturating_sub(2);
    let right_width = right_title
        .as_ref()
        .map_or(0, |line| spans_width(&line.spans));
    let left_budget = if right_width > 0 {
        inner_width.saturating_sub(right_width + 1)
    } else {
        inner_width
    };

    let activity_spans = build_activity_border_spans(state, theme, left_budget, &badge_spans);
    let left_title = match (activity_spans.is_empty(), badge_spans.is_empty()) {
        (true, true) => None,
        (false, true) => Some(Line::from(activity_spans)),
        (true, false) => Some(Line::from(badge_spans)),
        (false, false) => {
            let mut combined = activity_spans;
            let sep = Span::styled("· ", theme.dim);
            if spans_width(&combined)
                + spans_width(std::slice::from_ref(&sep))
                + spans_width(&badge_spans)
                <= left_budget
            {
                combined.push(sep);
                combined.extend(badge_spans);
                Some(Line::from(combined))
            } else {
                // Preserve risk/prefix badge visibility when space is tight.
                Some(Line::from(badge_spans))
            }
        }
    };
    (border_style, left_title, right_title)
}

fn resolve_border_badge(state: &AppState, theme: &Theme) -> (Style, Vec<Span<'static>>) {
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
        let spans = if !label.trim().is_empty() {
            vec![Span::styled(format!(" {label} "), title_style)]
        } else {
            Vec::new()
        };
        return (style, spans);
    }
    let Some(mode) = state.info.permission_mode.as_deref() else {
        return (theme.border, Vec::new());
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
            (
                theme.error,
                vec![Span::styled(
                    format!(" ! {label} · high risk "),
                    theme.error,
                )],
            )
        }
        Some(PermissionModeRisk::Medium) => (theme.warning, Vec::new()),
        Some(PermissionModeRisk::Low) | None => (theme.border, Vec::new()),
    }
}

fn build_activity_border_spans(
    state: &AppState,
    theme: &Theme,
    budget: usize,
    badge_spans: &[Span<'static>],
) -> Vec<Span<'static>> {
    if !state.activity.is_busy() || budget == 0 {
        return Vec::new();
    }
    let Some(label) = activity_label(state.activity) else {
        return Vec::new();
    };
    let dim_activity = state.status_hint.is_some() || state.persistent_alert.is_some();
    let spinner_style = if dim_activity {
        theme.dim
    } else {
        theme.status
    };
    let label_style = if dim_activity {
        theme.dim
    } else {
        theme.footer
    };
    let spinner = spinner_frame(state.spinner_tick);
    let elapsed = state.activity_elapsed_secs(std::time::Instant::now());
    let is_retrying = matches!(state.activity, Activity::Retrying { .. });
    let work = state
        .active_work
        .as_ref()
        .and_then(format_compact_active_work);
    let reserve = if badge_spans.is_empty() {
        0
    } else {
        spans_width(badge_spans) + 2
    };
    let avail = budget.saturating_sub(reserve);

    let full_text = match (is_retrying, elapsed, work.as_deref()) {
        (true, _, Some(w)) => format!(" {label} · {w} "),
        (true, _, None) => format!(" {label} "),
        (false, Some(secs), Some(w)) => format!(" {label} · {secs}s · {w} "),
        (false, Some(secs), None) => format!(" {label} · {secs}s "),
        (false, None, Some(w)) => format!(" {label} · {w} "),
        (false, None, None) => format!(" {label} "),
    };
    let no_work_text = match (is_retrying, elapsed) {
        (true, _) => format!(" {label} "),
        (false, Some(secs)) => format!(" {label} · {secs}s "),
        (false, None) => format!(" {label} "),
    };
    let compact_text = match elapsed {
        Some(secs) => format!(" {secs}s "),
        None => " ".to_string(),
    };

    let prefix = format!(" {spinner}");
    let make = |tail: String| {
        vec![
            Span::styled(prefix.clone(), spinner_style),
            Span::styled(tail, label_style),
        ]
    };
    for candidate in [full_text, no_work_text, compact_text] {
        let spans = make(candidate);
        if spans_width(&spans) <= avail {
            return spans;
        }
    }
    let minimal = vec![Span::styled(format!(" {spinner} "), spinner_style)];
    if spans_width(&minimal) <= budget {
        minimal
    } else {
        Vec::new()
    }
}

fn format_compact_active_work(work: &ActiveBackgroundWork) -> Option<String> {
    let mut parts = Vec::new();
    if work.background_tasks > 0 {
        let noun = if work.background_tasks == 1 {
            "task"
        } else {
            "tasks"
        };
        parts.push(format!("{} {noun}", work.background_tasks));
    }
    if work.subagents > 0 {
        let noun = if work.subagents == 1 {
            "agent"
        } else {
            "agents"
        };
        parts.push(format!("{} {noun}", work.subagents));
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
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
    pub below_editor: Option<Rect>,
    pub footer: Option<Rect>,
    pub agent_strip: Option<Rect>,
}

/// Split the frame into transcript, attachments row, composer box, and footer.
///
/// The footer sits above the optional bottom agent strip (or on the last row
/// when no strip rows are requested), `below_editor` and attachments sit above
/// the footer, and the composer box takes the remaining requested rows. Tiny
/// areas degrade to zero-height regions without panicking.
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
        0,
    )
}

/// Split the frame while reserving optional tab bar, bottom agent strip below
/// the footer, `below_editor` widget rows above the footer, and queued-input
/// preview rows directly above the composer.
pub(crate) fn compute_layout_with_queue(
    area: Rect,
    has_attachments: bool,
    composer_lines: usize,
    has_tab_bar: bool,
    agent_strip_rows: usize,
    below_editor_rows: usize,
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
            below_editor: None,
            footer: None,
            agent_strip: None,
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
            below_editor: None,
            footer: None,
            agent_strip: None,
        };
    }

    // Reserve footer first so status and search input stay usable at height 1.
    let content_bottom = content.y + content.height;
    let strip_height = agent_strip_rows.min(content.height.saturating_sub(1) as usize) as u16;
    let agent_strip = if strip_height > 0 {
        Some(Rect::new(
            content.x,
            content_bottom - strip_height,
            content.width,
            strip_height,
        ))
    } else {
        None
    };

    let footer_y = content_bottom - strip_height - 1;
    let footer = Rect::new(content.x, footer_y, content.width, 1);
    let mut bottom = footer_y;

    let available_for_below = bottom.saturating_sub(content.y) as usize;
    let below_height = below_editor_rows.min(available_for_below) as u16;
    let below_editor = if below_height > 0 {
        bottom -= below_height;
        Some(Rect::new(content.x, bottom, content.width, below_height))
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
            below_editor,
            footer: Some(footer),
            agent_strip,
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
        below_editor,
        footer: Some(footer),
        agent_strip,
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
