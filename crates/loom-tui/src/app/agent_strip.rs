//! Unified bottom vertical agent selector state and navigation.
//!
//! Visible whenever at least one subsession or pending child approval is
//! tracked on the current tab. Keeps a single scrollable window of at most
//! [`AGENT_STRIP_MAX_VISIBLE_ROWS`] entries: `main` (or the owning parent when
//! viewing a child tab) followed by tracked subsessions and any child sessions
//! with pending approvals not yet described by `SubsessionUpdated`.

use std::collections::{BTreeSet, HashSet};

use loom_app_client::{SubsessionDescriptor, SubsessionState};

use super::effects::{Effect, SessionTarget};
use super::state::AppState;

/// Maximum number of vertical agent rows rendered below the composer at once.
pub const AGENT_STRIP_MAX_VISIBLE_ROWS: usize = 3;

/// One row displayed in the bottom vertical agent strip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentStripEntry {
    pub session_id: String,
    pub label: String,
    pub is_main: bool,
    pub state: Option<SubsessionState>,
    pub pending_approvals: usize,
    pub color: Option<String>,
    pub depth: usize,
    pub duration_ms: Option<u64>,
    pub started_at_ms: Option<u64>,
    pub last_activity_at_ms: Option<u64>,
    pub current_activity: Option<String>,
}

/// Interactive focus, selection, scroll, and last-rendered hit rect for the
/// bottom vertical agent strip.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentStripState {
    pub focused: bool,
    pub selected: usize,
    pub scroll_offset: usize,
    pub last_rect: Option<(u16, u16, u16, u16)>,
}

impl AgentStripState {
    pub fn unfocus(&mut self) {
        self.focused = false;
    }

    pub fn clamp(&mut self, len: usize) {
        if len == 0 {
            self.focused = false;
            self.selected = 0;
            self.scroll_offset = 0;
            return;
        }
        if self.selected >= len {
            self.selected = len - 1;
        }
        self.sync_scroll(len);
    }

    pub fn sync_scroll(&mut self, len: usize) {
        let visible = len.min(AGENT_STRIP_MAX_VISIBLE_ROWS);
        if visible == 0 {
            self.scroll_offset = 0;
            return;
        }
        if self.selected < self.scroll_offset {
            self.scroll_offset = self.selected;
        } else if self.selected >= self.scroll_offset + visible {
            self.scroll_offset = self.selected + 1 - visible;
        }
        let max_offset = len.saturating_sub(visible);
        if self.scroll_offset > max_offset {
            self.scroll_offset = max_offset;
        }
    }

    pub fn visible_range(&self, len: usize) -> (usize, usize) {
        if len == 0 {
            return (0, 0);
        }
        let visible = len.min(AGENT_STRIP_MAX_VISIBLE_ROWS);
        let max_offset = len.saturating_sub(visible);
        let offset = self.scroll_offset.min(max_offset);
        (offset, offset + visible)
    }

    pub fn hit_test_row(&self, column: u16, row: u16, len: usize) -> Option<usize> {
        let (x, y, width, height) = self.last_rect?;
        if width == 0 || height == 0 {
            return None;
        }
        if column < x || column >= x.saturating_add(width) {
            return None;
        }
        if row < y || row >= y.saturating_add(height) {
            return None;
        }
        let (offset, end) = self.visible_range(len);
        let index = offset + (row - y) as usize;
        (index < end).then_some(index)
    }
}

fn subsession_visible_in_strip(state: &AppState, desc: &SubsessionDescriptor) -> bool {
    if !state.dismissed_subsessions.contains(&desc.child_session_id) {
        return true;
    }
    matches!(desc.state, SubsessionState::Running)
        || state.child_pending_approvals_for(&desc.child_session_id) > 0
        || desc.pending_approvals > 0
}

fn order_strip_descriptors<'a>(
    descriptors: &[&'a SubsessionDescriptor],
) -> Vec<(usize, &'a SubsessionDescriptor)> {
    let ids: HashSet<&str> = descriptors
        .iter()
        .map(|d| d.child_session_id.as_str())
        .collect();
    let mut visited: HashSet<&str> = HashSet::new();
    let mut out = Vec::with_capacity(descriptors.len());

    fn visit<'a>(
        desc: &'a SubsessionDescriptor,
        tree_depth: usize,
        descriptors: &[&'a SubsessionDescriptor],
        visited: &mut HashSet<&'a str>,
        out: &mut Vec<(usize, &'a SubsessionDescriptor)>,
    ) {
        if !visited.insert(desc.child_session_id.as_str()) {
            return;
        }
        let depth = desc.depth.unwrap_or(0).max(tree_depth);
        out.push((depth, desc));
        for child in descriptors {
            if child.parent_session_id == desc.child_session_id {
                visit(child, depth + 1, descriptors, visited, out);
            }
        }
    }

    for desc in descriptors {
        let has_parent = desc.parent_session_id != desc.child_session_id
            && ids.contains(desc.parent_session_id.as_str());
        if !has_parent {
            visit(
                desc,
                desc.depth.unwrap_or(0),
                descriptors,
                &mut visited,
                &mut out,
            );
        }
    }
    for desc in descriptors {
        if !visited.contains(desc.child_session_id.as_str()) {
            visit(
                desc,
                desc.depth.unwrap_or(0),
                descriptors,
                &mut visited,
                &mut out,
            );
        }
    }
    out
}

/// True when the bottom vertical agent strip should be shown for `state`.
pub fn agent_strip_visible(state: &AppState) -> bool {
    !state.child_pending_approvals.is_empty()
        || state
            .subsessions
            .iter()
            .any(|desc| subsession_visible_in_strip(state, desc))
}

/// Ordered list of rows for the bottom vertical agent strip.
pub fn agent_strip_entries(state: &AppState) -> Vec<AgentStripEntry> {
    if !agent_strip_visible(state) {
        return Vec::new();
    }
    let mut entries = Vec::new();
    let mut seen = BTreeSet::new();

    let main_session_id = state
        .subsession
        .as_ref()
        .map(|desc| desc.parent_session_id.clone())
        .unwrap_or_else(|| state.session_id.clone());
    seen.insert(main_session_id.clone());
    entries.push(AgentStripEntry {
        session_id: main_session_id,
        label: "main".to_string(),
        is_main: true,
        state: None,
        pending_approvals: 0,
        color: None,
        depth: 0,
        duration_ms: None,
        started_at_ms: None,
        last_activity_at_ms: None,
        current_activity: None,
    });

    let visible: Vec<&SubsessionDescriptor> = state
        .subsessions
        .iter()
        .filter(|desc| subsession_visible_in_strip(state, desc))
        .collect();
    for (depth, desc) in order_strip_descriptors(&visible) {
        if !seen.insert(desc.child_session_id.clone()) {
            continue;
        }
        let label = if desc.label.trim().is_empty() {
            desc.child_session_id.clone()
        } else {
            desc.label.clone()
        };
        let pending = state
            .child_pending_approvals_for(&desc.child_session_id)
            .max(desc.pending_approvals);
        entries.push(AgentStripEntry {
            session_id: desc.child_session_id.clone(),
            label,
            is_main: false,
            state: Some(desc.state),
            pending_approvals: pending,
            color: desc.color.clone(),
            depth,
            duration_ms: desc.duration_ms,
            started_at_ms: desc.started_at_ms,
            last_activity_at_ms: desc.last_activity_at_ms,
            current_activity: desc.current_activity.clone(),
        });
    }

    for interaction in state.child_pending_approvals.values() {
        let Some(child_id) = interaction.session_id.as_deref() else {
            continue;
        };
        if !seen.insert(child_id.to_string()) {
            continue;
        }
        let label = interaction
            .source_label
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(child_id)
            .to_string();
        entries.push(AgentStripEntry {
            session_id: child_id.to_string(),
            label,
            is_main: false,
            state: Some(SubsessionState::Running),
            pending_approvals: state.child_pending_approvals_for(child_id),
            color: None,
            depth: 0,
            duration_ms: None,
            started_at_ms: None,
            last_activity_at_ms: None,
            current_activity: None,
        });
    }

    entries
}

impl AppState {
    pub fn agent_strip_visible(&self) -> bool {
        agent_strip_visible(self)
    }

    pub fn agent_strip_entries(&self) -> Vec<AgentStripEntry> {
        agent_strip_entries(self)
    }

    pub fn agent_strip_rows(&self) -> usize {
        self.agent_strip_entries()
            .len()
            .min(AGENT_STRIP_MAX_VISIBLE_ROWS)
    }

    pub(crate) fn record_agent_strip_rect(&mut self, rect: Option<(u16, u16, u16, u16)>) {
        self.agent_strip.last_rect = rect;
    }

    pub(crate) fn composer_on_last_line(&self) -> bool {
        if self.composer.is_empty() {
            return true;
        }
        let width = self.composer_width();
        let layout = self.composer.layout(width);
        let (_, row) = self.composer.cursor_position(width);
        row + 1 >= layout.rows.len().max(1)
    }

    pub(crate) fn focus_agent_strip(&mut self) -> bool {
        let entries = self.agent_strip_entries();
        if entries.is_empty() {
            return false;
        }
        if !self.agent_strip.focused {
            if let Some(current) = entries
                .iter()
                .position(|entry| entry.session_id == self.session_id)
            {
                self.agent_strip.selected = current;
            }
            self.agent_strip.focused = true;
        }
        self.agent_strip.clamp(entries.len());
        true
    }

    pub(crate) fn toggle_or_focus_agent_strip(&mut self) -> Vec<Effect> {
        if self.agent_strip_visible() {
            if self.agent_strip.focused {
                self.agent_strip.unfocus();
            } else {
                self.focus_agent_strip();
            }
            Vec::new()
        } else {
            self.open_subsessions_modal()
        }
    }

    pub(crate) fn activate_agent_strip_index(&mut self, index: usize) -> Vec<Effect> {
        let entries = self.agent_strip_entries();
        let Some(entry) = entries.get(index) else {
            self.agent_strip.clamp(entries.len());
            return Vec::new();
        };
        self.agent_strip.selected = index;
        self.agent_strip.sync_scroll(entries.len());
        self.agent_strip.unfocus();
        if entry.session_id == self.session_id {
            return Vec::new();
        }
        let target = if !entry.is_main && entry.state.is_some_and(|s| s.is_killed()) {
            SessionTarget::ReadOnly(entry.session_id.clone())
        } else {
            SessionTarget::Resume(entry.session_id.clone())
        };
        vec![Effect::OpenSessionInNewTab { target }]
    }

    pub(crate) fn agent_strip_mouse_click(&mut self, column: u16, row: u16) -> Option<Vec<Effect>> {
        let entries = self.agent_strip_entries();
        let index = self.agent_strip.hit_test_row(column, row, entries.len())?;
        Some(self.activate_agent_strip_index(index))
    }
}
