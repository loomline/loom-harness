//! Microkernel extension ABI registration for coding-agent built-ins.
//!
//! Exposes coding-agent's built-in extension metadata through
//! [`StaticRustAdapter`] using explicit [`ExtensionOrigin::Builtin`] origins
//! rather than string-prefix conventions. Plan Mode is implemented as a
//! genuine [`NativeExtension`] in [`super::plan_ext`].

use std::sync::Arc;

use async_trait::async_trait;
use loom_core::LoomError;
use loom_ext::abi::{
    ABI_API_VERSION, AbiManifest, ExtensionContribution, ExtensionOrigin, HostServiceRouter,
};
use loom_ext_host::static_adapter::NATIVE_RUNTIME_KIND;
use loom_ext_host::{NativeExtension, StaticRustAdapter};
use serde_json::{Map, Value};

use crate::builtin_policy::BuiltinDisableSet;
use crate::permission::PlanModeState;

use super::plan_ext::PlanExtension;

const CODING_BUILTIN_SPECS: &[(&str, &str, &[&str])] = &[
    (
        "context",
        "Coding-agent instruction file context hook",
        &[loom_ext::abi::HOOK_REGISTER],
    ),
    (
        "ask_user",
        "Coding-agent interactive user prompt tool",
        &[loom_ext::abi::TOOL_REGISTER],
    ),
    (
        "delegate",
        "Coding-agent subagent delegation tools",
        &[loom_ext::abi::TOOL_REGISTER],
    ),
    (
        "skill",
        "Coding-agent skill invocation tool",
        &[loom_ext::abi::TOOL_REGISTER],
    ),
    (
        "tool_search",
        "Coding-agent deferred tool search",
        &[loom_ext::abi::TOOL_REGISTER],
    ),
    (
        "mcp",
        "Coding-agent MCP integration tools and command",
        &[
            loom_ext::abi::TOOL_REGISTER,
            loom_ext::abi::COMMAND_REGISTER,
        ],
    ),
    (
        "compaction",
        "Coding-agent context compaction middleware",
        &[loom_ext::abi::MIDDLEWARE_REGISTER],
    ),
];

/// Native ABI representation of a coding-agent built-in extension.
#[derive(Debug, Clone)]
pub struct CodingBuiltinExtension {
    id: &'static str,
    description: &'static str,
    requires: Vec<String>,
}

impl CodingBuiltinExtension {
    pub fn new(id: &'static str, description: &'static str, requires: &[&str]) -> Self {
        Self {
            id,
            description,
            requires: requires.iter().map(|cap| (*cap).to_string()).collect(),
        }
    }
}

#[async_trait]
impl NativeExtension for CodingBuiltinExtension {
    fn id(&self) -> &str {
        self.id
    }

    fn origin(&self) -> ExtensionOrigin {
        ExtensionOrigin::Builtin
    }

    fn manifest(&self) -> AbiManifest {
        AbiManifest {
            id: self.id.to_string(),
            name: self.id.to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            api_version: ABI_API_VERSION,
            runtime: Some(NATIVE_RUNTIME_KIND.to_string()),
            runtime_config: Value::Object(Map::new()),
            entry: None,
            description: Some(self.description.to_string()),
            requires: self.requires.clone(),
            optional_requires: Vec::new(),
            depends_on: Vec::new(),
            config_schema: None,
            sha256: None,
            ..AbiManifest::default()
        }
    }

    fn build_contributions(
        &self,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        Ok(ExtensionContribution::new(
            self.id,
            ExtensionOrigin::Builtin,
        ))
    }
}

/// Builds a [`StaticRustAdapter`] registering all coding-agent built-in
/// extensions (with a stub `"plan"` entry only for metadata-only inspection;
/// live sessions pass a real [`PlanExtension`] via [`coding_builtin_adapter_with_plan`]).
pub fn coding_builtin_adapter() -> StaticRustAdapter {
    let adapter = StaticRustAdapter::new();
    for &(id, description, requires) in CODING_BUILTIN_SPECS {
        adapter.register(Arc::new(CodingBuiltinExtension::new(
            id,
            description,
            requires,
        )));
    }
    adapter
}

/// Builds a [`StaticRustAdapter`] registering coding-agent built-in metadata
/// plus the genuine [`PlanExtension`] when enabled.
pub fn coding_builtin_adapter_with_plan(
    plan: Option<(PlanModeState, BuiltinDisableSet)>,
) -> (StaticRustAdapter, Option<Arc<PlanExtension>>) {
    let adapter = coding_builtin_adapter();
    let plan_ext = plan.map(|(state, disabled)| {
        let ext = Arc::new(PlanExtension::new(state, disabled));
        adapter.register(ext.clone());
        ext
    });
    (adapter, plan_ext)
}
