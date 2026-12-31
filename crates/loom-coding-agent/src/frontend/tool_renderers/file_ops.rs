//! Renderers for the built-in file tools (`read`, `write`, `edit`).

use loom_tui::tool::{
    Line, Span, ToolGroupHint, ToolRenderer, ToolView, base_span, dim_span, metadata_lines,
    single_line, string_arg, tool_span, u64_arg,
};
use loom_tui::width::{sanitize_text, wrap_line};
use loom_tui::{
    DiffLayout, DiffRenderOptions, Theme, render_file_diff_with_options,
    render_unified_diff_with_options,
};
use serde_json::{Map, Value};

use super::helpers::{
    explore_group_hint, optional_str_field, path_preview_lines, render_generic_output,
};

/// Renderer for reading file contents (`read`).
#[derive(Debug, Clone, Copy, Default)]
pub struct ReadToolRenderer;

impl ToolRenderer for ReadToolRenderer {
    fn render_header(
        &self,
        _name: &str,
        arguments: &Value,
        theme: &Theme,
        width: usize,
    ) -> Vec<Line<'static>> {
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
        wrap_line(Line::from(spans), width)
    }

    fn render_output(
        &self,
        view: &ToolView<'_>,
        expanded: bool,
        theme: &Theme,
        width: usize,
    ) -> Vec<Line<'static>> {
        if !view.is_error && !expanded {
            let output = view.output.unwrap_or("");
            let cleaned = sanitize_text(output);
            let body = cleaned.trim_end_matches('\n');
            let count = if body.is_empty() {
                0
            } else {
                body.split('\n').count()
            };
            let noun = if count == 1 { "line" } else { "lines" };
            let mut spans = vec![dim_span(
                format!("({count} {noun}; Ctrl+O to expand)"),
                theme,
            )];
            if let Some(duration) = view.duration_ms {
                spans.push(dim_span(format!(" · {duration} ms"), theme));
            }
            return wrap_line(Line::from(spans), width);
        }
        render_generic_output(view, expanded, theme, width)
    }

    fn activity_group(&self, _name: &str, arguments: &Value) -> Option<ToolGroupHint> {
        let path = string_arg(arguments, &["path"]).unwrap_or("");
        let summary = if path.is_empty() {
            "Read".to_string()
        } else {
            format!("Read {}", single_line(path))
        };
        Some(explore_group_hint(summary))
    }
}

/// Renderer for creating or overwriting files (`write`).
#[derive(Debug, Clone, Copy, Default)]
pub struct WriteToolRenderer;

impl WriteToolRenderer {
    fn write_diff(
        arguments: &Value,
        diff_layout: DiffLayout,
        theme: &Theme,
        width: usize,
    ) -> Option<Vec<Line<'static>>> {
        let path = string_arg(arguments, &["path"]);
        let content = string_arg(arguments, &["content"])?;
        let diff_options = DiffRenderOptions {
            layout: diff_layout,
            file_path: path,
            ..DiffRenderOptions::default()
        };
        let lines = render_file_diff_with_options(
            "",
            &sanitize_text(content),
            path,
            theme,
            width,
            &diff_options,
        );
        (!lines.is_empty()).then_some(lines)
    }
}

impl ToolRenderer for WriteToolRenderer {
    fn render_header(
        &self,
        _name: &str,
        arguments: &Value,
        theme: &Theme,
        width: usize,
    ) -> Vec<Line<'static>> {
        let path = string_arg(arguments, &["path"]).unwrap_or("");
        let spans = vec![
            tool_span("write ", theme),
            base_span(single_line(path), theme),
        ];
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
            && let Some(mut diff) = Self::write_diff(view.arguments, view.diff_layout, theme, width)
        {
            if let Some(meta) = metadata_lines(false, view.duration_ms, theme, width) {
                diff.extend(meta);
            }
            return diff;
        }
        render_generic_output(view, expanded, theme, width)
    }

    fn render_approval_args(
        &self,
        _name: &str,
        arguments: &Value,
        theme: &Theme,
        width: usize,
    ) -> Option<Vec<Line<'static>>> {
        let obj = arguments.as_object()?;
        if !(obj.contains_key("plan") || obj.contains_key("content")) {
            return None;
        }
        let only_known = obj
            .keys()
            .all(|k| matches!(k.as_str(), "path" | "plan" | "content"));
        if !only_known || (obj.contains_key("plan") && obj.contains_key("content")) {
            return None;
        }
        let path = optional_str_field(obj, "path").ok()?;
        let text = obj
            .get("plan")
            .or_else(|| obj.get("content"))
            .and_then(Value::as_str)?;
        if text.is_empty() && path.is_none() {
            return None;
        }
        let wrap_width = width.max(1);
        let mut out = Vec::new();
        if let Some(p) = path {
            out.extend(path_preview_lines(p, theme, wrap_width));
        }
        if obj.contains_key("content") {
            let diff_options = DiffRenderOptions {
                layout: DiffLayout::default(),
                file_path: path,
                ..DiffRenderOptions::default()
            };
            let diff = render_file_diff_with_options(
                "",
                &sanitize_text(text),
                path,
                theme,
                wrap_width,
                &diff_options,
            );
            out.extend(diff);
        } else {
            for line in sanitize_text(text).lines() {
                out.extend(wrap_line(Line::from(dim_span(line, theme)), wrap_width));
            }
        }
        Some(out)
    }
}

/// Renderer for surgical file edits (`edit`).
#[derive(Debug, Clone, Copy, Default)]
pub struct EditToolRenderer;

impl EditToolRenderer {
    fn structured_edit_diff(
        structured: Option<&Value>,
        diff_layout: DiffLayout,
        theme: &Theme,
        width: usize,
    ) -> Option<Vec<Line<'static>>> {
        let obj = structured?.as_object()?;
        if obj.get("kind").and_then(Value::as_str) != Some("file_edit") {
            return None;
        }
        let path = obj.get("path").and_then(Value::as_str);
        let diff_options = DiffRenderOptions {
            layout: diff_layout,
            file_path: path,
            ..DiffRenderOptions::default()
        };
        let mut lines = Vec::new();
        if let Some(path) = path {
            let line = Line::from(vec![dim_span(single_line(path), theme)]).style(theme.dim);
            lines.extend(wrap_line(line, width));
        }
        if let Some(unified) = obj.get("unified_diff").and_then(Value::as_str)
            && !unified.is_empty()
        {
            let raw_lines: Vec<&str> = unified.lines().collect();
            let skip = if raw_lines.len() >= 2
                && raw_lines[0].starts_with("--- ")
                && raw_lines[1].starts_with("+++ ")
            {
                2
            } else {
                0
            };
            let body = raw_lines[skip..].join("\n");
            lines.extend(render_unified_diff_with_options(
                &body,
                theme,
                width,
                &diff_options,
            ));
            return (!lines.is_empty()).then_some(lines);
        }
        if let Some(hunks) = obj.get("hunks").and_then(Value::as_array) {
            let mut body = Vec::new();
            for hunk in hunks {
                let old_start = hunk.get("old_start").and_then(Value::as_u64).unwrap_or(0);
                let old_lines = hunk.get("old_lines").and_then(Value::as_u64).unwrap_or(0);
                let new_start = hunk.get("new_start").and_then(Value::as_u64).unwrap_or(0);
                let new_lines = hunk.get("new_lines").and_then(Value::as_u64).unwrap_or(0);
                body.push(format!(
                    "@@ -{old_start},{old_lines} +{new_start},{new_lines} @@"
                ));
                if let Some(hunk_lines) = hunk.get("lines").and_then(Value::as_array) {
                    for line in hunk_lines.iter().filter_map(Value::as_str) {
                        body.push(line.to_string());
                    }
                }
            }
            if !body.is_empty() {
                lines.extend(render_unified_diff_with_options(
                    &body.join("\n"),
                    theme,
                    width,
                    &diff_options,
                ));
                return (!lines.is_empty()).then_some(lines);
            }
        }
        None
    }

    fn edit_diff(
        arguments: &Value,
        structured: Option<&Value>,
        diff_layout: DiffLayout,
        theme: &Theme,
        width: usize,
    ) -> Option<Vec<Line<'static>>> {
        if let Some(lines) = Self::structured_edit_diff(structured, diff_layout, theme, width) {
            return Some(lines);
        }
        let path = string_arg(arguments, &["path"]);
        let old = string_arg(arguments, &["old_string", "old_text"])?;
        let new = string_arg(arguments, &["new_string", "new_text"])?;
        let diff_options = DiffRenderOptions {
            layout: diff_layout,
            file_path: path,
            ..DiffRenderOptions::default()
        };
        let lines = render_file_diff_with_options(
            &sanitize_text(old),
            &sanitize_text(new),
            path,
            theme,
            width,
            &diff_options,
        );
        (!lines.is_empty()).then_some(lines)
    }

    fn extract_edit_pair(
        obj: &Map<String, Value>,
        allow_path: bool,
    ) -> Option<(Option<&str>, Option<&str>)> {
        let only_known = obj.keys().all(|k| {
            matches!(
                k.as_str(),
                "old_string" | "old_text" | "new_string" | "new_text"
            ) || (allow_path && k == "path")
        });
        if !only_known
            || (obj.contains_key("old_string") && obj.contains_key("old_text"))
            || (obj.contains_key("new_string") && obj.contains_key("new_text"))
        {
            return None;
        }
        let old = optional_str_field(obj, "old_string")
            .ok()?
            .or(optional_str_field(obj, "old_text").ok()?);
        let new = optional_str_field(obj, "new_string")
            .ok()?
            .or(optional_str_field(obj, "new_text").ok()?);
        Some((old, new))
    }
}

impl ToolRenderer for EditToolRenderer {
    fn render_header(
        &self,
        _name: &str,
        arguments: &Value,
        theme: &Theme,
        width: usize,
    ) -> Vec<Line<'static>> {
        let path = string_arg(arguments, &["path"]).unwrap_or("");
        let spans = vec![
            tool_span("edit ", theme),
            base_span(single_line(path), theme),
        ];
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
            && let Some(mut diff) = Self::edit_diff(
                view.arguments,
                view.structured_output,
                view.diff_layout,
                theme,
                width,
            )
        {
            if let Some(meta) = metadata_lines(false, view.duration_ms, theme, width) {
                diff.extend(meta);
            }
            return diff;
        }
        render_generic_output(view, expanded, theme, width)
    }

    fn render_approval_args(
        &self,
        _name: &str,
        arguments: &Value,
        theme: &Theme,
        width: usize,
    ) -> Option<Vec<Line<'static>>> {
        let obj = arguments.as_object()?;
        let wrap_width = width.max(1);

        if let Some(edits_val) = obj.get("edits") {
            let only_known = obj.keys().all(|k| matches!(k.as_str(), "path" | "edits"));
            if !only_known {
                return None;
            }
            let path = optional_str_field(obj, "path").ok()?;
            let edits = edits_val.as_array()?;
            if edits.is_empty() {
                return None;
            }
            let diff_options = DiffRenderOptions {
                layout: DiffLayout::default(),
                file_path: path,
                ..DiffRenderOptions::default()
            };
            let mut out = Vec::new();
            if let Some(p) = path {
                out.extend(path_preview_lines(p, theme, wrap_width));
            }
            for (idx, edit) in edits.iter().enumerate() {
                let item = edit.as_object()?;
                let (old, new) = Self::extract_edit_pair(item, false)?;
                if old.is_none() && new.is_none() {
                    return None;
                }
                if idx > 0 {
                    out.push(Line::from(dim_span("---", theme)));
                }
                let diff = render_file_diff_with_options(
                    &sanitize_text(old.unwrap_or("")),
                    &sanitize_text(new.unwrap_or("")),
                    path,
                    theme,
                    wrap_width,
                    &diff_options,
                );
                if diff.is_empty() {
                    if let Some(old_text) = old {
                        for line in sanitize_text(old_text).lines() {
                            out.extend(wrap_line(
                                Line::from(Span::styled(format!("-{line}"), theme.tool_diff_del)),
                                wrap_width,
                            ));
                        }
                    }
                    if let Some(new_text) = new {
                        for line in sanitize_text(new_text).lines() {
                            out.extend(wrap_line(
                                Line::from(Span::styled(format!("+{line}"), theme.tool_diff_add)),
                                wrap_width,
                            ));
                        }
                    }
                } else {
                    out.extend(diff);
                }
            }
            return Some(out);
        }

        if obj.contains_key("old_string")
            || obj.contains_key("old_text")
            || obj.contains_key("new_string")
            || obj.contains_key("new_text")
        {
            let (old, new) = Self::extract_edit_pair(obj, true)?;
            let path = optional_str_field(obj, "path").ok()?;
            let diff_options = DiffRenderOptions {
                layout: DiffLayout::default(),
                file_path: path,
                ..DiffRenderOptions::default()
            };
            let mut out = Vec::new();
            if let Some(p) = path {
                out.extend(path_preview_lines(p, theme, wrap_width));
            }
            let diff = render_file_diff_with_options(
                &sanitize_text(old.unwrap_or("")),
                &sanitize_text(new.unwrap_or("")),
                path,
                theme,
                wrap_width,
                &diff_options,
            );
            out.extend(diff);
            return (!out.is_empty()).then_some(out);
        }

        None
    }
}
