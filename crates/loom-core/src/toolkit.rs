use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::error::LoomError;
use crate::tool::{Tool, ToolDefinition, ToolOrigin};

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

#[derive(Debug, Clone, PartialEq)]
pub struct SearchOutcome {
    pub matched_groups: Vec<String>,
    pub newly_active_tools: Vec<String>,
}

#[derive(Debug, Clone)]
struct GroupEntry {
    group: ToolGroup,
    /// (name, description) for declared tools that exist in the toolkit.
    /// Missing tool names are kept in `group.tools` but never exposed.
    tools: Vec<(String, String)>,
}

/// Shared activation state. Holds only names/groups, never tool or Toolkit
/// handles, so tool search implementations can hold a `Toolkit` without
/// forming an `Arc` cycle.
struct GroupRuntime {
    entries: Vec<GroupEntry>,
    grouped_tools: HashSet<String>,
    /// Shared with toolkits derived through [`Toolkit::with_tool`] so tool
    /// search activation stays visible across both views.
    active: Arc<Mutex<HashSet<String>>>,
}

impl GroupRuntime {
    fn tool_active_with(&self, active: &HashSet<String>, name: &str) -> bool {
        if !self.grouped_tools.contains(name) {
            return true;
        }
        self.entries.iter().any(|entry| {
            active.contains(&entry.group.name) && entry.group.tools.iter().any(|tool| tool == name)
        })
    }

    fn search_and_activate(&self, query: &str) -> SearchOutcome {
        let needle = query.trim().to_lowercase();
        if needle.is_empty() {
            return SearchOutcome {
                matched_groups: Vec::new(),
                newly_active_tools: Vec::new(),
            };
        }
        let matched: Vec<usize> = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| {
                entry.group.name.to_lowercase().contains(&needle)
                    || entry.group.description.to_lowercase().contains(&needle)
                    || entry.tools.iter().any(|(name, description)| {
                        name.to_lowercase().contains(&needle)
                            || description.to_lowercase().contains(&needle)
                    })
            })
            .map(|(index, _)| index)
            .collect();
        let matched_groups: Vec<String> = matched
            .iter()
            .map(|&index| self.entries[index].group.name.clone())
            .collect();

        let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        let mut newly_active_tools = Vec::new();
        let mut seen = HashSet::new();
        for &index in &matched {
            for (name, _) in &self.entries[index].tools {
                if !seen.insert(name.clone()) {
                    continue;
                }
                if !self.tool_active_with(&active, name) {
                    newly_active_tools.push(name.clone());
                }
            }
        }
        for &index in &matched {
            active.insert(self.entries[index].group.name.clone());
        }
        SearchOutcome {
            matched_groups,
            newly_active_tools,
        }
    }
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

/// Tool registry with on-demand tool groups. Ungrouped tools are always active;
/// grouped tools are visible only while at least one of their groups is active.
#[derive(Clone)]
pub struct Toolkit {
    entries: Vec<ToolEntry>,
    groups: Vec<ToolGroup>,
    runtime: Arc<GroupRuntime>,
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
        let (runtime_entries, grouped_tools) = runtime_parts(&entries, &groups);
        let mut active = HashSet::new();
        for group in &groups {
            if group.default_active {
                active.insert(group.name.clone());
            }
        }
        let runtime = Arc::new(GroupRuntime {
            entries: runtime_entries,
            grouped_tools,
            active: Arc::new(Mutex::new(active)),
        });
        Self {
            entries,
            groups,
            runtime,
        }
    }

    /// Derive a toolkit with new entries while sharing activation state.
    fn derived(&self, entries: Vec<ToolEntry>) -> Toolkit {
        let (runtime_entries, grouped_tools) = runtime_parts(&entries, &self.groups);
        let runtime = Arc::new(GroupRuntime {
            entries: runtime_entries,
            grouped_tools,
            active: self.runtime.active.clone(),
        });
        Self {
            entries,
            groups: self.groups.clone(),
            runtime,
        }
    }

    pub fn groups(&self) -> &[ToolGroup] {
        &self.groups
    }

    /// Returns a derived toolkit with an extra ungrouped tool appended. The
    /// derived runtime resolves group metadata from the combined tool list and
    /// shares activation state with this toolkit, so dynamically activated
    /// groups stay visible across both views.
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
    /// the same name, or appended when the name is unused. Activation state is
    /// shared with this toolkit just like [`Toolkit::with_tool`].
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

    pub fn active_tools_with_origins(&self) -> Vec<(Arc<dyn Tool>, ToolOrigin)> {
        let active = self
            .runtime
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.entries
            .iter()
            .filter(|entry| self.runtime.tool_active_with(&active, entry.tool.name()))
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

    pub fn is_tool_active(&self, name: &str) -> bool {
        if !self.entries.iter().any(|entry| entry.tool.name() == name) {
            return false;
        }
        let active = self
            .runtime
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.runtime.tool_active_with(&active, name)
    }

    pub fn active_groups(&self) -> Vec<String> {
        let active = self
            .runtime
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.groups
            .iter()
            .filter(|group| active.contains(&group.name))
            .map(|group| group.name.clone())
            .collect()
    }

    pub fn activate_group(&self, name: &str) -> Result<bool, LoomError> {
        if !self.groups.iter().any(|group| group.name == name) {
            return Err(LoomError::config(format!("unknown tool group: {name}")));
        }
        let mut active = self
            .runtime
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Ok(active.insert(name.to_string()))
    }

    pub fn deactivate_group(&self, name: &str) -> Result<bool, LoomError> {
        if !self.groups.iter().any(|group| group.name == name) {
            return Err(LoomError::config(format!("unknown tool group: {name}")));
        }
        let mut active = self
            .runtime
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Ok(active.remove(name))
    }

    pub fn groups_metadata(&self) -> String {
        metadata_lines(&self.groups)
    }

    pub fn search_and_activate(&self, query: &str) -> SearchOutcome {
        self.runtime.search_and_activate(query)
    }
}

fn runtime_parts(tools: &[ToolEntry], groups: &[ToolGroup]) -> (Vec<GroupEntry>, HashSet<String>) {
    let descriptions: Vec<(String, String)> = tools
        .iter()
        .map(|entry| {
            (
                entry.tool.name().to_string(),
                entry.tool.description().to_string(),
            )
        })
        .collect();
    let entries: Vec<GroupEntry> = groups
        .iter()
        .map(|group| {
            let mut seen = HashSet::new();
            let group_tools = group
                .tools
                .iter()
                .filter_map(|name| {
                    if !seen.insert(name.as_str()) {
                        return None;
                    }
                    descriptions
                        .iter()
                        .find(|(tool_name, _)| tool_name == name)
                        .map(|(_, description)| (name.clone(), description.clone()))
                })
                .collect();
            GroupEntry {
                group: group.clone(),
                tools: group_tools,
            }
        })
        .collect();
    let grouped_tools: HashSet<String> = groups
        .iter()
        .flat_map(|group| group.tools.iter().cloned())
        .collect();
    (entries, grouped_tools)
}
