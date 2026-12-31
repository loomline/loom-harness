//! Modal views for the session, model, thinking, permission, and fork pickers.

use loom_app_client::{
    ModelCapabilitiesSummary, ModelPricingSummary, ModelSummary, PermissionModeDescriptor,
    PermissionModeRisk, SessionListEntry, ThemeDescriptor,
};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;

use crate::app::{
    ForkChoice, PickerMode, filter_models, filter_sessions, model_matches_current,
    threaded_sessions,
};
use crate::editor::Composer;
use crate::theme::Theme;
use crate::width::{display_width, truncate_with_ellipsis, wrap_text};

use super::composer::composer_window;
use super::format::{
    compact_tokens, format_timestamp, sanitize_inline, styled_row, truncate_spans,
};
use super::modal::{CursorSpec, ModalView};

const HINTS_SESSION_PICKER: &str =
    "Enter open · Alt+Enter tab · n/^N new · r/^R ren · d/^D del · Esc";
const HINTS_MODEL_PICKER: &str = "Enter select · PgUp/PgDn page · Esc close";
const HINTS_MODEL_PICKER_DEFAULT: &str =
    "Enter select · Ctrl+S default · PgUp/PgDn page · Esc close";
const HINTS_THINKING_PICKER: &str = "↑/↓ select · PgUp/PgDn page · Enter confirm · Esc close";
const HINTS_THINKING_PICKER_DEFAULT: &str =
    "↑/↓ select · Ctrl+S default · PgUp/PgDn page · Enter confirm · Esc close";
const HINTS_THEME_PICKER: &str = "↑/↓ preview · Enter apply · Esc revert";
const HINTS_PERMISSION_PICKER: &str = "↑/↓ select · 1-9 jump · Enter confirm · Esc close";
const HINTS_PERMISSION_CONFIRM: &str = "Enter / y confirm · Esc / n cancel";
const HINTS_FORK_PICKER: &str = "Enter fork · Esc close";

/// Shared layout parameters for picker views.
#[derive(Clone, Copy)]
pub(crate) struct PickerArea<'a> {
    pub width: usize,
    pub body_cap: usize,
    pub theme: &'a Theme,
}

/// Render the single-line `filter:` / `rename:` input and its cursor column.
fn single_line_input(
    prefix: &str,
    composer: &Composer,
    width: usize,
    theme: &Theme,
) -> (Line<'static>, usize) {
    let prefix = sanitize_inline(prefix);
    let prefix_width = display_width(&prefix);
    let text = sanitize_inline(&composer.display_text());
    let (_, raw_col) = composer.cursor_position(usize::MAX);
    let input_width = width.saturating_sub(prefix_width);
    let (shown, shown_cursor) = visible_input_window(&text, raw_col, input_width);
    let spans = vec![
        Span::styled(prefix, theme.dim),
        Span::styled(shown, theme.base),
    ];
    let line = Line::from(truncate_spans(&spans, width));
    let cursor_col = if width == 0 {
        0
    } else {
        (prefix_width + shown_cursor).min(width - 1)
    };
    (line, cursor_col)
}

/// Slice a single-line input horizontally around `cursor_col` (in display
/// cells) so newly typed text and the cursor remain visible inside `width`.
pub(crate) fn visible_input_window(text: &str, cursor_col: usize, width: usize) -> (String, usize) {
    if width == 0 {
        return (String::new(), 0);
    }
    let total = display_width(text);
    if total <= width {
        return (text.to_string(), cursor_col.min(total));
    }
    let clamped_cursor = cursor_col.min(total);
    let max_start = total.saturating_sub(width);
    let mut start_col = if clamped_cursor >= width {
        clamped_cursor - width + 1
    } else {
        0
    }
    .min(max_start);

    let render_window = |start_col: usize| -> (String, usize, bool) {
        let has_left = start_col > 0;
        let has_right = start_col + width < total;
        let left_reserve = usize::from(has_left && width > 1);
        let right_reserve = usize::from(has_right && width > 1 + left_reserve);
        let content_start = start_col + left_reserve;
        let content_budget = width.saturating_sub(left_reserve + right_reserve);

        let mut out = String::new();
        if left_reserve > 0 {
            out.push('…');
        }
        let mut col = 0usize;
        let mut used = 0usize;
        let mut cursor_out = left_reserve;
        let mut cursor_placed = false;
        let mut cursor_rendered = clamped_cursor >= total;
        for grapheme in text.graphemes(true) {
            let cw = display_width(grapheme);
            if col < content_start {
                col += cw;
                continue;
            }
            if !cursor_placed && (col >= clamped_cursor || clamped_cursor < col + cw) {
                cursor_out = left_reserve + used;
                cursor_placed = true;
            }
            if used + cw > content_budget {
                break;
            }
            if col <= clamped_cursor && clamped_cursor < col + cw {
                cursor_rendered = true;
            }
            out.push_str(grapheme);
            col += cw;
            used += cw;
        }
        if !cursor_placed {
            cursor_out = left_reserve + used;
        }
        if right_reserve > 0 {
            out.push('…');
        }
        (out, cursor_out.min(width - 1), cursor_rendered)
    };

    let (mut out, mut cursor_out, mut cursor_rendered) = render_window(start_col);
    if !cursor_rendered && clamped_cursor < total {
        // Shift right so the grapheme under the cursor is rendered before any
        // trailing ellipsis rather than being replaced by '…'.
        while !cursor_rendered && start_col < max_start {
            start_col += 1;
            let (next_out, next_cursor, next_rendered) = render_window(start_col);
            out = next_out;
            cursor_out = next_cursor;
            cursor_rendered = next_rendered;
            if start_col > clamped_cursor {
                break;
            }
        }
    }
    (out, cursor_out)
}

fn placeholder_line(text: &str, width: usize, theme: &Theme) -> Line<'static> {
    Line::from(Span::styled(truncate_with_ellipsis(text, width), theme.dim))
}

fn wrap_text_line(text: &str, width: usize, style: Style) -> Vec<Line<'static>> {
    wrap_text(&sanitize_inline(text), width.max(1))
        .into_iter()
        .map(|row| Line::from(Span::styled(row, style)))
        .collect()
}

fn session_row_text(entry: &SessionListEntry, depth: usize, is_current: bool) -> String {
    let indent = if depth > 0 {
        format!("{}↳ ", "  ".repeat(depth.saturating_sub(1).min(3)))
    } else {
        String::new()
    };
    let star = if is_current { "*" } else { " " };
    let name = entry
        .name
        .as_deref()
        .map(sanitize_inline)
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "(unnamed)".to_string());
    let mut parts = vec![
        format!("{indent}{star} {name}"),
        sanitize_inline(&entry.session_id),
        format!("msgs {}", entry.message_count),
    ];
    if let Some(status) = entry
        .status
        .as_deref()
        .map(sanitize_inline)
        .map(|status| status.trim().to_string())
        .filter(|status| !status.is_empty())
    {
        parts.push(status);
    }
    if entry.resumable {
        parts.push("resumable".to_string());
    }
    if let Some(preview) = entry
        .last_user_message
        .as_deref()
        .map(sanitize_inline)
        .map(|msg| msg.trim().to_string())
        .filter(|msg| !msg.is_empty())
    {
        parts.push(truncate_with_ellipsis(&preview, 32));
    }
    if let Some(model) = entry
        .model
        .as_deref()
        .map(sanitize_inline)
        .map(|model| model.trim().to_string())
        .filter(|model| !model.is_empty())
    {
        parts.push(model);
    }
    if let Some(updated_at) = entry.updated_at {
        parts.push(format_timestamp(updated_at));
    }
    parts.join(" · ")
}

pub(crate) fn session_picker_view(
    entries: &[SessionListEntry],
    loading: bool,
    filter: &Composer,
    selected: usize,
    mode: &PickerMode,
    current_session: Option<&str>,
    area: PickerArea<'_>,
) -> ModalView {
    let PickerArea {
        width,
        body_cap,
        theme,
    } = area;
    let mut header_lines = Vec::new();
    let mut cursor = None;
    match mode {
        PickerMode::Browse => {
            let (line, col) = single_line_input("filter: ", filter, width, theme);
            cursor = Some(CursorSpec { row: 0, col });
            header_lines.push(line);
        }
        PickerMode::Rename {
            session_id: _,
            name,
        } => {
            let (line, col) = single_line_input("rename: ", name, width, theme);
            cursor = Some(CursorSpec { row: 0, col });
            header_lines.push(line);
        }
        PickerMode::ConfirmDelete { session_id } => {
            let text = format!("Delete session {}? (y/N)", sanitize_inline(session_id));
            header_lines.extend(wrap_text_line(&text, width, theme.warning));
        }
    }

    let list_capacity = body_cap.saturating_sub(header_lines.len());
    let mut list_lines = Vec::new();
    if list_capacity > 0 {
        if loading {
            list_lines.push(placeholder_line("loading...", width, theme));
        } else if entries.is_empty() {
            list_lines.push(placeholder_line("no sessions", width, theme));
        } else {
            let filtered = threaded_sessions(&filter_sessions(entries, &filter.expanded_text()));
            if filtered.is_empty() {
                list_lines.push(placeholder_line("no matches", width, theme));
            } else {
                let selected = selected.min(filtered.len() - 1);
                let (offset, rows) = composer_window(filtered.len(), selected, list_capacity);
                for (index, (entry, depth)) in filtered.iter().enumerate().skip(offset).take(rows) {
                    let is_current = current_session == Some(entry.session_id.as_str());
                    let text = session_row_text(entry, *depth, is_current);
                    list_lines.push(styled_row(&text, index == selected, width, theme));
                }
            }
        }
    }

    let mut lines = header_lines;
    lines.extend(list_lines);
    lines.truncate(body_cap);
    ModalView {
        title: "Sessions".to_string(),
        lines,
        hints: HINTS_SESSION_PICKER,
        cursor,
    }
}

fn format_usd_per_million(value: f64) -> String {
    let formatted = format!("{value:.2}");
    let trimmed = formatted.trim_end_matches('0').trim_end_matches('.');
    format!("${trimmed}")
}

fn format_model_pricing(pricing: &ModelPricingSummary) -> Option<String> {
    match (pricing.input_per_million, pricing.output_per_million) {
        (Some(input), Some(output)) => Some(format!(
            "{}/{}/1M",
            format_usd_per_million(input),
            format_usd_per_million(output)
        )),
        (Some(input), None) => Some(format!("in {}/1M", format_usd_per_million(input))),
        (None, Some(output)) => Some(format!("out {}/1M", format_usd_per_million(output))),
        (None, None) => None,
    }
}

fn format_model_capabilities(caps: &ModelCapabilitiesSummary) -> Option<String> {
    let mut tags = Vec::new();
    if caps
        .input_modalities
        .iter()
        .any(|m| m.eq_ignore_ascii_case("image"))
    {
        tags.push("vision");
    }
    if caps.reasoning {
        tags.push("thinking");
    }
    if caps.tool_call {
        tags.push("tools");
    }
    (!tags.is_empty()).then(|| tags.join(","))
}

pub(crate) fn model_picker_view(
    models: &[ModelSummary],
    selected: usize,
    filter: &Composer,
    current: Option<&str>,
    current_provider: Option<&str>,
    area: PickerArea<'_>,
) -> ModalView {
    let PickerArea {
        width,
        body_cap,
        theme,
    } = area;
    let (header, col) = single_line_input("filter: ", filter, width, theme);
    let mut lines = vec![header];
    let filtered = filter_models(models, &filter.expanded_text());
    let selected_override_url = filtered
        .get(selected.min(filtered.len().saturating_sub(1)))
        .and_then(|model| model.base_url_override.as_deref())
        .filter(|url| !url.trim().is_empty());
    if let Some(url) = selected_override_url
        && body_cap > 2
    {
        let hint =
            truncate_with_ellipsis(&format!("custom base_url: {}", sanitize_inline(url)), width);
        lines.push(Line::from(Span::styled(hint, theme.warning)));
    }
    let list_capacity = body_cap.saturating_sub(lines.len());
    if list_capacity > 0 {
        if models.is_empty() {
            lines.push(placeholder_line("no models", width, theme));
        } else if filtered.is_empty() {
            lines.push(placeholder_line("no matches", width, theme));
        } else {
            let selected = selected.min(filtered.len() - 1);
            let (offset, rows) = composer_window(filtered.len(), selected, list_capacity);
            for (index, model) in filtered.iter().enumerate().skip(offset).take(rows) {
                let star = if model_matches_current(model, current, current_provider) {
                    "*"
                } else {
                    " "
                };
                let ctx_mark = if model.context_window_overridden == Some(true) {
                    "*"
                } else {
                    ""
                };
                let mut text = format!(
                    "{star} {} ({}) · ctx {}{ctx_mark}",
                    sanitize_inline(&model.id),
                    sanitize_inline(&model.provider),
                    compact_tokens(model.context_window as u64)
                );
                if let Some(price) = model.pricing.as_ref().and_then(format_model_pricing) {
                    text.push_str(" · ");
                    text.push_str(&price);
                }
                if let Some(caps) = model
                    .capabilities
                    .as_ref()
                    .and_then(format_model_capabilities)
                {
                    text.push_str(" · [");
                    text.push_str(&caps);
                    text.push(']');
                }
                lines.push(styled_row(&text, index == selected, width, theme));
            }
        }
    }
    lines.truncate(body_cap);
    ModalView {
        title: "Model".to_string(),
        lines,
        hints: HINTS_MODEL_PICKER,
        cursor: Some(CursorSpec { row: 0, col }),
    }
}

/// Short human-readable description for common thinking-level ids.
pub(crate) fn thinking_level_description(level: &str) -> Option<&'static str> {
    match level.trim().to_ascii_lowercase().as_str() {
        "off" | "none" => Some("Disable extended thinking"),
        "minimal" => Some("Minimal reasoning budget"),
        "low" => Some("Light reasoning, fast responses"),
        "medium" => Some("Balanced reasoning and latency"),
        "high" => Some("Deep reasoning for complex tasks"),
        "xhigh" | "max" => Some("Maximum reasoning budget"),
        _ => None,
    }
}

/// Hint bar text for the model picker, optionally advertising save-as-default.
#[allow(dead_code)]
pub(crate) fn model_picker_hints(save_default_supported: bool) -> &'static str {
    if save_default_supported {
        HINTS_MODEL_PICKER_DEFAULT
    } else {
        HINTS_MODEL_PICKER
    }
}

/// Hint bar text for the thinking picker, optionally advertising save-as-default.
#[allow(dead_code)]
pub(crate) fn thinking_picker_hints(save_default_supported: bool) -> &'static str {
    if save_default_supported {
        HINTS_THINKING_PICKER_DEFAULT
    } else {
        HINTS_THINKING_PICKER
    }
}

pub(crate) fn thinking_picker_view(
    options: &[String],
    current: Option<&str>,
    selected: usize,
    area: PickerArea<'_>,
) -> ModalView {
    let PickerArea {
        width,
        body_cap,
        theme,
    } = area;
    let mut lines = Vec::new();
    if body_cap > 0 {
        if options.is_empty() {
            lines.push(placeholder_line("no options", width, theme));
        } else {
            let selected = selected.min(options.len() - 1);
            let (offset, rows) = composer_window(options.len(), selected, body_cap);
            for (index, level) in options.iter().enumerate().skip(offset).take(rows) {
                let marker = if current.is_some_and(|value| value.eq_ignore_ascii_case(level)) {
                    "*"
                } else {
                    " "
                };
                let label = match thinking_level_description(level) {
                    Some(desc) => format!("{marker} {level} — {desc}"),
                    None => format!("{marker} {level}"),
                };
                lines.push(styled_row(&label, index == selected, width, theme));
            }
        }
    }
    ModalView {
        title: "Thinking".to_string(),
        lines,
        hints: thinking_picker_hints(false),
        cursor: None,
    }
}

pub(crate) fn theme_picker_view(
    themes: &[ThemeDescriptor],
    selected: usize,
    original_theme: Option<&str>,
    area: PickerArea<'_>,
) -> ModalView {
    let PickerArea {
        width,
        body_cap,
        theme,
    } = area;
    let mut lines = Vec::new();
    if body_cap > 0 {
        if themes.is_empty() {
            lines.push(placeholder_line("no themes", width, theme));
        } else {
            let selected = selected.min(themes.len() - 1);
            let (offset, rows) = composer_window(themes.len(), selected, body_cap);
            for (index, entry) in themes.iter().enumerate().skip(offset).take(rows) {
                let marker = if original_theme
                    .is_some_and(|value| value.eq_ignore_ascii_case(&entry.name))
                {
                    "*"
                } else {
                    " "
                };
                let label = match entry
                    .description
                    .as_deref()
                    .map(sanitize_inline)
                    .filter(|desc| !desc.trim().is_empty())
                {
                    Some(desc) => format!("{marker} {} — {desc}", sanitize_inline(&entry.name)),
                    None => format!("{marker} {}", sanitize_inline(&entry.name)),
                };
                lines.push(styled_row(&label, index == selected, width, theme));
            }
        }
    }
    ModalView {
        title: "Theme".to_string(),
        lines,
        hints: HINTS_THEME_PICKER,
        cursor: None,
    }
}

pub(crate) fn permission_mode_picker_view(
    modes: &[String],
    descriptors: &[PermissionModeDescriptor],
    current: Option<&str>,
    selected: usize,
    confirming: Option<usize>,
    area: PickerArea<'_>,
) -> ModalView {
    let PickerArea {
        width,
        body_cap,
        theme,
    } = area;
    if let Some(target_idx) = confirming
        && let Some(mode) = modes.get(target_idx)
    {
        let descriptor = descriptors.iter().find(|d| d.id == *mode);
        let label = descriptor
            .and_then(|d| d.label.as_deref())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(mode.as_str());
        let mut lines = Vec::new();
        let warning = format!(
            "Enable {label} mode? This significantly increases risk of unintended file or command execution."
        );
        for wrapped in wrap_text(&warning, width.max(1)) {
            lines.push(Line::from(Span::styled(wrapped, theme.error)));
        }
        if let Some(desc) = descriptor
            .and_then(|d| d.description.as_deref())
            .filter(|s| !s.trim().is_empty())
        {
            lines.push(Line::default());
            for wrapped in wrap_text(desc, width.max(1)) {
                lines.push(Line::from(Span::styled(wrapped, theme.dim)));
            }
        }
        lines.truncate(body_cap);
        return ModalView {
            title: format!("Enable {label}?"),
            lines,
            hints: HINTS_PERMISSION_CONFIRM,
            cursor: None,
        };
    }

    let has_descriptors = !descriptors.is_empty();
    let title = if has_descriptors {
        "This Conversation".to_string()
    } else {
        "Permission mode".to_string()
    };
    let mut lines = Vec::new();
    if body_cap > 0 {
        if modes.is_empty() {
            lines.push(placeholder_line("no modes", width, theme));
        } else if !has_descriptors {
            let selected = selected.min(modes.len() - 1);
            let (offset, rows) = composer_window(modes.len(), selected, body_cap);
            for (index, mode) in modes.iter().enumerate().skip(offset).take(rows) {
                let marker = if current == Some(mode.as_str()) {
                    "*"
                } else {
                    " "
                };
                lines.push(styled_row(
                    &format!("{marker} {mode}"),
                    index == selected,
                    width,
                    theme,
                ));
            }
        } else {
            let selected = selected.min(modes.len() - 1);
            let show_desc = width >= 28;
            let row_height = if show_desc { 2 } else { 1 };
            let visible_items = (body_cap / row_height).max(1);
            let (offset, count) = composer_window(modes.len(), selected, visible_items);
            for (index, mode) in modes.iter().enumerate().skip(offset).take(count) {
                let descriptor = descriptors.iter().find(|d| d.id == *mode);
                let is_selected = index == selected;
                let is_current = current == Some(mode.as_str());
                let disabled_reason = descriptor
                    .and_then(|d| d.disabled_reason.as_deref())
                    .filter(|s| !s.trim().is_empty());
                let label = descriptor
                    .and_then(|d| d.label.as_deref())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(mode.as_str());
                let badge = descriptor
                    .and_then(|d| d.badge.as_deref())
                    .filter(|s| !s.trim().is_empty());
                let risk = descriptor.and_then(|d| d.risk);
                let (icon, icon_style) = if disabled_reason.is_some() {
                    ("×", theme.dim)
                } else {
                    match risk {
                        Some(PermissionModeRisk::High) => ("!", theme.error),
                        Some(PermissionModeRisk::Medium) => ("◇", theme.warning),
                        Some(PermissionModeRisk::Low) => ("⊘", theme.dim),
                        None => ("·", theme.dim),
                    }
                };
                let base_style = if is_selected {
                    theme.selection
                } else if disabled_reason.is_some() {
                    theme.dim
                } else {
                    Style::default()
                };
                let mut left_spans = vec![
                    Span::styled(
                        format!("{icon} "),
                        if is_selected {
                            icon_style.patch(theme.selection)
                        } else {
                            icon_style
                        },
                    ),
                    Span::styled(sanitize_inline(label), base_style),
                ];
                if let Some(badge) = badge {
                    left_spans.push(Span::styled("  ", base_style));
                    let badge_style = if is_selected {
                        theme.dim.patch(theme.selection)
                    } else {
                        theme.dim
                    };
                    left_spans.push(Span::styled(
                        format!("[{}]", sanitize_inline(badge)),
                        badge_style,
                    ));
                }
                if let Some(reason) = disabled_reason {
                    left_spans.push(Span::styled(
                        format!(" ({})", sanitize_inline(reason)),
                        base_style,
                    ));
                }
                let check = if is_current { "✓" } else { "" };
                let left_width: usize = left_spans
                    .iter()
                    .map(|span| display_width(span.content.as_ref()))
                    .sum();
                let check_width = display_width(check);
                let gap = width.saturating_sub(left_width + check_width);
                if gap > 0 {
                    left_spans.push(Span::styled(" ".repeat(gap), base_style));
                }
                if !check.is_empty() {
                    let check_style = if is_selected {
                        theme.accent.patch(theme.selection)
                    } else {
                        theme.accent
                    };
                    left_spans.push(Span::styled(check, check_style));
                }
                lines.push(Line::from(truncate_spans(&left_spans, width)));

                if show_desc {
                    let desc = descriptor
                        .and_then(|d| d.description.as_deref())
                        .unwrap_or("");
                    let desc_text = format!("  {}", sanitize_inline(desc));
                    let truncated = truncate_with_ellipsis(&desc_text, width);
                    let pad = width.saturating_sub(display_width(&truncated));
                    let desc_style = if is_selected {
                        theme.dim.patch(theme.selection)
                    } else {
                        theme.dim
                    };
                    lines.push(Line::from(vec![
                        Span::styled(truncated, desc_style),
                        Span::styled(" ".repeat(pad), desc_style),
                    ]));
                }
            }
        }
    }
    lines.truncate(body_cap);
    ModalView {
        title,
        lines,
        hints: HINTS_PERMISSION_PICKER,
        cursor: None,
    }
}

/// Desired outer modal width for the permission mode picker so short rows do
/// not leave a large blank margin on wide terminals.
pub(crate) fn permission_mode_desired_width(
    modes: &[String],
    descriptors: &[PermissionModeDescriptor],
    confirming: Option<usize>,
    max_width: usize,
) -> usize {
    if confirming.is_some() {
        return max_width.min(60);
    }
    let min_width = max_width.min(44);
    let mut content = display_width(HINTS_PERMISSION_PICKER);
    if descriptors.is_empty() {
        content = content.max(display_width("Permission mode") + 4);
        for mode in modes {
            content = content.max(display_width(mode) + 4);
        }
    } else {
        content = content.max(display_width("This Conversation") + 4);
        for mode in modes {
            let descriptor = descriptors.iter().find(|d| d.id == *mode);
            let label = descriptor
                .and_then(|d| d.label.as_deref())
                .unwrap_or(mode.as_str());
            let mut row1 = 2 + display_width(label) + 3;
            if let Some(badge) = descriptor.and_then(|d| d.badge.as_deref()) {
                row1 += 4 + display_width(badge);
            }
            if let Some(reason) = descriptor.and_then(|d| d.disabled_reason.as_deref()) {
                row1 += 3 + display_width(reason);
            }
            let row2 = descriptor
                .and_then(|d| d.description.as_deref())
                .map_or(0, |d| 2 + display_width(d));
            content = content.max(row1.max(row2));
        }
    }
    // Add 4 columns for borders and padding.
    (content + 4).clamp(min_width, max_width.max(min_width))
}

pub(crate) fn fork_picker_view(
    choices: &[ForkChoice],
    selected: usize,
    area: PickerArea<'_>,
) -> ModalView {
    let PickerArea {
        width,
        body_cap,
        theme,
    } = area;
    let mut lines = Vec::new();
    if body_cap > 0 {
        if choices.is_empty() {
            lines.push(placeholder_line("no fork points", width, theme));
        } else {
            let selected = selected.min(choices.len() - 1);
            let (offset, rows) = composer_window(choices.len(), selected, body_cap);
            for (index, choice) in choices.iter().enumerate().skip(offset).take(rows) {
                let text = format!("{}. {}", index + 1, sanitize_inline(&choice.label));
                lines.push(styled_row(&text, index == selected, width, theme));
            }
        }
    }
    ModalView {
        title: "Fork at message".to_string(),
        lines,
        hints: HINTS_FORK_PICKER,
        cursor: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visible_input_window_preserves_zwj_emoji_and_combining_marks() {
        let family = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\u{200D}\u{1F466}";
        let input = format!("ab{family}e\u{0301}cd");

        // content_start = 2 aligns with the start of the family emoji (width 2),
        // keeping the cursor on `é` visible inside the right ellipsis reserve.
        let (shown, cursor) = visible_input_window(&input, 4, 5);
        assert!(shown.contains(family), "family emoji was sliced: {shown:?}");
        assert!(
            shown.contains("e\u{0301}"),
            "combining mark was dropped: {shown:?}"
        );
        assert!(cursor < 5, "cursor out of window: {cursor}");

        // content_start = 3 falls inside the family emoji; skip the whole grapheme
        // instead of emitting partial ZWJ codepoints.
        let (skipped, skipped_cursor) = visible_input_window(&input, 6, 5);
        assert_eq!(skipped, "…e\u{301}cd");
        assert!(skipped_cursor < 5, "cursor out of window: {skipped_cursor}");
        for grapheme in skipped.graphemes(true) {
            if grapheme == "\u{0301}" {
                panic!("combining mark detached from base character: {skipped:?}");
            }
        }

        let end_cursor = display_width(&input);
        let (tail, tail_cursor) = visible_input_window(&input, end_cursor, 4);
        assert!(tail.starts_with('…'), "{tail:?}");
        assert!(tail.ends_with("cd"), "{tail:?}");
        assert_eq!(tail_cursor, 3);
    }

    #[test]
    fn visible_input_window_keeps_cursor_grapheme_unoccluded_for_all_positions() {
        let grapheme_at_col = |s: &str, target: usize| -> Option<String> {
            let mut col = 0usize;
            for g in s.graphemes(true) {
                let w = display_width(g);
                if col <= target && target < col + w {
                    return Some(g.to_string());
                }
                col += w;
            }
            None
        };

        let family = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\u{200D}\u{1F466}";
        let wide_input = format!("一{family}二三a四");
        for (input, width) in [("abcdefghij", 5usize), (wide_input.as_str(), 5usize)] {
            let total = display_width(input);
            for cursor_col in 0..=total {
                let (shown, cursor_out) = visible_input_window(input, cursor_col, width);
                assert!(
                    cursor_out < width,
                    "cursor_out {cursor_out} >= width {width} for input={input:?} cursor={cursor_col}"
                );
                assert!(
                    display_width(&shown) <= width,
                    "display width {} > {width} for shown={shown:?} cursor={cursor_col}",
                    display_width(&shown)
                );
                if cursor_col < total {
                    let expected = grapheme_at_col(input, cursor_col).expect("expected grapheme");
                    let actual = grapheme_at_col(&shown, cursor_out);
                    assert_eq!(
                        actual.as_deref(),
                        Some(expected.as_str()),
                        "cursor grapheme hidden or misaligned for input={input:?} cursor={cursor_col} shown={shown:?} cursor_out={cursor_out}"
                    );
                }
            }
        }
    }

    #[test]
    fn thinking_picker_renders_descriptions_and_hints() {
        let theme = Theme::plain();
        let options = vec![
            "off".to_string(),
            "medium".to_string(),
            "custom".to_string(),
        ];
        let view = thinking_picker_view(
            &options,
            Some("medium"),
            1,
            PickerArea {
                width: 60,
                body_cap: 5,
                theme: &theme,
            },
        );
        let text: Vec<String> = view.lines.iter().map(|line| line.to_string()).collect();
        assert!(
            text[0].contains("Disable extended thinking"),
            "{:?}",
            text[0]
        );
        assert!(
            text[1].contains("Balanced reasoning and latency"),
            "{:?}",
            text[1]
        );
        assert!(
            text[2].contains("custom") && !text[2].contains('—'),
            "{:?}",
            text[2]
        );
        assert!(view.hints.contains("PgUp/PgDn"));
        assert!(thinking_picker_hints(true).contains("Ctrl+S default"));
        assert!(model_picker_hints(true).contains("Ctrl+S default"));
    }
}
