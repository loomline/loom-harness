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
    "Enter switch · s sum · f fork · ←/→ fold · Tab mode · / find · Esc";
const HINTS_TREE_SEARCH: &str = "Enter commit · ↑/↓ move · Esc clear search";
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

fn tree_row_text(row: &TreeRow, tree: &SessionTreeResult, leaf: Option<&str>) -> String {
    let node = &tree.nodes[row.node_index];
    let toggle = if row.has_children {
        if row.expanded { "▾ " } else { "▸ " }
    } else {
        "  "
    };
    let mut text = format!(
        "{}{}[{}] {}",
        row.prefix,
        toggle,
        node_tag(node),
        node_label(node)
    );
    if node.on_path {
        text.push_str(" *");
    }
    if leaf == Some(node.id.as_str()) {
        text.push_str(" (leaf)");
    }
    text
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
    let show_filter = searching || !filter.is_empty();
    if show_filter && body_cap > 0 {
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
        if searching {
            let col = if width == 0 {
                0
            } else {
                (prefix_width + shown_cursor).min(width - 1)
            };
            cursor = Some(CursorSpec { row: 0, col });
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
                        let text = tree_row_text(row, tree, leaf);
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
    let title = if filter_mode == TreeFilterMode::Default {
        "Session tree".to_string()
    } else {
        format!("Session tree [{}]", filter_mode.label())
    };
    ModalView {
        title,
        lines,
        hints: if searching {
            HINTS_TREE_SEARCH
        } else {
            HINTS_TREE_PICKER
        },
        cursor,
    }
}
