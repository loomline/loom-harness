//! Atomic two-phase extension reload orchestration for `RuntimeSession`.
//!
//! Prepares candidate extension generations via
//! [`loom_ext_host::CompositeExtensionHost::prepare_reload_with_validator`],
//! merges candidate resources with per-extension capability grants and project
//! trust gating, validates candidate catalog/model/provider/rebuild hooks
//! against the staged generation, and only then commits both the extension host
//! and session state. Any failure aborts the staged generation and leaves the
//! live host, capabilities, UI descriptors, resources, and subagents untouched.

#[cfg(feature = "extensions")]
use std::collections::BTreeMap;
#[cfg(feature = "extensions")]
use std::path::PathBuf;
#[cfg(feature = "extensions")]
use std::sync::Arc;

use loom_core::LoomError;
#[cfg(feature = "extensions")]
use loom_core::ModelProvider;
#[cfg(feature = "extensions")]
use loom_ext::abi::{ExtensionContributionSet, HostCapabilities, SessionStartReason};
#[cfg(feature = "extensions")]
use loom_ext_host::{GrantedCapabilities, PreparedReload};
#[cfg(feature = "extensions")]
use loom_providers::ModelCatalog;
#[cfg(feature = "extensions")]
use loom_resources::{ResourceLoadRequest, ResourceSet};
#[cfg(feature = "extensions")]
use loom_subagent::SubagentDefinition;

#[cfg(feature = "extensions")]
use crate::catalog::ResolvedModel;
#[cfg(feature = "extensions")]
use crate::extensions::{
    ExtensionSourceContext,
    spec::{StaticExtensionSource, block_on_runtime},
};

use super::RuntimeSession;
#[cfg(feature = "extensions")]
use super::build::{
    AgentRebuildOverrides, PreparedAgentRebuild, select_provider_with_contributions,
};
#[cfg(all(feature = "extensions", feature = "packages"))]
use super::extensions_load::{
    PackageLayerDiscovery, discover_package_layer_for, extra_package_dirs,
};
#[cfg(feature = "extensions")]
use super::extensions_load::{
    ResourceMergeInputs, append_policy_diagnostics, host_capabilities, model_catalog_json,
    try_merge_session_resources,
};

#[cfg(feature = "extensions")]
#[allow(dead_code)]
pub(crate) struct SessionReloadInputs {
    base: ResourceSet,
    package_dirs: Vec<PathBuf>,
    satisfied_dependencies: Vec<String>,
    package_resources: ResourceSet,
    package_subagents: Vec<SubagentDefinition>,
    capabilities: HostCapabilities,
}

#[cfg(feature = "extensions")]
struct PreparedSessionCommit {
    candidate_catalog: ModelCatalog,
    candidate_resolved: ResolvedModel,
    candidate_provider: Option<Arc<dyn ModelProvider>>,
    next_subagents: Vec<SubagentDefinition>,
    prepared_agent: PreparedAgentRebuild,
    resources_changed: bool,
    #[cfg(feature = "mcp")]
    mcp_changed: bool,
    #[cfg(feature = "mcp")]
    prepared_mcp_manager: Option<crate::mcp::McpManager>,
    #[cfg(feature = "mcp")]
    extension_mcp_servers: BTreeMap<String, loom_mcp::McpServerConfig>,
    #[cfg(feature = "mcp")]
    extension_mcp_diagnostics: Vec<String>,
}

impl RuntimeSession {
    #[cfg(feature = "mcp")]
    pub(crate) fn build_initial_mcp(
        services: &crate::services::SessionServices,
        workspace: &std::path::Path,
        config: &crate::config::RuntimeConfig,
        #[cfg(feature = "extensions")] composite_host: Option<
            &Arc<loom_ext_host::CompositeExtensionHost>,
        >,
        #[cfg(feature = "extensions")] scope: &loom_ext::abi::AbiExecutionScope,
        #[cfg(feature = "extensions")] extension_spec: Option<
            &crate::extensions::ExtensionHostSpec,
        >,
        extension_errors: &mut Vec<String>,
    ) -> Result<Option<crate::mcp::McpManager>, LoomError> {
        #[cfg(feature = "extensions")]
        let extension_mcp_servers = {
            let disable = extension_spec.is_some_and(|spec| spec.disable_extension_mcp_servers);
            match composite_host {
                Some(host) => {
                    let scoped = host.scoped_contributions_guarded(scope.clone());
                    let collected = crate::mcp::extensions::collect_extension_mcp_servers(
                        scoped.contributions(),
                        Some(&host.effective_grants()),
                        config.trust_project,
                        disable,
                    )?;
                    extension_errors.extend(collected.diagnostics);
                    collected.servers
                }
                None => BTreeMap::new(),
            }
        };
        #[cfg(not(feature = "extensions"))]
        let _ = extension_errors;

        let base_config = services
            .mcp_config()
            .filter(|cfg| cfg.has_sources())
            .cloned();
        #[cfg(feature = "extensions")]
        let has_ext_servers = !extension_mcp_servers.is_empty();
        #[cfg(not(feature = "extensions"))]
        let has_ext_servers = false;

        if base_config.is_none() && !has_ext_servers {
            return Ok(None);
        }
        let effective_config = base_config.unwrap_or_else(|| {
            services
                .mcp_config()
                .cloned()
                .unwrap_or_else(|| crate::mcp::McpConfig::paths(None, None, config.trust_project))
        });
        #[cfg_attr(not(feature = "extensions"), allow(unused_mut))]
        let mut manager = crate::mcp::McpManager::new_with_options(
            effective_config,
            crate::mcp::McpManagerOptions {
                oauth_store: services.mcp_oauth_store(),
                workspace_root: (!workspace.as_os_str().is_empty())
                    .then(|| workspace.to_path_buf()),
                api_key_store: Some(services.api_key_store()),
                connect_policy: services.mcp_connect_policy(),
                ..crate::mcp::McpManagerOptions::default()
            },
        )?;
        #[cfg(feature = "extensions")]
        if has_ext_servers {
            let _ = manager.set_extension_servers(extension_mcp_servers);
        }
        Ok(Some(manager))
    }

    #[cfg(all(feature = "mcp", feature = "extensions"))]
    fn prepare_extension_mcp_manager(
        &self,
        servers: &BTreeMap<String, loom_mcp::McpServerConfig>,
    ) -> Result<Option<crate::mcp::McpManager>, LoomError> {
        if self.mcp.is_some() || servers.is_empty() {
            return Ok(None);
        }
        let effective_config =
            self.services.mcp_config().cloned().unwrap_or_else(|| {
                crate::mcp::McpConfig::paths(None, None, self.config.trust_project)
            });
        let mut manager = crate::mcp::McpManager::new_with_options(
            effective_config,
            crate::mcp::McpManagerOptions {
                oauth_store: self.services.mcp_oauth_store(),
                workspace_root: (!self.workspace.as_os_str().is_empty())
                    .then(|| self.workspace.clone()),
                api_key_store: Some(self.services.api_key_store()),
                connect_policy: self.services.mcp_connect_policy(),
                ..crate::mcp::McpManagerOptions::default()
            },
        )?;
        let _ = manager.set_extension_servers(servers.clone());
        Ok(Some(manager))
    }

    #[cfg(all(feature = "mcp", feature = "extensions"))]
    fn apply_extension_mcp_servers(
        &mut self,
        servers: BTreeMap<String, loom_mcp::McpServerConfig>,
        prepared_manager: Option<crate::mcp::McpManager>,
    ) {
        if let Some(mcp) = &mut self.mcp {
            let _ = mcp.set_extension_servers(servers);
            if mcp.extension_servers().is_empty() && !mcp.config().has_sources() {
                mcp.shutdown();
                self.mcp = None;
            }
            return;
        }
        if let Some(manager) = prepared_manager {
            self.mcp = Some(manager);
        }
    }

    #[cfg(feature = "extensions")]
    fn session_reload_inputs(
        &self,
        extra_capabilities: &[String],
    ) -> Result<SessionReloadInputs, LoomError> {
        let request = ResourceLoadRequest::new(self.services.layout(), self.config.trust_project)
            .with_filters(&self.hook_config.prompt.resource_filters)
            .with_load_skills(self.hook_config.prompt.skills_config.enabled);
        let base = self.services.load_base_resources_request(&request)?;
        let base_capabilities = self.session_host_capabilities(&base, extra_capabilities);
        #[cfg(feature = "packages")]
        let (
            package_dirs,
            satisfied_dependencies,
            package_resources,
            package_subagents,
            capabilities,
        ) = if self.config.extensions_host_enabled() {
            let layer = discover_package_layer_for(PackageLayerDiscovery {
                layout: self.services.layout(),
                config: &self.config,
                base: &base,
                capabilities: base_capabilities.clone(),
                validator: self.services.package_validator(),
                extra_dirs: extra_package_dirs(&self.hook_config),
                filters: &self.hook_config.prompt.resource_filters,
                skills_enabled: self.hook_config.prompt.skills_config.enabled,
                declarative_resources_only: false,
            });
            let capabilities = if self.hook_config.prompt.skills_config.enabled {
                base_capabilities.with_skills(
                    layer
                        .resources
                        .skills
                        .iter()
                        .map(|skill| skill.name.clone()),
                )
            } else {
                base_capabilities
            };
            (
                layer.dirs,
                layer.resource_only_packages,
                layer.raw_resources,
                layer.subagents,
                capabilities,
            )
        } else {
            (
                Vec::new(),
                Vec::new(),
                ResourceSet::default(),
                Vec::new(),
                base_capabilities,
            )
        };
        #[cfg(not(feature = "packages"))]
        let (
            package_dirs,
            satisfied_dependencies,
            package_resources,
            package_subagents,
            capabilities,
        ) = (
            Vec::new(),
            Vec::new(),
            ResourceSet::default(),
            Vec::new(),
            base_capabilities,
        );
        Ok(SessionReloadInputs {
            base,
            package_dirs,
            satisfied_dependencies,
            package_resources,
            package_subagents,
            capabilities,
        })
    }

    #[cfg(feature = "extensions")]
    pub(crate) fn session_host_capabilities(
        &self,
        resources: &ResourceSet,
        extra_capabilities: &[String],
    ) -> HostCapabilities {
        host_capabilities(
            &self.config,
            resources,
            &self.hook_config,
            self.services.extension_features(),
            self.services.custom_permission_modes(),
            extra_capabilities,
        )
    }

    #[cfg(feature = "extensions")]
    fn try_merge_candidate_resources(
        &self,
        base: ResourceSet,
        package_resources: ResourceSet,
        contributions: Option<&ExtensionContributionSet>,
        extension_grants: Option<&BTreeMap<String, GrantedCapabilities>>,
    ) -> Result<ResourceSet, LoomError> {
        let scope = self.main_scope();
        try_merge_session_resources(ResourceMergeInputs {
            workspace: &self.workspace,
            config: &self.config,
            config_dir: self.services.config_dir(),
            contributions,
            extension_grants,
            scope: &scope,
            base,
            package_resources,
            hooks: &self.hook_config,
        })
    }

    #[cfg(feature = "extensions")]
    fn validate_and_prepare_candidate_reload(
        &self,
        host: &Arc<loom_ext_host::CompositeExtensionHost>,
        prepared: Option<&PreparedReload>,
        inputs: SessionReloadInputs,
        previous_ext_providers: &[String],
        policy: Option<&Arc<dyn super::seams::ExtensionLoadPolicy>>,
    ) -> Result<Option<PreparedSessionCommit>, LoomError> {
        let reloaded = prepared.is_some();
        let scoped_contributions;
        let live_grants;
        let (candidate_contributions, candidate_grants): (
            &ExtensionContributionSet,
            &BTreeMap<String, GrantedCapabilities>,
        ) = match prepared {
            Some(staged) => {
                scoped_contributions = staged.scoped_contributions_guarded(self.main_scope());
                (
                    scoped_contributions.contributions(),
                    staged.effective_grants(),
                )
            }
            None => {
                scoped_contributions = host.scoped_contributions_guarded(self.main_scope());
                live_grants = host.effective_grants();
                (scoped_contributions.contributions(), &live_grants)
            }
        };

        let ext_models =
            crate::catalog::extension_catalog_models_from_contributions(candidate_contributions);
        let candidate_catalog = crate::catalog::try_build_catalog_with_extensions(
            &self.config,
            self.effective_base_model_catalog(),
            &ext_models,
        )?;
        let catalog_changed = candidate_catalog.models() != self.catalog.models();

        let raw_package_subagents = inputs.package_subagents;
        let mut next_subagents = raw_package_subagents.clone();
        next_subagents.extend(loom_subagent::subagent_definitions_from_contributions(
            candidate_contributions,
        ));

        let mut merged = self.try_merge_candidate_resources(
            inputs.base,
            inputs.package_resources,
            Some(candidate_contributions),
            Some(candidate_grants),
        )?;
        append_policy_diagnostics(&mut merged, &self.hook_config);

        let current_snapshot = self.resource_snapshot.current();
        let resources_changed = merged != *current_snapshot.resources;
        let subagents_changed = next_subagents != self.package_subagents;
        #[cfg(feature = "mcp")]
        let (mcp_changed, prepared_mcp_manager, extension_mcp_servers, extension_mcp_diagnostics) = {
            let disable = self
                .extension_spec
                .as_ref()
                .is_some_and(|spec| spec.disable_extension_mcp_servers);
            let collected = crate::mcp::extensions::collect_extension_mcp_servers(
                candidate_contributions,
                Some(candidate_grants),
                self.config.trust_project,
                disable,
            )?;
            let changed = match &self.mcp {
                Some(mcp) => mcp.extension_servers() != &collected.servers,
                None => !collected.servers.is_empty(),
            };
            let prepared_manager = self.prepare_extension_mcp_manager(&collected.servers)?;
            (
                changed,
                prepared_manager,
                collected.servers,
                collected.diagnostics,
            )
        };
        #[cfg(feature = "mcp")]
        let mcp_unchanged = !mcp_changed;
        #[cfg(not(feature = "mcp"))]
        let mcp_unchanged = true;
        if !reloaded
            && !resources_changed
            && !subagents_changed
            && !catalog_changed
            && mcp_unchanged
        {
            return Ok(None);
        }

        let ext_provider_active = candidate_contributions.providers().next().is_some()
            || previous_ext_providers
                .iter()
                .any(|name| name == &self.resolved.provider);
        let reselect_provider = match policy {
            Some(policy) => policy.on_reloaded(Some(candidate_contributions))?,
            None => ext_provider_active,
        };

        let mut candidate_resolved = self.resolved.clone();
        crate::catalog::refresh_resolved_model_info(
            &self.config,
            &candidate_catalog,
            &mut candidate_resolved,
        );
        if let Some(validator) = &self.hook_config.lifecycle.model_config_validator {
            validator.validate(&self.config, &candidate_catalog, &candidate_resolved)?;
        }
        let _ = self
            .config
            .validated_context_budget(&candidate_resolved.info)?;
        let candidate_provider = if reselect_provider && self.provider_override.is_none() {
            Some(select_provider_with_contributions(
                &self.services,
                &self.config,
                &candidate_resolved,
                Some(candidate_contributions),
                &self.hook_config,
            )?)
        } else {
            None
        };

        let candidate_snapshot =
            resources_changed.then(|| self.build_next_resource_snapshot(Arc::new(merged)));
        let prepared_agent = self.prepare_agent_rebuild(AgentRebuildOverrides {
            candidate_snapshot,
            candidate_scoped_contributions: reloaded.then_some(scoped_contributions),
            candidate_effective_grants: reloaded.then_some(candidate_grants),
            candidate_catalog: Some(&candidate_catalog),
            candidate_resolved: Some(&candidate_resolved),
            candidate_provider: candidate_provider.as_ref(),
            candidate_package_subagents: Some(&raw_package_subagents),
            candidate_all_subagents: Some(&next_subagents),
            #[cfg(test)]
            candidate_test_contributions: None,
        })?;

        Ok(Some(PreparedSessionCommit {
            candidate_catalog,
            candidate_resolved,
            candidate_provider,
            next_subagents,
            prepared_agent,
            resources_changed,
            #[cfg(feature = "mcp")]
            mcp_changed,
            #[cfg(feature = "mcp")]
            prepared_mcp_manager,
            #[cfg(feature = "mcp")]
            extension_mcp_servers,
            #[cfg(feature = "mcp")]
            extension_mcp_diagnostics,
        }))
    }

    /// Atomically prepare, validate, and commit an extension reload (with
    /// updated package dirs and host capabilities) and recompute merged
    /// resources when anything changed.
    pub(crate) fn reload_extensions_internal(&mut self) -> Result<bool, LoomError> {
        #[cfg(not(feature = "extensions"))]
        {
            Ok(false)
        }
        #[cfg(feature = "extensions")]
        {
            let Some(host) = self.composite_host.clone() else {
                return Ok(false);
            };
            let policy = self.hook_config.lifecycle.extension_load_policy.clone();
            let fingerprint = policy
                .as_ref()
                .and_then(|policy| policy.source_fingerprint());
            let extra_capabilities = self
                .extension_spec
                .as_ref()
                .map(|spec| spec.extra_capabilities.clone())
                .unwrap_or_default();
            let previous_generation = host.current_generation();
            let previous_ext_providers: Vec<String> = host
                .metadata()
                .providers
                .into_iter()
                .map(|provider| provider.name)
                .collect();

            let inputs = self.session_reload_inputs(&extra_capabilities)?;
            let mut prepared: Option<PreparedReload> = None;
            let mut discovery_load_errors = Vec::new();

            let extensions_enabled = self.config.extensions_host_enabled();
            if !extensions_enabled {
                let has_loaded = !host.metadata().is_empty();
                if has_loaded {
                    let scope = self.main_scope();
                    let source = StaticExtensionSource::new(Vec::new());
                    let candidate_caps = inputs.capabilities.clone();
                    let host_for_prepare = Arc::clone(&host);
                    let staged = block_on_runtime(async move {
                        host_for_prepare
                            .prepare_reload(&source, &scope, Some(candidate_caps))
                            .await
                    })?;
                    prepared = Some(staged);
                }
            } else if let Some(spec) = self.extension_spec.clone()
                && spec.has_discovery()
                && (fingerprint.is_none() || fingerprint != self.last_extension_fingerprint)
            {
                let source_ctx = ExtensionSourceContext {
                    layout: self.services.layout().clone(),
                    workspace_trusted: self.config.trust_project,
                    package_dirs: inputs.package_dirs.clone(),
                    satisfied_dependencies: inputs.satisfied_dependencies.clone(),
                    host_capabilities: inputs.capabilities.clone(),
                    extension_configs: self.config.extension_configs(),
                    model_catalog: model_catalog_json(&self.catalog),
                };
                let output = block_on_runtime(spec.discover(&source_ctx))?;
                discovery_load_errors = output.load_errors;
                let scope = self.main_scope();
                let source = StaticExtensionSource::new(output.specs);
                let candidate_caps = inputs.capabilities.clone();
                let policy_for_preview = policy.clone();
                let discovery_errors_for_preview = discovery_load_errors.clone();
                let host_for_prepare = Arc::clone(&host);
                let staged = block_on_runtime(async move {
                    if let Some(policy) = policy_for_preview {
                        host_for_prepare
                            .prepare_reload_with_validator(
                                &source,
                                &scope,
                                Some(candidate_caps),
                                SessionStartReason::Reload,
                                move |preview| {
                                    if discovery_errors_for_preview.is_empty() {
                                        policy.validate_preview(preview)
                                    } else {
                                        let mut combined = preview.clone();
                                        combined.load_errors.splice(
                                            0..0,
                                            discovery_errors_for_preview.iter().cloned(),
                                        );
                                        policy.validate_preview(&combined)
                                    }
                                },
                            )
                            .await
                    } else {
                        host_for_prepare
                            .prepare_reload(&source, &scope, Some(candidate_caps))
                            .await
                    }
                })?;
                prepared = Some(staged);
            }

            let commit = match self.validate_and_prepare_candidate_reload(
                &host,
                prepared.as_ref(),
                inputs,
                &previous_ext_providers,
                policy.as_ref(),
            ) {
                Ok(Some(commit)) => commit,
                Ok(None) => {
                    if let Some(staged) = prepared {
                        let host_for_abort = Arc::clone(&host);
                        block_on_runtime(async move {
                            host_for_abort.abort_reload(staged).await;
                        });
                    }
                    return Ok(false);
                }
                Err(error) => {
                    if let Some(staged) = prepared {
                        let host_for_abort = Arc::clone(&host);
                        block_on_runtime(async move {
                            host_for_abort.abort_reload(staged).await;
                        });
                    }
                    return Err(error);
                }
            };

            // Commit phase: every candidate validation and `before_commit` hook
            // has passed. Commit the extension generation first so `on_committed`
            // and `after_commit` observe the live generation `N+1`.
            if let Some(staged) = prepared {
                let host_for_commit = Arc::clone(&host);
                let report =
                    block_on_runtime(async move { host_for_commit.commit_reload(staged).await })?;
                for err in discovery_load_errors {
                    self.extension_errors.push(format!(
                        "{} ({}): {}",
                        err.extension_id, err.runtime_kind, err.message
                    ));
                }
                for err in report.load_errors {
                    self.extension_errors.push(format!(
                        "{} ({}): {}",
                        err.extension_id, err.runtime_kind, err.message
                    ));
                }
                if report.generation != previous_generation
                    && let Some(controller) = &self.extension_controller
                {
                    let controller_owned = Arc::clone(controller);
                    let session_id = self.session_id.clone();
                    block_on_runtime(async move {
                        controller_owned.jobs.cancel_session(&session_id).await;
                    });
                }
            }

            self.package_subagents = commit.next_subagents;
            self.catalog = commit.candidate_catalog;
            self.resolved = commit.candidate_resolved;
            if let Some(provider) = commit.candidate_provider {
                self.provider = provider;
            }
            if let Some(policy) = &policy {
                let committed = host.scoped_contributions_guarded(self.main_scope());
                policy.on_committed(Some(committed.contributions()));
            }
            self.commit_agent_rebuild(commit.prepared_agent);
            #[cfg(feature = "mcp")]
            {
                self.extension_errors
                    .extend(commit.extension_mcp_diagnostics);
                if commit.mcp_changed {
                    self.apply_extension_mcp_servers(
                        commit.extension_mcp_servers,
                        commit.prepared_mcp_manager,
                    );
                    self.rebuild_agent()?;
                }
            }
            self.apply_transition(super::transition::SessionTransition::ExtensionsReloaded {
                resources_changed: commit.resources_changed,
            });
            self.last_extension_fingerprint = fingerprint;
            self.sync_commands_changed();
            Ok(true)
        }
    }
}

#[cfg(all(test, feature = "extensions"))]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use loom_core::CancellationToken;
    use loom_ext::abi::{
        AbiCompactionHandler, AbiCompactionRequest, AbiCompactionResult, AbiExecutionScope,
        COMPACTION_REGISTER, ExtensionContribution, ExtensionOrigin,
    };

    struct NoopAbiCompaction;

    #[async_trait]
    impl AbiCompactionHandler for NoopAbiCompaction {
        async fn compact(
            &self,
            _req: AbiCompactionRequest,
            _scope: &AbiExecutionScope,
            _cancel: &CancellationToken,
        ) -> Result<AbiCompactionResult, LoomError> {
            Ok(AbiCompactionResult { messages: None })
        }
    }

    #[test]
    fn prepare_agent_rebuild_enforces_candidate_effective_grants_for_compaction() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::RuntimeConfig {
            model: Some("m".to_string()),
            provider: Some("p".to_string()),
            disabled_middlewares: vec!["retry".to_string()],
            ..Default::default()
        };
        config.providers.insert(
            "p".to_string(),
            crate::config::ProviderSettings {
                kind: "openai".to_string(),
                models: vec![crate::config::ProviderModelConfig {
                    id: "m".to_string(),
                    context_window: Some(4096),
                    max_output_tokens: Some(256),
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
        let catalog = crate::catalog::build_catalog(&config);
        let resolved = crate::catalog::resolve_model(
            &config,
            &catalog,
            &crate::catalog::EnvKeys::new("T_M", "T_P", "T_U"),
            "m",
            &crate::catalog::no_env,
        )
        .unwrap();
        let provider: Arc<dyn ModelProvider> =
            Arc::new(loom_testing::ScriptedProvider::new(vec![]));
        let options = crate::services::SessionOptions::new()
            .with_session_store(Arc::new(loom_testing::MemorySessionStore::new()))
            .with_blob_store(Arc::new(loom_testing::MemoryBlobStore::new()))
            .without_extensions();
        let session = RuntimeSession::new(
            crate::paths::SessionPaths::new(dir.path().join("ws"), ".state"),
            config,
            resolved,
            Some(provider),
            options,
            super::super::RuntimeHooks::new(),
        )
        .unwrap();
        let mut entry = ExtensionContribution::new("cand", ExtensionOrigin::extension("cand"));
        entry.compaction_handler = Some(Arc::new(NoopAbiCompaction));
        let mut contribs = ExtensionContributionSet::new();
        contribs.entries.push(entry);

        let empty = BTreeMap::new();
        let denied = session
            .prepare_agent_rebuild(AgentRebuildOverrides {
                candidate_test_contributions: Some(&contribs),
                candidate_effective_grants: Some(&empty),
                ..Default::default()
            })
            .unwrap();
        assert!(denied.middleware_count() == 0);

        let mut granted = BTreeMap::new();
        granted.insert(
            "cand".to_string(),
            GrantedCapabilities::from_iter([COMPACTION_REGISTER.to_string()]),
        );
        let allowed = session
            .prepare_agent_rebuild(AgentRebuildOverrides {
                candidate_test_contributions: Some(&contribs),
                candidate_effective_grants: Some(&granted),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(allowed.middleware_count(), 1);
    }
}
