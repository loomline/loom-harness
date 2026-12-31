//! Shared helpers for coding-agent tool renderers.

use std::borrow::Cow;

use loom_tui::Theme;
use loom_tui::tool::{
    GENERIC_COLLAPSED_LINES, Line, ToolGroupHint, ToolView, base_span, render_output_text,
};
use loom_tui::width::{sanitize_text, wrap_line};
use serde_json::{Map, Value};

/// Build an activity-group hint shared by read-only exploration tools.
pub(super) fn explore_group_hint(item_summary: String) -> ToolGroupHint {
    ToolGroupHint {
        key: Cow::Borrowed("explore"),
        active_label: Cow::Borrowed("Exploring"),
        done_label: Cow::Borrowed("Explored"),
        item_summary,
    }
}

/// Render tool output using the standard truncated text layout.
pub(super) fn render_generic_output(
    view: &ToolView<'_>,
    expanded: bool,
    theme: &Theme,
    width: usize,
) -> Vec<Line<'static>> {
    render_output_text(view, expanded, GENERIC_COLLAPSED_LINES, theme, width)
}

/// Render a wrapped `path: <value>` header line for approval previews.
pub(super) fn path_preview_lines(
    path: &str,
    theme: &Theme,
    wrap_width: usize,
) -> Vec<Line<'static>> {
    wrap_line(
        Line::from(base_span(format!("path: {}", sanitize_text(path)), theme)),
        wrap_width,
    )
}

/// Read an optional string field from a JSON object, failing if the key is
/// present with a non-string value.
pub(super) fn optional_str_field<'a>(
    obj: &'a Map<String, Value>,
    key: &str,
) -> Result<Option<&'a str>, ()> {
    match obj.get(key) {
        None => Ok(None),
        Some(value) => value.as_str().map(Some).ok_or(()),
    }
}
