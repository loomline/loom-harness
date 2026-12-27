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
        match progress.total {
            Some(total) => label.push_str(&format!(" {}/{}", progress.current, total)),
            None => label.push_str(&format!(" {}", progress.current)),
        }
    }
    label
}

/// One line containing all descriptors in `slot`, or `None` when empty.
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
