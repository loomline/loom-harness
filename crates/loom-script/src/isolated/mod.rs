//! Per-extension isolated Lua runtime adapter implementing
//! [`loom_ext::abi::RuntimeAdapter`].
//!
//! Each extension executes in its own dedicated OS thread and `mlua::Lua` VM
//! with zero shared mutable Lua globals across extensions. All host mutations
//! flow through [`HostServiceRouter`].

mod adapters;
mod bridge;
mod bridge_ctx;
mod custom_points;
mod discovery;
mod generation;
mod hook_parse;
mod hooks;
mod hooks_extra;
mod lua_api;
mod lua_resources;
mod rpc;
mod stream;
mod vm;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{HookDispatchKind, HookPoint, LoomError};
use loom_ext::abi::{
    ABI_API_VERSION, AbiExecutionScope, AdapterGeneration, AdapterPreview, COMPACTION_REGISTER,
    CONTEXT_READ, CallLease, CapabilityGrant, ExtensionContribution, ExtensionContributionSet,
    ExtensionLoadError, ExtensionLoadSpec, ExtensionOrigin, HookContribution, HostCapabilities,
    HostServiceRouter, MiddlewareKind, NamedMiddleware, PROMPT_MODIFY, ProviderContribution,
    ResourceContribution, RichCommandSpec, RpcMethodContribution, RuntimeAdapter,
    RuntimeSupportMatrix, ServiceCall, ServiceError, ToolContribution,
};
use serde_json::Value as JsonValue;

use crate::DEFAULT_CALLBACK_TIMEOUT;
use crate::isolated::adapters::{
    IsolatedCommand, IsolatedMiddleware, IsolatedProvider, IsolatedResourceDiscoveryHook,
    IsolatedSessionMutationHandler, IsolatedTool,
};
use crate::isolated::hooks::{IsolatedHook, IsolatedHookEntry};
use crate::isolated::hooks_extra::{hook_points_for_kind, primary_hook_point};
use crate::isolated::lua_api::{
    IsolatedLifecycleKind, IsolatedMiddlewarePoint, IsolatedRegistration,
    IsolatedSessionMutationKind, IsolatedToolSpec,
};
use crate::isolated::rpc::IsolatedRpcHandler;
use crate::isolated::vm::IsolatedVm;

pub use discovery::{
    LuaDiscoveryResult, discover_lua_specs, discover_lua_specs_in_dirs,
    discover_lua_specs_in_dirs_with_satisfied_deps, discover_lua_specs_with_satisfied_deps,
};
pub use generation::LuaAdapterGeneration;
pub(crate) use lua_api::reg_err;

const RUNTIME_KIND: &str = "lua";
const DEFAULT_ENTRY: &str = "main.lua";

/// Side-effect-free router used during [`RuntimeAdapter::preview`].
struct PreviewRouter;

#[async_trait]
impl HostServiceRouter for PreviewRouter {
    async fn invoke(&self, call: ServiceCall) -> Result<JsonValue, ServiceError> {
        Err(ServiceError::ScopeDenied {
            capability: format!("{}:{}", call.service, call.method),
            reason: "host service calls are disabled during preview".to_string(),
        })
    }

    fn supports_service(&self, _service: &str) -> bool {
        false
    }

    fn service_names(&self) -> Vec<String> {
        Vec::new()
    }
}

#[derive(Clone)]
enum RetainedItem {
    Tool(IsolatedToolSpec),
    Hook(IsolatedHookEntry),
    SessionMutation {
        kind: IsolatedSessionMutationKind,
        event_name: String,
        callback_key: String,
    },
    ResourceDiscovery {
        event_name: String,
        callback_key: String,
    },
    Middleware {
        id: String,
        callbacks: Vec<(IsolatedMiddlewarePoint, String)>,
    },
    Provider {
        name: String,
        callback_key: String,
        catalog_models: Vec<JsonValue>,
    },
    RpcMethod {
        method: String,
        required_capability: Option<String>,
        callback_key: String,
    },
    CustomPoint {
        point: String,
        callback_key: String,
        registration: loom_core::HookRegistration,
    },
}

pub(super) struct LoadedVmHandlers {
    pub(super) extension_id: String,
    origin: ExtensionOrigin,
    pub(super) vm: IsolatedVm,
    pub(super) lifecycle: Vec<(IsolatedLifecycleKind, String, String)>,
    pub(super) bus: Vec<(String, String)>,
    retained: Vec<RetainedItem>,
    static_commands: Vec<(RichCommandSpec, String, Option<String>)>,
    static_resources: Vec<ResourceContribution>,
    static_subagents: Vec<JsonValue>,
    static_tool_groups: Vec<loom_ext::abi::ToolGroupContribution>,
    static_prompt_sections: Vec<loom_ext::abi::PromptSectionContribution>,
    static_mcp_servers: Vec<loom_ext::abi::McpServerContribution>,
    static_custom_slots: Vec<(String, JsonValue)>,
    allow_context_read: bool,
    allow_prompt_modify: bool,
}

impl LoadedVmHandlers {
    pub(super) fn build_contribution(
        &self,
        bound_scope: AbiExecutionScope,
    ) -> ExtensionContribution {
        self.build_contribution_with_lease(bound_scope, None)
    }

    pub(super) fn build_contribution_with_lease(
        &self,
        bound_scope: AbiExecutionScope,
        bound_lease: Option<CallLease>,
    ) -> ExtensionContribution {
        let mut contribution = ExtensionContribution::new(&self.extension_id, self.origin.clone());
        for item in &self.retained {
            match item {
                RetainedItem::Tool(spec) => {
                    contribution.tools.push(ToolContribution::new(
                        self.origin.clone(),
                        Arc::new(IsolatedTool::new(
                            self.vm.clone(),
                            spec.clone(),
                            bound_scope.clone(),
                            bound_lease.clone(),
                        )),
                    ));
                }
                RetainedItem::Hook(entry) => {
                    let points = hook_points_for_kind(
                        entry.kind,
                        self.allow_context_read,
                        self.allow_prompt_modify,
                    );
                    let registration = if let Some(point) = primary_hook_point(entry.kind) {
                        entry.registration.clone().with_point(point)
                    } else {
                        entry.registration.clone().with_notify_only()
                    };
                    contribution.hooks.push(HookContribution::new(
                        Arc::new(IsolatedHook::new(
                            self.vm.clone(),
                            vec![entry.clone()],
                            bound_scope.clone(),
                            bound_lease.clone(),
                        )),
                        registration,
                        points,
                    ));
                }
                RetainedItem::SessionMutation {
                    kind,
                    event_name,
                    callback_key,
                } => {
                    contribution.session_mutations.push((
                        self.extension_id.clone(),
                        Arc::new(IsolatedSessionMutationHandler::new(
                            self.vm.clone(),
                            *kind,
                            event_name.clone(),
                            callback_key.clone(),
                            Some(bound_scope.clone()),
                            bound_lease.clone(),
                        )),
                    ));
                }
                RetainedItem::ResourceDiscovery {
                    event_name,
                    callback_key,
                } => {
                    contribution.resource_discovery_hooks.push(Arc::new(
                        IsolatedResourceDiscoveryHook::new(
                            self.vm.clone(),
                            event_name.clone(),
                            callback_key.clone(),
                            Some(bound_scope.clone()),
                            bound_lease.clone(),
                        ),
                    ));
                }
                RetainedItem::Middleware { id, callbacks } => {
                    let points = callbacks.iter().map(|(point, _)| point.to_core());
                    contribution.middlewares.push(NamedMiddleware::for_points(
                        id.clone(),
                        points,
                        Arc::new(IsolatedMiddleware::new(
                            self.vm.clone(),
                            id.clone(),
                            callbacks.clone(),
                            bound_scope.clone(),
                            bound_lease.clone(),
                        )),
                    ));
                }
                RetainedItem::Provider {
                    name,
                    callback_key,
                    catalog_models,
                } => {
                    contribution.providers.push(
                        ProviderContribution::new(
                            name.clone(),
                            Arc::new(IsolatedProvider::new(
                                self.vm.clone(),
                                name.clone(),
                                callback_key.clone(),
                                bound_scope.clone(),
                                bound_lease.clone(),
                            )),
                        )
                        .with_catalog_models(catalog_models.clone()),
                    );
                }
                RetainedItem::RpcMethod {
                    method,
                    required_capability,
                    callback_key,
                } => {
                    contribution.rpc_methods.push(RpcMethodContribution::new(
                        self.extension_id.clone(),
                        method.clone(),
                        required_capability.clone(),
                        Arc::new(IsolatedRpcHandler::new(
                            self.vm.clone(),
                            self.extension_id.clone(),
                            method.clone(),
                            required_capability.clone(),
                            callback_key.clone(),
                        )),
                    ));
                }
                RetainedItem::CustomPoint {
                    point,
                    callback_key,
                    registration,
                } => {
                    contribution
                        .custom_points
                        .push(loom_ext::abi::CustomPointContribution::new(
                            point.clone(),
                            registration.clone(),
                            Arc::new(custom_points::IsolatedCustomPointHandler::new(
                                self.vm.clone(),
                                point.clone(),
                                callback_key.clone(),
                                Some(bound_scope.clone()),
                                bound_lease.clone(),
                            )),
                        ));
                }
            }
        }
        contribution.commands = self
            .static_commands
            .iter()
            .map(|(spec, callback_key, complete_callback_key)| {
                Arc::new(IsolatedCommand::new(
                    self.vm.clone(),
                    spec.clone(),
                    callback_key.clone(),
                    complete_callback_key.clone(),
                    bound_lease.clone(),
                )) as Arc<dyn loom_ext::abi::AbiCommand>
            })
            .collect();
        contribution.resources = self.static_resources.clone();
        contribution.subagents = self.static_subagents.clone();
        contribution.tool_groups = self.static_tool_groups.clone();
        contribution.prompt_sections = self.static_prompt_sections.clone();
        contribution.mcp_servers = self.static_mcp_servers.clone();
        for (slot, value) in &self.static_custom_slots {
            contribution.push_custom_slot(slot.clone(), value.clone());
        }
        contribution
    }
}

/// [`RuntimeAdapter`] running each Lua extension in its own isolated VM.
#[derive(Clone)]
pub struct LuaRuntimeAdapter {
    callback_timeout: Duration,
    model_catalog: Option<JsonValue>,
    runtime_handle: Option<tokio::runtime::Handle>,
}

impl Default for LuaRuntimeAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl LuaRuntimeAdapter {
    pub fn new() -> Self {
        Self {
            callback_timeout: DEFAULT_CALLBACK_TIMEOUT,
            model_catalog: None,
            runtime_handle: None,
        }
    }

    pub fn with_callback_timeout(mut self, timeout: Duration) -> Self {
        self.callback_timeout = timeout;
        self
    }

    pub fn with_model_catalog(mut self, catalog: JsonValue) -> Self {
        self.model_catalog = Some(catalog);
        self
    }

    pub fn with_runtime_handle(mut self, handle: tokio::runtime::Handle) -> Self {
        self.runtime_handle = Some(handle);
        self
    }

    async fn load_one(
        &self,
        generation: u64,
        spec: &ExtensionLoadSpec,
        host_capabilities: &BTreeSet<String>,
        router: Arc<dyn HostServiceRouter>,
        load_scope: Option<&AbiExecutionScope>,
        setup_lease: Option<CallLease>,
    ) -> Result<(ExtensionContribution, LoadedVmHandlers), ExtensionLoadError> {
        if let Some(runtime) = spec.manifest.runtime.as_deref()
            && runtime != RUNTIME_KIND
        {
            return Err(ExtensionLoadError::new(
                &spec.id,
                RUNTIME_KIND,
                format!("unsupported runtime `{runtime}` for lua adapter"),
            ));
        }
        if let Err(err) = spec.manifest.check_api_version(ABI_API_VERSION) {
            return Err(ExtensionLoadError::new(&spec.id, RUNTIME_KIND, err.message));
        }
        for req in &spec.manifest.requires {
            if !host_capabilities.contains(req) {
                return Err(ExtensionLoadError::new(
                    &spec.id,
                    RUNTIME_KIND,
                    format!("missing requirement: {req}"),
                ));
            }
            if let Some(consented) = &spec.consented_capabilities
                && !consented.contains(req)
            {
                return Err(ExtensionLoadError::new(
                    &spec.id,
                    RUNTIME_KIND,
                    format!("capability not consented: {req}"),
                ));
            }
        }
        let mut cap_set = loom_ext::abi::CapabilitySet::new();
        for token in host_capabilities {
            let _ = cap_set.insert(token);
        }
        let host_caps = HostCapabilities::from_set(cap_set);
        let mut effective_tokens: Vec<&str> =
            spec.manifest.requires.iter().map(String::as_str).collect();
        for opt in &spec.manifest.optional_requires {
            let host_allows = host_capabilities.contains(opt);
            let consent_allows = spec
                .consented_capabilities
                .as_ref()
                .is_none_or(|consented| consented.contains(opt));
            if host_allows && consent_allows {
                effective_tokens.push(opt.as_str());
            }
        }
        let grant = CapabilityGrant::from_requirements(effective_tokens, &host_caps)
            .map_err(|e| ExtensionLoadError::new(&spec.id, RUNTIME_KIND, e.message))?;
        let allow_context_read = grant.contains(CONTEXT_READ);
        let allow_prompt_modify = grant.contains(PROMPT_MODIFY);

        let (entry_path, script) = read_entry_source(spec)
            .map_err(|msg| ExtensionLoadError::new(&spec.id, RUNTIME_KIND, msg))?;

        let vm = IsolatedVm::spawn(
            spec.id.clone(),
            generation,
            spec.root_dir.clone(),
            spec.config.clone(),
            grant,
            self.model_catalog.clone(),
            self.callback_timeout,
            router,
            self.runtime_handle.clone(),
        )
        .map_err(|msg| ExtensionLoadError::new(&spec.id, RUNTIME_KIND, msg))?;

        let scope = match load_scope {
            Some(host_scope) => {
                let mut s = host_scope.clone();
                if s.workspace.is_none()
                    && let Some(dir) = &spec.root_dir
                {
                    s = s.with_workspace(dir.clone());
                }
                s
            }
            None => match &spec.root_dir {
                Some(dir) => AbiExecutionScope::root(&spec.id).with_workspace(dir.clone()),
                None => AbiExecutionScope::root(&spec.id),
            },
        };
        let outcome = vm
            .execute_script(
                entry_path,
                script,
                scope.clone(),
                setup_lease,
                vm.child_cancel(),
            )
            .await
            .map_err(|msg| ExtensionLoadError::new(&spec.id, RUNTIME_KIND, msg))?;

        if let Some(error) = outcome.error {
            vm.shutdown(Duration::from_millis(50)).await;
            return Err(ExtensionLoadError::new(&spec.id, RUNTIME_KIND, error));
        }

        let mut retained = Vec::new();
        let mut lifecycle = Vec::new();
        let mut bus = Vec::new();
        let mut static_commands: Vec<(RichCommandSpec, String, Option<String>)> = Vec::new();
        let mut static_resources = Vec::new();
        let mut static_subagents = Vec::new();
        let mut static_tool_groups = Vec::new();
        let mut static_prompt_sections = Vec::new();
        let mut static_mcp_servers = Vec::new();
        let mut static_custom_slots = Vec::new();

        for reg in outcome.registrations {
            match reg {
                IsolatedRegistration::Tool(tool_spec) => {
                    retained.push(RetainedItem::Tool(tool_spec));
                }
                IsolatedRegistration::Hook {
                    kind,
                    event_name,
                    callback_key,
                    registration,
                } => {
                    retained.push(RetainedItem::Hook(IsolatedHookEntry {
                        kind,
                        event_name,
                        callback_key,
                        registration,
                    }));
                }
                IsolatedRegistration::SessionMutation {
                    kind,
                    event_name,
                    callback_key,
                } => {
                    retained.push(RetainedItem::SessionMutation {
                        kind,
                        event_name,
                        callback_key,
                    });
                }
                IsolatedRegistration::ResourceDiscovery {
                    event_name,
                    callback_key,
                } => {
                    retained.push(RetainedItem::ResourceDiscovery {
                        event_name,
                        callback_key,
                    });
                }
                IsolatedRegistration::Lifecycle {
                    kind,
                    event_name,
                    callback_key,
                } => {
                    lifecycle.push((kind, event_name, callback_key));
                }
                IsolatedRegistration::Bus {
                    topic,
                    callback_key,
                } => {
                    bus.push((topic, callback_key));
                }
                IsolatedRegistration::Middleware { id, callbacks } => {
                    retained.push(RetainedItem::Middleware { id, callbacks });
                }
                IsolatedRegistration::Provider {
                    name,
                    callback_key,
                    catalog_models,
                } => {
                    retained.push(RetainedItem::Provider {
                        name,
                        callback_key,
                        catalog_models,
                    });
                }
                IsolatedRegistration::Command {
                    spec: cmd_spec,
                    callback_key,
                    complete_callback_key,
                } => {
                    static_commands.push((cmd_spec, callback_key, complete_callback_key));
                }
                IsolatedRegistration::Resource {
                    kind,
                    name,
                    content,
                    metadata,
                } => {
                    static_resources.push(ResourceContribution {
                        kind,
                        name,
                        path: None,
                        content: Some(content),
                        metadata,
                    });
                }
                IsolatedRegistration::Subagent(value) => {
                    static_subagents.push(value);
                }
                IsolatedRegistration::ToolGroup(group) => {
                    static_tool_groups.push(group);
                }
                IsolatedRegistration::PromptSection(section) => {
                    static_prompt_sections.push(section);
                }
                IsolatedRegistration::McpServer(server) => {
                    static_mcp_servers.push(server);
                }
                IsolatedRegistration::RpcMethod {
                    method,
                    required_capability,
                    callback_key,
                } => {
                    retained.push(RetainedItem::RpcMethod {
                        method,
                        required_capability,
                        callback_key,
                    });
                }
                IsolatedRegistration::CustomSlot { slot, value } => {
                    static_custom_slots.push((slot, value));
                }
                IsolatedRegistration::CustomPoint {
                    point,
                    callback_key,
                    registration,
                } => {
                    retained.push(RetainedItem::CustomPoint {
                        point,
                        callback_key,
                        registration,
                    });
                }
            }
        }

        let handlers = LoadedVmHandlers {
            extension_id: spec.id.clone(),
            origin: spec.origin.clone(),
            vm,
            lifecycle,
            bus,
            retained,
            static_commands,
            static_resources,
            static_subagents,
            static_tool_groups,
            static_prompt_sections,
            static_mcp_servers,
            static_custom_slots,
            allow_context_read,
            allow_prompt_modify,
        };
        let contribution = handlers.build_contribution(scope);
        if let Err(error) = contribution.validate() {
            handlers.vm.shutdown(Duration::from_millis(50)).await;
            return Err(ExtensionLoadError::new(
                &spec.id,
                RUNTIME_KIND,
                error.message,
            ));
        }

        Ok((contribution, handlers))
    }
}

pub(crate) fn lua_support_matrix() -> RuntimeSupportMatrix {
    let mut supported_hooks: BTreeSet<HookPoint> = [
        HookPoint::InputTransform,
        HookPoint::InputClaim,
        HookPoint::ContextTransform,
        HookPoint::ModelConvert,
        HookPoint::ModelRequest,
        HookPoint::ModelResponse,
        HookPoint::ToolBefore,
        HookPoint::ToolAfter,
        HookPoint::TurnEnd,
        HookPoint::RunBeforeSettle,
        HookPoint::CompactBefore,
        HookPoint::CompactSummary,
        HookPoint::PromptAssemble,
        HookPoint::ContextInject,
        HookPoint::ToolLoadout,
        HookPoint::ModelSelect,
        HookPoint::ModelThinking,
        HookPoint::ModelHeaders,
    ]
    .into_iter()
    .collect();
    for point in HookPoint::ALL {
        if matches!(point.dispatch_kind(), HookDispatchKind::Notify) {
            supported_hooks.insert(*point);
        }
    }
    RuntimeSupportMatrix {
        supported_hooks,
        supported_middlewares: [MiddlewareKind::ModelCall, MiddlewareKind::ToolCall]
            .into_iter()
            .collect(),
        supports_providers: true,
        supports_resources: true,
        supports_subagents: true,
        supports_session_mutations: true,
        supports_rpc_methods: true,
        supports_compaction_handler: false,
        supports_mcp_servers: true,
        supports_custom_points: true,
        unsupported_capabilities: [COMPACTION_REGISTER.to_string()].into_iter().collect(),
    }
}

#[async_trait]
impl RuntimeAdapter for LuaRuntimeAdapter {
    fn runtime_kind(&self) -> &str {
        RUNTIME_KIND
    }

    fn support_matrix(&self) -> RuntimeSupportMatrix {
        lua_support_matrix()
    }

    async fn preview(
        &self,
        specs: &[ExtensionLoadSpec],
        host_capabilities: &BTreeSet<String>,
    ) -> Result<AdapterPreview, LoomError> {
        let router: Arc<dyn HostServiceRouter> = Arc::new(PreviewRouter);
        let mut preview = AdapterPreview::default();
        for spec in specs {
            match self
                .load_one(0, spec, host_capabilities, Arc::clone(&router), None, None)
                .await
            {
                Ok((contribution, _vm)) => {
                    preview.contributions.push(contribution);
                }
                Err(error) => {
                    preview.load_errors.push(error);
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

impl LuaRuntimeAdapter {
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
        let mut vms = Vec::new();
        for spec in specs {
            let setup_lease = setup_leases.and_then(|map| map.get(&spec.id).cloned());
            match self
                .load_one(
                    generation,
                    spec,
                    host_capabilities,
                    Arc::clone(&router),
                    load_scope,
                    setup_lease,
                )
                .await
            {
                Ok((contribution, handlers)) => {
                    contributions.push(contribution);
                    vms.push(handlers);
                }
                Err(error) => {
                    load_errors.push(error);
                }
            }
        }
        Ok(Box::new(LuaAdapterGeneration::new(
            generation,
            contributions,
            load_errors,
            vms,
        )))
    }
}

fn read_entry_source(spec: &ExtensionLoadSpec) -> Result<(String, String), String> {
    let root = spec
        .root_dir
        .as_ref()
        .ok_or_else(|| "extension load spec is missing `root_dir`".to_string())?;
    let entry_rel = spec.manifest.entry.as_deref().unwrap_or(DEFAULT_ENTRY);
    let rel_path = Path::new(entry_rel);
    if rel_path.is_absolute() {
        return Err(format!("entry path `{entry_rel}` must be relative"));
    }
    for component in rel_path.components() {
        match component {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "entry path `{entry_rel}` must not escape extension root"
                ));
            }
        }
    }
    let full_path = root.join(rel_path);
    let meta = std::fs::symlink_metadata(&full_path)
        .map_err(|e| format!("failed to stat entry `{}`: {e}", full_path.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "entry path `{}` must not be a symlink",
            full_path.display()
        ));
    }
    let canonical_root = root
        .canonicalize()
        .map_err(|e| format!("failed to resolve extension root `{}`: {e}", root.display()))?;
    let canonical_entry = full_path
        .canonicalize()
        .map_err(|e| format!("failed to resolve entry `{}`: {e}", full_path.display()))?;
    if !canonical_entry.starts_with(&canonical_root) {
        return Err(format!("entry path `{entry_rel}` escapes extension root"));
    }
    let script = std::fs::read_to_string(&canonical_entry)
        .map_err(|e| format!("failed to read entry `{}`: {e}", full_path.display()))?;
    Ok((full_path.display().to_string(), script))
}
