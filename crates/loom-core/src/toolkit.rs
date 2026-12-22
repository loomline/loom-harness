use std::collections::{BTreeSet, HashSet};
use std::sync::{Arc, Mutex, RwLock};

use serde::{Deserialize, Serialize};

use crate::error::LoomError;
use crate::loadout::{ToolDescriptor, ToolLoadout};
use crate::tool::{Tool, ToolDefinition, ToolExposure, ToolOrigin};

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

/// Result of a host-owned tool search. `matched_groups` and
/// `newly_active_tools` keep the original shape; `matched_namespaces` and
/// `matched_tools` report the additional namespace/tool matches.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchOutcome {
    pub matched_groups: Vec<String>,
    pub newly_active_tools: Vec<String>,
    pub matched_namespaces: Vec<String>,
    pub matched_tools: Vec<String>,
}

/// Shared activation state. Holds only names/groups, never tool or Toolkit
/// handles, so tool search implementations can hold a `Toolkit` without
/// forming an `Arc` cycle.
struct SharedActivation {
    active_groups: HashSet<String>,
    /// Tools activated individually through `activate_tool`, search, or a
    /// loadout namespace activation.
    extra_active: HashSet<String>,
}

/// Narrow-only policy overlay produced by applying a loadout.
#[derive(Clone)]
struct LoadoutOverlay {
    ceiling: BTreeSet<String>,
    denied: BTreeSet<String>,
    enabled: BTreeSet<String>,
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
struct ToolEntry {
    tool: Arc<dyn Tool>,
    origin: ToolOrigin,
}

/// Tool registry with exposure tiers, groups, namespaces, and loadout
/// overlays. Ungrouped Direct tools are active by default; grouped tools need
/// an active group or individual activation; Deferred tools also need
/// `default_active` or individual activation; Hidden tools are never active.
#[derive(Clone)]
pub struct Toolkit {
    entries: Vec<ToolEntry>,
    groups: Vec<ToolGroup>,
    shared: Arc<Mutex<SharedActivation>>,
    overlay: Option<Arc<LoadoutOverlay>>,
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
        let active_groups = groups
            .iter()
            .filter(|group| group.default_active)
            .map(|group| group.name.clone())
            .collect();
        Self {
            entries,
            groups,
            shared: Arc::new(Mutex::new(SharedActivation {
                active_groups,
                extra_active: HashSet::new(),
            })),
            overlay: None,
        }
    }

    /// Derive a toolkit with new entries while sharing activation state and
    /// any loadout overlay.
    fn derived(&self, entries: Vec<ToolEntry>) -> Toolkit {
        Self {
            entries,
            groups: self.groups.clone(),
            shared: self.shared.clone(),
            overlay: self.overlay.clone(),
        }
    }

    pub fn groups(&self) -> &[ToolGroup] {
        &self.groups
    }

    /// Returns a derived toolkit with an extra ungrouped tool appended.
    pub fn with_tool(&self, tool: Arc<dyn Tool>) -> Toolkit {
        self.with_tool_origin(tool, ToolOrigin::Builtin)
    }

    /// Like [`Toolkit::with_tool`] with an explicit host-stamped origin. The
    /// existing tools keep their origins.
    pub fn with_tool_origin(&self, tool: Arc<dyn Tool>, origin: ToolOrigin) -> Toolkit {
        let mut entries = self.entries.clone();
        entries.push(ToolEntry { tool, origin });
        self.derived(entries)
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
        let mut entries = Vec::with_capacity(self.entries.len() + 1);
        let mut replaced = false;
        for existing in &self.entries {
            if existing.tool.name() == name {
                if !replaced {
                    entries.push(ToolEntry {
                        tool: tool.clone(),
                        origin: origin.clone(),
                    });
                    replaced = true;
                }
            } else {
                entries.push(existing.clone());
            }
        }
        if !replaced {
            entries.push(ToolEntry { tool, origin });
        }
        self.derived(entries)
    }

    fn group_names_for(&self, name: &str) -> Vec<String> {
        self.groups
            .iter()
            .filter(|group| group.tools.iter().any(|tool| tool == name))
            .map(|group| group.name.clone())
            .collect()
    }

    fn descriptor_for(&self, entry: &ToolEntry) -> ToolDescriptor {
        let tool = &entry.tool;
        let name = tool.name().to_string();
        ToolDescriptor {
            name: name.clone(),
            description: tool.description().to_string(),
            namespace: tool.namespace().map(str::to_string),
            exposure: tool.exposure(),
            origin: entry.origin.clone(),
            groups: self.group_names_for(&name),
            default_active: tool.default_active(),
            read_only: tool.is_read_only(),
            annotations: tool.annotations(),
        }
    }

    fn entry_active(
        &self,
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
            && (!overlay.ceiling.contains(name) || overlay.denied.contains(name))
        {
            return false;
        }
        let extra_active = shared.extra_active.contains(name)
            || overlay.is_some_and(|overlay| overlay.enabled.contains(name));
        let grouped = self
            .groups
            .iter()
            .any(|group| group.tools.iter().any(|tool| tool == name));
        let group_active = self.groups.iter().any(|group| {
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

    fn active_name_set(&self) -> HashSet<String> {
        let shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        let overlay = self.overlay.as_deref();
        self.entries
            .iter()
            .filter(|entry| self.entry_active(entry, &shared, overlay))
            .map(|entry| entry.tool.name().to_string())
            .collect()
    }

    pub fn all_tools(&self) -> Vec<Arc<dyn Tool>> {
        self.entries
            .iter()
            .map(|entry| entry.tool.clone())
            .collect()
    }

    pub fn active_tools(&self) -> Vec<Arc<dyn Tool>> {
        self.active_tools_with_origins()
            .into_iter()
            .map(|(tool, _)| tool)
            .collect()
    }

    pub fn all_tools_with_origins(&self) -> Vec<(Arc<dyn Tool>, ToolOrigin)> {
        self.entries
            .iter()
            .map(|entry| (entry.tool.clone(), entry.origin.clone()))
            .collect()
    }

    /// Tools eligible for nested invocation (`execute_nested_tool`).
    ///
    /// When a loadout overlay is active, non-`Hidden` tools must be inside
    /// `ceiling` and absent from `denied`; `Hidden` tools stay eligible unless
    /// explicitly listed in `denied`.
    pub fn nested_tools_with_origins(&self) -> Vec<(Arc<dyn Tool>, ToolOrigin)> {
        let overlay = self.overlay.as_deref();
        self.entries
            .iter()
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
            .map(|entry| (entry.tool.clone(), entry.origin.clone()))
            .collect()
    }

    pub fn active_tools_with_origins(&self) -> Vec<(Arc<dyn Tool>, ToolOrigin)> {
        let shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        let overlay = self.overlay.as_deref();
        self.entries
            .iter()
            .filter(|entry| self.entry_active(entry, &shared, overlay))
            .map(|entry| (entry.tool.clone(), entry.origin.clone()))
            .collect()
    }

    pub fn origin_of(&self, name: &str) -> Option<&ToolOrigin> {
        self.entries
            .iter()
            .find(|entry| entry.tool.name() == name)
            .map(|entry| &entry.origin)
    }

    pub fn active_definitions(&self) -> Vec<ToolDefinition> {
        self.active_tools()
            .iter()
            .map(|tool| ToolDefinition::from(&tool.spec()))
            .collect()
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
            .map(|tool| ToolDefinition::from(&tool.spec()))
            .collect()
    }

    pub fn is_tool_active(&self, name: &str) -> bool {
        let Some(entry) = self.entries.iter().find(|entry| entry.tool.name() == name) else {
            return false;
        };
        let shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        self.entry_active(entry, &shared, self.overlay.as_deref())
    }

    pub fn active_groups(&self) -> Vec<String> {
        let shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        self.groups
            .iter()
            .filter(|group| shared.active_groups.contains(&group.name))
            .map(|group| group.name.clone())
            .collect()
    }

    pub fn activate_group(&self, name: &str) -> Result<bool, LoomError> {
        if !self.groups.iter().any(|group| group.name == name) {
            return Err(LoomError::config(format!("unknown tool group: {name}")));
        }
        let mut shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        Ok(shared.active_groups.insert(name.to_string()))
    }

    pub fn deactivate_group(&self, name: &str) -> Result<bool, LoomError> {
        if !self.groups.iter().any(|group| group.name == name) {
            return Err(LoomError::config(format!("unknown tool group: {name}")));
        }
        let mut shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        Ok(shared.active_groups.remove(name))
    }

    pub fn groups_metadata(&self) -> String {
        metadata_lines(&self.groups)
    }

    /// Activate a Deferred or group-gated tool individually. Unknown and
    /// Hidden tools are configuration errors; tools outside the loadout
    /// ceiling or denied return `Ok(false)`. Already active tools return
    /// `Ok(false)`.
    pub fn activate_tool(&self, name: &str) -> Result<bool, LoomError> {
        let Some(entry) = self.entries.iter().find(|entry| entry.tool.name() == name) else {
            return Err(LoomError::config(format!("unknown tool: {name}")));
        };
        if entry.tool.exposure() == ToolExposure::Hidden {
            return Err(LoomError::config(format!("tool is hidden: {name}")));
        }
        if let Some(overlay) = &self.overlay
            && (!overlay.ceiling.contains(name) || overlay.denied.contains(name))
        {
            return Ok(false);
        }
        let mut shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        if self.entry_active(entry, &shared, self.overlay.as_deref()) {
            return Ok(false);
        }
        Ok(shared.extra_active.insert(name.to_string()))
    }

    /// Snapshot the current descriptors, groups, activation, and overlay as a
    /// loadout for host policy hooks.
    pub fn loadout(&self) -> ToolLoadout {
        let descriptors: Vec<ToolDescriptor> = self
            .entries
            .iter()
            .map(|entry| self.descriptor_for(entry))
            .collect();
        let (ceiling, denied) = match &self.overlay {
            Some(overlay) => (overlay.ceiling.clone(), overlay.denied.clone()),
            None => (
                descriptors
                    .iter()
                    .filter(|descriptor| descriptor.exposure != ToolExposure::Hidden)
                    .map(|descriptor| descriptor.name.clone())
                    .collect(),
                BTreeSet::new(),
            ),
        };
        let shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        let mut enabled: BTreeSet<String> = shared.extra_active.iter().cloned().collect();
        if let Some(overlay) = &self.overlay {
            enabled.extend(overlay.enabled.iter().cloned());
        }
        let active_groups: BTreeSet<String> = shared.active_groups.iter().cloned().collect();
        ToolLoadout::from_snapshot(
            descriptors,
            self.groups.clone(),
            ceiling,
            denied,
            enabled,
            active_groups,
        )
    }

    /// Derive a toolkit view applying `loadout` as a narrow-only overlay. The
    /// derived view shares runtime group/individual activation with this
    /// toolkit; its ceiling can only shrink and denials only accumulate when
    /// applied to an already-overlaid view.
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
        let mut enabled: BTreeSet<String> = loadout.enabled().iter().cloned().collect();
        enabled.retain(|name| ceiling.contains(name) && !denied.contains(name));
        Toolkit {
            entries: self.entries.clone(),
            groups: self.groups.clone(),
            shared: self.shared.clone(),
            overlay: Some(Arc::new(LoadoutOverlay {
                ceiling,
                denied,
                enabled,
            })),
        }
    }

    pub fn search_and_activate(&self, query: &str) -> SearchOutcome {
        let needle = query.trim().to_lowercase();
        if needle.is_empty() {
            return SearchOutcome {
                matched_groups: Vec::new(),
                newly_active_tools: Vec::new(),
                matched_namespaces: Vec::new(),
                matched_tools: Vec::new(),
            };
        }
        let descriptors: Vec<ToolDescriptor> = self
            .entries
            .iter()
            .map(|entry| self.descriptor_for(entry))
            .collect();
        let descriptor_map: std::collections::HashMap<&str, &ToolDescriptor> = descriptors
            .iter()
            .map(|descriptor| (descriptor.name.as_str(), descriptor))
            .collect();
        let matches = |text: &str| text.to_lowercase().contains(&needle);

        let matched_groups: Vec<String> = self
            .groups
            .iter()
            .filter(|group| {
                matches(&group.name)
                    || matches(&group.description)
                    || group.tools.iter().any(|tool_name| {
                        descriptor_map
                            .get(tool_name.as_str())
                            .is_some_and(|descriptor| {
                                descriptor.exposure != ToolExposure::Hidden
                                    && (matches(&descriptor.name)
                                        || matches(&descriptor.description))
                            })
                    })
            })
            .map(|group| group.name.clone())
            .collect();

        let mut matched_namespaces: Vec<String> = descriptors
            .iter()
            .filter(|descriptor| descriptor.exposure != ToolExposure::Hidden)
            .filter_map(|descriptor| descriptor.namespace.as_ref())
            .filter(|namespace| matches(namespace))
            .cloned()
            .collect();
        matched_namespaces.sort();
        matched_namespaces.dedup();

        let matched_tools: Vec<String> = descriptors
            .iter()
            .filter(|descriptor| {
                descriptor.exposure != ToolExposure::Hidden
                    && (matches(&descriptor.name) || matches(&descriptor.description))
            })
            .map(|descriptor| descriptor.name.clone())
            .collect();

        let was_active = self.active_name_set();
        let overlay_allows = |name: &str| match &self.overlay {
            Some(overlay) => overlay.ceiling.contains(name) && !overlay.denied.contains(name),
            None => true,
        };
        {
            let mut shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            for group in &matched_groups {
                shared.active_groups.insert(group.clone());
            }
            for descriptor in &descriptors {
                let namespace_matched = descriptor
                    .namespace
                    .as_deref()
                    .is_some_and(|namespace| matched_namespaces.iter().any(|ns| ns == namespace));
                let tool_matched = matched_tools.iter().any(|name| name == &descriptor.name);
                if descriptor.exposure == ToolExposure::Deferred
                    && (namespace_matched || tool_matched)
                    && overlay_allows(&descriptor.name)
                    && !was_active.contains(&descriptor.name)
                {
                    shared.extra_active.insert(descriptor.name.clone());
                }
            }
        }

        let now_active = self.active_name_set();
        let mut ordered_candidates: Vec<String> = Vec::new();
        for group in &self.groups {
            if matched_groups.iter().any(|name| name == &group.name) {
                ordered_candidates.extend(group.tools.iter().cloned());
            }
        }
        for descriptor in &descriptors {
            if descriptor
                .namespace
                .as_deref()
                .is_some_and(|namespace| matched_namespaces.iter().any(|ns| ns == namespace))
            {
                ordered_candidates.push(descriptor.name.clone());
            }
        }
        ordered_candidates.extend(matched_tools.iter().cloned());
        let mut seen = HashSet::new();
        let newly_active_tools: Vec<String> = ordered_candidates
            .into_iter()
            .filter(|name| {
                seen.insert(name.clone()) && now_active.contains(name) && !was_active.contains(name)
            })
            .collect();

        SearchOutcome {
            matched_groups,
            newly_active_tools,
            matched_namespaces,
            matched_tools,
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
