//! Footer status line composition.

use loom_app_client::{ActiveBackgroundWork, ExtensionStateLevel};
use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::app::AppState;
use crate::theme::Theme;
use crate::width::truncate_with_ellipsis;

use super::format::{
    activity_label, context_usage_percent, format_cache_hit, format_context_usage, format_cost,
    sanitize_inline, spans_width, spinner_frame, truncate_spans,
};

/// Build the footer line for the current state, fitting exactly `width` cells.
pub(crate) fn footer_line(state: &AppState, width: usize, theme: &Theme) -> Line<'static> {
    if state.history_search.is_active() {
        return history_search_footer_line(state, width, theme);
    }
    if state.search.is_active() {
        return super::search::search_footer_line(state, width, theme);
    }
    let left = footer_left_spans(state, theme);
    let right = footer_right_spans(state, theme);
    Line::from(compose_footer(left, right, width))
}

const HISTORY_SEARCH_PREFIX: &str = "reverse-i-search: ";

/// Footer line shown while `Ctrl+R` reverse history search is active.
pub(crate) fn history_search_footer_line(
    state: &AppState,
    width: usize,
    theme: &Theme,
) -> Line<'static> {
    use ratatui::style::Modifier;
    let query = sanitize_inline(state.history_search.query());
    let position = match state.history_search.selected_position() {
        Some((selected, total)) => format!("[{selected}/{total}]"),
        None => "[no match]".to_string(),
    };
    let mut spans = vec![
        Span::styled(
            HISTORY_SEARCH_PREFIX.to_string(),
            theme.accent.add_modifier(Modifier::BOLD),
        ),
        Span::styled(query, theme.base),
        Span::styled(format!("  {position}"), theme.footer),
    ];
    if let Some(entry) = state
        .history_search
        .selected_entry(state.composer.history())
    {
        let preview = sanitize_inline(entry);
        spans.push(Span::styled(format!("  {preview}"), theme.dim));
    }
    Line::from(truncate_spans(&spans, width))
}

/// Column of the query cursor within the reverse history-search footer line.
pub(crate) fn history_search_footer_cursor(state: &AppState, width: usize) -> Option<usize> {
    if width == 0 {
        return None;
    }
    let query = sanitize_inline(state.history_search.query());
    let column =
        crate::width::display_width(HISTORY_SEARCH_PREFIX) + crate::width::display_width(&query);
    Some(column.min(width - 1))
}

/// Left-aligned footer segments: Vim mode, hint, session label, generic
/// metadata, extension states, and host footer descriptors. Domain fields such
/// as model, permission mode, and thinking are host-provided footer
/// descriptors rather than hardcoded frontend state.
pub(crate) fn footer_left_spans(state: &AppState, theme: &Theme) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    if let Some(brand) = state
        .welcome
        .as_ref()
        .and_then(|welcome| welcome.brand_label.as_deref())
    {
        let brand = sanitize_inline(brand);
        let brand = brand.trim();
        if !brand.is_empty() {
            push_segment(&mut spans, brand, theme.accent, theme);
        }
    }
    if let Some(label) = state.vim.mode_label() {
        push_segment(&mut spans, label, theme.accent, theme);
    }
    if state.select_mode.is_active() {
        push_segment(
            &mut spans,
            "select: arrows move · v select · y copy · q quote · Esc exit",
            theme.accent,
            theme,
        );
    }
    if let Some(label) = state.read_only_label() {
        push_segment(&mut spans, label, theme.warning, theme);
    }
    if let Some(reason) = trimmed_field(state.pause_reason.as_deref()) {
        push_segment(
            &mut spans,
            &format!("paused: {reason}"),
            theme.warning,
            theme,
        );
    } else if state.status == loom_app_client::SessionStatus::Paused {
        push_segment(&mut spans, "paused", theme.warning, theme);
    }
    if state.resumable {
        push_segment(&mut spans, "resumable", theme.warning, theme);
    }
    if state.terminal_mode == crate::term::TerminalMode::Inline
        && state.history_cursor.is_some()
        && !state.history_loading
    {
        push_segment(&mut spans, "PgUp: older history", theme.footer, theme);
    }
    if let Some(badge) =
        super::subsessions::pending_approval_badge(state.child_pending_approval_count())
    {
        push_segment(&mut spans, &format!("! {badge}"), theme.warning, theme);
    }
    if state.connection_lost {
        let label = state.connection_lost_label();
        push_segment(&mut spans, &label, theme.warning, theme);
    } else if let Some(alert) = state.persistent_alert.as_deref() {
        let alert = sanitize_inline(alert);
        let alert = alert.trim();
        if !alert.is_empty() {
            push_segment(&mut spans, alert, theme.error, theme);
        }
    }
    if let Some(hint) = state.status_hint.as_deref() {
        let hint = sanitize_inline(hint);
        let hint = hint.trim();
        if !hint.is_empty() {
            push_segment(&mut spans, hint, theme.warning, theme);
        }
    }
    if state.terminal_mode == crate::term::TerminalMode::Fullscreen
        && !state.transcript.is_following()
    {
        let total = state.transcript.viewport_total();
        let height = state.transcript.viewport_height();
        let max_top = total.saturating_sub(height);
        let indicator = if max_top > 0 {
            let pct = (state.transcript.viewport_offset().min(max_top) as u64)
                .saturating_mul(100)
                .checked_div(max_top as u64)
                .unwrap_or(0);
            Some(format!("↑ {pct}%"))
        } else if state.history_cursor.is_some() {
            Some("↑ older history".to_string())
        } else {
            None
        };
        if let Some(label) = indicator {
            push_segment(&mut spans, &label, theme.dim, theme);
        }
    }
    if let Some(badge) = state.diagnostics_badge_label() {
        push_segment(&mut spans, &badge, theme.warning, theme);
    }
    if state.show_session_id {
        push_segment(&mut spans, &session_label(state), theme.footer, theme);
    }
    for text in footer_metadata(state) {
        push_segment(&mut spans, &text, theme.footer, theme);
    }
    for extension_state in &state.extension_states {
        let Some(status) = extension_state.status.as_ref() else {
            continue;
        };
        let text = sanitize_inline(&status.text);
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        let key = sanitize_inline(&extension_state.key);
        let key = key.trim();
        let label = if key.is_empty() {
            text.to_string()
        } else {
            format!("{key}: {text}")
        };
        let style = match status.level {
            ExtensionStateLevel::Info => theme.footer,
            ExtensionStateLevel::Warning => theme.warning,
            ExtensionStateLevel::Error => theme.error,
            ExtensionStateLevel::Success => theme.success,
            _ => theme.footer,
        };
        push_segment(&mut spans, &label, style, theme);
    }
    for (label, style) in super::ui_descriptors::footer_descriptor_segments(state, theme) {
        push_segment(&mut spans, &label, style, theme);
    }
    spans
}

/// Right-aligned footer segments: context, cost, activity, unseen output.
pub(crate) fn footer_right_spans(state: &AppState, theme: &Theme) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let dim_activity = state.status_hint.is_some() || state.persistent_alert.is_some();
    if let Some(context) = &state.context {
        let percent = context_usage_percent(context);
        let ctx_style = if percent >= 90 {
            theme.error
        } else if percent >= 70 {
            theme.warning
        } else {
            theme.footer
        };
        push_segment(&mut spans, &format_context_usage(context), ctx_style, theme);
        if let Some(cache) = format_cache_hit(context) {
            push_segment(&mut spans, &cache, theme.footer, theme);
        }
    }
    if let Some(cost) = state.usage.as_ref().and_then(|usage| usage.cost_usd) {
        push_segment(&mut spans, &format_cost(cost), theme.footer, theme);
    }
    if let Some(label) = state.active_work.as_ref().and_then(format_active_work) {
        push_segment(&mut spans, &label, theme.status, theme);
    }
    if state.is_waiting_for_input() {
        push_segment(&mut spans, "waiting for input", theme.warning, theme);
    } else if state.activity.is_busy()
        && let Some(label) = activity_label(state.activity)
    {
        push_separator(&mut spans, theme);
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
        spans.push(Span::styled(
            spinner_frame(state.spinner_tick).to_string(),
            spinner_style,
        ));
        spans.push(Span::styled(format!(" {label}"), label_style));
    }
    if state.transcript.has_unseen_output() {
        push_segment(&mut spans, "↓ new output", theme.warning, theme);
    }
    spans
}

fn format_active_work(work: &ActiveBackgroundWork) -> Option<String> {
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

/// Generic footer metadata supplied through `SessionInfo.metadata["footer"]`.
///
/// Accepts a string or an array of strings; control characters are sanitized
/// and empty entries are skipped.
fn footer_metadata(state: &AppState) -> Vec<String> {
    let Some(value) = state.info.metadata.get("footer") else {
        return Vec::new();
    };
    let items: Vec<&str> = match value {
        serde_json::Value::String(text) => vec![text.as_str()],
        serde_json::Value::Array(values) => values
            .iter()
            .filter_map(serde_json::Value::as_str)
            .collect(),
        _ => Vec::new(),
    };
    items
        .into_iter()
        .filter_map(|text| trimmed_field(Some(text)))
        .collect()
}

fn trimmed_field(value: Option<&str>) -> Option<String> {
    let value = sanitize_inline(value?);
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_string())
}

fn session_label(state: &AppState) -> String {
    if let Some(name) = trimmed_field(state.info.name.as_deref()) {
        return name;
    }
    let id = sanitize_inline(&state.session_id);
    let id = id.trim();
    if id.is_empty() {
        "(session)".to_string()
    } else {
        truncate_with_ellipsis(id, 12)
    }
}

fn push_separator(spans: &mut Vec<Span<'static>>, theme: &Theme) {
    if !spans.is_empty() {
        spans.push(Span::styled(" · ", theme.footer));
    }
}

fn push_segment(spans: &mut Vec<Span<'static>>, text: &str, style: Style, theme: &Theme) {
    push_separator(spans, theme);
    spans.push(Span::styled(text.to_string(), style));
}

/// Place left and right spans on one row of `width` cells.
///
/// The right side is kept intact when it fits; the left side is truncated
/// first. Very narrow widths truncate both sides so the result never exceeds
/// `width`.
pub(crate) fn compose_footer(
    left: Vec<Span<'static>>,
    right: Vec<Span<'static>>,
    width: usize,
) -> Vec<Span<'static>> {
    if width == 0 {
        return Vec::new();
    }
    if right.is_empty() {
        return truncate_spans(&left, width);
    }
    if left.is_empty() {
        let right = truncate_spans(&right, width);
        let used = spans_width(&right);
        let mut out = Vec::new();
        let pad = width.saturating_sub(used);
        if pad > 0 {
            out.push(Span::raw(" ".repeat(pad)));
        }
        out.extend(right);
        return out;
    }

    let left_width = spans_width(&left);
    let right_width = spans_width(&right);
    if left_width + right_width < width {
        let mut out = left;
        out.push(Span::raw(" ".repeat(width - left_width - right_width)));
        out.extend(right);
        return out;
    }
    if right_width < width {
        let left_budget = width - right_width - 1;
        let mut out = truncate_spans(&left, left_budget);
        let used = spans_width(&out);
        let gap = width.saturating_sub(used + right_width).max(1);
        out.push(Span::raw(" ".repeat(gap)));
        out.extend(right);
        return out;
    }

    let right_budget = width / 2;
    let left_budget = width.saturating_sub(right_budget + 1);
    let left = truncate_spans(&left, left_budget);
    let right = truncate_spans(&right, right_budget);
    let used = spans_width(&left) + spans_width(&right);
    let mut out = left;
    let gap = width.saturating_sub(used);
    if gap > 0 {
        out.push(Span::raw(" ".repeat(gap)));
    }
    out.extend(right);
    out
}
