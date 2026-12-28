//! Shell tab bar row composition.

use ratatui::text::{Line, Span};

use crate::app::{AppState, TabSummary};
use crate::theme::Theme;
use crate::width::truncate_with_ellipsis;

use super::format::{sanitize_inline, spans_width, spinner_frame, truncate_spans};

const TAB_SEPARATOR: &str = " │ ";
const TAB_SEPARATOR_WIDTH: usize = 3;
const LEFT_OVERFLOW: &str = "‹ ";
const RIGHT_OVERFLOW: &str = " ›";
const OVERFLOW_WIDTH: usize = 2;
const MAX_CONNECTION_LABEL_WIDTH: usize = 20;

/// Whether the state carries a tab bar worth rendering.
pub(crate) fn tab_bar_visible(state: &AppState) -> bool {
    state
        .tab_bar()
        .is_some_and(|bar| bar.tabs.len() > 1 || (bar.show_single && !bar.tabs.is_empty()))
}

fn compact_connection_label(raw: &str) -> String {
    let cleaned = sanitize_inline(raw);
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let compact = if trimmed.contains('/') || trimmed.contains('\\') {
        trimmed
            .rsplit(['/', '\\'])
            .find(|segment| !segment.is_empty())
            .unwrap_or(trimmed)
    } else {
        trimmed
    };
    truncate_with_ellipsis(compact, MAX_CONNECTION_LABEL_WIDTH)
}

fn tab_item_spans(tab: &TabSummary, spinner_tick: u64, theme: &Theme) -> Vec<Span<'static>> {
    let mut spans = Vec::with_capacity(2);
    if tab.approval_needed {
        spans.push(Span::styled("!", theme.warning));
    } else if tab.errored {
        spans.push(Span::styled("✗", theme.error));
    } else if tab.reconnecting {
        spans.push(Span::styled("⟳", theme.warning));
    } else if tab.running {
        spans.push(Span::styled(
            spinner_frame(spinner_tick).to_string(),
            theme.status,
        ));
    } else if tab.unread {
        spans.push(Span::styled("*", theme.warning));
    }
    let label = sanitize_inline(&tab.label);
    let label = label.trim();
    let mut text = if label.is_empty() {
        "(session)".to_string()
    } else {
        label.to_string()
    };
    let connection = compact_connection_label(&tab.connection_label);
    if !connection.is_empty() {
        text.push_str(" @ ");
        text.push_str(&connection);
    }
    if tab.disconnected {
        text.push_str(" (disconnected)");
    }
    let style = if tab.active {
        theme.selection
    } else {
        theme.footer
    };
    spans.push(Span::styled(format!(" {text} "), style));
    spans
}

fn visible_tab_window(widths: &[usize], active: usize, max_width: usize) -> (usize, usize) {
    let count = widths.len();
    let mut start = active.min(count.saturating_sub(1));
    let mut end = start;
    let window_width = |s: usize, e: usize| -> usize {
        let left = if s > 0 { OVERFLOW_WIDTH } else { 0 };
        let right = if e + 1 < count { OVERFLOW_WIDTH } else { 0 };
        let items: usize = widths[s..=e].iter().sum();
        let seps = TAB_SEPARATOR_WIDTH * (e - s);
        left + items + seps + right
    };
    loop {
        let mut expanded = false;
        if end + 1 < count && window_width(start, end + 1) <= max_width {
            end += 1;
            expanded = true;
        }
        if start > 0 && window_width(start - 1, end) <= max_width {
            start -= 1;
            expanded = true;
        }
        if !expanded {
            break;
        }
    }
    (start, end)
}

pub(crate) type TabBarHits = Vec<(u16, u16, usize)>;

/// Compose the tab bar row along with clickable column spans
/// `(start_col, end_col, tab_index)` relative to `x`.
pub(crate) fn tab_bar_compose_with_hits(
    state: &AppState,
    x: u16,
    width: usize,
    theme: &Theme,
) -> Option<(Line<'static>, TabBarHits)> {
    if width == 0 {
        return None;
    }
    let bar = state.tab_bar()?;
    if bar.tabs.is_empty() || (bar.tabs.len() == 1 && !bar.show_single) {
        return None;
    }
    let items: Vec<Vec<Span<'static>>> = bar
        .tabs
        .iter()
        .map(|tab| tab_item_spans(tab, state.spinner_tick, theme))
        .collect();
    let widths: Vec<usize> = items.iter().map(|spans| spans_width(spans)).collect();
    let active = bar.tabs.iter().position(|tab| tab.active).unwrap_or(0);
    let (start, end) = visible_tab_window(&widths, active, width);
    let show_indicators = width >= OVERFLOW_WIDTH * 3;
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut hits: Vec<(u16, u16, usize)> = Vec::new();
    let mut col = 0usize;
    if show_indicators && start > 0 {
        spans.push(Span::styled(LEFT_OVERFLOW, theme.dim));
        col += OVERFLOW_WIDTH;
    }
    for (offset, item) in items[start..=end].iter().enumerate() {
        if offset > 0 {
            spans.push(Span::styled(TAB_SEPARATOR, theme.dim));
            col += TAB_SEPARATOR_WIDTH;
        }
        let item_w = widths[start + offset];
        let clamped_end = (col + item_w).min(width);
        if col < clamped_end {
            hits.push((
                x.saturating_add(col as u16),
                x.saturating_add(clamped_end as u16),
                start + offset,
            ));
        }
        col += item_w;
        spans.extend(item.iter().cloned());
    }
    if show_indicators && end + 1 < items.len() {
        spans.push(Span::styled(RIGHT_OVERFLOW, theme.dim));
    }
    Some((Line::from(truncate_spans(&spans, width)), hits))
}

/// Compose the tab bar row for `state`, anchored around the active tab and
/// truncated to `width` cells.
///
/// Hidden when fewer than two tabs are present unless `show_single` is set for
/// a single remote connection. Active tabs use selection styling, status badges
/// show approval (`!`), error (`✗`), reconnect (`⟳`), running spinner, or
/// unread (`*`), disconnected tabs carry a trailing marker, and overflow shows
/// `‹`/`›`.
pub(crate) fn tab_bar_line(state: &AppState, width: usize, theme: &Theme) -> Option<Line<'static>> {
    tab_bar_compose_with_hits(state, 0, width, theme).map(|(line, _)| line)
}
