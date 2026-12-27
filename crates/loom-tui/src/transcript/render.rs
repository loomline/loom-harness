//! Transcript cell and viewport rendering to ratatui lines.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use loom_protocol::TruncatedOutput;
use loom_protocol::ui_descriptors::UiRenderSlots;

use crate::markdown::{MarkdownCache, MarkdownTransformPipeline};
use crate::theme::{Theme, parse_color};
use crate::tool::{
    ToolRenderer, ToolRendererRegistry, ToolStatus, ToolView, metadata_lines, push_styled_wrapped,
};
use crate::width::{display_width, sanitize_text, truncate_to_width, wrap_line, wrap_text};

use super::descriptors::{RenderDescriptorMap, tool_render_descriptor};
use super::{AssistantPart, CellKind, NoticeLevel, RenderOptions, Transcript, TranscriptRow};

const COMPACTION_HEADER: &str = "── compaction summary ──";
const BRANCH_HEADER: &str = "── branch summary ──";
const PROGRESS_LINE_CAP: usize = 3;
const MAX_STRUCTURED_CONTENT_PREVIEW_BYTES: usize = 1024;

struct ToolFields<'a> {
    name: &'a str,
    arguments: &'a serde_json::Value,
    output: &'a str,
    progress: Option<&'a str>,
    status: ToolStatus,
    is_error: bool,
    duration_ms: Option<u64>,
    truncated: Option<&'a TruncatedOutput>,
    structured_output: Option<&'a serde_json::Value>,
}

/// Render one cell's kind into styled lines fitting `width`.
pub(crate) fn render_cell(
    kind: &mut CellKind,
    width: usize,
    theme: &Theme,
    options: RenderOptions,
    renderers: &ToolRendererRegistry,
    descriptors: &RenderDescriptorMap,
    markdown_transforms: &MarkdownTransformPipeline,
) -> Vec<Line<'static>> {
    match kind {
        CellKind::User { text, attachments } => render_user(text, attachments, width, theme),
        CellKind::Assistant { parts, markdown } => {
            render_assistant(parts, markdown, width, theme, options, markdown_transforms)
        }
        CellKind::Tool {
            name,
            arguments,
            output,
            progress,
            status,
            is_error,
            duration_ms,
            truncated,
            structured_output,
            render_text,
            ..
        } => {
            let fields = ToolFields {
                name,
                arguments,
                output,
                progress: progress.as_deref(),
                status: *status,
                is_error: *is_error,
                duration_ms: *duration_ms,
                truncated: truncated.as_ref(),
                structured_output: structured_output.as_ref(),
            };
            let renderer = renderers.resolve(name);
            let descriptor = tool_render_descriptor(name, descriptors);
            let slots = descriptor
                .and_then(|desc| desc.slots.as_ref())
                .filter(|s| !s.is_effectively_empty());
            let mut lines = if let Some(slots) = slots {
                render_tool_lines_with_slots(
                    &fields,
                    slots,
                    descriptor.and_then(|desc| desc.structured_content.as_ref()),
                    descriptor.and_then(|desc| desc.accent.as_deref()),
                    options.tools_expanded,
                    theme,
                    width,
                    renderer,
                )
            } else {
                render_tool_lines(&fields, options.tools_expanded, theme, width, renderer)
            };
            let fallback = descriptor
                .map(|desc| desc.fallback_text.as_str())
                .or(render_text.as_deref());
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
                    let extra = render_tool_descriptor_overlay(
                        &display_body,
                        title,
                        label,
                        accent,
                        width,
                        theme,
                    );
                    lines.extend(extra);
                }
                if options.tools_expanded
                    && let Some(preview) = desc_structured.and_then(format_structured_content_plain)
                    && fallback.is_some_and(|text| !text.trim().is_empty())
                {
                    let extra = render_tool_descriptor_overlay(
                        &preview,
                        None,
                        Some("detail"),
                        accent,
                        width,
                        theme,
                    );
                    lines.extend(extra);
                }
            }
            lines
        }
        CellKind::CompactionSummary { text, markdown } => render_summary(
            COMPACTION_HEADER,
            text,
            markdown,
            width,
            theme,
            markdown_transforms,
        ),
        CellKind::BranchSummary { text, markdown } => render_summary(
            BRANCH_HEADER,
            text,
            markdown,
            width,
            theme,
            markdown_transforms,
        ),
        CellKind::CustomItem {
            header, meta, text, ..
        } => render_custom_item(header, meta, text, width, theme),
        CellKind::SubsessionCard { descriptor } => render_subsession_card(descriptor, width, theme),
        CellKind::Notice { text, level } => render_notice(text, *level, width, theme),
        CellKind::Rendered {
            title,
            label,
            accent,
            text,
            structured_content,
            slots,
            ..
        } => render_descriptor_with_slots(
            text,
            title.as_deref(),
            label.as_deref(),
            accent.as_deref(),
            structured_content.as_ref(),
            slots.as_ref().filter(|s| !s.is_effectively_empty()),
            options.tools_expanded,
            width,
            theme,
        ),
        CellKind::Error { message } => render_error(message, width, theme),
    }
}

fn resolve_accent_style(accent: Option<&str>, theme: &Theme) -> Style {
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
fn format_structured_content_plain(value: &serde_json::Value) -> Option<String> {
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

fn non_blank_slot(slot: Option<&str>) -> Option<&str> {
    slot.map(str::trim).filter(|value| !value.is_empty())
}

/// Render a declarative render descriptor merging populated `slots` over the
/// title/label/fallback/structured_content defaults.
#[allow(clippy::too_many_arguments)]
fn render_descriptor_with_slots(
    fallback_text: &str,
    title: Option<&str>,
    label: Option<&str>,
    accent: Option<&str>,
    structured_content: Option<&serde_json::Value>,
    slots: Option<&UiRenderSlots>,
    expanded: bool,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let slot_header = slots.and_then(|s| non_blank_slot(s.header.as_deref()));
    let slot_summary = slots.and_then(|s| non_blank_slot(s.summary.as_deref()));
    let slot_body = slots.and_then(|s| non_blank_slot(s.body.as_deref()));
    let slot_detail = slots.and_then(|s| non_blank_slot(s.detail.as_deref()));

    let structured_preview = structured_content.and_then(format_structured_content_plain);
    let effective_title = slot_header.or(title);
    let effective_body = if let Some(body) = slot_body {
        body.to_string()
    } else if !fallback_text.trim().is_empty() {
        fallback_text.to_string()
    } else {
        structured_preview.clone().unwrap_or_default()
    };

    let accent_style = resolve_accent_style(accent, theme);
    let has_accent = accent.is_some_and(|value| !value.trim().is_empty());
    let mut out = render_descriptor_fallback("", effective_title, label, accent, width, theme);
    if let Some(summary) = slot_summary {
        let cleaned = sanitize_text(summary);
        let spans = vec![Span::styled(cleaned, theme.dim)];
        if has_accent {
            out.extend(emit_prefixed(spans, "┃ ", "┃ ", accent_style, width));
        } else {
            out.extend(wrap_line(Line::from(spans), width));
        }
    }
    if !effective_body.trim().is_empty() {
        let cleaned = sanitize_text(&effective_body);
        let spans = vec![Span::styled(cleaned, theme.assistant)];
        if has_accent {
            out.extend(emit_prefixed(spans, "┃ ", "┃ ", accent_style, width));
        } else {
            out.extend(wrap_line(Line::from(spans), width));
        }
    }
    let detail_text = if let Some(detail) = slot_detail {
        Some(detail.to_string())
    } else if expanded && (slot_body.is_some() || !fallback_text.trim().is_empty()) {
        structured_preview
    } else {
        None
    };
    if let Some(detail) = detail_text {
        let cleaned = sanitize_text(&detail);
        if !cleaned.trim().is_empty() {
            let spans = vec![Span::styled(cleaned, theme.dim)];
            if has_accent {
                out.extend(emit_prefixed(spans, "┃ ", "┃ ", accent_style, width));
            } else {
                out.extend(wrap_line(Line::from(spans), width));
            }
        }
    }
    out
}

/// Render a tool cell merging populated descriptor slots with default tool
/// chrome so omitted status marker, header, output, or duration stay intact.
#[allow(clippy::too_many_arguments)]
fn render_tool_lines_with_slots(
    fields: &ToolFields<'_>,
    slots: &UiRenderSlots,
    structured_content: Option<&serde_json::Value>,
    accent: Option<&str>,
    expanded: bool,
    theme: &Theme,
    width: usize,
    renderer: &dyn ToolRenderer,
) -> Vec<Line<'static>> {
    let (marker, marker_style) = match (fields.status, fields.is_error) {
        (ToolStatus::Running, _) => ("… ", theme.dim),
        (ToolStatus::Done, false) => ("✓ ", theme.success),
        (ToolStatus::Done, true) => ("✗ ", theme.error),
    };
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
        rendered.extend(render_progress(progress, inner, theme));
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
        return vec![Line::from(Span::styled(marker.to_string(), marker_style))];
    }
    if width.saturating_sub(2) <= 1 {
        let marker_text = truncate_to_width(marker, width).to_string();
        let mut out = vec![Line::from(Span::styled(marker_text, marker_style))];
        out.extend(rendered);
        return out;
    }
    let mut out = Vec::with_capacity(rendered.len());
    for (index, mut line) in rendered.into_iter().enumerate() {
        let prefix = if index == 0 {
            Span::styled(marker.to_string(), marker_style)
        } else {
            Span::raw("  ")
        };
        let mut spans = Vec::with_capacity(line.spans.len() + 1);
        spans.push(prefix);
        spans.extend(line.spans);
        line.spans = spans;
        out.push(line);
    }
    out
}

/// Render the plain-text fallback of a declarative render descriptor.
///
/// The TUI does not execute rich structured content; it always shows the
/// descriptor's plain-text fallback, optionally prefixed by title, label, and
/// accent styling.
fn render_descriptor_fallback(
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

fn emit_prefixed(
    spans: Vec<Span<'static>>,
    first_prefix: &str,
    cont_prefix: &str,
    prefix_style: Style,
    width: usize,
) -> Vec<Line<'static>> {
    let width = width.max(1);
    let prefix_width = display_width(first_prefix).max(display_width(cont_prefix));
    if first_prefix.is_empty() && cont_prefix.is_empty() {
        return wrap_line(Line::from(spans), width);
    }
    // When the prefixed content area is too narrow for a wrapped row, wrap the
    // prefix together with the content so no line exceeds the viewport width.
    if prefix_width >= width || width - prefix_width < 2 {
        let mut all = Vec::new();
        if !first_prefix.is_empty() {
            all.push(Span::styled(first_prefix.to_string(), prefix_style));
        }
        all.extend(spans);
        return wrap_line(Line::from(all), width);
    }
    let rows = wrap_line(Line::from(spans), width - prefix_width);
    rows.into_iter()
        .enumerate()
        .map(|(index, row)| {
            let prefix = if index == 0 {
                first_prefix
            } else {
                cont_prefix
            };
            let mut new_spans = Vec::with_capacity(row.spans.len() + 1);
            if !prefix.is_empty() {
                new_spans.push(Span::styled(prefix.to_string(), prefix_style));
            }
            new_spans.extend(row.spans);
            let mut line = Line::from(new_spans);
            line.style = row.style;
            line.alignment = row.alignment;
            line
        })
        .collect()
}

fn render_user(
    text: &str,
    attachments: &[String],
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let cleaned = sanitize_text(text);
    let has_text = !cleaned.trim().is_empty();
    let mut out = Vec::new();
    if has_text {
        out.extend(emit_prefixed(
            vec![Span::styled(cleaned, theme.user)],
            "› ",
            "  ",
            theme.user,
            width,
        ));
    }
    let mut pending_marker = !has_text;
    for attachment in attachments {
        let cleaned = sanitize_text(attachment);
        if cleaned.trim().is_empty() {
            continue;
        }
        let first = if pending_marker { "› " } else { "  " };
        let prefix_style = if pending_marker {
            theme.user
        } else {
            theme.dim
        };
        pending_marker = false;
        out.extend(emit_prefixed(
            vec![Span::styled(cleaned, theme.dim)],
            first,
            "  ",
            prefix_style,
            width,
        ));
    }
    out
}

fn render_assistant(
    parts: &[AssistantPart],
    markdown: &mut MarkdownCache,
    width: usize,
    theme: &Theme,
    options: RenderOptions,
    markdown_transforms: &MarkdownTransformPipeline,
) -> Vec<Line<'static>> {
    let mut chunks: Vec<Vec<Line<'static>>> = Vec::new();
    for part in parts {
        let lines = match part {
            AssistantPart::Text(text) => {
                if text.trim().is_empty() {
                    Vec::new()
                } else {
                    let transformed = markdown_transforms.apply(text);
                    markdown.render(&transformed, width, theme)
                }
            }
            AssistantPart::Thinking(thinking) => {
                if !options.thinking_visible {
                    Vec::new()
                } else {
                    let cleaned = sanitize_text(thinking);
                    if cleaned.trim().is_empty() {
                        Vec::new()
                    } else {
                        emit_prefixed(
                            vec![Span::styled(cleaned, theme.thinking)],
                            "▸ ",
                            "  ",
                            theme.thinking,
                            width,
                        )
                    }
                }
            }
        };
        if !lines.is_empty() {
            chunks.push(lines);
        }
    }
    let mut out = Vec::new();
    for (index, chunk) in chunks.into_iter().enumerate() {
        if index > 0 {
            out.push(Line::default());
        }
        out.extend(chunk);
    }
    out
}

fn render_tool_lines(
    fields: &ToolFields<'_>,
    expanded: bool,
    theme: &Theme,
    width: usize,
    renderer: &dyn ToolRenderer,
) -> Vec<Line<'static>> {
    let (marker, marker_style) = match (fields.status, fields.is_error) {
        (ToolStatus::Running, _) => ("… ", theme.dim),
        (ToolStatus::Done, false) => ("✓ ", theme.success),
        (ToolStatus::Done, true) => ("✗ ", theme.error),
    };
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
    };
    let inner = width.saturating_sub(2);
    // With fewer than two content columns a prefix plus wrapped content cannot
    // fit reliably, so emit the marker on its own line and render at full width.
    if inner <= 1 {
        let marker_text = truncate_to_width(marker, width).to_string();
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
            out.extend(render_progress(progress, width, theme));
        }
        return out;
    }
    let mut rendered = render_tool_body(renderer, &view, fields.truncated, expanded, theme, inner);
    if let Some(progress) = fields.progress {
        rendered.extend(render_progress(progress, inner, theme));
    }
    if rendered.is_empty() {
        return vec![Line::from(Span::styled(marker.to_string(), marker_style))];
    }
    let mut out = Vec::with_capacity(rendered.len());
    for (index, mut line) in rendered.into_iter().enumerate() {
        let prefix = if index == 0 {
            Span::styled(marker.to_string(), marker_style)
        } else {
            Span::raw("  ")
        };
        let mut spans = Vec::with_capacity(line.spans.len() + 1);
        spans.push(prefix);
        spans.extend(line.spans);
        line.spans = spans;
        out.push(line);
    }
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

/// Render the latest tool progress as a dim, wrapped line bounded to a few rows.
fn render_progress(progress: &str, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let cleaned = sanitize_text(progress);
    let body = cleaned.trim_end_matches('\n');
    if body.trim().is_empty() {
        return Vec::new();
    }
    let text = format!("progress: {body}");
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

fn render_summary(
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

fn render_custom_item(
    header: &str,
    meta: &[String],
    text: &str,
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
    if !body.trim().is_empty() {
        out.extend(wrap_line(Line::from(Span::styled(body, theme.base)), width));
    }
    out
}

fn render_subsession_card(
    descriptor: &loom_app_client::SubsessionDescriptor,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let width = width.max(1);
    let accent = crate::view::subsessions::map_semantic_color(descriptor.color.as_deref(), theme);
    let label = if descriptor.label.trim().is_empty() {
        descriptor.child_session_id.as_str()
    } else {
        descriptor.label.as_str()
    };
    let state_text = crate::view::subsessions::format_subsession_state(
        descriptor.state,
        descriptor.pause_reason.as_deref(),
    );
    let phase_text = crate::view::subsessions::format_subsession_phase(descriptor.phase);
    let mut header_spans = vec![
        Span::styled("┃ ".to_string(), accent),
        Span::styled(sanitize_text(label).replace('\n', " "), accent),
        Span::styled(" · ".to_string(), theme.dim),
        Span::styled(
            state_text,
            crate::view::subsessions::state_style(descriptor.state, theme),
        ),
        Span::styled(format!(" [{phase_text}]"), theme.dim),
    ];
    if let Some(model) = descriptor.model.as_deref().filter(|m| !m.trim().is_empty()) {
        header_spans.push(Span::styled(
            format!(" · {}", sanitize_text(model).replace('\n', " ")),
            theme.footer,
        ));
    }
    if let Some(ms) = descriptor.duration_ms {
        header_spans.push(Span::styled(
            format!(" · {}", crate::view::subsessions::format_duration_ms(ms)),
            theme.dim,
        ));
    }
    if descriptor.pending_approvals > 0 {
        let badge = if descriptor.pending_approvals == 1 {
            " · ! 1 approval needed".to_string()
        } else {
            format!(" · ! {} approvals needed", descriptor.pending_approvals)
        };
        header_spans.push(Span::styled(badge, theme.warning));
    }
    let mut out = wrap_line(Line::from(header_spans), width);
    let desc = sanitize_text(&descriptor.description).replace('\n', " ");
    if !desc.trim().is_empty() {
        out.extend(emit_prefixed(
            vec![Span::styled(desc.trim().to_string(), theme.dim)],
            "┃ ",
            "┃ ",
            accent,
            width,
        ));
    }
    out
}

fn render_notice(
    text: &str,
    level: NoticeLevel,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let cleaned = sanitize_text(text);
    if cleaned.trim().is_empty() {
        return Vec::new();
    }
    let style = match level {
        NoticeLevel::Dim => theme.dim,
        NoticeLevel::Warning => theme.warning,
        NoticeLevel::Success => theme.success,
        NoticeLevel::Error => theme.error,
    };
    wrap_line(Line::from(Span::styled(cleaned, style)).style(style), width)
}

fn render_error(message: &str, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let cleaned = sanitize_text(message);
    emit_prefixed(
        vec![Span::styled(cleaned, theme.error)],
        "error: ",
        "       ",
        theme.error,
        width,
    )
}

impl Transcript {
    /// Render the visible viewport rows with cell identity and finalization metadata.
    ///
    /// Each cell's cached lines are ensured for `(width, theme, options)`;
    /// non-empty cells are separated by one blank separator row. Exactly the
    /// viewport rows are returned (fewer when the document is shorter); the
    /// caller pads. Following the tail shows the last `height` rows, otherwise
    /// the stored top offset is clamped to the document bounds. Separator rows
    /// are finalized only when both neighboring cells are finalized.
    pub fn render_rows(
        &mut self,
        width: usize,
        height: usize,
        theme: &Theme,
        options: RenderOptions,
    ) -> Vec<TranscriptRow> {
        let width = width.max(1);
        let renderers = &self.tool_renderers;
        let descriptors = &self.render_descriptors;
        let markdown_transforms = &self.markdown_transforms;
        for cell in &mut self.cells {
            cell.ensure_lines(
                width,
                theme,
                options,
                renderers,
                descriptors,
                markdown_transforms,
            );
        }

        let mut total = 0usize;
        let mut nonempty_cells = 0usize;
        let mut target_row: Option<usize> = None;
        for cell in &self.cells {
            let len = cell.cached_lines().len();
            if len == 0 {
                continue;
            }
            if nonempty_cells > 0 {
                total += 1;
            }
            let cell_start = total;
            total += len;
            if let Some(target) = self.pending_scroll.as_ref()
                && cell.id() == target.cell_id
            {
                let row = cell_start + target.resolve_line(cell.cached_lines());
                target_row = Some(if target.before {
                    row.saturating_sub(1)
                } else {
                    row
                });
            }
            nonempty_cells += 1;
        }

        if let Some(target) = self.pending_scroll.take()
            && let Some(row) = target_row
        {
            self.follow = false;
            let height = height.max(1);
            let max_top = total.saturating_sub(height);
            let desired = if target.center {
                row.saturating_sub(height.saturating_sub(1) / 2)
            } else {
                row
            };
            self.top = desired.min(max_top);
        }
        let max_top = total.saturating_sub(height);
        let start = if self.follow {
            max_top
        } else {
            self.top.min(max_top)
        };
        self.top = start;
        if self.follow {
            self.unseen_output = false;
        }
        let end = start.saturating_add(height).min(total);
        self.viewport = super::Viewport {
            width,
            height,
            total,
        };

        let mut out = Vec::new();
        self.top_anchor = None;
        if end <= start {
            return out;
        }
        let mut cursor = 0usize;
        let mut first = true;
        let mut previous_finalized = false;
        for cell in &self.cells {
            let lines = cell.cached_lines();
            if lines.is_empty() {
                continue;
            }
            let finalized = cell.is_finalized();
            let cell_id = cell.id();
            if !first {
                if cursor >= start && cursor < end {
                    out.push(TranscriptRow {
                        line: Line::default(),
                        cell_id: None,
                        line_index: None,
                        document_row: cursor,
                        finalized: previous_finalized && finalized,
                    });
                }
                cursor += 1;
            }
            first = false;
            let cell_start = cursor;
            let cell_end = cell_start + lines.len();
            let from = start.max(cell_start);
            let to = end.min(cell_end);
            if from < to {
                for (index, line) in lines
                    .iter()
                    .enumerate()
                    .take(to - cell_start)
                    .skip(from - cell_start)
                {
                    out.push(TranscriptRow {
                        line: line.clone(),
                        cell_id: Some(cell_id),
                        line_index: Some(index),
                        document_row: cell_start + index,
                        finalized,
                    });
                }
            }
            cursor = cell_end;
            previous_finalized = finalized;
        }
        self.top_anchor = out.first().and_then(|first| match first.cell_id {
            Some(id) => Some((id, first.line_index.unwrap_or(0), false)),
            None => out.iter().find_map(|row| {
                row.cell_id
                    .map(|id| (id, row.line_index.unwrap_or(0), true))
            }),
        });
        out
    }

    /// Render the visible viewport of the transcript.
    ///
    /// Each cell's cached lines are ensured for `(width, theme, options)`;
    /// non-empty cells are separated by one blank line. Exactly the viewport
    /// rows are returned (fewer when the document is shorter); the caller pads.
    /// Following the tail shows the last `height` rows, otherwise the stored top
    /// offset is clamped to the document bounds.
    pub fn render_visible(
        &mut self,
        width: usize,
        height: usize,
        theme: &Theme,
        options: RenderOptions,
    ) -> Vec<Line<'static>> {
        self.render_rows(width, height, theme, options)
            .into_iter()
            .map(|row| row.line)
            .collect()
    }
}
