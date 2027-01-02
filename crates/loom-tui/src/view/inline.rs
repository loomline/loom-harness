//! Inline-mode live region composition.
//!
//! The inline renderer keeps only uncommitted rows plus the bottom chrome in a
//! bounded live region; finalized rows are emitted to native scrollback by the
//! terminal session. This module composes that live region into a ratatui
//! buffer, reusing the same regions and overlays as the fullscreen scene.

use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::text::Line;
use ratatui::widgets::{Block, Clear, Paragraph, Widget};

use loom_app_client::UiSlot;

use crate::app::AppState;
use crate::theme::Theme;

use super::agent_strip::{agent_strip_lines, agent_strip_row_count};
use super::chrome::box_inner;
use super::command_complete::compose_command_complete_palette;
use super::composer::{
    attachments_line, composer_border_for_width, composer_window, compute_layout_with_queue,
};
use super::file_palette::{compose_file_palette, popup_rows as file_popup_rows};
use super::footer::footer_line_with_composer_layout;
use super::modal::{ModalRenderContext, compose_modal_with_quick_switch};
use super::palette::{MAX_VISIBLE_ROWS as PALETTE_MAX_VISIBLE_ROWS, compose_palette};
use super::queued_inputs::{queued_inputs_lines, queued_inputs_row_count};
use super::side_panel::{compose_side_panel, panel_desired_rows, split_transcript};
use super::tab_bar::{tab_bar_line, tab_bar_visible};

/// Maximum height reserved for modal dialogs in the inline live region.
const MODAL_LIVE_MIN_HEIGHT: u16 = 16;

/// Composed live region ready for ANSI serialization.
pub(crate) struct InlineLive {
    pub buffer: Buffer,
    pub height: u16,
    /// Cursor position relative to the live layer, or `None` when hidden.
    pub cursor: Option<Position>,
}

/// Compose the bounded inline live region for `state`.
///
/// `committed_cells` is the number of leading cells already emitted to native
/// scrollback and `has_previous_content` says whether any committed cell drew
/// rows (so a separator precedes the first live cell). The region is bounded
/// by `max_height` (the terminal height) and grows to fit live content, modal
/// dialogs, or the command palette as needed.
pub(crate) fn compose_inline_live(
    state: &mut AppState,
    committed_cells: usize,
    has_previous_content: bool,
    width: u16,
    max_height: u16,
    theme: &Theme,
) -> InlineLive {
    state.set_viewport(width as usize, max_height as usize);
    if width == 0 || max_height == 0 {
        state.record_transcript_view(0, 0, 0, 0, Vec::new());
        state.record_side_panel_view(None);
        return InlineLive {
            buffer: Buffer::empty(Rect::new(0, 0, width, max_height)),
            height: 0,
            cursor: None,
        };
    }

    let composer_render = super::composer::render_composer(state, state.composer_width(), theme);
    let composer_lines = composer_render.lines.len();
    let header_line =
        super::ui_descriptors::slot_line(state, UiSlot::Header, width as usize, theme);
    let capsule_line = super::subsessions::status_capsule_line(state, width as usize, theme);
    let widget_line =
        super::ui_descriptors::slot_line(state, UiSlot::Widget, width as usize, theme);
    let status_line =
        super::ui_descriptors::slot_line(state, UiSlot::Status, width as usize, theme);
    let toast_line = super::ui_descriptors::slot_line(state, UiSlot::Toast, width as usize, theme);
    let descriptor_rows = u16::from(header_line.is_some())
        + u16::from(capsule_line.is_some())
        + u16::from(widget_line.is_some())
        + u16::from(status_line.is_some())
        + u16::from(toast_line.is_some());
    let has_attachments = !state.attachments.is_empty();
    let has_tab_bar = tab_bar_visible(state);
    let strip_rows = agent_strip_row_count(state);
    let options = state.render_options();
    let (main_shape, side_shape) =
        split_transcript(Rect::new(0, 0, width, 1), state.side_panel.is_some());
    let total = state.transcript.remaining_total_rows(
        committed_cells,
        has_previous_content,
        main_shape.width as usize,
        theme,
        options,
    );
    let side_total = side_shape
        .map(|side| panel_desired_rows(state, side.width, theme, options))
        .unwrap_or(0);
    let modal_open = !state.modals.is_empty();
    let mut modal_scene_opt = None;
    let mut modal_dock_height = 0u16;
    if modal_open {
        let chrome_below = u16::from(max_height >= 1) + strip_rows as u16;
        let tab_rows = u16::from(has_tab_bar && max_height > descriptor_rows + chrome_below);
        let max_modal_h = max_height.saturating_sub(descriptor_rows + chrome_below + tab_rows);
        if max_modal_h > 0 {
            let dock_bounds = Rect::new(0, 0, width, max_modal_h);
            if let Some(modal) = state.modals.top()
                && let Some(ms) = compose_modal_with_quick_switch(
                    dock_bounds,
                    modal,
                    ModalRenderContext {
                        queue_position: modal.interaction().and_then(|interaction| {
                            state.interaction_queue_position(&interaction.id)
                        }),
                        approval_recorder: state.capabilities.approval_recorder,
                        quick_switch_label: modal
                            .interaction()
                            .and_then(|interaction| {
                                crate::app::permission_modes::quick_switch_target(
                                    &state.capabilities,
                                    state.info.permission_mode.as_deref(),
                                    interaction,
                                )
                            })
                            .map(|desc| desc.label.as_deref().unwrap_or(desc.id.as_str())),
                        tool_renderers: state.transcript.tool_renderers(),
                        theme,
                    },
                )
            {
                modal_dock_height = ms.area.height;
                modal_scene_opt = Some(ms);
            }
        }
    }
    let eff_composer_lines = if modal_dock_height > 0 {
        0
    } else {
        composer_lines
    };
    let above_lines = if modal_dock_height > 0 {
        Vec::new()
    } else {
        super::ui_descriptors::slot_lines(
            state,
            UiSlot::AboveEditor,
            width as usize,
            super::ui_descriptors::MAX_WIDGET_SLOT_LINES,
            theme,
        )
    };
    let below_lines = if modal_dock_height > 0 {
        Vec::new()
    } else {
        super::ui_descriptors::slot_lines(
            state,
            UiSlot::BelowEditor,
            width as usize,
            super::ui_descriptors::MAX_WIDGET_SLOT_LINES,
            theme,
        )
    };
    let queued_rows = if modal_dock_height > 0 {
        0
    } else {
        queued_inputs_row_count(state, max_height)
    };
    let total_above_rows = queued_rows + above_lines.len();
    let below_editor_rows = below_lines.len();
    let palette_active = !modal_open && !state.palette.matches().is_empty();
    let palette_height = if palette_active {
        (state.palette.matches().len().min(PALETTE_MAX_VISIBLE_ROWS) + 2) as u16
    } else {
        0
    };
    let file_palette_active = !modal_open && !palette_active && state.file_search.is_open();
    let file_palette_height = if file_palette_active {
        (file_popup_rows(state).min(PALETTE_MAX_VISIBLE_ROWS) + 2) as u16
    } else {
        0
    };
    let cmd_complete_active = !modal_open
        && !palette_active
        && !file_palette_active
        && state.command_completion.is_open()
        && !state.command_completion.items().is_empty();
    let cmd_complete_height = if cmd_complete_active {
        (state
            .command_completion
            .items()
            .len()
            .min(PALETTE_MAX_VISIBLE_ROWS)
            + 2) as u16
    } else {
        0
    };

    let show_welcome = super::welcome::should_show_welcome(state);
    let welcome_diag_line = show_welcome
        .then(|| {
            let diag_count = state.warning_or_error_diagnostic_count();
            (diag_count > 0).then(|| {
                let noun = if diag_count == 1 {
                    "warning"
                } else {
                    "warnings"
                };
                Line::from(ratatui::text::Span::styled(
                    format!("⚠ {diag_count} {noun} — run /diagnostics to inspect"),
                    theme.warning,
                ))
            })
        })
        .flatten();
    let welcome_lines = if show_welcome {
        state
            .welcome
            .as_ref()
            .map(|spec| {
                let mut lines = super::welcome::compose_welcome_block(
                    spec,
                    main_shape.width as usize,
                    max_height as usize,
                    theme,
                    super::welcome::env_allows_color(),
                );
                if let Some(summary) = &welcome_diag_line
                    && !lines.is_empty()
                {
                    lines.push(Line::default());
                    lines.push(summary.clone());
                }
                lines
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let welcome_rows = if welcome_lines.is_empty() {
        0
    } else {
        welcome_lines.len() + usize::from(total > 0)
    };
    let mut live_height = max_height;
    for _ in 0..4 {
        let content_top = descriptor_rows.min(live_height);
        let body = Rect::new(0, content_top, width, live_height - content_top);
        let layout = compute_layout_with_queue(
            body,
            has_attachments && modal_dock_height == 0,
            eff_composer_lines,
            has_tab_bar,
            strip_rows,
            below_editor_rows,
            total_above_rows,
        );
        let chrome = if modal_dock_height > 0 {
            descriptor_rows
                .saturating_add(u16::from(has_tab_bar))
                .saturating_add(strip_rows as u16)
                .saturating_add(u16::from(max_height >= 1))
                .saturating_add(modal_dock_height)
        } else {
            live_height.saturating_sub(layout.transcript.height)
        };
        let mut wanted_transcript = total
            .saturating_add(welcome_rows)
            .max(side_total)
            .min(max_height as usize) as u16;
        if palette_active {
            wanted_transcript = wanted_transcript.max(palette_height);
        }
        if file_palette_active {
            wanted_transcript = wanted_transcript.max(file_palette_height);
        }
        if cmd_complete_active {
            wanted_transcript = wanted_transcript.max(cmd_complete_height);
        }
        let wanted_transcript = wanted_transcript.min(max_height);
        let mut desired = chrome.saturating_add(wanted_transcript);
        if modal_open && modal_dock_height == 0 {
            desired = desired.max(MODAL_LIVE_MIN_HEIGHT.min(max_height));
        }
        let desired = desired.clamp(1, max_height);
        if desired == live_height {
            break;
        }
        live_height = desired;
    }

    let area = Rect::new(0, 0, width, live_height);
    let content_top = descriptor_rows.min(live_height);
    let body = Rect::new(0, content_top, width, live_height - content_top);
    let mut layout = compute_layout_with_queue(
        body,
        has_attachments && modal_dock_height == 0,
        eff_composer_lines,
        has_tab_bar,
        strip_rows,
        below_editor_rows,
        total_above_rows,
    );
    let mut above_editor_rect = None;
    if !above_lines.is_empty()
        && let Some(q_rect) = layout.queued_inputs
    {
        let a_h = (above_lines.len() as u16).min(q_rect.height);
        above_editor_rect = Some(Rect::new(q_rect.x, q_rect.y, q_rect.width, a_h));
        let rem = q_rect.height.saturating_sub(a_h);
        layout.queued_inputs =
            (rem > 0).then_some(Rect::new(q_rect.x, q_rect.y + a_h, q_rect.width, rem));
    }
    let mut modal_dock_y = None;
    if modal_dock_height > 0 {
        let bottom_chrome_top = layout
            .footer
            .or(layout.agent_strip)
            .map(|r| r.y)
            .unwrap_or(body.y + body.height);
        let tab_bottom = layout.tab_bar.map(|r| r.y + r.height).unwrap_or(body.y);
        let avail = bottom_chrome_top.saturating_sub(tab_bottom);
        if avail == 0 {
            modal_scene_opt = None;
        } else {
            let used = modal_dock_height.min(avail);
            let dock_y = bottom_chrome_top.saturating_sub(used);
            if let Some(ref mut ms) = modal_scene_opt {
                ms.area.height = used;
            }
            layout.composer = None;
            layout.queued_inputs = None;
            layout.attachments = None;
            layout.below_editor = None;
            layout.transcript = Rect::new(0, tab_bottom, width, dock_y.saturating_sub(tab_bottom));
            modal_dock_y = Some(dock_y);
        }
    }
    let (main_area, side_panel_area) =
        split_transcript(layout.transcript, state.side_panel.is_some());
    let mut rows = if main_area.height > 0 {
        state.transcript.render_live_rows(
            committed_cells,
            has_previous_content,
            main_area.width as usize,
            main_area.height as usize,
            theme,
            options,
        )
    } else {
        Vec::new()
    };
    super::search::highlight_rows(&mut rows, state, theme);
    let side_panel = side_panel_area.and_then(|rect| compose_side_panel(state, rect, theme));
    state.record_side_panel_view(side_panel.as_ref().map(|panel| panel.area));

    let mut buffer = Buffer::empty(area);
    Block::default().style(theme.base).render(area, &mut buffer);
    for (descriptor_top, line) in [
        header_line,
        widget_line,
        status_line,
        toast_line,
        capsule_line,
    ]
    .into_iter()
    .flatten()
    .enumerate()
    {
        let descriptor_top = descriptor_top as u16;
        if descriptor_top >= live_height {
            break;
        }
        Paragraph::new(vec![line])
            .style(theme.base)
            .render(Rect::new(0, descriptor_top, width, 1), &mut buffer);
    }
    if let Some(rect) = layout.tab_bar
        && let Some(line) = tab_bar_line(state, rect.width as usize, theme)
    {
        Paragraph::new(vec![line])
            .style(theme.base)
            .render(rect, &mut buffer);
    }
    if main_area.height > 0 {
        let mut combined: Vec<Line<'static>> = Vec::new();
        if !welcome_lines.is_empty() {
            combined.extend(welcome_lines);
            if !rows.is_empty() && combined.len() < main_area.height as usize {
                combined.push(Line::default());
            }
        }
        for row in rows {
            if combined.len() >= main_area.height as usize {
                break;
            }
            combined.push(row.line);
        }
        if !combined.is_empty() {
            Paragraph::new(combined)
                .style(theme.base)
                .render(main_area, &mut buffer);
        }
    }
    if let Some(panel) = side_panel {
        Paragraph::new(panel.separator.lines)
            .style(theme.base)
            .render(panel.separator.area, &mut buffer);
        Paragraph::new(panel.header.lines)
            .style(theme.base)
            .render(panel.header.area, &mut buffer);
        let lines: Vec<Line<'static>> = panel.rows.into_iter().map(|row| row.line).collect();
        Paragraph::new(lines)
            .style(theme.base)
            .render(panel.body, &mut buffer);
    }
    if let Some(rect) = above_editor_rect {
        let lines: Vec<_> = above_lines.into_iter().take(rect.height as usize).collect();
        if !lines.is_empty() {
            Paragraph::new(lines)
                .style(theme.base)
                .render(rect, &mut buffer);
        }
    }
    if let Some(rect) = layout.queued_inputs {
        let lines = queued_inputs_lines(state, rect.width as usize, max_height, theme);
        if !lines.is_empty() {
            Paragraph::new(lines)
                .style(theme.base)
                .render(rect, &mut buffer);
        }
    }
    if let Some(rect) = layout.attachments {
        let names: Vec<String> = state
            .attachments
            .iter()
            .map(|chip| chip.name.clone())
            .collect();
        let line = attachments_line(&names, rect.width as usize, theme);
        Paragraph::new(vec![line])
            .style(theme.base)
            .render(rect, &mut buffer);
    }
    let mut composer_cursor = None;
    let composer_visible = layout.composer.is_some();
    let mut composer_hidden_above = 0usize;
    if let Some(rect) = layout.composer {
        let inner = box_inner(rect);
        let mut inner_lines = Vec::new();
        if inner.width > 0 && inner.height > 0 {
            let cursor_row = composer_render.cursor_row as usize;
            let (offset, rows) = composer_window(
                composer_render.lines.len(),
                cursor_row,
                inner.height as usize,
            );
            composer_hidden_above = offset;
            if rows > 0 && offset < composer_render.lines.len() {
                let end = (offset + rows).min(composer_render.lines.len());
                inner_lines = composer_render.lines[offset..end].to_vec();
            }
            if !modal_open && cursor_row >= offset && cursor_row < offset + rows {
                let col = (composer_render.cursor_col as usize)
                    .min(inner.width.saturating_sub(1) as usize);
                composer_cursor = Some(Position::new(
                    inner.x + col as u16,
                    inner.y + (cursor_row - offset) as u16,
                ));
            }
        }
        let (border_style, left_title, right_title) =
            composer_border_for_width(state, theme, rect.width as usize, composer_hidden_above);
        let lines = super::chrome::framed_box_with_titles(
            rect,
            left_title.as_ref(),
            right_title.as_ref(),
            border_style,
            &inner_lines,
        );
        Paragraph::new(lines)
            .style(theme.base)
            .render(rect, &mut buffer);
    }
    if let Some(rect) = layout.below_editor {
        let lines: Vec<_> = below_lines.into_iter().take(rect.height as usize).collect();
        if !lines.is_empty() {
            Paragraph::new(lines)
                .style(theme.base)
                .render(rect, &mut buffer);
        }
    }
    let mut footer_cursor = None;
    if let Some(rect) = layout.footer {
        let width = rect.width as usize;
        let line = footer_line_with_composer_layout(
            state,
            width,
            composer_visible,
            composer_hidden_above,
            theme,
        );
        if state.history_search.is_active()
            && let Some(col) = super::footer::history_search_footer_cursor(state, width)
        {
            footer_cursor = Some(Position::new(rect.x + col as u16, rect.y));
        } else if state.search.is_active()
            && let Some(col) = super::search::search_footer_cursor(state, width)
        {
            footer_cursor = Some(Position::new(rect.x + col as u16, rect.y));
        }
        Paragraph::new(vec![line])
            .style(theme.base)
            .render(rect, &mut buffer);
    }
    if let Some(rect) = layout.agent_strip {
        let lines = agent_strip_lines(state, rect.width as usize, theme);
        Paragraph::new(lines)
            .style(theme.base)
            .render(rect, &mut buffer);
        state.record_agent_strip_rect(Some((rect.x, rect.y, rect.width, rect.height)));
    } else {
        state.record_agent_strip_rect(None);
    }
    let mut modal_cursor = None;
    if palette_active && let Some(palette) = compose_palette(area, layout.transcript, state, theme)
    {
        Clear.render(palette.area, &mut buffer);
        Paragraph::new(palette.lines)
            .style(theme.base)
            .render(palette.area, &mut buffer);
    }
    if cmd_complete_active
        && let Some(cmd_palette) =
            compose_command_complete_palette(area, layout.transcript, state, theme)
    {
        Clear.render(cmd_palette.area, &mut buffer);
        Paragraph::new(cmd_palette.lines)
            .style(theme.base)
            .render(cmd_palette.area, &mut buffer);
    }
    if file_palette_active
        && let Some(file_palette) = compose_file_palette(area, layout.transcript, state, theme)
    {
        Clear.render(file_palette.area, &mut buffer);
        Paragraph::new(file_palette.lines)
            .style(theme.base)
            .render(file_palette.area, &mut buffer);
    }
    if let Some(mut modal_scene) = modal_scene_opt {
        if let Some(dock_y) = modal_dock_y {
            let old_y = modal_scene.area.y;
            modal_scene.area.y = dock_y;
            if let Some(ref mut cur) = modal_scene.cursor {
                cur.y = cur.y.saturating_sub(old_y).saturating_add(dock_y);
            }
        }
        modal_cursor = modal_scene.cursor;
        modal_scene.sync.apply_to(state.modals.top_mut());
        Clear.render(modal_scene.area, &mut buffer);
        Paragraph::new(modal_scene.lines)
            .style(theme.base)
            .render(modal_scene.area, &mut buffer);
    }
    let cursor = if modal_open {
        modal_cursor
    } else if state.history_search.is_active() || state.search.is_active() {
        footer_cursor
    } else if state.agent_strip.focused {
        None
    } else {
        composer_cursor
    };
    InlineLive {
        buffer,
        height: live_height,
        cursor,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_app_client::{
        PermissionModeDescriptor, PermissionModeRisk, SessionInfo, SessionStatus, Snapshot,
    };

    #[test]
    fn inline_footer_accounts_for_composer_hidden_above_when_showing_permission_mode() {
        let mut state = AppState::from_snapshot(&Snapshot {
            session_id: "s-inline".to_string(),
            log_epoch: 1,
            seq: 0,
            commit_seq: Default::default(),
            writer_epoch: 0,
            branch_id: None,
            head: None,
            status: SessionStatus::Idle,
            pause_reason: None,
            resumable: false,
            subsession: None,
            subsessions: Vec::new(),
            active_turn: None,
            active_work: None,
            tasks: Vec::new(),
            info: {
                let mut info = SessionInfo::default();
                info.permission_mode = Some("danger".to_string());
                info
            },
            messages: Vec::new(),
            history_cursor: None,
            pending_interactions: Vec::new(),
            pending_ui_prompt_count: 0,
            pending_extension_ui: Vec::new(),
            usage: None,
            extension_states: Vec::new(),
            ui_descriptors: Vec::new(),
            ui_render_descriptors: Vec::new(),
            ui_resources: Vec::new(),
            themes: Vec::new(),
            queued_inputs: Vec::new(),
            diagnostics: Vec::new(),
        });
        state.capabilities.permission_mode_descriptors = vec![PermissionModeDescriptor {
            id: "danger".to_string(),
            label: Some("Danger".to_string()),
            risk: Some(PermissionModeRisk::High),
            ..Default::default()
        }];
        state.show_session_id = false;
        // Put enough lines in composer to scroll above (hidden_above > 0).
        let text = (0..12)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        state.composer.set_text(&text);

        let theme = Theme::dark();
        // Choose a width where `! Danger · high risk` fits without `↑ N more`
        // on the composer border, but is pushed off once `↑ N more` is shown.
        let mut target_width = None;
        for w in 16..=60 {
            let shows_without_hidden =
                super::super::composer::composer_shows_high_risk_badge(&state, &theme, w, 0);
            let shows_with_hidden =
                super::super::composer::composer_shows_high_risk_badge(&state, &theme, w, 6);
            if shows_without_hidden && !shows_with_hidden {
                target_width = Some(w as u16);
                break;
            }
        }
        let width = target_width.expect("found boundary width between hidden_above=0 and >0");
        let live = compose_inline_live(&mut state, 0, false, width, 24, &theme);
        let footer_y = live.height - 1;
        let footer_text: String = (0..width)
            .map(|x| live.buffer[(x, footer_y)].symbol())
            .collect();
        assert!(
            footer_text.contains("perm:"),
            "expected footer to keep perm: when composer border hides high-risk badge for ↑ N more, got {footer_text:?} (width={width})"
        );
    }
}
