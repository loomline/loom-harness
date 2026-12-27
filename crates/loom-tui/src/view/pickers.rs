//! Modal views for the session, model, thinking, permission, and fork pickers.

use loom_app_client::{ModelSummary, SessionListEntry};
use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::app::{ForkChoice, PickerMode, filter_models, filter_sessions, model_matches_current};
use crate::editor::Composer;
use crate::theme::Theme;
use crate::width::{display_width, truncate_with_ellipsis, wrap_text};

use super::composer::composer_window;
use super::format::{
    compact_tokens, format_timestamp, sanitize_inline, styled_row, truncate_spans,
};
use super::modal::{CursorSpec, ModalView};

const HINTS_SESSION_PICKER: &str = "Enter resume · n new · r rename · d delete · Esc close";
const HINTS_MODEL_PICKER: &str = "Enter select · Esc close";
const HINTS_THINKING_PICKER: &str = "↑/↓ select · Enter confirm · Esc close";
const HINTS_PERMISSION_PICKER: &str = "↑/↓ select · Enter confirm · Esc close";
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
    let mut start_col = if clamped_cursor >= width {
        clamped_cursor - width + 1
    } else {
        0
    };
    // Avoid leaving blank space on the right when cursor is near the end.
    let max_start = total.saturating_sub(width);
    if start_col > max_start {
        start_col = max_start;
    }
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
    for ch in text.chars() {
        let mut buf = [0u8; 4];
        let cw = display_width(ch.encode_utf8(&mut buf));
        if col < content_start {
            col += cw;
            continue;
        }
        if !cursor_placed && col >= clamped_cursor {
            cursor_out = left_reserve + used;
            cursor_placed = true;
        }
        if used + cw > content_budget {
            break;
        }
        out.push(ch);
        col += cw;
        used += cw;
    }
    if !cursor_placed {
        cursor_out = left_reserve + used;
    }
    if right_reserve > 0 {
        out.push('…');
    }
    (out, cursor_out.min(width - 1))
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

fn session_row_text(entry: &SessionListEntry, is_current: bool) -> String {
    let star = if is_current { "*" } else { " " };
    let name = entry
        .name
        .as_deref()
        .map(sanitize_inline)
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "(unnamed)".to_string());
    let mut parts = vec![
        format!("{star} {name}"),
        sanitize_inline(&entry.session_id),
        format!("msgs {}", entry.message_count),
    ];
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
        if entries.is_empty() {
            list_lines.push(placeholder_line("loading...", width, theme));
        } else {
            let filtered = filter_sessions(entries, &filter.expanded_text());
            if filtered.is_empty() {
                list_lines.push(placeholder_line("no matches", width, theme));
            } else {
                let selected = selected.min(filtered.len() - 1);
                let (offset, rows) = composer_window(filtered.len(), selected, list_capacity);
                for (index, entry) in filtered.iter().enumerate().skip(offset).take(rows) {
                    let is_current = current_session == Some(entry.session_id.as_str());
                    let text = session_row_text(entry, is_current);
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
    let list_capacity = body_cap.saturating_sub(1);
    if list_capacity > 0 {
        if models.is_empty() {
            lines.push(placeholder_line("no models", width, theme));
        } else {
            let filtered = filter_models(models, &filter.expanded_text());
            if filtered.is_empty() {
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
                    let text = format!(
                        "{star} {} ({}) · ctx {}",
                        sanitize_inline(&model.id),
                        sanitize_inline(&model.provider),
                        compact_tokens(model.context_window as u64)
                    );
                    lines.push(styled_row(&text, index == selected, width, theme));
                }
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
                lines.push(styled_row(
                    &format!("{marker} {level}"),
                    index == selected,
                    width,
                    theme,
                ));
            }
        }
    }
    ModalView {
        title: "Thinking".to_string(),
        lines,
        hints: HINTS_THINKING_PICKER,
        cursor: None,
    }
}

pub(crate) fn permission_mode_picker_view(
    modes: &[String],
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
        if modes.is_empty() {
            lines.push(placeholder_line("no modes", width, theme));
        } else {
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
        }
    }
    ModalView {
        title: "Permission mode".to_string(),
        lines,
        hints: HINTS_PERMISSION_PICKER,
        cursor: None,
    }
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
