//! Extension reload orchestration for `RuntimeSession`.
//!
//! Reloads merge host package roots, validate a throwaway preview when the
//! host policy reports changed sources, swap resources and provider only after
//! validation succeeds, and roll back candidate state when a rebuild rejects
//! the result.

#[cfg(feature = "extensions")]
use std::path::PathBuf;
#[cfg(feature = "extensions")]
use std::sync::Arc;

use loom_core::LoomError;
#[cfg(feature = "extensions")]
use loom_ext::abi::{
    AdapterPreview, ExtensionContributionSet, HostCapabilities, SessionStartReason,
};
#[cfg(feature = "extensions")]
use loom_resources::{ResourceLoadRequest, ResourceSet};
#[cfg(feature = "extensions")]
use loom_subagent::SubagentDefinition;

#[cfg(feature = "extensions")]
use crate::extensions::{
    ExtensionSourceContext,
    spec::{StaticExtensionSource, block_on_runtime},
};

use super::RuntimeSession;
#[cfg(feature = "extensions")]
use super::build::select_provider;
#[cfg(feature = "extensions")]
use super::extensions::{
    ResourceMergeInputs, append_policy_diagnostics, host_capabilities, merge_session_resources,
    model_catalog_json,
};
#[cfg(all(feature = "extensions", feature = "packages"))]
use super::extensions::{discover_package_layer_for, extra_package_dirs};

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

impl RuntimeSession {
    #[cfg(feature = "extensions")]
    fn session_reload_inputs(
        &self,
        extra_capabilities: &[String],
    ) -> Result<SessionReloadInputs, LoomError> {
        let request = ResourceLoadRequest::new(self.services.layout(), self.config.trust_project)
            .with_filters(&self.hook_config.resource_filters)
            .with_load_skills(self.hook_config.skills_config.enabled);
        let base = self.services.load_base_resources_request(&request)?;
        let base_capabilities = self.session_host_capabilities(&base, extra_capabilities);
        #[cfg(feature = "packages")]
        let (
            package_dirs,
            satisfied_dependencies,
            package_resources,
            package_subagents,
            capabilities,
        ) = {
            let layer = discover_package_layer_for(
                self.services.layout(),
                &self.config,
                &base,
                base_capabilities.clone(),
                self.services.package_validator(),
                extra_package_dirs(&self.hook_config),
                &self.hook_config.resource_filters,
                self.hook_config.skills_config.enabled,
                false,
            );
            let capabilities = if self.hook_config.skills_config.enabled {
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
    fn merge_session_resources(
        &self,
        base: ResourceSet,
        package_resources: ResourceSet,
        contributions: Option<&loom_ext::abi::ExtensionContributionSet>,
    ) -> ResourceSet {
        let scope = self.main_scope();
        merge_session_resources(ResourceMergeInputs {
            workspace: &self.workspace,
            config: &self.config,
            config_dir: self.services.config_dir(),
            contributions,
            scope: &scope,
            base,
            package_resources,
            hooks: &self.hook_config,
        })
    }

    /// Reload the active extension host (with updated package dirs and host
    /// capabilities) and recompute merged resources when anything changed.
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
            let policy = self.hook_config.extension_load_policy.clone();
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
                .contributions()
                .providers()
                .map(|provider| provider.name.clone())
                .collect();

            let inputs = self.session_reload_inputs(&extra_capabilities)?;
            let mut reloaded = false;
            if let Some(spec) = self.extension_spec.clone()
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
                if let Some(policy) = &policy {
                    let preview = {
                        let adapters = spec.resolve_adapters(&source_ctx);
                        let host_caps: std::collections::BTreeSet<String> = inputs
                            .capabilities
                            .tokens()
                            .iter()
                            .map(str::to_string)
                            .collect();
                        let specs = output.specs.clone();
                        let load_errors = output.load_errors.clone();
                        let default_runtime = spec.default_runtime.clone();
                        block_on_runtime(async move {
                            let mut combined = AdapterPreview {
                                contributions: ExtensionContributionSet::new(),
                                load_errors,
                            };
                            for adapter in adapters {
                                let kind = adapter.runtime_kind();
                                let partition: Vec<_> = specs
                                    .iter()
                                    .filter(|s| {
                                        s.manifest.runtime.as_deref().or(default_runtime.as_deref())
                                            == Some(kind)
                                    })
                                    .cloned()
                                    .collect();
                                if partition.is_empty() {
                                    continue;
                                }
                                let p = adapter.preview(&partition, &host_caps).await?;
                                combined.contributions.merge(p.contributions);
                                combined.load_errors.extend(p.load_errors);
                            }
                            Ok::<_, LoomError>(combined)
                        })?
                    };
                    policy.validate_preview(&preview)?;
                }
                host.set_host_capabilities(
                    inputs
                        .capabilities
                        .tokens()
                        .iter()
                        .map(str::to_string)
                        .collect(),
                );
                let scope = self.main_scope();
                let source = StaticExtensionSource::new(output.specs);
                let report =
                    block_on_runtime(host.reload(&source, scope, SessionStartReason::Reload))?;
                for err in output.load_errors {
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
                reloaded = true;
            }

            let contributions = host.contributions();
            let ext_models =
                crate::catalog::extension_catalog_models_from_contributions(&contributions);
            let candidate_catalog = crate::catalog::try_build_catalog_with_extensions(
                &self.config,
                self.services.base_model_catalog().clone(),
                &ext_models,
            )?;
            let catalog_changed = candidate_catalog.models() != self.catalog.models();
            let mut next_subagents = inputs.package_subagents;
            next_subagents.extend(loom_subagent::subagent_definitions_from_contributions(
                &contributions,
            ));
            let mut merged = self.merge_session_resources(
                inputs.base,
                inputs.package_resources,
                Some(&contributions),
            );
            append_policy_diagnostics(&mut merged, &self.hook_config);
            let current_snapshot = self.resource_snapshot.current();
            let resources_changed = merged != *current_snapshot.resources;
            let subagents_changed = next_subagents != self.package_subagents;
            if !reloaded && !resources_changed && !subagents_changed && !catalog_changed {
                return Ok(false);
            }
            if reloaded {
                let next_generation = host.current_generation();
                if next_generation != previous_generation
                    && let Some(controller) = &self.extension_controller
                {
                    let controller_owned = Arc::clone(controller);
                    let session_id = self.session_id.clone();
                    block_on_runtime(async move {
                        controller_owned.jobs.cancel_session(&session_id).await;
                    });
                    controller
                        .ui
                        .clear_stale_descriptors_for_generation(&self.session_id, next_generation);
                }
            }
            let ext_provider_active = contributions.providers().next().is_some()
                || previous_ext_providers
                    .iter()
                    .any(|name| name == &self.resolved.provider);
            let reselect_provider = match &policy {
                Some(policy) => policy.on_reloaded(Some(&contributions))?,
                None => ext_provider_active,
            };
            let mut candidate_resolved = self.resolved.clone();
            if let Some(info) = candidate_catalog
                .get_for_provider(&candidate_resolved.provider, &candidate_resolved.model)
                .or_else(|| candidate_catalog.get(&candidate_resolved.model))
            {
                candidate_resolved.info = info.clone();
            }
            if let Some(validator) = &self.hook_config.model_config_validator {
                validator.validate(&self.config, &candidate_catalog, &candidate_resolved)?;
            }
            let candidate_provider = if reselect_provider && self.provider_override.is_none() {
                Some(select_provider(
                    &self.services,
                    &self.config,
                    &candidate_resolved,
                    Some(&host),
                    &self.hook_config,
                )?)
            } else {
                None
            };
            let candidate_snapshot =
                resources_changed.then(|| self.build_next_resource_snapshot(Arc::new(merged)));
            let previous_subagents = std::mem::replace(&mut self.package_subagents, next_subagents);
            let previous_provider = Arc::clone(&self.provider);
            let previous_catalog = std::mem::replace(&mut self.catalog, candidate_catalog);
            let previous_resolved = std::mem::replace(&mut self.resolved, candidate_resolved);
            if let Some(provider) = candidate_provider {
                self.provider = provider;
            }
            if let Err(error) = self.rebuild_agent_with_candidate_snapshot(candidate_snapshot) {
                self.package_subagents = previous_subagents;
                self.provider = previous_provider;
                self.catalog = previous_catalog;
                self.resolved = previous_resolved;
                self.refresh_extension_scope();
                return Err(error);
            }
            if resources_changed {
                self.skill_load_cache.clear();
            }
            self.last_extension_fingerprint = fingerprint;
            self.sync_commands_changed();
            Ok(true)
        }
    }
}
