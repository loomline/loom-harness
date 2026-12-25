//! Default extension host selection for the coding agent.

#[cfg(feature = "scripting")]
use std::sync::Arc;

#[cfg(feature = "scripting")]
use loom_core::LoomError;
use loom_runtime::ExtensionHostSpec;
#[cfg(feature = "scripting")]
use loom_runtime::{ExtensionSourceContext, ExtensionSourceOutput, RuntimeExtensionSource};

#[cfg(feature = "scripting")]
struct CodingLuaExtensionSource;

#[cfg(feature = "scripting")]
#[async_trait::async_trait]
impl RuntimeExtensionSource for CodingLuaExtensionSource {
    async fn discover(
        &self,
        ctx: &ExtensionSourceContext,
    ) -> Result<ExtensionSourceOutput, LoomError> {
        let host_caps: Vec<String> = ctx
            .host_capabilities
            .tokens()
            .iter()
            .map(str::to_string)
            .collect();
        let result = loom_script::discover_lua_specs_with_satisfied_deps(
            &ctx.layout,
            ctx.workspace_trusted,
            None,
            &ctx.package_dirs,
            &host_caps,
            &ctx.extension_configs,
            &ctx.satisfied_dependencies,
        );
        Ok(ExtensionSourceOutput::new(result.specs).with_load_errors(result.load_errors))
    }
}

/// Default coding-agent [`ExtensionHostSpec`]: always enables the native
/// extension host so builtin extensions (such as Plan Mode) run through the
/// standard extension ABI even without `scripting`; when `scripting` is
/// enabled, also registers the isolated Lua adapter and discovery source.
pub(crate) fn default_extension_host_spec() -> Option<ExtensionHostSpec> {
    let spec = ExtensionHostSpec::new().with_job_log_namespace("loom:jobs");
    #[cfg(feature = "scripting")]
    {
        Some(
            spec.with_default_runtime("lua")
                .with_adapter_factory(|ctx| {
                    Arc::new(
                        loom_script::LuaRuntimeAdapter::new()
                            .with_model_catalog(ctx.model_catalog.clone()),
                    )
                })
                .with_source(Arc::new(CodingLuaExtensionSource)),
        )
    }
    #[cfg(not(feature = "scripting"))]
    {
        Some(spec)
    }
}
