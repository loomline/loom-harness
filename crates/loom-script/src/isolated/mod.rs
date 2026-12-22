//! Per-extension isolated Lua runtime adapter implementing
//! [`loom_ext::abi::RuntimeAdapter`].
//!
//! Each extension executes in its own dedicated OS thread and `mlua::Lua` VM
//! with zero shared mutable Lua globals across extensions. All host mutations
//! flow through [`HostServiceRouter`].

mod adapters;
mod bridge;
mod bridge_ctx;
mod discovery;
mod hook_parse;
mod hooks;
mod lua_api;
mod stream;
mod vm;

use std::collections::BTreeSet;
use std::path::{Component, Path};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{CancellationToken, LoomError};
use loom_ext::abi::{
    ABI_API_VERSION, AbiExecutionScope, AdapterGeneration, AdapterPreview, BusEnvelope,
    CapabilityGrant, ExtensionContribution, ExtensionContributionSet, ExtensionLoadError,
    ExtensionLoadSpec, ExtensionOrigin, HostCapabilities, HostServiceRouter, LifecycleEvent,
    NamedMiddleware, ProviderContribution, ResourceContribution, RuntimeAdapter,
    SERVICE_INPUT_ADMISSION, ServiceCall, ServiceError, ToolContribution,
};
use serde_json::{Map, Value as JsonValue, json};

use crate::DEFAULT_CALLBACK_TIMEOUT;
use crate::convert::LuaReply;
use crate::isolated::adapters::{
    IsolatedCommand, IsolatedMiddleware, IsolatedProvider, IsolatedResourceDiscoveryHook,
    IsolatedSessionMutationHandler, IsolatedTool,
};
use crate::isolated::bridge::scope_to_lua_json;
use crate::isolated::hooks::{IsolatedHook, IsolatedHookEntry};
use crate::isolated::lua_api::{
    IsolatedLifecycleKind, IsolatedMiddlewarePoint, IsolatedRegistration,
    IsolatedSessionMutationKind, IsolatedToolSpec,
};
use crate::isolated::vm::IsolatedVm;

pub use discovery::{LuaDiscoveryResult, discover_lua_specs, discover_lua_specs_in_dirs};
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
}

struct LoadedVmHandlers {
    extension_id: String,
    origin: ExtensionOrigin,
    vm: IsolatedVm,
    lifecycle: Vec<(IsolatedLifecycleKind, String, String)>,
    bus: Vec<(String, String)>,
    retained: Vec<RetainedItem>,
    static_commands: Vec<Arc<dyn loom_ext::abi::AbiCommand>>,
    static_resources: Vec<ResourceContribution>,
    static_subagents: Vec<JsonValue>,
    static_custom_slots: Vec<(String, JsonValue)>,
}

impl LoadedVmHandlers {
    fn build_contribution(&self, bound_scope: Option<AbiExecutionScope>) -> ExtensionContribution {
        let mut contribution = ExtensionContribution::new(&self.extension_id, self.origin.clone());
        let mut hooks = Vec::new();
        for item in &self.retained {
            match item {
                RetainedItem::Tool(spec) => {
                    contribution.tools.push(ToolContribution::new(
                        self.origin.clone(),
                        Arc::new(IsolatedTool::new(
                            self.vm.clone(),
                            spec.clone(),
                            bound_scope.clone(),
                        )),
                    ));
                }
                RetainedItem::Hook(entry) => hooks.push(entry.clone()),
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
                            bound_scope.clone(),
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
                            bound_scope.clone(),
                        ),
                    ));
                }
                RetainedItem::Middleware { id, callbacks } => {
                    contribution.middlewares.push(NamedMiddleware::new(
                        id.clone(),
                        Arc::new(IsolatedMiddleware::new(
                            self.vm.clone(),
                            id.clone(),
                            callbacks.clone(),
                            bound_scope.clone(),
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
                            )),
                        )
                        .with_catalog_models(catalog_models.clone()),
                    );
                }
            }
        }
        if !hooks.is_empty() {
            contribution.hooks.push(Arc::new(IsolatedHook::new(
                self.vm.clone(),
                hooks,
                bound_scope,
            )));
        }
        contribution.commands = self.static_commands.clone();
        contribution.resources = self.static_resources.clone();
        contribution.subagents = self.static_subagents.clone();
        for (slot, value) in &self.static_custom_slots {
            contribution.push_custom_slot(slot.clone(), value.clone());
        }
        contribution
    }
}

/// Live generation managed by [`LuaRuntimeAdapter`].
pub struct LuaAdapterGeneration {
    generation: u64,
    contributions: ExtensionContributionSet,
    load_errors: Vec<ExtensionLoadError>,
    vms: Vec<LoadedVmHandlers>,
}

#[async_trait]
impl AdapterGeneration for LuaAdapterGeneration {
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
        for entry in &self.vms {
            entry.vm.set_active_scope(scope.clone());
        }
    }

    fn scoped_contributions(&self, scope: AbiExecutionScope) -> ExtensionContributionSet {
        let mut set = ExtensionContributionSet::new();
        for entry in &self.vms {
            set.push(entry.build_contribution(Some(scope.clone())));
        }
        set
    }

    fn take_runtime_errors(&self) -> Vec<ExtensionLoadError> {
        let mut errors = Vec::new();
        for entry in &self.vms {
            for message in entry.vm.take_runtime_errors() {
                errors.push(ExtensionLoadError::new(
                    &entry.extension_id,
                    RUNTIME_KIND,
                    message,
                ));
            }
        }
        errors
    }

    async fn dispatch_lifecycle(
        &self,
        event: LifecycleEvent,
        scope: AbiExecutionScope,
    ) -> Result<(), LoomError> {
        let (kind, base_payload) = lifecycle_to_payload(&event);
        let clear_ephemeral = matches!(
            event,
            LifecycleEvent::SessionStart {
                reason: loom_ext::abi::SessionStartReason::Switch,
                ..
            }
        );
        for entry in &self.vms {
            if clear_ephemeral {
                let _ = entry.vm.clear_ephemeral();
            }
            for (registered_kind, event_name, key) in &entry.lifecycle {
                if *registered_kind != kind {
                    continue;
                }
                let mut payload = base_payload.clone();
                if let JsonValue::Object(map) = &mut payload {
                    map.insert("type".to_string(), json!(event_name));
                    apply_scope_payload(map, &scope);
                }
                if kind == IsolatedLifecycleKind::ExtensionInputResult {
                    if let Err(error) = entry.vm.enqueue_invoke(key.clone(), payload, scope.clone())
                    {
                        entry
                            .vm
                            .record_error(format!("lifecycle:{event_name}: {error}"));
                    }
                    continue;
                }
                match entry
                    .vm
                    .invoke(
                        key.clone(),
                        payload,
                        scope.clone(),
                        CancellationToken::new(),
                    )
                    .await
                {
                    Ok(reply) if kind == IsolatedLifecycleKind::AgentSettled => {
                        if let Err(err) = forward_settled_continue(
                            entry,
                            &self.vms,
                            self.generation,
                            &scope,
                            reply,
                        )
                        .await
                        {
                            entry.vm.record_error(format!("hook:{event_name}: {err}"));
                        }
                    }
                    Ok(_) => {}
                    Err(error) => {
                        entry
                            .vm
                            .record_error(format!("lifecycle:{event_name}: {error}"));
                    }
                }
            }
        }
        Ok(())
    }

    async fn dispatch_bus(&self, envelope: BusEnvelope) -> Result<(), LoomError> {
        let mut payload = Map::new();
        apply_scope_payload(&mut payload, &envelope.scope);
        payload.insert("type".to_string(), json!("bus"));
        payload.insert("topic".to_string(), json!(envelope.topic));
        payload.insert("payload".to_string(), envelope.payload);
        payload.insert("sender".to_string(), json!(envelope.sender));
        payload.insert("generation".to_string(), json!(envelope.generation));
        let payload = JsonValue::Object(payload);
        for entry in &self.vms {
            for (topic, key) in &entry.bus {
                if topic != &envelope.topic {
                    continue;
                }
                if let Err(error) = entry
                    .vm
                    .invoke(
                        key.clone(),
                        payload.clone(),
                        envelope.scope.clone(),
                        CancellationToken::new(),
                    )
                    .await
                {
                    entry.vm.record_error(format!("hook:bus:{topic}: {error}"));
                }
            }
        }
        Ok(())
    }

    async fn shutdown(&self, grace: Duration) -> Result<(), LoomError> {
        for entry in &self.vms {
            entry.vm.shutdown(grace).await;
        }
        Ok(())
    }
}

async fn forward_settled_continue(
    entry: &LoadedVmHandlers,
    all_vms: &[LoadedVmHandlers],
    generation: u64,
    scope: &AbiExecutionScope,
    reply: LuaReply,
) -> Result<(), String> {
    if reply.is_pass() {
        return Ok(());
    }
    let LuaReply::Table(JsonValue::Object(map)) = reply else {
        return Err(format!(
            "invalid agent_settled decision: expected table or nil, got {}",
            reply.type_name()
        ));
    };
    let action = map
        .get("action")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| "missing required field `action` in agent_settled decision".to_string())?;
    if action != "continue" {
        return Err(format!(
            "invalid agent_settled `action` value `{action}`: expected continue"
        ));
    }
    let input = map
        .get("input")
        .and_then(JsonValue::as_object)
        .ok_or_else(|| {
            "missing required table field `input` in agent_settled decision".to_string()
        })?;
    let router = entry.vm.router();
    if !router.supports_service(SERVICE_INPUT_ADMISSION) {
        return Ok(());
    }
    let key = input
        .get("idempotency_key")
        .and_then(JsonValue::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if key.is_empty() {
        emit_settled_refusal(
            all_vms,
            scope,
            "",
            loom_ext::abi::InputRefusal::Terminal(loom_ext::abi::TerminalRefusal::InvalidInput),
        );
        return Ok(());
    }
    let mut params = input.clone();
    params
        .entry("trigger".to_string())
        .or_insert_with(|| json!("agent_settled"));
    params
        .entry("delivery".to_string())
        .or_insert_with(|| json!("start_if_idle"));
    let mut params_value = JsonValue::Object(params);
    crate::isolated::bridge_ctx::normalize_input_request_params(&mut params_value);
    let call = ServiceCall {
        extension_id: entry.extension_id.clone(),
        generation,
        scope: scope.clone(),
        cancel: CancellationToken::new(),
        service: SERVICE_INPUT_ADMISSION.to_string(),
        method: "request_input".to_string(),
        params: params_value,
    };
    match router.invoke(call).await {
        Ok(_) => Ok(()),
        Err(ServiceError::CapabilityDenied { .. }) => {
            emit_settled_refusal(
                all_vms,
                scope,
                &key,
                loom_ext::abi::InputRefusal::Terminal(
                    loom_ext::abi::TerminalRefusal::CapabilityDenied,
                ),
            );
            Ok(())
        }
        Err(e) => Err(e.to_string()),
    }
}

fn emit_settled_refusal(
    all_vms: &[LoadedVmHandlers],
    scope: &AbiExecutionScope,
    request_id: &str,
    refusal: loom_ext::abi::InputRefusal,
) {
    let event = LifecycleEvent::ExtensionInputResult {
        request_id: request_id.to_string(),
        outcome: loom_ext::abi::InputOutcome::Refused(refusal),
        detail: None,
    };
    let (_, base_payload) = lifecycle_to_payload(&event);
    for vm_entry in all_vms {
        for (kind, event_name, key) in &vm_entry.lifecycle {
            if *kind != IsolatedLifecycleKind::ExtensionInputResult {
                continue;
            }
            let mut payload = base_payload.clone();
            if let JsonValue::Object(map) = &mut payload {
                map.insert("type".to_string(), json!(event_name));
                apply_scope_payload(map, scope);
            }
            if let Err(error) = vm_entry
                .vm
                .enqueue_invoke(key.clone(), payload, scope.clone())
            {
                vm_entry
                    .vm
                    .record_error(format!("lifecycle:{event_name}: {error}"));
            }
        }
    }
}

fn apply_scope_payload(map: &mut Map<String, JsonValue>, scope: &AbiExecutionScope) {
    let scope_value = scope_to_lua_json(scope);
    if let Some(scope_map) = scope_value.as_object() {
        for (key, value) in scope_map {
            if !map.contains_key(key) {
                map.insert(key.clone(), value.clone());
            }
        }
    }
    map.insert("scope".to_string(), scope_value);
}

fn lifecycle_to_payload(event: &LifecycleEvent) -> (IsolatedLifecycleKind, JsonValue) {
    match event {
        LifecycleEvent::SessionStart { reason, session_id } => (
            IsolatedLifecycleKind::SessionStart,
            json!({ "reason": reason, "session_id": session_id }),
        ),
        LifecycleEvent::SessionShutdown { reason } => (
            IsolatedLifecycleKind::SessionShutdown,
            json!({ "reason": reason }),
        ),
        LifecycleEvent::SessionForked { new_session_id } => (
            IsolatedLifecycleKind::SessionForked,
            json!({ "new_session_id": new_session_id }),
        ),
        LifecycleEvent::SessionTreeNavigated { leaf_id } => (
            IsolatedLifecycleKind::SessionTreeNavigated,
            json!({ "leaf_id": leaf_id }),
        ),
        LifecycleEvent::AgentStart => (IsolatedLifecycleKind::AgentStart, json!({})),
        LifecycleEvent::AgentEnd { reason } => {
            (IsolatedLifecycleKind::AgentEnd, json!({ "reason": reason }))
        }
        LifecycleEvent::TurnStart { turn } => {
            (IsolatedLifecycleKind::TurnStart, json!({ "turn": turn }))
        }
        LifecycleEvent::TurnEnd { turn } => {
            (IsolatedLifecycleKind::TurnEnd, json!({ "turn": turn }))
        }
        LifecycleEvent::ModelCallStart { model } => (
            IsolatedLifecycleKind::ModelCallStart,
            json!({ "model": model }),
        ),
        LifecycleEvent::ModelCallEnd { message } => (
            IsolatedLifecycleKind::ModelCallEnd,
            json!({ "message": message }),
        ),
        LifecycleEvent::ToolCallStart {
            tool_call_id,
            tool_name,
            arguments,
        } => (
            IsolatedLifecycleKind::ToolCallStart,
            json!({
                "tool_call_id": tool_call_id,
                "tool_name": tool_name,
                "arguments": arguments,
            }),
        ),
        LifecycleEvent::ToolCallEnd {
            tool_call_id,
            tool_name,
            is_error,
        } => (
            IsolatedLifecycleKind::ToolCallEnd,
            json!({
                "tool_call_id": tool_call_id,
                "tool_name": tool_name,
                "is_error": is_error,
            }),
        ),
        LifecycleEvent::SystemPromptAssembled { prompt } => (
            IsolatedLifecycleKind::SystemPromptAssembled,
            json!({ "prompt": prompt }),
        ),
        LifecycleEvent::AgentSettled {
            branch,
            reason,
            error,
        } => (
            IsolatedLifecycleKind::AgentSettled,
            json!({ "branch": branch, "reason": reason, "error": error }),
        ),
        LifecycleEvent::ExtensionInputResult {
            request_id,
            outcome,
            detail,
        } => {
            let outcome_str = match outcome {
                loom_ext::abi::InputOutcome::Admitted { delivery } => match delivery {
                    loom_ext::abi::InputDelivery::StartIfIdle => "started",
                    loom_ext::abi::InputDelivery::Queue => "queued",
                    loom_ext::abi::InputDelivery::Steer => "steered",
                },
                loom_ext::abi::InputOutcome::Refused(_) => "refused",
            };
            let reason = match outcome {
                loom_ext::abi::InputOutcome::Admitted { .. } => None,
                loom_ext::abi::InputOutcome::Refused(refusal) => match refusal {
                    loom_ext::abi::InputRefusal::Transient(r) => serde_json::to_value(r).ok(),
                    loom_ext::abi::InputRefusal::Terminal(r) => serde_json::to_value(r).ok(),
                },
            };
            let mut payload = json!({
                "request_id": request_id,
                "outcome": outcome_str,
                "outcome_detail": outcome,
                "detail": detail,
            });
            if let Some(reason) = reason {
                payload["reason"] = reason;
            }
            (IsolatedLifecycleKind::ExtensionInputResult, payload)
        }
        LifecycleEvent::ModelComplete {
            job_id,
            purpose,
            status,
            result,
            error,
        } => (
            IsolatedLifecycleKind::ModelComplete,
            json!({
                "job_id": job_id,
                "purpose": purpose,
                "status": status,
                "result": result,
                "error": error,
            }),
        ),
        LifecycleEvent::Custom { name, payload } => (
            IsolatedLifecycleKind::Custom,
            json!({ "name": name, "payload": payload }),
        ),
    }
}

/// [`RuntimeAdapter`] running each Lua extension in its own isolated VM.
#[derive(Clone)]
pub struct LuaRuntimeAdapter {
    callback_timeout: Duration,
    model_catalog: Option<JsonValue>,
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

    async fn load_one(
        &self,
        generation: u64,
        spec: &ExtensionLoadSpec,
        host_capabilities: &BTreeSet<String>,
        router: Arc<dyn HostServiceRouter>,
        load_scope: Option<&AbiExecutionScope>,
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
        if spec.manifest.api_version != ABI_API_VERSION {
            return Err(ExtensionLoadError::new(
                &spec.id,
                RUNTIME_KIND,
                format!(
                    "incompatible api_version {}: expected {ABI_API_VERSION}",
                    spec.manifest.api_version
                ),
            ));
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
        let grant = CapabilityGrant::from_requirements(
            spec.manifest.requires.iter().map(String::as_str),
            &host_caps,
        )
        .map_err(|e| ExtensionLoadError::new(&spec.id, RUNTIME_KIND, e.message))?;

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
            .execute_script(entry_path, script, scope, CancellationToken::new())
            .await
            .map_err(|msg| ExtensionLoadError::new(&spec.id, RUNTIME_KIND, msg))?;

        if let Some(error) = outcome.error {
            vm.shutdown(Duration::from_millis(50)).await;
            return Err(ExtensionLoadError::new(&spec.id, RUNTIME_KIND, error));
        }

        let mut retained = Vec::new();
        let mut lifecycle = Vec::new();
        let mut bus = Vec::new();
        let mut static_commands: Vec<Arc<dyn loom_ext::abi::AbiCommand>> = Vec::new();
        let mut static_resources = Vec::new();
        let mut static_subagents = Vec::new();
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
                } => {
                    retained.push(RetainedItem::Hook(IsolatedHookEntry {
                        kind,
                        event_name,
                        callback_key,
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
                } => {
                    static_commands.push(Arc::new(IsolatedCommand::new(
                        vm.clone(),
                        cmd_spec,
                        callback_key,
                    )));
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
                IsolatedRegistration::CustomSlot { slot, value } => {
                    static_custom_slots.push((slot, value));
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
            static_custom_slots,
        };
        let contribution = handlers.build_contribution(None);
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

#[async_trait]
impl RuntimeAdapter for LuaRuntimeAdapter {
    fn runtime_kind(&self) -> &str {
        RUNTIME_KIND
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
                .load_one(0, spec, host_capabilities, Arc::clone(&router), None)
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
        self.load_generation_inner(generation, specs, host_capabilities, router, None)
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
        self.load_generation_inner(generation, specs, host_capabilities, router, Some(scope))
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
    ) -> Result<Box<dyn AdapterGeneration>, LoomError> {
        let mut contributions = ExtensionContributionSet::new();
        let mut load_errors = Vec::new();
        let mut vms = Vec::new();
        for spec in specs {
            match self
                .load_one(
                    generation,
                    spec,
                    host_capabilities,
                    Arc::clone(&router),
                    load_scope,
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
        Ok(Box::new(LuaAdapterGeneration {
            generation,
            contributions,
            load_errors,
            vms,
        }))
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
