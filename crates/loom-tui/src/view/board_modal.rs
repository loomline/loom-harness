//! View builder for the generic shared board modal.

use ratatui::text::{Line, Span};

use crate::app::{BoardModalMode, BoardModalState};
use crate::theme::Theme;
use crate::width::{display_width, truncate_with_ellipsis, wrap_text};

use super::composer::composer_window;
use super::format::sanitize_inline;
use super::modal::{CursorSpec, ModalView};

const HINTS_POSTS: &str = "↑/↓ scroll · / search · s sender · @ mention · c clear · p post · r reply · m read · f follow · g graph · b board · R refresh · Esc";
const HINTS_ADJACENCY: &str = "↑/↓ select · Enter filter sender · g/Esc back";
const HINTS_PICK_BOARD: &str = "↑/↓ select · Enter open · Esc back";
const HINTS_INPUT: &str = "Enter apply · Esc cancel";

pub(crate) fn board_modal_view(
    state: &BoardModalState,
    width: usize,
    body_cap: usize,
    theme: &Theme,
) -> ModalView {
    match state.mode {
        BoardModalMode::Adjacency => adjacency_view(state, width, body_cap, theme),
        BoardModalMode::PickBoard => pick_board_view(state, width, body_cap, theme),
        BoardModalMode::Search
        | BoardModalMode::Compose
        | BoardModalMode::FilterSender
        | BoardModalMode::FilterMention => input_view(state, width, body_cap, theme),
        BoardModalMode::Posts => posts_view(state, width, body_cap, theme),
    }
}

fn title_for(state: &BoardModalState) -> String {
    let mut parts = Vec::new();
    match state.current_board_title() {
        Some(title) => parts.push(format!("Board: {}", sanitize_inline(title))),
        None => parts.push("Board".to_string()),
    }
    if state.unread_count > 0 {
        parts.push(format!("{} unread", state.unread_count));
    }
    if state.follow {
        parts.push("follow".to_string());
    }
    if state.mode == BoardModalMode::Adjacency {
        parts.push("mentions".to_string());
    }
    parts.join(" · ")
}

fn filter_banner(state: &BoardModalState) -> Option<String> {
    let mut filters = Vec::new();
    if let Some(q) = &state.query {
        filters.push(format!("query={}", sanitize_inline(q)));
    }
    if let Some(s) = &state.sender_filter {
        filters.push(format!("sender={}", sanitize_inline(s)));
    }
    if let Some(m) = &state.mention_filter {
        filters.push(format!("mention=@{}", sanitize_inline(m)));
    }
    (!filters.is_empty()).then(|| format!("filters: {}", filters.join(" · ")))
}

fn posts_view(state: &BoardModalState, width: usize, body_cap: usize, theme: &Theme) -> ModalView {
    let title = title_for(state);
    let mut lines = Vec::new();
    if let Some(error) = state.error.as_deref() {
        lines.push(Line::from(Span::styled(
            truncate_with_ellipsis(&format!("error: {}", sanitize_inline(error)), width),
            theme.error,
        )));
    }
    if let Some(banner) = filter_banner(state) {
        lines.push(Line::from(Span::styled(
            truncate_with_ellipsis(&banner, width),
            theme.footer,
        )));
    }
    if state.posts.is_empty() {
        let msg = if state.loading {
            "Loading board…"
        } else if state.selected_board_id.is_none() {
            "No boards available"
        } else if state.has_filters() {
            "No matching posts"
        } else {
            "No posts yet (press p to post)"
        };
        lines.push(Line::from(Span::styled(msg, theme.dim)));
        lines.truncate(body_cap);
        return ModalView {
            title,
            lines,
            hints: HINTS_POSTS,
            cursor: None,
        };
    }

    let selected = state.selected_post.min(state.posts.len().saturating_sub(1));
    let mut rows: Vec<(usize, Line<'static>)> = Vec::new();
    let mut divider_emitted = false;
    for (idx, post) in state.posts.iter().enumerate() {
        if !divider_emitted
            && let Some(unread_from) = state.unread_from_seq
            && post.seq >= unread_from
        {
            divider_emitted = true;
            let div = "--- New ---";
            let pad = width.saturating_sub(display_width(div));
            let line = format!("{div}{}", "─".repeat(pad.min(20)));
            rows.push((
                idx,
                Line::from(Span::styled(
                    truncate_with_ellipsis(&line, width),
                    theme.warning,
                )),
            ));
        }
        let is_selected = idx == selected;
        let marker = if is_selected { "› " } else { "  " };
        let reply = post
            .reply_to
            .map(|seq| format!(" → #{seq}"))
            .unwrap_or_default();
        let header = format!(
            "{marker}#{} {}{}:",
            post.seq,
            sanitize_inline(&post.sender),
            reply
        );
        let style = if is_selected {
            theme.selection
        } else {
            theme.accent
        };
        rows.push((
            idx,
            Line::from(Span::styled(truncate_with_ellipsis(&header, width), style)),
        ));
        let body_indent = "    ";
        let body_width = width.saturating_sub(display_width(body_indent)).max(1);
        let rendered_body = crate::markdown::render_markdown(&post.body, body_width, theme);
        let body_lines = if rendered_body.is_empty() {
            wrap_text(&sanitize_inline(&post.body), body_width)
                .into_iter()
                .map(|row| Line::from(Span::styled(row, theme.base)))
                .collect()
        } else {
            rendered_body
        };
        for md_line in body_lines {
            let mut spans = vec![Span::styled(
                body_indent,
                if is_selected {
                    theme.selection
                } else {
                    theme.base
                },
            )];
            for span in md_line.spans {
                let style = if is_selected {
                    span.style.patch(theme.selection)
                } else {
                    span.style
                };
                spans.push(Span::styled(span.content, style));
            }
            rows.push((idx, Line::from(spans)));
        }
    }

    let budget = body_cap.saturating_sub(lines.len()).max(1);
    let anchor_row = rows
        .iter()
        .rposition(|(idx, _)| *idx == selected)
        .unwrap_or(rows.len().saturating_sub(1));
    let (offset, visible) = composer_window(rows.len(), anchor_row, budget);
    for (_, line) in rows.into_iter().skip(offset).take(visible) {
        lines.push(line);
    }
    lines.truncate(body_cap);
    ModalView {
        title,
        lines,
        hints: HINTS_POSTS,
        cursor: None,
    }
}

fn adjacency_view(
    state: &BoardModalState,
    width: usize,
    body_cap: usize,
    theme: &Theme,
) -> ModalView {
    let title = title_for(state);
    let mut lines = Vec::new();
    if state.adjacency.is_empty() {
        lines.push(Line::from(Span::styled("No mention edges yet", theme.dim)));
        return ModalView {
            title,
            lines,
            hints: HINTS_ADJACENCY,
            cursor: None,
        };
    }
    let selected = state
        .selected_edge
        .min(state.adjacency.len().saturating_sub(1));
    let (offset, visible) = composer_window(state.adjacency.len(), selected, body_cap.max(1));
    for (idx, edge) in state
        .adjacency
        .iter()
        .enumerate()
        .skip(offset)
        .take(visible)
    {
        let is_selected = idx == selected;
        let marker = if is_selected { "› " } else { "  " };
        let text = format!(
            "{marker}{} -> {} ({})",
            sanitize_inline(&edge.from),
            sanitize_inline(&edge.to),
            edge.count
        );
        let style = if is_selected {
            theme.selection
        } else {
            theme.base
        };
        lines.push(Line::from(Span::styled(
            truncate_with_ellipsis(&text, width),
            style,
        )));
    }
    ModalView {
        title,
        lines,
        hints: HINTS_ADJACENCY,
        cursor: None,
    }
}

fn pick_board_view(
    state: &BoardModalState,
    width: usize,
    body_cap: usize,
    theme: &Theme,
) -> ModalView {
    let title = "Select board".to_string();
    let mut lines = Vec::new();
    if state.boards.is_empty() {
        lines.push(Line::from(Span::styled("No boards available", theme.dim)));
        return ModalView {
            title,
            lines,
            hints: HINTS_PICK_BOARD,
            cursor: None,
        };
    }
    let selected = state
        .board_selected
        .min(state.boards.len().saturating_sub(1));
    let (offset, visible) = composer_window(state.boards.len(), selected, body_cap.max(1));
    for (idx, board) in state.boards.iter().enumerate().skip(offset).take(visible) {
        let is_selected = idx == selected;
        let marker = if is_selected { "› " } else { "  " };
        let text = format!(
            "{marker}{} ({}) · #{} · {} unread",
            sanitize_inline(&board.title),
            sanitize_inline(&board.board_id),
            board.latest_seq,
            board.unread_count
        );
        let style = if is_selected {
            theme.selection
        } else {
            theme.base
        };
        lines.push(Line::from(Span::styled(
            truncate_with_ellipsis(&text, width),
            style,
        )));
    }
    ModalView {
        title,
        lines,
        hints: HINTS_PICK_BOARD,
        cursor: None,
    }
}

fn input_view(state: &BoardModalState, width: usize, _body_cap: usize, theme: &Theme) -> ModalView {
    let reply_title;
    let (title, prompt) = match state.mode {
        BoardModalMode::Search => ("Search board", "query: "),
        BoardModalMode::Compose => match state.compose_reply_to {
            Some(seq) => {
                reply_title = format!("Reply to #{seq}");
                (reply_title.as_str(), "reply: ")
            }
            None => ("Post to board", "post: "),
        },
        BoardModalMode::FilterSender => ("Filter by sender", "sender: "),
        BoardModalMode::FilterMention => ("Filter by mention", "mention: @"),
        _ => ("Board", "> "),
    };
    let prompt_width = display_width(prompt);
    let text = super::format::sanitize_inline(&state.input.display_text());
    let (_, raw_col) = state.input.cursor_position(usize::MAX);
    let (shown, shown_cursor) =
        super::pickers::visible_input_window(&text, raw_col, width.saturating_sub(prompt_width));
    let lines = vec![Line::from(vec![
        Span::styled(prompt, theme.dim),
        Span::styled(shown, theme.base),
    ])];
    ModalView {
        title: title.to_string(),
        lines,
        hints: HINTS_INPUT,
        cursor: Some(CursorSpec {
            row: 0,
            col: (prompt_width + shown_cursor).min(width.saturating_sub(1)),
        }),
    }
}
