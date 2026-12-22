//! Microkernel extension ABI registration for coding-agent built-ins.
//!
//! Exposes coding-agent's built-in extension metadata through
//! [`StaticRustAdapter`] using explicit [`ExtensionOrigin::Builtin`] origins
//! rather than string-prefix conventions, and exposes coding-agent plan mode
//! as a host [`ServiceHandler`] plus [`InputAdmissionPredicate`].

use std::sync::Arc;

use async_trait::async_trait;
use loom_core::LoomError;
use loom_ext::abi::{
    ABI_API_VERSION, AbiExecutionScope, AbiManifest, ExtensionContribution, ExtensionOrigin,
    HostServiceRouter, InputAdmissionPredicate, InputRefusal, InputRequest, ServiceCall,
    ServiceError, ServiceHandler, TransientRefusal,
};
use loom_ext_host::static_adapter::NATIVE_RUNTIME_KIND;
use loom_ext_host::{NativeExtension, StaticRustAdapter};
use loom_runtime::session::SessionPlanState;
use serde_json::{Map, Value, json};

use crate::host::CodingPlanState;
use crate::permission::PlanModeState;

/// Service name registered for coding-agent plan mode control and inspection.
pub const CODING_PLAN_SERVICE: &str = "coding.plan";

/// Capability token required to read plan mode status via [`CodingPlanService`].
pub const CODING_PLAN_READ_CAP: &str = "plan:read";

/// Capability token required to toggle plan mode via [`CodingPlanService`].
pub const CODING_PLAN_WRITE_CAP: &str = "plan:write";

/// Refusal code emitted by [`CodingPlanInputPredicate`] when plan mode is active.
pub const PLAN_MODE_ACTIVE_CODE: &str = "plan_mode_active";

const CODING_BUILTIN_SPECS: &[(&str, &str, &[&str])] = &[
    (
        "context",
        "Coding-agent instruction file context hook",
        &[loom_ext::abi::HOOK_REGISTER],
    ),
    (
        "plan",
        "Coding-agent plan mode tools and prompt hook",
        &[loom_ext::abi::TOOL_REGISTER, loom_ext::abi::HOOK_REGISTER],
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
/// extensions with explicit [`ExtensionOrigin::Builtin`] provenance.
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

/// Host input-admission predicate that defers extension-initiated input while
/// coding-agent plan mode is active.
///
/// The refusal is transient so callers can retry with the same idempotency key
/// after plan mode exits.
#[derive(Clone)]
pub struct CodingPlanInputPredicate {
    plan: Arc<dyn SessionPlanState>,
}

impl CodingPlanInputPredicate {
    pub fn new(plan: Arc<dyn SessionPlanState>) -> Self {
        Self { plan }
    }

    pub fn from_plan_mode(plan: PlanModeState) -> Self {
        Self::new(Arc::new(CodingPlanState::new(plan)))
    }
}

impl InputAdmissionPredicate for CodingPlanInputPredicate {
    fn check(
        &self,
        _scope: &AbiExecutionScope,
        _request: &InputRequest,
    ) -> Result<(), InputRefusal> {
        if self.plan.is_active() {
            return Err(InputRefusal::Transient(TransientRefusal::Host {
                code: PLAN_MODE_ACTIVE_CODE.to_string(),
                message: "extension input is deferred while plan mode is active".to_string(),
            }));
        }
        Ok(())
    }
}

/// Host service exposing coding-agent plan mode under `"coding.plan"`.
///
/// Supports `"status"` (`plan:read`) and `"set_active"` (`plan:write`).
#[derive(Clone)]
pub struct CodingPlanService {
    plan: Arc<dyn SessionPlanState>,
}

impl CodingPlanService {
    pub fn new(plan: Arc<dyn SessionPlanState>) -> Self {
        Self { plan }
    }

    pub fn from_plan_mode(plan: PlanModeState) -> Self {
        Self::new(Arc::new(CodingPlanState::new(plan)))
    }
}

#[async_trait]
impl ServiceHandler for CodingPlanService {
    fn service_name(&self) -> &str {
        CODING_PLAN_SERVICE
    }

    fn required_capability(&self, method: &str) -> Option<&str> {
        match method {
            "status" => Some(CODING_PLAN_READ_CAP),
            "set_active" => Some(CODING_PLAN_WRITE_CAP),
            _ => None,
        }
    }

    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        match call.method.as_str() {
            "status" => Ok(json!({
                "active": self.plan.is_active(),
                "contents": self.plan.contents(),
            })),
            "set_active" => {
                let active = call
                    .params
                    .get("active")
                    .and_then(Value::as_bool)
                    .ok_or_else(|| {
                        ServiceError::InvalidParams(
                            "coding.plan.set_active requires boolean `active`".to_string(),
                        )
                    })?;
                self.plan
                    .set_active(active)
                    .map_err(|err| ServiceError::InvalidParams(err.message))?;
                Ok(json!({ "active": self.plan.is_active() }))
            }
            other => Err(ServiceError::NotFound(format!(
                "unknown {CODING_PLAN_SERVICE} method `{other}`"
            ))),
        }
    }
}
