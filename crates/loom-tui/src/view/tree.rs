//! Session entry-tree modal rendering.

use std::collections::BTreeSet;

use loom_app_client::{SessionTreeNode, SessionTreeResult};
use ratatui::text::{Line, Span};

use crate::app::{TreeFilterMode, TreeRow, flatten_tree_filtered};
use crate::editor::Composer;
use crate::theme::Theme;
use crate::width::{display_width, sanitize_text, truncate_with_ellipsis, wrap_text};

use super::composer::composer_window;
use super::format::{sanitize_inline, styled_row, truncate_spans};
use super::modal::{CursorSpec, ModalView};
use super::pickers::{PickerArea, visible_input_window};

const HINTS_TREE_PICKER: &str =
    "Enter switch · s sum · f fork · ←/→ fold/pan · Tab mode · / find · Esc";
const HINTS_TREE_PICKER_LABELED: &str =
    "Enter switch · s sum · f fork · l label · y copy · ←/→ fold/pan · Tab mode · / find · Esc";
const HINTS_TREE_SEARCH: &str = "Enter commit · ↑/↓ move · Esc clear search";
const HINTS_TREE_LABEL_EDIT: &str = "Enter save label (empty clears) · Esc cancel";
const PREVIEW_MAX_LINES: usize = 3;

fn placeholder_line(text: &str, width: usize, theme: &Theme) -> Line<'static> {
    Line::from(Span::styled(truncate_with_ellipsis(text, width), theme.dim))
}

fn node_tag(node: &SessionTreeNode) -> String {
    let tag = node
        .role
        .as_deref()
        .map(str::trim)
        .filter(|role| !role.is_empty())
        .unwrap_or(node.kind.as_str());
    sanitize_inline(tag)
}

fn node_label(node: &SessionTreeNode) -> String {
    let raw = node
        .label
        .as_deref()
        .or(node.summary.as_deref())
        .unwrap_or("");
    let cleaned = sanitize_inline(raw);
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "(empty)".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Slices `text` horizontally starting at `h_offset` display columns without
/// splitting grapheme clusters, prefixing `‹` when scrolled right.
pub(crate) fn tree_pan_slice(text: &str, h_offset: usize, max_width: usize) -> String {
    use unicode_segmentation::UnicodeSegmentation;

    if max_width == 0 {
        return String::new();
    }
    if h_offset == 0 {
        return truncate_with_ellipsis(text, max_width);
    }
    let mut col = 0usize;
    let mut tail = String::new();
    for grapheme in text.graphemes(true) {
        let gw = display_width(grapheme);
        if col + gw <= h_offset {
            col += gw;
            continue;
        }
        col += gw;
        tail.push_str(grapheme);
    }
    let budget = max_width.saturating_sub(1);
    let shown = truncate_with_ellipsis(&tail, budget);
    format!("‹{shown}")
}

fn tree_row_text_panned(
    row: &TreeRow,
    tree: &SessionTreeResult,
    leaf: Option<&str>,
    h_offset: usize,
    width: usize,
) -> String {
    let node = &tree.nodes[row.node_index];
    let toggle = if row.has_children {
        if row.expanded { "▾ " } else { "▸ " }
    } else {
        "  "
    };
    let gutter = format!("{}{}", row.prefix, toggle);
    let mut body = format!("[{}] {}", node_tag(node), node_label(node));
    if let Some(user_label) = node
        .user_label
        .as_deref()
        .map(sanitize_inline)
        .filter(|label| !label.trim().is_empty())
    {
        body.push_str(&format!(" [{user_label}]"));
    }
    if node.on_path {
        body.push_str(" *");
    }
    if leaf == Some(node.id.as_str()) {
        body.push_str(" (leaf)");
    }
    if h_offset == 0 {
        return format!("{gutter}{body}");
    }
    let gutter_width = display_width(&gutter);
    let body_width = width.saturating_sub(gutter_width);
    format!("{gutter}{}", tree_pan_slice(&body, h_offset, body_width))
}

fn summary_preview_lines(
    node: &SessionTreeNode,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    if !matches!(node.kind.as_str(), "compaction" | "branch_summary") {
        return Vec::new();
    }
    let raw = node
        .summary
        .as_deref()
        .or(node.label.as_deref())
        .unwrap_or("")
        .trim();
    if raw.is_empty() {
        return Vec::new();
    }
    let cleaned = sanitize_text(raw);
    let mut wrapped: Vec<String> = Vec::new();
    for line in cleaned.lines() {
        wrapped.extend(wrap_text(line, width.max(1)));
        if wrapped.len() > PREVIEW_MAX_LINES {
            break;
        }
    }
    if wrapped.is_empty() {
        return Vec::new();
    }
    let truncated = wrapped.len() > PREVIEW_MAX_LINES;
    wrapped.truncate(PREVIEW_MAX_LINES);
    if truncated && let Some(last) = wrapped.last_mut() {
        *last = truncate_with_ellipsis(&format!("{last}…"), width.max(1));
    }
    let mut out = vec![Line::from(Span::styled(
        truncate_with_ellipsis(
            &format!("── {} detail ──", sanitize_inline(&node.kind)),
            width,
        ),
        theme.dim,
    ))];
    out.extend(
        wrapped
            .into_iter()
            .map(|row| Line::from(Span::styled(row, theme.dim))),
    );
    out
}

pub(crate) struct TreePickerView<'a> {
    pub tree: Option<&'a SessionTreeResult>,
    pub selected: usize,
    pub collapsed: &'a BTreeSet<String>,
    pub filter_mode: TreeFilterMode,
    pub filter: &'a Composer,
    pub searching: bool,
    pub error: Option<&'a str>,
}

pub(crate) fn tree_picker_view(view: TreePickerView<'_>, area: PickerArea<'_>) -> ModalView {
    tree_picker_view_ext(view, 0, None, false, area)
}

pub(crate) fn tree_picker_view_ext(
    view: TreePickerView<'_>,
    h_offset: usize,
    editing_label: Option<&(String, Composer)>,
    label_supported: bool,
    area: PickerArea<'_>,
) -> ModalView {
    let TreePickerView {
        tree,
        selected,
        collapsed,
        filter_mode,
        filter,
        searching,
        error,
    } = view;
    let PickerArea {
        width,
        body_cap,
        theme,
    } = area;
    let mut lines = Vec::new();
    let mut cursor = None;
    if let Some((entry_id, label_composer)) = editing_label
        && body_cap > 0
    {
        let prefix = format!("label ({}): ", sanitize_inline(entry_id));
        let prefix_width = display_width(&prefix);
        let text = sanitize_inline(&label_composer.display_text());
        let (_, raw_col) = label_composer.cursor_position(usize::MAX);
        let input_width = width.saturating_sub(prefix_width);
        let (shown, shown_cursor) = visible_input_window(&text, raw_col, input_width);
        let spans = vec![
            Span::styled(prefix, theme.dim),
            Span::styled(shown, theme.base),
        ];
        lines.push(Line::from(truncate_spans(&spans, width)));
        let col = if width == 0 {
            0
        } else {
            (prefix_width + shown_cursor).min(width - 1)
        };
        cursor = Some(CursorSpec { row: 0, col });
    }
    let show_filter = searching || !filter.is_empty();
    if show_filter && lines.len() < body_cap {
        let row = lines.len();
        let prefix = "filter: ";
        let prefix_width = display_width(prefix);
        let text = sanitize_inline(&filter.display_text());
        let (_, raw_col) = filter.cursor_position(usize::MAX);
        let input_width = width.saturating_sub(prefix_width);
        let (shown, shown_cursor) = visible_input_window(&text, raw_col, input_width);
        let spans = vec![
            Span::styled(prefix.to_string(), theme.dim),
            Span::styled(shown, theme.base),
        ];
        lines.push(Line::from(truncate_spans(&spans, width)));
        if searching && cursor.is_none() {
            let col = if width == 0 {
                0
            } else {
                (prefix_width + shown_cursor).min(width - 1)
            };
            cursor = Some(CursorSpec { row, col });
        }
    }
    let remaining_cap = body_cap.saturating_sub(lines.len());
    if remaining_cap > 0 {
        if let Some(error) = error {
            lines.push(Line::from(Span::styled(
                truncate_with_ellipsis(&sanitize_inline(error), width),
                theme.warning,
            )));
        } else if let Some(tree) = tree {
            if tree.nodes.is_empty() {
                lines.push(placeholder_line("no entries", width, theme));
            } else {
                let query = filter.expanded_text();
                let rows = flatten_tree_filtered(tree, collapsed, filter_mode, &query);
                if rows.is_empty() {
                    let msg = if !query.trim().is_empty() {
                        "no matches"
                    } else {
                        "no entries"
                    };
                    lines.push(placeholder_line(msg, width, theme));
                } else {
                    let selected = selected.min(rows.len() - 1);
                    let preview = if remaining_cap >= 4 {
                        tree.nodes
                            .get(rows[selected].node_index)
                            .map(|node| summary_preview_lines(node, width, theme))
                            .unwrap_or_default()
                    } else {
                        Vec::new()
                    };
                    let preview_len = if !preview.is_empty() && remaining_cap > preview.len() {
                        preview.len()
                    } else {
                        0
                    };
                    let list_cap = remaining_cap.saturating_sub(preview_len);
                    let (offset, visible) = composer_window(rows.len(), selected, list_cap);
                    let leaf = tree
                        .leaf
                        .as_deref()
                        .or_else(|| tree.active_path.last().map(String::as_str));
                    for (index, row) in rows.iter().enumerate().skip(offset).take(visible) {
                        let text = tree_row_text_panned(row, tree, leaf, h_offset, width);
                        lines.push(styled_row(&text, index == selected, width, theme));
                    }
                    if preview_len > 0 {
                        lines.extend(preview);
                    }
                }
            }
        } else {
            lines.push(placeholder_line("loading...", width, theme));
        }
    }
    let mut title = if filter_mode == TreeFilterMode::Default {
        "Session tree".to_string()
    } else {
        format!("Session tree [{}]", filter_mode.label())
    };
    if h_offset > 0 {
        title.push_str(&format!(" (+{h_offset})"));
    }
    let hints = if editing_label.is_some() {
        HINTS_TREE_LABEL_EDIT
    } else if searching {
        HINTS_TREE_SEARCH
    } else if label_supported {
        HINTS_TREE_PICKER_LABELED
    } else {
        HINTS_TREE_PICKER
    };
    ModalView {
        title,
        lines,
        hints,
        cursor,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tree_row_text_panned_keeps_gutter_fixed() {
        let tree = SessionTreeResult {
            session_id: "s1".to_string(),
            leaf: None,
            active_path: Vec::new(),
            nodes: vec![SessionTreeNode {
                id: "n1".to_string(),
                parent_id: None,
                kind: "message".to_string(),
                role: Some("user".to_string()),
                label: Some("abcdefghijklmnopqrstuvwxyz".to_string()),
                user_label: None,
                summary: None,
                on_path: false,
            }],
        };
        let row = TreeRow {
            node_index: 0,
            depth: 1,
            prefix: "├─".to_string(),
            has_children: true,
            expanded: true,
            parent_row_index: None,
        };
        let rendered = tree_row_text_panned(&row, &tree, None, 8, 20);
        assert!(
            rendered.starts_with("├─▾ ‹"),
            "expected fixed gutter and pan indicator, got: {rendered}"
        );
    }

    #[test]
    fn tree_row_renders_user_label_badge_alongside_preview() {
        let tree = SessionTreeResult {
            session_id: "s1".to_string(),
            leaf: Some("n1".to_string()),
            active_path: vec!["n1".to_string()],
            nodes: vec![SessionTreeNode {
                id: "n1".to_string(),
                parent_id: None,
                kind: "message".to_string(),
                role: Some("user".to_string()),
                label: Some("initial prompt".to_string()),
                user_label: Some("checkpoint".to_string()),
                summary: None,
                on_path: true,
            }],
        };
        let row = TreeRow {
            node_index: 0,
            depth: 0,
            prefix: String::new(),
            has_children: false,
            expanded: false,
            parent_row_index: None,
        };
        let rendered = tree_row_text_panned(&row, &tree, Some("n1"), 0, 80);
        assert!(
            rendered.contains("[user] initial prompt [checkpoint] * (leaf)"),
            "{rendered}"
        );
    }
}
