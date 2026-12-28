//! Grouped read-only `/diagnostics` modal view.

use loom_app_client::DiagnosticLevel;
use ratatui::text::{Line, Span};

use crate::app::{DIAGNOSTIC_GROUPS, DiagnosticsModalState};
use crate::theme::Theme;
use crate::width::{sanitize_text, truncate_with_ellipsis, wrap_text};

use super::format::sanitize_inline;
use super::modal::ModalView;

const HINTS_DIAGNOSTICS: &str = "↑/↓ select · PgUp/PgDn scroll detail · Esc/Enter close";

pub(super) fn diagnostics_modal_view(
    state: &DiagnosticsModalState,
    width: usize,
    body_cap: usize,
    theme: &Theme,
) -> ModalView {
    let title = if state.items.is_empty() {
        "Diagnostics".to_string()
    } else {
        format!("Diagnostics ({})", state.items.len())
    };
    if body_cap == 0 {
        return ModalView {
            title,
            lines: Vec::new(),
            hints: HINTS_DIAGNOSTICS,
            cursor: None,
        };
    }
    if state.items.is_empty() {
        return ModalView {
            title,
            lines: vec![Line::from(Span::styled(
                "No diagnostics recorded.",
                theme.dim,
            ))],
            hints: HINTS_DIAGNOSTICS,
            cursor: None,
        };
    }

    let detail_reserve = if body_cap >= 8 {
        (body_cap / 2).clamp(3, 8)
    } else if body_cap >= 4 {
        2
    } else {
        0
    };
    let list_budget = body_cap.saturating_sub(if detail_reserve > 0 {
        detail_reserve + 1
    } else {
        0
    });

    let mut rows: Vec<(Option<usize>, Line<'static>)> = Vec::new();
    let mut flat_idx = 0usize;
    for &group in DIAGNOSTIC_GROUPS {
        let group_items: Vec<_> = state
            .items
            .iter()
            .filter(|item| item.source == group)
            .collect();
        if group_items.is_empty() {
            continue;
        }
        rows.push((
            None,
            Line::from(Span::styled(format!("── {group} ──"), theme.dim)),
        ));
        for item in group_items {
            let selected = flat_idx == state.selected;
            let (icon, icon_style) = match item.level {
                DiagnosticLevel::Error => ("✗", theme.error),
                DiagnosticLevel::Warning => ("⚠", theme.warning),
                DiagnosticLevel::Info => ("·", theme.dim),
                _ => ("·", theme.dim),
            };
            let count_suffix = if item.count > 1 {
                format!(" (×{})", item.count)
            } else {
                String::new()
            };
            let summary = sanitize_inline(&item.summary);
            let full = format!("{icon} {summary}{count_suffix}");
            let truncated = truncate_with_ellipsis(&full, width.max(1));
            let line = if selected {
                Line::from(Span::styled(truncated, theme.selection))
            } else {
                let prefix = format!("{icon} ");
                let rest = truncated.strip_prefix(&prefix).unwrap_or(&truncated);
                Line::from(vec![
                    Span::styled(prefix, icon_style),
                    Span::styled(rest.to_string(), theme.base),
                ])
            };
            rows.push((Some(flat_idx), line));
            flat_idx += 1;
        }
    }

    let selected_row = rows
        .iter()
        .position(|(idx, _)| *idx == Some(state.selected))
        .unwrap_or(0);
    let list_start = if list_budget == 0 || rows.len() <= list_budget {
        0
    } else {
        selected_row
            .saturating_sub(list_budget.saturating_sub(1))
            .min(rows.len().saturating_sub(list_budget))
    };

    let mut lines: Vec<Line<'static>> = rows
        .into_iter()
        .skip(list_start)
        .take(list_budget)
        .map(|(_, line)| line)
        .collect();

    if detail_reserve > 0
        && let Some(item) = state.selected_item()
    {
        let sep = "─".repeat(width.clamp(1, 48));
        lines.push(Line::from(Span::styled(sep, theme.border)));
        let mut detail_rows: Vec<Line<'static>> = Vec::new();
        for wrapped in wrap_text(&sanitize_text(&item.summary), width.max(1)) {
            detail_rows.push(Line::from(Span::styled(wrapped, theme.base)));
        }
        if let Some(detail) = item.detail.as_deref().filter(|d| !d.trim().is_empty()) {
            for wrapped in wrap_text(&sanitize_text(detail), width.max(1)) {
                detail_rows.push(Line::from(Span::styled(wrapped, theme.dim)));
            }
        }
        if let Some(rem) = item.remediation.as_deref().filter(|r| !r.trim().is_empty()) {
            for wrapped in wrap_text(&format!("→ {}", sanitize_text(rem)), width.max(1)) {
                detail_rows.push(Line::from(Span::styled(wrapped, theme.warning)));
            }
        }
        let max_scroll = detail_rows.len().saturating_sub(detail_reserve);
        let start = state.detail_scroll.min(max_scroll);
        lines.extend(detail_rows.into_iter().skip(start).take(detail_reserve));
    }

    ModalView {
        title,
        lines,
        hints: HINTS_DIAGNOSTICS,
        cursor: None,
    }
}
