//! Renderers for the built-in search and directory tools (`grep`, `glob`, `ls`).

use loom_tui::Theme;
use loom_tui::tool::{
    Line, ToolGroupHint, ToolRenderer, ToolView, base_span, dim_span, single_line, string_arg,
    tool_span,
};
use loom_tui::width::wrap_line;
use serde_json::Value;

use super::helpers::{explore_group_hint, render_generic_output};

/// Renderer for content search (`grep`).
#[derive(Debug, Clone, Copy, Default)]
pub struct GrepToolRenderer;

impl ToolRenderer for GrepToolRenderer {
    fn render_header(
        &self,
        _name: &str,
        arguments: &Value,
        theme: &Theme,
        width: usize,
    ) -> Vec<Line<'static>> {
        let pattern = string_arg(arguments, &["pattern"]).unwrap_or("");
        let mut spans = vec![
            tool_span("grep ", theme),
            base_span(single_line(pattern), theme),
        ];
        if let Some(path) = string_arg(arguments, &["path"]) {
            spans.push(base_span(format!(" {}", single_line(path)), theme));
        }
        if let Some(glob) = string_arg(arguments, &["glob"]) {
            spans.push(dim_span(format!(" (glob: {})", single_line(glob)), theme));
        }
        wrap_line(Line::from(spans), width)
    }

    fn render_output(
        &self,
        view: &ToolView<'_>,
        expanded: bool,
        theme: &Theme,
        width: usize,
    ) -> Vec<Line<'static>> {
        render_generic_output(view, expanded, theme, width)
    }

    fn activity_group(&self, _name: &str, arguments: &Value) -> Option<ToolGroupHint> {
        let pattern = string_arg(arguments, &["pattern"]).unwrap_or("");
        let summary = if pattern.is_empty() {
            "Grep".to_string()
        } else {
            format!("Grep {}", single_line(pattern))
        };
        Some(explore_group_hint(summary))
    }
}

/// Renderer for filename globbing (`glob`).
#[derive(Debug, Clone, Copy, Default)]
pub struct GlobToolRenderer;

impl ToolRenderer for GlobToolRenderer {
    fn render_header(
        &self,
        _name: &str,
        arguments: &Value,
        theme: &Theme,
        width: usize,
    ) -> Vec<Line<'static>> {
        let pattern = string_arg(arguments, &["pattern"]).unwrap_or("");
        let mut spans = vec![
            tool_span("glob ", theme),
            base_span(single_line(pattern), theme),
        ];
        if let Some(path) = string_arg(arguments, &["path"]) {
            spans.push(dim_span(format!(" in {}", single_line(path)), theme));
        }
        wrap_line(Line::from(spans), width)
    }

    fn render_output(
        &self,
        view: &ToolView<'_>,
        expanded: bool,
        theme: &Theme,
        width: usize,
    ) -> Vec<Line<'static>> {
        render_generic_output(view, expanded, theme, width)
    }

    fn activity_group(&self, _name: &str, arguments: &Value) -> Option<ToolGroupHint> {
        let pattern = string_arg(arguments, &["pattern"]).unwrap_or("");
        let summary = if pattern.is_empty() {
            "Glob".to_string()
        } else {
            format!("Glob {}", single_line(pattern))
        };
        Some(explore_group_hint(summary))
    }
}

/// Renderer for directory listing (`ls`).
#[derive(Debug, Clone, Copy, Default)]
pub struct LsToolRenderer;

impl ToolRenderer for LsToolRenderer {
    fn render_header(
        &self,
        _name: &str,
        arguments: &Value,
        theme: &Theme,
        width: usize,
    ) -> Vec<Line<'static>> {
        let mut spans = vec![tool_span("ls", theme)];
        if let Some(path) = string_arg(arguments, &["path"]) {
            spans.push(base_span(format!(" {}", single_line(path)), theme));
        }
        wrap_line(Line::from(spans), width)
    }

    fn render_output(
        &self,
        view: &ToolView<'_>,
        expanded: bool,
        theme: &Theme,
        width: usize,
    ) -> Vec<Line<'static>> {
        render_generic_output(view, expanded, theme, width)
    }

    fn activity_group(&self, _name: &str, arguments: &Value) -> Option<ToolGroupHint> {
        let path = string_arg(arguments, &["path"]).unwrap_or("");
        let summary = if path.is_empty() {
            "Ls".to_string()
        } else {
            format!("Ls {}", single_line(path))
        };
        Some(explore_group_hint(summary))
    }
}
