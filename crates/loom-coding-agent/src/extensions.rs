//! Extension provider selection helpers retained for coding host seams.

use std::sync::Arc;

use loom_core::{LoomError, ModelProvider};
use loom_ext_host::CompositeExtensionHost;
use loom_providers::{ApiKeyStore, RequestHeaderHook};

use crate::config::{self, Config, ResolvedModel};

pub(crate) type Extensions = Option<Arc<CompositeExtensionHost>>;

/// Extension-host tool set used by subagent derivation tests.
#[cfg(test)]
pub(crate) struct ExtensionToolSet {
    pub(crate) tools: Vec<(Arc<dyn loom_core::Tool>, loom_core::ToolOrigin)>,
    pub(crate) non_builtin_names: std::collections::HashSet<String>,
}

/// Provider selection before host runtime construction: an external provider
/// with the configured name wins over config-defined providers.
pub(crate) fn select_provider_lua(
    extensions: &Extensions,
    config: &Config,
    resolved: &ResolvedModel,
    api_key_store: &dyn ApiKeyStore,
    header_hook: Option<Arc<dyn RequestHeaderHook>>,
) -> Result<Arc<dyn ModelProvider>, LoomError> {
    if let Some(host) = extensions.as_ref()
        && let Some(entry) = host
            .contributions()
            .providers()
            .find(|provider| provider.name == resolved.provider)
    {
        return Ok(Arc::clone(&entry.provider));
    }
    config
        .disabled_builtins()
        .ensure_provider_enabled(&resolved.provider)?;
    config::build_provider_with_api_key_store_and_header_hook(
        config,
        resolved,
        api_key_store,
        header_hook,
    )
}
