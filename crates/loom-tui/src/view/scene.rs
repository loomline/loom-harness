//! Backend-neutral scene composed from application state.
//!
//! [`compose`] lays out the terminal view exactly once and returns styled lines
//! plus region areas, overlay ordering, cursor position, and transcript row
//! identity/finalization metadata. `render_frame` is a thin adapter that draws
//! this scene into a ratatui frame; an inline renderer can consume the same
//! scene without touching ratatui widgets.

use ratatui::layout::{Position, Rect};
use ratatui::style::Style;
use ratatui::text::Line;

use loom_app_client::UiSlot;

use crate::app::AppState;
use crate::theme::Theme;
use crate::transcript::TranscriptRow;

use super::agent_strip::{agent_strip_lines, agent_strip_row_count};
use super::chrome::{box_inner, framed_box_with_titles};
use super::command_complete::compose_command_complete_palette;
use super::composer::{
    attachments_line, composer_border_for_width, composer_window, compute_layout_with_queue,
};
use super::file_palette::compose_file_palette;
use super::footer::footer_line_with_composer_layout;
use super::modal::{ModalRenderContext, compose_floating_modal, compose_modal_with_quick_switch};
use super::palette::compose_palette;
use super::queued_inputs::{queued_inputs_lines, queued_inputs_row_count};
use super::side_panel::{compose_side_panel, split_transcript};
use super::tab_bar::{tab_bar_compose_with_hits, tab_bar_visible};

/// One full-screen scene ready for a backend to draw.
///
/// Regions use absolute terminal coordinates from the composed `area`. The
/// draw order is base fill, tab bar, transcript, side panel, above_editor,
/// queued_inputs, attachments, composer, below_editor, footer, agent_strip,
/// then `overlays` in vector order (later entries draw on top).
#[derive(Debug, Clone, PartialEq)]
pub struct Scene {
    /// Viewport rectangle the scene was composed for.
    pub area: Rect,
    /// Base style filling `area` before any region is drawn.
    pub base_style: Style,
    /// Optional header descriptor row at the top of the viewport.
    pub header: Option<SceneRegion>,
    /// Optional widget descriptor row below the header.
    pub ui_widget: Option<SceneRegion>,
    /// Optional status descriptor row.
    pub status: Option<SceneRegion>,
    /// Optional toast descriptor row.
    pub toast: Option<SceneRegion>,
    /// Optional subsession / read-only / child-approval status capsule row.
    pub capsule: Option<SceneRegion>,
    /// Optional shell tab bar row.
    pub tab_bar: Option<SceneRegion>,
    /// Transcript viewport and its rows.
    pub transcript: TranscriptScene,
    /// Optional empty-state welcome view drawn inside the transcript area when
    /// no transcript rows exist.
    pub welcome: Option<SceneRegion>,
    /// Optional read-only child-session side panel shown beside the transcript.
    pub side_panel: Option<SidePanelScene>,
    /// Optional preview of queued steer/follow-up inputs directly above the composer.
    pub queued_inputs: Option<SceneRegion>,
    /// Optional multi-line widget rows directly above the composer/queued inputs.
    pub above_editor: Option<SceneRegion>,
    /// Optional attachment summary row.
    pub attachments: Option<SceneRegion>,
    /// Optional bordered composer box.
    pub composer: Option<SceneRegion>,
    /// Optional multi-line widget rows directly between the composer and footer.
    pub below_editor: Option<SceneRegion>,
    /// Optional unified bottom vertical agent selector strip below the footer.
    pub agent_strip: Option<SceneRegion>,
    /// Optional footer status row directly above the agent strip.
    pub footer: Option<SceneRegion>,
    /// Popup overlays in draw order.
    pub overlays: Vec<SceneOverlay>,
    /// Absolute cursor position, or `None` when the cursor stays hidden.
    pub cursor: Option<Position>,
}

impl Scene {
    /// Return the first overlay of `kind`, if present.
    pub fn overlay(&self, kind: OverlayKind) -> Option<&SceneOverlay> {
        self.overlays.iter().find(|overlay| overlay.kind == kind)
    }
}

/// A rectangular region with styled lines rendered top to bottom.
#[derive(Debug, Clone, PartialEq)]
pub struct SceneRegion {
    /// Region area in scene coordinates.
    pub area: Rect,
    /// Styled lines occupying `area`.
    pub lines: Vec<Line<'static>>,
}

/// Transcript viewport lines plus scroll and inline-boundary metadata.
#[derive(Debug, Clone, PartialEq)]
pub struct TranscriptScene {
    /// Transcript viewport area.
    pub area: Rect,
    /// Visible rows from top to bottom.
    pub rows: Vec<TranscriptRow>,
    /// Top document row shown in the viewport.
    pub top: usize,
    /// Total document rows at the current width and render options.
    pub total_rows: usize,
    /// Whether the viewport is following the tail.
    pub following: bool,
    /// Whether new content arrived while scrolled away from the tail.
    pub has_unseen_output: bool,
}

impl TranscriptScene {
    /// Number of leading visible rows that are finalized and safe to commit.
    pub fn finalized_prefix_rows(&self) -> usize {
        self.rows.iter().take_while(|row| row.finalized).count()
    }

    /// Index of the first visible row that is still live, if any.
    pub fn first_live_row(&self) -> Option<usize> {
        self.rows.iter().position(|row| !row.finalized)
    }
}

/// Read-only child-session side panel region and its transcript rows.
#[derive(Debug, Clone, PartialEq)]
pub struct SidePanelScene {
    /// Full panel rectangle including the one-column separator at its left edge.
    pub area: Rect,
    /// Vertical separator column drawn at `area`'s left edge.
    pub separator: SceneRegion,
    /// Header row showing the child session id and close hint.
    pub header: SceneRegion,
    /// Transcript body region below the header.
    pub body: Rect,
    /// Visible read-only transcript rows, or a loading/error placeholder row.
    pub rows: Vec<TranscriptRow>,
}

/// Kind of popup overlay in the scene.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayKind {
    /// Slash-command palette.
    Palette,
    /// `@` file-search popup.
    FileSearch,
    /// Topmost modal dialog.
    Modal,
    /// Auto-hide transcript scrollbar rail.
    Scrollbar,
    /// Transient bottom-right flash notice (such as `"Copied!"`).
    Flash,
}

/// Overlay region drawn above the base regions.
#[derive(Debug, Clone, PartialEq)]
pub struct SceneOverlay {
    /// Which overlay produced this region.
    pub kind: OverlayKind,
    /// Overlay area in scene coordinates.
    pub area: Rect,
    /// Whether the backend must clear the area before drawing.
    pub clear: bool,
    /// Styled lines occupying `area`.
    pub lines: Vec<Line<'static>>,
}

/// Compose the complete terminal scene for `state` at `area`.
///
/// Updates the app viewport and transcript render cache exactly like
/// [`super::render_frame`]. A zero-sized area yields an empty scene.
pub fn compose(state: &mut AppState, area: Rect, theme: &Theme) -> Scene {
    state.set_viewport(area.width as usize, area.height as usize);
    if area.width == 0 || area.height == 0 {
        state.record_transcript_view(area.x, area.y, 0, 0, Vec::new());
        state.record_side_panel_view(None);
        state.record_tab_bar_view(None);
        state.scrollbar_rect = None;
        state.scrollbar_timer_armed = false;
        state.composer_text_rect = None;
        state.composer_scroll_offset = 0;
        return Scene {
            area,
            base_style: theme.base,
            header: None,
            ui_widget: None,
            status: None,
            toast: None,
            capsule: None,
            tab_bar: None,
            transcript: empty_transcript_scene(Rect::new(area.x, area.y, 0, 0), state),
            welcome: None,
            side_panel: None,
            queued_inputs: None,
            above_editor: None,
            attachments: None,
            composer: None,
            below_editor: None,
            agent_strip: None,
            footer: None,
            overlays: Vec::new(),
            cursor: None,
        };
    }

    let composer_render = super::composer::render_composer(state, state.composer_width(), theme);
    let mut body = area;
    let header =
        super::ui_descriptors::slot_line(state, UiSlot::Header, body.width as usize, theme)
            .and_then(|line| {
                if body.height == 0 {
                    return None;
                }
                let rect = Rect::new(body.x, body.y, body.width, 1);
                body.y = body.y.saturating_add(1);
                body.height = body.height.saturating_sub(1);
                Some(SceneRegion {
                    area: rect,
                    lines: vec![line],
                })
            });
    let ui_widget =
        super::ui_descriptors::slot_line(state, UiSlot::Widget, body.width as usize, theme)
            .and_then(|line| {
                if body.height == 0 {
                    return None;
                }
                let rect = Rect::new(body.x, body.y, body.width, 1);
                body.y = body.y.saturating_add(1);
                body.height = body.height.saturating_sub(1);
                Some(SceneRegion {
                    area: rect,
                    lines: vec![line],
                })
            });
    let mut take_descriptor_row = |slot| {
        super::ui_descriptors::slot_line(state, slot, body.width as usize, theme).and_then(|line| {
            if body.height == 0 {
                return None;
            }
            let rect = Rect::new(body.x, body.y, body.width, 1);
            body.y = body.y.saturating_add(1);
            body.height = body.height.saturating_sub(1);
            Some(SceneRegion {
                area: rect,
                lines: vec![line],
            })
        })
    };
    let status = take_descriptor_row(UiSlot::Status);
    let toast = take_descriptor_row(UiSlot::Toast);
    let capsule = super::subsessions::status_capsule_line(state, body.width as usize, theme)
        .and_then(|line| {
            if body.height == 0 {
                return None;
            }
            let rect = Rect::new(body.x, body.y, body.width, 1);
            body.y = body.y.saturating_add(1);
            body.height = body.height.saturating_sub(1);
            Some(SceneRegion {
                area: rect,
                lines: vec![line],
            })
        });
    let strip_rows = agent_strip_row_count(state);
    let modal_open = !state.modals.is_empty();
    let floating_modal = state
        .modals
        .top()
        .is_some_and(|modal| modal.is_floating_overlay());
    let mut modal_scene_opt = None;
    let mut modal_dock_height = 0u16;
    if modal_open && !floating_modal {
        let chrome_below = u16::from(body.height >= 1) + strip_rows as u16;
        let tab_rows = u16::from(tab_bar_visible(state) && body.height > chrome_below);
        let max_modal_h = body.height.saturating_sub(chrome_below + tab_rows);
        if max_modal_h > 0 {
            let dock_bounds = Rect::new(body.x, body.y, body.width, max_modal_h);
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
    let above_lines = if modal_dock_height > 0 {
        Vec::new()
    } else {
        super::ui_descriptors::slot_lines(
            state,
            UiSlot::AboveEditor,
            body.width as usize,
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
            body.width as usize,
            super::ui_descriptors::MAX_WIDGET_SLOT_LINES,
            theme,
        )
    };
    let queued_rows = if modal_dock_height > 0 {
        0
    } else {
        queued_inputs_row_count(state, area.height)
    };
    let mut layout = compute_layout_with_queue(
        body,
        !state.attachments.is_empty(),
        if modal_dock_height > 0 {
            0
        } else {
            composer_render.lines.len()
        },
        tab_bar_visible(state),
        strip_rows,
        below_lines.len(),
        queued_rows + above_lines.len(),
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
            layout.transcript = Rect::new(
                body.x,
                tab_bottom,
                body.width,
                dock_y.saturating_sub(tab_bottom),
            );
            modal_dock_y = Some(dock_y);
        }
    }
    let mut tab_bar_view = None;
    let tab_bar = layout.tab_bar.and_then(|rect| {
        tab_bar_compose_with_hits(state, rect.x, rect.width as usize, theme).map(|(line, spans)| {
            tab_bar_view = Some(crate::app::TabBarHitMap {
                x: rect.x,
                y: rect.y,
                width: rect.width,
                spans,
            });
            SceneRegion {
                area: rect,
                lines: vec![line],
            }
        })
    });
    state.record_tab_bar_view(tab_bar_view);

    let (transcript_area, side_panel_area) =
        split_transcript(layout.transcript, state.side_panel.is_some());
    let transcript = if transcript_area.height > 0 {
        let width = transcript_area.width as usize;
        let height = transcript_area.height as usize;
        let options = state.render_options();
        let mut rows = state.transcript.render_rows(width, height, theme, options);
        super::search::highlight_rows(&mut rows, state, theme);
        super::selection::highlight_rows(&mut rows, state, theme);
        if state.history_loading && height > 0 {
            let spinner = super::format::spinner_frame(state.spinner_tick);
            let loading_line = Line::from(ratatui::text::Span::styled(
                format!("{spinner} loading older history…"),
                theme.dim,
            ));
            rows.insert(
                0,
                TranscriptRow {
                    line: loading_line,
                    cell_id: None,
                    line_index: None,
                    document_row: 0,
                    finalized: true,
                },
            );
            rows.truncate(height);
        }
        state.record_transcript_view(
            transcript_area.x,
            transcript_area.y,
            transcript_area.width,
            transcript_area.height,
            rows.clone(),
        );
        TranscriptScene {
            area: transcript_area,
            rows,
            top: state.transcript.viewport_offset(),
            total_rows: state.transcript.viewport_total(),
            following: state.transcript.is_following(),
            has_unseen_output: state.transcript.has_unseen_output(),
        }
    } else {
        state.record_transcript_view(
            transcript_area.x,
            transcript_area.y,
            transcript_area.width,
            0,
            Vec::new(),
        );
        empty_transcript_scene(transcript_area, state)
    };
    let now = std::time::Instant::now();
    let mut overlays = Vec::new();
    let viewport_rows = transcript.area.height as usize;
    let scrollable = transcript.total_rows > viewport_rows
        && transcript.area.width >= 2
        && transcript.area.height >= 1;
    let scrollbar_rect = scrollable.then(|| {
        Rect::new(
            transcript.area.x + transcript.area.width - 1,
            transcript.area.y,
            1,
            transcript.area.height,
        )
    });
    state.scrollbar_rect = scrollbar_rect;
    state.scrollbar_timer_armed = false;
    if let Some(sb_rect) = scrollbar_rect
        && state.is_scrollbar_visible(now)
    {
        let lines = super::chrome::render_scrollbar_column(
            sb_rect,
            transcript.total_rows,
            viewport_rows,
            transcript.top,
            state.scrollbar_hover || state.scrollbar_dragging,
            theme,
        );
        if !lines.is_empty() {
            state.scrollbar_timer_armed =
                !state.always_show_scrollbar && !state.scrollbar_hover && !state.scrollbar_dragging;
            overlays.push(SceneOverlay {
                kind: OverlayKind::Scrollbar,
                area: sb_rect,
                clear: false,
                lines,
            });
        }
    }
    let mut palette_shown = false;
    if !modal_open && let Some(palette) = compose_palette(area, layout.transcript, state, theme) {
        palette_shown = true;
        overlays.push(SceneOverlay {
            kind: OverlayKind::Palette,
            area: palette.area,
            clear: true,
            lines: palette.lines,
        });
    }
    if !modal_open
        && !palette_shown
        && let Some(cmd_palette) =
            compose_command_complete_palette(area, layout.transcript, state, theme)
    {
        palette_shown = true;
        overlays.push(SceneOverlay {
            kind: OverlayKind::Palette,
            area: cmd_palette.area,
            clear: true,
            lines: cmd_palette.lines,
        });
    }
    if !modal_open
        && !palette_shown
        && let Some(file_palette) = compose_file_palette(area, layout.transcript, state, theme)
    {
        overlays.push(SceneOverlay {
            kind: OverlayKind::FileSearch,
            area: file_palette.area,
            clear: true,
            lines: file_palette.lines,
        });
    }
    if floating_modal && modal_scene_opt.is_none() {
        let tab_bottom = layout.tab_bar.map(|r| r.y + r.height).unwrap_or(body.y);
        let footer_top = layout
            .footer
            .map(|r| r.y)
            .unwrap_or(body.y.saturating_add(body.height));
        let float_bounds = if layout.transcript.height >= 10 {
            layout.transcript
        } else {
            Rect::new(
                body.x,
                tab_bottom,
                body.width,
                footer_top.saturating_sub(tab_bottom),
            )
        };
        if let Some(modal) = state.modals.top() {
            modal_scene_opt = compose_floating_modal(
                float_bounds,
                modal,
                ModalRenderContext {
                    queue_position: modal
                        .interaction()
                        .and_then(|interaction| state.interaction_queue_position(&interaction.id)),
                    approval_recorder: state.capabilities.approval_recorder,
                    quick_switch_label: None,
                    tool_renderers: state.transcript.tool_renderers(),
                    theme,
                },
            );
        }
    }
    let mut modal_cursor = None;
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
        overlays.push(SceneOverlay {
            kind: OverlayKind::Modal,
            area: modal_scene.area,
            clear: true,
            lines: modal_scene.lines,
        });
    }

    // Suppress raster welcome images whenever any modal, palette, popup, or
    // overlay is open so graphics protocols never occlude overlay UI.
    let has_popup_overlay = overlays
        .iter()
        .any(|overlay| !matches!(overlay.kind, OverlayKind::Scrollbar | OverlayKind::Flash));
    let allow_welcome_image = state.use_welcome_image && !modal_open && !has_popup_overlay;
    state.welcome_image_placement = None;
    let welcome = if transcript_area.height > 0 && super::welcome::should_show_welcome(state) {
        let diag_count = state.warning_or_error_diagnostic_count();
        let welcome_spec = state.welcome.as_ref().cloned();
        welcome_spec.map(|spec| {
            let diag_line = (diag_count > 0).then(|| {
                let noun = if diag_count == 1 {
                    "warning"
                } else {
                    "warnings"
                };
                Line::from(ratatui::text::Span::styled(
                    format!("⚠ {diag_count} {noun} — run /diagnostics to inspect"),
                    theme.warning,
                ))
            });
            let notice_reserve = if transcript.rows.is_empty() && diag_line.is_none() {
                0
            } else {
                let extra = usize::from(diag_line.is_some()) + transcript.rows.len();
                (extra + 1).min(transcript_area.height as usize / 3)
            };
            let welcome_area = Rect::new(
                transcript_area.x,
                transcript_area.y,
                transcript_area.width,
                transcript_area.height.saturating_sub(notice_reserve as u16),
            );
            let (mut lines, placement) = super::welcome::compose_welcome_with_image(
                &spec,
                welcome_area,
                theme,
                super::welcome::env_allows_color(),
                allow_welcome_image,
            );
            if allow_welcome_image {
                state.welcome_image_placement = placement;
            }
            // Keep at most one compact warning summary line beneath the welcome block.
            if let Some(summary) = diag_line
                && lines.len() + 1 < transcript_area.height as usize
            {
                lines.push(Line::default());
                lines.push(summary);
            } else if !transcript.rows.is_empty() && lines.len() < transcript_area.height as usize {
                lines.push(Line::default());
                for row in &transcript.rows {
                    if lines.len() >= transcript_area.height as usize {
                        break;
                    }
                    lines.push(row.line.clone());
                }
            }
            SceneRegion {
                area: transcript_area,
                lines,
            }
        })
    } else {
        None
    };
    let side_panel = side_panel_area.and_then(|rect| compose_side_panel(state, rect, theme));
    state.record_side_panel_view(side_panel.as_ref().map(|panel| panel.area));

    let above_editor = above_editor_rect.map(|rect| SceneRegion {
        area: rect,
        lines: above_lines.into_iter().take(rect.height as usize).collect(),
    });
    let below_editor = layout.below_editor.map(|rect| SceneRegion {
        area: rect,
        lines: below_lines.into_iter().take(rect.height as usize).collect(),
    });
    let queued_inputs = layout.queued_inputs.and_then(|rect| {
        let lines: Vec<Line<'static>> =
            queued_inputs_lines(state, rect.width as usize, area.height, theme)
                .into_iter()
                .take(rect.height as usize)
                .collect();
        (!lines.is_empty()).then_some(SceneRegion { area: rect, lines })
    });

    let attachments = layout.attachments.map(|rect| {
        let names: Vec<String> = state
            .attachments
            .iter()
            .map(|chip| chip.name.clone())
            .collect();
        let line = attachments_line(&names, rect.width as usize, theme);
        SceneRegion {
            area: rect,
            lines: vec![line],
        }
    });

    let mut composer_cursor = None;
    let mut composer_text_rect = None;
    let mut composer_scroll_offset = 0usize;
    let mut composer_hidden_above = 0usize;
    let composer = layout.composer.map(|rect| {
        let inner = box_inner(rect);
        let mut inner_lines = Vec::new();
        let mut hidden_above = 0usize;
        if inner.width > 0 && inner.height > 0 {
            composer_text_rect = Some(inner);
            let cursor_row = composer_render.cursor_row as usize;
            let (offset, rows) = composer_window(
                composer_render.lines.len(),
                cursor_row,
                inner.height as usize,
            );
            hidden_above = offset;
            composer_hidden_above = offset;
            composer_scroll_offset = offset;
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
            composer_border_for_width(state, theme, rect.width as usize, hidden_above);
        let lines = framed_box_with_titles(
            rect,
            left_title.as_ref(),
            right_title.as_ref(),
            border_style,
            &inner_lines,
        );
        SceneRegion { area: rect, lines }
    });

    state.composer_text_rect = composer_text_rect;
    state.composer_scroll_offset = composer_scroll_offset;

    let composer_visible = composer.is_some();
    let mut footer_cursor = None;
    let footer = layout.footer.map(|rect| {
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
        SceneRegion {
            area: rect,
            lines: vec![line],
        }
    });

    let agent_strip = layout.agent_strip.and_then(|rect| {
        let lines = agent_strip_lines(state, rect.width as usize, theme);
        (!lines.is_empty()).then_some(SceneRegion { area: rect, lines })
    });
    state.record_agent_strip_rect(
        agent_strip
            .as_ref()
            .map(|r| (r.area.x, r.area.y, r.area.width, r.area.height)),
    );

    if let Some(flash) = state
        .flash
        .as_ref()
        .filter(|notice| now < notice.expires_at)
    {
        let anchor_bottom_y = layout
            .composer
            .or(layout.attachments)
            .or(layout.queued_inputs)
            .or(layout.footer)
            .map(|r| r.y)
            .unwrap_or(area.y.saturating_add(area.height));
        if let Some((pill_rect, pill_lines)) = super::chrome::render_flash_pill(
            area,
            anchor_bottom_y,
            &flash.text,
            flash.is_error,
            theme,
        ) {
            overlays.push(SceneOverlay {
                kind: OverlayKind::Flash,
                area: pill_rect,
                clear: true,
                lines: pill_lines,
            });
        }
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

    Scene {
        area,
        base_style: theme.base,
        header,
        ui_widget,
        status,
        toast,
        capsule,
        tab_bar,
        transcript,
        welcome,
        side_panel,
        queued_inputs,
        above_editor,
        attachments,
        composer,
        below_editor,
        agent_strip,
        footer,
        overlays,
        cursor,
    }
}

fn empty_transcript_scene(area: Rect, state: &AppState) -> TranscriptScene {
    TranscriptScene {
        area,
        rows: Vec::new(),
        top: state.transcript.viewport_offset(),
        total_rows: state.transcript.viewport_total(),
        following: state.transcript.is_following(),
        has_unseen_output: state.transcript.has_unseen_output(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_app_client::{SessionInfo, SessionStatus, Snapshot};

    use crate::app::Modal;
    use crate::welcome::{WelcomeImage, WelcomeSpec};

    fn test_state_with_welcome_image() -> AppState {
        let snap = Snapshot {
            session_id: "s1".to_string(),
            log_epoch: 1,
            seq: 1,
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
            info: SessionInfo::default(),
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
        };
        let mut state = AppState::from_snapshot(&snap);
        state.welcome = Some(WelcomeSpec {
            logo_image: Some(WelcomeImage::new(vec![1, 2, 3, 4], 12, 6)),
            title: "Test".to_string(),
            ..WelcomeSpec::default()
        });
        state.use_welcome_image = true;
        state
    }

    #[test]
    fn welcome_image_placement_cleared_when_overlay_or_modal_is_open() {
        let theme = Theme::dark();
        let area = Rect::new(0, 0, 100, 30);

        let mut state = test_state_with_welcome_image();
        let scene = compose(&mut state, area, &theme);
        assert!(scene.overlays.is_empty());
        assert!(
            state.welcome_image_placement.is_some(),
            "welcome image should place when no overlays are open"
        );

        state.modals.push(Modal::Info {
            title: "Notice".to_string(),
            body: "Modal body".to_string(),
            scroll: 0,
        });
        let scene = compose(&mut state, area, &theme);
        assert!(!scene.overlays.is_empty());
        assert!(
            state.welcome_image_placement.is_none(),
            "welcome image must be hidden while modal is open"
        );

        state.modals.clear();
        state.composer.set_text("/dis");
        state.sync_palette();
        let scene = compose(&mut state, area, &theme);
        assert!(scene.overlay(OverlayKind::Palette).is_some());
        assert!(
            state.welcome_image_placement.is_none(),
            "welcome image must be hidden while slash palette is open"
        );

        state.composer.set_text("");
        state.sync_palette();
        let _ = state.file_search.sync(
            Some(crate::file_search::FileToken {
                start: 0,
                end: 4,
                query: "foo".to_string(),
            }),
            0,
        );
        let _ = state.file_search.apply_result(
            "file-search-1",
            "foo",
            Ok(loom_app_client::FileSearchResult {
                search_id: "file-search-1".to_string(),
                query: "foo".to_string(),
                matches: vec![loom_app_client::FileSearchMatch {
                    path: "foo.rs".to_string(),
                    score: 100,
                    indices: Vec::new(),
                }],
                truncated: false,
            }),
        );
        let scene = compose(&mut state, area, &theme);
        assert!(scene.overlay(OverlayKind::FileSearch).is_some());
        assert!(
            state.welcome_image_placement.is_none(),
            "welcome image must be hidden while file search popup is open"
        );
    }

    #[test]
    fn queued_inputs_lines_never_exceed_region_height_in_short_viewport() {
        let theme = Theme::dark();
        let snap = Snapshot {
            session_id: "s1".to_string(),
            log_epoch: 1,
            seq: 1,
            commit_seq: Default::default(),
            writer_epoch: 0,
            branch_id: None,
            head: None,
            status: SessionStatus::Running,
            pause_reason: None,
            resumable: false,
            subsession: None,
            subsessions: Vec::new(),
            active_turn: None,
            active_work: None,
            tasks: Vec::new(),
            info: SessionInfo::default(),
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
            queued_inputs: (0..8)
                .map(|i| loom_app_client::QueuedInputItem {
                    id: format!("q-{i}"),
                    text: format!("queued item {i}"),
                    behavior: loom_app_client::StreamingBehavior::FollowUp,
                    attachment_count: 0,
                    attachments: Vec::new(),
                    created_at_ms: i as u64,
                })
                .collect(),
            diagnostics: Vec::new(),
        };
        let mut state = AppState::from_snapshot(&snap);
        for height in 1..=8u16 {
            let scene = compose(&mut state, Rect::new(0, 0, 80, height), &theme);
            if let Some(region) = scene.queued_inputs {
                assert!(
                    region.lines.len() <= region.area.height as usize,
                    "height={height}: lines={} exceeded rect height={}",
                    region.lines.len(),
                    region.area.height
                );
            }
        }
    }
}
