//! Extension provider selection helpers retained for coding host seams.

use std::sync::Arc;

use loom_core::{LoomError, ModelProvider};
use loom_ext_host::CompositeExtensionHost;
use loom_providers::{ApiKeyStore, ProviderFactory, RequestHeaderHook};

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
    provider_factory: Arc<ProviderFactory>,
) -> Result<Arc<dyn ModelProvider>, LoomError> {
    if let Some(host) = extensions.as_ref()
        && host.metadata().has_provider(&resolved.provider)
    {
        let scoped = host.scoped_contributions_guarded(loom_ext::abi::AbiExecutionScope::root(
            "provider_select",
        ));
        if let Some(entry) = scoped
            .contributions()
            .providers()
            .find(|provider| provider.name == resolved.provider)
        {
            return Ok(Arc::clone(&entry.provider));
        }
    }
    config
        .disabled_builtins()
        .ensure_provider_enabled(&resolved.provider)?;
    let request = config::ProviderBuildRequest::from_keys(api_key_store)
        .with_header_hook(header_hook)
        .with_factory(provider_factory);
    config::build_provider(config, resolved, request)
}
