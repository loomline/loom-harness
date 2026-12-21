//! Centered modal dialog composition and modal geometry.

use loom_app_client::{InteractionKind, PendingInteraction};
use ratatui::layout::{Position, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::app::{ApprovalChoice, CloseTabChoice, Modal};
use crate::editor::Composer;
use crate::theme::Theme;
use crate::width::{display_width, sanitize_text, truncate_with_ellipsis, wrap_line, wrap_text};

use super::chrome::{box_inner, framed_box};
use super::composer::composer_window;
use super::format::sanitize_inline;
use super::pickers;
use super::tree;

const MAX_MODAL_WIDTH: u16 = 80;
const MAX_BODY_LINES: usize = 12;

/// Cursor position relative to the modal inner content area.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CursorSpec {
    pub row: usize,
    pub col: usize,
}

/// Content prepared by a modal-specific builder before clipping and layout.
pub(crate) struct ModalView {
    pub title: String,
    pub lines: Vec<Line<'static>>,
    pub hints: &'static str,
    pub cursor: Option<CursorSpec>,
}

/// Modal width for an area: up to 80 columns, inset by two on each side when
/// the terminal allows it, and never wider than the area.
pub(crate) fn modal_width(area: Rect) -> u16 {
    if area.width == 0 {
        return 0;
    }
    MAX_MODAL_WIDTH
        .min(area.width.saturating_sub(4).max(20))
        .min(area.width)
}

/// Maximum modal height for an area: inset by one row top and bottom when
/// possible, with a floor of five rows, and never taller than the area.
pub(crate) fn modal_max_height(area: Rect) -> u16 {
    if area.height == 0 {
        return 0;
    }
    area.height.saturating_sub(2).max(5).min(area.height)
}

/// Centered modal rectangle using the width cap and clamping the height.
pub(crate) fn modal_rect(area: Rect, desired_height: u16) -> Rect {
    if area.width == 0 || area.height == 0 {
        return Rect::new(area.x, area.y, 0, 0);
    }
    let width = modal_width(area);
    let max_height = modal_max_height(area);
    let height = desired_height.max(1).min(max_height);
    let x = area.x + (area.width - width) / 2;
    let y = area.y + (area.height - height) / 2;
    Rect::new(x, y, width, height)
}

/// Composed modal overlay lines, area, and cursor position.
pub(crate) struct ModalScene {
    pub area: Rect,
    pub lines: Vec<Line<'static>>,
    pub cursor: Option<Position>,
}

/// Compose the topmost modal centered over `area`.
pub(crate) fn compose_modal(area: Rect, modal: &Modal, theme: &Theme) -> Option<ModalScene> {
    let width = modal_width(area);
    let max_height = modal_max_height(area);
    if width == 0 || max_height == 0 {
        return None;
    }
    let content_width = width.saturating_sub(4).max(1) as usize;
    let max_inner = max_height.saturating_sub(2);
    let hints_reserve = usize::from(max_inner >= 2);
    let body_cap = (max_inner as usize).saturating_sub(hints_reserve);

    let view = build_modal(modal, content_width, body_cap, theme);
    let mut body: Vec<Line<'static>> = view.lines;
    body.truncate(body_cap);
    let hint_line = (hints_reserve == 1 && !view.hints.is_empty()).then(|| {
        Line::from(Span::styled(
            truncate_with_ellipsis(&sanitize_text(view.hints), content_width),
            theme.dim,
        ))
    });
    let total_lines = body.len() + usize::from(hint_line.is_some());
    let desired_height = (total_lines + 2).min(u16::MAX as usize) as u16;
    let rect = modal_rect(area, desired_height);
    if rect.width == 0 || rect.height == 0 {
        return None;
    }

    let title_width = rect.width.saturating_sub(4).max(1) as usize;
    let title = truncate_with_ellipsis(&sanitize_text(&view.title).replace('\n', " "), title_width);
    let title_line = Line::from(Span::styled(title, theme.accent));
    let inner = box_inner(rect);
    let mut inner_lines = Vec::new();
    let mut cursor_position = None;
    if inner.width > 0 && inner.height > 0 {
        let hint_rows = usize::from(hint_line.is_some());
        let body_rows = body
            .len()
            .min((inner.height as usize).saturating_sub(hint_rows));
        if body_rows > 0 {
            if let Some(cursor) = view.cursor
                && cursor.row < body_rows
            {
                let col = cursor.col.min(inner.width.saturating_sub(1) as usize) as u16;
                cursor_position = Some(Position::new(inner.x + col, inner.y + cursor.row as u16));
            }
            inner_lines.extend(body.into_iter().take(body_rows));
        }
        if let Some(hint) = hint_line.filter(|_| hint_rows == 1) {
            inner_lines.push(hint);
        }
    }
    let lines = framed_box(rect, Some(&title_line), theme.accent, &inner_lines);
    Some(ModalScene {
        area: rect,
        lines,
        cursor: cursor_position,
    })
}

fn build_modal(modal: &Modal, width: usize, body_cap: usize, theme: &Theme) -> ModalView {
    let picker_area = pickers::PickerArea {
        width,
        body_cap,
        theme,
    };
    match modal {
        Modal::Approval {
            interaction,
            selected,
        } => approval_view(interaction, *selected, width, body_cap, theme),
        Modal::AskUser {
            interaction,
            composer,
            selected_option,
        } => ask_user_view(
            interaction,
            composer,
            *selected_option,
            width,
            body_cap,
            theme,
        ),
        Modal::SessionPicker {
            entries,
            filter,
            selected,
            mode,
            current_session,
        } => pickers::session_picker_view(
            entries,
            filter,
            *selected,
            mode,
            current_session.as_deref(),
            picker_area,
        ),
        Modal::ModelPicker {
            models,
            selected,
            filter,
            current,
        } => pickers::model_picker_view(models, *selected, filter, current.as_deref(), picker_area),
        Modal::ThinkingPicker {
            current,
            selected,
            options,
        } => pickers::thinking_picker_view(options, current.as_deref(), *selected, picker_area),
        Modal::PermissionModePicker {
            modes,
            current,
            selected,
        } => {
            pickers::permission_mode_picker_view(modes, current.as_deref(), *selected, picker_area)
        }
        Modal::ForkPicker { choices, selected } => {
            pickers::fork_picker_view(choices, *selected, picker_area)
        }
        Modal::TreePicker {
            tree,
            selected,
            collapsed,
            error,
        } => tree::tree_picker_view(
            tree.as_ref(),
            *selected,
            collapsed,
            error.as_deref(),
            picker_area,
        ),
        Modal::PlanView { contents, scroll } => {
            plan_view(contents.as_deref(), *scroll, width, body_cap, theme)
        }
        Modal::Info {
            title,
            body,
            scroll,
        } => info_view(title, body, *scroll, width, body_cap, theme),
        Modal::CloseTabConfirm { selected } => close_tab_view(*selected, width, body_cap, theme),
        Modal::ExtensionUi {
            extension,
            document,
            controls,
            focus,
            scroll,
            ..
        } => super::extension_ui::extension_ui_view(
            super::extension_ui::ExtensionUiViewState {
                extension,
                document,
                controls,
                focus: *focus,
                scroll: *scroll,
            },
            width,
            body_cap,
            theme,
        ),
    }
}

fn line_with_style(text: String, style: Style) -> Line<'static> {
    Line::from(Span::styled(text, style))
}

fn wrap_text_line(text: &str, width: usize, style: Style) -> Vec<Line<'static>> {
    wrap_text(&sanitize_text(text), width.max(1))
        .into_iter()
        .map(|row| line_with_style(row, style))
        .collect()
}

const HINTS_APPROVAL: &str =
    "y approve · a always · n deny · ←/→ select · Enter confirm · Esc deny";
const HINTS_ASK_USER: &str =
    "↑/↓ choose · type for free text · Enter submit · Alt+Enter newline · Esc cancel";
const HINTS_PLAN: &str = "↑/↓ PgUp/PgDn scroll · Esc close";
const HINTS_INFO: &str = "↑/↓ PgUp/PgDn scroll · Esc/Enter close";
const HINTS_CLOSE_TAB: &str = "↑/↓ ←/→ choose · Enter confirm · Esc keep tab open";

fn approval_view(
    interaction: &PendingInteraction,
    selected: ApprovalChoice,
    width: usize,
    body_cap: usize,
    theme: &Theme,
) -> ModalView {
    let title = "Approve tool call".to_string();
    if body_cap == 0 {
        return ModalView {
            title,
            lines: Vec::new(),
            hints: HINTS_APPROVAL,
            cursor: None,
        };
    }
    let InteractionKind::ToolApproval {
        tool_name,
        arguments,
        reason,
        ..
    } = &interaction.kind
    else {
        return ModalView {
            title,
            lines: Vec::new(),
            hints: HINTS_APPROVAL,
            cursor: None,
        };
    };

    let mut header = Vec::new();
    let tool_line = Line::from(vec![
        Span::styled("tool: ", theme.dim),
        Span::styled(sanitize_inline(tool_name), theme.accent),
    ]);
    header.extend(wrap_line(tool_line, width.max(1)));
    if let Some(reason) = reason.as_deref() {
        let reason = reason.trim();
        if !reason.is_empty() {
            header.extend(wrap_text_line(
                &format!("reason: {}", sanitize_inline(reason)),
                width,
                theme.warning,
            ));
        }
    }
    let pretty = serde_json::to_string_pretty(arguments).unwrap_or_else(|_| "null".to_string());
    let json_lines: Vec<&str> = pretty.lines().collect();
    header.push(line_with_style("arguments:".to_string(), theme.dim));
    for line in json_lines.iter().take(MAX_BODY_LINES) {
        header.extend(wrap_text_line(line, width, theme.dim));
    }
    if json_lines.len() > MAX_BODY_LINES {
        header.push(line_with_style(
            format!("… ({} more lines)", json_lines.len() - MAX_BODY_LINES),
            theme.dim,
        ));
    }

    let choices = [
        (ApprovalChoice::Approve, "[ Approve ]"),
        (ApprovalChoice::ApproveAlways, "[ Always allow ]"),
        (ApprovalChoice::Deny, "[ Deny ]"),
    ];
    let mut button_spans = Vec::new();
    for (index, (choice, label)) in choices.into_iter().enumerate() {
        if index > 0 {
            button_spans.push(Span::raw("  "));
        }
        let style = if choice == selected {
            theme.selection
        } else {
            theme.base
        };
        button_spans.push(Span::styled(label, style));
    }
    let button_lines = wrap_line(Line::from(button_spans), width.max(1));

    let button_rows = button_lines.len().min(body_cap);
    let remaining = body_cap - button_rows;
    let header_budget = if remaining >= 2 {
        remaining - 1
    } else {
        remaining
    };
    let header_truncated = header.len() > header_budget;
    if header_truncated {
        header.truncate(header_budget.saturating_sub(1));
        if header_budget > 0 {
            header.push(line_with_style("…".to_string(), theme.dim));
        }
    }
    let mut lines = header;
    if !lines.is_empty() && lines.len() + button_rows < body_cap {
        lines.push(Line::default());
    }
    lines.extend(button_lines.into_iter().take(button_rows));
    lines.truncate(body_cap);
    ModalView {
        title,
        lines,
        hints: HINTS_APPROVAL,
        cursor: None,
    }
}

fn push_selectable_options(
    lines: &mut Vec<Line<'static>>,
    options: &[String],
    selected_option: Option<usize>,
    width: usize,
    theme: &Theme,
) {
    for (index, option) in options.iter().enumerate() {
        let selected = selected_option == Some(index);
        let marker = if selected { "› " } else { "  " };
        let text = format!("{marker}[{}] {}", index + 1, sanitize_inline(option));
        if selected {
            let truncated = truncate_with_ellipsis(&text, width);
            let used = display_width(&truncated);
            let mut spans = vec![Span::styled(truncated, theme.selection)];
            if used < width {
                spans.push(Span::styled(" ".repeat(width - used), theme.selection));
            }
            lines.push(Line::from(spans));
        } else {
            lines.push(line_with_style(
                truncate_with_ellipsis(&text, width),
                theme.dim,
            ));
        }
    }
    if selected_option.is_none() {
        lines.push(line_with_style(
            truncate_with_ellipsis("typing switches to free text", width),
            theme.dim,
        ));
    }
}

fn ask_user_view(
    interaction: &PendingInteraction,
    composer: &Composer,
    selected_option: Option<usize>,
    width: usize,
    body_cap: usize,
    theme: &Theme,
) -> ModalView {
    let title = "Input requested".to_string();
    let mut lines = Vec::new();
    let mut cursor = None;
    if body_cap == 0 {
        return ModalView {
            title,
            lines,
            hints: HINTS_ASK_USER,
            cursor: None,
        };
    }
    let (prompt, options) = match &interaction.kind {
        InteractionKind::UserInput { prompt, options } => (prompt.as_str(), options.as_slice()),
        _ => ("", &[][..]),
    };
    let mut top = Vec::new();
    if !prompt.is_empty() {
        top.extend(wrap_text_line(prompt, width, theme.base));
    }
    if !options.is_empty() {
        push_selectable_options(&mut top, options, selected_option, width, theme);
    }

    let composer_cap = 4.min(body_cap.saturating_sub(1));
    if composer_cap == 0 {
        lines.extend(top.into_iter().take(body_cap));
    } else {
        let rendered = composer.render(width, theme);
        let (offset, rows) = composer_window(
            rendered.lines.len(),
            rendered.cursor_row as usize,
            composer_cap,
        );
        let reserved = 1 + rows;
        let top_budget = body_cap.saturating_sub(reserved);
        let top_truncated = top.len() > top_budget;
        if top_truncated {
            top.truncate(top_budget.saturating_sub(1));
            if top_budget > 0 {
                top.push(line_with_style("…".to_string(), theme.dim));
            }
        }
        lines.extend(top);
        lines.push(line_with_style("answer:".to_string(), theme.dim));
        let composer_row_start = lines.len();
        for line in rendered.lines.iter().skip(offset).take(rows) {
            lines.push(line.clone());
        }
        if selected_option.is_none() {
            let cursor_row = rendered.cursor_row as usize;
            if cursor_row >= offset && cursor_row < offset + rows {
                cursor = Some(CursorSpec {
                    row: composer_row_start + (cursor_row - offset),
                    col: rendered.cursor_col as usize,
                });
            }
        }
    }

    ModalView {
        title,
        lines,
        hints: HINTS_ASK_USER,
        cursor,
    }
}

fn scrollable_lines(
    text: &str,
    scroll: usize,
    width: usize,
    limit: usize,
    style: Style,
) -> Vec<Line<'static>> {
    if limit == 0 {
        return Vec::new();
    }
    let cleaned = sanitize_text(text);
    let groups: Vec<Vec<String>> = cleaned
        .split('\n')
        .map(|line| wrap_text(line, width.max(1)))
        .collect();
    let start = if groups.is_empty() {
        0
    } else {
        scroll.min(groups.len() - 1)
    };
    let mut out = Vec::new();
    'outer: for group in groups.iter().skip(start) {
        for row in group {
            if out.len() >= limit {
                break 'outer;
            }
            out.push(line_with_style(row.clone(), style));
        }
    }
    out
}

fn plan_view(
    contents: Option<&str>,
    scroll: usize,
    width: usize,
    body_cap: usize,
    theme: &Theme,
) -> ModalView {
    let lines = match contents {
        Some(text) => scrollable_lines(text, scroll, width, body_cap, theme.base),
        None if body_cap == 0 => Vec::new(),
        None => vec![line_with_style(
            truncate_with_ellipsis("(no plan yet)", width),
            theme.dim,
        )],
    };
    ModalView {
        title: "Plan".to_string(),
        lines,
        hints: HINTS_PLAN,
        cursor: None,
    }
}

fn info_view(
    title: &str,
    body: &str,
    scroll: usize,
    width: usize,
    body_cap: usize,
    theme: &Theme,
) -> ModalView {
    ModalView {
        title: title.to_string(),
        lines: scrollable_lines(body, scroll, width, body_cap, theme.base),
        hints: HINTS_INFO,
        cursor: None,
    }
}

fn close_tab_view(
    selected: CloseTabChoice,
    width: usize,
    body_cap: usize,
    theme: &Theme,
) -> ModalView {
    let title = "Close tab".to_string();
    let mut lines = Vec::new();
    if body_cap > 0 {
        lines.extend(wrap_text_line(
            "The session is running or compacting. Choose how to close this tab:",
            width,
            theme.base,
        ));
        let choices = [
            (
                CloseTabChoice::CancelRunAndClose,
                "Cancel run and close",
                "stop the active turn, then close the tab",
            ),
            (
                CloseTabChoice::LeaveRunning,
                "Leave running",
                "close the tab and keep the session running",
            ),
        ];
        for (choice, label, detail) in choices {
            let text = format!(
                "{} {label} - {detail}",
                if choice == selected { "›" } else { " " }
            );
            let style = if choice == selected {
                theme.selection
            } else {
                theme.dim
            };
            lines.push(line_with_style(
                truncate_with_ellipsis(&sanitize_inline(&text), width),
                style,
            ));
        }
        lines.truncate(body_cap);
    }
    ModalView {
        title,
        lines,
        hints: HINTS_CLOSE_TAB,
        cursor: None,
    }
}
