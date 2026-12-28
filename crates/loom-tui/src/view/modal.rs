//! Centered modal dialog composition and modal geometry.

use loom_app_client::{ApprovalReason, GrantScope, InteractionKind, PendingInteraction};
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
    crate::app::modal_outer_width(area.width as usize) as u16
}

/// Maximum modal height for an area: inset by one row top and bottom when
/// possible, with a floor of five rows, and never taller than the area.
pub(crate) fn modal_max_height(area: Rect) -> u16 {
    if area.height == 0 {
        return 0;
    }
    area.height.saturating_sub(2).max(5).min(area.height)
}

pub(crate) fn modal_rect_with_width(area: Rect, width: u16, desired_height: u16) -> Rect {
    if area.width == 0 || area.height == 0 {
        return Rect::new(area.x, area.y, 0, 0);
    }
    let width = width.max(1).min(area.width);
    let max_height = modal_max_height(area);
    let height = desired_height.max(1).min(max_height);
    let x = area.x + (area.width - width) / 2;
    let y = area.y + (area.height - height) / 2;
    Rect::new(x, y, width, height)
}

#[cfg(test)]
pub(crate) fn modal_rect(area: Rect, desired_height: u16) -> Rect {
    modal_rect_with_width(area, modal_width(area), desired_height)
}

/// Composed modal overlay lines, area, and cursor position.
pub(crate) struct ModalScene {
    pub area: Rect,
    pub lines: Vec<Line<'static>>,
    pub cursor: Option<Position>,
    pub extension_ui_scroll: Option<usize>,
    pub approval_scroll: Option<usize>,
    pub approval_cached_args: Option<(usize, Vec<String>)>,
}

/// Compose the topmost modal centered over `area`.
pub(crate) fn compose_modal(
    area: Rect,
    modal: &Modal,
    queue_position: Option<(usize, usize)>,
    approval_recorder: bool,
    theme: &Theme,
) -> Option<ModalScene> {
    let max_width = modal_width(area);
    let max_height = modal_max_height(area);
    if max_width == 0 || max_height == 0 {
        return None;
    }
    let width = match modal {
        Modal::PermissionModePicker {
            modes,
            descriptors,
            confirming,
            ..
        } => pickers::permission_mode_desired_width(
            modes,
            descriptors,
            *confirming,
            max_width as usize,
        ) as u16,
        _ => max_width,
    };
    let content_width = width.saturating_sub(4).max(1) as usize;
    let max_inner = max_height.saturating_sub(2);
    let hints_reserve = usize::from(max_inner >= 2);
    let body_cap = (max_inner as usize).saturating_sub(hints_reserve);

    let (view, extension_ui_scroll, approval_scroll, approval_cached_args) = build_modal(
        modal,
        queue_position,
        approval_recorder,
        content_width,
        body_cap,
        theme,
    );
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
    let rect = modal_rect_with_width(area, width, desired_height);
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
        extension_ui_scroll,
        approval_scroll,
        approval_cached_args,
    })
}

#[allow(clippy::type_complexity)]
fn build_modal(
    modal: &Modal,
    queue_position: Option<(usize, usize)>,
    approval_recorder: bool,
    width: usize,
    body_cap: usize,
    theme: &Theme,
) -> (
    ModalView,
    Option<usize>,
    Option<usize>,
    Option<(usize, Vec<String>)>,
) {
    let picker_area = pickers::PickerArea {
        width,
        body_cap,
        theme,
    };
    let view = match modal {
        Modal::Approval {
            interaction,
            selected,
            feedback,
            scroll,
            cached_args,
        } => {
            let (view, approval_scroll, approval_cached_args) = approval_view(
                interaction,
                *selected,
                feedback.as_ref(),
                *scroll,
                cached_args.as_ref(),
                approval_recorder,
                queue_position,
                width,
                body_cap,
                theme,
            );
            return (view, None, approval_scroll, approval_cached_args);
        }
        Modal::AskUser {
            interaction,
            composer,
            selected_option,
        } => ask_user_view(
            interaction,
            composer,
            *selected_option,
            queue_position,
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
            current_provider,
        } => pickers::model_picker_view(
            models,
            *selected,
            filter,
            current.as_deref(),
            current_provider.as_deref(),
            picker_area,
        ),
        Modal::ThinkingPicker {
            current,
            selected,
            options,
        } => pickers::thinking_picker_view(options, current.as_deref(), *selected, picker_area),
        Modal::PermissionModePicker {
            modes,
            descriptors,
            current,
            selected,
            confirming,
        } => pickers::permission_mode_picker_view(
            modes,
            descriptors,
            current.as_deref(),
            *selected,
            *confirming,
            picker_area,
        ),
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
        Modal::Info {
            title,
            body,
            scroll,
        } => info_view(title, body, *scroll, width, body_cap, theme),
        Modal::CloseTabConfirm { selected } => close_tab_view(*selected, width, body_cap, theme),
        Modal::Subsessions(state) => {
            super::subsession_modal::subsessions_modal_view(state, width, body_cap, theme)
        }
        Modal::Board(state) => super::board_modal::board_modal_view(state, width, body_cap, theme),
        Modal::Artifacts(state) => {
            super::artifact_modal::artifact_modal_view(state, width, body_cap, theme)
        }
        Modal::ExtensionUi {
            extension,
            document,
            controls,
            focus,
            scroll,
            follow_focus,
            submitting,
            error,
            ..
        } => {
            let (view, extension_ui_scroll) = super::extension_ui::extension_ui_view(
                super::extension_ui::ExtensionUiViewState {
                    extension,
                    document,
                    controls,
                    focus: *focus,
                    scroll: *scroll,
                    follow_focus: *follow_focus,
                    submitting: *submitting,
                    error: error.as_deref(),
                },
                width,
                body_cap,
                theme,
            );
            return (view, extension_ui_scroll, None, None);
        }
    };
    (view, None, None, None)
}

fn approval_arg_style(row: &str, theme: &Theme) -> Style {
    if row.starts_with('+') && !row.starts_with("+++") {
        theme.tool_diff_add
    } else if row.starts_with('-') && row != "---" && !row.starts_with("---") {
        theme.tool_diff_del
    } else if row.starts_with("$ ") || row.starts_with("path: ") {
        theme.base
    } else {
        theme.dim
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
    "y approve · a always · n deny · f note · ←/→ · ↑/↓ scroll · Enter/Esc";
const HINTS_APPROVAL_NO_ALWAYS: &str = "y approve · n deny · f note · ←/→ · ↑/↓ scroll · Enter/Esc";
const HINTS_APPROVAL_FEEDBACK: &str = "Enter deny with feedback · Esc back";
const HINTS_ASK_USER: &str =
    "↑/↓ choose · type for free text · Enter submit · Alt+Enter newline · Esc cancel";
const HINTS_INFO: &str = "↑/↓ PgUp/PgDn scroll · Esc/Enter close";
const HINTS_CLOSE_TAB: &str = "↑/↓ ←/→ choose · Enter confirm · Esc keep tab open";

fn title_with_queue(base: &str, queue_position: Option<(usize, usize)>) -> String {
    match queue_position {
        Some((current, total)) if total > 1 => format!("{base} ({current}/{total})"),
        _ => base.to_string(),
    }
}

fn format_approval_reason(reason: &ApprovalReason) -> String {
    match reason {
        ApprovalReason::PolicyRule { rule_id, source } => {
            format!("policy rule {rule_id} ({source})")
        }
        ApprovalReason::DangerousCommand { detail } => format!("dangerous command: {detail}"),
        ApprovalReason::WorkdirOutsideWorkspace { workdir } => {
            format!("workdir outside workspace: {workdir}")
        }
        ApprovalReason::ProtectedPath { path } => format!("protected path: {path}"),
        ApprovalReason::HookAsk { source } => format!("hook ask ({source})"),
        ApprovalReason::ToolRequested => "tool requested confirmation".to_string(),
        ApprovalReason::HostPolicy => "host policy".to_string(),
    }
}

fn format_grant_scope(scope: &GrantScope) -> String {
    match scope {
        GrantScope::Once => "once".to_string(),
        GrantScope::Session { key } => format!("session ({key})"),
        GrantScope::RuleAmendment { rule } => format!("rule: {rule}"),
        GrantScope::Persistent { rule, destination } => {
            format!("persistent ({destination}): {rule}")
        }
        GrantScope::Deny { rule: Some(rule) } => format!("deny: {rule}"),
        GrantScope::Deny { rule: None } => "deny".to_string(),
    }
}

fn format_remaining_timeout(ms: u64) -> String {
    if ms >= 1_000 && ms.is_multiple_of(1_000) {
        format!("{}s", ms / 1_000)
    } else if ms >= 1_000 {
        format!("{:.1}s", ms as f64 / 1_000.0)
    } else {
        format!("{ms}ms")
    }
}

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn approval_view(
    interaction: &PendingInteraction,
    selected: ApprovalChoice,
    feedback: Option<&Composer>,
    scroll: usize,
    cached_args: Option<&(usize, Vec<String>)>,
    approval_recorder: bool,
    queue_position: Option<(usize, usize)>,
    width: usize,
    body_cap: usize,
    theme: &Theme,
) -> (ModalView, Option<usize>, Option<(usize, Vec<String>)>) {
    let child_approval = crate::app::is_child_approval(interaction);
    let allow_always = crate::app::allow_always_enabled(interaction, approval_recorder);
    let base_title = if child_approval || interaction.source_label.is_some() {
        let source = interaction
            .source_label
            .as_deref()
            .map(sanitize_inline)
            .filter(|s| !s.trim().is_empty());
        let child_id = interaction
            .session_id
            .as_deref()
            .map(sanitize_inline)
            .filter(|s| !s.trim().is_empty());
        match (source, child_id) {
            (Some(label), Some(id)) if label != id => format!("Approve tool call [{label} / {id}]"),
            (Some(label), _) => format!("Approve tool call [{label}]"),
            (None, Some(id)) => format!("Approve tool call [{id}]"),
            (None, None) => "Approve tool call".to_string(),
        }
    } else {
        "Approve tool call".to_string()
    };
    let title = title_with_queue(&base_title, queue_position);
    let hints = if feedback.is_some() {
        HINTS_APPROVAL_FEEDBACK
    } else if !allow_always {
        HINTS_APPROVAL_NO_ALWAYS
    } else {
        HINTS_APPROVAL
    };
    if body_cap == 0 {
        return (
            ModalView {
                title,
                lines: Vec::new(),
                hints,
                cursor: None,
            },
            None,
            None,
        );
    }
    let InteractionKind::ToolApproval {
        tool_name, reason, ..
    } = &interaction.kind
    else {
        return (
            ModalView {
                title,
                lines: Vec::new(),
                hints,
                cursor: None,
            },
            None,
            None,
        );
    };

    let mut header = Vec::new();
    let tool_line = Line::from(vec![
        Span::styled("tool: ", theme.dim),
        Span::styled(sanitize_inline(tool_name), theme.accent),
    ]);
    header.extend(wrap_line(tool_line, width.max(1)));
    let structured_reason = interaction.reason.as_ref().map(format_approval_reason);
    let legacy_reason = reason.as_deref().map(str::trim).filter(|r| !r.is_empty());
    if let Some(text) = structured_reason {
        header.extend(wrap_text_line(
            &format!("reason: {}", sanitize_inline(&text)),
            width,
            theme.warning,
        ));
    } else if let Some(text) = legacy_reason {
        header.extend(wrap_text_line(
            &format!("reason: {}", sanitize_inline(text)),
            width,
            theme.warning,
        ));
    }
    if let Some(timeout_ms) = interaction.remaining_timeout_ms {
        header.extend(wrap_text_line(
            &format!("timeout: {}", format_remaining_timeout(timeout_ms)),
            width,
            theme.dim,
        ));
    }
    if !interaction.suggestions.is_empty() {
        header.push(line_with_style("suggestions:".to_string(), theme.dim));
        for suggestion in &interaction.suggestions {
            header.extend(wrap_text_line(
                &format!("  - {}", sanitize_inline(suggestion)),
                width,
                theme.base,
            ));
        }
    }
    if !interaction.scope_options.is_empty() {
        let scopes: Vec<String> = interaction
            .scope_options
            .iter()
            .map(format_grant_scope)
            .collect();
        header.extend(wrap_text_line(
            &format!("scopes: {}", sanitize_inline(&scopes.join(", "))),
            width,
            theme.dim,
        ));
    }

    let mut footer_lines = Vec::new();
    let mut cursor = None;
    if let Some(composer) = feedback {
        let rendered = composer.render(width, theme);
        let (offset, rows) = composer_window(
            rendered.lines.len(),
            rendered.cursor_row as usize,
            2.min(body_cap.saturating_sub(1)).max(1),
        );
        footer_lines.push(line_with_style("deny feedback:".to_string(), theme.warning));
        let composer_start = footer_lines.len();
        for line in rendered.lines.iter().skip(offset).take(rows) {
            footer_lines.push(line.clone());
        }
        let cursor_row = rendered.cursor_row as usize;
        if cursor_row >= offset && cursor_row < offset + rows {
            cursor = Some(CursorSpec {
                row: composer_start + (cursor_row - offset),
                col: rendered.cursor_col as usize,
            });
        }
    } else {
        let choices: &[(ApprovalChoice, &str)] = if !allow_always {
            &[
                (ApprovalChoice::Approve, "[ Approve ]"),
                (ApprovalChoice::Deny, "[ Deny ]"),
            ]
        } else {
            &[
                (ApprovalChoice::Approve, "[ Approve ]"),
                (ApprovalChoice::ApproveAlways, "[ Always allow ]"),
                (ApprovalChoice::Deny, "[ Deny ]"),
            ]
        };
        let mut button_spans = Vec::new();
        for (index, &(choice, label)) in choices.iter().enumerate() {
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
        footer_lines = wrap_line(Line::from(button_spans), width.max(1));
    }

    let wrap_width = width.max(1);
    let mut new_cached_args: Option<(usize, Vec<String>)> = None;
    let arg_lines: &[String] = match cached_args {
        Some((cached_width, lines)) if *cached_width == wrap_width => lines.as_slice(),
        _ => {
            let formatted = crate::app::format_approval_arg_lines(interaction, wrap_width);
            &new_cached_args.insert((wrap_width, formatted)).1
        }
    };
    let total_args = arg_lines.len();
    let footer_rows = footer_lines.len().min(body_cap);
    let remaining = body_cap - footer_rows;
    let header_budget = if remaining >= 2 {
        remaining - 1
    } else {
        remaining
    };
    let mut lines = header;
    let mut approval_scroll = None;
    if lines.len() >= header_budget {
        if lines.len() > header_budget {
            lines.truncate(header_budget.saturating_sub(1));
            if header_budget > 0 {
                lines.push(line_with_style("…".to_string(), theme.dim));
            }
        }
    } else {
        let available_for_args = header_budget - lines.len();
        if available_for_args == 1 {
            lines.push(line_with_style("…".to_string(), theme.dim));
        } else {
            let arg_window = available_for_args - 1;
            if total_args > arg_window {
                let max_scroll = total_args.saturating_sub(arg_window);
                let start = scroll.min(max_scroll);
                let end = (start + arg_window).min(total_args);
                approval_scroll = Some(start);
                lines.push(line_with_style(
                    truncate_with_ellipsis(
                        &format!("arguments (lines {}-{} of {total_args}):", start + 1, end),
                        width,
                    ),
                    theme.dim,
                ));
                for row in arg_lines.iter().skip(start).take(arg_window) {
                    lines.push(line_with_style(row.clone(), approval_arg_style(row, theme)));
                }
            } else {
                approval_scroll = Some(0);
                lines.push(line_with_style("arguments:".to_string(), theme.dim));
                for row in arg_lines {
                    lines.push(line_with_style(row.clone(), approval_arg_style(row, theme)));
                }
            }
        }
    }
    let spacer = usize::from(!lines.is_empty() && lines.len() + footer_rows < body_cap);
    if spacer == 1 {
        lines.push(Line::default());
    }
    if let Some(ref mut spec) = cursor {
        spec.row += lines.len();
    }
    lines.extend(footer_lines.into_iter().take(footer_rows));
    lines.truncate(body_cap);
    (
        ModalView {
            title,
            lines,
            hints,
            cursor,
        },
        approval_scroll,
        new_cached_args,
    )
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
    queue_position: Option<(usize, usize)>,
    width: usize,
    body_cap: usize,
    theme: &Theme,
) -> ModalView {
    let title = title_with_queue("Input requested", queue_position);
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
    let rows: Vec<String> = cleaned
        .split('\n')
        .flat_map(|line| wrap_text(line, width.max(1)))
        .collect();
    if rows.is_empty() {
        return Vec::new();
    }
    let start = scroll.min(rows.len() - 1);
    rows.into_iter()
        .skip(start)
        .take(limit)
        .map(|row| line_with_style(row, style))
        .collect()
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
