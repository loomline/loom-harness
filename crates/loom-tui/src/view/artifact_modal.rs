//! View builder for the generic named artifact index modal.

use ratatui::text::{Line, Span};

use crate::app::ArtifactModalState;
use crate::theme::Theme;
use crate::width::{truncate_with_ellipsis, wrap_text};

use super::composer::composer_window;
use super::format::sanitize_inline;
use super::modal::ModalView;

const HINTS_ARTIFACTS: &str = "↑/↓ select · Enter preview · PgUp/PgDn scroll · r refresh · Esc";

pub(crate) fn artifact_modal_view(
    state: &ArtifactModalState,
    width: usize,
    body_cap: usize,
    theme: &Theme,
) -> ModalView {
    let title = match state.scope_id.as_deref() {
        Some(scope) => format!("Artifacts: {}", sanitize_inline(scope)),
        None => "Artifacts".to_string(),
    };
    let mut lines = Vec::new();
    if let Some(error) = state.error.as_deref() {
        lines.push(Line::from(Span::styled(
            truncate_with_ellipsis(&format!("error: {}", sanitize_inline(error)), width),
            theme.error,
        )));
    }
    if state.artifacts.is_empty() {
        let msg = if state.loading {
            "Loading artifacts…"
        } else {
            "No artifacts"
        };
        lines.push(Line::from(Span::styled(msg, theme.dim)));
        lines.truncate(body_cap);
        return ModalView {
            title,
            lines,
            hints: HINTS_ARTIFACTS,
            cursor: None,
        };
    }

    let remaining = body_cap.saturating_sub(lines.len());
    let list_budget = if remaining >= 6 {
        (remaining / 2).max(2)
    } else {
        remaining.max(1)
    };
    let selected = state.selected.min(state.artifacts.len().saturating_sub(1));
    let (offset, visible) = composer_window(state.artifacts.len(), selected, list_budget);
    for (idx, entry) in state
        .artifacts
        .iter()
        .enumerate()
        .skip(offset)
        .take(visible)
    {
        let is_selected = idx == selected;
        let marker = if is_selected { "› " } else { "  " };
        let author = entry
            .author
            .as_deref()
            .map(|a| format!(" · {}", sanitize_inline(a)))
            .unwrap_or_default();
        let row = format!(
            "{marker}{} · {} · v{}{author} · {}B",
            sanitize_inline(&entry.name),
            sanitize_inline(&entry.kind),
            entry.version,
            entry.byte_len
        );
        let style = if is_selected {
            theme.selection
        } else {
            theme.base
        };
        lines.push(Line::from(Span::styled(
            truncate_with_ellipsis(&row, width),
            style,
        )));
    }

    let preview_budget = body_cap.saturating_sub(lines.len());
    if preview_budget >= 2 {
        lines.push(Line::from(Span::styled(
            "─".repeat(width.min(60)),
            theme.border,
        )));
        let content_budget = preview_budget - 1;
        if state.preview_loading {
            lines.push(Line::from(Span::styled("Loading preview…", theme.dim)));
        } else if let Some(preview) = state.preview.as_deref() {
            let mut wrapped_lines = Vec::new();
            for raw in preview.lines() {
                for line in wrap_text(&sanitize_inline(raw), width.max(1)) {
                    wrapped_lines.push(line);
                }
            }
            if state.preview_truncated {
                wrapped_lines.push("[preview truncated]".to_string());
            }
            let start = state
                .preview_scroll
                .min(wrapped_lines.len().saturating_sub(1));
            for line in wrapped_lines.into_iter().skip(start).take(content_budget) {
                lines.push(Line::from(Span::styled(line, theme.base)));
            }
        } else {
            lines.push(Line::from(Span::styled(
                "Press Enter to load preview",
                theme.dim,
            )));
        }
    }

    lines.truncate(body_cap);
    ModalView {
        title,
        lines,
        hints: HINTS_ARTIFACTS,
        cursor: None,
    }
}
