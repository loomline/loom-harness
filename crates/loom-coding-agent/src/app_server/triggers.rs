//! Lock-free `@` trigger completion provider over [`SubagentHostRegistry`].
//!
//! Exposes live non-`Killed` children (disambiguating duplicate names by spawn
//! order with `#1`, `#2`, ...) and enabled runnable main-agent profile
//! definitions without acquiring `backend.lock()`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use loom_app_server::TriggerProvider;
use loom_protocol::triggers::{TriggerGroup, TriggerItem, TriggerKind};
use loom_subagent::ChildState;

use super::registry::{SubagentHostRegistry, persisted_child_ids_in_spawn_order};

const AT_PREFIX: &str = "@";

/// Returns a lock-free [`TriggerProvider`] reading directly from `registry`.
pub fn lock_free_trigger_provider(registry: SubagentHostRegistry) -> TriggerProvider {
    Arc::new(move |session_id, prefix, query| {
        trigger_groups_for_session(&registry, session_id, prefix, query)
    })
}

fn matches_query(query: Option<&str>, fields: &[&str]) -> bool {
    let Some(q) = query.map(str::trim).filter(|q| !q.is_empty()) else {
        return true;
    };
    let needle = q.to_ascii_lowercase();
    fields
        .iter()
        .any(|field| field.to_ascii_lowercase().contains(&needle))
}

/// Builds `@` trigger groups for `session_id` without acquiring any backend lock.
pub fn trigger_groups_for_session(
    registry: &SubagentHostRegistry,
    session_id: &str,
    prefix: Option<&str>,
    query: Option<&str>,
) -> Vec<TriggerGroup> {
    if let Some(p) = prefix
        && p != AT_PREFIX
    {
        return Vec::new();
    }
    let Some((owner_session_id, host)) = registry.host_for_session_or_parent(session_id) else {
        return Vec::new();
    };
    let target_parent = if owner_session_id == session_id {
        session_id
    } else {
        &owner_session_id
    };

    let mut groups = Vec::new();

    // 1. Live non-Killed children ordered by spawn sequence.
    let live_map: HashMap<String, loom_subagent::ChildSummary> = host
        .runtime()
        .list_children(Some(target_parent))
        .into_iter()
        .map(|summary| (summary.child_session_id.clone(), summary))
        .collect();
    let mut ordered_children: Vec<(String, String, Option<String>, Option<String>)> = Vec::new();
    let mut seen = HashSet::new();
    if let Some(store) = registry.store() {
        for (child_id, persisted_name, persisted_def) in
            persisted_child_ids_in_spawn_order(store.as_ref(), target_parent)
        {
            let Some(summary) = live_map.get(&child_id) else {
                continue;
            };
            if summary.state == ChildState::Killed {
                continue;
            }
            if seen.insert(child_id.clone()) {
                let base = summary
                    .name
                    .clone()
                    .or(persisted_name)
                    .or_else(|| summary.definition.clone())
                    .or(persisted_def)
                    .unwrap_or_else(|| child_id.clone());
                let def_name = summary.definition.clone();
                let color = def_name
                    .as_deref()
                    .and_then(|name| host.resolve_loaded_definition(name))
                    .and_then(|loaded| loaded.definition.color);
                ordered_children.push((child_id, base, def_name, color));
            }
        }
    }
    for (child_id, summary) in &live_map {
        if summary.state == ChildState::Killed || !seen.insert(child_id.clone()) {
            continue;
        }
        let base = summary
            .name
            .clone()
            .or_else(|| summary.definition.clone())
            .unwrap_or_else(|| child_id.clone());
        let def_name = summary.definition.clone();
        let color = def_name
            .as_deref()
            .and_then(|name| host.resolve_loaded_definition(name))
            .and_then(|loaded| loaded.definition.color);
        ordered_children.push((child_id.clone(), base, def_name, color));
    }

    let mut counts: HashMap<String, usize> = HashMap::new();
    for (_, base, _, _) in &ordered_children {
        *counts.entry(base.clone()).or_insert(0) += 1;
    }
    let mut indices: HashMap<String, usize> = HashMap::new();
    let mut subsession_items = Vec::new();
    for (child_id, base, def_name, color) in ordered_children {
        let total = counts.get(&base).copied().unwrap_or(1);
        let idx = {
            let entry = indices.entry(base.clone()).or_insert(0);
            *entry += 1;
            *entry
        };
        let (label, disambiguator, insert_text) = if total > 1 {
            let tag = format!("#{idx}");
            (
                format!("{base}{tag}"),
                Some(tag.clone()),
                format!("@{base}{tag} "),
            )
        } else {
            (base.clone(), None, format!("@{base} "))
        };
        let description = def_name.unwrap_or_default();
        if matches_query(query, &[&child_id, &label, &description]) {
            subsession_items.push(TriggerItem {
                id: child_id,
                label,
                insert_text,
                description,
                kind: TriggerKind::Subsession,
                group: Some("subsessions".to_string()),
                color,
                disambiguator,
            });
        }
    }
    if !subsession_items.is_empty() {
        groups.push(TriggerGroup {
            prefix: AT_PREFIX.to_string(),
            kind: TriggerKind::Subsession,
            title: "Subsessions".to_string(),
            items: subsession_items,
        });
    }

    // 2. Enabled runnable main-agent profile definitions.
    let mut profile_items = Vec::new();
    for loaded in host.registry().iter_loaded() {
        if !loaded.is_runnable_main_agent() {
            continue;
        }
        let def = &loaded.definition;
        if matches_query(query, &[&def.name, &def.description]) {
            profile_items.push(TriggerItem {
                id: def.name.clone(),
                label: def.name.clone(),
                insert_text: format!("@{} ", def.name),
                description: def.description.clone(),
                kind: TriggerKind::Profile,
                group: Some("agents".to_string()),
                color: def.color.clone(),
                disambiguator: None,
            });
        }
    }
    if !profile_items.is_empty() {
        groups.push(TriggerGroup {
            prefix: AT_PREFIX.to_string(),
            kind: TriggerKind::Profile,
            title: "Agents".to_string(),
            items: profile_items,
        });
    }

    groups
}
