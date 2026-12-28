//! View builder for the `Tasks` tab and tab bar inside the inspector modal.

use loom_app_client::TaskDescriptor;
use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::app::{InspectorTab, TasksTabState};
use crate::theme::Theme;
use crate::width::{display_width, truncate_with_ellipsis, wrap_text};

use super::composer::composer_window;
use super::format::{sanitize_inline, truncate_spans};
use super::modal::{CursorSpec, ModalView};
use super::subsessions::{format_duration_ms, now_epoch_ms};

const HINTS_TASKS: &str =
    "Tab agents · ↑/↓ select · PgUp/PgDn scroll · x stop · i stdin · r refresh · Esc";
const HINTS_STDIN: &str = "Enter send stdin · Esc cancel";

/// Render the `Agents | Tasks` tab bar when `capabilities.tasks` is enabled.
pub(crate) fn tab_header_line(
    active: InspectorTab,
    agent_count: usize,
    task_count: usize,
    width: usize,
    theme: &Theme,
) -> Line<'static> {
    let agents_label = format!(" Agents ({agent_count}) ");
    let tasks_label = format!(" Tasks ({task_count}) ");
    let agents_style = if active == InspectorTab::Agents {
        theme.selection
    } else {
        theme.dim
    };
    let tasks_style = if active == InspectorTab::Tasks {
        theme.selection
    } else {
        theme.dim
    };
    let spans = vec![
        Span::styled(agents_label, agents_style),
        Span::styled(" │ ", theme.border),
        Span::styled(tasks_label, tasks_style),
    ];
    Line::from(truncate_spans(&spans, width))
}

pub(crate) fn tasks_tab_view(
    state: &TasksTabState,
    agent_count: usize,
    width: usize,
    body_cap: usize,
    theme: &Theme,
) -> ModalView {
    let title = "Tasks".to_string();
    let hints = if state.stdin_input.is_some() {
        HINTS_STDIN
    } else {
        HINTS_TASKS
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
    lines.push(tab_header_line(
        InspectorTab::Tasks,
        agent_count,
        state.tasks.len(),
        width,
        theme,
    ));

    let mut cursor = None;
    if let Some(composer) = state.stdin_input.as_ref() {
        let prompt = "stdin> ";
        let prompt_w = display_width(prompt);
        let text = sanitize_inline(&composer.display_text());
        let (_, raw_col) = composer.cursor_position(usize::MAX);
        let (shown, shown_col) =
            super::pickers::visible_input_window(&text, raw_col, width.saturating_sub(prompt_w));
        let row = lines.len();
        lines.push(Line::from(vec![
            Span::styled(prompt, theme.accent),
            Span::styled(shown, theme.base),
        ]));
        cursor = Some(CursorSpec {
            row,
            col: (prompt_w + shown_col).min(width.saturating_sub(1)),
        });
    }

    if let Some(error) = state.error.as_deref() {
        lines.push(Line::from(Span::styled(
            truncate_with_ellipsis(&format!("error: {}", sanitize_inline(error)), width),
            theme.error,
        )));
    }

    let remaining = body_cap.saturating_sub(lines.len());
    if remaining == 0 {
        lines.truncate(body_cap);
        return ModalView {
            title,
            lines,
            hints,
            cursor,
        };
    }

    if state.tasks.is_empty() {
        let msg = if state.loading {
            "Loading tasks…"
        } else {
            "No background tasks"
        };
        lines.push(Line::from(Span::styled(msg, theme.dim)));
        lines.truncate(body_cap);
        return ModalView {
            title,
            lines,
            hints,
            cursor,
        };
    }

    let selected = state.selected.min(state.tasks.len().saturating_sub(1));
    let selected_task = state.tasks.get(selected);
    let detail_reserve = if remaining >= 6 {
        (remaining / 2).max(3)
    } else if remaining >= 3 {
        2
    } else {
        0
    };
    let list_budget = remaining.saturating_sub(detail_reserve).max(1);
    let (offset, visible) = composer_window(state.tasks.len(), selected, list_budget);
    let now_ms = now_epoch_ms();

    for (idx, task) in state.tasks.iter().enumerate().skip(offset).take(visible) {
        lines.push(task_row(task, idx == selected, now_ms, width, theme));
    }

    if detail_reserve >= 2
        && let Some(task) = selected_task
    {
        lines.push(Line::from(Span::styled(
            "─".repeat(width.min(60)),
            theme.border,
        )));
        let content_budget = body_cap.saturating_sub(lines.len());
        if content_budget > 0 {
            let meta = task_meta_line(task, now_ms, width, theme);
            lines.push(meta);
        }
        let output_budget = body_cap.saturating_sub(lines.len());
        if output_budget > 0 {
            for line in output_lines(state, task, width, output_budget, theme) {
                lines.push(line);
            }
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

fn task_state_style(state: &str, theme: &Theme) -> Style {
    match state.to_ascii_lowercase().as_str() {
        "running" => theme.status,
        "queued" => theme.warning,
        "exited" | "completed" => theme.success,
        "failed" | "timed_out" | "interrupted" => theme.error,
        "cancelled" => theme.dim,
        _ => theme.dim,
    }
}

fn task_duration_ms(task: &TaskDescriptor, now_ms: Option<u64>) -> Option<u64> {
    if let Some(ms) = task.duration_ms {
        return Some(ms);
    }
    if task.state.eq_ignore_ascii_case("running")
        && let (Some(start), Some(now)) = (task.started_at_ms, now_ms)
    {
        return Some(now.saturating_sub(start));
    }
    None
}

fn task_outcome_badge(task: &TaskDescriptor) -> Option<String> {
    if let Some(kind) = task.timeout_kind.as_deref() {
        let label = match kind.to_ascii_lowercase().as_str() {
            "idle" => "Idle",
            "lifetime" => "Lifetime",
            _ => kind,
        };
        return Some(format!("timeout:{label}"));
    }
    if let Some(code) = task.exit_code {
        return Some(format!("exit {code}"));
    }
    if let Some(err) = task.error.as_deref().filter(|s| !s.trim().is_empty()) {
        return Some(sanitize_inline(err));
    }
    None
}

fn task_row(
    task: &TaskDescriptor,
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
    let mut spans = vec![
        Span::styled(
            if selected { "› " } else { "  " },
            if selected { theme.selection } else { theme.dim },
        ),
        Span::styled(
            format!("[{}]", sanitize_inline(&task.state)),
            if selected {
                theme.selection
            } else {
                task_state_style(&task.state, theme)
            },
        ),
        Span::styled(format!(" {}", sanitize_inline(&task.label)), base_style),
    ];
    if task.interactive {
        spans.push(Span::styled(
            " [interactive]",
            if selected {
                theme.selection
            } else {
                theme.accent
            },
        ));
    }
    if let Some(badge) = task_outcome_badge(task) {
        spans.push(Span::styled(
            format!(" {badge}"),
            if selected {
                theme.selection
            } else if task.error.is_some() || task.timeout_kind.is_some() {
                theme.error
            } else {
                theme.dim
            },
        ));
    }
    if let Some(ms) = task_duration_ms(task, now_ms) {
        spans.push(Span::styled(
            format!(" {}", format_duration_ms(ms)),
            if selected { theme.selection } else { theme.dim },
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

fn task_meta_line(
    task: &TaskDescriptor,
    now_ms: Option<u64>,
    width: usize,
    theme: &Theme,
) -> Line<'static> {
    let mut parts = vec![
        format!("id: {}", sanitize_inline(&task.id)),
        format!("kind: {}", sanitize_inline(&task.kind)),
        format!("state: {}", sanitize_inline(&task.state)),
    ];
    if let Some(ms) = task_duration_ms(task, now_ms) {
        parts.push(format!("duration: {}", format_duration_ms(ms)));
    }
    if let Some(badge) = task_outcome_badge(task) {
        parts.push(badge);
    }
    if task.interactive {
        parts.push("interactive".to_string());
    }
    Line::from(Span::styled(
        truncate_with_ellipsis(&parts.join(" · "), width),
        theme.dim,
    ))
}

fn output_lines(
    state: &TasksTabState,
    task: &TaskDescriptor,
    width: usize,
    budget: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    if state.output_loading && state.output_task_id.as_deref() == Some(task.id.as_str()) {
        return vec![Line::from(Span::styled("Loading output…", theme.dim))];
    }
    if state.output_task_id.as_deref() != Some(task.id.as_str()) {
        return vec![Line::from(Span::styled(
            "Press Enter to read output",
            theme.dim,
        ))];
    }
    if state.output.is_empty() {
        let label = if state.output_eof {
            "(no output)"
        } else {
            "(waiting for output)"
        };
        return vec![Line::from(Span::styled(label, theme.dim))];
    }
    let mut wrapped = Vec::new();
    for raw in state.output.lines() {
        for line in wrap_text(&sanitize_inline(raw), width.max(1)) {
            wrapped.push(line);
        }
    }
    if state.output_truncated {
        wrapped.push("[output truncated]".to_string());
    }
    let max_start = wrapped.len().saturating_sub(budget);
    // `output_scroll` counts lines scrolled up from the tail (0 = pinned to tail).
    let start = max_start.saturating_sub(state.output_scroll.min(max_start));
    wrapped
        .into_iter()
        .skip(start)
        .take(budget)
        .map(|line| Line::from(Span::styled(line, theme.base)))
        .collect()
}
