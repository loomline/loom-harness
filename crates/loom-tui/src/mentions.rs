//! Unified `@` trigger and completion pipeline.
//!
//! Combines host-supplied `trigger/list` groups (`TriggerKind::Subsession`,
//! `TriggerKind::Profile`, `TriggerKind::Resource`, `TriggerKind::Custom`)
//! with workspace `files/search` results under a single selectable popup.
//! Trigger selections insert typed [`Atom::Mention`] atoms; file selections
//! preserve plain `@path ` text insertion.

use loom_app_client::{
    ClientError, FileSearchMatch, SubsessionDescriptor, TriggerGroup, TriggerItem, TriggerKind,
    TriggerListResult,
};

use crate::editor::Atom;

/// One selectable entry inside the unified `@` completion popup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MentionEntry {
    /// Host-supplied trigger item; accepted as a typed [`Atom::Mention`].
    Trigger(TriggerItem),
    /// Workspace file match; accepted as plain `@path ` text.
    File(FileSearchMatch),
}

/// One visual section inside the unified `@` completion popup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MentionSection {
    /// Section heading (for example `"Subsessions"`, `"Profiles"`, `"Files"`).
    pub title: String,
    /// Items belonging to this section in display order.
    pub items: Vec<MentionEntry>,
}

/// One flattened popup row (either a non-selectable header or a selectable item).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MentionRow {
    Header(String),
    Item { index: usize, entry: MentionEntry },
}

/// Server-supplied trigger completion cache for the active session.
#[derive(Debug, Clone, Default)]
pub struct TriggerState {
    groups: Vec<TriggerGroup>,
    query: String,
    selected: usize,
    loading: bool,
    error: Option<String>,
    /// Last query sent to `trigger/list` so identical queries do not re-fetch.
    requested_query: Option<String>,
}

impl TriggerState {
    /// Create an empty trigger state.
    pub fn new() -> Self {
        Self::default()
    }

    /// Cached trigger groups from the last `trigger/list` response.
    pub fn groups(&self) -> &[TriggerGroup] {
        &self.groups
    }

    /// Whether a `trigger/list` call is currently in flight.
    pub fn is_loading(&self) -> bool {
        self.loading
    }

    /// Last trigger-list error, if any.
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Currently highlighted index inside the unified selectable list.
    pub fn selected_index(&self) -> usize {
        self.selected
    }

    /// Reset selection and request tracking when the `@` popup closes.
    pub fn reset(&mut self) {
        self.query.clear();
        self.selected = 0;
        self.loading = false;
        self.error = None;
        self.requested_query = None;
    }

    /// Clear cached trigger groups and transient state on session open, switch,
    /// or cross-session resync so foreign session entries can never leak.
    pub fn clear_session_data(&mut self) {
        self.groups.clear();
        self.reset();
    }

    /// Record that a new query is active; returns `true` when the caller should
    /// fetch `trigger/list` for `query`.
    pub fn sync_query(&mut self, query: &str) -> bool {
        if self.query != query {
            self.query = query.to_string();
            self.selected = 0;
        }
        if self.requested_query.as_deref() == Some(query) {
            return false;
        }
        self.requested_query = Some(query.to_string());
        self.loading = true;
        self.error = None;
        true
    }

    /// Apply a `trigger/list` response, ignoring stale queries and responses
    /// arriving after `reset()`.
    pub fn apply_result(
        &mut self,
        query: Option<&str>,
        result: Result<TriggerListResult, ClientError>,
    ) {
        match query {
            Some(q) if self.requested_query.as_deref() != Some(q) => return,
            // An unfiltered `None` response must never overwrite an active
            // non-empty query; it stays accepted when `requested_query` is
            // `None` so modal-driven unfiltered loads still populate profiles.
            None if self
                .requested_query
                .as_deref()
                .is_some_and(|active| !active.is_empty()) =>
            {
                return;
            }
            _ => {}
        }
        self.loading = false;
        match result {
            Ok(list) => {
                self.groups = list.groups;
                self.error = None;
            }
            Err(error) => {
                self.error = Some(error.to_string());
            }
        }
    }

    /// Replace groups directly (used by tests or local refreshes).
    pub fn set_groups(&mut self, groups: Vec<TriggerGroup>) {
        self.groups = groups;
        self.loading = false;
        self.error = None;
    }

    /// Return all trigger items matching `kind` across cached groups.
    pub fn items_of_kind(&self, kind: TriggerKind) -> Vec<TriggerItem> {
        self.groups
            .iter()
            .filter(|group| group.kind == kind)
            .flat_map(|group| group.items.iter().cloned())
            .collect()
    }

    /// Move selection within a unified list of length `total_items`.
    pub fn move_selection(&mut self, delta: isize, total_items: usize) {
        if total_items == 0 {
            self.selected = 0;
            return;
        }
        let len = total_items as isize;
        self.selected = (self.selected as isize + delta).rem_euclid(len) as usize;
    }

    /// Clamp `selected` to the current unified list length.
    pub fn clamp_selection(&mut self, total_items: usize) {
        if total_items == 0 {
            self.selected = 0;
        } else if self.selected >= total_items {
            self.selected = total_items - 1;
        }
    }

    /// Build grouped sections merging matching triggers and file matches.
    ///
    /// Order: Subsessions, Profiles, Resources/Custom, then Files.
    pub fn sections(&self, query: &str, files: &[FileSearchMatch]) -> Vec<MentionSection> {
        let needle = query.trim().to_ascii_lowercase();
        let mut sections: Vec<MentionSection> = Vec::new();
        for kind in [
            TriggerKind::Subsession,
            TriggerKind::Profile,
            TriggerKind::Resource,
            TriggerKind::Custom,
        ] {
            for group in &self.groups {
                if group.kind != kind {
                    continue;
                }
                let matched: Vec<MentionEntry> = group
                    .items
                    .iter()
                    .filter(|item| trigger_matches(item, &needle))
                    .cloned()
                    .map(MentionEntry::Trigger)
                    .collect();
                if matched.is_empty() {
                    continue;
                }
                let title = if group.title.trim().is_empty() {
                    default_group_title(kind).to_string()
                } else {
                    group.title.clone()
                };
                if let Some(existing) = sections.iter_mut().find(|s| s.title == title) {
                    existing.items.extend(matched);
                } else {
                    sections.push(MentionSection {
                        title,
                        items: matched,
                    });
                }
            }
        }
        if !files.is_empty() {
            sections.push(MentionSection {
                title: "Files".to_string(),
                items: files.iter().cloned().map(MentionEntry::File).collect(),
            });
        }
        sections
    }

    /// Flatten grouped sections into display rows and return `(rows, total_items)`.
    pub fn flattened(&self, query: &str, files: &[FileSearchMatch]) -> (Vec<MentionRow>, usize) {
        let sections = self.sections(query, files);
        let mut rows = Vec::new();
        let mut index = 0usize;
        for section in sections {
            rows.push(MentionRow::Header(section.title));
            for entry in section.items {
                rows.push(MentionRow::Item { index, entry });
                index += 1;
            }
        }
        (rows, index)
    }

    /// Return the currently selected entry across triggers and files.
    pub fn selected_entry(&self, query: &str, files: &[FileSearchMatch]) -> Option<MentionEntry> {
        let (rows, total) = self.flattened(query, files);
        if total == 0 {
            return None;
        }
        let target = self.selected.min(total - 1);
        rows.into_iter().find_map(|row| match row {
            MentionRow::Item { index, entry } if index == target => Some(entry),
            _ => None,
        })
    }
}

fn default_group_title(kind: TriggerKind) -> &'static str {
    match kind {
        TriggerKind::Subsession => "Subsessions",
        TriggerKind::Profile => "Profiles",
        TriggerKind::Resource => "Resources",
        TriggerKind::Custom => "Triggers",
        _ => "Triggers",
    }
}

fn trigger_matches(item: &TriggerItem, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    item.label.to_ascii_lowercase().contains(needle)
        || item.id.to_ascii_lowercase().contains(needle)
        || item.insert_text.to_ascii_lowercase().contains(needle)
        || item.description.to_ascii_lowercase().contains(needle)
        || item
            .disambiguator
            .as_deref()
            .is_some_and(|d| d.to_ascii_lowercase().contains(needle))
}

/// Outcome of inspecting a submitted prompt for direct-message routing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DmRoute {
    /// Deliver directly to the resolved child session id.
    Target {
        session_id: String,
        label: String,
        message: String,
    },
    /// Bare `@name:` matched multiple live subsessions; caller should warn.
    Ambiguous {
        name: String,
        suggestions: Vec<String>,
    },
    /// Normal prompt for the parent session.
    None,
}

/// Inspect composer atoms and live subsessions to decide whether a submission
/// should be routed directly to a child session.
///
/// Precedence:
/// 1. Leading typed `Atom::Mention { kind: TriggerKind::Subsession, .. }`
///    always routes directly to `atom.id` and never collides with plain text.
/// 2. Bare leading `@<name>: <msg>` routes when exactly one live non-killed
///    subsession matches, warns when multiple match, and falls through to the
///    parent when zero match (preserving `@src/lib.rs:42 fix`).
pub fn resolve_dm_route(atoms: &[Atom], subsessions: &[SubsessionDescriptor]) -> DmRoute {
    let first_non_ws = atoms.iter().position(|atom| match atom {
        Atom::Text(text) => !text.chars().all(char::is_whitespace),
        Atom::Paste(_) | Atom::Mention { .. } => true,
    });
    let Some(first) = first_non_ws else {
        return DmRoute::None;
    };

    if let Atom::Mention {
        kind: TriggerKind::Subsession,
        id,
        label,
        ..
    } = &atoms[first]
    {
        if !subsessions
            .iter()
            .any(|desc| !desc.state.is_killed() && desc.child_session_id == *id)
        {
            return DmRoute::None;
        }
        let mut tail = String::new();
        for atom in &atoms[first + 1..] {
            match atom {
                Atom::Text(text) => tail.push_str(text),
                Atom::Paste(paste) => tail.push_str(&paste.content),
                Atom::Mention { insert_text, .. } => tail.push_str(insert_text),
            }
        }
        let message = tail
            .trim_start()
            .strip_prefix(':')
            .unwrap_or(&tail)
            .trim()
            .to_string();
        return DmRoute::Target {
            session_id: id.clone(),
            label: label.clone(),
            message,
        };
    }

    // If the prompt starts with a non-subsession typed mention (e.g. Profile),
    // never re-parse it as a bare `@name:` DM.
    if matches!(atoms[first], Atom::Mention { .. }) {
        return DmRoute::None;
    }

    let mut full = String::new();
    for atom in atoms {
        match atom {
            Atom::Text(text) => full.push_str(text),
            Atom::Paste(paste) => full.push_str(&paste.content),
            Atom::Mention { insert_text, .. } => full.push_str(insert_text),
        }
    }
    resolve_bare_dm_text(&full, subsessions)
}

fn resolve_bare_dm_text(text: &str, subsessions: &[SubsessionDescriptor]) -> DmRoute {
    let trimmed = text.trim_start();
    let Some(rest) = trimmed.strip_prefix('@') else {
        return DmRoute::None;
    };
    let Some(colon) = rest.find(':') else {
        return DmRoute::None;
    };
    let raw_target = &rest[..colon];
    if raw_target.is_empty()
        || raw_target
            .chars()
            .any(|ch| ch.is_whitespace() || ch == '/' || ch == '\\')
    {
        return DmRoute::None;
    }
    let message = rest[colon + 1..].trim().to_string();
    let live: Vec<&SubsessionDescriptor> = subsessions
        .iter()
        .filter(|desc| !desc.state.is_killed())
        .collect();
    if live.is_empty() {
        return DmRoute::None;
    }

    // Exact child session id match wins immediately.
    if let Some(exact) = live.iter().find(|desc| desc.child_session_id == raw_target) {
        return DmRoute::Target {
            session_id: exact.child_session_id.clone(),
            label: exact.label.clone(),
            message,
        };
    }

    // Support `@label#N:` disambiguator (1-based among live subsessions sharing `label`).
    if let Some((base, suffix)) = raw_target.rsplit_once('#')
        && !base.is_empty()
        && let Ok(ordinal) = suffix.parse::<usize>()
        && ordinal >= 1
    {
        let same_label: Vec<&&SubsessionDescriptor> = live
            .iter()
            .filter(|desc| desc.label.eq_ignore_ascii_case(base))
            .collect();
        if let Some(matched) = same_label.get(ordinal - 1) {
            return DmRoute::Target {
                session_id: matched.child_session_id.clone(),
                label: matched.label.clone(),
                message,
            };
        }
    }

    let matched: Vec<&&SubsessionDescriptor> = live
        .iter()
        .filter(|desc| desc.label.eq_ignore_ascii_case(raw_target))
        .collect();
    match matched.as_slice() {
        [] => DmRoute::None,
        [single] => DmRoute::Target {
            session_id: single.child_session_id.clone(),
            label: single.label.clone(),
            message,
        },
        many => {
            let suggestions = (1..=many.len())
                .map(|idx| format!("@{raw_target}#{idx}:"))
                .collect();
            DmRoute::Ambiguous {
                name: raw_target.to_string(),
                suggestions,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn group(title: &str) -> TriggerListResult {
        TriggerListResult {
            groups: vec![TriggerGroup {
                prefix: "@".to_string(),
                kind: TriggerKind::Profile,
                title: title.to_string(),
                items: vec![TriggerItem {
                    id: title.to_string(),
                    label: title.to_string(),
                    insert_text: format!("@{title}"),
                    description: String::new(),
                    kind: TriggerKind::Profile,
                    group: None,
                    color: None,
                    disambiguator: None,
                }],
            }],
        }
    }

    #[test]
    fn apply_result_rejects_stale_responses_after_reset_and_mismatch() {
        let mut state = TriggerState::new();
        assert!(state.sync_query("foo"));
        state.reset();

        state.apply_result(Some("foo"), Ok(group("late-after-reset")));
        assert!(state.groups().is_empty());

        // Active non-empty query rejects both mismatched query and unfiltered None.
        assert!(state.sync_query("bar"));
        state.apply_result(Some("foo"), Ok(group("mismatched")));
        state.apply_result(None, Ok(group("late-unfiltered")));
        assert!(state.groups().is_empty());

        state.apply_result(Some("bar"), Ok(group("current")));
        assert_eq!(state.groups().len(), 1);
        assert_eq!(state.groups()[0].title, "current");

        // Unfiltered modal-driven load remains accepted when no query is active.
        let mut modal_state = TriggerState::new();
        modal_state.apply_result(None, Ok(group("profiles")));
        assert_eq!(modal_state.groups().len(), 1);
        assert_eq!(modal_state.groups()[0].title, "profiles");

        modal_state.clear_session_data();
        assert!(modal_state.groups().is_empty());
    }

    #[test]
    fn resolve_dm_route_rejects_foreign_mention_subsession_id() {
        let atoms = vec![
            Atom::Mention {
                kind: TriggerKind::Subsession,
                id: "foreign-child".to_string(),
                label: "worker".to_string(),
                insert_text: "@worker:".to_string(),
            },
            Atom::Text(" hello".to_string()),
        ];
        assert_eq!(resolve_dm_route(&atoms, &[]), DmRoute::None);
    }
}
