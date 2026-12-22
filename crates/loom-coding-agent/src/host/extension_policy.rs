//! Coding-agent extension load policy for the runtime session seams.
//!
//! Supplies the optional bundled `loom-goal` package directory, the source
//! fingerprint used to decide reload previews, candidate package/subagent
//! validation before a live swap, and post-reload provider reselection.

use std::path::PathBuf;

use loom_core::LoomError;
use loom_ext::abi::{AdapterPreview, ExtensionContributionSet};
use loom_resources::{ResourceError, ResourceSet};

use crate::config;
use crate::packages;
use crate::session_build::extension_source_fingerprint_with_base;
use loom_runtime::session::ExtensionLoadPolicy;

use super::state::CodingHostState;

/// Extension load policy sharing the session's coding host state.
pub struct CodingExtensionLoadPolicy {
    state: CodingHostState,
}

impl CodingExtensionLoadPolicy {
    pub fn new(state: CodingHostState) -> Self {
        Self { state }
    }

    fn base_resources(&self) -> ResourceSet {
        let config = self.state.config();
        self.state
            .services()
            .load_base_resources(config.trust_project)
    }

    fn package_layer(&self, base: &ResourceSet) -> packages::PackageLayer {
        let config = self.state.config();
        let layout = config::workspace_layout_with_config_dir(
            self.state.workspace(),
            self.state.config_dir(),
        );
        packages::discover_package_layer_with_base_and_bundled(
            &layout,
            &config,
            base,
            self.state.bundled_goal(),
        )
    }

    fn package_diagnostics(layer: &packages::PackageLayer) -> Vec<String> {
        layer
            .resources
            .errors
            .iter()
            .map(ToString::to_string)
            .collect()
    }
}

impl ExtensionLoadPolicy for CodingExtensionLoadPolicy {
    fn package_dirs(&self) -> Vec<PathBuf> {
        let base = self.base_resources();
        let layer = self.package_layer(&base);
        let Some(target) = packages::bundled_goal_package_dir(self.state.config_dir()) else {
            return Vec::new();
        };
        layer
            .dirs
            .into_iter()
            .filter(|dir| *dir == target)
            .collect()
    }

    fn package_diagnostics(&self) -> Vec<ResourceError> {
        let base = self.base_resources();
        let layer = self.package_layer(&base);
        let target = packages::bundled_goal_package_dir(self.state.config_dir());
        layer
            .resources
            .errors
            .into_iter()
            .filter(|error| {
                error.message.contains("loom-goal")
                    || target.as_ref().is_some_and(|target| error.path == *target)
            })
            .collect()
    }

    fn source_fingerprint(&self) -> Option<u64> {
        let config = self.state.config();
        let base = self.base_resources();
        Some(extension_source_fingerprint_with_base(
            self.state.workspace(),
            &config,
            self.state.config_dir(),
            &base,
            self.state.bundled_goal(),
        ))
    }

    fn validate_preview(&self, preview: &AdapterPreview) -> Result<(), LoomError> {
        let config = self.state.config();
        let base = self.base_resources();
        let layer = self.package_layer(&base);
        let mut definitions = layer.subagents;
        definitions.extend(loom_subagent::subagent_definitions_from_contributions(
            &preview.contributions,
        ));
        let mut candidate = self.state.subagent().snapshot().ok_or_else(|| {
            LoomError::new(
                loom_core::ErrorKind::Internal,
                "subagent context is not available for extension preview",
            )
        })?;
        candidate.config = config;
        candidate.provider = self.state.provider_or_deferred();
        candidate.services = Some(self.state.services().clone());
        candidate.extension_definitions = definitions;
        self.state.subagent().validate_context(&candidate)
    }

    fn on_reloaded(
        &self,
        _contributions: Option<&ExtensionContributionSet>,
    ) -> Result<bool, LoomError> {
        let base = self.base_resources();
        let layer = self.package_layer(&base);
        let diagnostics = Self::package_diagnostics(&layer);
        self.state
            .set_package_subagents(layer.subagents, diagnostics);
        Ok(self.state.provider_override().is_none())
    }
}
