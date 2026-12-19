//! Declarative catalog overlay: removals, virtual models, and overrides.
//!
//! Overlays are validated as a unit before any mutation so a rejected overlay
//! leaves the catalog unchanged. Removals run first, virtual models are
//! inserted next, and overrides patch existing entries afterwards.

use loom_core::{ErrorKind, ErrorPhase, LoomError};
use serde::{Deserialize, Serialize};

use crate::catalog::{
    CatalogMergeStats, ModelCapabilities, ModelCatalog, ModelInfo, validate_model_capabilities,
};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VirtualModelDefinition {
    pub id: String,
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_model: Option<String>,
    pub capabilities: ModelCapabilities,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelOverride {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declared: Option<ModelCapabilities>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective: Option<ModelCapabilities>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelCatalogOverlay {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removals: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub virtual_models: Vec<VirtualModelDefinition>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub overrides: Vec<ModelOverride>,
}

impl ModelCatalog {
    /// Apply a declarative overlay over builtin models. `base_model` may refer
    /// to a builtin model or to an earlier virtual model in the same overlay.
    pub fn from_overlay(overlay: &ModelCatalogOverlay) -> Result<Self, LoomError> {
        let mut catalog = Self::builtin();
        catalog.apply_overlay(overlay)?;
        Ok(catalog)
    }

    /// Validate and apply a declarative overlay. Duplicate virtual ids and
    /// repeated overrides apply in order (last wins). Each override must target
    /// a model present after removals and virtual inserts. Returns counts for
    /// added virtual models and replaced entries (overrides and virtual models
    /// replacing an existing id); removals are reflected in the catalog state.
    pub fn apply_overlay(
        &mut self,
        overlay: &ModelCatalogOverlay,
    ) -> Result<CatalogMergeStats, LoomError> {
        let mut staged = self.clone();
        let mut stats = CatalogMergeStats::default();

        for id in &overlay.removals {
            staged.remove(id.trim());
        }

        for virtual_model in &overlay.virtual_models {
            let id = virtual_model.id.trim();
            if id.is_empty() {
                return Err(overlay_error("virtual model id must not be empty"));
            }
            if virtual_model.provider.trim().is_empty() {
                return Err(overlay_error(format!(
                    "virtual model `{id}` provider must not be empty"
                )));
            }
            validate_model_capabilities(&virtual_model.capabilities).map_err(|error| {
                overlay_error(format!(
                    "virtual model `{id}` has invalid capabilities: {}",
                    error.message
                ))
            })?;
            if let Some(base_model) = &virtual_model.base_model {
                let base_model = base_model.trim();
                if base_model.is_empty() {
                    return Err(overlay_error(format!(
                        "virtual model `{id}` base_model must not be empty"
                    )));
                }
                if staged.get(base_model).is_none() {
                    return Err(overlay_error(format!(
                        "virtual model `{id}` base_model `{base_model}` is not in the catalog"
                    )));
                }
            }
            let replaced = staged.get(id).is_some();
            staged.insert(ModelInfo::new(
                id,
                virtual_model.provider.trim(),
                virtual_model.capabilities.clone(),
            ));
            if replaced {
                stats.replaced += 1;
            } else {
                stats.added += 1;
            }
        }

        for model_override in &overlay.overrides {
            let id = model_override.id.trim();
            if id.is_empty() {
                return Err(overlay_error("model override id must not be empty"));
            }
            let Some(existing) = staged.get(id).cloned() else {
                return Err(overlay_error(format!(
                    "model override target `{id}` is not in the catalog"
                )));
            };
            let mut patched = existing;
            if let Some(provider) = &model_override.provider {
                let provider = provider.trim();
                if provider.is_empty() {
                    return Err(overlay_error(format!(
                        "model override for `{id}` provider must not be empty"
                    )));
                }
                patched.provider = provider.to_string();
            }
            if let Some(declared) = &model_override.declared {
                validate_model_capabilities(declared).map_err(|error| {
                    overlay_error(format!(
                        "model override for `{id}` has invalid declared capabilities: {}",
                        error.message
                    ))
                })?;
                patched.declared = declared.clone();
            }
            if let Some(effective) = &model_override.effective {
                validate_model_capabilities(effective).map_err(|error| {
                    overlay_error(format!(
                        "model override for `{id}` has invalid effective capabilities: {}",
                        error.message
                    ))
                })?;
                patched.effective = effective.clone();
            }
            staged.insert(patched);
            stats.replaced += 1;
        }

        *self = staged;
        Ok(stats)
    }
}

fn overlay_error(message: impl Into<String>) -> LoomError {
    LoomError::new(ErrorKind::Config, message)
        .with_retryable(false)
        .with_phase(ErrorPhase::Setup)
}
