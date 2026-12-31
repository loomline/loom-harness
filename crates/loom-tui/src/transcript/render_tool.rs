//! Tool-cell and descriptor-fallback rendering helpers.

use std::time::Instant;

use loom_app_client::ErrorKind;
use loom_protocol::TruncatedOutput;
use loom_protocol::ui_descriptors::UiRenderSlots;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::diff::DiffLayout;
use crate::theme::{Theme, parse_color};
use crate::tool::{
    ToolRenderer, ToolRendererRegistry, ToolStatus, ToolView, metadata_lines, push_styled_wrapped,
};
use crate::width::{sanitize_text, truncate_to_width, wrap_line};

use super::activity_group::{append_running_elapsed, running_tool_marker};
use super::cell::ToolCellData;
use super::descriptors::{RenderDescriptorMap, tool_render_descriptor};
use super::render::emit_prefixed;
use super::render_items::render_progress;

const MAX_STRUCTURED_CONTENT_PREVIEW_BYTES: usize = 1024;
/// Default number of blank rows reserved beneath the caption for each inline
/// tool-result image when decoded height is not yet known.
pub const DEFAULT_INLINE_IMAGE_PLACEHOLDER_ROWS: usize = 4;

/// Reserve exact placeholder rows for tool-result images when inline images are
/// enabled, or emit compact `[image: name]` fallback labels when disabled.
pub fn render_image_placeholder_rows(
    images: &[super::media::ToolImageRef],
    cols: usize,
    show_inline_images: bool,
) -> Vec<Line<'static>> {
    if images.is_empty() {
        return Vec::new();
    }
    let width = cols.max(1);
    let dim = Style::default().add_modifier(Modifier::DIM);
    let mut lines = Vec::new();
    for img in images {
        let label = match img.name.as_deref() {
            Some(name) if !name.trim().is_empty() => {
                let cleaned = sanitize_text(name).replace('\n', " ");
                format!("[image: {cleaned}]")
            }
            _ => "[image]".to_string(),
        };
        let caption = truncate_to_width(&label, width).to_owned();
        lines.push(Line::from(Span::styled(caption, dim)));
        if show_inline_images {
            let spacer = if cols == 0 {
                String::new()
            } else {
                " ".repeat(width)
            };
            for _ in 0..DEFAULT_INLINE_IMAGE_PLACEHOLDER_ROWS {
                lines.push(Line::from(Span::raw(spacer.clone())));
            }
        }
    }
    lines
}

pub(super) struct ToolFields<'a> {
    pub(super) name: &'a str,
    pub(super) arguments: &'a serde_json::Value,
    pub(super) output: &'a str,
    pub(super) progress: Option<&'a str>,
    pub(super) status: ToolStatus,
    pub(super) is_error: bool,
    pub(super) error_kind: Option<ErrorKind>,
    pub(super) duration_ms: Option<u64>,
    pub(super) started_at: Option<Instant>,
    pub(super) truncated: Option<&'a TruncatedOutput>,
    pub(super) structured_output: Option<&'a serde_json::Value>,
    pub(super) diff_layout: DiffLayout,
}

/// Shared rendering context for tool cells and activity-group tool entries.
pub(super) struct ToolRenderContext<'a> {
    pub(super) expanded: bool,
    pub(super) spinner_tick: u64,
    pub(super) theme: &'a Theme,
    pub(super) width: usize,
    pub(super) renderers: &'a ToolRendererRegistry,
    pub(super) descriptors: &'a RenderDescriptorMap,
}

/// Shared tool rendering helper used by both standalone tool cells and
/// expanded activity-group entries.
pub(super) fn render_tool_cell_lines(
    tool: &ToolCellData,
    diff_layout: DiffLayout,
    ctx: &ToolRenderContext<'_>,
) -> Vec<Line<'static>> {
    let fields = ToolFields {
        name: &tool.name,
        arguments: &tool.arguments,
        output: &tool.output,
        progress: tool.progress.as_deref(),
        status: tool.status,
        is_error: tool.is_error,
        error_kind: tool.error_kind,
        duration_ms: tool.duration_ms,
        started_at: tool.started_at,
        truncated: tool.truncated.as_ref(),
        structured_output: tool.structured_output.as_ref(),
        diff_layout,
    };
    render_tool_fields(&fields, tool.render_text.as_deref(), ctx)
}

pub(super) fn render_tool_fields(
    fields: &ToolFields<'_>,
    render_text: Option<&str>,
    ctx: &ToolRenderContext<'_>,
) -> Vec<Line<'static>> {
    let ToolRenderContext {
        expanded,
        spinner_tick,
        theme,
        width,
        renderers,
        descriptors,
    } = *ctx;
    let renderer = renderers.resolve(fields.name);
    let descriptor = tool_render_descriptor(fields.name, descriptors);
    let slots = descriptor
        .and_then(|desc| desc.slots.as_ref())
        .filter(|s| !s.is_effectively_empty());
    let mut lines = if let Some(slots) = slots {
        render_tool_lines_with_slots(
            fields,
            SlotToolArgs {
                slots,
                structured_content: descriptor.and_then(|desc| desc.structured_content.as_ref()),
                accent: descriptor.and_then(|desc| desc.accent.as_deref()),
            },
            ctx,
            renderer,
        )
    } else {
        render_tool_lines(fields, expanded, spinner_tick, theme, width, renderer)
    };
    let fallback = descriptor
        .map(|desc| desc.fallback_text.as_str())
        .or(render_text);
    let title = descriptor.and_then(|desc| desc.title.as_deref());
    let label = descriptor.and_then(|desc| desc.label.as_deref());
    let accent = descriptor.and_then(|desc| desc.accent.as_deref());
    let desc_structured = descriptor.and_then(|desc| desc.structured_content.as_ref());
    if slots.is_none() {
        if let Some(text) = fallback {
            let display_body = if text.trim().is_empty() {
                desc_structured
                    .and_then(format_structured_content_plain)
                    .unwrap_or_default()
            } else {
                text.to_string()
            };
            lines.extend(render_tool_descriptor_overlay(
                &display_body,
                title,
                label,
                accent,
                width,
                theme,
            ));
        }
        if expanded
            && let Some(preview) = desc_structured.and_then(format_structured_content_plain)
            && fallback.is_some_and(|text| !text.trim().is_empty())
        {
            lines.extend(render_tool_descriptor_overlay(
                &preview,
                None,
                Some("detail"),
                accent,
                width,
                theme,
            ));
        }
    }
    super::error_card::append_tool_error_tag(
        &mut lines,
        fields.is_error,
        fields.error_kind,
        theme,
        width,
    );
    lines
}

pub(super) fn resolve_accent_style(accent: Option<&str>, theme: &Theme) -> Style {
    let Some(token) = accent.map(str::trim).filter(|value| !value.is_empty()) else {
        return theme.accent;
    };
    if let Some(color) = parse_color(token) {
        return Style::default().fg(color).add_modifier(Modifier::BOLD);
    }
    crate::view::subsessions::map_semantic_color(Some(token), theme)
}

/// Format structured JSON content as a safe, bounded, sanitized plain-text
/// representation for clients that do not execute rich structured widgets.
pub(super) fn format_structured_content_plain(value: &serde_json::Value) -> Option<String> {
    if value.is_null() {
        return None;
    }
    let raw = serde_json::to_string_pretty(value)
        .or_else(|_| serde_json::to_string(value))
        .ok()?;
    let sanitized = sanitize_text(&raw);
    if sanitized.trim().is_empty() {
        return None;
    }
    if sanitized.len() <= MAX_STRUCTURED_CONTENT_PREVIEW_BYTES {
        return Some(sanitized);
    }
    let mut end = MAX_STRUCTURED_CONTENT_PREVIEW_BYTES;
    while end > 0 && !sanitized.is_char_boundary(end) {
        end -= 1;
    }
    Some(format!("{}…", &sanitized[..end]))
}

pub(super) fn non_blank_slot(slot: Option<&str>) -> Option<&str> {
    slot.map(str::trim).filter(|value| !value.is_empty())
}

struct SlotToolArgs<'a> {
    slots: &'a UiRenderSlots,
    structured_content: Option<&'a serde_json::Value>,
    accent: Option<&'a str>,
}

/// Render a tool cell merging populated descriptor slots with default tool
/// chrome so omitted status marker, header, output, or duration stay intact.
fn render_tool_lines_with_slots(
    fields: &ToolFields<'_>,
    slot_args: SlotToolArgs<'_>,
    ctx: &ToolRenderContext<'_>,
    renderer: &dyn ToolRenderer,
) -> Vec<Line<'static>> {
    let SlotToolArgs {
        slots,
        structured_content,
        accent,
    } = slot_args;
    let ToolRenderContext {
        expanded,
        spinner_tick,
        theme,
        width,
        ..
    } = *ctx;
    let (marker, marker_style) = running_tool_marker(
        fields.status == ToolStatus::Running,
        fields.is_error,
        spinner_tick,
        theme,
    );
    let output = if fields.output.is_empty() && fields.status == ToolStatus::Running {
        None
    } else {
        Some(fields.output)
    };
    let view = ToolView {
        name: fields.name,
        arguments: fields.arguments,
        status: fields.status,
        output,
        is_error: fields.is_error,
        duration_ms: fields.duration_ms,
        truncated: fields.truncated.is_some(),
        structured_output: fields.structured_output,
        diff_layout: fields.diff_layout,
    };
    let inner = width.saturating_sub(2).max(1);
    let accent_style = resolve_accent_style(accent, theme);
    let has_accent = accent.is_some_and(|value| !value.trim().is_empty());

    let mut rendered = Vec::new();
    if let Some(header) = non_blank_slot(slots.header.as_deref()) {
        let style = if has_accent { accent_style } else { theme.tool };
        rendered.extend(wrap_line(
            Line::from(Span::styled(sanitize_text(header), style)),
            inner,
        ));
    } else {
        rendered.extend(renderer.render_header(fields.name, fields.arguments, theme, inner));
    }

    if let Some(summary) = non_blank_slot(slots.summary.as_deref()) {
        rendered.extend(wrap_line(
            Line::from(Span::styled(sanitize_text(summary), theme.dim)),
            inner,
        ));
    }

    if let Some(body) = non_blank_slot(slots.body.as_deref()) {
        let body_style = if fields.is_error {
            theme.error
        } else {
            theme.assistant
        };
        rendered.extend(wrap_line(
            Line::from(Span::styled(sanitize_text(body), body_style)),
            inner,
        ));
        if let Some(meta) = metadata_lines(fields.is_error, fields.duration_ms, theme, inner) {
            rendered.extend(meta);
        }
    } else if view.output.is_some() {
        rendered.extend(renderer.render_output(&view, expanded, theme, inner));
    }

    if let Some(info) = fields.truncated {
        push_styled_wrapped(&mut rendered, &truncation_notice(info), theme.dim, inner);
    }

    if let Some(progress) = fields.progress {
        rendered.extend(render_progress(
            renderer,
            fields.name,
            progress,
            inner,
            theme,
        ));
    }

    if expanded {
        if let Some(detail) = non_blank_slot(slots.detail.as_deref()) {
            rendered.extend(wrap_line(
                Line::from(Span::styled(sanitize_text(detail), theme.dim)),
                inner,
            ));
        } else if let Some(preview) = structured_content.and_then(format_structured_content_plain) {
            rendered.extend(wrap_line(
                Line::from(Span::styled(preview, theme.dim)),
                inner,
            ));
        }
    }

    if rendered.is_empty() {
        let mut out = vec![Line::from(Span::styled(marker, marker_style))];
        append_running_elapsed(&mut out, fields.started_at, fields.status, theme);
        return out;
    }
    if width.saturating_sub(2) <= 1 {
        let marker_text = truncate_to_width(&marker, width).to_string();
        let mut out = vec![Line::from(Span::styled(marker_text, marker_style))];
        out.extend(rendered);
        append_running_elapsed(&mut out, fields.started_at, fields.status, theme);
        return out;
    }
    let mut out = Vec::with_capacity(rendered.len());
    for (index, mut line) in rendered.into_iter().enumerate() {
        let prefix = if index == 0 {
            Span::styled(marker.clone(), marker_style)
        } else {
            Span::raw("  ")
        };
        let mut spans = Vec::with_capacity(line.spans.len() + 1);
        spans.push(prefix);
        spans.extend(line.spans);
        line.spans = spans;
        out.push(line);
    }
    append_running_elapsed(&mut out, fields.started_at, fields.status, theme);
    out
}

/// Render the plain-text fallback of a declarative render descriptor.
pub(super) fn render_descriptor_fallback(
    text: &str,
    title: Option<&str>,
    label: Option<&str>,
    accent: Option<&str>,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    let accent_style = resolve_accent_style(accent, theme);
    let has_accent = accent.is_some_and(|value| !value.trim().is_empty());
    let mut header = Vec::new();
    if let Some(title) = title {
        let cleaned = sanitize_text(title);
        let cleaned = cleaned.trim();
        if !cleaned.is_empty() {
            header.push(Span::styled(cleaned.to_string(), accent_style));
        }
    }
    if let Some(label) = label {
        let cleaned = sanitize_text(label);
        let cleaned = cleaned.trim();
        if !cleaned.is_empty() {
            if !header.is_empty() {
                header.push(Span::styled(" · ", theme.dim));
            }
            header.push(Span::styled(cleaned.to_string(), theme.dim));
        }
    }
    if !header.is_empty() {
        if has_accent {
            out.extend(emit_prefixed(header, "┃ ", "┃ ", accent_style, width));
        } else {
            out.extend(wrap_line(Line::from(header), width));
        }
    }
    let cleaned = sanitize_text(text);
    if !cleaned.trim().is_empty() {
        if has_accent {
            out.extend(emit_prefixed(
                vec![Span::styled(cleaned, theme.assistant)],
                "┃ ",
                "┃ ",
                accent_style,
                width,
            ));
        } else {
            out.extend(wrap_line(
                Line::from(Span::styled(cleaned, theme.assistant)),
                width,
            ));
        }
    }
    out
}

/// Render a tool render descriptor beneath default tool chrome so status
/// markers, duration, args, expanded output, and progress remain intact.
fn render_tool_descriptor_overlay(
    text: &str,
    title: Option<&str>,
    label: Option<&str>,
    accent: Option<&str>,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let inner = width.saturating_sub(2);
    let body = render_descriptor_fallback(text, title, label, accent, inner.max(1), theme);
    if body.is_empty() {
        return body;
    }
    if inner <= 1 {
        return body;
    }
    body.into_iter()
        .map(|mut line| {
            let mut spans = Vec::with_capacity(line.spans.len() + 1);
            spans.push(Span::raw("  "));
            spans.extend(line.spans);
            line.spans = spans;
            line
        })
        .collect()
}

fn render_tool_lines(
    fields: &ToolFields<'_>,
    expanded: bool,
    spinner_tick: u64,
    theme: &Theme,
    width: usize,
    renderer: &dyn ToolRenderer,
) -> Vec<Line<'static>> {
    let (marker, marker_style) = running_tool_marker(
        fields.status == ToolStatus::Running,
        fields.is_error,
        spinner_tick,
        theme,
    );
    let output = if fields.output.is_empty() && fields.status == ToolStatus::Running {
        None
    } else {
        Some(fields.output)
    };
    let view = ToolView {
        name: fields.name,
        arguments: fields.arguments,
        status: fields.status,
        output,
        is_error: fields.is_error,
        duration_ms: fields.duration_ms,
        truncated: fields.truncated.is_some(),
        structured_output: fields.structured_output,
        diff_layout: fields.diff_layout,
    };
    let inner = width.saturating_sub(2);
    // With fewer than two content columns a prefix plus wrapped content cannot
    // fit reliably, so emit the marker on its own line and render at full width.
    if inner <= 1 {
        let marker_text = truncate_to_width(&marker, width).to_string();
        let mut out = vec![Line::from(Span::styled(marker_text, marker_style))];
        out.extend(render_tool_body(
            renderer,
            &view,
            fields.truncated,
            expanded,
            theme,
            width,
        ));
        if let Some(progress) = fields.progress {
            out.extend(render_progress(
                renderer,
                fields.name,
                progress,
                width,
                theme,
            ));
        }
        append_running_elapsed(&mut out, fields.started_at, fields.status, theme);
        return out;
    }
    let mut rendered = render_tool_body(renderer, &view, fields.truncated, expanded, theme, inner);
    if let Some(progress) = fields.progress {
        rendered.extend(render_progress(
            renderer,
            fields.name,
            progress,
            inner,
            theme,
        ));
    }
    if rendered.is_empty() {
        let mut out = vec![Line::from(Span::styled(marker, marker_style))];
        append_running_elapsed(&mut out, fields.started_at, fields.status, theme);
        return out;
    }
    let mut out = Vec::with_capacity(rendered.len());
    for (index, mut line) in rendered.into_iter().enumerate() {
        let prefix = if index == 0 {
            Span::styled(marker.clone(), marker_style)
        } else {
            Span::raw("  ")
        };
        let mut spans = Vec::with_capacity(line.spans.len() + 1);
        spans.push(prefix);
        spans.extend(line.spans);
        line.spans = spans;
        out.push(line);
    }
    append_running_elapsed(&mut out, fields.started_at, fields.status, theme);
    out
}

fn truncation_notice(info: &TruncatedOutput) -> String {
    if info.artifact_ref.id.is_empty() {
        format!("… output truncated ({} bytes)", info.total_bytes)
    } else {
        format!(
            "… output truncated ({} bytes; Alt+I to inspect)",
            info.total_bytes
        )
    }
}

fn render_tool_body(
    renderer: &dyn ToolRenderer,
    view: &ToolView<'_>,
    truncated: Option<&TruncatedOutput>,
    expanded: bool,
    theme: &Theme,
    width: usize,
) -> Vec<Line<'static>> {
    let mut lines = renderer.render_header(view.name, view.arguments, theme, width);
    if view.output.is_some() {
        lines.extend(renderer.render_output(view, expanded, theme, width));
    }
    if let Some(info) = truncated {
        push_styled_wrapped(&mut lines, &truncation_notice(info), theme.dim, width);
    }
    lines
}
