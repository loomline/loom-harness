//! Injectable model resolution contract and default catalog-backed resolver.

use loom_core::{ErrorKind, ErrorPhase, LoomError};
use loom_providers::{ModelCatalog, ModelRef};

use crate::catalog::{
    EnvKeys, ResolvedModel, SwitchModelRequest, lookup_model_for_provider, resolve_model,
    resolve_switched_model_with_provider, resolved_thinking,
};
use crate::config::RuntimeConfig;

/// Inputs supplied to [`ModelResolver::resolve`] for both startup selection
/// and runtime model switching.
pub struct ModelResolveRequest<'a> {
    pub config: &'a RuntimeConfig,
    pub catalog: &'a ModelCatalog,
    pub env_keys: &'a EnvKeys,
    pub default_model: &'a str,
    pub requested_model: Option<&'a str>,
    pub explicit_provider: Option<&'a str>,
    pub active_provider: Option<&'a str>,
    pub require_catalog_entry: bool,
    pub env: &'a (dyn Fn(&str) -> Option<String> + Sync),
}

/// Parameters for [`ModelResolveRequest::switch`].
pub struct ModelSwitchParams<'a> {
    pub config: &'a RuntimeConfig,
    pub catalog: &'a ModelCatalog,
    pub env_keys: &'a EnvKeys,
    pub active_provider: Option<&'a str>,
    pub requested_model: &'a str,
    pub explicit_provider: Option<&'a str>,
    pub require_catalog_entry: bool,
    pub env: &'a (dyn Fn(&str) -> Option<String> + Sync),
}

impl<'a> ModelResolveRequest<'a> {
    pub fn startup(
        config: &'a RuntimeConfig,
        catalog: &'a ModelCatalog,
        env_keys: &'a EnvKeys,
        default_model: &'a str,
        env: &'a (dyn Fn(&str) -> Option<String> + Sync),
    ) -> Self {
        Self {
            config,
            catalog,
            env_keys,
            default_model,
            requested_model: None,
            explicit_provider: None,
            active_provider: None,
            require_catalog_entry: false,
            env,
        }
    }

    pub fn switch(params: ModelSwitchParams<'a>) -> Self {
        Self {
            config: params.config,
            catalog: params.catalog,
            env_keys: params.env_keys,
            default_model: "",
            requested_model: Some(params.requested_model),
            explicit_provider: params.explicit_provider,
            active_provider: params.active_provider,
            require_catalog_entry: params.require_catalog_entry,
            env: params.env,
        }
    }

    /// Parse `requested_model` (or `config.model`) into a [`ModelRef`] when a
    /// provider can be determined from the prefix or `explicit_provider`.
    pub fn model_ref(&self) -> Option<ModelRef> {
        let raw = self.requested_model.or(self.config.model.as_deref())?;
        if let Some(provider) = self
            .explicit_provider
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(ModelRef::new(provider, raw.trim()));
        }
        ModelRef::parse(raw)
    }
}

/// Object-safe model resolution seam allowing hosts to resolve aliases, roles,
/// or virtual names before session creation and model switching.
pub trait ModelResolver: Send + Sync {
    fn resolve(&self, request: &ModelResolveRequest<'_>) -> Result<ResolvedModel, LoomError>;
}

/// Default [`ModelResolver`] backed by the effective [`ModelCatalog`], matching
/// canonical model ids and declared aliases and normalizing resolved ids to
/// their canonical catalog id.
#[derive(Debug, Clone, Copy, Default)]
pub struct CatalogModelResolver;

impl CatalogModelResolver {
    pub fn new() -> Self {
        Self
    }
}

impl ModelResolver for CatalogModelResolver {
    fn resolve(&self, request: &ModelResolveRequest<'_>) -> Result<ResolvedModel, LoomError> {
        let mut working_config = request.config.clone();
        let mut resolved = if let Some(requested) = request.requested_model {
            resolve_switched_model_with_provider(SwitchModelRequest {
                config: &mut working_config,
                catalog: request.catalog,
                env_keys: request.env_keys,
                active_provider: request.active_provider,
                requested,
                explicit_provider: request.explicit_provider,
                require_catalog_entry: request.require_catalog_entry,
                env: request.env,
            })?
        } else {
            if let Some(explicit_provider) = request
                .explicit_provider
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                working_config.provider = Some(explicit_provider.to_string());
            }
            resolve_model(
                &working_config,
                request.catalog,
                request.env_keys,
                request.default_model,
                request.env,
            )?
        };
        if resolved.info.id != resolved.model && resolved.info.has_alias(&resolved.model) {
            // Canonicalize alias lookups so downstream provider calls,
            // persistence, and telemetry record the catalog model id.
            resolved.model = resolved.info.id.clone();
        }
        if request.require_catalog_entry
            && request.requested_model.is_none()
            && lookup_model_for_provider(
                &working_config,
                request.catalog,
                &resolved.provider,
                &resolved.model,
            )
            .is_none()
        {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!("unknown model: {}/{}", resolved.provider, resolved.model),
            )
            .with_retryable(false)
            .with_phase(ErrorPhase::Setup));
        }
        working_config.model = Some(resolved.model.clone());
        working_config.provider = Some(resolved.provider.clone());
        resolved.params.thinking = resolved_thinking(&working_config)?;
        Ok(resolved)
    }
}
