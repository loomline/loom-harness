//! Pending input queue preview rendered directly above the composer.

use loom_app_client::{QueuedInputItem, StreamingBehavior};
use ratatui::text::{Line, Span};

use crate::app::AppState;
use crate::theme::Theme;
use crate::width::truncate_with_ellipsis;

use super::format::sanitize_inline;

/// Viewport height below which the preview collapses to a single compact row.
pub(crate) const SHORT_TERMINAL_THRESHOLD: u16 = 14;
/// Maximum queued items displayed individually at normal terminal heights.
pub(crate) const MAX_VISIBLE_ITEMS: usize = 3;

/// Number of terminal rows reserved for the queued input preview.
pub(crate) fn queued_inputs_row_count(state: &AppState, viewport_height: u16) -> usize {
    let count = state.queued_inputs.len();
    if count == 0 {
        return 0;
    }
    if viewport_height < SHORT_TERMINAL_THRESHOLD {
        return 1;
    }
    let shown = count.min(MAX_VISIBLE_ITEMS);
    let overflow = usize::from(count > MAX_VISIBLE_ITEMS);
    1 + shown + overflow
}

/// Build styled lines for the queued input preview region.
pub(crate) fn queued_inputs_lines(
    state: &AppState,
    width: usize,
    viewport_height: u16,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let items = &state.queued_inputs;
    if items.is_empty() || width == 0 {
        return Vec::new();
    }
    if viewport_height < SHORT_TERMINAL_THRESHOLD {
        let summary = format!("Queued: {} (Alt+Up edit last)", items.len());
        return vec![Line::from(Span::styled(
            truncate_with_ellipsis(&summary, width),
            theme.dim,
        ))];
    }
    let mut lines = Vec::with_capacity(queued_inputs_row_count(state, viewport_height));
    let header = format!(
        "╭─ Queued ({}) · Alt+Up / /dequeue to edit last",
        items.len()
    );
    lines.push(Line::from(Span::styled(
        truncate_with_ellipsis(&header, width),
        theme.dim,
    )));
    for item in items.iter().take(MAX_VISIBLE_ITEMS) {
        lines.push(render_item_line(item, width, theme));
    }
    if items.len() > MAX_VISIBLE_ITEMS {
        let more = format!("│  +{} more", items.len() - MAX_VISIBLE_ITEMS);
        lines.push(Line::from(Span::styled(
            truncate_with_ellipsis(&more, width),
            theme.dim,
        )));
    }
    lines
}

fn render_item_line(item: &QueuedInputItem, width: usize, theme: &Theme) -> Line<'static> {
    let behavior_label = match item.behavior {
        StreamingBehavior::Steer => "steer",
        StreamingBehavior::FollowUp => "follow-up",
    };
    let preview = single_line_preview(&item.text, item.attachment_count);
    let prefix = format!("│ ↳ [{behavior_label}] ");
    let prefix_width = crate::width::display_width(&prefix);
    let body_width = width.saturating_sub(prefix_width);
    if body_width == 0 {
        return Line::from(Span::styled(
            truncate_with_ellipsis(&prefix, width),
            theme.accent,
        ));
    }
    Line::from(vec![
        Span::styled("│ ", theme.dim),
        Span::styled(format!("↳ [{behavior_label}] "), theme.accent),
        Span::styled(truncate_with_ellipsis(&preview, body_width), theme.base),
    ])
}

fn single_line_preview(text: &str, attachment_count: usize) -> String {
    let cleaned = sanitize_inline(text);
    let mut collapsed = String::with_capacity(cleaned.len());
    let mut last_space = false;
    for ch in cleaned.chars() {
        if matches!(ch, '\n' | '\r' | '\t' | ' ') {
            if !last_space && !collapsed.is_empty() {
                collapsed.push(' ');
                last_space = true;
            }
        } else {
            collapsed.push(ch);
            last_space = false;
        }
    }
    let trimmed = collapsed.trim_end();
    if attachment_count == 0 {
        if trimmed.is_empty() {
            "(empty)".to_string()
        } else {
            trimmed.to_string()
        }
    } else if trimmed.is_empty() {
        if attachment_count == 1 {
            "[1 attachment]".to_string()
        } else {
            format!("[{attachment_count} attachments]")
        }
    } else {
        format!("{trimmed} [{attachment_count} att]")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::inline::compose_inline_live;

    #[test]
    fn inline_live_renders_queued_input_preview() {
        let snapshot = loom_app_client::Snapshot {
            session_id: "s-inline".to_string(),
            log_epoch: 1,
            seq: 1,
            commit_seq: Default::default(),
            writer_epoch: 0,
            branch_id: None,
            head: None,
            status: loom_app_client::SessionStatus::Running,
            pause_reason: None,
            resumable: false,
            subsession: None,
            subsessions: Vec::new(),
            active_turn: None,
            active_work: None,
            tasks: Vec::new(),
            info: loom_app_client::SessionInfo::default(),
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
            queued_inputs: vec![QueuedInputItem {
                id: "q-1".to_string(),
                text: "inline queued".to_string(),
                behavior: StreamingBehavior::FollowUp,
                attachment_count: 1,
                attachments: Vec::new(),
                created_at_ms: 1_700_000_000_000,
            }],
            diagnostics: Vec::new(),
        };
        let mut state = AppState::from_snapshot(&snapshot);
        let theme = Theme::dark();
        let live = compose_inline_live(&mut state, 0, false, 80, 24, &theme);
        let mut text = String::new();
        for y in 0..live.height {
            for x in 0..80 {
                text.push_str(live.buffer[(x, y)].symbol());
            }
            text.push('\n');
        }
        assert!(text.contains("↳ [follow-up] inline queued [1 att]"));
    }
}
