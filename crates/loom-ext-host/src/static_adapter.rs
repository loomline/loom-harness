//! Native Rust runtime adapter implementing [`loom_ext::abi::RuntimeAdapter`].
//!
//! Allows built-in and host-compiled Rust extensions to participate in the same
//! preview, validation, capability gating, lifecycle, and reload pipeline as
//! scripting and out-of-process RPC runtimes.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::LoomError;
use loom_ext::abi::{
    ABI_API_VERSION, AbiExecutionScope, AbiManifest, AdapterGeneration, AdapterPreview,
    BusDispatchRequest, BusEnvelope, CallLease, DenyAllPreviewRouter, ExtensionContribution,
    ExtensionContributionSet, ExtensionLoadError, ExtensionLoadSpec, ExtensionOrigin,
    HostServiceRouter, LifecycleDispatchRequest, LifecycleEvent, LoadGenerationRequest,
    RuntimeAdapter, RuntimeSupportMatrix, ScopedContributionsRequest, ServiceCall, ServiceError,
};
use serde_json::Value;
use tracing::warn;

use crate::hook_guard::validate_contribution_capabilities;
use crate::static_lease_wrappers::{current_scoped_native_lease, wrap_contributions_with_leases};

/// Runtime kind identifier exposed by [`StaticRustAdapter`].
pub const NATIVE_RUNTIME_KIND: &str = "native";

/// Ergonomic trait for Rust-native built-in and host extensions.
#[async_trait]
pub trait NativeExtension: Send + Sync {
    fn id(&self) -> &str;

    fn origin(&self) -> ExtensionOrigin;

    fn manifest(&self) -> AbiManifest;

    /// Builds contributions wired to `router`.
    fn build_contributions(
        &self,
        router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError>;

    /// Generation-aware variant of [`Self::build_contributions`].
    ///
    /// Extensions that need the exact generation identifier during contribution
    /// setup can override this method.
    fn build_contributions_for(
        &self,
        _generation: u64,
        router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        self.build_contributions(router)
    }

    async fn on_lifecycle(
        &self,
        _event: LifecycleEvent,
        _scope: AbiExecutionScope,
        _generation: u64,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<(), LoomError> {
        Ok(())
    }

    async fn on_bus(
        &self,
        _envelope: BusEnvelope,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<(), LoomError> {
        Ok(())
    }

    async fn on_shutdown(&self, _grace: Duration) -> Result<(), LoomError> {
        Ok(())
    }
}

/// Router wrapper scoped to a single trusted in-process [`NativeExtension`]
/// that attaches the host-minted [`CallLease`] when the extension omits one.
///
/// Never overwrites an explicit lease (so forged or mismatched leases are still
/// rejected by `ScopedServiceRouter`) and never attaches leases across
/// mismatched extension ids or generations.
struct NativeExtensionLeaseRouter {
    inner: Arc<dyn HostServiceRouter>,
    extension_id: String,
    generation: u64,
    active_lease: Arc<RwLock<Option<CallLease>>>,
}

#[async_trait]
impl HostServiceRouter for NativeExtensionLeaseRouter {
    async fn invoke(&self, mut call: ServiceCall) -> Result<Value, ServiceError> {
        if call.lease.is_none()
            && call.extension_id == self.extension_id
            && call.generation == self.generation
        {
            if let Some(scoped) = current_scoped_native_lease(self.generation, &self.extension_id) {
                call.lease = scoped;
            } else if let Some(lease) = self
                .active_lease
                .read()
                .expect("native lease router lock poisoned")
                .clone()
            {
                call.lease = Some(lease);
            }
        }
        self.inner.invoke(call).await
    }

    fn supports_service(&self, service: &str) -> bool {
        self.inner.supports_service(service)
    }

    fn service_names(&self) -> Vec<String> {
        self.inner.service_names()
    }
}

/// Immutable per-call router used by `dispatch_lifecycle` and `dispatch_bus`
/// (with either explicit leases or the extension's `active_lease` snapshot).
/// Never consults task-local scoped leases so nested dispatch inside an outer
/// scoped call cannot leak or clobber leases.
struct FixedLeaseNativeRouter {
    inner: Arc<dyn HostServiceRouter>,
    extension_id: String,
    generation: u64,
    lease: Option<CallLease>,
}

#[async_trait]
impl HostServiceRouter for FixedLeaseNativeRouter {
    async fn invoke(&self, mut call: ServiceCall) -> Result<Value, ServiceError> {
        if call.lease.is_none()
            && call.extension_id == self.extension_id
            && call.generation == self.generation
            && let Some(lease) = &self.lease
        {
            call.lease = Some(lease.clone());
        }
        self.inner.invoke(call).await
    }

    fn supports_service(&self, service: &str) -> bool {
        self.inner.supports_service(service)
    }

    fn service_names(&self) -> Vec<String> {
        self.inner.service_names()
    }
}

#[derive(Clone)]
struct LoadedNativeExtension {
    extension: Arc<dyn NativeExtension>,
    active_lease: Arc<RwLock<Option<CallLease>>>,
}

/// Active generation produced by [`StaticRustAdapter`].
pub struct StaticAdapterGeneration {
    generation: u64,
    contributions: ExtensionContributionSet,
    load_errors: Vec<ExtensionLoadError>,
    extensions: RwLock<Vec<LoadedNativeExtension>>,
    evicted_ids: RwLock<BTreeSet<String>>,
    router: Arc<dyn HostServiceRouter>,
}

impl StaticAdapterGeneration {
    fn set_leases(&self, leases: &BTreeMap<String, CallLease>) {
        let extensions = self
            .extensions
            .read()
            .expect("static generation extensions lock poisoned");
        for entry in extensions.iter() {
            *entry
                .active_lease
                .write()
                .expect("native lease router lock poisoned") =
                leases.get(entry.extension.id()).cloned();
        }
    }

    fn resolve_router(
        &self,
        entry: &LoadedNativeExtension,
        leases: &BTreeMap<String, CallLease>,
    ) -> Arc<dyn HostServiceRouter> {
        let lease = if leases.is_empty() {
            entry
                .active_lease
                .read()
                .expect("native lease router lock poisoned")
                .clone()
        } else {
            leases.get(entry.extension.id()).cloned()
        };
        Arc::new(FixedLeaseNativeRouter {
            inner: Arc::clone(&self.router),
            extension_id: entry.extension.id().to_string(),
            generation: self.generation,
            lease,
        })
    }
}

#[async_trait]
impl AdapterGeneration for StaticAdapterGeneration {
    fn generation(&self) -> u64 {
        self.generation
    }

    fn contributions(&self) -> &ExtensionContributionSet {
        &self.contributions
    }

    fn load_errors(&self) -> &[ExtensionLoadError] {
        &self.load_errors
    }

    fn scoped_contributions(
        &self,
        request: ScopedContributionsRequest,
    ) -> ExtensionContributionSet {
        let evicted = self
            .evicted_ids
            .read()
            .expect("static generation evicted_ids lock poisoned");
        let mut filtered = self.contributions.clone();
        if !evicted.is_empty() {
            filtered
                .entries
                .retain(|entry| !evicted.contains(&entry.extension_id));
        }
        drop(evicted);
        wrap_contributions_with_leases(&filtered, self.generation, &request.leases)
    }

    fn set_generation_leases(&self, leases: &BTreeMap<String, CallLease>) {
        self.set_leases(leases);
    }

    async fn dispatch_lifecycle(&self, request: LifecycleDispatchRequest) -> Result<(), LoomError> {
        let snapshot: Vec<LoadedNativeExtension> = self
            .extensions
            .read()
            .expect("static generation extensions lock poisoned")
            .clone();
        for entry in &snapshot {
            let router = self.resolve_router(entry, &request.leases);
            if let Err(err) = entry
                .extension
                .on_lifecycle(
                    request.event.clone(),
                    request.scope.clone(),
                    self.generation,
                    router,
                )
                .await
            {
                warn!(
                    extension = entry.extension.id(),
                    generation = self.generation,
                    error = %err.message,
                    "native extension lifecycle handler failed"
                );
            }
        }
        Ok(())
    }

    async fn dispatch_bus(&self, request: BusDispatchRequest) -> Result<(), LoomError> {
        let snapshot: Vec<LoadedNativeExtension> = self
            .extensions
            .read()
            .expect("static generation extensions lock poisoned")
            .clone();
        for entry in &snapshot {
            let router = self.resolve_router(entry, &request.leases);
            if let Err(err) = entry
                .extension
                .on_bus(request.envelope.clone(), router)
                .await
            {
                warn!(
                    extension = entry.extension.id(),
                    generation = self.generation,
                    topic = %request.envelope.topic,
                    error = %err.message,
                    "native extension bus handler failed"
                );
            }
        }
        Ok(())
    }

    async fn evict_extensions(
        &self,
        extension_ids: &BTreeSet<String>,
        grace: Duration,
    ) -> Result<(), LoomError> {
        if extension_ids.is_empty() {
            return Ok(());
        }
        let evicted: Vec<LoadedNativeExtension> = {
            let mut exts = self
                .extensions
                .write()
                .expect("static generation extensions lock poisoned");
            let mut evicted_ids = self
                .evicted_ids
                .write()
                .expect("static generation evicted_ids lock poisoned");
            evicted_ids.extend(extension_ids.iter().cloned());
            let mut removed = Vec::new();
            let mut kept = Vec::with_capacity(exts.len());
            for entry in exts.drain(..) {
                if extension_ids.contains(entry.extension.id()) {
                    removed.push(entry);
                } else {
                    kept.push(entry);
                }
            }
            *exts = kept;
            removed
        };
        for entry in &evicted {
            *entry
                .active_lease
                .write()
                .expect("native lease router lock poisoned") = None;
            if let Err(err) = entry.extension.on_shutdown(grace).await {
                warn!(
                    extension = entry.extension.id(),
                    generation = self.generation,
                    error = %err.message,
                    "evicted native extension shutdown handler failed"
                );
            }
        }
        Ok(())
    }

    async fn shutdown(&self, grace: Duration) -> Result<(), LoomError> {
        let snapshot: Vec<LoadedNativeExtension> = self
            .extensions
            .read()
            .expect("static generation extensions lock poisoned")
            .clone();
        for entry in &snapshot {
            if let Err(err) = entry.extension.on_shutdown(grace).await {
                warn!(
                    extension = entry.extension.id(),
                    generation = self.generation,
                    error = %err.message,
                    "native extension shutdown handler failed"
                );
            }
        }
        Ok(())
    }
}

/// [`RuntimeAdapter`] for Rust-native extensions.
pub struct StaticRustAdapter {
    extensions: RwLock<HashMap<String, Arc<dyn NativeExtension>>>,
    order: RwLock<Vec<String>>,
}

impl StaticRustAdapter {
    pub fn new() -> Self {
        Self {
            extensions: RwLock::new(HashMap::new()),
            order: RwLock::new(Vec::new()),
        }
    }

    /// Registers a native extension, replacing any prior entry with the same id.
    pub fn register(&self, extension: Arc<dyn NativeExtension>) {
        let id = extension.id().to_string();
        let mut map = self
            .extensions
            .write()
            .expect("static adapter extensions lock poisoned");
        if !map.contains_key(&id) {
            self.order
                .write()
                .expect("static adapter order lock poisoned")
                .push(id.clone());
        }
        map.insert(id, extension);
    }

    pub fn with_extension(self, extension: Arc<dyn NativeExtension>) -> Self {
        self.register(extension);
        self
    }

    pub fn unregister(&self, id: &str) -> Option<Arc<dyn NativeExtension>> {
        let removed = self
            .extensions
            .write()
            .expect("static adapter extensions lock poisoned")
            .remove(id);
        if removed.is_some() {
            self.order
                .write()
                .expect("static adapter order lock poisoned")
                .retain(|entry| entry != id);
        }
        removed
    }

    /// Returns [`ExtensionLoadSpec`] descriptors for all registered extensions
    /// in registration order.
    pub fn extension_specs(&self) -> Vec<ExtensionLoadSpec> {
        let order = self
            .order
            .read()
            .expect("static adapter order lock poisoned");
        let map = self
            .extensions
            .read()
            .expect("static adapter extensions lock poisoned");
        order
            .iter()
            .filter_map(|id| map.get(id))
            .map(|ext| ExtensionLoadSpec {
                id: ext.id().to_string(),
                origin: ext.origin(),
                manifest: ext.manifest(),
                root_dir: None,
                config: Value::Object(serde_json::Map::new()),
                consented_capabilities: None,
            })
            .collect()
    }

    fn build_one(
        &self,
        spec: &ExtensionLoadSpec,
        host_capabilities: &BTreeSet<String>,
        generation: u64,
        router: Arc<dyn HostServiceRouter>,
        initial_lease: Option<CallLease>,
    ) -> Result<(LoadedNativeExtension, ExtensionContribution), ExtensionLoadError> {
        let ext = {
            let map = self
                .extensions
                .read()
                .expect("static adapter extensions lock poisoned");
            map.get(&spec.id).cloned()
        }
        .ok_or_else(|| {
            ExtensionLoadError::new(
                spec.id.clone(),
                NATIVE_RUNTIME_KIND,
                format!("native extension `{}` is not registered", spec.id),
            )
        })?;

        if let Err(err) = spec.manifest.validate() {
            return Err(ExtensionLoadError::new(
                spec.id.clone(),
                NATIVE_RUNTIME_KIND,
                err.message,
            ));
        }
        if let Err(err) = spec.manifest.check_api_version(ABI_API_VERSION) {
            return Err(ExtensionLoadError::new(
                spec.id.clone(),
                NATIVE_RUNTIME_KIND,
                err.message,
            ));
        }

        let mut grants = BTreeSet::new();
        for cap in &spec.manifest.requires {
            if !host_capabilities.contains(cap) {
                return Err(ExtensionLoadError::new(
                    spec.id.clone(),
                    NATIVE_RUNTIME_KIND,
                    format!("missing requirement: {cap}"),
                ));
            }
            if let Some(consented) = &spec.consented_capabilities
                && !consented.contains(cap)
            {
                return Err(ExtensionLoadError::new(
                    spec.id.clone(),
                    NATIVE_RUNTIME_KIND,
                    format!("required capability `{cap}` is not consented"),
                ));
            }
            grants.insert(cap.clone());
        }
        for cap in &spec.manifest.optional_requires {
            let host_allows = host_capabilities.contains(cap);
            let consent_allows = spec
                .consented_capabilities
                .as_ref()
                .is_none_or(|consented| consented.contains(cap));
            if host_allows && consent_allows {
                grants.insert(cap.clone());
            }
        }

        let active_lease = Arc::new(RwLock::new(initial_lease));
        let wrapped_router: Arc<dyn HostServiceRouter> = Arc::new(NativeExtensionLeaseRouter {
            inner: router,
            extension_id: spec.id.clone(),
            generation,
            active_lease: Arc::clone(&active_lease),
        });
        let contribution = ext
            .build_contributions_for(generation, wrapped_router)
            .map_err(|err| {
                ExtensionLoadError::new(spec.id.clone(), NATIVE_RUNTIME_KIND, err.message)
            })?;

        validate_contribution_capabilities(
            &spec.id,
            NATIVE_RUNTIME_KIND,
            &contribution,
            &grants,
            &self.support_matrix(),
        )?;

        Ok((
            LoadedNativeExtension {
                extension: ext,
                active_lease,
            },
            contribution,
        ))
    }
}

impl Default for StaticRustAdapter {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl RuntimeAdapter for StaticRustAdapter {
    fn runtime_kind(&self) -> &str {
        NATIVE_RUNTIME_KIND
    }

    fn support_matrix(&self) -> RuntimeSupportMatrix {
        RuntimeSupportMatrix::full()
    }

    async fn preview(
        &self,
        specs: &[ExtensionLoadSpec],
        host_capabilities: &BTreeSet<String>,
    ) -> Result<AdapterPreview, LoomError> {
        let router: Arc<dyn HostServiceRouter> = Arc::new(DenyAllPreviewRouter);
        let mut preview = AdapterPreview::default();
        for spec in specs {
            match self.build_one(spec, host_capabilities, 0, router.clone(), None) {
                Ok((_ext, contribution)) => preview.contributions.push(contribution),
                Err(error) => preview.load_errors.push(error),
            }
        }
        Ok(preview)
    }

    async fn load_generation(
        &self,
        request: LoadGenerationRequest,
    ) -> Result<Box<dyn AdapterGeneration>, LoomError> {
        let mut contributions = ExtensionContributionSet::new();
        let mut load_errors = Vec::new();
        let mut loaded = Vec::new();

        for spec in &request.specs {
            let initial_lease = request.leases.get(&spec.id).cloned();
            match self.build_one(
                spec,
                &request.host_capabilities,
                request.generation,
                request.router.clone(),
                initial_lease,
            ) {
                Ok((ext, contribution)) => {
                    contributions.push(contribution);
                    loaded.push(ext);
                }
                Err(error) => load_errors.push(error),
            }
        }

        Ok(Box::new(StaticAdapterGeneration {
            generation: request.generation,
            contributions,
            load_errors,
            extensions: RwLock::new(loaded),
            evicted_ids: RwLock::new(BTreeSet::new()),
            router: request.router,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_core::{CancellationToken, Tool, ToolContext, ToolResult};
    use loom_ext::abi::{BusEnvelope, ExtensionContribution, ToolContribution};
    use serde_json::json;
    use std::sync::Mutex;

    type SeenLeaseCalls = Arc<Mutex<Vec<(String, Option<String>)>>>;

    struct RecordingRouter {
        seen: SeenLeaseCalls,
    }

    #[async_trait]
    impl HostServiceRouter for RecordingRouter {
        async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
            self.seen.lock().unwrap().push((
                call.extension_id,
                call.lease.map(|lease| lease.as_str().to_string()),
            ));
            Ok(json!({"ok": true}))
        }

        fn supports_service(&self, _service: &str) -> bool {
            true
        }

        fn service_names(&self) -> Vec<String> {
            vec!["probe".to_string()]
        }
    }

    struct NestedBusTriggerTool {
        generation: Arc<Mutex<Option<Arc<dyn AdapterGeneration>>>>,
        inner_lease: CallLease,
        scope: AbiExecutionScope,
    }

    #[async_trait]
    impl Tool for NestedBusTriggerTool {
        fn name(&self) -> &str {
            "trigger_bus"
        }

        fn description(&self) -> &str {
            "triggers explicit-lease bus dispatch from inside a scoped tool call"
        }

        fn parameters(&self) -> Value {
            json!({"type": "object"})
        }

        async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
            let active_gen = self
                .generation
                .lock()
                .unwrap()
                .clone()
                .expect("generation installed");
            let explicit = BTreeMap::from([("ext-b".to_string(), self.inner_lease.clone())]);
            active_gen
                .dispatch_bus(
                    BusDispatchRequest::new(BusEnvelope {
                        topic: "nested".to_string(),
                        payload: json!({}),
                        sender: "ext-a".to_string(),
                        generation: 5,
                        scope: self.scope.clone(),
                    })
                    .with_leases(explicit),
                )
                .await
                .unwrap();
            ToolResult::text("done")
        }
    }

    struct BusProbeExt {
        id: String,
        tool: Option<Arc<dyn Tool>>,
    }

    #[async_trait]
    impl NativeExtension for BusProbeExt {
        fn id(&self) -> &str {
            &self.id
        }

        fn origin(&self) -> ExtensionOrigin {
            ExtensionOrigin::Builtin
        }

        fn manifest(&self) -> AbiManifest {
            let mut manifest = AbiManifest::minimal(&self.id, "0.1.0");
            if self.tool.is_some() {
                manifest.requires.push("tool:register".to_string());
            }
            manifest
        }

        fn build_contributions(
            &self,
            _router: Arc<dyn HostServiceRouter>,
        ) -> Result<ExtensionContribution, LoomError> {
            let mut contribution = ExtensionContribution::new(&self.id, ExtensionOrigin::Builtin);
            if let Some(tool) = &self.tool {
                contribution.tools.push(ToolContribution::new(
                    ExtensionOrigin::Builtin,
                    Arc::clone(tool),
                ));
            }
            Ok(contribution)
        }

        async fn on_lifecycle(
            &self,
            _event: LifecycleEvent,
            scope: AbiExecutionScope,
            generation: u64,
            router: Arc<dyn HostServiceRouter>,
        ) -> Result<(), LoomError> {
            let _ = router
                .invoke(ServiceCall::new(
                    &self.id,
                    generation,
                    scope,
                    CancellationToken::new(),
                    "probe",
                    "lifecycle",
                    json!({}),
                ))
                .await;
            Ok(())
        }

        async fn on_bus(
            &self,
            envelope: BusEnvelope,
            router: Arc<dyn HostServiceRouter>,
        ) -> Result<(), LoomError> {
            let _ = router
                .invoke(ServiceCall::new(
                    &self.id,
                    envelope.generation,
                    envelope.scope,
                    CancellationToken::new(),
                    "probe",
                    "ping",
                    json!({}),
                ))
                .await;
            Ok(())
        }
    }

    struct NestedEmptyLeaseDispatchTool {
        generation: Arc<Mutex<Option<Arc<dyn AdapterGeneration>>>>,
        scope: AbiExecutionScope,
    }

    #[async_trait]
    impl Tool for NestedEmptyLeaseDispatchTool {
        fn name(&self) -> &str {
            "trigger_empty_lease_dispatch"
        }

        fn description(&self) -> &str {
            "triggers empty-lease lifecycle and bus dispatch from inside a scoped tool call"
        }

        fn parameters(&self) -> Value {
            json!({"type": "object"})
        }

        async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
            let active_gen = self
                .generation
                .lock()
                .unwrap()
                .clone()
                .expect("generation installed");
            active_gen
                .dispatch_lifecycle(LifecycleDispatchRequest::new(
                    LifecycleEvent::SessionStart {
                        reason: loom_ext::abi::SessionStartReason::Reload,
                        session_id: Some(self.scope.session_id.clone()),
                    },
                    self.scope.clone(),
                ))
                .await
                .unwrap();
            active_gen
                .dispatch_bus(BusDispatchRequest::new(BusEnvelope {
                    topic: "empty-lease".to_string(),
                    payload: json!({}),
                    sender: "ext-a".to_string(),
                    generation: 5,
                    scope: self.scope.clone(),
                }))
                .await
                .unwrap();
            ToolResult::text("done")
        }
    }

    #[tokio::test]
    async fn empty_dispatch_leases_use_generation_leases_not_outer_task_local_scope() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let router: Arc<dyn HostServiceRouter> = Arc::new(RecordingRouter {
            seen: Arc::clone(&seen),
        });
        let scope = AbiExecutionScope::root("sess-empty");
        let gen_a = CallLease::new("gen-a");
        let gen_b = CallLease::new("gen-b");
        let outer_a = CallLease::new("outer-a");
        let gen_slot: Arc<Mutex<Option<Arc<dyn AdapterGeneration>>>> = Arc::new(Mutex::new(None));

        let tool: Arc<dyn Tool> = Arc::new(NestedEmptyLeaseDispatchTool {
            generation: Arc::clone(&gen_slot),
            scope: scope.clone(),
        });

        let adapter = StaticRustAdapter::new()
            .with_extension(Arc::new(BusProbeExt {
                id: "ext-a".to_string(),
                tool: Some(tool),
            }))
            .with_extension(Arc::new(BusProbeExt {
                id: "ext-b".to_string(),
                tool: None,
            }));

        let loaded: Arc<dyn AdapterGeneration> = Arc::from(
            adapter
                .load_generation(LoadGenerationRequest::new(
                    5,
                    adapter.extension_specs(),
                    BTreeSet::from(["tool:register".to_string()]),
                    router,
                ))
                .await
                .unwrap(),
        );
        loaded.set_generation_leases(&BTreeMap::from([
            ("ext-a".to_string(), gen_a),
            ("ext-b".to_string(), gen_b),
        ]));
        *gen_slot.lock().unwrap() = Some(Arc::clone(&loaded));

        let scoped = loaded.scoped_contributions(
            ScopedContributionsRequest::new(scope.clone()).with_lease("ext-a", outer_a),
        );
        let scoped_tool = scoped.tools().next().expect("scoped tool");
        let result = scoped_tool
            .tool
            .execute(
                json!({}),
                ToolContext::new(
                    "call-1",
                    "trigger_empty_lease_dispatch",
                    CancellationToken::new(),
                ),
            )
            .await;
        assert!(!result.is_error);

        let calls = seen.lock().unwrap().clone();
        assert_eq!(
            calls,
            vec![
                ("ext-a".to_string(), Some("gen-a".to_string())),
                ("ext-b".to_string(), Some("gen-b".to_string())),
                ("ext-a".to_string(), Some("gen-a".to_string())),
                ("ext-b".to_string(), Some("gen-b".to_string())),
            ],
            "empty-lease lifecycle and bus dispatches must use each extension's generation lease"
        );
    }

    #[tokio::test]
    async fn explicit_dispatch_leases_ignore_outer_task_local_scope() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let router: Arc<dyn HostServiceRouter> = Arc::new(RecordingRouter {
            seen: Arc::clone(&seen),
        });
        let scope = AbiExecutionScope::root("sess-nested");
        let outer_lease = CallLease::new("outer-a");
        let inner_lease = CallLease::new("inner-b");
        let gen_slot: Arc<Mutex<Option<Arc<dyn AdapterGeneration>>>> = Arc::new(Mutex::new(None));

        let tool: Arc<dyn Tool> = Arc::new(NestedBusTriggerTool {
            generation: Arc::clone(&gen_slot),
            inner_lease: inner_lease.clone(),
            scope: scope.clone(),
        });

        let adapter = StaticRustAdapter::new()
            .with_extension(Arc::new(BusProbeExt {
                id: "ext-a".to_string(),
                tool: Some(tool),
            }))
            .with_extension(Arc::new(BusProbeExt {
                id: "ext-b".to_string(),
                tool: None,
            }));

        let loaded: Arc<dyn AdapterGeneration> = Arc::from(
            adapter
                .load_generation(LoadGenerationRequest::new(
                    5,
                    adapter.extension_specs(),
                    BTreeSet::from(["tool:register".to_string()]),
                    router,
                ))
                .await
                .unwrap(),
        );
        *gen_slot.lock().unwrap() = Some(Arc::clone(&loaded));

        let scoped = loaded.scoped_contributions(
            ScopedContributionsRequest::new(scope.clone()).with_lease("ext-a", outer_lease),
        );
        let scoped_tool = scoped.tools().next().expect("scoped tool");
        let result = scoped_tool
            .tool
            .execute(
                json!({}),
                ToolContext::new("call-1", "trigger_bus", CancellationToken::new()),
            )
            .await;
        assert!(!result.is_error);

        let calls = seen.lock().unwrap().clone();
        assert_eq!(
            calls,
            vec![
                ("ext-a".to_string(), None),
                ("ext-b".to_string(), Some("inner-b".to_string())),
            ],
            "explicit bus leases must neither leak outer ext-a lease nor clobber ext-b lease"
        );
    }

    struct PreviewProbingExt {
        seen_error: Arc<Mutex<Option<ServiceError>>>,
    }

    #[async_trait]
    impl NativeExtension for PreviewProbingExt {
        fn id(&self) -> &str {
            "preview-probe"
        }

        fn origin(&self) -> ExtensionOrigin {
            ExtensionOrigin::Builtin
        }

        fn manifest(&self) -> AbiManifest {
            AbiManifest::minimal("preview-probe", "0.1.0")
        }

        fn build_contributions(
            &self,
            router: Arc<dyn HostServiceRouter>,
        ) -> Result<ExtensionContribution, LoomError> {
            let err = tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(router.invoke(ServiceCall::new(
                    "preview-probe",
                    0,
                    AbiExecutionScope::root("preview"),
                    CancellationToken::new(),
                    "probe",
                    "ping",
                    json!({}),
                )))
            })
            .expect_err("preview router must deny service calls");
            *self.seen_error.lock().unwrap() = Some(err.clone());
            Err(err.to_loom_error())
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn preview_denies_service_calls_with_canonical_capability_denied() {
        let seen_error = Arc::new(Mutex::new(None));
        let adapter = StaticRustAdapter::new().with_extension(Arc::new(PreviewProbingExt {
            seen_error: Arc::clone(&seen_error),
        }));
        let preview = adapter
            .preview(&adapter.extension_specs(), &BTreeSet::new())
            .await
            .unwrap();
        assert_eq!(
            seen_error.lock().unwrap().clone(),
            Some(ServiceError::CapabilityDenied {
                capability: "preview:probe:ping".to_string(),
            })
        );
        assert_eq!(preview.load_errors.len(), 1);
        assert!(
            preview.load_errors[0]
                .message
                .contains("missing capability: preview:probe:ping"),
            "unexpected preview error: {}",
            preview.load_errors[0].message
        );
    }
}
