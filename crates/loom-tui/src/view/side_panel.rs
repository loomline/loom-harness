//! Split layout and composition for the read-only side panel.

use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::app::AppState;
use crate::theme::Theme;
use crate::transcript::{RenderOptions, TranscriptRow};
use crate::width::{display_width, sanitize_text, truncate_to_width, wrap_line};

use super::scene::{SceneRegion, SidePanelScene};

/// Minimum full viewport width required to show the split panel.
pub const SIDE_PANEL_MIN_VIEWPORT_WIDTH: u16 = 80;
/// Minimum total width allocated to the side panel (separator included).
pub const SIDE_PANEL_MIN_WIDTH: u16 = 24;
/// Maximum total width allocated to the side panel (separator included).
pub const SIDE_PANEL_MAX_WIDTH: u16 = 60;
const CLOSE_HINT: &str = "Alt+Shift+O tab · esc close";
const CLOSE_HINT_COMPACT: &str = "esc close";
const SEPARATOR: &str = "│";

/// Split the transcript region into main and optional side-panel areas.
///
/// The side panel takes two fifths of the width clamped to a readable minimum
/// and maximum, including its one-column separator. Narrow viewports keep the
/// full width for the main transcript while the panel state stays open.
pub(crate) fn split_transcript(area: Rect, panel_open: bool) -> (Rect, Option<Rect>) {
    if !panel_open || area.width < SIDE_PANEL_MIN_VIEWPORT_WIDTH || area.width == 0 {
        return (area, None);
    }
    let raw = (u32::from(area.width) * 2 / 5) as u16;
    let side_width = raw
        .clamp(SIDE_PANEL_MIN_WIDTH, SIDE_PANEL_MAX_WIDTH)
        .min(area.width.saturating_sub(1));
    if side_width == 0 {
        return (area, None);
    }
    let main_width = area.width - side_width;
    let main = Rect::new(area.x, area.y, main_width, area.height);
    let side = Rect::new(area.x + main_width, area.y, side_width, area.height);
    (main, Some(side))
}

/// Width of the main transcript column at a viewport width with the panel state.
pub(crate) fn main_transcript_width(width: u16, panel_open: bool) -> u16 {
    split_transcript(Rect::new(0, 0, width, 1), panel_open)
        .0
        .width
}

/// Compose the side panel scene for `area`, using the tab's panel state.
pub(crate) fn compose_side_panel(
    state: &mut AppState,
    area: Rect,
    theme: &Theme,
) -> Option<SidePanelScene> {
    if area.width == 0 || area.height == 0 {
        return None;
    }
    let options = state.options;
    let content_width = area.width.saturating_sub(1);
    let content_x = area.x.saturating_add(1);
    let body = Rect::new(
        content_x,
        area.y.saturating_add(1),
        content_width,
        area.height.saturating_sub(1),
    );
    let separator = SceneRegion {
        area: Rect::new(area.x, area.y, 1, area.height),
        lines: (0..area.height)
            .map(|_| Line::from(Span::styled(SEPARATOR, theme.border)))
            .collect(),
    };
    let panel = state.side_panel.as_mut()?;
    let header = SceneRegion {
        area: Rect::new(content_x, area.y, content_width, 1),
        lines: vec![header_line(
            &panel.session_id,
            content_width as usize,
            theme,
        )],
    };
    let rows = if content_width == 0 || body.height == 0 {
        Vec::new()
    } else {
        match &mut panel.status {
            crate::app::SidePanelStatus::Ready => panel.transcript.render_rows(
                content_width as usize,
                body.height as usize,
                theme,
                options,
            ),
            crate::app::SidePanelStatus::Loading => status_rows(
                "loading...",
                content_width as usize,
                body.height as usize,
                theme.dim,
            ),
            crate::app::SidePanelStatus::Error(message) => status_rows(
                &format!("error: {message}"),
                content_width as usize,
                body.height as usize,
                theme.error,
            ),
        }
    };
    Some(SidePanelScene {
        area,
        separator,
        header,
        body,
        rows,
    })
}

/// Rows needed to show the panel header plus its visible content in inline
/// mode, where the live region sizes itself to content rather than the full
/// terminal height.
pub(crate) fn panel_desired_rows(
    state: &mut AppState,
    side_width: u16,
    theme: &Theme,
    options: RenderOptions,
) -> usize {
    let content_width = side_width.saturating_sub(1) as usize;
    if content_width == 0 {
        return 0;
    }
    let Some(panel) = state.side_panel.as_mut() else {
        return 0;
    };
    let rows = match &mut panel.status {
        crate::app::SidePanelStatus::Ready => {
            panel
                .transcript
                .remaining_total_rows(0, false, content_width, theme, options)
        }
        crate::app::SidePanelStatus::Loading => status_line_count("loading...", content_width),
        crate::app::SidePanelStatus::Error(message) => {
            status_line_count(&format!("error: {message}"), content_width)
        }
    };
    rows.saturating_add(1)
}

fn status_line_count(text: &str, width: usize) -> usize {
    if width == 0 {
        return 0;
    }
    let cleaned = sanitize_text(text);
    wrap_line(Line::from(Span::styled(cleaned, Style::default())), width).len()
}

fn header_line(session_id: &str, width: usize, theme: &Theme) -> Line<'static> {
    if width == 0 {
        return Line::default();
    }
    let id = sanitize_text(session_id).replace('\n', " ");
    let title = format!("session {}", id.trim());
    let hint = if width >= display_width(&title) + display_width(CLOSE_HINT) + 2 {
        CLOSE_HINT
    } else {
        CLOSE_HINT_COMPACT
    };
    let hint_width = display_width(hint);
    if width > hint_width + 8 {
        let title = truncate_to_width(&title, width - hint_width - 1).to_string();
        let used = display_width(&title);
        let gap = width.saturating_sub(used + hint_width);
        Line::from(vec![
            Span::styled(title, theme.accent),
            Span::raw(" ".repeat(gap)),
            Span::styled(hint.to_string(), theme.dim),
        ])
    } else {
        let title = truncate_to_width(&title, width).to_string();
        Line::from(Span::styled(title, theme.accent))
    }
}

fn status_rows(text: &str, width: usize, height: usize, style: Style) -> Vec<TranscriptRow> {
    if width == 0 || height == 0 {
        return Vec::new();
    }
    let cleaned = sanitize_text(text);
    let lines = wrap_line(Line::from(Span::styled(cleaned, style)).style(style), width);
    lines
        .into_iter()
        .take(height)
        .enumerate()
        .map(|(index, line)| TranscriptRow {
            line,
            cell_id: None,
            line_index: None,
            document_row: index,
            finalized: true,
        })
        .collect()
}
