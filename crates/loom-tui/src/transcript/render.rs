//! Transcript cell rendering to ratatui lines.

use ratatui::style::Style;
use ratatui::text::{Line, Span};

use loom_protocol::ui_descriptors::UiRenderSlots;

use crate::markdown::{MarkdownCache, MarkdownTransformPipeline};
use crate::theme::Theme;
use crate::tool::ToolRendererRegistry;
use crate::width::{display_width, sanitize_text, wrap_line};

use super::activity_group::{ActivityGroupRender, render_activity_group, render_collapsed_summary};
use super::descriptors::RenderDescriptorMap;
use super::error_card::ErrorCard;
use super::render_items::{render_custom_item, render_summary};
use super::render_tool::{
    ToolFields, ToolRenderContext, format_structured_content_plain, non_blank_slot,
    render_descriptor_fallback, render_tool_fields, resolve_accent_style,
};
use super::{AssistantPart, CellKind, NoticeLevel, RenderOptions};

const COMPACTION_HEADER: &str = "── compaction summary ──";
const BRANCH_HEADER: &str = "── branch summary ──";

/// Shared context passed when rendering a transcript cell.
pub(crate) struct CellRenderContext<'a> {
    pub(crate) theme: &'a Theme,
    pub(crate) options: RenderOptions,
    pub(crate) spinner_tick: u64,
    pub(crate) renderers: &'a ToolRendererRegistry,
    pub(crate) descriptors: &'a RenderDescriptorMap,
    pub(crate) markdown_transforms: &'a MarkdownTransformPipeline,
}

/// Render one cell's kind into styled lines fitting `width`.
pub(crate) fn render_cell(
    kind: &mut CellKind,
    finalized: bool,
    width: usize,
    ctx: &CellRenderContext<'_>,
) -> Vec<Line<'static>> {
    let CellRenderContext {
        theme,
        options,
        spinner_tick,
        renderers,
        descriptors,
        markdown_transforms,
    } = *ctx;
    match kind {
        CellKind::User { text, attachments } => render_user(text, attachments, width, theme),
        CellKind::Assistant {
            parts,
            markdown_slots,
        } => render_assistant(
            parts,
            finalized,
            markdown_slots,
            width,
            theme,
            options,
            markdown_transforms,
        ),
        CellKind::Tool {
            name,
            arguments,
            output,
            progress,
            status,
            is_error,
            error_kind,
            duration_ms,
            started_at,
            truncated,
            structured_output,
            render_text,
            ..
        } => render_tool_fields(
            &ToolFields {
                name,
                arguments,
                output,
                progress: progress.as_deref(),
                status: *status,
                is_error: *is_error,
                error_kind: *error_kind,
                duration_ms: *duration_ms,
                started_at: *started_at,
                truncated: truncated.as_ref(),
                structured_output: structured_output.as_ref(),
                diff_layout: options.diff_layout,
            },
            render_text.as_deref(),
            &ToolRenderContext {
                expanded: options.tools_expanded,
                spinner_tick,
                theme,
                width,
                renderers,
                descriptors,
            },
        )
        .into_iter()
        .flat_map(|line| wrap_if_overflow(line, width))
        .collect(),
        CellKind::ActivityGroup {
            active_label,
            done_label,
            entries,
            started_at,
            ..
        } => render_activity_group(ActivityGroupRender {
            active_label,
            done_label,
            entries,
            started_at: *started_at,
            expanded: options.tools_expanded,
            diff_layout: options.diff_layout,
            spinner_tick,
            theme,
            width,
            renderers,
            descriptors,
        }),
        CellKind::CompactionSummary {
            header,
            text,
            markdown,
        } => {
            let header = header.as_deref().unwrap_or(COMPACTION_HEADER);
            if !options.tools_expanded && !text.trim().is_empty() {
                render_collapsed_summary(header, width, theme)
            } else {
                render_summary(header, text, markdown, width, theme, markdown_transforms)
            }
        }
        CellKind::BranchSummary { text, markdown } => {
            if !options.tools_expanded && !text.trim().is_empty() {
                render_collapsed_summary(BRANCH_HEADER, width, theme)
            } else {
                render_summary(
                    BRANCH_HEADER,
                    text,
                    markdown,
                    width,
                    theme,
                    markdown_transforms,
                )
            }
        }
        CellKind::CustomItem {
            header, meta, text, ..
        } => render_custom_item(header, meta, text, options.tools_expanded, width, theme),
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
            DescriptorSlotView {
                fallback_text: text,
                title: title.as_deref(),
                label: label.as_deref(),
                accent: accent.as_deref(),
                structured_content: structured_content.as_ref(),
                slots: slots.as_ref().filter(|s| !s.is_effectively_empty()),
                expanded: options.tools_expanded,
            },
            width,
            theme,
        ),
        CellKind::Error {
            message,
            kind,
            http_status,
            provider_code,
            request_id,
            retryable,
            remediation,
        } => super::error_card::render_error_card(
            ErrorCard {
                message,
                kind: *kind,
                http_status: *http_status,
                provider_code: provider_code.as_deref(),
                request_id: request_id.as_deref(),
                retryable: *retryable,
                remediation: remediation.as_deref(),
            },
            width,
            theme,
        ),
    }
}

struct DescriptorSlotView<'a> {
    fallback_text: &'a str,
    title: Option<&'a str>,
    label: Option<&'a str>,
    accent: Option<&'a str>,
    structured_content: Option<&'a serde_json::Value>,
    slots: Option<&'a UiRenderSlots>,
    expanded: bool,
}

/// Render a declarative render descriptor merging populated `slots` over the
/// title/label/fallback/structured_content defaults.
fn render_descriptor_with_slots(
    view: DescriptorSlotView<'_>,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let DescriptorSlotView {
        fallback_text,
        title,
        label,
        accent,
        structured_content,
        slots,
        expanded,
    } = view;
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

pub(super) fn emit_prefixed(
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

fn wrap_if_overflow(line: Line<'static>, width: usize) -> Vec<Line<'static>> {
    let width = width.max(1);
    let line_w: usize = line
        .spans
        .iter()
        .map(|span| display_width(span.content.as_ref()))
        .sum();
    if line_w <= width {
        vec![line]
    } else {
        wrap_line(line, width)
    }
}

fn render_assistant(
    parts: &[AssistantPart],
    finalized: bool,
    markdown_slots: &mut Vec<MarkdownCache>,
    width: usize,
    theme: &Theme,
    options: RenderOptions,
    markdown_transforms: &MarkdownTransformPipeline,
) -> Vec<Line<'static>> {
    let mut chunks: Vec<Vec<Line<'static>>> = Vec::new();
    let mut text_slot = 0usize;
    for part in parts {
        let lines = match part {
            AssistantPart::Text(text) => {
                let slot = text_slot;
                text_slot += 1;
                if text.trim().is_empty() {
                    Vec::new()
                } else {
                    while markdown_slots.len() <= slot {
                        markdown_slots.push(MarkdownCache::new());
                    }
                    let transformed = markdown_transforms.apply(text);
                    markdown_slots[slot].render_streaming(&transformed, finalized, width, theme)
                }
            }
            AssistantPart::Thinking(thinking) => {
                let cleaned = sanitize_text(thinking);
                if cleaned.trim().is_empty() {
                    Vec::new()
                } else if !options.thinking_visible {
                    let chars = cleaned.chars().count();
                    let snippet = thinking_first_line_snippet(&cleaned, 60);
                    let label = match (finalized, snippet.as_deref()) {
                        (true, Some(s)) => format!("Thought ({chars} chars): {s} · Ctrl+T"),
                        (true, None) => format!("Thought ({chars} chars) · Ctrl+T"),
                        (false, Some(s)) => format!("Thinking… ({chars} chars): {s} · Ctrl+T"),
                        (false, None) => format!("Thinking… ({chars} chars) · Ctrl+T"),
                    };
                    emit_prefixed(
                        vec![Span::styled(label, theme.dim)],
                        "▸ ",
                        "  ",
                        theme.dim,
                        width,
                    )
                } else {
                    let content_width = width.saturating_sub(2).max(1);
                    let md_lines = crate::markdown::render_markdown(&cleaned, content_width, theme);
                    md_lines
                        .into_iter()
                        .enumerate()
                        .map(|(idx, line)| {
                            let prefix = if idx == 0 { "▸ " } else { "  " };
                            let mut spans = Vec::with_capacity(line.spans.len() + 1);
                            spans.push(Span::styled(prefix.to_string(), theme.thinking));
                            if line.spans.is_empty() {
                                spans.push(Span::styled(String::new(), theme.thinking));
                            } else {
                                for span in line.spans {
                                    let mut styled = span.style.patch(theme.thinking);
                                    if theme.thinking.bg.is_none() && span.style.bg == theme.base.bg
                                    {
                                        styled.bg = None;
                                    }
                                    spans.push(Span::styled(span.content, styled));
                                }
                            }
                            Line::from(spans)
                        })
                        .collect()
                }
            }
        };
        if !lines.is_empty() {
            chunks.push(lines);
        }
    }
    markdown_slots.truncate(text_slot);
    let mut out = Vec::new();
    for (index, chunk) in chunks.into_iter().enumerate() {
        if index > 0 {
            out.push(Line::default());
        }
        out.extend(chunk);
    }
    out
}

fn thinking_first_line_snippet(cleaned: &str, max_chars: usize) -> Option<String> {
    let first = cleaned
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let collapsed = first.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    Some(crate::width::truncate_with_ellipsis(&collapsed, max_chars))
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
