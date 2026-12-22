//! Per-extension isolated Lua runtime adapter implementing
//! [`loom_ext::abi::RuntimeAdapter`].
//!
//! Each extension executes in its own dedicated OS thread and `mlua::Lua` VM
//! with zero shared mutable Lua globals across extensions. All host mutations
//! flow through [`HostServiceRouter`].

mod adapters;
mod bridge;
mod lua_api;
mod vm;

use std::collections::BTreeSet;
use std::path::{Component, Path};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{CancellationToken, LoomError};
use loom_ext::abi::{
    ABI_API_VERSION, AdapterGeneration, AdapterPreview, BusEnvelope, ExtensionContribution,
    ExtensionContributionSet, ExtensionLoadError, ExtensionLoadSpec, HostServiceRouter,
    LifecycleEvent, NamedMiddleware, ResourceContribution, RuntimeAdapter, ServiceCall,
    ServiceError, ToolContribution,
};
use serde_json::{Value as JsonValue, json};

use crate::DEFAULT_CALLBACK_TIMEOUT;
use crate::isolated::adapters::{
    IsolatedCommand, IsolatedHook, IsolatedHookEntry, IsolatedMiddleware, IsolatedTool,
};
use crate::isolated::lua_api::{IsolatedLifecycleKind, IsolatedRegistration};
use crate::isolated::vm::IsolatedVm;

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

struct LoadedVmHandlers {
    vm: IsolatedVm,
    lifecycle: Vec<(IsolatedLifecycleKind, String)>,
    bus: Vec<(String, String)>,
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

    async fn dispatch_lifecycle(
        &self,
        event: LifecycleEvent,
        scope: loom_ext::abi::AbiExecutionScope,
    ) -> Result<(), LoomError> {
        let (kind, payload) = match &event {
            LifecycleEvent::SessionStart { reason, session_id } => (
                IsolatedLifecycleKind::SessionStart,
                json!({ "type": "session_start", "reason": reason, "session_id": session_id }),
            ),
            LifecycleEvent::SessionShutdown { reason } => (
                IsolatedLifecycleKind::SessionShutdown,
                json!({ "type": "session_shutdown", "reason": reason }),
            ),
            LifecycleEvent::SessionForked { new_session_id } => (
                IsolatedLifecycleKind::SessionForked,
                json!({ "type": "session_forked", "new_session_id": new_session_id }),
            ),
            LifecycleEvent::SessionTreeNavigated { leaf_id } => (
                IsolatedLifecycleKind::SessionTreeNavigated,
                json!({ "type": "session_tree_navigated", "leaf_id": leaf_id }),
            ),
            LifecycleEvent::AgentSettled {
                branch,
                reason,
                error,
            } => (
                IsolatedLifecycleKind::AgentSettled,
                json!({ "type": "agent_settled", "branch": branch, "reason": reason, "error": error }),
            ),
            _ => return Ok(()),
        };
        for entry in &self.vms {
            for (registered_kind, key) in &entry.lifecycle {
                if *registered_kind != kind {
                    continue;
                }
                if let Err(error) = entry
                    .vm
                    .invoke(
                        key.clone(),
                        payload.clone(),
                        scope.clone(),
                        CancellationToken::new(),
                    )
                    .await
                {
                    entry.vm.record_error(format!("lifecycle: {error}"));
                }
            }
        }
        Ok(())
    }

    async fn dispatch_bus(&self, envelope: BusEnvelope) -> Result<(), LoomError> {
        let payload = json!({
            "topic": envelope.topic,
            "payload": envelope.payload,
            "sender": envelope.sender,
            "generation": envelope.generation,
        });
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
                    entry.vm.record_error(format!("bus:{topic}: {error}"));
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

/// [`RuntimeAdapter`] running each Lua extension in its own isolated VM.
#[derive(Clone)]
pub struct LuaRuntimeAdapter {
    callback_timeout: Duration,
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
        }
    }

    pub fn with_callback_timeout(mut self, timeout: Duration) -> Self {
        self.callback_timeout = timeout;
        self
    }

    async fn load_one(
        &self,
        generation: u64,
        spec: &ExtensionLoadSpec,
        host_capabilities: &BTreeSet<String>,
        router: Arc<dyn HostServiceRouter>,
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
        let (entry_path, script) = read_entry_source(spec)
            .map_err(|msg| ExtensionLoadError::new(&spec.id, RUNTIME_KIND, msg))?;

        let vm = IsolatedVm::spawn(
            spec.id.clone(),
            generation,
            spec.root_dir.clone(),
            spec.config.clone(),
            self.callback_timeout,
            router,
        )
        .map_err(|msg| ExtensionLoadError::new(&spec.id, RUNTIME_KIND, msg))?;

        let scope = match &spec.root_dir {
            Some(dir) => {
                loom_ext::abi::AbiExecutionScope::root(&spec.id).with_workspace(dir.clone())
            }
            None => loom_ext::abi::AbiExecutionScope::root(&spec.id),
        };
        let outcome = vm
            .execute_script(entry_path, script, scope, CancellationToken::new())
            .await
            .map_err(|msg| ExtensionLoadError::new(&spec.id, RUNTIME_KIND, msg))?;

        if let Some(error) = outcome.error {
            vm.shutdown(Duration::from_millis(50)).await;
            return Err(ExtensionLoadError::new(&spec.id, RUNTIME_KIND, error));
        }

        let mut contribution = ExtensionContribution::new(&spec.id, spec.origin.clone());
        let mut hooks = Vec::new();
        let mut lifecycle = Vec::new();
        let mut bus = Vec::new();

        for reg in outcome.registrations {
            match reg {
                IsolatedRegistration::Tool(tool_spec) => {
                    contribution.tools.push(ToolContribution::new(
                        spec.origin.clone(),
                        Arc::new(IsolatedTool::new(vm.clone(), tool_spec)),
                    ));
                }
                IsolatedRegistration::Hook {
                    kind,
                    event_name,
                    callback_key,
                } => {
                    hooks.push(IsolatedHookEntry {
                        kind,
                        event_name,
                        callback_key,
                    });
                }
                IsolatedRegistration::Lifecycle { kind, callback_key } => {
                    lifecycle.push((kind, callback_key));
                }
                IsolatedRegistration::Bus {
                    topic,
                    callback_key,
                } => {
                    bus.push((topic, callback_key));
                }
                IsolatedRegistration::Middleware { id, callbacks } => {
                    contribution.middlewares.push(NamedMiddleware::new(
                        id.clone(),
                        Arc::new(IsolatedMiddleware::new(vm.clone(), id, callbacks)),
                    ));
                }
                IsolatedRegistration::Command {
                    spec: cmd_spec,
                    callback_key,
                } => {
                    contribution.commands.push(Arc::new(IsolatedCommand::new(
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
                    contribution.resources.push(ResourceContribution {
                        kind,
                        name,
                        path: None,
                        content: Some(content),
                        metadata,
                    });
                }
                IsolatedRegistration::Subagent(value) => {
                    contribution.subagents.push(value);
                }
                IsolatedRegistration::CustomSlot { slot, value } => {
                    contribution.push_custom_slot(slot, value);
                }
            }
        }
        if !hooks.is_empty() {
            contribution
                .hooks
                .push(Arc::new(IsolatedHook::new(vm.clone(), hooks)));
        }
        if let Err(error) = contribution.validate() {
            vm.shutdown(Duration::from_millis(50)).await;
            return Err(ExtensionLoadError::new(
                &spec.id,
                RUNTIME_KIND,
                error.message,
            ));
        }

        Ok((contribution, LoadedVmHandlers { vm, lifecycle, bus }))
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
                .load_one(0, spec, host_capabilities, Arc::clone(&router))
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
        let mut contributions = ExtensionContributionSet::new();
        let mut load_errors = Vec::new();
        let mut vms = Vec::new();
        for spec in specs {
            match self
                .load_one(generation, spec, host_capabilities, Arc::clone(&router))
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
