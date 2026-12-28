//! View builder for the generic subsession inspector modal.

use ratatui::text::{Line, Span};

use crate::app::{
    InspectorTab, ProfileAction, SubsessionListItem, SubsessionsModalMode, SubsessionsModalState,
};
use crate::theme::Theme;
use crate::width::{display_width, truncate_with_ellipsis, wrap_text};

use super::composer::composer_window;
use super::format::{sanitize_inline, truncate_spans};
use super::modal::{CursorSpec, ModalView};
use super::subsessions::{
    effective_duration_ms, format_duration_ms, format_subsession_phase, format_subsession_state,
    format_usage_compact, is_stalled_ms, map_semantic_color, now_epoch_ms, state_style,
};

const HINTS_LIST: &str =
    "↑/↓ select · Enter open · r resume · p panel · x stop · a approve · d dismiss · Esc";
const HINTS_LIST_TABS: &str =
    "Tab tasks · Enter open · r resume · p panel · x stop · a approve · d dismiss · Esc";
const HINTS_PROFILE: &str = "↑/↓ select · Enter confirm · Esc back";

pub(crate) fn subsessions_modal_view(
    state: &SubsessionsModalState,
    width: usize,
    body_cap: usize,
    theme: &Theme,
) -> ModalView {
    if state.active_tab == InspectorTab::Tasks && state.tasks_enabled {
        return super::task_modal::tasks_tab_view(
            &state.tasks,
            state.entries.len(),
            width,
            body_cap,
            theme,
        );
    }
    match &state.mode {
        SubsessionsModalMode::PickProfile { action, selected } => {
            profile_picker_view(state, *action, *selected, width, body_cap, theme)
        }
        SubsessionsModalMode::List => list_view(state, width, body_cap, theme),
    }
}

fn profile_picker_view(
    state: &SubsessionsModalState,
    action: ProfileAction,
    selected: usize,
    width: usize,
    body_cap: usize,
    theme: &Theme,
) -> ModalView {
    let title = match action {
        ProfileAction::Create => "New session profile".to_string(),
        ProfileAction::Fork => "Fork session with profile".to_string(),
    };
    let mut lines = Vec::new();
    if state.profiles.is_empty() {
        lines.push(Line::from(Span::styled("No profiles available", theme.dim)));
        return ModalView {
            title,
            lines,
            hints: HINTS_PROFILE,
            cursor: None,
        };
    }
    let idx = selected.min(state.profiles.len().saturating_sub(1));
    let (offset, visible) = composer_window(state.profiles.len(), idx, body_cap.max(1));
    for (row_idx, profile) in state.profiles.iter().enumerate().skip(offset).take(visible) {
        let is_selected = row_idx == idx;
        let marker = if is_selected { "› " } else { "  " };
        let desc = sanitize_inline(&profile.description);
        let text = if desc.trim().is_empty() {
            format!("{marker}{}", sanitize_inline(&profile.label))
        } else {
            format!(
                "{marker}{} — {}",
                sanitize_inline(&profile.label),
                desc.trim()
            )
        };
        let truncated = truncate_with_ellipsis(&text, width);
        let style = if is_selected {
            theme.selection
        } else {
            theme.base
        };
        if is_selected {
            let pad = width.saturating_sub(display_width(&truncated));
            lines.push(Line::from(vec![
                Span::styled(truncated, style),
                Span::styled(" ".repeat(pad), style),
            ]));
        } else {
            lines.push(Line::from(Span::styled(truncated, style)));
        }
    }
    ModalView {
        title,
        lines,
        hints: HINTS_PROFILE,
        cursor: None,
    }
}

fn list_view(
    state: &SubsessionsModalState,
    width: usize,
    body_cap: usize,
    theme: &Theme,
) -> ModalView {
    let title = "Subsessions".to_string();
    let hints = if state.tasks_enabled {
        HINTS_LIST_TABS
    } else {
        HINTS_LIST
    };
    if body_cap == 0 {
        return ModalView {
            title,
            lines: Vec::new(),
            hints,
            cursor: None,
        };
    }

    let mut lines = Vec::new();
    if state.tasks_enabled {
        lines.push(super::task_modal::tab_header_line(
            InspectorTab::Agents,
            state.entries.len(),
            state.tasks.tasks.len(),
            width,
            theme,
        ));
    }
    let filter_row = lines.len();
    let filter_label = "filter: ";
    let filter_label_width = display_width(filter_label);
    let filter_text = sanitize_inline(&state.filter.display_text());
    let (_, raw_col) = state.filter.cursor_position(usize::MAX);
    let (shown, shown_cursor) = super::pickers::visible_input_window(
        &filter_text,
        raw_col,
        width.saturating_sub(filter_label_width),
    );
    lines.push(Line::from(vec![
        Span::styled(filter_label, theme.dim),
        Span::styled(shown, theme.base),
    ]));
    let cursor = Some(CursorSpec {
        row: filter_row,
        col: (filter_label_width + shown_cursor).min(width.saturating_sub(1)),
    });

    let remaining = body_cap.saturating_sub(lines.len());
    if remaining == 0 {
        return ModalView {
            title,
            lines,
            hints,
            cursor,
        };
    }

    if let Some(error) = state.error.as_deref() {
        lines.push(Line::from(Span::styled(
            truncate_with_ellipsis(&format!("error: {}", sanitize_inline(error)), width),
            theme.error,
        )));
    }

    let filtered = state.filtered_entries_with_depth();
    if filtered.is_empty() {
        let msg = if state.loading {
            "Loading subsessions…"
        } else if !filter_text.trim().is_empty() {
            "No matching subsessions"
        } else {
            "No subsessions"
        };
        lines.push(Line::from(Span::styled(msg, theme.dim)));
        return ModalView {
            title,
            lines,
            hints,
            cursor,
        };
    }

    let selected = state.selected.min(filtered.len().saturating_sub(1));
    let selected_item = filtered.get(selected).map(|(_, item)| *item);
    let detail_reserve = if remaining >= 7 {
        5
    } else if remaining >= 6 {
        4
    } else {
        0
    };
    let list_budget = remaining
        .saturating_sub(detail_reserve)
        .saturating_sub(usize::from(state.error.is_some()))
        .max(1);
    let (offset, visible) = composer_window(filtered.len(), selected, list_budget);
    let now_ms = now_epoch_ms();

    for (row_idx, (depth, item)) in filtered.iter().enumerate().skip(offset).take(visible) {
        lines.push(entry_row(
            item,
            *depth,
            row_idx == selected,
            now_ms,
            width,
            theme,
        ));
    }

    if detail_reserve > 0
        && let Some(item) = selected_item
    {
        lines.push(Line::from(Span::styled(
            "─".repeat(width.min(60)),
            theme.border,
        )));
        for detail in detail_lines(item, now_ms, width, theme)
            .into_iter()
            .take(detail_reserve - 1)
        {
            lines.push(detail);
        }
    }

    lines.truncate(body_cap);
    ModalView {
        title,
        lines,
        hints,
        cursor,
    }
}

fn entry_row(
    item: &SubsessionListItem,
    depth: usize,
    selected: bool,
    now_ms: Option<u64>,
    width: usize,
    theme: &Theme,
) -> Line<'static> {
    let base_style = if selected {
        theme.selection
    } else {
        theme.base
    };
    let mut spans = Vec::new();
    spans.push(Span::styled(
        if selected { "› " } else { "  " },
        if selected { theme.selection } else { theme.dim },
    ));
    if depth > 0 {
        let indent = "  ".repeat(depth.saturating_sub(1).min(5));
        spans.push(Span::styled(
            format!("{indent}└ "),
            if selected { theme.selection } else { theme.dim },
        ));
    }
    let accent = if selected {
        theme.selection
    } else {
        map_semantic_color(item.color.as_deref(), theme)
    };
    spans.push(Span::styled("● ", accent));
    spans.push(Span::styled(sanitize_inline(&item.label), base_style));
    if item.session_id != item.label {
        spans.push(Span::styled(
            format!(" ({})", sanitize_inline(&item.session_id)),
            if selected { theme.selection } else { theme.dim },
        ));
    }
    spans.push(Span::styled("  ", base_style));
    spans.push(Span::styled(
        format_subsession_state(item.state, item.pause_reason.as_deref()),
        if selected {
            theme.selection
        } else {
            state_style(item.state, theme)
        },
    ));
    spans.push(Span::styled(
        format!(" [{}]", format_subsession_phase(item.phase)),
        if selected { theme.selection } else { theme.dim },
    ));
    if let Some(model) = item.model.as_deref().filter(|m| !m.trim().is_empty()) {
        spans.push(Span::styled(
            format!(" {}", sanitize_inline(model)),
            if selected {
                theme.selection
            } else {
                theme.footer
            },
        ));
    }
    if let Some(ms) =
        effective_duration_ms(item.state, item.duration_ms, item.started_at_ms, now_ms)
    {
        spans.push(Span::styled(
            format!(" {}", format_duration_ms(ms)),
            if selected { theme.selection } else { theme.dim },
        ));
    }
    if is_stalled_ms(item.state, item.last_activity_at_ms, now_ms) {
        spans.push(Span::styled(
            " stalled",
            if selected {
                theme.selection
            } else {
                theme.warning
            },
        ));
    }
    if let Some(usage) = item.usage.as_ref() {
        spans.push(Span::styled(
            format!(" {}", format_usage_compact(usage)),
            if selected { theme.selection } else { theme.dim },
        ));
    }
    if item.pending_approvals > 0 {
        let badge = if item.pending_approvals == 1 {
            " !1 approval".to_string()
        } else {
            format!(" !{} approvals", item.pending_approvals)
        };
        spans.push(Span::styled(
            badge,
            if selected {
                theme.selection
            } else {
                theme.warning
            },
        ));
    }
    let mut row = truncate_spans(&spans, width);
    if selected {
        let used: usize = row.iter().map(|s| display_width(s.content.as_ref())).sum();
        if used < width {
            row.push(Span::styled(" ".repeat(width - used), theme.selection));
        }
    }
    Line::from(row)
}

fn detail_lines(
    item: &SubsessionListItem,
    now_ms: Option<u64>,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    let mut meta = vec![
        format!("id: {}", sanitize_inline(&item.session_id)),
        format!(
            "state: {}",
            format_subsession_state(item.state, item.pause_reason.as_deref())
        ),
        format!("phase: {}", format_subsession_phase(item.phase)),
    ];
    if let Some(ms) =
        effective_duration_ms(item.state, item.duration_ms, item.started_at_ms, now_ms)
    {
        meta.push(format!("duration: {}", format_duration_ms(ms)));
    }
    if let Some(count) = item.message_count {
        meta.push(format!("msgs: {count}"));
    }
    out.push(Line::from(Span::styled(
        truncate_with_ellipsis(&meta.join(" · "), width),
        theme.dim,
    )));
    let mut stats = Vec::new();
    if let Some(model) = item.model.as_deref().filter(|m| !m.trim().is_empty()) {
        stats.push(format!("model: {}", sanitize_inline(model)));
    }
    if let Some(usage) = item.usage.as_ref() {
        stats.push(format_usage_compact(usage));
    }
    if !stats.is_empty() {
        out.push(Line::from(Span::styled(
            truncate_with_ellipsis(&stats.join(" · "), width),
            theme.dim,
        )));
    }
    if let Some(activity) = item
        .current_activity
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.push(Line::from(Span::styled(
            truncate_with_ellipsis(&format!("activity: {}", sanitize_inline(activity)), width),
            theme.base,
        )));
    }
    if let Some(error) = item
        .error
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.push(Line::from(Span::styled(
            truncate_with_ellipsis(&format!("error: {}", sanitize_inline(error)), width),
            theme.error,
        )));
    }
    if !item.description.trim().is_empty() {
        for wrapped in wrap_text(&sanitize_inline(&item.description), width.max(1))
            .into_iter()
            .take(2)
        {
            out.push(Line::from(Span::styled(wrapped, theme.base)));
        }
    } else if item.is_read_only() {
        out.push(Line::from(Span::styled(
            "read-only (killed); Enter opens transcript",
            theme.warning,
        )));
    }
    out
}
