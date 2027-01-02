use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use serde::{Deserialize, Serialize};

use crate::error::LoomError;
use crate::loadout::{ToolDescriptor, ToolLoadout};
use crate::tool::{Tool, ToolDefinition, ToolExposure, ToolOrigin};
use crate::toolkit_search::{DEFAULT_TOOL_SEARCH_LIMIT, rank_tools};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolGroup {
    pub name: String,
    pub description: String,
    pub tools: Vec<String>,
    #[serde(default)]
    pub default_active: bool,
}

impl ToolGroup {
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        tools: impl IntoIterator<Item = impl Into<String>>,
        default_active: bool,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            tools: tools.into_iter().map(Into::into).collect(),
            default_active,
        }
    }
}

/// Result of a host-owned tool search. `matched_tools` contains the top-K
/// ranked matches after applying `limit`; `total_matches` reports the count of
/// all tools with a positive score before truncation.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchOutcome {
    pub matched_groups: Vec<String>,
    pub newly_active_tools: Vec<String>,
    pub matched_namespaces: Vec<String>,
    pub matched_tools: Vec<String>,
    pub total_matches: usize,
}

/// Shared activation state. Holds only names/groups, never tool or Toolkit
/// handles, so tool search implementations can hold a `Toolkit` without
/// forming an `Arc` cycle.
pub(crate) struct SharedActivation {
    pub(crate) active_groups: HashSet<String>,
    /// Tools activated individually through `activate_tool`, search, or a
    /// loadout namespace activation.
    pub(crate) extra_active: HashSet<String>,
    /// Sticky append-only activation order for prompt-cache prefix stability:
    /// initial active tools are recorded in catalog order, and newly activated
    /// tools are appended to the tail rather than reinserted into earlier
    /// registration slots.
    pub(crate) activation_order: Vec<String>,
}

impl SharedActivation {
    pub(crate) fn record_activated(&mut self, name: &str) {
        if !self
            .activation_order
            .iter()
            .any(|existing| existing == name)
        {
            self.activation_order.push(name.to_string());
        }
    }
}

/// Narrow-only policy overlay produced by applying a loadout.
#[derive(Clone)]
pub(crate) struct LoadoutOverlay {
    ceiling: BTreeSet<String>,
    denied: BTreeSet<String>,
    enabled: BTreeSet<String>,
    hidden_declarations: BTreeSet<String>,
    description_overrides: BTreeMap<String, String>,
}

fn metadata_lines(groups: &[ToolGroup]) -> String {
    groups
        .iter()
        .map(|group| {
            format!(
                "- {}: {} (tools: {})",
                group.name,
                group.description,
                group.tools.join(", ")
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[derive(Clone)]
pub(crate) struct ToolEntry {
    pub(crate) tool: Arc<dyn Tool>,
    pub(crate) origin: ToolOrigin,
}

/// Dynamically registered tools and groups shared across derived views
/// (`with_tool`, `apply_loadout`, `Clone`) so lazy loaders can register groups
/// mid-turn and have them visible immediately on the next model turn.
pub(crate) struct DynamicCatalog {
    pub(crate) entries: Vec<ToolEntry>,
    /// Maps dynamic tool name to the group that originally registered it, so
    /// re-registering the same group can update its own tools without
    /// clobbering tools registered by another dynamic group.
    pub(crate) entry_groups: HashMap<String, String>,
    pub(crate) groups: Vec<ToolGroup>,
    /// Monotonic generation bumped only when an active tool is removed,
    /// replaced with a changed schema/description/origin, or reordered (C9).
    pub(crate) catalog_generation: AtomicU64,
    /// Monotonic generation bumped when an active tool or extension is removed
    /// or revoked for security/trust reasons so request projection can emit
    /// `EpochSwitchReason::SecurityRevocation`.
    pub(crate) revocation_generation: AtomicU64,
}

impl Default for DynamicCatalog {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            entry_groups: HashMap::new(),
            groups: Vec::new(),
            catalog_generation: AtomicU64::new(1),
            revocation_generation: AtomicU64::new(0),
        }
    }
}

pub(crate) type ActiveToolFingerprint = (String, String, serde_json::Value, ToolOrigin);

fn active_group_fingerprints(
    entries: &[ToolEntry],
    groups: &[ToolGroup],
    entry_groups: &HashMap<String, String>,
    group_name: &str,
    shared: &SharedActivation,
    overlay: Option<&LoadoutOverlay>,
) -> Vec<ActiveToolFingerprint> {
    let mut by_name: HashMap<&str, &ToolEntry> = HashMap::new();
    for entry in entries {
        if entry_groups
            .get(entry.tool.name())
            .is_some_and(|owner| owner == group_name)
            && Toolkit::entry_active(groups, entry, shared, overlay)
        {
            by_name.insert(entry.tool.name(), entry);
        }
    }
    let mut result = Vec::with_capacity(by_name.len());
    let mut seen: HashSet<&str> = HashSet::with_capacity(by_name.len());
    for name in &shared.activation_order {
        if let Some(entry) = by_name.get(name.as_str()) {
            seen.insert(entry.tool.name());
            result.push((
                entry.tool.name().to_string(),
                entry.tool.description().to_string(),
                entry.tool.parameters(),
                entry.origin.clone(),
            ));
        }
    }
    for entry in entries {
        let name = entry.tool.name();
        if by_name.contains_key(name) && seen.insert(name) {
            result.push((
                name.to_string(),
                entry.tool.description().to_string(),
                entry.tool.parameters(),
                entry.origin.clone(),
            ));
        }
    }
    result
}

fn active_group_member_order(
    groups: &[ToolGroup],
    group_name: &str,
    active_names: &HashSet<&str>,
) -> Vec<String> {
    groups
        .iter()
        .find(|group| group.name == group_name)
        .map(|group| {
            group
                .tools
                .iter()
                .filter(|name| active_names.contains(name.as_str()))
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

/// Tool registry with exposure tiers, groups, namespaces, dynamic group
/// registration, and loadout overlays. Ungrouped Direct tools are active by
/// default; grouped tools need an active group or individual activation;
/// Deferred tools also need `default_active` or individual activation; Hidden
/// tools are never active.
#[derive(Clone)]
pub struct Toolkit {
    /// Immutable base entries for this view so `with_tool` /
    /// `with_replaced_tool` remain pure derivations over sibling views.
    pub(crate) entries: Vec<ToolEntry>,
    /// Immutable base groups for this view.
    pub(crate) groups: Vec<ToolGroup>,
    pub(crate) dynamic: Arc<RwLock<DynamicCatalog>>,
    pub(crate) shared: Arc<Mutex<SharedActivation>>,
    pub(crate) overlay: Option<Arc<LoadoutOverlay>>,
    /// View-local generation bump count for pure derivations such as
    /// `with_replaced_tool` that replace an active tool without mutating
    /// sibling views.
    pub(crate) local_generation_bumps: u64,
}

impl Toolkit {
    pub fn new(tools: Vec<Arc<dyn Tool>>, groups: Vec<ToolGroup>) -> Self {
        Self::new_with_origins(
            tools
                .into_iter()
                .map(|tool| (tool, ToolOrigin::Builtin))
                .collect(),
            groups,
        )
    }

    pub fn new_with_origins(
        tools: Vec<(Arc<dyn Tool>, ToolOrigin)>,
        groups: Vec<ToolGroup>,
    ) -> Self {
        let entries: Vec<ToolEntry> = tools
            .into_iter()
            .map(|(tool, origin)| ToolEntry { tool, origin })
            .collect();
        let active_groups: HashSet<String> = groups
            .iter()
            .filter(|group| group.default_active)
            .map(|group| group.name.clone())
            .collect();
        let mut shared = SharedActivation {
            active_groups,
            extra_active: HashSet::new(),
            activation_order: Vec::new(),
        };
        for entry in &entries {
            if Self::entry_active(&groups, entry, &shared, None) {
                shared.record_activated(entry.tool.name());
            }
        }
        Self {
            entries,
            groups,
            dynamic: Arc::new(RwLock::new(DynamicCatalog::default())),
            shared: Arc::new(Mutex::new(shared)),
            overlay: None,
            local_generation_bumps: 0,
        }
    }

    /// Monotonic catalog generation for this toolkit view.
    ///
    /// First-time sticky tail-append activations of deferred tools or
    /// brand-new dynamic groups and background refreshes of inactive groups do
    /// not bump this counter. Removing, replacing with a changed spec or
    /// origin, or reordering an active tool does bump it.
    pub fn catalog_generation(&self) -> u64 {
        let dynamic = self.dynamic.read().unwrap_or_else(|e| e.into_inner());
        dynamic
            .catalog_generation
            .load(Ordering::Acquire)
            .saturating_add(self.local_generation_bumps)
    }

    /// Monotonic security-revocation generation for this toolkit view.
    ///
    /// Incremented when an active tool or extension is revoked or pruned by
    /// host policy/trust checks so request projection classifies the epoch
    /// transition as a security revocation rather than a routine schema edit.
    pub fn revocation_generation(&self) -> u64 {
        let dynamic = self.dynamic.read().unwrap_or_else(|e| e.into_inner());
        dynamic.revocation_generation.load(Ordering::Acquire)
    }

    /// Explicitly advance both `catalog_generation` and
    /// `revocation_generation` for a security or trust revocation.
    pub fn bump_revocation_generation(&mut self) -> (u64, u64) {
        let dynamic = self.dynamic.read().unwrap_or_else(|e| e.into_inner());
        let rev_gen = dynamic.revocation_generation.fetch_add(1, Ordering::AcqRel) + 1;
        let cat_gen = dynamic
            .catalog_generation
            .fetch_add(1, Ordering::AcqRel)
            .saturating_add(1)
            .saturating_add(self.local_generation_bumps);
        (cat_gen, rev_gen)
    }

    /// Explicitly advance the shared catalog generation (for example on
    /// host-initiated catalog reset).
    pub fn bump_catalog_generation(&mut self) -> u64 {
        self.bump_generation_internal()
            .saturating_add(self.local_generation_bumps)
    }

    fn bump_generation_internal(&self) -> u64 {
        let dynamic = self.dynamic.read().unwrap_or_else(|e| e.into_inner());
        dynamic.catalog_generation.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Derive a toolkit with new base entries while sharing dynamic catalog,
    /// activation state, and any loadout overlay.
    fn derived(&self, entries: Vec<ToolEntry>) -> Toolkit {
        Self {
            entries,
            groups: self.groups.clone(),
            dynamic: self.dynamic.clone(),
            shared: self.shared.clone(),
            overlay: self.overlay.clone(),
            local_generation_bumps: self.local_generation_bumps,
        }
    }

    /// Snapshot merged entries and groups, releasing the `dynamic` read lock
    /// before any caller acquires `shared` or runs user callbacks.
    pub(crate) fn snapshot_catalog(&self) -> (Vec<ToolEntry>, Vec<ToolGroup>) {
        let dynamic = self.dynamic.read().unwrap_or_else(|e| e.into_inner());
        let mut base_names: HashSet<&str> = HashSet::with_capacity(self.entries.len());
        let mut entries = Vec::with_capacity(self.entries.len() + dynamic.entries.len());
        for entry in &self.entries {
            base_names.insert(entry.tool.name());
            entries.push(entry.clone());
        }
        for entry in &dynamic.entries {
            if !base_names.contains(entry.tool.name()) {
                entries.push(entry.clone());
            }
        }
        let mut groups = self.groups.clone();
        for dyn_group in &dynamic.groups {
            if let Some(existing) = groups.iter_mut().find(|g| g.name == dyn_group.name) {
                *existing = dyn_group.clone();
            } else {
                groups.push(dyn_group.clone());
            }
        }
        (entries, groups)
    }

    pub fn groups(&self) -> Vec<ToolGroup> {
        let (_, groups) = self.snapshot_catalog();
        groups
    }

    /// Add or replace a dynamic group definition (including placeholder groups
    /// with empty `tools` and `default_active: false`).
    pub fn upsert_group(&self, group: ToolGroup) {
        let mut dynamic = self.dynamic.write().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = dynamic.groups.iter_mut().find(|g| g.name == group.name) {
            *existing = group;
        } else {
            dynamic.groups.push(group);
        }
    }

    /// Register a dynamic group and its tools into the shared dynamic catalog.
    ///
    /// Base tools and tools already owned by another dynamic group or origin
    /// are preserved; tools already registered by the same dynamic group and
    /// origin are replaced. Returns the tool names added or updated.
    pub fn register_dynamic_group(
        &self,
        group: ToolGroup,
        tools: Vec<(Arc<dyn Tool>, ToolOrigin)>,
    ) -> Vec<String> {
        let base_names: HashSet<&str> = self.entries.iter().map(|e| e.tool.name()).collect();
        let group_name = group.name.clone();
        let activate_default = group.default_active;
        let mut registered = Vec::new();
        let stale_names: Vec<String>;
        let (old_entries, old_groups, old_entry_groups) = {
            let (entries, groups) = self.snapshot_catalog();
            let entry_groups = self
                .dynamic
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .entry_groups
                .clone();
            (entries, groups, entry_groups)
        };
        let (old_active, old_order) = {
            let shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            let active = active_group_fingerprints(
                &old_entries,
                &old_groups,
                &old_entry_groups,
                &group_name,
                &shared,
                self.overlay.as_deref(),
            );
            let active_names: HashSet<&str> =
                active.iter().map(|(name, _, _, _)| name.as_str()).collect();
            let order = active_group_member_order(&old_groups, &group_name, &active_names);
            (active, order)
        };
        {
            let mut dynamic = self.dynamic.write().unwrap_or_else(|e| e.into_inner());
            let incoming_names: HashSet<String> = tools
                .iter()
                .map(|(tool, _)| tool.name().to_string())
                .collect();
            stale_names = dynamic
                .entry_groups
                .iter()
                .filter(|(name, owner)| *owner == &group_name && !incoming_names.contains(*name))
                .map(|(name, _)| name.clone())
                .collect();
            if !stale_names.is_empty() {
                let stale_set: HashSet<&str> = stale_names.iter().map(String::as_str).collect();
                dynamic
                    .entries
                    .retain(|entry| !stale_set.contains(entry.tool.name()));
                for name in &stale_names {
                    dynamic.entry_groups.remove(name);
                }
            }
            for (tool, origin) in tools {
                let name = tool.name().to_string();
                if base_names.contains(name.as_str()) {
                    continue;
                }
                if let Some(pos) = dynamic.entries.iter().position(|e| e.tool.name() == name) {
                    let same_group = dynamic
                        .entry_groups
                        .get(&name)
                        .is_some_and(|existing| existing == &group_name);
                    let same_origin = dynamic.entries[pos].origin == origin;
                    if same_group || same_origin {
                        dynamic.entries[pos] = ToolEntry { tool, origin };
                        dynamic
                            .entry_groups
                            .insert(name.clone(), group_name.clone());
                        registered.push(name);
                    }
                    continue;
                }
                dynamic.entries.push(ToolEntry { tool, origin });
                dynamic
                    .entry_groups
                    .insert(name.clone(), group_name.clone());
                registered.push(name);
            }
            if let Some(existing) = dynamic.groups.iter_mut().find(|g| g.name == group_name) {
                *existing = group;
            } else {
                dynamic.groups.push(group);
            }
        }
        let (entries, groups) = self.snapshot_catalog();
        let new_entry_groups = self
            .dynamic
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .entry_groups
            .clone();
        let present_names: HashSet<&str> = entries.iter().map(|e| e.tool.name()).collect();
        let active_mutated = {
            let mut shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            if !stale_names.is_empty() {
                let stale_set: HashSet<&str> = stale_names.iter().map(String::as_str).collect();
                shared.activation_order.retain(|name| {
                    !stale_set.contains(name.as_str()) || present_names.contains(name.as_str())
                });
            }
            if activate_default {
                shared.active_groups.insert(group_name.clone());
            }
            for entry in &entries {
                if Self::entry_active(&groups, entry, &shared, self.overlay.as_deref()) {
                    shared.record_activated(entry.tool.name());
                }
            }
            if old_active.is_empty() {
                false
            } else {
                let new_active = active_group_fingerprints(
                    &entries,
                    &groups,
                    &new_entry_groups,
                    &group_name,
                    &shared,
                    self.overlay.as_deref(),
                );
                let old_len = old_active.len();
                let prefix_changed =
                    new_active.len() < old_len || new_active[..old_len] != old_active[..];
                let old_names: HashSet<&str> = old_active
                    .iter()
                    .map(|(name, _, _, _)| name.as_str())
                    .collect();
                let new_order = active_group_member_order(&groups, &group_name, &old_names);
                let reordered = new_order != old_order;
                prefix_changed || reordered
            }
        };
        if active_mutated {
            self.bump_generation_internal();
        }
        registered
    }

    /// Returns a derived toolkit with an extra ungrouped tool appended.
    pub fn with_tool(&self, tool: Arc<dyn Tool>) -> Toolkit {
        self.with_tool_origin(tool, ToolOrigin::Builtin)
    }

    /// Like [`Toolkit::with_tool`] with an explicit host-stamped origin. The
    /// existing tools keep their origins.
    pub fn with_tool_origin(&self, tool: Arc<dyn Tool>, origin: ToolOrigin) -> Toolkit {
        let new_entry = ToolEntry { tool, origin };
        let mut entries = self.entries.clone();
        entries.push(new_entry.clone());
        let derived = self.derived(entries);
        let (_, groups) = derived.snapshot_catalog();
        let mut shared = derived.shared.lock().unwrap_or_else(|e| e.into_inner());
        if Self::entry_active(&groups, &new_entry, &shared, derived.overlay.as_deref()) {
            shared.record_activated(new_entry.tool.name());
        }
        drop(shared);
        derived
    }

    /// Returns a derived toolkit with `tool` replacing any existing tools of
    /// the same name, or appended when the name is unused.
    pub fn with_replaced_tool(&self, tool: Arc<dyn Tool>) -> Toolkit {
        self.with_replaced_tool_origin(tool, ToolOrigin::Builtin)
    }

    /// Like [`Toolkit::with_replaced_tool`] with an explicit origin for the
    /// replacement. Other tools keep their origins.
    pub fn with_replaced_tool_origin(&self, tool: Arc<dyn Tool>, origin: ToolOrigin) -> Toolkit {
        let name = tool.name().to_string();
        let replacement = ToolEntry { tool, origin };
        let mut entries = Vec::with_capacity(self.entries.len() + 1);
        let mut replaced_entry: Option<&ToolEntry> = None;
        for existing in &self.entries {
            if existing.tool.name() == name {
                if replaced_entry.is_none() {
                    replaced_entry = Some(existing);
                    entries.push(replacement.clone());
                }
            } else {
                entries.push(existing.clone());
            }
        }
        if replaced_entry.is_none() {
            entries.push(replacement.clone());
        }
        let mut derived = self.derived(entries);
        let (_, groups) = derived.snapshot_catalog();
        let active_changed = {
            let mut shared = derived.shared.lock().unwrap_or_else(|e| e.into_inner());
            let was_active = replaced_entry.is_some_and(|prev| {
                Self::entry_active(&groups, prev, &shared, derived.overlay.as_deref())
            });
            let replacement_active =
                Self::entry_active(&groups, &replacement, &shared, derived.overlay.as_deref());
            let changed = replaced_entry.is_some_and(|prev| {
                was_active != replacement_active
                    || (was_active
                        && (prev.origin != replacement.origin
                            || prev.tool.description() != replacement.tool.description()
                            || prev.tool.parameters() != replacement.tool.parameters()))
            });
            if replacement_active {
                shared.record_activated(replacement.tool.name());
            }
            changed
        };
        if active_changed {
            derived.local_generation_bumps = derived.local_generation_bumps.saturating_add(1);
        }
        derived
    }

    fn group_names_for(groups: &[ToolGroup], name: &str) -> Vec<String> {
        groups
            .iter()
            .filter(|group| group.tools.iter().any(|tool| tool == name))
            .map(|group| group.name.clone())
            .collect()
    }

    fn descriptor_for(groups: &[ToolGroup], entry: &ToolEntry) -> ToolDescriptor {
        let tool = &entry.tool;
        let name = tool.name().to_string();
        ToolDescriptor {
            name: name.clone(),
            description: tool.description().to_string(),
            namespace: tool.namespace().map(str::to_string),
            exposure: tool.exposure(),
            origin: entry.origin.clone(),
            groups: Self::group_names_for(groups, &name),
            default_active: tool.default_active(),
            read_only: tool.is_read_only(),
            annotations: tool.annotations(),
        }
    }

    pub(crate) fn entry_active(
        groups: &[ToolGroup],
        entry: &ToolEntry,
        shared: &SharedActivation,
        overlay: Option<&LoadoutOverlay>,
    ) -> bool {
        let name = entry.tool.name();
        let exposure = entry.tool.exposure();
        if exposure == ToolExposure::Hidden {
            return false;
        }
        if let Some(overlay) = overlay
            && (!overlay.ceiling.contains(name)
                || overlay.denied.contains(name)
                || overlay.hidden_declarations.contains(name))
        {
            return false;
        }
        let extra_active = shared.extra_active.contains(name)
            || overlay.is_some_and(|overlay| overlay.enabled.contains(name));
        let grouped = groups
            .iter()
            .any(|group| group.tools.iter().any(|tool| tool == name));
        let group_active = groups.iter().any(|group| {
            shared.active_groups.contains(&group.name)
                && group.tools.iter().any(|tool| tool == name)
        });
        let group_ok = !grouped || group_active || extra_active;
        let exposure_ok = match exposure {
            ToolExposure::Direct | ToolExposure::ModelOnly => true,
            ToolExposure::Deferred => entry.tool.default_active() || extra_active,
            ToolExposure::Hidden => false,
        };
        group_ok && exposure_ok
    }

    fn active_name_set_from(&self, entries: &[ToolEntry], groups: &[ToolGroup]) -> HashSet<String> {
        let shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        let overlay = self.overlay.as_deref();
        entries
            .iter()
            .filter(|entry| Self::entry_active(groups, entry, &shared, overlay))
            .map(|entry| entry.tool.name().to_string())
            .collect()
    }

    pub fn all_tools(&self) -> Vec<Arc<dyn Tool>> {
        let (entries, _) = self.snapshot_catalog();
        entries.into_iter().map(|entry| entry.tool).collect()
    }

    pub fn active_tools(&self) -> Vec<Arc<dyn Tool>> {
        self.active_tools_with_origins()
            .into_iter()
            .map(|(tool, _)| tool)
            .collect()
    }

    pub fn all_tools_with_origins(&self) -> Vec<(Arc<dyn Tool>, ToolOrigin)> {
        let (entries, _) = self.snapshot_catalog();
        entries
            .into_iter()
            .map(|entry| (entry.tool, entry.origin))
            .collect()
    }

    /// Tools eligible for nested invocation (`execute_nested_tool`).
    ///
    /// When a loadout overlay is active, non-`Hidden` tools must be inside
    /// `ceiling` and absent from `denied`; `Hidden` tools stay eligible unless
    /// explicitly listed in `denied`.
    pub fn nested_tools_with_origins(&self) -> Vec<(Arc<dyn Tool>, ToolOrigin)> {
        let (entries, _) = self.snapshot_catalog();
        let overlay = self.overlay.as_deref();
        entries
            .into_iter()
            .filter(|entry| {
                let Some(overlay) = overlay else {
                    return true;
                };
                let name = entry.tool.name();
                if overlay.denied.contains(name) {
                    return false;
                }
                entry.tool.exposure() == ToolExposure::Hidden || overlay.ceiling.contains(name)
            })
            .map(|entry| (entry.tool, entry.origin))
            .collect()
    }

    pub fn active_tools_with_origins(&self) -> Vec<(Arc<dyn Tool>, ToolOrigin)> {
        let (entries, groups) = self.snapshot_catalog();
        let shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        let overlay = self.overlay.as_deref();
        let active_entries: Vec<ToolEntry> = entries
            .into_iter()
            .filter(|entry| Self::entry_active(&groups, entry, &shared, overlay))
            .collect();
        let mut by_name: HashMap<&str, Vec<usize>> = HashMap::with_capacity(active_entries.len());
        for (idx, entry) in active_entries.iter().enumerate() {
            by_name.entry(entry.tool.name()).or_default().push(idx);
        }
        let mut ordered = Vec::with_capacity(active_entries.len());
        let mut emitted = vec![false; active_entries.len()];
        for name in &shared.activation_order {
            if let Some(indices) = by_name.get(name.as_str()) {
                for &idx in indices {
                    if !emitted[idx] {
                        ordered.push((
                            active_entries[idx].tool.clone(),
                            active_entries[idx].origin.clone(),
                        ));
                        emitted[idx] = true;
                    }
                }
            }
        }
        for (idx, entry) in active_entries.into_iter().enumerate() {
            if !emitted[idx] {
                ordered.push((entry.tool, entry.origin));
            }
        }
        ordered
    }

    pub fn origin_of(&self, name: &str) -> Option<ToolOrigin> {
        let (entries, _) = self.snapshot_catalog();
        entries
            .into_iter()
            .find(|entry| entry.tool.name() == name)
            .map(|entry| entry.origin)
    }

    fn definition_for(&self, tool: &dyn Tool) -> ToolDefinition {
        let mut definition = ToolDefinition::from(&tool.spec());
        if let Some(overlay) = &self.overlay
            && let Some(override_desc) = overlay.description_overrides.get(definition.name.as_str())
        {
            definition.description = override_desc.clone();
        }
        definition
    }

    pub fn active_definitions(&self) -> Vec<ToolDefinition> {
        self.active_tools()
            .iter()
            .map(|tool| self.definition_for(tool.as_ref()))
            .collect()
    }

    /// Tools whose model declarations are hidden via loadout overlay.
    pub fn hidden_declarations(&self) -> BTreeSet<String> {
        self.overlay
            .as_ref()
            .map(|overlay| overlay.hidden_declarations.clone())
            .unwrap_or_default()
    }

    /// Per-turn model-facing description overrides installed by loadout overlay.
    pub fn description_overrides(&self) -> BTreeMap<String, String> {
        self.overlay
            .as_ref()
            .map(|overlay| overlay.description_overrides.clone())
            .unwrap_or_default()
    }

    /// Active tools excluding Hidden and ModelOnly entries.
    pub fn user_visible_tools(&self) -> Vec<Arc<dyn Tool>> {
        self.active_tools()
            .into_iter()
            .filter(|tool| {
                !matches!(
                    tool.exposure(),
                    ToolExposure::Hidden | ToolExposure::ModelOnly
                )
            })
            .collect()
    }

    /// Model-visible definitions for user-facing listings (excludes Hidden and
    /// ModelOnly tools).
    pub fn user_visible_definitions(&self) -> Vec<ToolDefinition> {
        self.user_visible_tools()
            .iter()
            .map(|tool| self.definition_for(tool.as_ref()))
            .collect()
    }

    pub fn is_tool_active(&self, name: &str) -> bool {
        let (entries, groups) = self.snapshot_catalog();
        let Some(entry) = entries.iter().find(|entry| entry.tool.name() == name) else {
            return false;
        };
        let shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        Self::entry_active(&groups, entry, &shared, self.overlay.as_deref())
    }

    pub fn active_groups(&self) -> Vec<String> {
        let (_, groups) = self.snapshot_catalog();
        let shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        groups
            .into_iter()
            .filter(|group| shared.active_groups.contains(&group.name))
            .map(|group| group.name)
            .collect()
    }

    /// Individually activated tool names (sorted for deterministic persistence).
    pub fn extra_active_tools(&self) -> Vec<String> {
        let shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        let mut tools: Vec<String> = shared.extra_active.iter().cloned().collect();
        tools.sort();
        tools
    }

    /// Restore previously persisted group and individual tool activations,
    /// ignoring unknown, uninstalled, or `Hidden` entries cleanly.
    pub fn restore_activation(&self, groups: &[String], tools: &[String]) {
        let (entries, all_groups) = self.snapshot_catalog();
        let valid_groups: HashSet<&str> = all_groups.iter().map(|g| g.name.as_str()).collect();
        let valid_tools: HashSet<&str> = entries
            .iter()
            .filter(|e| e.tool.exposure() != ToolExposure::Hidden)
            .map(|e| e.tool.name())
            .collect();
        let mut shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        for group in groups {
            if valid_groups.contains(group.as_str()) {
                shared.active_groups.insert(group.clone());
            }
        }
        for entry in &entries {
            if Self::entry_active(&all_groups, entry, &shared, self.overlay.as_deref()) {
                shared.record_activated(entry.tool.name());
            }
        }
        for tool in tools {
            if valid_tools.contains(tool.as_str()) {
                shared.extra_active.insert(tool.clone());
                if let Some(entry) = entries.iter().find(|e| e.tool.name() == tool)
                    && Self::entry_active(&all_groups, entry, &shared, self.overlay.as_deref())
                {
                    shared.record_activated(tool);
                }
            }
        }
    }

    pub fn activate_group(&self, name: &str) -> Result<bool, LoomError> {
        let (entries, groups) = self.snapshot_catalog();
        if !groups.iter().any(|group| group.name == name) {
            return Err(LoomError::config(format!("unknown tool group: {name}")));
        }
        let mut shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        let inserted = shared.active_groups.insert(name.to_string());
        if inserted {
            for entry in &entries {
                if Self::entry_active(&groups, entry, &shared, self.overlay.as_deref()) {
                    shared.record_activated(entry.tool.name());
                }
            }
        }
        Ok(inserted)
    }

    pub fn deactivate_group(&self, name: &str) -> Result<bool, LoomError> {
        let (entries, groups) = self.snapshot_catalog();
        if !groups.iter().any(|group| group.name == name) {
            return Err(LoomError::config(format!("unknown tool group: {name}")));
        }
        let (removed, removed_active) = {
            let mut shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            let removed = shared.active_groups.remove(name);
            let mut removed_active = false;
            if removed {
                let inactive: HashSet<&str> = entries
                    .iter()
                    .filter(|entry| !Self::entry_active(&groups, entry, &shared, None))
                    .map(|entry| entry.tool.name())
                    .collect();
                let before = shared.activation_order.len();
                shared
                    .activation_order
                    .retain(|tool_name| !inactive.contains(tool_name.as_str()));
                removed_active = shared.activation_order.len() < before;
            }
            (removed, removed_active)
        };
        if removed_active {
            self.bump_generation_internal();
        }
        Ok(removed)
    }

    pub fn groups_metadata(&self) -> String {
        let (_, groups) = self.snapshot_catalog();
        metadata_lines(&groups)
    }

    /// Activate a Deferred or group-gated tool individually. Unknown and
    /// Hidden tools are configuration errors; tools outside the loadout
    /// ceiling or denied return `Ok(false)`. Already active tools return
    /// `Ok(false)`.
    pub fn activate_tool(&self, name: &str) -> Result<bool, LoomError> {
        let (entries, groups) = self.snapshot_catalog();
        let Some(entry) = entries.iter().find(|entry| entry.tool.name() == name) else {
            return Err(LoomError::config(format!("unknown tool: {name}")));
        };
        if entry.tool.exposure() == ToolExposure::Hidden {
            return Err(LoomError::config(format!("tool is hidden: {name}")));
        }
        if let Some(overlay) = &self.overlay
            && (!overlay.ceiling.contains(name)
                || overlay.denied.contains(name)
                || overlay.hidden_declarations.contains(name))
        {
            return Ok(false);
        }
        let mut shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        if Self::entry_active(&groups, entry, &shared, self.overlay.as_deref()) {
            return Ok(false);
        }
        let inserted = shared.extra_active.insert(name.to_string());
        if inserted {
            shared.record_activated(name);
        }
        Ok(inserted)
    }

    /// Snapshot the current descriptors, groups, activation, and overlay as a
    /// loadout for host policy hooks.
    pub fn loadout(&self) -> ToolLoadout {
        let (entries, groups) = self.snapshot_catalog();
        let descriptors: Vec<ToolDescriptor> = entries
            .iter()
            .map(|entry| Self::descriptor_for(&groups, entry))
            .collect();
        let (ceiling, denied, hidden_declarations, description_overrides) = match &self.overlay {
            Some(overlay) => (
                overlay.ceiling.clone(),
                overlay.denied.clone(),
                overlay.hidden_declarations.clone(),
                overlay.description_overrides.clone(),
            ),
            None => (
                descriptors
                    .iter()
                    .filter(|descriptor| descriptor.exposure != ToolExposure::Hidden)
                    .map(|descriptor| descriptor.name.clone())
                    .collect(),
                BTreeSet::new(),
                BTreeSet::new(),
                BTreeMap::new(),
            ),
        };
        let shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        let mut enabled: BTreeSet<String> = shared.extra_active.iter().cloned().collect();
        if let Some(overlay) = &self.overlay {
            enabled.extend(overlay.enabled.iter().cloned());
        }
        let active_groups: BTreeSet<String> = shared.active_groups.iter().cloned().collect();
        ToolLoadout::from_snapshot(crate::loadout::ToolLoadoutSnapshot {
            descriptors,
            groups,
            ceiling,
            denied,
            enabled,
            hidden_declarations,
            description_overrides,
            active_groups,
        })
    }

    /// Derive a toolkit view applying `loadout` as a narrow-only overlay. The
    /// derived view shares dynamic catalog and runtime group/individual
    /// activation with this toolkit; its ceiling can only shrink and denials
    /// only accumulate when applied to an already-overlaid view.
    pub fn apply_loadout(&self, loadout: ToolLoadout) -> Toolkit {
        let ceiling = match &self.overlay {
            Some(existing) => existing
                .ceiling
                .intersection(loadout.ceiling())
                .cloned()
                .collect(),
            None => loadout.ceiling().clone(),
        };
        let mut denied = match &self.overlay {
            Some(existing) => existing.denied.clone(),
            None => BTreeSet::new(),
        };
        denied.extend(loadout.denied().iter().cloned());
        let mut hidden_declarations = match &self.overlay {
            Some(existing) => existing.hidden_declarations.clone(),
            None => BTreeSet::new(),
        };
        hidden_declarations.extend(loadout.hidden_declarations().iter().cloned());
        let mut description_overrides = match &self.overlay {
            Some(existing) => existing.description_overrides.clone(),
            None => BTreeMap::new(),
        };
        description_overrides.extend(
            loadout
                .description_overrides()
                .iter()
                .map(|(k, v)| (k.clone(), v.clone())),
        );
        let mut enabled: BTreeSet<String> = loadout.enabled().iter().cloned().collect();
        enabled.retain(|name| {
            ceiling.contains(name) && !denied.contains(name) && !hidden_declarations.contains(name)
        });
        Toolkit {
            entries: self.entries.clone(),
            groups: self.groups.clone(),
            dynamic: self.dynamic.clone(),
            shared: self.shared.clone(),
            overlay: Some(Arc::new(LoadoutOverlay {
                ceiling,
                denied,
                enabled,
                hidden_declarations,
                description_overrides,
            })),
            local_generation_bumps: self.local_generation_bumps,
        }
    }

    /// Search searchable tools (grouped or `Deferred`, excluding `Hidden`)
    /// using weighted BM25 ranking with identifier exact/prefix bonuses and
    /// activate only the top `DEFAULT_TOOL_SEARCH_LIMIT` matches.
    pub fn search_and_activate(&self, query: &str) -> SearchOutcome {
        self.search_and_activate_with_limit(query, DEFAULT_TOOL_SEARCH_LIMIT)
    }

    /// Search searchable tools and activate only the top `limit` matches
    /// (clamped to `1..=MAX_TOOL_SEARCH_LIMIT`) by inserting them into
    /// `extra_active` rather than enabling whole groups.
    pub fn search_and_activate_with_limit(&self, query: &str, limit: usize) -> SearchOutcome {
        let overlay_allows = |name: &str| match &self.overlay {
            Some(overlay) => {
                overlay.ceiling.contains(name)
                    && !overlay.denied.contains(name)
                    && !overlay.hidden_declarations.contains(name)
            }
            None => true,
        };
        let (entries, groups) = self.snapshot_catalog();
        let descriptors: Vec<ToolDescriptor> = entries
            .iter()
            .map(|entry| Self::descriptor_for(&groups, entry))
            .filter(|descriptor| overlay_allows(&descriptor.name))
            .collect();
        let ranked = rank_tools(&descriptors, &groups, query, limit);
        if ranked.matched_tools.is_empty() {
            return SearchOutcome {
                matched_groups: Vec::new(),
                newly_active_tools: Vec::new(),
                matched_namespaces: Vec::new(),
                matched_tools: Vec::new(),
                total_matches: 0,
            };
        }

        let was_active = self.active_name_set_from(&entries, &groups);
        let mut newly_active_tools = Vec::new();
        {
            let mut shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            for name in &ranked.matched_tools {
                if overlay_allows(name) && !was_active.contains(name) {
                    shared.extra_active.insert(name.clone());
                    shared.record_activated(name);
                    newly_active_tools.push(name.clone());
                }
            }
        }

        SearchOutcome {
            matched_groups: ranked.matched_groups,
            newly_active_tools,
            matched_namespaces: ranked.matched_namespaces,
            matched_tools: ranked.matched_tools,
            total_matches: ranked.total_matches,
        }
    }
}

/// Clears the active per-turn toolkit slot when a turn exits or drops.
pub(crate) struct TurnToolkitGuard {
    slot: Arc<RwLock<Option<Toolkit>>>,
}

impl TurnToolkitGuard {
    pub(crate) fn install(slot: Arc<RwLock<Option<Toolkit>>>, toolkit: Option<Toolkit>) -> Self {
        *slot.write().unwrap_or_else(|e| e.into_inner()) = toolkit;
        Self { slot }
    }
}

impl Drop for TurnToolkitGuard {
    fn drop(&mut self) {
        *self.slot.write().unwrap_or_else(|e| e.into_inner()) = None;
    }
}
