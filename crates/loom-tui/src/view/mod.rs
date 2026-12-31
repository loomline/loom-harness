//! Scene composition and the ratatui frame adapter.
//!
//! Rendering is read-only apart from updating the app viewport and refreshing
//! the transcript render cache. [`compose`] builds a backend-neutral [`Scene`];
//! [`render_frame`] maps that scene onto a ratatui frame. Terminal lifecycle,
//! input, and RPC execution belong to the runner.

mod agent_strip;
mod approval_modal;
mod artifact_modal;
mod ask_user;
mod board_modal;
mod chrome;
mod command_complete;
mod composer;
mod diagnostics_modal;
mod extension_ui;
mod file_palette;
mod footer;
mod footer_priority;
pub(crate) mod format;
pub(crate) mod inline;
mod modal;
mod palette;
mod pickers;
mod queued_inputs;
mod scene;
pub(crate) mod search;
mod selection;
mod settings_modal;
pub(crate) mod side_panel;
mod subsession_modal;
pub(crate) mod subsessions;
mod tab_bar;
mod task_modal;
mod tree;
mod ui_descriptors;
mod welcome;

#[cfg(test)]
mod cache_tests;
#[cfg(test)]
mod inline_side_panel_tests;
#[cfg(test)]
mod tests;

pub use scene::{
    OverlayKind, Scene, SceneOverlay, SceneRegion, SidePanelScene, TranscriptScene, compose,
};

use ratatui::Frame;
use ratatui::widgets::{Block, Clear, Paragraph};

use crate::app::AppState;
use crate::theme::Theme;

/// Render the complete terminal UI for the current application state.
///
/// Composes the scene at the frame area and draws its base fill, regions, and
/// overlays in order, then positions the cursor when the scene exposes one.
pub fn render_frame(frame: &mut Frame<'_>, state: &mut AppState, theme: &Theme) {
    let scene = compose(state, frame.area(), theme);
    let base_style = scene.base_style;
    frame.render_widget(Block::default().style(base_style), scene.area);
    if scene.area.width == 0 || scene.area.height == 0 {
        return;
    }

    let transcript_area = scene.transcript.area;
    let transcript_lines: Vec<_> = scene
        .transcript
        .rows
        .into_iter()
        .map(|row| row.line)
        .collect();
    if let Some(region) = scene.header {
        frame.render_widget(Paragraph::new(region.lines).style(base_style), region.area);
    }
    if let Some(region) = scene.ui_widget {
        frame.render_widget(Paragraph::new(region.lines).style(base_style), region.area);
    }
    if let Some(region) = scene.status {
        frame.render_widget(Paragraph::new(region.lines).style(base_style), region.area);
    }
    if let Some(region) = scene.toast {
        frame.render_widget(Paragraph::new(region.lines).style(base_style), region.area);
    }
    if let Some(region) = scene.capsule {
        frame.render_widget(Paragraph::new(region.lines).style(base_style), region.area);
    }
    if let Some(region) = scene.tab_bar {
        frame.render_widget(Paragraph::new(region.lines).style(base_style), region.area);
    }
    if let Some(region) = scene.welcome {
        frame.render_widget(Paragraph::new(region.lines).style(base_style), region.area);
    } else {
        frame.render_widget(
            Paragraph::new(transcript_lines).style(base_style),
            transcript_area,
        );
    }
    if let Some(panel) = scene.side_panel {
        frame.render_widget(
            Paragraph::new(panel.separator.lines).style(base_style),
            panel.separator.area,
        );
        frame.render_widget(
            Paragraph::new(panel.header.lines).style(base_style),
            panel.header.area,
        );
        let lines: Vec<_> = panel.rows.into_iter().map(|row| row.line).collect();
        frame.render_widget(Paragraph::new(lines).style(base_style), panel.body);
    }
    if let Some(region) = scene.above_editor {
        frame.render_widget(Paragraph::new(region.lines).style(base_style), region.area);
    }
    if let Some(region) = scene.queued_inputs {
        frame.render_widget(Paragraph::new(region.lines).style(base_style), region.area);
    }
    if let Some(region) = scene.attachments {
        frame.render_widget(Paragraph::new(region.lines).style(base_style), region.area);
    }
    if let Some(region) = scene.composer {
        frame.render_widget(Paragraph::new(region.lines).style(base_style), region.area);
    }
    if let Some(region) = scene.below_editor {
        frame.render_widget(Paragraph::new(region.lines).style(base_style), region.area);
    }
    if let Some(region) = scene.footer {
        frame.render_widget(Paragraph::new(region.lines).style(base_style), region.area);
    }
    if let Some(region) = scene.agent_strip {
        frame.render_widget(Paragraph::new(region.lines).style(base_style), region.area);
    }
    for overlay in scene.overlays {
        if overlay.clear {
            frame.render_widget(Clear, overlay.area);
        }
        frame.render_widget(
            Paragraph::new(overlay.lines).style(base_style),
            overlay.area,
        );
    }
    if let Some(cursor) = scene.cursor {
        frame.set_cursor_position((cursor.x, cursor.y));
    }
}
