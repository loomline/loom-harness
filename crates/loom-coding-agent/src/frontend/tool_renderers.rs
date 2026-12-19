//! Coding-agent tool renderers registered with `loom-tui` at launch.
//!
//! The terminal frontend is tool-agnostic; these renderers reproduce the
//! coding-specific call headers, `write`/`edit` diffs, shell output collapse
//! behavior, and subagent session extraction.

use std::sync::Arc;

use loom_tui::tool::{
    Line, Span, ToolRenderer, ToolRendererRegistry, ToolView, base_span, dim_span, metadata_lines,
    render_output_text, single_line, string_arg, tool_span, u64_arg,
};
use loom_tui::width::sanitize_text;
use loom_tui::{Theme, render_file_diff};
use serde_json::Value;

const BASH_COLLAPSED_LINES: usize = 6;
const SUBAGENT_SESSION_PREFIX: &str = "subagent session:";

/// Renderer for the coding-agent built-in file and shell tools.
#[derive(Debug, Clone, Copy, Default)]
pub struct CodingToolRenderer;

impl CodingToolRenderer {
    fn edit_diff(
        &self,
        name: &str,
        arguments: &Value,
        theme: &Theme,
        width: usize,
    ) -> Option<Vec<Line<'static>>> {
        let path = string_arg(arguments, &["path"]);
        let lines = if name == "write" {
            let content = string_arg(arguments, &["content"])?;
            render_file_diff("", &sanitize_text(content), path, theme, width)
        } else {
            let old = string_arg(arguments, &["old_string", "old_text"])?;
            let new = string_arg(arguments, &["new_string", "new_text"])?;
            render_file_diff(&sanitize_text(old), &sanitize_text(new), path, theme, width)
        };
        (!lines.is_empty()).then_some(lines)
    }
}

impl ToolRenderer for CodingToolRenderer {
    fn render_header(
        &self,
        name: &str,
        arguments: &Value,
        theme: &Theme,
        width: usize,
    ) -> Vec<Line<'static>> {
        use loom_tui::width::wrap_line;

        let spans = match name {
            "bash" => {
                let command = string_arg(arguments, &["command"]).unwrap_or("");
                vec![
                    Span::styled("$ ", theme.tool),
                    base_span(single_line(command), theme),
                ]
            }
            "read" => {
                let path = string_arg(arguments, &["path"]).unwrap_or("");
                let mut spans = vec![
                    tool_span("read ", theme),
                    base_span(single_line(path), theme),
                ];
                let offset = u64_arg(arguments, "offset");
                let limit = u64_arg(arguments, "limit");
                if offset.is_some() || limit.is_some() {
                    let mut parts = Vec::new();
                    if let Some(offset) = offset {
                        parts.push(format!("offset {offset}"));
                    }
                    if let Some(limit) = limit {
                        parts.push(format!("limit {limit}"));
                    }
                    spans.push(dim_span(format!(" ({})", parts.join(", ")), theme));
                }
                spans
            }
            "write" => {
                let path = string_arg(arguments, &["path"]).unwrap_or("");
                vec![
                    tool_span("write ", theme),
                    base_span(single_line(path), theme),
                ]
            }
            "edit" => {
                let path = string_arg(arguments, &["path"]).unwrap_or("");
                vec![
                    tool_span("edit ", theme),
                    base_span(single_line(path), theme),
                ]
            }
            "grep" => {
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
                spans
            }
            "glob" => {
                let pattern = string_arg(arguments, &["pattern"]).unwrap_or("");
                let mut spans = vec![
                    tool_span("glob ", theme),
                    base_span(single_line(pattern), theme),
                ];
                if let Some(path) = string_arg(arguments, &["path"]) {
                    spans.push(dim_span(format!(" in {}", single_line(path)), theme));
                }
                spans
            }
            "ls" => {
                let mut spans = vec![tool_span("ls", theme)];
                if let Some(path) = string_arg(arguments, &["path"]) {
                    spans.push(base_span(format!(" {}", single_line(path)), theme));
                }
                spans
            }
            _ => {
                let empty = arguments.is_null()
                    || arguments
                        .as_object()
                        .is_some_and(|object| object.is_empty());
                let mut spans = vec![tool_span(single_line(name), theme)];
                if !empty {
                    let preview = serde_json::to_string(arguments).unwrap_or_default();
                    spans.push(Span::raw(" "));
                    spans.push(dim_span(single_line(&preview), theme));
                }
                spans
            }
        };
        wrap_line(Line::from(spans), width)
    }

    fn render_output(
        &self,
        view: &ToolView<'_>,
        expanded: bool,
        theme: &Theme,
        width: usize,
    ) -> Vec<Line<'static>> {
        if !view.is_error
            && matches!(view.name, "write" | "edit")
            && let Some(mut diff) = self.edit_diff(view.name, view.arguments, theme, width)
        {
            if let Some(meta) = metadata_lines(false, view.duration_ms, theme, width) {
                diff.extend(meta);
            }
            return diff;
        }
        let collapsed = if view.name == "bash" {
            BASH_COLLAPSED_LINES
        } else {
            loom_tui::tool::GENERIC_COLLAPSED_LINES
        };
        render_output_text(view, expanded, collapsed, theme, width)
    }

    fn collapsed_lines(&self, name: &str) -> usize {
        if name == "bash" {
            BASH_COLLAPSED_LINES
        } else {
            loom_tui::tool::GENERIC_COLLAPSED_LINES
        }
    }
}

/// Renderer for subagent delegation tool output.
#[derive(Debug, Clone, Copy, Default)]
pub struct SubagentToolRenderer;

impl ToolRenderer for SubagentToolRenderer {
    fn render_header(
        &self,
        name: &str,
        arguments: &Value,
        theme: &Theme,
        width: usize,
    ) -> Vec<Line<'static>> {
        loom_tui::tool::GenericToolRenderer.render_header(name, arguments, theme, width)
    }

    fn render_output(
        &self,
        view: &ToolView<'_>,
        expanded: bool,
        theme: &Theme,
        width: usize,
    ) -> Vec<Line<'static>> {
        render_output_text(
            view,
            expanded,
            loom_tui::tool::GENERIC_COLLAPSED_LINES,
            theme,
            width,
        )
    }

    fn subagent_session_id(&self, _tool_name: &str, output: &str) -> Option<String> {
        // Keep the last non-empty session line so a newer child reference wins.
        output.lines().rev().find_map(|line| {
            let id = line.trim().strip_prefix(SUBAGENT_SESSION_PREFIX)?.trim();
            (!id.is_empty()).then(|| id.to_string())
        })
    }
}

/// Build the registry of coding-agent tool renderers for TUI launch.
pub fn coding_tool_renderers() -> ToolRendererRegistry {
    let coding: Arc<dyn ToolRenderer> = Arc::new(CodingToolRenderer);
    let mut registry = ToolRendererRegistry::new();
    for name in ["bash", "read", "write", "edit", "grep", "glob", "ls"] {
        registry.register(name, Arc::clone(&coding));
    }
    let subagent: Arc<dyn ToolRenderer> = Arc::new(SubagentToolRenderer);
    registry.register("delegate", Arc::clone(&subagent));
    registry.register_namespace("subagent", subagent);
    registry
}
