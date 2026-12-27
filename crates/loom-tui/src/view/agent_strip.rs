//! Rendering for the unified bottom vertical agent selector strip.

use ratatui::text::{Line, Span};

use crate::app::{AGENT_STRIP_MAX_VISIBLE_ROWS, AgentStripEntry, AppState};
use crate::theme::Theme;

use super::format::{sanitize_inline, truncate_spans};
use super::subsessions::{format_subsession_state, map_semantic_color, state_style};

/// Number of vertical rows reserved below the composer for the agent strip.
pub(crate) fn agent_strip_row_count(state: &AppState) -> usize {
    state
        .agent_strip_entries()
        .len()
        .min(AGENT_STRIP_MAX_VISIBLE_ROWS)
}

/// Render up to [`AGENT_STRIP_MAX_VISIBLE_ROWS`] scrollable rows representing
/// `main` and tracked subagents directly below the composer.
pub(crate) fn agent_strip_lines(
    state: &AppState,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    if width == 0 {
        return Vec::new();
    }
    let entries = state.agent_strip_entries();
    if entries.is_empty() {
        return Vec::new();
    }
    let (start, end) = state.agent_strip.visible_range(entries.len());
    let focused = state.agent_strip.focused;
    let selected = state.agent_strip.selected.min(entries.len() - 1);
    let mut lines = Vec::with_capacity(end - start);
    for (offset, entry) in entries[start..end].iter().enumerate() {
        let idx = start + offset;
        let is_selected = focused && idx == selected;
        let is_current = entry.session_id == state.session_id;
        let more_above = offset == 0 && start > 0;
        let more_below = idx + 1 == end && end < entries.len();
        lines.push(render_row(
            entry,
            is_selected,
            is_current,
            more_above,
            more_below,
            width,
            theme,
        ));
    }
    lines
}

fn render_row(
    entry: &AgentStripEntry,
    is_selected: bool,
    is_current: bool,
    more_above: bool,
    more_below: bool,
    width: usize,
    theme: &Theme,
) -> Line<'static> {
    let mut spans = Vec::new();
    let prefix = if is_selected { "▸ " } else { "  " };
    let dot_style = if entry.is_main {
        if is_current {
            theme.accent
        } else {
            theme.footer
        }
    } else {
        map_semantic_color(entry.color.as_deref(), theme)
    };
    let label_style = if is_selected {
        theme.selection
    } else if is_current {
        theme.accent
    } else {
        theme.footer
    };
    spans.push(Span::styled(prefix, label_style));
    spans.push(Span::styled("● ", dot_style));
    spans.push(Span::styled(sanitize_inline(&entry.label), label_style));

    if let Some(sub_state) = entry.state {
        spans.push(Span::styled("  ", theme.dim));
        spans.push(Span::styled(
            format_subsession_state(sub_state, None),
            state_style(sub_state, theme),
        ));
    } else if is_current {
        spans.push(Span::styled("  active", theme.dim));
    }

    if entry.pending_approvals > 0 {
        let badge = if entry.pending_approvals == 1 {
            "! 1 approval".to_string()
        } else {
            format!("! {} approvals", entry.pending_approvals)
        };
        spans.push(Span::styled(format!("  {badge}"), theme.warning));
    }

    if more_above {
        spans.push(Span::styled("  ↑", theme.dim));
    } else if more_below {
        spans.push(Span::styled("  ↓", theme.dim));
    }

    let line = Line::from(truncate_spans(&spans, width));
    if is_selected {
        line.style(theme.selection)
    } else {
        line
    }
}
