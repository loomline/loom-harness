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
    BusEnvelope, CallLease, ExtensionContribution, ExtensionContributionSet, ExtensionLoadError,
    ExtensionLoadSpec, ExtensionOrigin, HostServiceRouter, LifecycleEvent, RuntimeAdapter,
    RuntimeSupportMatrix, ServiceCall, ServiceError,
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

/// Fail-closed placeholder router passed during side-effect-free `preview()`.
struct PreviewServiceRouter;

#[async_trait]
impl HostServiceRouter for PreviewServiceRouter {
    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        Err(ServiceError::ServiceUnavailable {
            service: call.service,
        })
    }

    fn supports_service(&self, _service: &str) -> bool {
        false
    }

    fn service_names(&self) -> Vec<String> {
        Vec::new()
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

struct LoadedNativeExtension {
    extension: Arc<dyn NativeExtension>,
    active_lease: Arc<RwLock<Option<CallLease>>>,
}

/// Active generation produced by [`StaticRustAdapter`].
pub struct StaticAdapterGeneration {
    generation: u64,
    contributions: ExtensionContributionSet,
    load_errors: Vec<ExtensionLoadError>,
    extensions: Vec<LoadedNativeExtension>,
    router: Arc<dyn HostServiceRouter>,
}

impl StaticAdapterGeneration {
    fn set_leases(&self, leases: &BTreeMap<String, CallLease>) {
        for entry in &self.extensions {
            *entry
                .active_lease
                .write()
                .expect("native lease router lock poisoned") =
                leases.get(entry.extension.id()).cloned();
        }
    }

    fn scoped_router(&self, entry: &LoadedNativeExtension) -> Arc<dyn HostServiceRouter> {
        Arc::new(NativeExtensionLeaseRouter {
            inner: Arc::clone(&self.router),
            extension_id: entry.extension.id().to_string(),
            generation: self.generation,
            active_lease: Arc::clone(&entry.active_lease),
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

    fn with_call_leases(
        &self,
        _scope: AbiExecutionScope,
        leases: &BTreeMap<String, CallLease>,
    ) -> ExtensionContributionSet {
        wrap_contributions_with_leases(&self.contributions, self.generation, leases)
    }

    fn set_generation_leases(&self, leases: &BTreeMap<String, CallLease>) {
        self.set_leases(leases);
    }

    async fn dispatch_lifecycle(
        &self,
        event: LifecycleEvent,
        scope: AbiExecutionScope,
    ) -> Result<(), LoomError> {
        for entry in &self.extensions {
            if let Err(err) = entry
                .extension
                .on_lifecycle(
                    event.clone(),
                    scope.clone(),
                    self.generation,
                    self.scoped_router(entry),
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

    async fn dispatch_lifecycle_with_leases(
        &self,
        event: LifecycleEvent,
        scope: AbiExecutionScope,
        leases: &BTreeMap<String, CallLease>,
    ) -> Result<(), LoomError> {
        for entry in &self.extensions {
            let lease_slot = Arc::new(RwLock::new(leases.get(entry.extension.id()).cloned()));
            let router: Arc<dyn HostServiceRouter> = Arc::new(NativeExtensionLeaseRouter {
                inner: Arc::clone(&self.router),
                extension_id: entry.extension.id().to_string(),
                generation: self.generation,
                active_lease: lease_slot,
            });
            if let Err(err) = entry
                .extension
                .on_lifecycle(event.clone(), scope.clone(), self.generation, router)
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

    async fn dispatch_bus(&self, envelope: BusEnvelope) -> Result<(), LoomError> {
        for entry in &self.extensions {
            if let Err(err) = entry
                .extension
                .on_bus(envelope.clone(), self.scoped_router(entry))
                .await
            {
                warn!(
                    extension = entry.extension.id(),
                    generation = self.generation,
                    topic = %envelope.topic,
                    error = %err.message,
                    "native extension bus handler failed"
                );
            }
        }
        Ok(())
    }

    async fn dispatch_bus_with_leases(
        &self,
        envelope: BusEnvelope,
        leases: &BTreeMap<String, CallLease>,
    ) -> Result<(), LoomError> {
        for entry in &self.extensions {
            let lease_slot = Arc::new(RwLock::new(leases.get(entry.extension.id()).cloned()));
            let router: Arc<dyn HostServiceRouter> = Arc::new(NativeExtensionLeaseRouter {
                inner: Arc::clone(&self.router),
                extension_id: entry.extension.id().to_string(),
                generation: self.generation,
                active_lease: lease_slot,
            });
            if let Err(err) = entry.extension.on_bus(envelope.clone(), router).await {
                warn!(
                    extension = entry.extension.id(),
                    generation = self.generation,
                    topic = %envelope.topic,
                    error = %err.message,
                    "native extension bus handler failed"
                );
            }
        }
        Ok(())
    }

    async fn shutdown(&self, grace: Duration) -> Result<(), LoomError> {
        for entry in &self.extensions {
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
        let router: Arc<dyn HostServiceRouter> = Arc::new(PreviewServiceRouter);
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
        generation: u64,
        specs: &[ExtensionLoadSpec],
        host_capabilities: &BTreeSet<String>,
        router: Arc<dyn HostServiceRouter>,
    ) -> Result<Box<dyn AdapterGeneration>, LoomError> {
        self.load_generation_inner(generation, specs, host_capabilities, router, None)
            .await
    }

    async fn load_generation_with_leases(
        &self,
        generation: u64,
        specs: &[ExtensionLoadSpec],
        host_capabilities: &BTreeSet<String>,
        router: Arc<dyn HostServiceRouter>,
        _scope: &AbiExecutionScope,
        leases: &BTreeMap<String, CallLease>,
    ) -> Result<Box<dyn AdapterGeneration>, LoomError> {
        self.load_generation_inner(generation, specs, host_capabilities, router, Some(leases))
            .await
    }
}

impl StaticRustAdapter {
    async fn load_generation_inner(
        &self,
        generation: u64,
        specs: &[ExtensionLoadSpec],
        host_capabilities: &BTreeSet<String>,
        router: Arc<dyn HostServiceRouter>,
        leases: Option<&BTreeMap<String, CallLease>>,
    ) -> Result<Box<dyn AdapterGeneration>, LoomError> {
        let mut contributions = ExtensionContributionSet::new();
        let mut load_errors = Vec::new();
        let mut loaded = Vec::new();

        for spec in specs {
            let initial_lease = leases.and_then(|map| map.get(&spec.id).cloned());
            match self.build_one(
                spec,
                host_capabilities,
                generation,
                router.clone(),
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
            generation,
            contributions,
            load_errors,
            extensions: loaded,
            router,
        }))
    }
}
