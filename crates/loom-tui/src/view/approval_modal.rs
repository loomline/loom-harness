//! Rendering for `Modal::Approval` dialogs.

use loom_app_client::{ApprovalReason, GrantScope, InteractionKind, PendingInteraction};
use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::app::ApprovalChoice;
use crate::editor::Composer;
use crate::theme::Theme;
use crate::tool::ToolRendererRegistry;
use crate::width::{truncate_with_ellipsis, wrap_line};

use super::composer::composer_window;
use super::format::sanitize_inline;
use super::modal::{
    CursorSpec, ModalRenderOutput, ModalRenderSync, ModalView, line_with_style, title_with_queue,
    wrap_text_line,
};

const HINTS_APPROVAL: &str =
    "y approve · a always · n deny · f note · ←/→ · ↑/↓ scroll · Enter/Esc";
const HINTS_APPROVAL_NO_ALWAYS: &str = "y approve · n deny · f note · ←/→ · ↑/↓ scroll · Enter/Esc";
const HINTS_APPROVAL_CHILD: &str =
    "y approve · p panel · m minimize · n deny · f note · ↑/↓ scroll · Enter/Esc";
const HINTS_APPROVAL_GUARD: &str = "wait 1s before confirming · n/Esc deny · ↑/↓ scroll";
const HINTS_APPROVAL_FEEDBACK: &str = "Enter deny with feedback · Esc back";

/// Borrowed state needed to render an approval modal.
pub(super) struct ApprovalViewArgs<'a> {
    pub interaction: &'a PendingInteraction,
    pub selected: ApprovalChoice,
    pub selected_scope: usize,
    pub feedback: Option<&'a Composer>,
    pub scroll: usize,
    pub cached_args: Option<&'a (usize, Vec<String>)>,
    pub guard_active: bool,
    pub approval_recorder: bool,
    pub quick_switch_label: Option<&'a str>,
    pub tool_renderers: &'a ToolRendererRegistry,
    pub queue_position: Option<(usize, usize)>,
}

fn approval_arg_style(row: &str, theme: &Theme) -> Style {
    if row.starts_with("$ ") || row.starts_with("path: ") {
        theme.base
    } else {
        theme.dim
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

pub(super) fn approval_view(
    args: ApprovalViewArgs<'_>,
    width: usize,
    body_cap: usize,
    theme: &Theme,
) -> ModalRenderOutput {
    let ApprovalViewArgs {
        interaction,
        selected,
        selected_scope,
        feedback,
        scroll,
        cached_args,
        guard_active,
        approval_recorder,
        quick_switch_label,
        tool_renderers,
        queue_position,
    } = args;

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
        return ModalRenderOutput::plain(ModalView {
            title,
            lines: Vec::new(),
            hints,
            cursor: None,
        });
    }
    let InteractionKind::ToolApproval {
        tool_name,
        arguments,
        reason,
        ..
    } = &interaction.kind
    else {
        return ModalRenderOutput::plain(ModalView {
            title,
            lines: Vec::new(),
            hints,
            cursor: None,
        });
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
    ModalRenderOutput {
        view: ModalView {
            title,
            lines,
            hints,
            cursor,
        },
        sync: ModalRenderSync::Approval {
            scroll: approval_scroll,
            cached_args: new_cached_args,
        },
    }
}
