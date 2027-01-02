//! Generic subsession inspector modal state and key handling.
//!
//! Backs `CommandActionKind::InspectSubsessions` without hardcoding any domain
//! slash command names (such as `/agents`).

use std::collections::HashSet;

use crossterm::event::{KeyCode, KeyModifiers};
use loom_app_client::{
    SessionListEntry, SessionUsageSummary, SubsessionDescriptor, SubsessionPhase, SubsessionState,
    TriggerItem,
};

use crate::action::ModalAction;
use crate::editor::Composer;
use crate::input::KeyStroke;

use super::effects::{Effect, SessionTarget};
use super::modal_keys::{ModalKeyOutcome, move_selection, plain_char};
use super::task_modal::{InspectorTab, TasksTabState, task_read_output_effect, tasks_tab_key};

/// One row displayed in the subsession inspector modal.
#[derive(Debug, Clone, PartialEq)]
pub struct SubsessionListItem {
    /// Child session id.
    pub session_id: String,
    /// Optional human-readable label/role.
    pub label: String,
    /// Optional description/task summary.
    pub description: String,
    /// Subsession lifecycle state.
    pub state: SubsessionState,
    /// Optional pause reason (for example quota exhaustion).
    pub pause_reason: Option<String>,
    /// Coarse execution phase.
    pub phase: SubsessionPhase,
    /// Active model identifier, when reported.
    pub model: Option<String>,
    /// Elapsed or final duration in milliseconds, when reported.
    pub duration_ms: Option<u64>,
    /// Start timestamp in Unix epoch milliseconds, when reported.
    pub started_at_ms: Option<u64>,
    /// Last activity timestamp in Unix epoch milliseconds, when reported.
    pub last_activity_at_ms: Option<u64>,
    /// Short human-readable current activity label, when reported.
    pub current_activity: Option<String>,
    /// Last error detail, when reported.
    pub error: Option<String>,
    /// Token usage and optional cost summary, when reported.
    pub usage: Option<SessionUsageSummary>,
    /// Optional semantic color token.
    pub color: Option<String>,
    /// Nesting depth in the session tree (`0` for direct children).
    pub depth: usize,
    /// Number of pending approvals owned by this child session.
    pub pending_approvals: usize,
    /// Whether the host marks this child session as interactive.
    pub interactive: bool,
    /// Optional persisted message count from `session/list`.
    pub message_count: Option<usize>,
    /// Optional parent session id.
    pub parent_session_id: Option<String>,
}

impl SubsessionListItem {
    /// Construct from a live [`SubsessionDescriptor`].
    pub fn from_descriptor(desc: &SubsessionDescriptor) -> Self {
        Self {
            session_id: desc.child_session_id.clone(),
            label: if desc.label.trim().is_empty() {
                desc.child_session_id.clone()
            } else {
                desc.label.clone()
            },
            description: desc.description.clone(),
            state: desc.state,
            pause_reason: desc.pause_reason.clone(),
            phase: desc.phase,
            model: desc.model.clone(),
            duration_ms: desc.duration_ms,
            started_at_ms: desc.started_at_ms,
            last_activity_at_ms: desc.last_activity_at_ms,
            current_activity: desc.current_activity.clone(),
            error: desc.error.clone(),
            usage: desc.usage.clone(),
            color: desc.color.clone(),
            depth: desc.depth.unwrap_or(0),
            pending_approvals: desc.pending_approvals,
            interactive: desc.interactive,
            message_count: None,
            parent_session_id: Some(desc.parent_session_id.clone()),
        }
    }

    /// True when this subsession can be opened read-only only (killed).
    pub fn is_read_only(&self) -> bool {
        self.state.is_killed()
    }

    /// True when this subsession can be stopped via `session/cancel`.
    pub fn can_stop(&self) -> bool {
        matches!(self.state, SubsessionState::Running)
    }

    /// True when this subsession can be continued/resumed via `session/continue`.
    pub fn can_resume(&self) -> bool {
        matches!(
            self.state,
            SubsessionState::Paused
                | SubsessionState::Failed
                | SubsessionState::TimedOut
                | SubsessionState::Interrupted
        )
    }

    /// True when this finished subsession can be dismissed from the agent strip.
    pub fn can_dismiss(&self) -> bool {
        !self.can_stop() && self.pending_approvals == 0
    }

    /// Sort rank grouping active, idle/paused, error, then killed items.
    pub fn sort_rank(&self) -> u8 {
        match self.state {
            SubsessionState::Running => 0,
            SubsessionState::Idle => 1,
            SubsessionState::Paused => 2,
            SubsessionState::Failed | SubsessionState::TimedOut | SubsessionState::Interrupted => 3,
            SubsessionState::Killed => 4,
            _ => 5,
        }
    }
}

/// Whether the profile picker creates a new session or forks the current one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileAction {
    /// Call `session/create` with `profile`.
    Create,
    /// Call `session/fork` with `profile`.
    Fork,
}

/// Active view mode inside the subsession inspector modal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubsessionsModalMode {
    /// Browse, filter, inspect, open, stop, or jump to approvals.
    List,
    /// Choose a host-supplied profile (`TriggerKind::Profile`) to create or fork.
    PickProfile {
        action: ProfileAction,
        selected: usize,
    },
}

/// State owned by `Modal::Subsessions`.
#[derive(Debug, Clone)]
pub struct SubsessionsModalState {
    /// Merged subsession rows (live descriptors + `session/list` entries).
    pub entries: Vec<SubsessionListItem>,
    /// Selectable profile definitions from `trigger/list` (`TriggerKind::Profile`).
    pub profiles: Vec<TriggerItem>,
    /// Selected index inside the filtered entry list.
    pub selected: usize,
    /// Active mode (`List` or `PickProfile`).
    pub mode: SubsessionsModalMode,
    /// Case-insensitive filter over label, id, description, and model.
    pub filter: Composer,
    /// Whether `session/list` or `trigger/list` is loading.
    pub loading: bool,
    /// Last load error, if any.
    pub error: Option<String>,
    /// Active tab (`Agents` or `Tasks`).
    pub active_tab: InspectorTab,
    /// True when the server advertised `capabilities.tasks`.
    pub tasks_enabled: bool,
    /// True when forking the active session is supported (false for child
    /// sessions or servers that do not advertise `session/fork`).
    pub fork_supported: bool,
    /// Owning root session id for task RPCs and resume routing.
    pub root_session_id: String,
    /// Background task inspector tab state.
    pub tasks: TasksTabState,
}

impl SubsessionsModalState {
    /// Create a modal seeded from currently tracked live subsessions and profiles.
    pub fn new(live: &[SubsessionDescriptor], profiles: Vec<TriggerItem>, loading: bool) -> Self {
        let mut entries: Vec<SubsessionListItem> = live
            .iter()
            .map(SubsessionListItem::from_descriptor)
            .collect();
        entries.sort_by_key(|item| {
            (
                item.sort_rank(),
                item.label.clone(),
                item.session_id.clone(),
            )
        });
        Self {
            entries,
            profiles,
            selected: 0,
            mode: SubsessionsModalMode::List,
            filter: Composer::new(),
            loading,
            error: None,
            active_tab: InspectorTab::Agents,
            tasks_enabled: false,
            fork_supported: true,
            root_session_id: String::new(),
            tasks: TasksTabState::default(),
        }
    }

    /// Return entries matching the active filter query in tree order paired with
    /// their effective indentation depth.
    pub fn filtered_entries_with_depth(&self) -> Vec<(usize, &SubsessionListItem)> {
        let needle = self.filter.expanded_text().trim().to_ascii_lowercase();
        let ordered = order_subsession_tree(&self.entries);
        if needle.is_empty() {
            return ordered;
        }
        ordered
            .into_iter()
            .filter(|(_, item)| {
                item.label.to_ascii_lowercase().contains(&needle)
                    || item.session_id.to_ascii_lowercase().contains(&needle)
                    || item.description.to_ascii_lowercase().contains(&needle)
                    || item
                        .model
                        .as_deref()
                        .is_some_and(|m| m.to_ascii_lowercase().contains(&needle))
            })
            .collect()
    }

    /// Return entries matching the active filter query in tree order.
    pub fn filtered_entries(&self) -> Vec<&SubsessionListItem> {
        self.filtered_entries_with_depth()
            .into_iter()
            .map(|(_, item)| item)
            .collect()
    }

    /// Currently selected entry, if any.
    pub fn selected_entry(&self) -> Option<&SubsessionListItem> {
        let filtered = self.filtered_entries();
        filtered.get(self.selected).copied()
    }

    /// Merge persisted `session/list` entries with live `SubsessionDescriptor`s.
    ///
    /// Live descriptors win for state/phase/pending_approvals/model/duration;
    /// persisted entries supply `message_count` and any cold child sessions.
    pub fn merge_sessions(
        &mut self,
        sessions: &[SessionListEntry],
        live: &[SubsessionDescriptor],
        local_pending_counts: &dyn Fn(&str) -> usize,
    ) {
        let mut merged: Vec<SubsessionListItem> = Vec::new();
        for desc in live {
            let mut item = SubsessionListItem::from_descriptor(desc);
            item.pending_approvals = item
                .pending_approvals
                .max(local_pending_counts(&desc.child_session_id));
            merged.push(item);
        }
        for entry in sessions {
            if let Some(existing) = merged
                .iter_mut()
                .find(|item| item.session_id == entry.session_id)
            {
                existing.message_count = Some(entry.message_count);
                if existing.model.is_none() {
                    existing.model = entry.model.clone();
                }
                if let Some(desc) = &entry.subsession {
                    existing.pending_approvals = existing
                        .pending_approvals
                        .max(desc.pending_approvals)
                        .max(local_pending_counts(&entry.session_id));
                }
                continue;
            }
            let item = if let Some(desc) = &entry.subsession {
                let mut item = SubsessionListItem::from_descriptor(desc);
                item.message_count = Some(entry.message_count);
                item.pending_approvals = item
                    .pending_approvals
                    .max(local_pending_counts(&entry.session_id));
                item
            } else {
                SubsessionListItem {
                    session_id: entry.session_id.clone(),
                    label: entry
                        .name
                        .clone()
                        .unwrap_or_else(|| entry.session_id.clone()),
                    description: String::new(),
                    state: SubsessionState::Idle,
                    pause_reason: None,
                    phase: SubsessionPhase::Finished,
                    model: entry.model.clone(),
                    duration_ms: None,
                    started_at_ms: None,
                    last_activity_at_ms: None,
                    current_activity: None,
                    error: None,
                    usage: None,
                    color: None,
                    depth: 0,
                    pending_approvals: local_pending_counts(&entry.session_id),
                    interactive: true,
                    message_count: Some(entry.message_count),
                    parent_session_id: entry
                        .relationship
                        .as_ref()
                        .and_then(|rel| rel.parent_session_id.clone()),
                }
            };
            merged.push(item);
        }
        merged.sort_by_key(|item| {
            (
                item.sort_rank(),
                item.label.clone(),
                item.session_id.clone(),
            )
        });
        let prev_id = self.selected_entry().map(|item| item.session_id.clone());
        self.entries = merged;
        self.loading = false;
        self.error = None;
        let filtered = self.filtered_entries();
        self.selected = prev_id
            .and_then(|id| filtered.iter().position(|item| item.session_id == id))
            .unwrap_or(0)
            .min(filtered.len().saturating_sub(1));
    }

    /// Replace available profile options while keeping selection in range.
    pub fn set_profiles(&mut self, profiles: Vec<TriggerItem>) {
        self.profiles = profiles;
        if let SubsessionsModalMode::PickProfile { selected, .. } = &mut self.mode {
            *selected = (*selected).min(self.profiles.len().saturating_sub(1));
        }
    }

    /// Update one live descriptor inside the open modal.
    pub fn upsert_descriptor(&mut self, desc: &SubsessionDescriptor, local_pending: usize) {
        let mut item = SubsessionListItem::from_descriptor(desc);
        item.pending_approvals = item.pending_approvals.max(local_pending);
        if let Some(existing) = self
            .entries
            .iter_mut()
            .find(|entry| entry.session_id == desc.child_session_id)
        {
            item.message_count = existing.message_count;
            *existing = item;
        } else {
            self.entries.push(item);
        }
        self.entries.sort_by_key(|entry| {
            (
                entry.sort_rank(),
                entry.label.clone(),
                entry.session_id.clone(),
            )
        });
    }
}

/// Order subsession items depth-first so nested children appear directly under
/// their parent while preserving sibling sort order.
pub(crate) fn order_subsession_tree(
    entries: &[SubsessionListItem],
) -> Vec<(usize, &SubsessionListItem)> {
    let ids: HashSet<&str> = entries
        .iter()
        .map(|item| item.session_id.as_str())
        .collect();
    let mut visited: HashSet<&str> = HashSet::new();
    let mut out = Vec::with_capacity(entries.len());

    fn visit<'a>(
        item: &'a SubsessionListItem,
        tree_depth: usize,
        entries: &'a [SubsessionListItem],
        visited: &mut HashSet<&'a str>,
        out: &mut Vec<(usize, &'a SubsessionListItem)>,
    ) {
        if !visited.insert(item.session_id.as_str()) {
            return;
        }
        let depth = item.depth.max(tree_depth);
        out.push((depth, item));
        for child in entries {
            if child.parent_session_id.as_deref() == Some(item.session_id.as_str()) {
                visit(child, depth + 1, entries, visited, out);
            }
        }
    }

    for item in entries {
        let has_parent_in_list = item
            .parent_session_id
            .as_deref()
            .is_some_and(|parent| parent != item.session_id && ids.contains(parent));
        if !has_parent_in_list {
            visit(item, item.depth, entries, &mut visited, &mut out);
        }
    }
    for item in entries {
        if !visited.contains(item.session_id.as_str()) {
            visit(item, item.depth, entries, &mut visited, &mut out);
        }
    }
    out
}

pub(crate) fn subsessions_modal_key(
    state: &mut SubsessionsModalState,
    key: KeyStroke,
    action: Option<ModalAction>,
    width: usize,
) -> ModalKeyOutcome {
    let is_tab_switch = state.tasks_enabled
        && matches!(key.code, KeyCode::Tab | KeyCode::BackTab)
        && !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
    if state.active_tab == InspectorTab::Tasks {
        if is_tab_switch && state.tasks.stdin_input.is_none() {
            state.active_tab = InspectorTab::Agents;
            return ModalKeyOutcome::None;
        }
        return tasks_tab_key(&mut state.tasks, &state.root_session_id, key, action, width);
    }
    match state.mode {
        SubsessionsModalMode::PickProfile {
            action: prof_action,
            ref mut selected,
        } => match action {
            Some(ModalAction::Cancel) => {
                state.mode = SubsessionsModalMode::List;
                ModalKeyOutcome::None
            }
            Some(ModalAction::Up) => {
                *selected = move_selection(*selected, -1, state.profiles.len());
                ModalKeyOutcome::None
            }
            Some(ModalAction::Down) => {
                *selected = move_selection(*selected, 1, state.profiles.len());
                ModalKeyOutcome::None
            }
            Some(ModalAction::Confirm) => {
                let Some(profile) = state.profiles.get(*selected) else {
                    return ModalKeyOutcome::None;
                };
                let profile_id = profile.id.clone();
                match prof_action {
                    ProfileAction::Create => {
                        ModalKeyOutcome::CloseWith(Effect::OpenSessionInNewTab {
                            target: SessionTarget::NewWithProfile {
                                model: None,
                                profile: profile_id,
                            },
                        })
                    }
                    ProfileAction::Fork => ModalKeyOutcome::CloseWith(Effect::ForkWithProfile {
                        from_entry_id: None,
                        profile: Some(profile_id),
                    }),
                }
            }
            _ => ModalKeyOutcome::None,
        },
        SubsessionsModalMode::List => {
            if is_tab_switch {
                state.active_tab = InspectorTab::Tasks;
                state.tasks.loading = true;
                let mut effects = vec![Effect::TaskList {
                    session_id: state.root_session_id.clone(),
                }];
                if state.tasks.output_task_id.is_none()
                    && let Some(read_effect) =
                        task_read_output_effect(&mut state.tasks, &state.root_session_id)
                {
                    effects.push(read_effect);
                }
                return ModalKeyOutcome::Effects(effects);
            }
            let filter_empty = state.filter.is_empty();
            match action {
                Some(ModalAction::Cancel) => ModalKeyOutcome::Close,
                Some(ModalAction::Up) => {
                    let len = state.filtered_entries().len();
                    state.selected = move_selection(state.selected, -1, len);
                    ModalKeyOutcome::None
                }
                Some(ModalAction::Down) => {
                    let len = state.filtered_entries().len();
                    state.selected = move_selection(state.selected, 1, len);
                    ModalKeyOutcome::None
                }
                Some(ModalAction::Confirm) => {
                    let Some(entry) = state.selected_entry() else {
                        return ModalKeyOutcome::None;
                    };
                    let target = if entry.is_read_only() {
                        SessionTarget::ReadOnly(entry.session_id.clone())
                    } else {
                        SessionTarget::Resume(entry.session_id.clone())
                    };
                    ModalKeyOutcome::CloseWith(Effect::OpenSessionInNewTab { target })
                }
                _ => {
                    if filter_empty && let Some(ch) = plain_char(key) {
                        match ch.to_ascii_lowercase() {
                            'x' => {
                                if let Some(entry) = state.selected_entry()
                                    && entry.can_stop()
                                {
                                    return ModalKeyOutcome::Effect(Effect::CancelSession(
                                        entry.session_id.clone(),
                                    ));
                                }
                                return ModalKeyOutcome::None;
                            }
                            'r' => {
                                if let Some(entry) = state.selected_entry()
                                    && entry.can_resume()
                                {
                                    let effect = if entry.session_id == state.root_session_id {
                                        Effect::ContinueSession {
                                            recovery_note: None,
                                        }
                                    } else {
                                        Effect::ContinueTarget {
                                            session_id: entry.session_id.clone(),
                                            recovery_note: None,
                                        }
                                    };
                                    return ModalKeyOutcome::Effect(effect);
                                }
                                return ModalKeyOutcome::None;
                            }
                            'p' => {
                                if let Some(entry) = state.selected_entry() {
                                    return ModalKeyOutcome::Effect(Effect::ToggleSidePanel(
                                        entry.session_id.clone(),
                                    ));
                                }
                                return ModalKeyOutcome::None;
                            }
                            'd' => {
                                if let Some(entry) = state.selected_entry()
                                    && entry.can_dismiss()
                                {
                                    return ModalKeyOutcome::Effect(Effect::DismissSubsession(
                                        entry.session_id.clone(),
                                    ));
                                }
                                return ModalKeyOutcome::None;
                            }
                            'a' => {
                                if let Some(entry) = state.selected_entry()
                                    && entry.pending_approvals > 0
                                {
                                    return ModalKeyOutcome::CloseWith(
                                        Effect::JumpPendingApproval(Some(entry.session_id.clone())),
                                    );
                                }
                                return ModalKeyOutcome::None;
                            }
                            'n' => {
                                if state.profiles.is_empty() {
                                    return ModalKeyOutcome::CloseWith(
                                        Effect::OpenSessionInNewTab {
                                            target: SessionTarget::New { model: None },
                                        },
                                    );
                                }
                                state.mode = SubsessionsModalMode::PickProfile {
                                    action: ProfileAction::Create,
                                    selected: 0,
                                };
                                return ModalKeyOutcome::None;
                            }
                            'f' => {
                                if !state.fork_supported {
                                    state.error =
                                        Some("fork is not supported in this session".to_string());
                                    return ModalKeyOutcome::None;
                                }
                                if state.profiles.is_empty() {
                                    return ModalKeyOutcome::CloseWith(Effect::ForkWithProfile {
                                        from_entry_id: None,
                                        profile: None,
                                    });
                                }
                                state.mode = SubsessionsModalMode::PickProfile {
                                    action: ProfileAction::Fork,
                                    selected: 0,
                                };
                                return ModalKeyOutcome::None;
                            }
                            _ => {}
                        }
                    }
                    if !matches!(key.code, KeyCode::Up | KeyCode::Down)
                        && state.filter.handle_edit_key(key, width)
                    {
                        state.selected = 0;
                    }
                    ModalKeyOutcome::None
                }
            }
        }
    }
}
