//! Centered modal dialog composition and modal geometry.

use std::time::Instant;

use ratatui::layout::{Position, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::app::{CloseTabChoice, Modal};
use crate::theme::Theme;
use crate::tool::ToolRendererRegistry;
use crate::width::{sanitize_text, truncate_with_ellipsis, wrap_text};

use super::approval_modal::{ApprovalViewArgs, approval_view};
use super::chrome::{box_inner, framed_box};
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

/// Clamped scroll or cache feedback produced while rendering the active modal.
#[derive(Debug, Default)]
pub(crate) enum ModalRenderSync {
    #[default]
    None,
    ExtensionUiScroll(usize),
    Approval {
        scroll: Option<usize>,
        cached_args: Option<(usize, Vec<String>)>,
    },
    ArtifactPreview {
        scroll: usize,
        total_lines: usize,
    },
}

impl ModalRenderSync {
    /// Apply any clamped scroll offsets or cached argument lines back onto the
    /// topmost modal.
    pub(crate) fn apply_to(self, modal: Option<&mut Modal>) {
        match (self, modal) {
            (
                Self::ExtensionUiScroll(scroll),
                Some(Modal::ExtensionUi {
                    scroll: state_scroll,
                    ..
                }),
            ) => {
                *state_scroll = scroll;
            }
            (
                Self::Approval {
                    scroll,
                    cached_args,
                },
                Some(Modal::Approval {
                    scroll: state_scroll,
                    cached_args: state_cached_args,
                    ..
                }),
            ) => {
                if let Some(scroll) = scroll {
                    *state_scroll = scroll;
                }
                if let Some(cached_args) = cached_args {
                    *state_cached_args = Some(cached_args);
                }
            }
            (
                Self::ArtifactPreview {
                    scroll,
                    total_lines,
                },
                Some(Modal::Artifacts(artifacts)),
            ) => {
                artifacts.preview_scroll = scroll;
                artifacts.preview_rendered_lines = total_lines;
            }
            _ => {}
        }
    }
}

/// Output from a modal-specific builder combining view content and state sync.
pub(super) struct ModalRenderOutput {
    pub view: ModalView,
    pub sync: ModalRenderSync,
}

impl ModalRenderOutput {
    pub(super) fn plain(view: ModalView) -> Self {
        Self {
            view,
            sync: ModalRenderSync::None,
        }
    }
}

/// Shared render context passed into modal composition.
pub(crate) struct ModalRenderContext<'a> {
    pub queue_position: Option<(usize, usize)>,
    pub approval_recorder: bool,
    pub quick_switch_label: Option<&'a str>,
    pub tool_renderers: &'a ToolRendererRegistry,
    pub theme: &'a Theme,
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

/// Composed modal overlay lines, area, cursor position, and state sync.
pub(crate) struct ModalScene {
    pub area: Rect,
    pub lines: Vec<Line<'static>>,
    pub cursor: Option<Position>,
    pub sync: ModalRenderSync,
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
    ctx: ModalRenderContext<'_>,
) -> Option<ModalScene> {
    let (max_width, max_height) = floating_modal_bounds(area);
    compose_modal_with_bounds(area, max_width, max_height, modal, ctx)
}

/// Compose the topmost modal centered over `area`, optionally displaying a
/// quick-switch permission-mode hint inside standard approval modals.
pub(crate) fn compose_modal_with_quick_switch(
    area: Rect,
    modal: &Modal,
    ctx: ModalRenderContext<'_>,
) -> Option<ModalScene> {
    let max_width = modal_width(area);
    let max_height = modal_max_height(area);
    compose_modal_with_bounds(area, max_width, max_height, modal, ctx)
}

fn compose_modal_with_bounds(
    area: Rect,
    max_width: u16,
    max_height: u16,
    modal: &Modal,
    ctx: ModalRenderContext<'_>,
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
    let theme = ctx.theme;

    let ModalRenderOutput { view, sync } = build_modal(modal, &ctx, content_width, body_cap);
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
        sync,
    })
}

fn build_modal(
    modal: &Modal,
    ctx: &ModalRenderContext<'_>,
    width: usize,
    body_cap: usize,
) -> ModalRenderOutput {
    let theme = ctx.theme;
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
            return approval_view(
                ApprovalViewArgs {
                    interaction,
                    selected: *selected,
                    selected_scope: *selected_scope,
                    feedback: feedback.as_ref(),
                    scroll: *scroll,
                    cached_args: cached_args.as_ref(),
                    guard_active,
                    approval_recorder: ctx.approval_recorder,
                    quick_switch_label: ctx.quick_switch_label,
                    tool_renderers: ctx.tool_renderers,
                    queue_position: ctx.queue_position,
                },
                width,
                body_cap,
                theme,
            );
        }
        Modal::AskUser {
            interaction,
            composer,
            selected_option,
            multi_selected,
            wizard,
        } => super::ask_user::ask_user_view(
            super::ask_user::AskUserViewArgs {
                interaction,
                composer,
                selected_option: *selected_option,
                multi_selected,
                wizard: wizard.as_ref(),
                queue_position: ctx.queue_position,
            },
            width,
            body_cap,
            theme,
        ),
        Modal::SessionPicker {
            entries,
            loading,
            load_id: _,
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
            let sync = preview_sync.map_or(ModalRenderSync::None, |(scroll, total_lines)| {
                ModalRenderSync::ArtifactPreview {
                    scroll,
                    total_lines,
                }
            });
            return ModalRenderOutput { view, sync };
        }
        Modal::Diagnostics(state) => {
            super::diagnostics_modal::diagnostics_modal_view(state, width, body_cap, theme)
        }
        Modal::Settings(state) => {
            super::settings_modal::settings_modal_view(state, width, body_cap, theme)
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
            let sync = extension_ui_scroll
                .map_or(ModalRenderSync::None, ModalRenderSync::ExtensionUiScroll);
            return ModalRenderOutput { view, sync };
        }
    };
    ModalRenderOutput::plain(view)
}

pub(super) fn line_with_style(text: String, style: Style) -> Line<'static> {
    Line::from(Span::styled(text, style))
}

pub(super) fn wrap_text_line(text: &str, width: usize, style: Style) -> Vec<Line<'static>> {
    wrap_text(&sanitize_text(text), width.max(1))
        .into_iter()
        .map(|row| line_with_style(row, style))
        .collect()
}

const HINTS_INFO: &str = "↑/↓ PgUp/PgDn scroll · Esc/Enter close";
const HINTS_CLOSE_TAB: &str = "c close · l leave running · ↑/↓ Enter · Esc keep tab";

pub(super) fn title_with_queue(base: &str, queue_position: Option<(usize, usize)>) -> String {
    match queue_position {
        Some((current, total)) if total > 1 => format!("{base} ({current}/{total})"),
        _ => base.to_string(),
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
