//! Default extension host selection for the coding agent.

use std::sync::Arc;

use loom_ext::ExtensionHostFactory;

/// Bundled Lua extension host factory, available only with the `scripting`
/// feature. Without it the default session has no extension host.
pub(crate) fn default_extension_host_factory() -> Option<Arc<dyn ExtensionHostFactory>> {
    #[cfg(feature = "scripting")]
    {
        Some(Arc::new(loom_script::LoomScriptHostFactory::new()))
    }
    #[cfg(not(feature = "scripting"))]
    {
        None
    }
}
