//! Centered modal dialog composition and modal geometry.

use std::time::Instant;

use loom_app_client::{ApprovalReason, GrantScope, InteractionKind, PendingInteraction};
use ratatui::layout::{Position, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::app::{ApprovalChoice, CloseTabChoice, Modal};
use crate::editor::Composer;
use crate::theme::Theme;
use crate::tool::ToolRendererRegistry;
use crate::width::{sanitize_text, truncate_with_ellipsis, wrap_line, wrap_text};

use super::chrome::{box_inner, framed_box};
use super::composer::composer_window;
use super::format::sanitize_inline;
use super::pickers;
use super::tree;

/// Cursor position relative to the modal inner content area.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CursorSpec {
    pub row: usize,
    pub col: usize,
}

/// Content prepared by a modal-specific builder before clipping and layout.
pub(super) struct ModalView {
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

#[cfg(test)]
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
    pub artifact_preview_sync: Option<(usize, usize)>,
}

/// Outer `(max_width, max_height)` for a floating inspection overlay centered
/// over `area`. Uses up to 85% of viewport width/height and clamps cleanly on
/// small (`< 60×14`) terminals.
fn floating_modal_bounds(area: Rect) -> (u16, u16) {
    if area.width == 0 || area.height == 0 {
        return (0, 0);
    }
    let max_width = if area.width < 60 {
        area.width.saturating_sub(2).max(1).min(area.width)
    } else {
        ((u32::from(area.width) * 85) / 100)
            .max(20)
            .min(u32::from(area.width)) as u16
    };
    let max_height = if area.height < 14 {
        area.height.saturating_sub(1).max(1).min(area.height)
    } else {
        ((u32::from(area.height) * 85) / 100)
            .max(5)
            .min(u32::from(area.height)) as u16
    };
    (max_width, max_height)
}

/// Compose a read-only inspection modal as a centered floating overlay.
pub(crate) fn compose_floating_modal(
    area: Rect,
    modal: &Modal,
    queue_position: Option<(usize, usize)>,
    approval_recorder: bool,
    tool_renderers: &ToolRendererRegistry,
    theme: &Theme,
) -> Option<ModalScene> {
    let (max_width, max_height) = floating_modal_bounds(area);
    compose_modal_with_bounds(
        area,
        max_width,
        max_height,
        modal,
        queue_position,
        approval_recorder,
        None,
        tool_renderers,
        theme,
    )
}

/// Compose the topmost modal centered over `area`, optionally displaying a
/// quick-switch permission-mode hint inside standard approval modals.
pub(crate) fn compose_modal_with_quick_switch(
    area: Rect,
    modal: &Modal,
    queue_position: Option<(usize, usize)>,
    approval_recorder: bool,
    quick_switch_label: Option<&str>,
    tool_renderers: &ToolRendererRegistry,
    theme: &Theme,
) -> Option<ModalScene> {
    let max_width = modal_width(area);
    let max_height = modal_max_height(area);
    compose_modal_with_bounds(
        area,
        max_width,
        max_height,
        modal,
        queue_position,
        approval_recorder,
        quick_switch_label,
        tool_renderers,
        theme,
    )
}

#[allow(clippy::too_many_arguments)]
fn compose_modal_with_bounds(
    area: Rect,
    max_width: u16,
    max_height: u16,
    modal: &Modal,
    queue_position: Option<(usize, usize)>,
    approval_recorder: bool,
    quick_switch_label: Option<&str>,
    tool_renderers: &ToolRendererRegistry,
    theme: &Theme,
) -> Option<ModalScene> {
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

    let (view, extension_ui_scroll, approval_scroll, approval_cached_args, artifact_preview_sync) =
        build_modal(
            modal,
            queue_position,
            approval_recorder,
            quick_switch_label,
            tool_renderers,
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
    let clamped_height = desired_height.max(1).min(max_height);
    let rect_width = width.max(1).min(area.width);
    let rect_height = clamped_height.min(area.height);
    let rect = Rect::new(
        area.x + (area.width - rect_width) / 2,
        area.y + (area.height - rect_height) / 2,
        rect_width,
        rect_height,
    );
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
        artifact_preview_sync,
    })
}

#[allow(clippy::type_complexity, clippy::too_many_arguments)]
fn build_modal(
    modal: &Modal,
    queue_position: Option<(usize, usize)>,
    approval_recorder: bool,
    quick_switch_label: Option<&str>,
    tool_renderers: &ToolRendererRegistry,
    width: usize,
    body_cap: usize,
    theme: &Theme,
) -> (
    ModalView,
    Option<usize>,
    Option<usize>,
    Option<(usize, Vec<String>)>,
    Option<(usize, usize)>,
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
            selected_scope,
            feedback,
            scroll,
            cached_args,
            guard_until,
        } => {
            let guard_active = guard_until.is_some_and(|until| Instant::now() < until);
            let (view, approval_scroll, approval_cached_args) = approval_view(
                interaction,
                *selected,
                *selected_scope,
                feedback.as_ref(),
                *scroll,
                cached_args.as_ref(),
                guard_active,
                approval_recorder,
                quick_switch_label,
                tool_renderers,
                queue_position,
                width,
                body_cap,
                theme,
            );
            return (view, None, approval_scroll, approval_cached_args, None);
        }
        Modal::AskUser {
            interaction,
            composer,
            selected_option,
            multi_selected,
            wizard,
        } => super::ask_user::ask_user_view(
            interaction,
            composer,
            *selected_option,
            multi_selected,
            wizard.as_ref(),
            queue_position,
            width,
            body_cap,
            theme,
        ),
        Modal::SessionPicker {
            entries,
            loading,
            filter,
            selected,
            mode,
            current_session,
        } => pickers::session_picker_view(
            entries,
            *loading,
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
        Modal::ThemePicker {
            themes,
            selected,
            original_theme,
        } => pickers::theme_picker_view(themes, *selected, original_theme.as_deref(), picker_area),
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
            filter_mode,
            filter,
            searching,
            error,
        } => tree::tree_picker_view(
            tree::TreePickerView {
                tree: tree.as_ref(),
                selected: *selected,
                collapsed,
                filter_mode: *filter_mode,
                filter,
                searching: *searching,
                error: error.as_deref(),
            },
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
            let (view, preview_sync) =
                super::artifact_modal::artifact_modal_view(state, width, body_cap, theme);
            return (view, None, None, None, preview_sync);
        }
        Modal::Diagnostics(state) => {
            super::diagnostics_modal::diagnostics_modal_view(state, width, body_cap, theme)
        }
        Modal::ExtensionUi {
            extension,
            document,
            controls,
            focus,
            selected_action,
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
                    selected_action: *selected_action,
                    scroll: *scroll,
                    follow_focus: *follow_focus,
                    submitting: *submitting,
                    error: error.as_deref(),
                },
                width,
                body_cap,
                theme,
            );
            return (view, extension_ui_scroll, None, None, None);
        }
    };
    (view, None, None, None, None)
}

fn approval_arg_style(row: &str, theme: &Theme) -> Style {
    if row.starts_with("$ ") || row.starts_with("path: ") {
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
const HINTS_APPROVAL_CHILD: &str =
    "y approve · p panel · m minimize · n deny · f note · ↑/↓ scroll · Enter/Esc";
const HINTS_APPROVAL_GUARD: &str = "wait 1s before confirming · n/Esc deny · ↑/↓ scroll";
const HINTS_APPROVAL_FEEDBACK: &str = "Enter deny with feedback · Esc back";
const HINTS_INFO: &str = "↑/↓ PgUp/PgDn scroll · Esc/Enter close";
const HINTS_CLOSE_TAB: &str = "c close · l leave running · ↑/↓ Enter · Esc keep tab";

pub(super) fn title_with_queue(base: &str, queue_position: Option<(usize, usize)>) -> String {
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
        ApprovalReason::PolicyMessage { detail } => detail.clone(),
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
    crate::app::format_grant_scope_label(scope)
}

fn wrap_buttons(buttons: Vec<(&str, Style)>, width: usize) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let mut current: Vec<Span<'static>> = Vec::new();
    let mut used = 0usize;
    for (label, style) in buttons {
        let label_w = crate::width::display_width(label);
        let sep_w = if current.is_empty() { 0 } else { 2 };
        if !current.is_empty() && used + sep_w + label_w > width {
            lines.push(Line::from(std::mem::take(&mut current)));
            used = 0;
        }
        if !current.is_empty() {
            current.push(Span::raw("  "));
            used += 2;
        }
        current.push(Span::styled(label.to_string(), style));
        used += label_w;
    }
    if !current.is_empty() {
        lines.push(Line::from(current));
    }
    lines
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
    selected_scope: usize,
    feedback: Option<&Composer>,
    scroll: usize,
    cached_args: Option<&(usize, Vec<String>)>,
    guard_active: bool,
    approval_recorder: bool,
    quick_switch_label: Option<&str>,
    tool_renderers: &ToolRendererRegistry,
    queue_position: Option<(usize, usize)>,
    width: usize,
    body_cap: usize,
    theme: &Theme,
) -> (ModalView, Option<usize>, Option<(usize, Vec<String>)>) {
    let child_approval = crate::app::is_child_approval(interaction);
    let allow_always = crate::app::allow_always_enabled(interaction, approval_recorder);
    let scopes = crate::app::effective_scope_options(interaction, approval_recorder);
    let use_scopes = !scopes.is_empty();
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
    } else if guard_active {
        HINTS_APPROVAL_GUARD
    } else if child_approval {
        HINTS_APPROVAL_CHILD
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
        tool_name,
        arguments,
        reason,
        ..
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
    if let Some(scope_label) = interaction
        .execution_scope_label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        header.extend(wrap_text_line(
            &format!("scope: {}", sanitize_inline(scope_label)),
            width,
            theme.dim,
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
    if !scopes.is_empty() {
        let scope_labels: Vec<String> = scopes.iter().map(format_grant_scope).collect();
        header.extend(wrap_text_line(
            &format!("scopes: {}", sanitize_inline(&scope_labels.join(", "))),
            width,
            theme.dim,
        ));
    }
    let has_reusable_scope = scopes.iter().any(|s| {
        matches!(
            s,
            GrantScope::Session { .. }
                | GrantScope::Persistent { .. }
                | GrantScope::RuleAmendment { .. }
        )
    });
    if !has_reusable_scope
        && let Some(unavail) = interaction
            .always_allow_unavailable_reason
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        header.extend(wrap_text_line(&sanitize_inline(unavail), width, theme.dim));
    }
    if let Some(target_label) = quick_switch_label {
        header.extend(wrap_text_line(
            &format!("g: Switch to {} & allow", sanitize_inline(target_label)),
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
    } else if use_scopes {
        let has_deny = scopes.iter().any(|s| matches!(s, GrantScope::Deny { .. }));
        let mut labels: Vec<String> = scopes
            .iter()
            .map(|s| format!("[ {} ]", sanitize_inline(&format_grant_scope(s))))
            .collect();
        if !has_deny {
            labels.push("[ Deny ]".to_string());
        }
        let active = selected_scope.min(labels.len().saturating_sub(1));
        footer_lines = wrap_buttons(
            labels
                .iter()
                .enumerate()
                .map(|(index, label)| {
                    let style = if index == active {
                        theme.selection
                    } else {
                        theme.base
                    };
                    (label.as_str(), style)
                })
                .collect(),
            width.max(1),
        );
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
    let renderer_lines = tool_renderers
        .resolve(tool_name)
        .render_approval_args(tool_name, arguments, theme, wrap_width);
    let styled_args: Vec<Line<'static>> = if let Some(lines) = renderer_lines {
        lines
    } else {
        let arg_lines: &[String] = match cached_args {
            Some((cached_width, lines)) if *cached_width == wrap_width => lines.as_slice(),
            _ => {
                let formatted = crate::app::format_approval_arg_lines(interaction, wrap_width);
                &new_cached_args.insert((wrap_width, formatted)).1
            }
        };
        arg_lines
            .iter()
            .map(|row| line_with_style(row.clone(), approval_arg_style(row, theme)))
            .collect()
    };
    let total_args = styled_args.len();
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
                lines.extend(styled_args.into_iter().skip(start).take(arg_window));
            } else {
                approval_scroll = Some(0);
                lines.push(line_with_style("arguments:".to_string(), theme.dim));
                lines.extend(styled_args);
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
