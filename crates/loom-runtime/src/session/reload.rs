//! Extension reload orchestration for `RuntimeSession`.
//!
//! Reloads merge host package roots, validate a throwaway preview when the
//! host policy reports changed sources, swap resources and provider only after
//! validation succeeds, and roll back candidate state when a rebuild rejects
//! the result.

use std::sync::Arc;

use loom_core::LoomError;
use loom_ext::{ExtensionHostRequest, HostCapabilities};
use loom_resources::ResourceSet;

use crate::extensions::{PackageLayer, SessionExtensions};

use super::RuntimeSession;
use super::build::select_provider;
use super::extensions::{
    append_policy_diagnostics, discover_package_layer_for, extra_package_dirs, host_capabilities,
    merge_session_resources, model_catalog_json,
};

pub(crate) struct SessionReloadInputs {
    base: ResourceSet,
    layer: PackageLayer,
    capabilities: HostCapabilities,
}

impl RuntimeSession {
    fn session_reload_inputs(&self) -> SessionReloadInputs {
        let base = self.services.load_base_resources(self.config.trust_project);
        let capabilities = self.session_host_capabilities(&base);
        let layer = discover_package_layer_for(
            self.services.layout(),
            &self.config,
            &base,
            capabilities.clone(),
            self.services.package_validator(),
            extra_package_dirs(&self.hook_config),
        );
        SessionReloadInputs {
            base,
            layer,
            capabilities,
        }
    }

    pub(crate) fn session_host_capabilities(&self, resources: &ResourceSet) -> HostCapabilities {
        host_capabilities(
            resources,
            &self.hook_config,
            self.services.extension_features(),
        )
    }

    fn merge_session_resources(&self, base: ResourceSet, layer: PackageLayer) -> ResourceSet {
        merge_session_resources(
            &self.workspace,
            &self.config,
            self.services.config_dir(),
            self.extensions.as_ref(),
            base,
            layer,
            &self.hook_config,
        )
    }

    fn preview_request(&self, inputs: &SessionReloadInputs) -> ExtensionHostRequest {
        ExtensionHostRequest::new(
            self.services.layout().clone(),
            self.main_scope(),
            inputs.capabilities.clone(),
        )
        .with_session_id(self.session_id.clone())
        .with_extension_configs(self.config.extension_configs())
        .with_package_dirs(inputs.layer.dirs.clone())
        .with_workspace_trusted(self.config.trust_project)
        .with_model_catalog(model_catalog_json(&self.catalog))
    }

    /// Reload the active extension host (with updated package dirs and host
    /// capabilities) and recompute merged resources when anything changed.
    pub(crate) fn reload_extensions_internal(&mut self) -> Result<bool, LoomError> {
        if self.extension_provider.is_none() && self.extensions.is_none() {
            return Ok(false);
        }
        let policy = self.hook_config.extension_load_policy.clone();
        let fingerprint = policy
            .as_ref()
            .and_then(|policy| policy.source_fingerprint());
        let previous_generation = self.extension_host.as_ref().map(|host| host.generation());
        let inputs = self.session_reload_inputs();
        if let Some(policy) = &policy
            && (fingerprint.is_none() || fingerprint != self.last_extension_fingerprint)
            && let Some(factory) = self
                .extensions
                .as_ref()
                .and_then(|extensions| extensions.factory())
                .cloned()
        {
            let request = self.preview_request(&inputs);
            let preview = SessionExtensions::preview(factory.as_ref(), &request)?;
            policy.validate_preview(preview.as_ref())?;
        }
        let reloaded = if let Some(extensions) = &mut self.extensions {
            extensions
                .reload_with_package_dirs(inputs.layer.dirs.clone(), Some(inputs.capabilities))
        } else if let Some(provider) = &self.extension_provider {
            provider.reload()?
        } else {
            false
        };
        let mut merged = self.merge_session_resources(inputs.base, inputs.layer);
        append_policy_diagnostics(&mut merged, &self.hook_config);
        if !reloaded && merged == *self.resources {
            return Ok(false);
        }
        if reloaded {
            let next_generation = self.extension_host.as_ref().map(|host| host.generation());
            if next_generation != previous_generation {
                self.extension_runtime.cancel_all_jobs();
                match next_generation {
                    Some(generation) => {
                        self.extension_runtime
                            .clear_stale_ui_descriptors(generation.into());
                    }
                    None => self.extension_runtime.clear_ui_descriptors(),
                }
            }
        }
        let reselect_provider = match &policy {
            Some(policy) => policy.on_reloaded(self.extension_host.as_ref())?,
            None => false,
        };
        if let Some(validator) = &self.hook_config.model_config_validator {
            validator.validate(&self.config, &self.catalog, &self.resolved)?;
        }
        let candidate_provider = if reselect_provider && self.provider_override.is_none() {
            Some(select_provider(
                &self.services,
                &self.config,
                &self.resolved,
                self.extension_provider.as_ref(),
                &self.hook_config,
            )?)
        } else {
            None
        };
        let previous_resources = Arc::clone(&self.resources);
        let previous_provider = Arc::clone(&self.provider);
        self.resources = Arc::new(merged);
        if let Some(provider) = candidate_provider {
            self.provider = provider;
        }
        if let Err(error) = self.rebuild_agent() {
            self.resources = previous_resources;
            self.provider = previous_provider;
            self.refresh_extension_scope();
            return Err(error);
        }
        self.last_extension_fingerprint = fingerprint;
        Ok(true)
    }
}
