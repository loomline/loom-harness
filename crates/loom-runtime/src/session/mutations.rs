//! Runtime session mutations that update host-facing state and rebuild the
//! agent with rollback when a rebuild hook rejects the candidate.

#[cfg(feature = "mcp")]
use std::collections::HashMap;
#[cfg(feature = "mcp")]
use std::path::PathBuf;
#[cfg(any(feature = "mcp", feature = "extensions"))]
use std::sync::Arc;

#[cfg(feature = "mcp")]
use loom_core::Tool;
#[cfg(feature = "mcp")]
use loom_core::ToolOrigin;
use loom_core::{ErrorKind, LoomError, SystemPrompt, Toolkit};
#[cfg(feature = "extensions")]
use loom_ext::abi::{LifecycleEvent, SessionMutation, SessionStartReason};
use loom_policy::PermissionRule;
use loom_session::{
    BranchId, DEFAULT_BRANCH_ID, DurabilityLevel, EntryKind, SessionStore, record_prompt_snapshot,
};

use crate::catalog::ResolvedModel;
#[cfg(feature = "mcp")]
use crate::mcp::{McpConfig, McpManager};

use super::RuntimeSession;
use super::build::tool_names_from_definitions;

fn normalize_permission_rule(mut rule: PermissionRule) -> Result<PermissionRule, LoomError> {
    let tool = rule.tool.trim();
    if tool.is_empty() {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "permission rule tool must not be empty",
        ));
    }
    rule.tool = tool.to_string();
    Ok(rule)
}

#[cfg(feature = "mcp")]
fn session_mcp_tool_signature(
    tools: &[Arc<dyn Tool>],
    origins: &HashMap<String, ToolOrigin>,
) -> Vec<(String, String, String)> {
    tools
        .iter()
        .filter(|tool| matches!(origins.get(tool.name()), Some(ToolOrigin::Mcp(_))))
        .map(|tool| {
            (
                tool.name().to_string(),
                tool.description().to_string(),
                tool.parameters().to_string(),
            )
        })
        .collect()
}

#[cfg(feature = "mcp")]
fn session_mcp_group_signature(toolkit: &Toolkit) -> Vec<(String, String, Vec<String>, bool)> {
    toolkit
        .groups()
        .iter()
        .filter(|group| group.name.starts_with("mcp:"))
        .map(|group| {
            (
                group.name.clone(),
                group.description.clone(),
                group.tools.clone(),
                group.default_active,
            )
        })
        .collect()
}

#[cfg(feature = "mcp")]
fn mcp_tool_signature(manager: &McpManager) -> Vec<(String, String, String)> {
    manager
        .tools()
        .iter()
        .map(|tool| {
            (
                tool.name().to_string(),
                tool.description().to_string(),
                tool.parameters().to_string(),
            )
        })
        .collect()
}

#[cfg(feature = "mcp")]
fn mcp_group_signature(manager: &McpManager) -> Vec<(String, String, Vec<String>, bool)> {
    manager
        .groups()
        .iter()
        .map(|group| {
            (
                group.name.clone(),
                group.description.clone(),
                group.tools.clone(),
                group.default_active,
            )
        })
        .collect()
}

impl RuntimeSession {
    /// Append one permission rule and rebuild only when the rule is new.
    /// Returns whether the rule list changed.
    pub fn add_permission_rule(&mut self, rule: PermissionRule) -> Result<bool, LoomError> {
        self.add_permission_rules([rule]).map(|added| added > 0)
    }

    /// Append permission rules in order, skipping existing and duplicate
    /// entries. All rules are validated before any state changes, and one
    /// rebuild runs when at least one rule was added.
    pub fn add_permission_rules(
        &mut self,
        rules: impl IntoIterator<Item = PermissionRule>,
    ) -> Result<usize, LoomError> {
        let mut candidate = self.permission_rules.clone();
        let mut added = 0usize;
        for rule in rules {
            let rule = normalize_permission_rule(rule)?;
            if candidate.contains(&rule) {
                continue;
            }
            candidate.push(rule);
            added += 1;
        }
        if added == 0 {
            return Ok(0);
        }
        let previous = std::mem::replace(&mut self.permission_rules, candidate);
        if let Err(error) = self.rebuild_agent() {
            self.permission_rules = previous;
            self.refresh_extension_scope();
            return Err(error);
        }
        Ok(added)
    }

    /// Point MCP config loading at an explicit user config path and reload
    /// settings. Returns whether the discovered MCP tool or group set changed
    /// and triggered an agent rebuild.
    #[cfg(feature = "mcp")]
    pub fn set_mcp_user_config_path(&mut self, path: Option<PathBuf>) -> Result<bool, LoomError> {
        let previous_services_config = self.services.mcp_config().cloned();
        if let Some(manager) = self.mcp.as_mut() {
            let previous_path = manager.user_config_path().map(PathBuf::from);
            let previous_tools = session_mcp_tool_signature(&self.tools, &self.tool_origins);
            let previous_groups = session_mcp_group_signature(&self.toolkit);
            let previous_pending = manager.pending_group_names();
            manager.set_user_config_path(path)?;
            let next_config = manager.config().clone();
            let changed = previous_tools != mcp_tool_signature(manager)
                || previous_groups != mcp_group_signature(manager)
                || previous_pending != manager.pending_group_names();
            self.services.set_mcp_config(Some(next_config));
            if changed && let Err(error) = self.rebuild_agent() {
                self.services.set_mcp_config(previous_services_config);
                if let Some(manager) = self.mcp.as_mut()
                    && let Err(rollback) = manager.set_user_config_path(previous_path)
                {
                    tracing::warn!(
                        error = %rollback,
                        "failed to restore MCP user config path after rebuild failure"
                    );
                }
                self.refresh_extension_scope();
                return Err(error);
            }
            return Ok(changed);
        }
        let path_is_some = path.is_some();
        let next_config = match previous_services_config.clone() {
            None => match path {
                None => return Ok(false),
                Some(path) => McpConfig::paths(Some(path), None, self.config.trust_project),
            },
            Some(McpConfig::Settings(_)) => {
                return Err(LoomError::config(
                    "MCP settings are injected; a user config path cannot be set",
                ));
            }
            Some(config) => config.with_user_config_path(path),
        };
        if path_is_some && next_config.has_sources() {
            let manager = McpManager::new_with_options(
                next_config.clone(),
                crate::mcp::McpManagerOptions {
                    oauth_store: self.services.mcp_oauth_store(),
                    workspace_root: (!self.workspace.as_os_str().is_empty())
                        .then(|| self.workspace.clone()),
                    api_key_store: Some(self.services.api_key_store()),
                    connect_policy: self.services.mcp_connect_policy(),
                    ..crate::mcp::McpManagerOptions::default()
                },
            )?;
            self.mcp = Some(manager);
        }
        self.services.set_mcp_config(Some(next_config));
        Ok(false)
    }

    /// Create a fresh persisted session, switch this runtime to it, rebuild
    /// the agent, and write its initial model and prompt entries. Failures
    /// restore the previous session identity, toolkit, and agent state and
    /// delete the uncommitted session.
    pub fn reset_to_new_session(&mut self) -> Result<String, LoomError> {
        let new_session = self.store.create()?;
        let new_id = new_session.id;
        let new_branch_id = if new_session.branch_id.is_empty() {
            loom_session::DEFAULT_BRANCH_ID.to_string()
        } else {
            new_session.branch_id
        };
        let new_lease = match super::recovery::acquire_session_lease(
            self.raw_store.as_ref(),
            &new_id,
            self.services.acquire_writer_lease(),
            false,
        ) {
            Ok(lease) => lease,
            Err(error) => {
                let _ = self.store.delete(&new_id);
                return Err(error);
            }
        };
        #[cfg(feature = "extensions")]
        if let Some(host) = self.composite_host.clone() {
            let scope = self.main_scope();
            let target = new_id.clone();
            if let Err(error) = crate::extensions::spec::block_on_runtime(async move {
                host.check_session_mutation(
                    &SessionMutation::Switch {
                        target_entry_id: target,
                    },
                    &scope,
                )
                .await
            }) {
                if let Some(lease) = new_lease {
                    let _ = self.raw_store.release_writer(&lease);
                }
                let _ = self.store.delete(&new_id);
                return Err(error);
            }
        }
        let old_id = self.session_id.clone();
        let old_branch_id = self.branch_id.clone();
        let old_lease = self
            .writer_lease
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let old_groups = self.activated_groups.clone();
        let old_tools = self.activated_tools.clone();
        let old_toolkit = self.toolkit.clone();
        if let Some(hook) = &self.hook_config.session_switch_hook {
            hook.before_switch(&old_id, &new_id);
        }
        self.session_id = new_id.clone();
        self.branch_id = new_branch_id;
        *self.writer_lease.lock().unwrap_or_else(|e| e.into_inner()) = new_lease.clone();
        *self
            .session_id_shared
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = new_id.clone();
        self.activated_groups.clear();
        self.activated_tools.clear();
        self.toolkit = Toolkit::new(Vec::new(), Vec::new());
        if let Err(error) = self.rebuild_agent() {
            self.branch_id = old_branch_id;
            *self.writer_lease.lock().unwrap_or_else(|e| e.into_inner()) = old_lease;
            if let Some(lease) = new_lease {
                let _ = self.raw_store.release_writer(&lease);
            }
            self.restore_failed_reset(&old_id, old_groups, old_tools, old_toolkit);
            let _ = self.store.delete(&new_id);
            return Err(error);
        }
        let definitions = self.toolkit.active_definitions();
        if let Err(error) = append_initial_entries(
            self.store.as_ref(),
            &new_id,
            &self.branch_id,
            &self.resolved,
            &self.system_prompt,
            &tool_names_from_definitions(&definitions),
        ) {
            self.branch_id = old_branch_id;
            *self.writer_lease.lock().unwrap_or_else(|e| e.into_inner()) = old_lease;
            if let Some(lease) = new_lease {
                let _ = self.raw_store.release_writer(&lease);
            }
            self.restore_failed_reset(&old_id, old_groups, old_tools, old_toolkit);
            let _ = self.store.delete(&new_id);
            let _ = self.rebuild_agent();
            self.refresh_extension_scope();
            return Err(error);
        }
        if let Some(lease) = old_lease {
            let _ = self.raw_store.release_writer(&lease);
        }
        self.skill_load_cache.clear();
        self.error_evidence.clear();
        self.clear_loop_guard();
        self.compaction_thrash
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reset_all();
        self.steer_router.reset();
        let _ = self.model_switch_slot.take();
        self.settled_wake_continuations = 0;
        self.request_projector.reset_for_session_switch();
        self.set_last_trigger("user");
        #[cfg(feature = "extensions")]
        {
            if let Some(controller) = &self.extension_controller {
                let controller_owned = Arc::clone(controller);
                let old_id_owned = old_id.clone();
                crate::extensions::spec::block_on_runtime(async move {
                    controller_owned.clear_session(&old_id_owned).await;
                });
                controller.ui.reset_descriptors_for_session(&new_id);
                controller.admitter.set_local_user_pending(false);
            }
            if let Some(host) = &self.composite_host {
                let host = Arc::clone(host);
                let scope = self.main_scope();
                let target_id = new_id.clone();
                let _ = crate::extensions::spec::block_on_runtime(async move {
                    host.dispatch_lifecycle(
                        LifecycleEvent::SessionStart {
                            reason: SessionStartReason::Switch,
                            session_id: Some(target_id),
                        },
                        scope,
                    )
                    .await
                });
            }
        }
        self.sync_extension_runtime_context();
        self.refresh_extension_scope();
        Ok(new_id)
    }

    /// Update `self.branch_id` from a loaded session snapshot's active branch.
    pub(crate) fn update_branch_from_snapshot(&mut self, branch_id: &str) -> BranchId {
        let normalized = if branch_id.trim().is_empty() {
            DEFAULT_BRANCH_ID.to_string()
        } else {
            branch_id.to_string()
        };
        self.branch_id = normalized.clone();
        normalized
    }

    /// Synchronize `self.branch_id` with the canonical store's active branch.
    pub(crate) fn sync_branch_from_store(&mut self) -> Result<BranchId, LoomError> {
        let loaded = self.load_session()?;
        Ok(self.update_branch_from_snapshot(&loaded.branch_id))
    }

    /// Read the canonical active branch from the store (falling back to
    /// `self.branch_id` only if the store cannot be loaded).
    pub(crate) fn live_branch_id(&self) -> BranchId {
        match self.load_session() {
            Ok(loaded) if !loaded.branch_id.trim().is_empty() => loaded.branch_id,
            _ => self.branch_id.clone(),
        }
    }

    fn restore_failed_reset(
        &mut self,
        old_id: &str,
        old_groups: Vec<String>,
        old_tools: Vec<String>,
        old_toolkit: Toolkit,
    ) {
        self.session_id = old_id.to_string();
        *self
            .session_id_shared
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = old_id.to_string();
        if let Some(hook) = &self.hook_config.session_switch_hook {
            hook.on_rollback(old_id);
        }
        self.activated_groups = old_groups;
        self.activated_tools = old_tools;
        self.toolkit = old_toolkit;
        self.refresh_extension_scope();
    }
}

pub(crate) fn append_initial_entries(
    store: &dyn SessionStore,
    session_id: &str,
    branch_id: &str,
    resolved: &ResolvedModel,
    system_prompt: &SystemPrompt,
    tools: &[String],
) -> Result<(), LoomError> {
    let prompt = system_prompt.render();
    let entries = vec![
        EntryKind::ModelChange {
            model: resolved.model.clone(),
            provider: Some(resolved.provider.clone()),
        },
        EntryKind::PromptSnapshot {
            prompt,
            sections: system_prompt.sections.clone(),
            tools: tools.to_vec(),
            changed_sections: None,
            tools_changed: false,
        },
    ];
    if store.supports_writer_leases() {
        let target_branch = if branch_id.trim().is_empty() {
            DEFAULT_BRANCH_ID
        } else {
            branch_id
        };
        store.commit_batch(
            session_id,
            None,
            target_branch,
            entries,
            None,
            None,
            DurabilityLevel::Process,
        )?;
        return Ok(());
    }
    store.append(session_id, entries[0].clone())?;
    record_prompt_snapshot(
        store,
        session_id,
        &system_prompt.render(),
        &system_prompt.sections,
        tools,
    )?;
    Ok(())
}
