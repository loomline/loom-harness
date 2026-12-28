//! Helpers for rendering tool progress lines, summary cells, and custom items.

use ratatui::text::{Line, Span};

use crate::markdown::{MarkdownCache, MarkdownTransformPipeline};
use crate::theme::Theme;
use crate::tool::ToolRenderer;
use crate::width::{sanitize_text, truncate_to_width, wrap_line, wrap_text};

const PROGRESS_LINE_CAP: usize = 3;

/// Render the latest tool progress as a dim, wrapped line bounded to a few rows.
pub(super) fn render_progress(
    renderer: &dyn ToolRenderer,
    tool_name: &str,
    progress: &str,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let text = if let Some(formatted) = renderer.format_progress(tool_name, progress) {
        let cleaned = sanitize_text(&formatted);
        let body = cleaned.trim();
        if body.is_empty() {
            return Vec::new();
        }
        body.to_string()
    } else {
        let cleaned = sanitize_text(progress);
        let body = cleaned.trim_end_matches('\n');
        if body.trim().is_empty() {
            return Vec::new();
        }
        format!("progress: {body}")
    };
    let width = width.max(1);
    let mut rows = wrap_text(&text, width);
    if rows.len() > PROGRESS_LINE_CAP {
        rows.truncate(PROGRESS_LINE_CAP);
        if let Some(last) = rows.last_mut() {
            *last = format!("{}…", truncate_to_width(last, width - 1));
        }
    }
    rows.into_iter()
        .map(|row| Line::from(Span::styled(row, theme.dim)).style(theme.dim))
        .collect()
}

pub(super) fn render_summary(
    header: &str,
    text: &str,
    markdown: &mut MarkdownCache,
    width: usize,
    theme: &Theme,
    markdown_transforms: &MarkdownTransformPipeline,
) -> Vec<Line<'static>> {
    let header_line = Line::from(Span::styled(header.to_string(), theme.dim)).style(theme.dim);
    let mut out = wrap_line(header_line, width);
    if !text.trim().is_empty() {
        let transformed = markdown_transforms.apply(text);
        let summary = markdown.render(&transformed, width, theme);
        if !summary.is_empty() {
            out.extend(summary);
        }
    }
    out
}

pub(super) fn render_custom_item(
    header: &str,
    meta: &[String],
    text: &str,
    expanded: bool,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let width = width.max(1);
    let header = sanitize_text(header).replace('\n', " ");
    let header = format!("── {} ──", header.trim());
    let mut out = wrap_line(
        Line::from(Span::styled(header, theme.dim)).style(theme.dim),
        width,
    );
    for line in meta {
        let cleaned = sanitize_text(line).replace('\n', " ");
        let cleaned = cleaned.trim();
        if cleaned.is_empty() {
            continue;
        }
        out.extend(wrap_line(
            Line::from(Span::styled(cleaned.to_string(), theme.dim)).style(theme.dim),
            width,
        ));
    }
    let body = sanitize_text(text);
    if !expanded {
        let raw_lines: Vec<&str> = body.trim_end_matches('\n').lines().collect();
        if raw_lines.len() > 1 {
            let preview = raw_lines
                .iter()
                .find(|line| !line.trim().is_empty())
                .copied()
                .unwrap_or(raw_lines[0])
                .trim_end();
            let suffix = " … (click or Ctrl+O to expand)";
            let suffix_w = crate::width::display_width(suffix);
            if width > suffix_w + 4 {
                let trimmed_preview = truncate_to_width(preview, width - suffix_w).to_string();
                out.push(Line::from(vec![
                    Span::styled(trimmed_preview, theme.base),
                    Span::styled(suffix.to_string(), theme.dim),
                ]));
            } else {
                out.extend(wrap_line(
                    Line::from(vec![
                        Span::styled(preview.to_string(), theme.base),
                        Span::styled(suffix.to_string(), theme.dim),
                    ]),
                    width,
                ));
            }
            return out;
        }
    }
    if !body.trim().is_empty() {
        out.extend(wrap_line(Line::from(Span::styled(body, theme.base)), width));
    }
    out
}
