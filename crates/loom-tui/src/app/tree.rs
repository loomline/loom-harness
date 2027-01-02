//! Session entry-tree picker state: deterministic flattening, filtering,
//! collapse state, key handling, and tree/leaf RPC outcome application.

use std::collections::{BTreeSet, HashMap};

use crossterm::event::{KeyCode, KeyModifiers};
use loom_app_client::{ClientError, SessionSwitchLeafResult, SessionTreeNode, SessionTreeResult};

use crate::action::ModalAction;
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
    /// Conversation entries without tool-role messages.
    NoTools,
    /// Only entries carrying a label or explicit `label` entry kind.
    LabeledOnly,
}

impl TreeFilterMode {
    /// Next filter mode in cycle order.
    ///
    /// Keeps `Default -> UserOnly -> All` consecutive so existing callers that
    /// press Tab once/twice reach `UserOnly`/`All`, then visits `NoTools` and
    /// `LabeledOnly` before wrapping back to `Default`.
    pub fn next(self) -> Self {
        match self {
            Self::Default => Self::UserOnly,
            Self::UserOnly => Self::All,
            Self::All => Self::NoTools,
            Self::NoTools => Self::LabeledOnly,
            Self::LabeledOnly => Self::Default,
        }
    }

    /// Short display label for the modal title.
    pub fn label(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::UserOnly => "user",
            Self::All => "all",
            Self::NoTools => "no-tools",
            Self::LabeledOnly => "labeled",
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
            | "session_metadata"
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
        TreeFilterMode::NoTools => {
            if is_internal_plumbing_kind(&node.kind) {
                return false;
            }
            if node.kind == "message" {
                return !matches!(node.role.as_deref(), Some("system" | "tool"));
            }
            true
        }
        TreeFilterMode::UserOnly => {
            (node.kind == "message" && node.role.as_deref() == Some("user"))
                || node.kind == "label"
                || node
                    .user_label
                    .as_deref()
                    .is_some_and(|label| !label.trim().is_empty())
        }
        TreeFilterMode::LabeledOnly => {
            node.kind == "label"
                || node
                    .user_label
                    .as_deref()
                    .is_some_and(|label| !label.trim().is_empty())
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
            .user_label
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

/// Step size (in display columns) for horizontal tree viewport panning.
pub(crate) const TREE_PAN_STEP: usize = 8;

/// Outcome of one key press handled by [`tree_picker_key_ext`].
#[derive(Debug)]
#[allow(dead_code)]
pub(crate) enum TreeAction {
    None,
    Close,
    Effect(Effect),
    SetLabel {
        entry_id: String,
        label: Option<String>,
    },
    CopyText(String),
}

/// Optional tree-picker state for horizontal panning and inline label editing.
#[allow(dead_code)]
pub(crate) struct TreeUiExtras<'a> {
    pub h_offset: &'a mut usize,
    pub editing_label: &'a mut Option<(String, Composer)>,
    pub label_supported: bool,
}

#[allow(dead_code)]
fn selected_node_copy_text(node: &SessionTreeNode) -> String {
    node.summary
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            node.label
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or(node.id.as_str())
        .to_string()
}

/// Handle one key press for an open tree picker with horizontal viewport
/// panning, inline label editing, and entry text copy support.
#[allow(dead_code)]
pub(crate) fn tree_picker_key_ext(
    state: TreePickerState<'_>,
    extras: TreeUiExtras<'_>,
    key: KeyStroke,
    action: Option<ModalAction>,
    width: usize,
) -> TreeAction {
    let TreeUiExtras {
        h_offset,
        editing_label,
        label_supported,
    } = extras;

    if let Some((entry_id, composer)) = editing_label.as_mut() {
        match action {
            Some(ModalAction::Cancel) => {
                *editing_label = None;
                return TreeAction::None;
            }
            Some(ModalAction::Confirm) => {
                let target_id = entry_id.clone();
                let trimmed = composer.expanded_text().trim().to_string();
                let label = (!trimmed.is_empty()).then_some(trimmed);
                *editing_label = None;
                return TreeAction::SetLabel {
                    entry_id: target_id,
                    label,
                };
            }
            Some(
                ModalAction::Up
                | ModalAction::Down
                | ModalAction::PageUp
                | ModalAction::PageDown
                | ModalAction::Top
                | ModalAction::Bottom,
            ) => return TreeAction::None,
            _ => {
                if !matches!(key.code, KeyCode::Up | KeyCode::Down) {
                    composer.handle_edit_key(key, width);
                }
                return TreeAction::None;
            }
        }
    }

    let TreePickerState {
        tree,
        selected,
        collapsed,
        filter_mode,
        filter,
        searching,
    } = state;

    if !*searching && let Some(tree_data) = tree {
        let query = filter.expanded_text();
        let rows = flatten_tree_filtered(tree_data, collapsed, *filter_mode, &query);
        if !rows.is_empty() {
            let current = (*selected).min(rows.len() - 1);
            let row = &rows[current];
            let node = &tree_data.nodes[row.node_index];
            let is_ctrl_l = matches!(key.code, KeyCode::Char(ch) if ch.eq_ignore_ascii_case(&'l'))
                && key.modifiers.contains(KeyModifiers::CONTROL);
            let is_ctrl_c = matches!(key.code, KeyCode::Char(ch) if ch.eq_ignore_ascii_case(&'c'))
                && key.modifiers.contains(KeyModifiers::CONTROL);
            let is_shift_left =
                key.code == KeyCode::Left && key.modifiers.contains(KeyModifiers::SHIFT);
            let is_shift_right =
                key.code == KeyCode::Right && key.modifiers.contains(KeyModifiers::SHIFT);
            if is_shift_left {
                *h_offset = h_offset.saturating_sub(TREE_PAN_STEP);
                return TreeAction::None;
            }
            if is_shift_right {
                *h_offset = h_offset.saturating_add(TREE_PAN_STEP);
                return TreeAction::None;
            }
            if is_ctrl_l || plain_char(key) == Some('l') {
                if label_supported {
                    let mut composer = Composer::new();
                    composer.set_text(node.user_label.as_deref().unwrap_or(""));
                    *editing_label = Some((node.id.clone(), composer));
                }
                return TreeAction::None;
            }
            if is_ctrl_c || plain_char(key) == Some('y') {
                return TreeAction::CopyText(selected_node_copy_text(node));
            }
            if let Some(ch) = plain_char(key) {
                match ch {
                    'h' => {
                        *h_offset = h_offset.saturating_sub(TREE_PAN_STEP);
                        return TreeAction::None;
                    }
                    'H' => {
                        *h_offset = 0;
                        return TreeAction::None;
                    }
                    'L' => {
                        *h_offset = h_offset.saturating_add(TREE_PAN_STEP);
                        return TreeAction::None;
                    }
                    _ => {}
                }
            }
            // Fall back to horizontal panning when Left/Right cannot fold/unfold.
            match action {
                Some(ModalAction::Prev)
                    if !(row.has_children && row.expanded) && row.parent_row_index.is_none() =>
                {
                    *h_offset = h_offset.saturating_sub(TREE_PAN_STEP);
                    return TreeAction::None;
                }
                Some(ModalAction::Next) if !(row.has_children && !row.expanded) => {
                    *h_offset = h_offset.saturating_add(TREE_PAN_STEP);
                    return TreeAction::None;
                }
                _ => {}
            }
        }
    }

    match tree_picker_key(
        TreePickerState {
            tree,
            selected,
            collapsed,
            filter_mode,
            filter,
            searching,
        },
        key,
        action,
        width,
    ) {
        ModalKeyOutcome::None => TreeAction::None,
        ModalKeyOutcome::Close => TreeAction::Close,
        ModalKeyOutcome::Effect(effect) | ModalKeyOutcome::CloseWith(effect) => {
            TreeAction::Effect(effect)
        }
        _ => TreeAction::None,
    }
}

/// Handle one key press for an open tree picker.
pub(crate) fn tree_picker_key(
    state: TreePickerState<'_>,
    key: KeyStroke,
    action: Option<ModalAction>,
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
            Some(ModalAction::Cancel) => {
                filter.set_text("");
                *searching = false;
                *selected = 0;
                return ModalKeyOutcome::None;
            }
            Some(ModalAction::Confirm) => {
                *searching = false;
                return ModalKeyOutcome::None;
            }
            Some(
                ModalAction::Up
                | ModalAction::Down
                | ModalAction::PageUp
                | ModalAction::PageDown
                | ModalAction::Top
                | ModalAction::Bottom,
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
    if action == Some(ModalAction::Cancel) {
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
        Some(ModalAction::Up) => *selected = move_selection(current, -1, len),
        Some(ModalAction::Down) => *selected = move_selection(current, 1, len),
        Some(ModalAction::PageUp) => {
            *selected = move_selection(current, -(MODAL_SCROLL_PAGE as isize), len);
        }
        Some(ModalAction::PageDown) => {
            *selected = move_selection(current, MODAL_SCROLL_PAGE as isize, len);
        }
        Some(ModalAction::Top) => *selected = 0,
        Some(ModalAction::Bottom) => *selected = len - 1,
        Some(ModalAction::Prev) => {
            let row = &rows[current];
            if row.has_children && row.expanded {
                collapsed.insert(tree.nodes[row.node_index].id.clone());
                let new_len = flatten_tree_filtered(tree, collapsed, *filter_mode, &query).len();
                *selected = current.min(new_len.saturating_sub(1));
            } else if let Some(parent_row) = row.parent_row_index {
                *selected = parent_row;
            }
        }
        Some(ModalAction::Next) => {
            let row = &rows[current];
            if row.has_children && !row.expanded {
                collapsed.remove(&tree.nodes[row.node_index].id);
            }
        }
        Some(ModalAction::Confirm) => {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_node(
        id: &str,
        parent_id: Option<&str>,
        kind: &str,
        role: Option<&str>,
        label: Option<&str>,
        summary: Option<&str>,
    ) -> SessionTreeNode {
        SessionTreeNode {
            id: id.to_string(),
            parent_id: parent_id.map(str::to_string),
            kind: kind.to_string(),
            role: role.map(str::to_string),
            label: label.map(str::to_string),
            user_label: None,
            summary: summary.map(str::to_string),
            on_path: true,
        }
    }

    #[test]
    fn tree_filter_mode_cycles_through_five_modes() {
        let mut mode = TreeFilterMode::Default;
        let mut seen = vec![mode];
        for _ in 0..5 {
            mode = mode.next();
            seen.push(mode);
        }
        assert_eq!(
            seen,
            vec![
                TreeFilterMode::Default,
                TreeFilterMode::UserOnly,
                TreeFilterMode::All,
                TreeFilterMode::NoTools,
                TreeFilterMode::LabeledOnly,
                TreeFilterMode::Default,
            ]
        );
    }

    #[test]
    fn user_only_filter_includes_nodes_with_user_label() {
        let mut assistant = sample_node("a1", None, "message", Some("assistant"), None, None);
        assistant.user_label = Some("checkpoint".to_string());
        let plain_assistant = sample_node("a2", None, "message", Some("assistant"), None, None);
        assert!(node_matches_mode(&assistant, TreeFilterMode::UserOnly));
        assert!(!node_matches_mode(
            &plain_assistant,
            TreeFilterMode::UserOnly
        ));
        assert_eq!(TreeFilterMode::NoTools.label(), "no-tools");
        assert_eq!(TreeFilterMode::LabeledOnly.label(), "labeled");
    }

    #[test]
    fn tree_no_tools_and_labeled_only_filter_correctly() {
        let mut tagged = sample_node(
            "a1",
            Some("u1"),
            "message",
            Some("assistant"),
            Some("reply"),
            None,
        );
        tagged.user_label = Some("checkpoint".to_string());
        let tree = SessionTreeResult {
            session_id: "s1".to_string(),
            leaf: Some("t1".to_string()),
            active_path: Vec::new(),
            nodes: vec![
                sample_node("u1", None, "message", Some("user"), Some("hello"), None),
                tagged,
                sample_node(
                    "sm1",
                    Some("a1"),
                    "session_metadata",
                    None,
                    Some("meta"),
                    None,
                ),
                sample_node(
                    "t1",
                    Some("sm1"),
                    "message",
                    Some("tool"),
                    Some("out"),
                    None,
                ),
                sample_node("l1", Some("t1"), "label", None, Some("pin"), None),
                sample_node("m1", Some("l1"), "model_change", None, None, None),
            ],
        };
        let empty = BTreeSet::new();
        let default_ids: Vec<&str> =
            flatten_tree_filtered(&tree, &empty, TreeFilterMode::Default, "")
                .into_iter()
                .map(|row| tree.nodes[row.node_index].id.as_str())
                .collect();
        assert_eq!(default_ids, vec!["u1", "a1", "t1", "l1", "m1"]);

        let no_tools: Vec<&str> = flatten_tree_filtered(&tree, &empty, TreeFilterMode::NoTools, "")
            .into_iter()
            .map(|row| tree.nodes[row.node_index].id.as_str())
            .collect();
        assert_eq!(no_tools, vec!["u1", "a1", "l1", "m1"]);

        let labeled: Vec<&str> =
            flatten_tree_filtered(&tree, &empty, TreeFilterMode::LabeledOnly, "")
                .into_iter()
                .map(|row| tree.nodes[row.node_index].id.as_str())
                .collect();
        assert_eq!(labeled, vec!["a1", "l1"]);
    }

    #[test]
    fn tree_picker_ext_supports_pan_label_edit_and_copy() {
        let tree = SessionTreeResult {
            session_id: "s1".to_string(),
            leaf: Some("u1".to_string()),
            active_path: Vec::new(),
            nodes: vec![sample_node(
                "u1",
                None,
                "message",
                Some("user"),
                Some("hello world"),
                Some("full summary text"),
            )],
        };
        let mut selected = 0;
        let mut collapsed = BTreeSet::new();
        let mut filter_mode = TreeFilterMode::Default;
        let mut filter = Composer::new();
        let mut searching = false;
        let mut h_offset = 0;
        let mut editing_label = None;

        // Horizontal pan right and left.
        let out = tree_picker_key_ext(
            TreePickerState {
                tree: Some(&tree),
                selected: &mut selected,
                collapsed: &mut collapsed,
                filter_mode: &mut filter_mode,
                filter: &mut filter,
                searching: &mut searching,
            },
            TreeUiExtras {
                h_offset: &mut h_offset,
                editing_label: &mut editing_label,
                label_supported: true,
            },
            KeyStroke::new(KeyCode::Right, KeyModifiers::NONE),
            Some(ModalAction::Next),
            40,
        );
        assert!(matches!(out, TreeAction::None));
        assert_eq!(h_offset, TREE_PAN_STEP);

        // Copy full text prefers summary over label.
        let copied = tree_picker_key_ext(
            TreePickerState {
                tree: Some(&tree),
                selected: &mut selected,
                collapsed: &mut collapsed,
                filter_mode: &mut filter_mode,
                filter: &mut filter,
                searching: &mut searching,
            },
            TreeUiExtras {
                h_offset: &mut h_offset,
                editing_label: &mut editing_label,
                label_supported: true,
            },
            KeyStroke::new(KeyCode::Char('y'), KeyModifiers::NONE),
            None,
            40,
        );
        assert!(matches!(copied, TreeAction::CopyText(ref text) if text == "full summary text"));

        // Enter label edit mode via 'l', replace text, confirm via Enter.
        let _ = tree_picker_key_ext(
            TreePickerState {
                tree: Some(&tree),
                selected: &mut selected,
                collapsed: &mut collapsed,
                filter_mode: &mut filter_mode,
                filter: &mut filter,
                searching: &mut searching,
            },
            TreeUiExtras {
                h_offset: &mut h_offset,
                editing_label: &mut editing_label,
                label_supported: true,
            },
            KeyStroke::new(KeyCode::Char('l'), KeyModifiers::NONE),
            None,
            40,
        );
        assert!(editing_label.is_some());
        if let Some((_, ref mut composer)) = editing_label {
            assert_eq!(composer.expanded_text(), "");
            composer.set_text("milestone");
        }
        let saved = tree_picker_key_ext(
            TreePickerState {
                tree: Some(&tree),
                selected: &mut selected,
                collapsed: &mut collapsed,
                filter_mode: &mut filter_mode,
                filter: &mut filter,
                searching: &mut searching,
            },
            TreeUiExtras {
                h_offset: &mut h_offset,
                editing_label: &mut editing_label,
                label_supported: true,
            },
            KeyStroke::new(KeyCode::Enter, KeyModifiers::NONE),
            Some(ModalAction::Confirm),
            40,
        );
        assert!(matches!(
            saved,
            TreeAction::SetLabel { ref entry_id, ref label }
                if entry_id == "u1" && label.as_deref() == Some("milestone")
        ));
        assert!(editing_label.is_none());

        // When user_label is set, 'l' prefills from user_label rather than preview label.
        let mut labeled_tree = tree.clone();
        labeled_tree.nodes[0].user_label = Some("existing-pin".to_string());
        let _ = tree_picker_key_ext(
            TreePickerState {
                tree: Some(&labeled_tree),
                selected: &mut selected,
                collapsed: &mut collapsed,
                filter_mode: &mut filter_mode,
                filter: &mut filter,
                searching: &mut searching,
            },
            TreeUiExtras {
                h_offset: &mut h_offset,
                editing_label: &mut editing_label,
                label_supported: true,
            },
            KeyStroke::new(KeyCode::Char('l'), KeyModifiers::NONE),
            None,
            40,
        );
        let (_, prefilled) = editing_label.take().expect("expected label composer");
        assert_eq!(prefilled.expanded_text(), "existing-pin");

        // When label_supported is false, 'l' does not enter label edit mode.
        let _ = tree_picker_key_ext(
            TreePickerState {
                tree: Some(&tree),
                selected: &mut selected,
                collapsed: &mut collapsed,
                filter_mode: &mut filter_mode,
                filter: &mut filter,
                searching: &mut searching,
            },
            TreeUiExtras {
                h_offset: &mut h_offset,
                editing_label: &mut editing_label,
                label_supported: false,
            },
            KeyStroke::new(KeyCode::Char('l'), KeyModifiers::NONE),
            None,
            40,
        );
        assert!(editing_label.is_none());
    }
}
