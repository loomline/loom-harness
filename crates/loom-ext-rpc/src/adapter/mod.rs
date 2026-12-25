//! Async Tokio [`RuntimeAdapter`] implementation for out-of-process JSON-RPC
//! extensions.

pub mod config;
mod contributions;
mod contributions_hooks;
mod contributions_middleware;
pub mod protocol;
mod resources;
mod transport;
mod transport_io;
mod transport_loops;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{ErrorKind, ErrorPhase, HookPoint, LoomError};
use loom_ext::abi::{
    ABI_API_VERSION, AbiExecutionScope, AdapterGeneration, AdapterPreview, BusEnvelope,
    COMPACTION_REGISTER, CallLease, ExtensionContribution, ExtensionContributionSet,
    ExtensionLoadError, ExtensionLoadSpec, HOOK_REGISTER, HookContribution, HostServiceRouter,
    LifecycleEvent, MiddlewareKind, NamedMiddleware, PROVIDER_REGISTER, RpcMethodContribution,
    RuntimeAdapter, RuntimeSupportMatrix, SUBAGENT_REGISTER, ServiceCall, ServiceError,
    ToolContribution,
};
use serde_json::json;

pub use config::{
    DEFAULT_ABI_REQUEST_TIMEOUT_MS, DEFAULT_ABI_STARTUP_TIMEOUT_MS, RpcLaunchSpec, RpcLimitsConfig,
    UNSUPPORTED_RPC_CAPABILITIES,
};
pub use protocol::{
    AbiCommandCallParams, AbiCommandDescriptor, AbiInitializeParams, AbiInitializeResult,
    AbiToolCallParams, HookCallParams, HookDecisionResponse, MAX_RPC_VIRTUAL_RESOURCE_BYTES,
    MAX_RPC_VIRTUAL_RESOURCE_ENTRIES, MiddlewareDescriptor, MiddlewareModelCallParams,
    MiddlewareModelCallResponse, MiddlewareToolCallParams, RpcMethodDescriptor, RpcResourceKind,
    RpcResourceSpec, SUPPORTED_RPC_HOOKS, SUPPORTED_RPC_MIDDLEWARE_POINTS, ServiceInvokeParams,
};

use config::validate_and_negotiate;
use contributions::{
    RpcAbiCommand, RpcAbiHook, RpcAbiMiddleware, RpcAbiServiceHandler, RpcAbiTool,
};
use resources::{RpcResourceDiscoveryHook, check_resource_capability};
use transport::RpcAsyncTransport;

/// Runtime identifier matched against `AbiManifest::runtime`.
pub const RPC_RUNTIME_KIND: &str = "rpc";

/// Preview-only router that denies every `service/invoke` call so preview
/// handshakes remain side-effect-free.
struct PreviewDenyRouter;

#[async_trait]
impl HostServiceRouter for PreviewDenyRouter {
    async fn invoke(&self, call: ServiceCall) -> Result<serde_json::Value, ServiceError> {
        Err(ServiceError::CapabilityDenied {
            capability: format!("preview:{}:{}", call.service, call.method),
        })
    }

    fn supports_service(&self, _service: &str) -> bool {
        false
    }

    fn service_names(&self) -> Vec<String> {
        Vec::new()
    }
}

fn rpc_hook_point(name: &str) -> Option<HookPoint> {
    match name {
        "before_tool_call" => Some(HookPoint::ToolBefore),
        "after_tool_call" => Some(HookPoint::ToolAfter),
        "on_system_prompt" => Some(HookPoint::PromptAssemble),
        "transform_context" => Some(HookPoint::ContextTransform),
        "before_provider_request" => Some(HookPoint::ModelRequest),
        "model_select" => Some(HookPoint::ModelSelect),
        "tool_loadout" => Some(HookPoint::ToolLoadout),
        "provider_headers" => Some(HookPoint::ModelHeaders),
        "on_turn_end" => Some(HookPoint::TurnEnd),
        _ => None,
    }
}

struct LoadedRpcExtension {
    extension_id: String,
    origin: loom_ext::abi::ExtensionOrigin,
    transport: RpcAsyncTransport,
    bus_topics: BTreeSet<String>,
    tools: Vec<Arc<RpcAbiTool>>,
    commands: Vec<Arc<RpcAbiCommand>>,
    hook: Option<(BTreeSet<HookPoint>, Arc<RpcAbiHook>)>,
    resource_discovery_hook: Option<Arc<RpcResourceDiscoveryHook>>,
    middlewares: Vec<(String, Arc<RpcAbiMiddleware>)>,
    base_contribution: ExtensionContribution,
}

/// Active generation owned by [`RpcRuntimeAdapter`].
pub struct RpcAdapterGeneration {
    generation: u64,
    contributions: ExtensionContributionSet,
    load_errors: Vec<ExtensionLoadError>,
    extensions: Vec<LoadedRpcExtension>,
}

#[async_trait]
impl AdapterGeneration for RpcAdapterGeneration {
    fn generation(&self) -> u64 {
        self.generation
    }

    fn contributions(&self) -> &ExtensionContributionSet {
        &self.contributions
    }

    fn load_errors(&self) -> &[ExtensionLoadError] {
        &self.load_errors
    }

    fn set_active_scope(&self, scope: AbiExecutionScope) {
        for ext in &self.extensions {
            ext.transport.set_active_scope(scope.clone());
        }
    }

    fn scoped_contributions(&self, scope: AbiExecutionScope) -> ExtensionContributionSet {
        self.build_scoped_contributions(scope, None, None)
    }

    fn with_call_lease(
        &self,
        scope: AbiExecutionScope,
        lease: CallLease,
    ) -> ExtensionContributionSet {
        self.build_scoped_contributions(scope, Some(lease), None)
    }

    fn with_call_leases(
        &self,
        scope: AbiExecutionScope,
        leases: &BTreeMap<String, CallLease>,
    ) -> ExtensionContributionSet {
        self.build_scoped_contributions(scope, None, Some(leases))
    }

    async fn dispatch_lifecycle(
        &self,
        event: LifecycleEvent,
        scope: AbiExecutionScope,
    ) -> Result<(), LoomError> {
        let mut first_error = None;
        for ext in &self.extensions {
            ext.transport.set_active_scope(scope.clone());
            let params = json!({
                "event": &event,
                "scope": &scope,
            });
            if let Err(error) = ext.transport.notify("lifecycle/notify", params).await
                && first_error.is_none()
            {
                first_error = Some(LoomError::new(
                    error.kind,
                    format!(
                        "RPC extension `{}` lifecycle/notify failed: {}",
                        ext.extension_id, error.message
                    ),
                ));
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    async fn dispatch_bus(&self, envelope: BusEnvelope) -> Result<(), LoomError> {
        let mut first_error = None;
        for ext in &self.extensions {
            if !matches_bus_topic(&ext.bus_topics, &envelope.topic) {
                continue;
            }
            ext.transport.set_active_scope(envelope.scope.clone());
            let params = match serde_json::to_value(&envelope) {
                Ok(value) => value,
                Err(error) => {
                    if first_error.is_none() {
                        first_error = Some(LoomError::new(
                            ErrorKind::Internal,
                            format!("failed to serialize bus envelope: {error}"),
                        ));
                    }
                    continue;
                }
            };
            if let Err(error) = ext.transport.notify("bus/deliver", params).await
                && first_error.is_none()
            {
                first_error = Some(LoomError::new(
                    error.kind,
                    format!(
                        "RPC extension `{}` bus/deliver failed: {}",
                        ext.extension_id, error.message
                    ),
                ));
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    async fn shutdown(&self, grace: Duration) -> Result<(), LoomError> {
        let futures = self
            .extensions
            .iter()
            .map(|ext| ext.transport.shutdown(grace));
        let results = futures::future::join_all(futures).await;
        for result in results {
            result?;
        }
        Ok(())
    }
}

impl RpcAdapterGeneration {
    fn build_scoped_contributions(
        &self,
        scope: AbiExecutionScope,
        single_lease: Option<CallLease>,
        per_ext_leases: Option<&BTreeMap<String, CallLease>>,
    ) -> ExtensionContributionSet {
        let mut set = ExtensionContributionSet::new();
        for ext in &self.extensions {
            let lease = per_ext_leases
                .and_then(|map| map.get(&ext.extension_id).cloned())
                .or_else(|| single_lease.clone());
            let mut contribution =
                ExtensionContribution::new(ext.extension_id.clone(), ext.origin.clone());
            for tool in &ext.tools {
                contribution.tools.push(ToolContribution::new(
                    ext.origin.clone(),
                    Arc::new(tool.with_scope_and_lease(scope.clone(), lease.clone())),
                ));
            }
            if let Some((points, hook)) = &ext.hook {
                contribution.hooks.push(HookContribution::for_points(
                    points.iter().copied(),
                    Arc::new(hook.with_scope_and_lease(scope.clone(), lease.clone())),
                ));
            }
            for (id, mw) in &ext.middlewares {
                contribution.middlewares.push(NamedMiddleware::new(
                    id.clone(),
                    Arc::new(mw.with_scope_and_lease(scope.clone(), lease.clone())),
                ));
            }
            contribution.commands = ext
                .commands
                .iter()
                .map(|cmd| {
                    Arc::new(cmd.with_lease(lease.clone())) as Arc<dyn loom_ext::abi::AbiCommand>
                })
                .collect();
            contribution.providers = ext.base_contribution.providers.clone();
            contribution.resources = ext.base_contribution.resources.clone();
            contribution.subagents = ext.base_contribution.subagents.clone();
            contribution.rpc_methods = ext.base_contribution.rpc_methods.clone();
            contribution.session_mutations = ext.base_contribution.session_mutations.clone();
            if let Some(discovery_hook) = &ext.resource_discovery_hook {
                contribution.resource_discovery_hooks.push(Arc::new(
                    discovery_hook.with_scope_and_lease(scope.clone(), lease.clone()),
                ));
            }
            contribution.custom_slots = ext.base_contribution.custom_slots.clone();
            set.push(contribution);
        }
        set
    }
}

fn matches_bus_topic(topics: &BTreeSet<String>, topic: &str) -> bool {
    topics.contains("*") || topics.contains(topic)
}

/// Unified async [`RuntimeAdapter`] for out-of-process JSON-RPC extensions.
#[derive(Debug, Clone)]
pub struct RpcRuntimeAdapter {
    default_scope: AbiExecutionScope,
    workspace: Option<PathBuf>,
}

impl Default for RpcRuntimeAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl RpcRuntimeAdapter {
    pub fn new() -> Self {
        Self {
            default_scope: AbiExecutionScope::root("default"),
            workspace: None,
        }
    }

    pub fn with_default_scope(mut self, scope: AbiExecutionScope) -> Self {
        self.default_scope = scope;
        self
    }

    pub fn with_workspace(mut self, workspace: impl Into<PathBuf>) -> Self {
        self.workspace = Some(workspace.into());
        self
    }

    fn effective_scope(&self, spec: &ExtensionLoadSpec) -> AbiExecutionScope {
        let mut scope = self.default_scope.clone();
        if scope.workspace.is_none() {
            scope.workspace = self.workspace.clone().or_else(|| spec.root_dir.clone());
        }
        scope
    }

    fn workspace_string(&self, spec: &ExtensionLoadSpec, launch: &RpcLaunchSpec) -> String {
        let path = self
            .workspace
            .clone()
            .or_else(|| launch.resolve_cwd(spec.root_dir.as_deref()))
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."));
        let text = path.to_string_lossy().into_owned();
        if text.is_empty() {
            ".".to_string()
        } else {
            text
        }
    }

    async fn initialize_one(
        &self,
        generation: u64,
        spec: &ExtensionLoadSpec,
        host_capabilities: &BTreeSet<String>,
        router: Arc<dyn HostServiceRouter>,
        preview: bool,
    ) -> Result<LoadedRpcExtension, LoomError> {
        let (launch, granted) = validate_and_negotiate(spec, host_capabilities)?;
        let scope = self.effective_scope(spec);
        let workspace = self.workspace_string(spec, &launch);
        let transport = RpcAsyncTransport::spawn(
            spec.id.clone(),
            generation,
            &launch,
            spec.root_dir.as_deref(),
            scope.clone(),
            router,
        )?;

        let init_result = async {
            let init_params = AbiInitializeParams {
                protocol_version: crate::protocol::RPC_PROTOCOL_VERSION,
                api_version: ABI_API_VERSION,
                extension_id: spec.id.clone(),
                generation,
                capabilities: granted.iter().cloned().collect(),
                config: spec.config.clone(),
                workspace,
                scope: scope.clone(),
                preview,
            };
            let params_value = serde_json::to_value(&init_params).map_err(|error| {
                LoomError::new(
                    ErrorKind::Internal,
                    format!("failed to serialize initialize params: {error}"),
                )
            })?;
            let response = transport
                .request(
                    "initialize",
                    params_value,
                    transport.startup_timeout(),
                    None,
                    None,
                )
                .await?;
            let parsed: AbiInitializeResult =
                serde_json::from_value(response).map_err(|error| {
                    LoomError::new(
                        ErrorKind::Upstream,
                        format!(
                            "RPC extension `{}` returned invalid initialize result: {error}",
                            spec.id
                        ),
                    )
                    .with_phase(ErrorPhase::Protocol)
                })?;
            parsed.validate(&spec.id, &granted)?;
            let loaded = build_contribution(spec, &transport, &granted, parsed)?;
            loaded.base_contribution.validate()?;
            Ok::<_, LoomError>(loaded)
        }
        .await;

        match init_result {
            Ok(loaded) => Ok(loaded),
            Err(error) => {
                let _ = transport.shutdown(launch.limits.shutdown_grace()).await;
                Err(error)
            }
        }
    }
}

fn build_contribution(
    spec: &ExtensionLoadSpec,
    transport: &RpcAsyncTransport,
    granted: &BTreeSet<String>,
    init: AbiInitializeResult,
) -> Result<LoadedRpcExtension, LoomError> {
    let mut contribution = ExtensionContribution::new(spec.id.clone(), spec.origin.clone());
    let mut tools = Vec::new();
    for descriptor in init.tools {
        let tool = Arc::new(
            RpcAbiTool::from_descriptor(descriptor, transport.clone(), None).map_err(|msg| {
                LoomError::new(
                    ErrorKind::Upstream,
                    format!("RPC extension `{}` invalid tool descriptor: {msg}", spec.id),
                )
                .with_phase(ErrorPhase::Protocol)
            })?,
        );
        contribution
            .tools
            .push(ToolContribution::new(spec.origin.clone(), tool.clone()));
        tools.push(tool);
    }
    let mut commands = Vec::new();
    for descriptor in init.commands {
        let command = Arc::new(RpcAbiCommand::new(
            transport.clone(),
            descriptor.to_rich_spec(),
        ));
        contribution.commands.push(command.clone());
        commands.push(command);
    }
    if !init.hooks.is_empty() && !granted.contains(HOOK_REGISTER) {
        return Err(LoomError::new(
            ErrorKind::Permission,
            format!(
                "RPC extension `{}` missing capability: {HOOK_REGISTER}",
                spec.id
            ),
        ));
    }
    let mut core_hooks = BTreeSet::new();
    let mut hook_points = BTreeSet::new();
    let mut has_resource_discovery = false;
    for hook_name in init.hooks {
        if hook_name == "resource_discovery" {
            has_resource_discovery = true;
        } else {
            if let Some(point) = rpc_hook_point(&hook_name) {
                hook_points.insert(point);
            }
            core_hooks.insert(hook_name);
        }
    }
    let hook = if !core_hooks.is_empty() {
        let hook = Arc::new(RpcAbiHook::new(transport.clone(), core_hooks, None));
        contribution.hooks.push(HookContribution::for_points(
            hook_points.iter().copied(),
            hook.clone(),
        ));
        Some((hook_points, hook))
    } else {
        None
    };
    let resource_discovery_hook = if has_resource_discovery {
        let discovery = Arc::new(RpcResourceDiscoveryHook::new(transport.clone(), None));
        contribution
            .resource_discovery_hooks
            .push(discovery.clone());
        Some(discovery)
    } else {
        None
    };
    let mut middlewares = Vec::new();
    for descriptor in init.middlewares {
        let id = descriptor.id().to_string();
        let middleware = Arc::new(RpcAbiMiddleware::new(id.clone(), transport.clone(), None));
        contribution
            .middlewares
            .push(NamedMiddleware::new(id.clone(), middleware.clone()));
        middlewares.push((id, middleware));
    }
    for resource in init.resources {
        check_resource_capability(&spec.id, resource.kind, granted)?;
        let decoded = resource.into_contribution().map_err(|msg| {
            LoomError::new(
                ErrorKind::Upstream,
                format!(
                    "RPC extension `{}` invalid resource descriptor: {msg}",
                    spec.id
                ),
            )
            .with_phase(ErrorPhase::Protocol)
        })?;
        contribution.resources.push(decoded);
    }
    for rpc_method in init.rpc_methods {
        let handler = RpcAbiServiceHandler::new(
            spec.id.clone(),
            rpc_method.method.clone(),
            rpc_method.required_capability.clone(),
            transport.clone(),
        );
        contribution.rpc_methods.push(RpcMethodContribution::new(
            spec.id.clone(),
            rpc_method.method,
            rpc_method.required_capability,
            Arc::new(handler),
        ));
    }
    for (slot, values) in init.custom_slots {
        for value in values {
            contribution.push_custom_slot(slot.clone(), value);
        }
    }
    let bus_topics: BTreeSet<String> = init.bus_topics.into_iter().collect();
    Ok(LoadedRpcExtension {
        extension_id: spec.id.clone(),
        origin: spec.origin.clone(),
        transport: transport.clone(),
        bus_topics,
        tools,
        commands,
        hook,
        resource_discovery_hook,
        middlewares,
        base_contribution: contribution,
    })
}

#[async_trait]
impl RuntimeAdapter for RpcRuntimeAdapter {
    fn runtime_kind(&self) -> &str {
        RPC_RUNTIME_KIND
    }

    fn support_matrix(&self) -> RuntimeSupportMatrix {
        RuntimeSupportMatrix {
            supported_hooks: SUPPORTED_RPC_HOOKS
                .iter()
                .filter_map(|name| rpc_hook_point(name))
                .collect(),
            supported_middlewares: [MiddlewareKind::ModelCall, MiddlewareKind::ToolCall]
                .into_iter()
                .collect(),
            supports_providers: false,
            supports_resources: true,
            supports_subagents: false,
            supports_session_mutations: false,
            supports_rpc_methods: true,
            supports_compaction_handler: false,
            unsupported_capabilities: [
                PROVIDER_REGISTER.to_string(),
                SUBAGENT_REGISTER.to_string(),
                COMPACTION_REGISTER.to_string(),
            ]
            .into_iter()
            .collect(),
        }
    }

    async fn preview(
        &self,
        specs: &[ExtensionLoadSpec],
        host_capabilities: &BTreeSet<String>,
    ) -> Result<AdapterPreview, LoomError> {
        let mut preview = AdapterPreview::default();
        let deny_router: Arc<dyn HostServiceRouter> = Arc::new(PreviewDenyRouter);
        for spec in specs {
            match self
                .initialize_one(0, spec, host_capabilities, Arc::clone(&deny_router), true)
                .await
            {
                Ok(loaded) => {
                    let grace = RpcLaunchSpec::from_load_spec(spec)
                        .map(|launch| launch.limits.shutdown_grace())
                        .unwrap_or(crate::process::DEFAULT_SHUTDOWN_GRACE);
                    let _ = loaded.transport.shutdown(grace).await;
                    preview.contributions.push(loaded.base_contribution);
                }
                Err(error) => {
                    preview.load_errors.push(ExtensionLoadError::new(
                        spec.id.clone(),
                        RPC_RUNTIME_KIND,
                        error.message,
                    ));
                }
            }
        }
        Ok(preview)
    }

    async fn load_generation(
        &self,
        generation: u64,
        specs: &[ExtensionLoadSpec],
        host_capabilities: &BTreeSet<String>,
        router: Arc<dyn HostServiceRouter>,
    ) -> Result<Box<dyn AdapterGeneration>, LoomError> {
        let mut contributions = ExtensionContributionSet::new();
        let mut load_errors = Vec::new();
        let mut extensions = Vec::new();
        for spec in specs {
            match self
                .initialize_one(
                    generation,
                    spec,
                    host_capabilities,
                    Arc::clone(&router),
                    false,
                )
                .await
            {
                Ok(loaded) => {
                    contributions.push(loaded.base_contribution.clone());
                    extensions.push(loaded);
                }
                Err(error) => {
                    load_errors.push(ExtensionLoadError::new(
                        spec.id.clone(),
                        RPC_RUNTIME_KIND,
                        error.message,
                    ));
                }
            }
        }
        Ok(Box::new(RpcAdapterGeneration {
            generation,
            contributions,
            load_errors,
            extensions,
        }))
    }
}
