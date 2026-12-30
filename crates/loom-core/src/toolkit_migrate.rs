use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;

use crate::tool::{ToolExposure, ToolOrigin};
use crate::toolkit::{ActiveToolFingerprint, ToolEntry, ToolGroup, Toolkit};

fn active_fingerprints(toolkit: &Toolkit) -> Vec<ActiveToolFingerprint> {
    toolkit
        .active_tools_with_origins()
        .into_iter()
        .map(|(tool, origin)| {
            (
                tool.name().to_string(),
                tool.description().to_string(),
                tool.parameters(),
                origin,
            )
        })
        .collect()
}

impl Toolkit {
    /// Migrate sticky activation order, active groups, individually activated
    /// tools, dynamic tool groups/entries, and monotonic `catalog_generation`
    /// from a prior [`Toolkit`] onto this rebuilt toolkit.
    pub fn migrate_state_from(&self, previous: &Toolkit) {
        self.migrate_state_from_filtered(previous, |_, _| true);
    }

    /// Like [`Self::migrate_state_from`], pruning any dynamically registered
    /// tool for which `allow_dynamic_tool(name, origin)` returns `false`.
    ///
    /// Preserves `previous.catalog_generation()` when the effective active
    /// tool prefix is unchanged or pure tail-append; bumps monotonically by 1
    /// when any previously active tool was removed, revoked, replaced with a
    /// changed spec/origin, or reordered.
    pub fn migrate_state_from_filtered(
        &self,
        previous: &Toolkit,
        allow_dynamic_tool: impl Fn(&str, &ToolOrigin) -> bool,
    ) {
        let prev_gen = previous.catalog_generation();
        let prev_rev_gen = previous.revocation_generation();
        let prev_active = active_fingerprints(previous);
        let prev_known_groups: HashSet<String> = previous
            .groups()
            .into_iter()
            .map(|group| group.name)
            .collect();
        let (prev_dyn_entries, prev_dyn_entry_groups, prev_dyn_groups): (
            Vec<ToolEntry>,
            HashMap<String, String>,
            Vec<ToolGroup>,
        ) = {
            let dyn_prev = previous.dynamic.read().unwrap_or_else(|e| e.into_inner());
            (
                dyn_prev.entries.clone(),
                dyn_prev.entry_groups.clone(),
                dyn_prev.groups.clone(),
            )
        };
        let (prev_active_groups, prev_extra_active, prev_activation_order) = {
            let shared_prev = previous.shared.lock().unwrap_or_else(|e| e.into_inner());
            (
                shared_prev.active_groups.clone(),
                shared_prev.extra_active.clone(),
                shared_prev.activation_order.clone(),
            )
        };

        if prev_active.is_empty()
            && prev_known_groups.is_empty()
            && prev_dyn_entries.is_empty()
            && prev_dyn_groups.is_empty()
            && prev_active_groups.is_empty()
            && prev_extra_active.is_empty()
            && prev_gen <= 1
            && prev_rev_gen == 0
        {
            return;
        }

        let base_names: HashSet<&str> = self.entries.iter().map(|e| e.tool.name()).collect();
        let base_group_names: HashSet<&str> = self.groups.iter().map(|g| g.name.as_str()).collect();
        let mut disallowed_dyn_tools: HashSet<String> = HashSet::new();
        {
            let mut dynamic = self.dynamic.write().unwrap_or_else(|e| e.into_inner());
            for entry in prev_dyn_entries {
                let name = entry.tool.name().to_string();
                if base_names.contains(name.as_str()) {
                    continue;
                }
                if prev_dyn_entry_groups
                    .get(&name)
                    .is_some_and(|owner| base_group_names.contains(owner.as_str()))
                {
                    // The rebuilt base catalog now owns this group
                    // authoritatively; skip stale dynamic members so dropped
                    // tools never leak as ungrouped active Direct tools.
                    continue;
                }
                if !allow_dynamic_tool(&name, &entry.origin) {
                    disallowed_dyn_tools.insert(name);
                    continue;
                }
                if dynamic.entries.iter().any(|e| e.tool.name() == name) {
                    continue;
                }
                if let Some(owner) = prev_dyn_entry_groups.get(&name) {
                    dynamic.entry_groups.insert(name.clone(), owner.clone());
                }
                dynamic.entries.push(entry);
            }
            for mut group in prev_dyn_groups {
                if base_group_names.contains(group.name.as_str()) {
                    continue;
                }
                let had_tools = !group.tools.is_empty();
                if !disallowed_dyn_tools.is_empty() {
                    group
                        .tools
                        .retain(|name| !disallowed_dyn_tools.contains(name));
                }
                if had_tools && group.tools.is_empty() {
                    continue;
                }
                if let Some(existing) = dynamic.groups.iter_mut().find(|g| g.name == group.name) {
                    *existing = group;
                } else {
                    dynamic.groups.push(group);
                }
            }
        }

        let (entries, all_groups) = self.snapshot_catalog();
        let valid_tools: HashSet<&str> = entries
            .iter()
            .filter(|e| e.tool.exposure() != ToolExposure::Hidden)
            .map(|e| e.tool.name())
            .collect();
        let entry_by_name: HashMap<&str, &ToolEntry> = entries
            .iter()
            .map(|entry| (entry.tool.name(), entry))
            .collect();

        {
            let mut shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            let mut next_active_groups: HashSet<String> = HashSet::new();
            for group in &all_groups {
                if prev_known_groups.contains(&group.name) {
                    if prev_active_groups.contains(&group.name) {
                        next_active_groups.insert(group.name.clone());
                    }
                } else if group.default_active || shared.active_groups.contains(&group.name) {
                    next_active_groups.insert(group.name.clone());
                }
            }
            shared.active_groups = next_active_groups;

            for name in &prev_extra_active {
                if valid_tools.contains(name.as_str()) {
                    shared.extra_active.insert(name.clone());
                }
            }

            let existing_order = std::mem::take(&mut shared.activation_order);
            for name in &prev_activation_order {
                if let Some(entry) = entry_by_name.get(name.as_str())
                    && Self::entry_active(&all_groups, entry, &shared, self.overlay.as_deref())
                {
                    shared.record_activated(name);
                }
            }
            for name in &existing_order {
                if let Some(entry) = entry_by_name.get(name.as_str())
                    && Self::entry_active(&all_groups, entry, &shared, self.overlay.as_deref())
                {
                    shared.record_activated(name);
                }
            }
            for entry in &entries {
                if Self::entry_active(&all_groups, entry, &shared, self.overlay.as_deref()) {
                    shared.record_activated(entry.tool.name());
                }
            }
        }

        let new_active = active_fingerprints(self);
        let target_gen = if prev_active.is_empty() {
            prev_gen.max(1)
        } else {
            let prefix_preserved = new_active.len() >= prev_active.len()
                && new_active[..prev_active.len()] == prev_active[..];
            if prefix_preserved {
                prev_gen
            } else {
                prev_gen.saturating_add(1)
            }
        };
        let revoked_active_tool = !disallowed_dyn_tools.is_empty()
            && prev_active
                .iter()
                .any(|(name, _, _, _)| disallowed_dyn_tools.contains(name));
        let target_rev_gen = if revoked_active_tool {
            prev_rev_gen.saturating_add(1)
        } else {
            prev_rev_gen
        };
        let stored_gen = target_gen
            .saturating_sub(self.local_generation_bumps)
            .max(1);
        let dynamic = self.dynamic.read().unwrap_or_else(|e| e.into_inner());
        dynamic
            .catalog_generation
            .fetch_max(stored_gen, Ordering::AcqRel);
        if target_rev_gen > 0 {
            dynamic
                .revocation_generation
                .fetch_max(target_rev_gen, Ordering::AcqRel);
        }
    }
}
