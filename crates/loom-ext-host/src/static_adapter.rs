//! Native Rust runtime adapter implementing [`loom_ext::abi::RuntimeAdapter`].
//!
//! Allows built-in and host-compiled Rust extensions to participate in the same
//! preview, validation, capability gating, lifecycle, and reload pipeline as
//! scripting and out-of-process RPC runtimes.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::LoomError;
use loom_ext::abi::{
    AbiExecutionScope, AbiManifest, AdapterGeneration, AdapterPreview, BusEnvelope,
    COMPACTION_REGISTER, ExtensionContribution, ExtensionContributionSet, ExtensionLoadError,
    ExtensionLoadSpec, ExtensionOrigin, HostServiceRouter, LifecycleEvent, RESOURCE_REGISTER,
    ResourceKind, RuntimeAdapter, SKILL_REGISTER, ServiceCall, ServiceError, TEMPLATE_REGISTER,
    THEME_REGISTER, validate_tool_read_only_consistency,
};
use serde_json::Value;
use tracing::warn;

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

/// Active generation produced by [`StaticRustAdapter`].
pub struct StaticAdapterGeneration {
    generation: u64,
    contributions: ExtensionContributionSet,
    load_errors: Vec<ExtensionLoadError>,
    extensions: Vec<Arc<dyn NativeExtension>>,
    router: Arc<dyn HostServiceRouter>,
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

    async fn dispatch_lifecycle(
        &self,
        event: LifecycleEvent,
        scope: AbiExecutionScope,
    ) -> Result<(), LoomError> {
        for ext in &self.extensions {
            if let Err(err) = ext
                .on_lifecycle(
                    event.clone(),
                    scope.clone(),
                    self.generation,
                    self.router.clone(),
                )
                .await
            {
                warn!(
                    extension = ext.id(),
                    generation = self.generation,
                    error = %err.message,
                    "native extension lifecycle handler failed"
                );
            }
        }
        Ok(())
    }

    async fn dispatch_bus(&self, envelope: BusEnvelope) -> Result<(), LoomError> {
        for ext in &self.extensions {
            if let Err(err) = ext.on_bus(envelope.clone(), self.router.clone()).await {
                warn!(
                    extension = ext.id(),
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
        for ext in &self.extensions {
            if let Err(err) = ext.on_shutdown(grace).await {
                warn!(
                    extension = ext.id(),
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
    ) -> Result<(Arc<dyn NativeExtension>, ExtensionContribution), ExtensionLoadError> {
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

        let contribution = ext
            .build_contributions_for(generation, router)
            .map_err(|err| {
                ExtensionLoadError::new(spec.id.clone(), NATIVE_RUNTIME_KIND, err.message)
            })?;

        for tool in &contribution.tools {
            validate_tool_read_only_consistency(tool.tool.as_ref()).map_err(|err| {
                ExtensionLoadError::new(spec.id.clone(), NATIVE_RUNTIME_KIND, err.message)
            })?;
        }
        contribution.validate().map_err(|err| {
            ExtensionLoadError::new(spec.id.clone(), NATIVE_RUNTIME_KIND, err.message)
        })?;
        validate_resource_capabilities(&spec.id, &contribution, &grants)?;
        if contribution.compaction_handler.is_some() && !grants.contains(COMPACTION_REGISTER) {
            return Err(ExtensionLoadError::new(
                spec.id.clone(),
                NATIVE_RUNTIME_KIND,
                format!("compaction handler requires capability `{COMPACTION_REGISTER}`"),
            ));
        }

        Ok((ext, contribution))
    }
}

fn validate_resource_capabilities(
    extension_id: &str,
    contribution: &ExtensionContribution,
    grants: &BTreeSet<String>,
) -> Result<(), ExtensionLoadError> {
    for resource in &contribution.resources {
        if resource.name.trim().is_empty() {
            return Err(ExtensionLoadError::new(
                extension_id,
                NATIVE_RUNTIME_KIND,
                format!("extension `{extension_id}` registered a resource with an empty name"),
            ));
        }
        let allowed = match &resource.kind {
            ResourceKind::Skill => {
                grants.contains(SKILL_REGISTER) || grants.contains(RESOURCE_REGISTER)
            }
            ResourceKind::Prompt => {
                grants.contains(TEMPLATE_REGISTER) || grants.contains(RESOURCE_REGISTER)
            }
            ResourceKind::Theme => {
                grants.contains(THEME_REGISTER) || grants.contains(RESOURCE_REGISTER)
            }
            ResourceKind::Custom(_) => grants.contains(RESOURCE_REGISTER),
        };
        if !allowed {
            let required = match &resource.kind {
                ResourceKind::Skill => format!("{SKILL_REGISTER}` or `{RESOURCE_REGISTER}"),
                ResourceKind::Prompt => format!("{TEMPLATE_REGISTER}` or `{RESOURCE_REGISTER}"),
                ResourceKind::Theme => format!("{THEME_REGISTER}` or `{RESOURCE_REGISTER}"),
                ResourceKind::Custom(_) => RESOURCE_REGISTER.to_string(),
            };
            return Err(ExtensionLoadError::new(
                extension_id,
                NATIVE_RUNTIME_KIND,
                format!(
                    "resource `{}` requires capability `{required}`",
                    resource.name
                ),
            ));
        }
    }
    Ok(())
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

    async fn preview(
        &self,
        specs: &[ExtensionLoadSpec],
        host_capabilities: &BTreeSet<String>,
    ) -> Result<AdapterPreview, LoomError> {
        let router: Arc<dyn HostServiceRouter> = Arc::new(PreviewServiceRouter);
        let mut preview = AdapterPreview::default();
        for spec in specs {
            match self.build_one(spec, host_capabilities, 0, router.clone()) {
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
        let mut contributions = ExtensionContributionSet::new();
        let mut load_errors = Vec::new();
        let mut loaded = Vec::new();

        for spec in specs {
            match self.build_one(spec, host_capabilities, generation, router.clone()) {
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
