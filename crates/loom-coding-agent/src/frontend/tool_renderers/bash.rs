//! Renderer for the built-in `bash` tool.

use loom_tui::Theme;
use loom_tui::tool::{
    Line, Span, ToolRenderer, ToolView, base_span, dim_span, render_output_text_tail, single_line,
    string_arg,
};
use loom_tui::width::{sanitize_text, wrap_line};
use serde_json::Value;

use super::helpers::optional_str_field;

/// Number of trailing output lines kept visible when `bash` output is collapsed.
pub const BASH_COLLAPSED_LINES: usize = 6;

/// Renderer for shell command execution (`bash`).
#[derive(Debug, Clone, Copy, Default)]
pub struct BashToolRenderer;

impl ToolRenderer for BashToolRenderer {
    fn render_header(
        &self,
        _name: &str,
        arguments: &Value,
        theme: &Theme,
        width: usize,
    ) -> Vec<Line<'static>> {
        let command = string_arg(arguments, &["command"]).unwrap_or("");
        let mut spans = Vec::new();
        if let Some(workdir) = string_arg(arguments, &["workdir"]).filter(|w| !w.trim().is_empty())
        {
            spans.push(dim_span(format!("(in {}) ", single_line(workdir)), theme));
        }
        spans.push(Span::styled("$ ", theme.tool));
        spans.push(base_span(single_line(command), theme));
        wrap_line(Line::from(spans), width)
    }

    fn render_output(
        &self,
        view: &ToolView<'_>,
        expanded: bool,
        theme: &Theme,
        width: usize,
    ) -> Vec<Line<'static>> {
        render_output_text_tail(view, expanded, BASH_COLLAPSED_LINES, theme, width)
    }

    fn collapsed_lines(&self, _name: &str) -> usize {
        BASH_COLLAPSED_LINES
    }

    fn render_approval_args(
        &self,
        _name: &str,
        arguments: &Value,
        theme: &Theme,
        width: usize,
    ) -> Option<Vec<Line<'static>>> {
        let obj = arguments.as_object()?;
        let command = obj.get("command").and_then(Value::as_str)?;
        let only_known = obj
            .keys()
            .all(|k| matches!(k.as_str(), "command" | "workdir"));
        if !only_known {
            return None;
        }
        let workdir = optional_str_field(obj, "workdir").ok()?;
        let wrap_width = width.max(1);
        let mut out = Vec::new();
        if let Some(w) = workdir.filter(|w| !w.trim().is_empty()) {
            out.extend(wrap_line(
                Line::from(dim_span(format!("workdir: {}", sanitize_text(w)), theme)),
                wrap_width,
            ));
        }
        if command.is_empty() {
            out.push(Line::from(base_span("$", theme)));
        } else {
            for (i, line) in sanitize_text(command).lines().enumerate() {
                let prefix = if i == 0 { "$ " } else { "  " };
                out.extend(wrap_line(
                    Line::from(base_span(format!("{prefix}{line}"), theme)),
                    wrap_width,
                ));
            }
        }
        Some(out)
    }
}
