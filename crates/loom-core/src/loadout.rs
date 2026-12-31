//! Tool loadout snapshot and host-owned ceiling policy.
//!
//! A loadout captures the descriptor metadata, groups, and activation state a
//! host sees for one turn. Mutations only narrow the ceiling or activate
//! Deferred tools that remain available; nothing can add a tool outside the
//! ceiling or resurrect a denied or Hidden tool.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use crate::tool::{ToolAnnotations, ToolExposure, ToolOrigin};
use crate::toolkit::ToolGroup;

/// Metadata for one registered tool as exposed to loadout policy and search.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolDescriptor {
    pub name: String,
    pub description: String,
    pub namespace: Option<String>,
    pub exposure: ToolExposure,
    pub origin: ToolOrigin,
    pub groups: Vec<String>,
    pub default_active: bool,
    pub read_only: bool,
    pub annotations: ToolAnnotations,
}

/// Snapshot of tool exposure and activation for a turn, plus the policy
/// ceiling and denials that may only narrow it.
#[derive(Debug, Clone)]
pub struct ToolLoadout {
    descriptors: Vec<ToolDescriptor>,
    groups: Vec<ToolGroup>,
    ceiling: BTreeSet<String>,
    denied: BTreeSet<String>,
    enabled: BTreeSet<String>,
    hidden_declarations: BTreeSet<String>,
    description_overrides: BTreeMap<String, String>,
    active_groups: BTreeSet<String>,
    base_active: BTreeSet<String>,
}

pub(crate) struct ToolLoadoutSnapshot {
    pub(crate) descriptors: Vec<ToolDescriptor>,
    pub(crate) groups: Vec<ToolGroup>,
    pub(crate) ceiling: BTreeSet<String>,
    pub(crate) denied: BTreeSet<String>,
    pub(crate) enabled: BTreeSet<String>,
    pub(crate) hidden_declarations: BTreeSet<String>,
    pub(crate) description_overrides: BTreeMap<String, String>,
    pub(crate) active_groups: BTreeSet<String>,
}

impl ToolLoadout {
    /// Construct a loadout with every non-Hidden tool in the ceiling and no
    /// denials or explicit activations. Groups with `default_active` start
    /// active.
    pub fn new(descriptors: Vec<ToolDescriptor>, groups: Vec<ToolGroup>) -> Self {
        let ceiling = descriptors
            .iter()
            .filter(|descriptor| descriptor.exposure != ToolExposure::Hidden)
            .map(|descriptor| descriptor.name.clone())
            .collect();
        let active_groups = groups
            .iter()
            .filter(|group| group.default_active)
            .map(|group| group.name.clone())
            .collect::<BTreeSet<_>>();
        let mut loadout = Self {
            descriptors,
            groups,
            ceiling,
            denied: BTreeSet::new(),
            enabled: BTreeSet::new(),
            hidden_declarations: BTreeSet::new(),
            description_overrides: BTreeMap::new(),
            active_groups,
            base_active: BTreeSet::new(),
        };
        loadout.base_active = loadout
            .descriptors
            .iter()
            .filter(|descriptor| loadout.is_active(&descriptor.name))
            .map(|descriptor| descriptor.name.clone())
            .collect();
        loadout
    }

    pub(crate) fn from_snapshot(snapshot: ToolLoadoutSnapshot) -> Self {
        let mut loadout = Self {
            descriptors: snapshot.descriptors,
            groups: snapshot.groups,
            ceiling: snapshot.ceiling,
            denied: snapshot.denied,
            enabled: snapshot.enabled,
            hidden_declarations: snapshot.hidden_declarations,
            description_overrides: snapshot.description_overrides,
            active_groups: snapshot.active_groups,
            base_active: BTreeSet::new(),
        };
        loadout.base_active = loadout
            .descriptors
            .iter()
            .filter(|descriptor| loadout.is_active(&descriptor.name))
            .map(|descriptor| descriptor.name.clone())
            .collect();
        loadout
    }

    pub fn descriptors(&self) -> &[ToolDescriptor] {
        &self.descriptors
    }

    pub fn groups(&self) -> &[ToolGroup] {
        &self.groups
    }

    pub fn ceiling(&self) -> &BTreeSet<String> {
        &self.ceiling
    }

    pub fn denied(&self) -> &BTreeSet<String> {
        &self.denied
    }

    pub fn enabled(&self) -> &BTreeSet<String> {
        &self.enabled
    }

    pub fn hidden_declarations(&self) -> &BTreeSet<String> {
        &self.hidden_declarations
    }

    pub fn description_overrides(&self) -> &BTreeMap<String, String> {
        &self.description_overrides
    }

    pub fn is_declaration_hidden(&self, name: &str) -> bool {
        self.hidden_declarations.contains(name)
    }

    pub fn description_override(&self, name: &str) -> Option<&str> {
        self.description_overrides.get(name).map(String::as_str)
    }

    pub fn base_active(&self) -> &BTreeSet<String> {
        &self.base_active
    }

    fn descriptor(&self, name: &str) -> Option<&ToolDescriptor> {
        self.descriptors
            .iter()
            .find(|descriptor| descriptor.name == name)
    }

    fn group_active(&self, name: &str) -> bool {
        self.groups.iter().any(|group| {
            self.active_groups.contains(&group.name) && group.tools.iter().any(|tool| tool == name)
        })
    }

    fn is_grouped(&self, name: &str) -> bool {
        self.groups
            .iter()
            .any(|group| group.tools.iter().any(|tool| tool == name))
    }

    fn active_descriptor(&self, descriptor: &ToolDescriptor) -> bool {
        if descriptor.exposure == ToolExposure::Hidden {
            return false;
        }
        let name = descriptor.name.as_str();
        if !self.ceiling.contains(name)
            || self.denied.contains(name)
            || self.hidden_declarations.contains(name)
        {
            return false;
        }
        let extra_active = self.enabled.contains(name);
        let group_ok = !self.is_grouped(name) || self.group_active(name) || extra_active;
        let exposure_ok = match descriptor.exposure {
            ToolExposure::Direct | ToolExposure::ModelOnly => true,
            ToolExposure::Deferred => descriptor.default_active || extra_active,
            ToolExposure::Hidden => false,
        };
        group_ok && exposure_ok
    }

    /// Whether a descriptor exists and is active under this loadout.
    pub fn is_active(&self, name: &str) -> bool {
        self.descriptor(name)
            .is_some_and(|descriptor| self.active_descriptor(descriptor))
    }

    /// Whether a tool exists, is not Hidden, remains in the ceiling, and has
    /// not been denied. Such a tool may still be inactive (for example a
    /// Deferred or group-gated tool).
    pub fn is_available(&self, name: &str) -> bool {
        self.descriptor(name).is_some_and(|descriptor| {
            descriptor.exposure != ToolExposure::Hidden
                && self.ceiling.contains(name)
                && !self.denied.contains(name)
                && !self.hidden_declarations.contains(name)
        })
    }

    pub fn in_ceiling(&self, name: &str) -> bool {
        self.ceiling.contains(name)
    }

    /// Active tool names in descriptor registration order.
    pub fn active_tools(&self) -> Vec<String> {
        self.descriptors
            .iter()
            .filter(|descriptor| self.active_descriptor(descriptor))
            .map(|descriptor| descriptor.name.clone())
            .collect()
    }

    /// Active tool names excluding Hidden and ModelOnly entries.
    pub fn user_visible_tools(&self) -> Vec<String> {
        self.descriptors
            .iter()
            .filter(|descriptor| {
                !matches!(
                    descriptor.exposure,
                    ToolExposure::Hidden | ToolExposure::ModelOnly
                ) && self.active_descriptor(descriptor)
            })
            .map(|descriptor| descriptor.name.clone())
            .collect()
    }

    /// Explicitly enable a Deferred or group-gated tool within the ceiling.
    /// Hidden, denied, unknown, or out-of-ceiling tools return false.
    pub fn enable(&mut self, name: &str) -> bool {
        let Some(descriptor) = self.descriptor(name) else {
            return false;
        };
        if descriptor.exposure == ToolExposure::Hidden
            || !self.ceiling.contains(name)
            || self.denied.contains(name)
            || self.hidden_declarations.contains(name)
        {
            return false;
        }
        self.enabled.insert(name.to_string())
    }

    /// Hide a tool's model declaration while keeping it eligible for nested
    /// `execute_tool` calls (unless separately denied or outside the ceiling).
    pub fn hide_declaration(&mut self, name: &str) -> bool {
        if self.descriptor(name).is_none() {
            return false;
        }
        self.enabled.remove(name);
        self.hidden_declarations.insert(name.to_string())
    }

    /// Remove a tool from `hidden_declarations` for this loadout. When applied
    /// onto an already-overlaid toolkit whose host overlay hides `name`, the
    /// outer overlay remains authoritative.
    pub fn unhide_declaration(&mut self, name: &str) -> bool {
        self.hidden_declarations.remove(name)
    }

    /// Override the model-facing description for a registered tool without
    /// mutating the underlying `Tool` or `ToolSpec`.
    pub fn override_description(&mut self, name: &str, description: impl Into<String>) -> bool {
        if self.descriptor(name).is_none() {
            return false;
        }
        let next = description.into();
        if self
            .description_overrides
            .get(name)
            .is_some_and(|prev| prev == &next)
        {
            return false;
        }
        self.description_overrides.insert(name.to_string(), next);
        true
    }

    /// Deny a tool for this loadout and drop any explicit activation.
    ///
    /// Recording a `Hidden` tool in `denied` keeps it blocked from nested
    /// invocation as well; `Hidden` tools remain un-activatable for the model.
    pub fn disable(&mut self, name: &str) -> bool {
        if self.descriptor(name).is_none() {
            return false;
        }
        self.enabled.remove(name);
        self.denied.insert(name.to_string())
    }

    /// Narrow the ceiling to the intersection with `names`. Unknown names are
    /// ignored and previously removed tools can never be restored. Returns the
    /// number of tools removed from the ceiling.
    pub fn allow_only<I, S>(&mut self, names: I) -> usize
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let known: HashSet<String> = self
            .descriptors
            .iter()
            .map(|descriptor| descriptor.name.clone())
            .collect();
        let requested: HashSet<String> = names
            .into_iter()
            .map(|name| name.as_ref().to_string())
            .filter(|name| known.contains(name))
            .collect();
        let before = self.ceiling.len();
        self.ceiling.retain(|name| requested.contains(name));
        let removed = before - self.ceiling.len();
        self.enabled.retain(|name| self.ceiling.contains(name));
        removed
    }

    /// Deny every non-Hidden tool in `namespace` and drop explicit activations.
    /// Returns the number of newly denied tools.
    pub fn deny_namespace(&mut self, namespace: &str) -> usize {
        let names: Vec<String> = self
            .descriptors
            .iter()
            .filter(|descriptor| {
                descriptor.exposure != ToolExposure::Hidden
                    && descriptor.namespace.as_deref() == Some(namespace)
            })
            .map(|descriptor| descriptor.name.clone())
            .collect();
        let mut count = 0;
        for name in names {
            self.enabled.remove(&name);
            if self.denied.insert(name) {
                count += 1;
            }
        }
        count
    }

    /// Enable available Deferred tools in `namespace`. Returns the number of
    /// tools that became newly active.
    pub fn activate_namespace(&mut self, namespace: &str) -> usize {
        let candidates: Vec<String> = self
            .descriptors
            .iter()
            .filter(|descriptor| {
                descriptor.exposure == ToolExposure::Deferred
                    && descriptor.namespace.as_deref() == Some(namespace)
            })
            .map(|descriptor| descriptor.name.clone())
            .collect();
        let mut activated = 0;
        for name in candidates {
            if self.is_active(&name) || !self.is_available(&name) {
                continue;
            }
            if self.enable(&name) {
                activated += 1;
            }
        }
        activated
    }
}
