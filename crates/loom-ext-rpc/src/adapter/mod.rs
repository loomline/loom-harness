//! Async Tokio [`RuntimeAdapter`] implementation for out-of-process JSON-RPC
//! extensions.

pub mod config;
mod contributions;
mod contributions_custom_points;
mod contributions_extra;
mod contributions_hooks;
mod contributions_hooks_extra;
mod contributions_middleware;
pub mod protocol;
mod resources;
mod transport;
mod transport_io;
mod transport_loops;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{ErrorKind, ErrorPhase, HookPoint, HookRegistration, LoomError, MiddlewarePoint};
use loom_ext::abi::{
    ABI_API_VERSION, AbiExecutionScope, AdapterGeneration, AdapterPreview, BusEnvelope, CallLease,
    ExtensionContribution, ExtensionContributionSet, ExtensionLoadError, ExtensionLoadSpec,
    HOOK_REGISTER, HookContribution, HostServiceRouter, LifecycleEvent, MiddlewareKind,
    NamedMiddleware, ProviderContribution, RpcMethodContribution, RuntimeAdapter,
    RuntimeSupportMatrix, ServiceCall, ServiceError, ToolContribution,
};
use serde_json::{Value, json};

pub use config::{
    DEFAULT_ABI_REQUEST_TIMEOUT_MS, DEFAULT_ABI_STARTUP_TIMEOUT_MS, RpcLaunchSpec, RpcLimitsConfig,
    UNSUPPORTED_RPC_CAPABILITIES,
};
pub use contributions_custom_points::CustomPointCallParams;
pub use protocol::{
    AbiCommandCallParams, AbiCommandCompleteParams, AbiCommandDescriptor, AbiInitializeParams,
    AbiInitializeResult, AbiToolCallParams, HookCallParams, HookDecisionResponse,
    MAX_RPC_VIRTUAL_RESOURCE_BYTES, MAX_RPC_VIRTUAL_RESOURCE_ENTRIES, MiddlewareCompactionParams,
    MiddlewareDescriptor, MiddlewareModelCallParams, MiddlewareModelCallResponse,
    MiddlewareSystemPromptParams, MiddlewareToolCallParams, RpcCustomPointDescriptor,
    RpcHookDescriptor, RpcMcpServerSpec, RpcMethodDescriptor, RpcProviderDescriptor,
    RpcResourceKind, RpcResourceSpec, SUPPORTED_RPC_HOOKS, SUPPORTED_RPC_MIDDLEWARE_POINTS,
    ServiceInvokeParams,
};

use config::validate_and_negotiate;
use contributions::{
    RpcAbiCommand, RpcAbiHook, RpcAbiMiddleware, RpcAbiServiceHandler, RpcAbiTool,
};
use contributions_custom_points::RpcAbiCustomPointHandler;
use contributions_extra::{RpcAbiCompactionHandler, RpcAbiProvider, RpcAbiSessionMutationHandler};
use contributions_hooks_extra::{hook_points_for_name, primary_hook_point_for_name};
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

struct LoadedRpcExtension {
    extension_id: String,
    origin: loom_ext::abi::ExtensionOrigin,
    transport: RpcAsyncTransport,
    bus_topics: BTreeSet<String>,
    tools: Vec<Arc<RpcAbiTool>>,
    commands: Vec<Arc<RpcAbiCommand>>,
    hooks: Vec<(HookRegistration, BTreeSet<HookPoint>, Arc<RpcAbiHook>)>,
    custom_points: Vec<(String, HookRegistration, Arc<RpcAbiCustomPointHandler>)>,
    resource_discovery_hook: Option<Arc<RpcResourceDiscoveryHook>>,
    middlewares: Vec<(String, BTreeSet<MiddlewarePoint>, Arc<RpcAbiMiddleware>)>,
    providers: Vec<(String, Vec<Value>, Arc<RpcAbiProvider>)>,
    session_mutation: Option<Arc<RpcAbiSessionMutationHandler>>,
    compaction_handler: Option<Arc<RpcAbiCompactionHandler>>,
    base_contribution: ExtensionContribution,
}

/// Active generation owned by [`RpcRuntimeAdapter`].
pub struct RpcAdapterGeneration {
    generation: u64,
    contributions: ExtensionContributionSet,
    load_errors: Vec<ExtensionLoadError>,
    extensions: Vec<LoadedRpcExtension>,
    generation_leases: Mutex<BTreeMap<String, CallLease>>,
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

    fn set_generation_leases(&self, leases: &BTreeMap<String, CallLease>) {
        *self
            .generation_leases
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = leases.clone();
    }

    async fn dispatch_lifecycle(
        &self,
        event: LifecycleEvent,
        scope: AbiExecutionScope,
    ) -> Result<(), LoomError> {
        self.dispatch_lifecycle_inner(event, scope, None).await
    }

    async fn dispatch_lifecycle_with_leases(
        &self,
        event: LifecycleEvent,
        scope: AbiExecutionScope,
        leases: &BTreeMap<String, CallLease>,
    ) -> Result<(), LoomError> {
        self.dispatch_lifecycle_inner(event, scope, Some(leases))
            .await
    }

    async fn dispatch_bus(&self, envelope: BusEnvelope) -> Result<(), LoomError> {
        self.dispatch_bus_inner(envelope, None).await
    }

    async fn dispatch_bus_with_leases(
        &self,
        envelope: BusEnvelope,
        leases: &BTreeMap<String, CallLease>,
    ) -> Result<(), LoomError> {
        self.dispatch_bus_inner(envelope, Some(leases)).await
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
    fn resolve_lease(
        &self,
        extension_id: &str,
        explicit: Option<&BTreeMap<String, CallLease>>,
    ) -> Option<CallLease> {
        if let Some(map) = explicit {
            return map.get(extension_id).cloned();
        }
        self.generation_leases
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(extension_id)
            .cloned()
    }

    async fn dispatch_lifecycle_inner(
        &self,
        event: LifecycleEvent,
        scope: AbiExecutionScope,
        leases: Option<&BTreeMap<String, CallLease>>,
    ) -> Result<(), LoomError> {
        let mut first_error = None;
        for ext in &self.extensions {
            let call_id = format!(
                "rpc-abi-lifecycle-{}-{}",
                ext.extension_id,
                ext.transport.next_call_id()
            );
            let lease = self.resolve_lease(&ext.extension_id, leases);
            ext.transport
                .record_notify_scope(&call_id, &scope, lease.as_ref());
            let mut params = json!({
                "call_id": call_id,
                "event": &event,
                "scope": &scope,
            });
            if let Some(lease) = lease
                && let Some(map) = params.as_object_mut()
                && let Ok(value) = serde_json::to_value(lease)
            {
                map.insert("call_lease".to_string(), value);
            }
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

    async fn dispatch_bus_inner(
        &self,
        envelope: BusEnvelope,
        leases: Option<&BTreeMap<String, CallLease>>,
    ) -> Result<(), LoomError> {
        let mut first_error = None;
        for ext in &self.extensions {
            if !matches_bus_topic(&ext.bus_topics, &envelope.topic) {
                continue;
            }
            let call_id = format!(
                "rpc-abi-bus-{}-{}",
                ext.extension_id,
                ext.transport.next_call_id()
            );
            let lease = self.resolve_lease(&ext.extension_id, leases);
            ext.transport
                .record_notify_scope(&call_id, &envelope.scope, lease.as_ref());
            let mut params = match serde_json::to_value(&envelope) {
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
            if let Some(map) = params.as_object_mut() {
                map.insert("call_id".to_string(), Value::String(call_id));
                if let Some(lease) = lease
                    && let Ok(value) = serde_json::to_value(lease)
                {
                    map.insert("call_lease".to_string(), value);
                }
            }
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
            contribution.tool_groups = ext.base_contribution.tool_groups.clone();
            contribution.prompt_sections = ext.base_contribution.prompt_sections.clone();
            contribution.mcp_servers = ext.base_contribution.mcp_servers.clone();
            for (registration, points, hook) in &ext.hooks {
                contribution.hooks.push(HookContribution::new(
                    Arc::new(hook.with_scope_and_lease(scope.clone(), lease.clone())),
                    registration.clone(),
                    points.iter().copied(),
                ));
            }
            for (point, registration, handler) in &ext.custom_points {
                contribution
                    .custom_points
                    .push(loom_ext::abi::CustomPointContribution::new(
                        point.clone(),
                        registration.clone(),
                        Arc::new(handler.with_scope_and_lease(scope.clone(), lease.clone())),
                    ));
            }
            for (id, points, mw) in &ext.middlewares {
                contribution.middlewares.push(NamedMiddleware::for_points(
                    id.clone(),
                    points.iter().copied(),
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
            for (name, catalog_models, provider) in &ext.providers {
                contribution.providers.push(
                    ProviderContribution::new(
                        name.clone(),
                        Arc::new(provider.with_scope_and_lease(scope.clone(), lease.clone())),
                    )
                    .with_catalog_models(catalog_models.clone()),
                );
            }
            contribution.resources = ext.base_contribution.resources.clone();
            contribution.subagents = ext.base_contribution.subagents.clone();
            contribution.rpc_methods = ext.base_contribution.rpc_methods.clone();
            if let Some(handler) = &ext.session_mutation {
                contribution.session_mutations.push((
                    ext.extension_id.clone(),
                    Arc::new(handler.with_scope_and_lease(scope.clone(), lease.clone())),
                ));
            }
            if let Some(discovery_hook) = &ext.resource_discovery_hook {
                contribution.resource_discovery_hooks.push(Arc::new(
                    discovery_hook.with_scope_and_lease(scope.clone(), lease.clone()),
                ));
            }
            if let Some(compaction) = &ext.compaction_handler {
                contribution.compaction_handler = Some(Arc::new(
                    compaction.with_scope_and_lease(scope.clone(), lease.clone()),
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

    fn effective_scope(
        &self,
        spec: &ExtensionLoadSpec,
        load_scope: Option<&AbiExecutionScope>,
    ) -> AbiExecutionScope {
        let mut scope = load_scope
            .cloned()
            .unwrap_or_else(|| self.default_scope.clone());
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

    #[allow(clippy::too_many_arguments)]
    async fn initialize_one(
        &self,
        generation: u64,
        spec: &ExtensionLoadSpec,
        host_capabilities: &BTreeSet<String>,
        router: Arc<dyn HostServiceRouter>,
        load_scope: Option<&AbiExecutionScope>,
        setup_lease: Option<CallLease>,
        preview: bool,
    ) -> Result<LoadedRpcExtension, LoomError> {
        let (launch, granted) = validate_and_negotiate(spec, host_capabilities)?;
        let scope = self.effective_scope(spec, load_scope);
        let workspace = self.workspace_string(spec, &launch);
        let transport = RpcAsyncTransport::spawn(
            spec.id.clone(),
            generation,
            &launch,
            spec.root_dir.as_deref(),
            router,
        )?;

        let init_result = async {
            let init_call_id = format!("rpc-abi-init-{}-{generation}", spec.id);
            let _scope_guard =
                transport.enter_call_scope(&init_call_id, &scope, setup_lease.as_ref());
            let init_params = AbiInitializeParams {
                protocol_version: crate::protocol::RPC_PROTOCOL_VERSION,
                api_version: ABI_API_VERSION,
                extension_id: spec.id.clone(),
                generation,
                call_id: Some(init_call_id.clone()),
                capabilities: granted.iter().cloned().collect(),
                config: spec.config.clone(),
                workspace,
                scope: scope.clone(),
                call_lease: setup_lease,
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
                    Some(&init_call_id),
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
            let loaded = build_contribution(spec, &transport, &granted, parsed, &scope)?;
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
    scope: &AbiExecutionScope,
) -> Result<LoadedRpcExtension, LoomError> {
    let mut contribution = ExtensionContribution::new(spec.id.clone(), spec.origin.clone());
    let mut tools = Vec::new();
    for descriptor in init.tools {
        let tool = Arc::new(
            RpcAbiTool::from_descriptor(descriptor, transport.clone(), scope.clone()).map_err(
                |msg| {
                    LoomError::new(
                        ErrorKind::Upstream,
                        format!("RPC extension `{}` invalid tool descriptor: {msg}", spec.id),
                    )
                    .with_phase(ErrorPhase::Protocol)
                },
            )?,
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
    if (!init.hooks.is_empty()
        || !init.custom_points.is_empty()
        || !init.session_mutations.is_empty())
        && !granted.contains(HOOK_REGISTER)
    {
        return Err(LoomError::new(
            ErrorKind::Permission,
            format!(
                "RPC extension `{}` missing capability: {HOOK_REGISTER}",
                spec.id
            ),
        ));
    }
    let mut hooks = Vec::new();
    let mut has_resource_discovery = false;
    for (index, descriptor) in init.hooks.into_iter().enumerate() {
        let hook_name = descriptor.point_name().to_string();
        if hook_name == "resource_discovery" {
            has_resource_discovery = true;
            continue;
        }
        let points = hook_points_for_name(
            &hook_name,
            granted.contains(loom_ext::abi::CONTEXT_READ),
            granted.contains(loom_ext::abi::PROMPT_MODIFY),
        );
        let mut registration = descriptor.to_registration(&spec.id, index);
        if let Some(primary) = primary_hook_point_for_name(&hook_name) {
            registration = registration.with_point(primary);
        } else if hook_name == "on_event" {
            registration = registration.with_notify_only();
        }
        let hook = Arc::new(RpcAbiHook::new(
            transport.clone(),
            BTreeSet::from([hook_name]),
            descriptor.handler_id().map(ToOwned::to_owned),
            scope.clone(),
        ));
        contribution.hooks.push(HookContribution::new(
            hook.clone(),
            registration.clone(),
            points.iter().copied(),
        ));
        hooks.push((registration, points, hook));
    }
    let mut custom_points = Vec::new();
    for (index, descriptor) in init.custom_points.into_iter().enumerate() {
        let point = descriptor.point_name().to_string();
        let registration = descriptor.to_registration(&spec.id, index);
        let handler = Arc::new(RpcAbiCustomPointHandler::new(
            transport.clone(),
            point.clone(),
            descriptor.handler_id().map(ToOwned::to_owned),
            None,
        ));
        contribution
            .custom_points
            .push(loom_ext::abi::CustomPointContribution::new(
                point.clone(),
                registration.clone(),
                handler.clone(),
            ));
        custom_points.push((point, registration, handler));
    }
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
        let points = descriptor.resolved_points();
        let middleware = Arc::new(RpcAbiMiddleware::new(
            id.clone(),
            transport.clone(),
            scope.clone(),
        ));
        contribution.middlewares.push(NamedMiddleware::for_points(
            id.clone(),
            points.iter().copied(),
            middleware.clone(),
        ));
        middlewares.push((id, points, middleware));
    }
    let mut providers = Vec::new();
    for provider_desc in init.providers {
        let provider = Arc::new(RpcAbiProvider::new(
            provider_desc.name.clone(),
            transport.clone(),
            scope.clone(),
        ));
        contribution.providers.push(
            ProviderContribution::new(provider_desc.name.clone(), provider.clone())
                .with_catalog_models(provider_desc.catalog_models.clone()),
        );
        providers.push((provider_desc.name, provider_desc.catalog_models, provider));
    }
    contribution.tool_groups = init.tool_groups;
    contribution.prompt_sections = init.prompt_sections;
    contribution.mcp_servers = init
        .mcp_servers
        .into_iter()
        .map(RpcMcpServerSpec::into_contribution)
        .collect();
    contribution.subagents = init.subagents;
    let session_mutation = if !init.session_mutations.is_empty() {
        let handler = Arc::new(RpcAbiSessionMutationHandler::new(transport.clone(), None));
        contribution
            .session_mutations
            .push((spec.id.clone(), handler.clone()));
        Some(handler)
    } else {
        None
    };
    let compaction_handler = if init.compaction_handler == Some(true) {
        let handler = Arc::new(RpcAbiCompactionHandler::new(transport.clone(), None));
        contribution.compaction_handler = Some(handler.clone());
        Some(handler)
    } else {
        None
    };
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
        hooks,
        custom_points,
        resource_discovery_hook,
        middlewares,
        providers,
        session_mutation,
        compaction_handler,
        base_contribution: contribution,
    })
}

#[async_trait]
impl RuntimeAdapter for RpcRuntimeAdapter {
    fn runtime_kind(&self) -> &str {
        RPC_RUNTIME_KIND
    }

    fn support_matrix(&self) -> RuntimeSupportMatrix {
        let mut supported_hooks = BTreeSet::new();
        for name in SUPPORTED_RPC_HOOKS {
            supported_hooks.extend(hook_points_for_name(name, true, true));
        }
        RuntimeSupportMatrix {
            supported_hooks,
            supported_middlewares: MiddlewareKind::ALL.iter().copied().collect(),
            supports_providers: true,
            supports_resources: true,
            supports_subagents: true,
            supports_session_mutations: true,
            supports_rpc_methods: true,
            supports_compaction_handler: true,
            supports_mcp_servers: true,
            supports_custom_points: true,
            unsupported_capabilities: BTreeSet::new(),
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
                .initialize_one(
                    0,
                    spec,
                    host_capabilities,
                    Arc::clone(&deny_router),
                    None,
                    None,
                    true,
                )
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
        self.load_generation_inner(generation, specs, host_capabilities, router, None, None)
            .await
    }

    async fn load_generation_with_scope(
        &self,
        generation: u64,
        specs: &[ExtensionLoadSpec],
        host_capabilities: &BTreeSet<String>,
        router: Arc<dyn HostServiceRouter>,
        scope: &AbiExecutionScope,
    ) -> Result<Box<dyn AdapterGeneration>, LoomError> {
        self.load_generation_inner(
            generation,
            specs,
            host_capabilities,
            router,
            Some(scope),
            None,
        )
        .await
    }

    async fn load_generation_with_leases(
        &self,
        generation: u64,
        specs: &[ExtensionLoadSpec],
        host_capabilities: &BTreeSet<String>,
        router: Arc<dyn HostServiceRouter>,
        scope: &AbiExecutionScope,
        leases: &BTreeMap<String, CallLease>,
    ) -> Result<Box<dyn AdapterGeneration>, LoomError> {
        self.load_generation_inner(
            generation,
            specs,
            host_capabilities,
            router,
            Some(scope),
            Some(leases),
        )
        .await
    }
}

impl RpcRuntimeAdapter {
    async fn load_generation_inner(
        &self,
        generation: u64,
        specs: &[ExtensionLoadSpec],
        host_capabilities: &BTreeSet<String>,
        router: Arc<dyn HostServiceRouter>,
        load_scope: Option<&AbiExecutionScope>,
        setup_leases: Option<&BTreeMap<String, CallLease>>,
    ) -> Result<Box<dyn AdapterGeneration>, LoomError> {
        let mut contributions = ExtensionContributionSet::new();
        let mut load_errors = Vec::new();
        let mut extensions = Vec::new();
        for spec in specs {
            let setup_lease = setup_leases.and_then(|map| map.get(&spec.id).cloned());
            match self
                .initialize_one(
                    generation,
                    spec,
                    host_capabilities,
                    Arc::clone(&router),
                    load_scope,
                    setup_lease,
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
            generation_leases: Mutex::new(BTreeMap::new()),
        }))
    }
}
