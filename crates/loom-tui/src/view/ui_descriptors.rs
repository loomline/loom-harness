//! Rendering of declarative UI descriptor slots.

use loom_app_client::{UiDescriptor, UiDescriptorLevel, UiSlot};
use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::app::AppState;
use crate::theme::Theme;

use super::format::{sanitize_inline, truncate_spans};

/// Theme style for a descriptor severity level.
pub(crate) fn level_style(level: Option<UiDescriptorLevel>, theme: &Theme) -> Style {
    match level {
        None | Some(UiDescriptorLevel::Info) => theme.footer,
        Some(UiDescriptorLevel::Warning) => theme.warning,
        Some(UiDescriptorLevel::Error) => theme.error,
        Some(UiDescriptorLevel::Success) => theme.success,
    }
}

/// Maximum number of visual rows rendered for multi-line editor-adjacent slots.
pub(crate) const MAX_WIDGET_SLOT_LINES: usize = 6;
/// Width in cells of the inline progress bar rendered in descriptors.
const PROGRESS_BAR_WIDTH: usize = 8;

/// Format a descriptor progress value as a compact bar `[███░░░] current/total`.
fn format_progress_bar(current: u64, total: Option<u64>) -> String {
    match total {
        Some(total) if total > 0 => {
            let clamped = current.min(total);
            let filled = ((clamped as u128).saturating_mul(PROGRESS_BAR_WIDTH as u128)
                / total as u128) as usize;
            let filled = filled.min(PROGRESS_BAR_WIDTH);
            format!(
                "[{}{}] {clamped}/{total}",
                "█".repeat(filled),
                "░".repeat(PROGRESS_BAR_WIDTH - filled)
            )
        }
        _ => current.to_string(),
    }
}

/// Plain-text display label for one descriptor.
///
/// The required `text` fallback is always rendered, optionally prefixed by the
/// title, annotated with sanitized `detail`, and suffixed with bounded
/// progress counts.
pub(crate) fn descriptor_label(descriptor: &UiDescriptor) -> String {
    let text = sanitize_inline(&descriptor.text);
    let text = text.trim();
    if text.is_empty() {
        return String::new();
    }
    let mut label = match descriptor.title.as_deref() {
        Some(title) => {
            let title = sanitize_inline(title);
            let title = title.trim();
            if title.is_empty() {
                text.to_string()
            } else {
                format!("{title}: {text}")
            }
        }
        None => text.to_string(),
    };
    if let Some(detail) = descriptor.detail.as_deref() {
        let detail = sanitize_inline(detail);
        let detail = detail.trim();
        if !detail.is_empty() {
            label.push_str(&format!(" ({detail})"));
        }
    }
    if let Some(progress) = descriptor.progress {
        label.push(' ');
        label.push_str(&format_progress_bar(progress.current, progress.total));
    }
    label
}

/// Multi-line rows for all descriptors in `slot`, capped at `max_lines`.
///
/// Uses `descriptor.lines` when non-empty, falling back to `descriptor_label`.
pub(crate) fn slot_lines(
    state: &AppState,
    slot: UiSlot,
    width: usize,
    max_lines: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    if width == 0 || max_lines == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    for descriptor in state.ui_descriptors.values() {
        if descriptor.slot != slot {
            continue;
        }
        let style = level_style(descriptor.level, theme);
        if descriptor.lines.is_empty() {
            let label = descriptor_label(descriptor);
            if !label.is_empty() {
                let spans = vec![Span::styled(label, style)];
                out.push(Line::from(truncate_spans(&spans, width)));
            }
        } else {
            for raw in &descriptor.lines {
                if out.len() >= max_lines {
                    return out;
                }
                let cleaned = sanitize_inline(raw);
                let spans = vec![Span::styled(cleaned, style)];
                out.push(Line::from(truncate_spans(&spans, width)));
            }
        }
        if out.len() >= max_lines {
            out.truncate(max_lines);
            return out;
        }
    }
    out
}

/// One line containing all descriptors in `slot`, or `None` when empty.
///
/// For [`UiSlot::Widget`], declared `ui://` resources append their plain-text
/// `fallback_text` so terminal users still observe rich resources.
pub(crate) fn slot_line(
    state: &AppState,
    slot: UiSlot,
    width: usize,
    theme: &Theme,
) -> Option<Line<'static>> {
    let mut spans = Vec::new();
    for descriptor in state.ui_descriptors.values() {
        if descriptor.slot != slot {
            continue;
        }
        let label = descriptor_label(descriptor);
        if label.is_empty() {
            continue;
        }
        if !spans.is_empty() {
            spans.push(Span::styled(" · ", theme.footer));
        }
        spans.push(Span::styled(label, level_style(descriptor.level, theme)));
    }
    if slot == UiSlot::Widget {
        for resource in &state.ui_resources {
            let fallback = sanitize_inline(&resource.fallback_text);
            let fallback = fallback.trim();
            if fallback.is_empty() {
                continue;
            }
            let label = match resource.title.as_deref().map(sanitize_inline) {
                Some(title) if !title.trim().is_empty() => format!("{}: {fallback}", title.trim()),
                _ => fallback.to_string(),
            };
            if !spans.is_empty() {
                spans.push(Span::styled(" · ", theme.footer));
            }
            spans.push(Span::styled(label, theme.dim));
        }
    }
    if spans.is_empty() {
        return None;
    }
    Some(Line::from(truncate_spans(&spans, width)))
}

/// Segments for footer-slot descriptors in deterministic `(extension, id)`
/// order. Status and toast descriptors render in their own slot rows.
pub(crate) fn footer_descriptor_segments(state: &AppState, theme: &Theme) -> Vec<(String, Style)> {
    let mut segments = Vec::new();
    for descriptor in state.ui_descriptors.values() {
        if descriptor.slot != UiSlot::Footer {
            continue;
        }
        let label = descriptor_label(descriptor);
        if label.is_empty() {
            continue;
        }
        segments.push((label, level_style(descriptor.level, theme)));
    }
    segments
}
