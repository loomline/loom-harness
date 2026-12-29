//! Session entry-tree picker state: deterministic flattening, filtering,
//! collapse state, key handling, and tree/leaf RPC outcome application.

use std::collections::{BTreeSet, HashMap};

use crossterm::event::{KeyCode, KeyModifiers};
use loom_app_client::{ClientError, SessionSwitchLeafResult, SessionTreeNode, SessionTreeResult};

use crate::action::Action;
use crate::editor::Composer;
use crate::input::KeyStroke;

use super::effects::Effect;
use super::modal_keys::{ModalKeyOutcome, move_selection, plain_char};
use super::modals::{MODAL_SCROLL_PAGE, Modal};
use super::state::AppState;

/// Filter mode controlling which session tree entries are visible.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TreeFilterMode {
    /// Conversation entries; skips internal plumbing entries and reparents
    /// visible children to their nearest visible ancestor.
    #[default]
    Default,
    /// User messages and labeled entries only.
    UserOnly,
    /// Every entry reported by the server.
    All,
}

impl TreeFilterMode {
    /// Next filter mode in cycle order.
    pub fn next(self) -> Self {
        match self {
            Self::Default => Self::UserOnly,
            Self::UserOnly => Self::All,
            Self::All => Self::Default,
        }
    }

    /// Short display label for the modal title.
    pub fn label(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::UserOnly => "user",
            Self::All => "all",
        }
    }
}

/// One visible row of the flattened session tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TreeRow {
    /// Index into [`SessionTreeResult::nodes`].
    pub node_index: usize,
    /// Nesting depth; increments only when a parent has more than one visible child.
    pub depth: usize,
    /// Branch connector prefix drawn before the expand/collapse marker.
    pub prefix: String,
    /// Whether the node has visible children in the tree.
    pub has_children: bool,
    /// Whether the node's children are currently visible.
    pub expanded: bool,
    /// Index of this row's visible parent row in the flattened slice, if any.
    pub parent_row_index: Option<usize>,
}

fn is_internal_plumbing_kind(kind: &str) -> bool {
    matches!(
        kind,
        "usage"
            | "prompt_snapshot"
            | "invocation_started"
            | "invocation_ended"
            | "operation_intent"
            | "operation_outcome"
            | "extension_state"
            | "state_delta"
    )
}

fn node_matches_mode(node: &SessionTreeNode, mode: TreeFilterMode) -> bool {
    match mode {
        TreeFilterMode::All => true,
        TreeFilterMode::Default => {
            if is_internal_plumbing_kind(&node.kind) {
                return false;
            }
            if node.kind == "message" {
                return !matches!(node.role.as_deref(), Some("system"));
            }
            true
        }
        TreeFilterMode::UserOnly => {
            (node.kind == "message" && node.role.as_deref() == Some("user")) || node.kind == "label"
        }
    }
}

fn node_matches_query(node: &SessionTreeNode, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    node.id.to_lowercase().contains(needle)
        || node.kind.to_lowercase().contains(needle)
        || node
            .role
            .as_deref()
            .is_some_and(|role| role.to_lowercase().contains(needle))
        || node
            .label
            .as_deref()
            .is_some_and(|label| label.to_lowercase().contains(needle))
        || node
            .summary
            .as_deref()
            .is_some_and(|summary| summary.to_lowercase().contains(needle))
}

fn nearest_visible_ancestor(
    start: usize,
    nodes: &[SessionTreeNode],
    index_by_id: &HashMap<&str, usize>,
    visible: &[bool],
) -> Option<usize> {
    let mut hops = 0usize;
    let mut current = nodes[start]
        .parent_id
        .as_deref()
        .and_then(|parent_id| index_by_id.get(parent_id).copied());
    while let Some(idx) = current {
        if idx == start || hops >= nodes.len() {
            return None;
        }
        if visible[idx] {
            return Some(idx);
        }
        hops += 1;
        current = nodes[idx]
            .parent_id
            .as_deref()
            .and_then(|parent_id| index_by_id.get(parent_id).copied());
    }
    None
}

/// Flatten the session tree into visible rows in pre-order with no filtering.
#[cfg(test)]
#[allow(dead_code)]
pub(crate) fn flatten_tree(tree: &SessionTreeResult, collapsed: &BTreeSet<String>) -> Vec<TreeRow> {
    flatten_tree_filtered(tree, collapsed, TreeFilterMode::All, "")
}

/// Flatten the session tree into visible rows in pre-order.
///
/// Filtered-out nodes are skipped and their visible descendants are reparented
/// to their nearest visible ancestor. Indentation depth increases only when a
/// parent has more than one visible child, keeping linear chains at a single
/// visual column.
pub(crate) fn flatten_tree_filtered(
    tree: &SessionTreeResult,
    collapsed: &BTreeSet<String>,
    filter_mode: TreeFilterMode,
    query: &str,
) -> Vec<TreeRow> {
    let mut index_by_id: HashMap<&str, usize> = HashMap::new();
    for (index, node) in tree.nodes.iter().enumerate() {
        index_by_id.entry(node.id.as_str()).or_insert(index);
    }
    let needle = query.trim().to_lowercase();
    let visible: Vec<bool> = tree
        .nodes
        .iter()
        .map(|node| node_matches_mode(node, filter_mode) && node_matches_query(node, &needle))
        .collect();
    if !visible.iter().any(|&v| v) {
        return Vec::new();
    }

    let mut children: Vec<Vec<usize>> = vec![Vec::new(); tree.nodes.len()];
    let mut roots = Vec::new();
    for index in 0..tree.nodes.len() {
        if !visible[index] {
            continue;
        }
        match nearest_visible_ancestor(index, &tree.nodes, &index_by_id, &visible) {
            Some(parent_index) => children[parent_index].push(index),
            None => roots.push(index),
        }
    }

    let mut rows: Vec<TreeRow> = Vec::new();
    let mut visited = vec![false; tree.nodes.len()];
    let mut stack: Vec<(usize, usize, String, String, Option<usize>)> = roots
        .into_iter()
        .rev()
        .map(|index| (index, 0, String::new(), String::new(), None))
        .collect();
    let mut next_unvisited = 0;
    while next_unvisited < tree.nodes.len() && !visible[next_unvisited] {
        next_unvisited += 1;
    }
    if stack.is_empty() && next_unvisited < tree.nodes.len() {
        stack.push((next_unvisited, 0, String::new(), String::new(), None));
    }
    while let Some((index, depth, prefix, descendants_indent, parent_row_index)) = stack.pop() {
        if visited[index] || !visible[index] {
            continue;
        }
        visited[index] = true;
        let child_indices: Vec<usize> = children[index]
            .iter()
            .copied()
            .filter(|child| !visited[*child] && visible[*child])
            .collect();
        let node = &tree.nodes[index];
        let has_children = !child_indices.is_empty();
        let expanded = has_children && !collapsed.contains(node.id.as_str());
        let row_index = rows.len();
        rows.push(TreeRow {
            node_index: index,
            depth,
            prefix,
            has_children,
            expanded,
            parent_row_index,
        });
        if expanded {
            let count = child_indices.len();
            if count == 1 {
                // Keep single-child linear chains at the parent's visual column
                // so deep turns never push node labels off-screen.
                let child = child_indices[0];
                stack.push((
                    child,
                    depth,
                    descendants_indent.clone(),
                    descendants_indent,
                    Some(row_index),
                ));
            } else {
                for (position, child) in child_indices.into_iter().enumerate().rev() {
                    let is_last = position + 1 == count;
                    let connector = if is_last { "└─" } else { "├─" };
                    let continuation = if is_last { "  " } else { "│ " };
                    stack.push((
                        child,
                        depth + 1,
                        format!("{descendants_indent}{connector}"),
                        format!("{descendants_indent}{continuation}"),
                        Some(row_index),
                    ));
                }
            }
        } else if has_children {
            // Mark hidden descendants visited so the orphan/cycle fallback does
            // not surface collapsed nodes as new roots.
            let mut skipped = child_indices;
            while let Some(child) = skipped.pop() {
                if visited[child] {
                    continue;
                }
                visited[child] = true;
                skipped.extend(
                    children[child]
                        .iter()
                        .copied()
                        .filter(|c| !visited[*c] && visible[*c]),
                );
            }
        }
        while next_unvisited < tree.nodes.len()
            && (visited[next_unvisited] || !visible[next_unvisited])
        {
            next_unvisited += 1;
        }
        if stack.is_empty() && next_unvisited < tree.nodes.len() {
            stack.push((next_unvisited, 0, String::new(), String::new(), None));
        }
    }
    rows
}

fn switch_selected(tree: &SessionTreeResult, row: &TreeRow, summarize: bool) -> ModalKeyOutcome {
    let node = &tree.nodes[row.node_index];
    if tree.leaf.as_deref() == Some(node.id.as_str()) {
        return ModalKeyOutcome::None;
    }
    ModalKeyOutcome::Effect(Effect::SwitchLeaf {
        entry_id: node.id.clone(),
        summarize,
    })
}

pub(crate) struct TreePickerState<'a> {
    pub tree: Option<&'a SessionTreeResult>,
    pub selected: &'a mut usize,
    pub collapsed: &'a mut BTreeSet<String>,
    pub filter_mode: &'a mut TreeFilterMode,
    pub filter: &'a mut Composer,
    pub searching: &'a mut bool,
}

fn select_matching_node(
    tree: &SessionTreeResult,
    rows: &[TreeRow],
    target_id: Option<&str>,
) -> usize {
    target_id
        .and_then(|id| {
            rows.iter().position(|row| {
                tree.nodes
                    .get(row.node_index)
                    .is_some_and(|node| node.id == id)
            })
        })
        .unwrap_or(0)
}

/// Handle one key press for an open tree picker.
pub(crate) fn tree_picker_key(
    state: TreePickerState<'_>,
    key: KeyStroke,
    action: Option<Action>,
    width: usize,
) -> ModalKeyOutcome {
    let TreePickerState {
        tree,
        selected,
        collapsed,
        filter_mode,
        filter,
        searching,
    } = state;
    if *searching {
        match action {
            Some(Action::ModalCancel) => {
                filter.set_text("");
                *searching = false;
                *selected = 0;
                return ModalKeyOutcome::None;
            }
            Some(Action::ModalConfirm) => {
                *searching = false;
                return ModalKeyOutcome::None;
            }
            Some(
                Action::ModalUp
                | Action::ModalDown
                | Action::ModalPageUp
                | Action::ModalPageDown
                | Action::ModalTop
                | Action::ModalBottom,
            ) => {}
            _ => {
                if !matches!(key.code, KeyCode::Up | KeyCode::Down) {
                    let before = filter.expanded_text();
                    if filter.handle_edit_key(key, width) && filter.expanded_text() != before {
                        *selected = 0;
                    }
                }
                return ModalKeyOutcome::None;
            }
        }
    }
    if action == Some(Action::ModalCancel) {
        return ModalKeyOutcome::Close;
    }
    let Some(tree) = tree else {
        return ModalKeyOutcome::None;
    };
    let query = filter.expanded_text();
    let rows = flatten_tree_filtered(tree, collapsed, *filter_mode, &query);
    if !*searching && key.code == KeyCode::Tab && key.modifiers == KeyModifiers::NONE {
        let current_id = rows
            .get(*selected)
            .and_then(|row| tree.nodes.get(row.node_index))
            .map(|node| node.id.clone());
        *filter_mode = filter_mode.next();
        let next_rows = flatten_tree_filtered(tree, collapsed, *filter_mode, &query);
        *selected = if next_rows.is_empty() {
            0
        } else {
            select_matching_node(tree, &next_rows, current_id.as_deref())
        };
        return ModalKeyOutcome::None;
    }
    if !*searching && plain_char(key) == Some('/') {
        *searching = true;
        return ModalKeyOutcome::None;
    }
    if rows.is_empty() {
        return ModalKeyOutcome::None;
    }
    let len = rows.len();
    let current = (*selected).min(len - 1);
    *selected = current;
    match action {
        Some(Action::ModalUp) => *selected = move_selection(current, -1, len),
        Some(Action::ModalDown) => *selected = move_selection(current, 1, len),
        Some(Action::ModalPageUp) => {
            *selected = move_selection(current, -(MODAL_SCROLL_PAGE as isize), len);
        }
        Some(Action::ModalPageDown) => {
            *selected = move_selection(current, MODAL_SCROLL_PAGE as isize, len);
        }
        Some(Action::ModalTop) => *selected = 0,
        Some(Action::ModalBottom) => *selected = len - 1,
        Some(Action::ModalPrev) => {
            let row = &rows[current];
            if row.has_children && row.expanded {
                collapsed.insert(tree.nodes[row.node_index].id.clone());
                let new_len = flatten_tree_filtered(tree, collapsed, *filter_mode, &query).len();
                *selected = current.min(new_len.saturating_sub(1));
            } else if let Some(parent_row) = row.parent_row_index {
                *selected = parent_row;
            }
        }
        Some(Action::ModalNext) => {
            let row = &rows[current];
            if row.has_children && !row.expanded {
                collapsed.remove(&tree.nodes[row.node_index].id);
            }
        }
        Some(Action::ModalConfirm) => {
            return switch_selected(tree, &rows[current], false);
        }
        Some(_) => return ModalKeyOutcome::None,
        None => {
            if let Some(ch) = plain_char(key) {
                match ch.to_ascii_lowercase() {
                    's' => return switch_selected(tree, &rows[current], true),
                    'f' => {
                        let id = tree.nodes[rows[current].node_index].id.clone();
                        return ModalKeyOutcome::Effect(Effect::Fork(Some(id)));
                    }
                    _ => {}
                }
            }
        }
    }
    ModalKeyOutcome::None
}

impl AppState {
    fn apply_tree(&mut self, tree: SessionTreeResult) {
        let empty = BTreeSet::new();
        for modal in self.modals.iter_mut() {
            if let Modal::TreePicker {
                tree: slot,
                selected,
                collapsed,
                filter_mode,
                filter,
                searching,
                error,
            } = modal
            {
                let rows =
                    flatten_tree_filtered(&tree, &empty, *filter_mode, &filter.expanded_text());
                let selected_index = select_matching_node(&tree, &rows, tree.leaf.as_deref());
                *slot = Some(tree.clone());
                *selected = selected_index;
                *collapsed = BTreeSet::new();
                *searching = false;
                *error = None;
            }
        }
    }

    /// Apply the result of `session/tree` to an open tree picker.
    pub(crate) fn apply_tree_outcome(
        &mut self,
        session_id: String,
        result: Result<SessionTreeResult, ClientError>,
    ) -> Vec<Effect> {
        if session_id != self.session_id
            || !self
                .modals
                .iter()
                .any(|modal| matches!(modal, Modal::TreePicker { .. }))
        {
            return Vec::new();
        }
        match result {
            Ok(tree) => {
                if tree.session_id == self.session_id {
                    self.apply_tree(tree);
                }
            }
            Err(error) => {
                let message = format!("load tree: {error}");
                for modal in self.modals.iter_mut() {
                    if let Modal::TreePicker { error: slot, .. } = modal {
                        *slot = Some(message.clone());
                    }
                }
                self.report_error("load tree", &error);
            }
        }
        Vec::new()
    }

    /// Apply the result of `session/switch_leaf` to an open tree picker.
    pub(crate) fn apply_switch_leaf_outcome(
        &mut self,
        session_id: String,
        result: Result<SessionSwitchLeafResult, ClientError>,
    ) -> Vec<Effect> {
        if session_id != self.session_id {
            return Vec::new();
        }
        match result {
            Ok(switched) => {
                if switched.session_id != self.session_id {
                    return Vec::new();
                }
                self.modals
                    .retain(|modal| !matches!(modal, Modal::TreePicker { .. }));
                vec![Effect::ReloadTranscript]
            }
            Err(error) => {
                let message = format!("switch leaf: {error}");
                for modal in self.modals.iter_mut() {
                    if let Modal::TreePicker { error: slot, .. } = modal {
                        *slot = Some(message.clone());
                    }
                }
                self.report_error("switch leaf", &error);
                Vec::new()
            }
        }
    }
}
