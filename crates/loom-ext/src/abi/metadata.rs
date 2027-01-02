//! Non-executable static metadata projection for [`ExtensionContributionSet`].
//!
//! Ensures metadata-only callers cannot retain or invoke executable tools,
//! hooks, middlewares, commands, providers, RPC handlers, or session mutation
//! handlers without first acquiring a live lease-guarded scope.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::abi::contribution::{
    ExtensionContributionSet, McpServerContribution, PromptSectionContribution,
    ResourceContribution, RichCommandSpec, ToolGroupContribution,
};
use crate::abi::origin::ExtensionOrigin;

/// Static metadata for a contributed model provider (without executable handle).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderMetadata {
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub catalog_models: Vec<Value>,
}

/// Static metadata for a contributed tool (without executable `Arc<dyn Tool>`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolMetadata {
    pub name: String,
    pub origin: ExtensionOrigin,
    pub description: String,
}

/// Static metadata for a namespaced extension RPC method (without executable handler).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcMethodMetadata {
    pub extension_id: String,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required_capability: Option<String>,
}

impl RpcMethodMetadata {
    pub fn qualified_name(&self) -> String {
        format!("ext/{}/{}", self.extension_id, self.method)
    }
}

/// Per-extension static summary stored in [`ExtensionMetadataView`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionEntryMetadata {
    pub extension_id: String,
    pub origin: ExtensionOrigin,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_names: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub command_names: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rpc_method_names: Vec<String>,
    #[serde(default)]
    pub has_compaction_handler: bool,
}

/// Non-executable projection of an active or staged [`ExtensionContributionSet`].
///
/// Guarantees at compile time that metadata-only callers cannot retain or
/// execute tools, hooks, middlewares, commands, providers, RPC handlers, or
/// session mutation handlers without acquiring a guarded live scope.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ExtensionMetadataView {
    pub entries: Vec<ExtensionEntryMetadata>,
    pub extension_ids: Vec<String>,
    pub providers: Vec<ProviderMetadata>,
    pub mcp_servers: Vec<(String, ExtensionOrigin, McpServerContribution)>,
    pub tool_groups: Vec<ToolGroupContribution>,
    pub prompt_sections: Vec<PromptSectionContribution>,
    pub subagents: Vec<Value>,
    pub resources: Vec<ResourceContribution>,
    pub custom_slots: BTreeMap<String, Vec<Value>>,
    pub tools: Vec<ToolMetadata>,
    pub tool_names: BTreeSet<String>,
    pub commands: Vec<RichCommandSpec>,
    pub command_names: Vec<String>,
    pub rpc_methods: Vec<RpcMethodMetadata>,
    pub rpc_method_names: Vec<String>,
    pub has_compaction_handler: bool,
}

impl ExtensionMetadataView {
    pub fn from_contributions(set: &ExtensionContributionSet) -> Self {
        let mut entries = Vec::with_capacity(set.entries.len());
        let mut extension_ids = Vec::with_capacity(set.entries.len());
        let mut providers = Vec::new();
        let mut mcp_servers = Vec::new();
        let mut tool_groups = Vec::new();
        let mut prompt_sections = Vec::new();
        let mut subagents = Vec::new();
        let mut resources = Vec::new();
        let mut custom_slots: BTreeMap<String, Vec<Value>> = BTreeMap::new();
        let mut tools = Vec::new();
        let mut tool_names = BTreeSet::new();
        let mut commands = Vec::new();
        let mut command_names = Vec::new();
        let mut rpc_methods = Vec::new();
        let mut rpc_method_names = Vec::new();
        let mut has_compaction_handler = false;

        for entry in &set.entries {
            extension_ids.push(entry.extension_id.clone());

            let mut entry_tool_names = Vec::with_capacity(entry.tools.len());
            for tool in &entry.tools {
                let name = tool.tool.name().to_string();
                tool_names.insert(name.clone());
                entry_tool_names.push(name.clone());
                tools.push(ToolMetadata {
                    name,
                    origin: tool.origin.clone(),
                    description: tool.tool.description().to_string(),
                });
            }

            let mut entry_command_names = Vec::with_capacity(entry.commands.len());
            for command in &entry.commands {
                let mut spec = command.spec();
                spec.has_completions = spec.has_completions || command.supports_completion();
                entry_command_names.push(spec.name.clone());
                command_names.push(spec.name.clone());
                commands.push(spec);
            }

            let mut entry_rpc_names = Vec::with_capacity(entry.rpc_methods.len());
            for rpc in &entry.rpc_methods {
                let qualified = rpc.qualified_name();
                entry_rpc_names.push(qualified.clone());
                rpc_method_names.push(qualified);
                rpc_methods.push(RpcMethodMetadata {
                    extension_id: rpc.extension_id.clone(),
                    method: rpc.method.clone(),
                    required_capability: rpc.required_capability.clone(),
                });
            }

            for provider in &entry.providers {
                providers.push(ProviderMetadata {
                    name: provider.name.clone(),
                    catalog_models: provider.catalog_models.clone(),
                });
            }

            for server in &entry.mcp_servers {
                mcp_servers.push((
                    entry.extension_id.clone(),
                    entry.origin.clone(),
                    server.clone(),
                ));
            }

            tool_groups.extend(entry.tool_groups.iter().cloned());
            prompt_sections.extend(entry.prompt_sections.iter().cloned());
            subagents.extend(entry.subagents.iter().cloned());
            resources.extend(entry.resources.iter().cloned());

            for (slot, values) in &entry.custom_slots {
                custom_slots
                    .entry(slot.clone())
                    .or_default()
                    .extend(values.iter().cloned());
            }

            let entry_has_compaction = entry.compaction_handler.is_some();
            has_compaction_handler |= entry_has_compaction;

            entries.push(ExtensionEntryMetadata {
                extension_id: entry.extension_id.clone(),
                origin: entry.origin.clone(),
                tool_names: entry_tool_names,
                command_names: entry_command_names,
                rpc_method_names: entry_rpc_names,
                has_compaction_handler: entry_has_compaction,
            });
        }

        Self {
            entries,
            extension_ids,
            providers,
            mcp_servers,
            tool_groups,
            prompt_sections,
            subagents,
            resources,
            custom_slots,
            tools,
            tool_names,
            commands,
            command_names,
            rpc_methods,
            rpc_method_names,
            has_compaction_handler,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn has_extension(&self, extension_id: &str) -> bool {
        self.entries
            .iter()
            .any(|entry| entry.extension_id == extension_id)
    }

    pub fn has_provider(&self, name: &str) -> bool {
        self.providers.iter().any(|provider| provider.name == name)
    }

    pub fn find_rpc_method(&self, qualified_name: &str) -> Option<&RpcMethodMetadata> {
        self.rpc_methods
            .iter()
            .find(|entry| entry.qualified_name() == qualified_name)
    }

    pub fn mcp_servers(
        &self,
    ) -> impl Iterator<Item = (&str, &ExtensionOrigin, &McpServerContribution)> {
        self.mcp_servers
            .iter()
            .map(|(ext_id, origin, server)| (ext_id.as_str(), origin, server))
    }

    pub fn custom_slot(&self, slot: &str) -> Vec<&Value> {
        self.custom_slots
            .get(slot)
            .map(|values| values.iter().collect())
            .unwrap_or_default()
    }
}
