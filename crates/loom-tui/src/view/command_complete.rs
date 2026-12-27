//! Popup rendering for async slash-command argument completions.

use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};

use crate::app::AppState;
use crate::theme::Theme;

use super::chrome::{box_inner, framed_box};
use super::composer::composer_window;
use super::format::{sanitize_inline, spans_width, truncate_spans};
use super::palette::palette_rect;

/// Compose the command completion popup above the composer when active.
pub(crate) fn compose_command_complete_palette(
    area: Rect,
    transcript: Rect,
    state: &AppState,
    theme: &Theme,
) -> Option<super::palette::PaletteScene> {
    if !state.command_completion.is_open() {
        return None;
    }
    let items = state.command_completion.items();
    if items.is_empty() {
        return None;
    }
    let rect = palette_rect(area, transcript, items.len())?;
    let inner = box_inner(rect);
    let mut inner_lines = Vec::new();
    if inner.width > 0 && inner.height > 0 {
        let inner_width = inner.width as usize;
        let selected = state
            .command_completion
            .selected_index()
            .min(items.len().saturating_sub(1));
        let (offset, visible) = composer_window(items.len(), selected, inner.height as usize);
        inner_lines.reserve(visible);
        for (idx, item) in items.iter().enumerate().skip(offset).take(visible) {
            let is_selected = idx == selected;
            let base_style = if is_selected {
                theme.accent.add_modifier(Modifier::BOLD)
            } else {
                theme.base
            };
            let label = sanitize_inline(&item.label);
            let mut spans = vec![Span::styled(
                if is_selected {
                    format!("> {label}")
                } else {
                    format!("  {label}")
                },
                base_style,
            )];
            if let Some(disambig) = item.disambiguator.as_deref() {
                let disambig = sanitize_inline(disambig);
                if !disambig.is_empty() {
                    spans.push(Span::styled(format!(" [{disambig}]"), theme.dim));
                }
            }
            if !item.description.trim().is_empty() {
                let desc = sanitize_inline(&item.description);
                spans.push(Span::styled(format!(" — {desc}"), theme.dim));
            }
            let truncated = truncate_spans(&spans, inner_width);
            let used = spans_width(&truncated);
            let mut row = truncated;
            if used < inner_width {
                row.push(Span::raw(" ".repeat(inner_width - used)));
            }
            inner_lines.push(Line::from(row));
        }
    }
    let title = Line::from(Span::styled(
        format!("/{}", sanitize_inline(state.command_completion.command())),
        theme.accent,
    ));
    let lines = framed_box(rect, Some(&title), theme.border, &inner_lines);
    Some(super::palette::PaletteScene { area: rect, lines })
}
