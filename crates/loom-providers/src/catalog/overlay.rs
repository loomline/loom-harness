//! Declarative catalog overlay: removals, virtual models, and overrides.
//!
//! Overlays are validated as a unit before any mutation so a rejected overlay
//! leaves the catalog unchanged. Removals run first, virtual models are
//! inserted next, and overrides patch existing entries afterwards. All
//! operations preserve composite `(api, provider, model_id)` catalog keys so
//! protocol variants sharing a model id coexist without clobbering siblings.

use loom_core::{ErrorKind, ErrorPhase, LoomError};
use serde::{Deserialize, Serialize};

use super::{
    CatalogKey, CatalogMergeStats, ModelCapabilities, ModelCatalog, ModelInfo, WireApi,
    validate_model_capabilities,
};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VirtualModelDefinition {
    pub id: String,
    /// Provider for the virtual model. May be omitted (empty) when
    /// `base_model` is set, in which case the base model's provider is
    /// inherited, matching config-defined virtual models.
    #[serde(default)]
    pub provider: String,
    /// Optional explicit wire protocol binding. When omitted and `base_model`
    /// belongs to the same provider, the base model's `api` is inherited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api: Option<WireApi>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_model: Option<String>,
    /// Explicit capability override. An omitted/all-default `ModelCapabilities`
    /// with `base_model` set inherits the base model's declared capabilities,
    /// matching config-defined virtual model resolution. Any other value is
    /// validated as a complete explicit override.
    #[serde(default)]
    pub capabilities: ModelCapabilities,
}

impl VirtualModelDefinition {
    /// Define a virtual model that inherits the base model's provider, wire
    /// API, and declared/effective capabilities.
    pub fn inheriting(id: impl Into<String>, base_model: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            provider: String::new(),
            api: None,
            base_model: Some(base_model.into()),
            capabilities: ModelCapabilities::default(),
        }
    }

    /// Override the inherited provider explicitly.
    pub fn with_provider(mut self, provider: impl Into<String>) -> Self {
        self.provider = provider.into();
        self
    }

    /// Bind an explicit wire protocol to the virtual model.
    pub fn with_api(mut self, api: WireApi) -> Self {
        self.api = Some(api);
        self
    }

    /// Override the inherited capabilities explicitly.
    pub fn with_capabilities(mut self, capabilities: ModelCapabilities) -> Self {
        self.capabilities = capabilities;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelOverride {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api: Option<WireApi>,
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
    /// Composite-key removals targeting exact `(api, provider, model_id)` entries
    /// without touching sibling wire APIs on the same `(provider, model_id)`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remove_keys: Vec<CatalogKey>,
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

    /// Validate and apply a declarative overlay. Duplicate virtual entries
    /// sharing the same composite `(api, provider, model_id)` key apply in
    /// order (last wins), while entries with distinct composite keys coexist.
    /// Each override must target at least one model present after removals and
    /// virtual inserts.
    pub fn apply_overlay(
        &mut self,
        overlay: &ModelCatalogOverlay,
    ) -> Result<CatalogMergeStats, LoomError> {
        let mut staged = self.clone();
        let mut stats = CatalogMergeStats::default();

        for raw in &overlay.removals {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            if !staged.remove(trimmed)
                && let Some((provider, model_id)) = split_non_empty_ref(trimmed)
            {
                staged.remove_for_provider(provider, model_id);
            }
        }
        for key in &overlay.remove_keys {
            let model_id = key.model_id.trim();
            if model_id.is_empty() {
                continue;
            }
            let provider = key
                .provider
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty());
            staged.remove_by_key(&key.api, provider, model_id);
        }

        for virtual_model in &overlay.virtual_models {
            let id = virtual_model.id.trim();
            if id.is_empty() {
                return Err(overlay_error("virtual model id must not be empty"));
            }
            let explicit_provider = {
                let trimmed = virtual_model.provider.trim();
                (!trimmed.is_empty()).then_some(trimmed)
            };
            let base_info = match &virtual_model.base_model {
                Some(base_model) => {
                    let base_model = base_model.trim();
                    if base_model.is_empty() {
                        return Err(overlay_error(format!(
                            "virtual model `{id}` base_model must not be empty"
                        )));
                    }
                    let Some(base_info) = resolve_overlay_base(
                        &staged,
                        virtual_model.api.as_ref(),
                        explicit_provider,
                        base_model,
                    ) else {
                        return Err(overlay_error(format!(
                            "virtual model `{id}` base_model `{base_model}` is not in the catalog"
                        )));
                    };
                    Some(base_info.clone())
                }
                None => None,
            };
            let inherits_capabilities =
                base_info.is_some() && virtual_model.capabilities == ModelCapabilities::default();
            let capabilities = if inherits_capabilities {
                base_info
                    .as_ref()
                    .expect("inheritance requires a base model")
                    .declared
                    .clone()
            } else {
                validate_model_capabilities(&virtual_model.capabilities).map_err(|error| {
                    overlay_error(format!(
                        "virtual model `{id}` has invalid capabilities: {}",
                        error.message
                    ))
                })?;
                virtual_model.capabilities.clone()
            };
            let provider = if let Some(explicit) = explicit_provider {
                explicit.to_string()
            } else if let Some(base_info) = &base_info {
                base_info.provider.clone()
            } else {
                return Err(overlay_error(format!(
                    "virtual model `{id}` provider must not be empty"
                )));
            };
            if provider.trim().is_empty() {
                return Err(overlay_error(format!(
                    "virtual model `{id}` provider must not be empty"
                )));
            }
            let resolved_api = virtual_model.api.clone().or_else(|| {
                base_info
                    .as_ref()
                    .filter(|base| base.provider == provider)
                    .and_then(|base| base.api.clone())
            });
            let mut info = ModelInfo::new(id, provider, capabilities);
            if let Some(api) = resolved_api {
                info = info.with_api(api);
            }
            if staged.upsert_entry(info).is_some() {
                stats.replaced += 1;
            } else {
                stats.added += 1;
            }
        }

        for model_override in &overlay.overrides {
            let raw_id = model_override.id.trim();
            if raw_id.is_empty() {
                return Err(overlay_error("model override id must not be empty"));
            }
            let explicit_provider = match &model_override.provider {
                Some(provider) => {
                    let trimmed = provider.trim();
                    if trimmed.is_empty() {
                        return Err(overlay_error(format!(
                            "model override for `{raw_id}` provider must not be empty"
                        )));
                    }
                    Some(trimmed)
                }
                None => None,
            };
            if let Some(declared) = &model_override.declared {
                validate_model_capabilities(declared).map_err(|error| {
                    overlay_error(format!(
                        "model override for `{raw_id}` has invalid declared capabilities: {}",
                        error.message
                    ))
                })?;
            }
            if let Some(effective) = &model_override.effective {
                validate_model_capabilities(effective).map_err(|error| {
                    overlay_error(format!(
                        "model override for `{raw_id}` has invalid effective capabilities: {}",
                        error.message
                    ))
                })?;
            }

            let (target_id, target_provider, allow_provider_rebind) = if explicit_provider.is_none()
                && staged.get(raw_id).is_none()
                && let Some((provider, model_id)) = split_non_empty_ref(raw_id)
                && staged.get_for_provider(provider, model_id).is_some()
            {
                (model_id, Some(provider), false)
            } else {
                (raw_id, explicit_provider, explicit_provider.is_some())
            };

            let target_api = model_override.api.as_ref();
            let mut reassign_provider: Option<&str> = None;
            let matched_indices: Vec<usize> = match (target_api, target_provider) {
                (Some(api), Some(provider)) => {
                    let exact: Vec<usize> = staged
                        .models()
                        .iter()
                        .enumerate()
                        .filter(|(_, model)| {
                            model.id == target_id
                                && model.effective_api() == *api
                                && model.provider == provider
                        })
                        .map(|(index, _)| index)
                        .collect();
                    if !exact.is_empty() || !allow_provider_rebind {
                        exact
                    } else {
                        let by_api_and_id: Vec<usize> = staged
                            .models()
                            .iter()
                            .enumerate()
                            .filter(|(_, model)| {
                                model.id == target_id && model.effective_api() == *api
                            })
                            .map(|(index, _)| index)
                            .collect();
                        if by_api_and_id.len() > 1 {
                            return Err(overlay_error(format!(
                                "model override target `{target_id}` (api `{api}`) matches multiple providers; specify an existing `provider`"
                            )));
                        }
                        if by_api_and_id.len() == 1 {
                            reassign_provider = Some(provider);
                        }
                        by_api_and_id
                    }
                }
                (Some(api), None) => staged
                    .models()
                    .iter()
                    .enumerate()
                    .filter(|(_, model)| model.id == target_id && model.effective_api() == *api)
                    .map(|(index, _)| index)
                    .collect(),
                (None, Some(provider)) => {
                    let exact: Vec<usize> = staged
                        .models()
                        .iter()
                        .enumerate()
                        .filter(|(_, model)| model.id == target_id && model.provider == provider)
                        .map(|(index, _)| index)
                        .collect();
                    if !exact.is_empty() || !allow_provider_rebind {
                        exact
                    } else {
                        let by_id: Vec<usize> = staged
                            .models()
                            .iter()
                            .enumerate()
                            .filter(|(_, model)| model.id == target_id)
                            .map(|(index, _)| index)
                            .collect();
                        if by_id.len() > 1 {
                            return Err(overlay_error(format!(
                                "model override target `{target_id}` matches multiple providers; specify `api` or an existing `provider`"
                            )));
                        }
                        if by_id.len() == 1 {
                            reassign_provider = Some(provider);
                        }
                        by_id
                    }
                }
                (None, None) => staged
                    .models()
                    .iter()
                    .enumerate()
                    .filter(|(_, model)| model.id == target_id)
                    .map(|(index, _)| index)
                    .collect(),
            };

            if matched_indices.is_empty() {
                return Err(overlay_error(format!(
                    "model override target `{raw_id}` is not in the catalog"
                )));
            }

            let models = staged.models_mut();
            for index in matched_indices {
                let patched = &mut models[index];
                if let Some(provider) = reassign_provider {
                    patched.provider = provider.to_string();
                    if let Some(api) = target_api {
                        patched.api = Some(api.clone());
                    }
                }
                if let Some(declared) = &model_override.declared {
                    patched.declared = declared.clone();
                }
                if let Some(effective) = &model_override.effective {
                    patched.effective = effective.clone();
                }
                stats.replaced += 1;
            }
        }

        *self = staged;
        Ok(stats)
    }
}

fn split_non_empty_ref(raw: &str) -> Option<(&str, &str)> {
    let (provider, model_id) = raw.split_once('/')?;
    let provider = provider.trim();
    let model_id = model_id.trim();
    (!provider.is_empty() && !model_id.is_empty()).then_some((provider, model_id))
}

fn resolve_overlay_base<'a>(
    catalog: &'a ModelCatalog,
    api: Option<&WireApi>,
    provider: Option<&str>,
    base_model: &str,
) -> Option<&'a ModelInfo> {
    if let Some(info) = catalog.get_matching(api, provider, base_model) {
        return Some(info);
    }
    if let Some(api) = api
        && let Some(info) = catalog.get_by_key(api, None, base_model)
    {
        return Some(info);
    }
    if let Some(provider) = provider
        && let Some(info) = catalog.get_for_provider(provider, base_model)
    {
        return Some(info);
    }
    if let Some(info) = catalog.get(base_model) {
        return Some(info);
    }
    let (base_provider, base_id) = split_non_empty_ref(base_model)?;
    catalog
        .get_matching(api, Some(base_provider), base_id)
        .or_else(|| catalog.get_for_provider(base_provider, base_id))
}

fn overlay_error(message: impl Into<String>) -> LoomError {
    LoomError::new(ErrorKind::Config, message)
        .with_retryable(false)
        .with_phase(ErrorPhase::Setup)
}
