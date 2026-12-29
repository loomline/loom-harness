//! Central host-service dispatch gate enforcing generation staleness,
//! per-extension capability grants, scope policies, provenance stamping, and
//! `ui://` resource authority ownership in one place across all runtimes.

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use loom_ext::abi::{
    ARTIFACTS_READ, ARTIFACTS_WRITE, AbiExecutionScope, AgentKind, BOARD_READ, BOARD_WRITE,
    HostServiceRouter, MODEL_CONTROL, MODEL_READ, SERVICE_ARTIFACTS, SERVICE_BOARD,
    SERVICE_MODEL_CONTROL, SERVICE_SESSION_CONTROL, SERVICE_SUBAGENT, SERVICE_TASKS, SERVICE_TIMER,
    SERVICE_TOOL_CATALOG, SERVICE_TOOL_CONTROL, SESSION_HANDOFF, SUBAGENT_CONTROL, ScopePolicy,
    ServiceCall, ServiceError, ServiceHandler, TASKS_READ, TASKS_WRITE, TIMER_SCHEDULE,
    TOOLS_CONTROL, TOOLS_READ,
};
use loom_ui_contract::parse_ui_resource_uri;
use serde_json::{Map, Value};

use crate::lease::CallLeaseRegistry;

/// Resolver mapping an execution scope to its fail-closed [`ScopePolicy`].
pub type ScopePolicyResolver = Arc<dyn Fn(&AbiExecutionScope) -> ScopePolicy + Send + Sync>;

struct RouterGenerationState {
    generation: u64,
    extension_grants: HashMap<String, BTreeSet<String>>,
    staged: Option<(u64, HashMap<String, BTreeSet<String>>)>,
}

/// Default scope policy: root is unrestricted; subagent and unknown custom
/// agent kinds fail closed to [`ScopePolicy::subagent_default`].
fn default_scope_policy(scope: &AbiExecutionScope) -> ScopePolicy {
    match scope.agent_kind {
        AgentKind::Root => ScopePolicy::root_unrestricted(),
        AgentKind::Subagent | AgentKind::Custom(_) => ScopePolicy::subagent_default(),
    }
}

/// Single central [`HostServiceRouter`] shared by all runtime adapters.
pub struct ScopedServiceRouter {
    generation: AtomicU64,
    state: RwLock<RouterGenerationState>,
    services: RwLock<HashMap<String, Arc<dyn ServiceHandler>>>,
    scope_policy_resolver: RwLock<ScopePolicyResolver>,
    leases: Arc<CallLeaseRegistry>,
    require_call_leases: AtomicBool,
}

impl ScopedServiceRouter {
    pub fn new() -> Self {
        Self {
            generation: AtomicU64::new(0),
            state: RwLock::new(RouterGenerationState {
                generation: 0,
                extension_grants: HashMap::new(),
                staged: None,
            }),
            services: RwLock::new(HashMap::new()),
            scope_policy_resolver: RwLock::new(Arc::new(default_scope_policy)),
            leases: Arc::new(CallLeaseRegistry::new()),
            require_call_leases: AtomicBool::new(false),
        }
    }

    pub fn leases(&self) -> &Arc<CallLeaseRegistry> {
        &self.leases
    }

    pub fn set_require_call_leases(&self, required: bool) {
        self.require_call_leases.store(required, Ordering::Release);
    }

    pub fn requires_call_leases(&self) -> bool {
        self.require_call_leases.load(Ordering::Acquire)
    }

    pub fn current_generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Atomically commits `generation` and its effective per-extension
    /// capability grants, clearing any staged candidate generation.
    pub fn sync_generation(
        &self,
        generation: u64,
        extension_grants: HashMap<String, BTreeSet<String>>,
    ) {
        let mut state = self.state.write().expect("router state lock poisoned");
        state.generation = generation;
        state.extension_grants = extension_grants;
        state.staged = None;
        self.generation.store(generation, Ordering::Release);
    }

    /// Stages candidate generation grants while keeping the active generation
    /// live and callable until commit or rollback.
    pub fn stage_generation(
        &self,
        generation: u64,
        extension_grants: HashMap<String, BTreeSet<String>>,
    ) {
        let mut state = self.state.write().expect("router state lock poisoned");
        state.staged = Some((generation, extension_grants));
    }

    /// Drops any staged candidate generation without modifying the active one.
    pub fn rollback_staged_generation(&self) -> Option<u64> {
        let mut state = self.state.write().expect("router state lock poisoned");
        state.staged.take().map(|(staged_gen, _)| staged_gen)
    }

    /// Registers a standard or host-defined custom named service handler.
    pub fn register_service(&self, handler: Arc<dyn ServiceHandler>) {
        let name = handler.service_name().to_string();
        self.services
            .write()
            .expect("router services lock poisoned")
            .insert(name, handler);
    }

    /// Unregisters a service handler by name.
    pub fn remove_service(&self, name: &str) -> Option<Arc<dyn ServiceHandler>> {
        self.services
            .write()
            .expect("router services lock poisoned")
            .remove(name)
    }

    /// Replaces the scope-policy resolver used on every gated service call.
    pub fn set_scope_policy_resolver(&self, resolver: ScopePolicyResolver) {
        *self
            .scope_policy_resolver
            .write()
            .expect("router resolver lock poisoned") = resolver;
    }

    /// Returns whether `extension_id` holds `capability` in the active generation.
    pub fn has_grant(&self, extension_id: &str, capability: &str) -> bool {
        self.state
            .read()
            .expect("router state lock poisoned")
            .extension_grants
            .get(extension_id)
            .is_some_and(|grants| grants.contains(capability))
    }

    /// Checks whether `scope`'s [`ScopePolicy`] permits `capability`.
    pub fn check_scope_policy(
        &self,
        scope: &AbiExecutionScope,
        capability: &str,
    ) -> Result<(), ServiceError> {
        let policy = {
            let resolver = self
                .scope_policy_resolver
                .read()
                .expect("router resolver lock poisoned");
            (resolver)(scope)
        };
        if !policy.is_allowed(capability) {
            return Err(ServiceError::ScopeDenied {
                capability: capability.to_string(),
                reason: format!(
                    "scope {:?} denies capability `{capability}`",
                    scope.agent_kind
                ),
            });
        }
        Ok(())
    }

    /// Authoritative provenance stamping for content/input writes.
    fn stamp_provenance(call: &mut ServiceCall) -> Result<(), ServiceError> {
        let needs_stamp = (call.service == loom_ext::abi::SERVICE_SESSION_LOG
            && call.method == "append_content")
            || (call.service == loom_ext::abi::SERVICE_INPUT_ADMISSION
                && call.method == "request_input");
        if !needs_stamp {
            return Ok(());
        }
        let Some(params_obj) = call.params.as_object_mut() else {
            return Err(ServiceError::InvalidParams(format!(
                "{}.{} requires a JSON object params payload",
                call.service, call.method
            )));
        };
        let source = format!("extension:{}", call.extension_id);
        overwrite_provenance_field(params_obj, &source);
        if call.service == loom_ext::abi::SERVICE_SESSION_LOG
            && call.method == "append_content"
            && let Some(payload_obj) = params_obj.get_mut("payload").and_then(Value::as_object_mut)
        {
            overwrite_provenance_field(payload_obj, &source);
        }
        Ok(())
    }

    /// Central `ui://` resource authority ownership enforcement.
    fn verify_ui_resource_ownership(call: &ServiceCall) -> Result<(), ServiceError> {
        if call.service != loom_ext::abi::SERVICE_UI
            || !matches!(
                call.method.as_str(),
                "declare_resource"
                    | "withdraw_resource"
                    | "send_resource_message"
                    | "take_resource_messages"
            )
        {
            return Ok(());
        }
        let uri = if call.method == "declare_resource" {
            call.params
                .get("uri")
                .or_else(|| call.params.get("declaration").and_then(|d| d.get("uri")))
                .and_then(Value::as_str)
        } else {
            call.params.get("uri").and_then(Value::as_str)
        };
        let Some(uri) = uri else {
            return Err(ServiceError::InvalidParams(format!(
                "ui.{} requires a string `uri` field",
                call.method
            )));
        };
        let (authority, _path) = parse_ui_resource_uri(uri).map_err(|err| {
            ServiceError::InvalidParams(format!("invalid ui resource uri: {err}"))
        })?;
        if authority != call.extension_id {
            return Err(ServiceError::OwnershipViolation(format!(
                "extension `{}` cannot {} ui resource owned by `{authority}`",
                call.extension_id, call.method
            )));
        }
        if call.method == "declare_resource"
            && let Some(declared_ext) = call
                .params
                .get("extension")
                .or_else(|| {
                    call.params
                        .get("declaration")
                        .and_then(|d| d.get("extension"))
                })
                .and_then(Value::as_str)
            && declared_ext != call.extension_id
        {
            return Err(ServiceError::OwnershipViolation(format!(
                "extension `{}` cannot declare ui resource claiming extension `{declared_ext}`",
                call.extension_id
            )));
        }
        Ok(())
    }
}

impl Default for ScopedServiceRouter {
    fn default() -> Self {
        Self::new()
    }
}

/// Central capability requirements for collaboration, subagent, timer,
/// artifact, and session handoff calls.
///
/// Enforced at the router so custom/fake handlers cannot accidentally bypass
/// capability checks or subagent scope denials.
fn canonical_required_capability(service: &str, method: &str) -> Option<&'static str> {
    match (service, method) {
        (SERVICE_SUBAGENT, _) => Some(SUBAGENT_CONTROL),
        (SERVICE_TASKS, "stop" | "cancel" | "send_input") => Some(TASKS_WRITE),
        (SERVICE_TASKS, _) => Some(TASKS_READ),
        (SERVICE_BOARD, "read" | "list" | "posts_for_member" | "get_cursor" | "adjacency") => {
            Some(BOARD_READ)
        }
        (SERVICE_BOARD, "post" | "set_cursor" | "register_group" | "register_member") => {
            Some(BOARD_WRITE)
        }
        (SERVICE_TIMER, _) => Some(TIMER_SCHEDULE),
        (SERVICE_ARTIFACTS, "put") => Some(ARTIFACTS_WRITE),
        (SERVICE_ARTIFACTS, "get" | "list" | "read" | "history") => Some(ARTIFACTS_READ),
        (SERVICE_SESSION_CONTROL, "handoff") => Some(SESSION_HANDOFF),
        (SERVICE_TOOL_CATALOG, _) => Some(TOOLS_READ),
        (SERVICE_TOOL_CONTROL, _) => Some(TOOLS_CONTROL),
        (SERVICE_MODEL_CONTROL, "set_model" | "set_thinking_level") => Some(MODEL_CONTROL),
        (SERVICE_MODEL_CONTROL, _) => Some(MODEL_READ),
        _ => None,
    }
}

fn overwrite_provenance_field(target: &mut Map<String, Value>, source: &str) {
    let entry = target
        .entry("provenance".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !entry.is_object() {
        *entry = Value::Object(Map::new());
    }
    if let Some(prov) = entry.as_object_mut() {
        prov.insert("source".to_string(), Value::String(source.to_string()));
        prov.insert("trust".to_string(), Value::String("untrusted".to_string()));
    }
}

#[async_trait]
impl HostServiceRouter for ScopedServiceRouter {
    async fn invoke(&self, mut call: ServiceCall) -> Result<Value, ServiceError> {
        let handler = {
            let state = self.state.read().expect("router state lock poisoned");
            let active_grants = if call.generation == state.generation {
                &state.extension_grants
            } else if let Some((staged_gen, staged_grants)) = &state.staged
                && call.generation == *staged_gen
            {
                staged_grants
            } else {
                return Err(ServiceError::StaleGeneration {
                    expected: state.generation,
                    actual: call.generation,
                });
            };
            if call.cancel.is_cancelled() {
                return Err(ServiceError::Cancelled);
            }
            if let Some(lease) = &call.lease {
                let claims = self
                    .leases
                    .validate(lease, &call.extension_id, call.generation)?;
                // Authoritative scope always comes from the host-minted lease.
                call.scope = claims.scope;
            } else if self.require_call_leases.load(Ordering::Acquire) {
                return Err(ServiceError::LeaseInvalid {
                    reason: "missing required call lease".to_string(),
                });
            }
            let handler = self
                .services
                .read()
                .expect("router services lock poisoned")
                .get(&call.service)
                .cloned()
                .ok_or_else(|| ServiceError::ServiceUnavailable {
                    service: call.service.clone(),
                })?;

            let required = canonical_required_capability(&call.service, &call.method)
                .or_else(|| handler.required_capability(&call.method));
            let Some(grants) = active_grants.get(&call.extension_id) else {
                let capability = required
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| format!("{}:{}", call.service, call.method));
                return Err(ServiceError::CapabilityDenied { capability });
            };
            if let Some(cap) = required {
                if !grants.contains(cap) {
                    return Err(ServiceError::CapabilityDenied {
                        capability: cap.to_string(),
                    });
                }
                self.check_scope_policy(&call.scope, cap)?;
            }
            handler
        };

        Self::stamp_provenance(&mut call)?;
        Self::verify_ui_resource_ownership(&call)?;

        handler.invoke(call).await
    }

    fn supports_service(&self, service: &str) -> bool {
        self.services
            .read()
            .expect("router services lock poisoned")
            .contains_key(service)
    }

    fn service_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .services
            .read()
            .expect("router services lock poisoned")
            .keys()
            .cloned()
            .collect();
        names.sort();
        names
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_core::CancellationToken;
    use serde_json::json;

    struct UncheckedTasksService;

    #[async_trait]
    impl ServiceHandler for UncheckedTasksService {
        fn service_name(&self) -> &str {
            SERVICE_TASKS
        }

        fn required_capability(&self, _method: &str) -> Option<&str> {
            None
        }

        async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
            Ok(json!({ "method": call.method }))
        }
    }

    #[tokio::test]
    async fn router_enforces_canonical_tasks_capabilities_even_when_handler_omits_them() {
        let router = ScopedServiceRouter::new();
        router.register_service(Arc::new(UncheckedTasksService));
        let mut grants = HashMap::new();
        grants.insert("no-cap".to_string(), BTreeSet::new());
        grants.insert(
            "read-only".to_string(),
            BTreeSet::from([TASKS_READ.to_string()]),
        );
        grants.insert(
            "read-write".to_string(),
            BTreeSet::from([TASKS_READ.to_string(), TASKS_WRITE.to_string()]),
        );
        router.sync_generation(1, grants);

        let invoke = |ext: &str, method: &str| {
            router.invoke(ServiceCall::new(
                ext,
                1,
                AbiExecutionScope::root("s1"),
                CancellationToken::new(),
                SERVICE_TASKS,
                method,
                json!({}),
            ))
        };

        assert!(matches!(
            invoke("no-cap", "list").await.unwrap_err(),
            ServiceError::CapabilityDenied { capability } if capability == TASKS_READ
        ));
        assert!(matches!(
            invoke("no-cap", "stop").await.unwrap_err(),
            ServiceError::CapabilityDenied { capability } if capability == TASKS_WRITE
        ));
        assert_eq!(invoke("read-only", "list").await.unwrap()["method"], "list");
        for method in ["stop", "cancel", "send_input"] {
            assert!(matches!(
                invoke("read-only", method).await.unwrap_err(),
                ServiceError::CapabilityDenied { capability } if capability == TASKS_WRITE
            ));
            assert_eq!(
                invoke("read-write", method).await.unwrap()["method"],
                method
            );
        }
    }

    struct UncheckedModelControlService;

    #[async_trait]
    impl ServiceHandler for UncheckedModelControlService {
        fn service_name(&self) -> &str {
            SERVICE_MODEL_CONTROL
        }

        fn required_capability(&self, _method: &str) -> Option<&str> {
            None
        }

        async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
            Ok(json!({ "method": call.method }))
        }
    }

    #[tokio::test]
    async fn router_enforces_canonical_model_control_capabilities_even_when_handler_omits_them() {
        let router = ScopedServiceRouter::new();
        router.register_service(Arc::new(UncheckedModelControlService));
        let mut grants = HashMap::new();
        grants.insert("no-cap".to_string(), BTreeSet::new());
        grants.insert(
            "read-only".to_string(),
            BTreeSet::from([MODEL_READ.to_string()]),
        );
        grants.insert(
            "control".to_string(),
            BTreeSet::from([MODEL_READ.to_string(), MODEL_CONTROL.to_string()]),
        );
        router.sync_generation(1, grants);

        let invoke = |ext: &str, method: &str| {
            router.invoke(ServiceCall::new(
                ext,
                1,
                AbiExecutionScope::root("s1"),
                CancellationToken::new(),
                SERVICE_MODEL_CONTROL,
                method,
                json!({}),
            ))
        };

        for method in [
            "get_model",
            "get_thinking_level",
            "get_context_usage",
            "list_models",
        ] {
            assert!(matches!(
                invoke("no-cap", method).await.unwrap_err(),
                ServiceError::CapabilityDenied { capability } if capability == MODEL_READ
            ));
            assert_eq!(invoke("read-only", method).await.unwrap()["method"], method);
        }
        for method in ["set_model", "set_thinking_level"] {
            assert!(matches!(
                invoke("read-only", method).await.unwrap_err(),
                ServiceError::CapabilityDenied { capability } if capability == MODEL_CONTROL
            ));
            assert_eq!(invoke("control", method).await.unwrap()["method"], method);
        }
    }
}
