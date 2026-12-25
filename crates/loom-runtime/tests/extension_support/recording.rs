#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{ErrorKind, LoomError};
use loom_ext::abi::{
    AbiExecutionScope, AdapterGeneration, AdapterPreview, BusEnvelope, CallLease,
    ExtensionContributionSet, ExtensionLoadError, ExtensionLoadSpec, HostServiceRouter,
    LifecycleEvent, RuntimeAdapter, SessionStartReason,
};
use loom_ext_host::{NativeExtension, StaticRustAdapter};
use loom_runtime::{ExtensionSourceContext, ExtensionSourceOutput, RuntimeExtensionSource};
use serde_json::json;

use super::lock;

pub struct RecordingSource {
    specs: Mutex<Vec<ExtensionLoadSpec>>,
    load_errors: Mutex<Vec<ExtensionLoadError>>,
    contexts: Mutex<Vec<ExtensionSourceContext>>,
    calls: AtomicUsize,
}

impl RecordingSource {
    pub fn new(specs: Vec<ExtensionLoadSpec>) -> Self {
        Self {
            specs: Mutex::new(specs),
            load_errors: Mutex::new(Vec::new()),
            contexts: Mutex::new(Vec::new()),
            calls: AtomicUsize::new(0),
        }
    }

    pub fn set_specs(&self, specs: Vec<ExtensionLoadSpec>) {
        *lock(&self.specs) = specs;
    }

    pub fn set_load_errors(&self, errors: Vec<ExtensionLoadError>) {
        *lock(&self.load_errors) = errors;
    }

    pub fn contexts(&self) -> Vec<ExtensionSourceContext> {
        lock(&self.contexts).clone()
    }

    pub fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl RuntimeExtensionSource for RecordingSource {
    async fn discover(
        &self,
        ctx: &ExtensionSourceContext,
    ) -> Result<ExtensionSourceOutput, LoomError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        lock(&self.contexts).push(ctx.clone());
        let specs = lock(&self.specs).clone();
        let errors = lock(&self.load_errors).clone();
        Ok(ExtensionSourceOutput::new(specs).with_load_errors(errors))
    }
}

pub struct RecordingAdapter {
    runtime_kind: String,
    extensions: Mutex<Vec<Arc<dyn NativeExtension>>>,
    preview_extensions: Mutex<Option<Vec<Arc<dyn NativeExtension>>>>,
    load_errors: Mutex<Vec<ExtensionLoadError>>,
    runtime_errors: Mutex<Vec<ExtensionLoadError>>,
    log: Arc<Mutex<Vec<String>>>,
    scopes: Arc<Mutex<Vec<AbiExecutionScope>>>,
    capabilities_seen: Mutex<Vec<BTreeSet<String>>>,
    preview_calls: AtomicUsize,
    load_calls: AtomicUsize,
    start_error: Arc<Mutex<Option<String>>>,
}

impl RecordingAdapter {
    pub fn new(extensions: Vec<Arc<dyn NativeExtension>>) -> Self {
        Self {
            runtime_kind: "native".to_string(),
            extensions: Mutex::new(extensions),
            preview_extensions: Mutex::new(None),
            load_errors: Mutex::new(Vec::new()),
            runtime_errors: Mutex::new(Vec::new()),
            log: Arc::new(Mutex::new(Vec::new())),
            scopes: Arc::new(Mutex::new(Vec::new())),
            capabilities_seen: Mutex::new(Vec::new()),
            preview_calls: AtomicUsize::new(0),
            load_calls: AtomicUsize::new(0),
            start_error: Arc::new(Mutex::new(None)),
        }
    }

    pub fn empty() -> Self {
        Self::new(Vec::new())
    }

    pub fn set_extensions(&self, extensions: Vec<Arc<dyn NativeExtension>>) {
        *lock(&self.extensions) = extensions;
    }

    pub fn set_preview_extensions(&self, extensions: Option<Vec<Arc<dyn NativeExtension>>>) {
        *lock(&self.preview_extensions) = extensions;
    }

    pub fn set_load_errors(&self, errors: Vec<ExtensionLoadError>) {
        *lock(&self.load_errors) = errors;
    }

    pub fn set_runtime_errors(&self, errors: Vec<ExtensionLoadError>) {
        *lock(&self.runtime_errors) = errors;
    }

    pub fn set_start_error(&self, message: Option<&str>) {
        *lock(&self.start_error) = message.map(str::to_string);
    }

    pub fn specs(&self) -> Vec<ExtensionLoadSpec> {
        lock(&self.extensions)
            .iter()
            .map(|ext| ExtensionLoadSpec {
                id: ext.id().to_string(),
                origin: ext.origin(),
                manifest: ext.manifest(),
                root_dir: None,
                config: json!({}),
                consented_capabilities: None,
            })
            .collect()
    }

    pub fn log(&self) -> Vec<String> {
        lock(&self.log).clone()
    }

    pub fn scopes(&self) -> Vec<AbiExecutionScope> {
        lock(&self.scopes).clone()
    }

    pub fn capabilities_seen(&self) -> Vec<BTreeSet<String>> {
        lock(&self.capabilities_seen).clone()
    }

    pub fn preview_calls(&self) -> usize {
        self.preview_calls.load(Ordering::SeqCst)
    }

    pub fn load_calls(&self) -> usize {
        self.load_calls.load(Ordering::SeqCst)
    }

    pub fn count_logged(&self, needle: &str) -> usize {
        lock(&self.log)
            .iter()
            .filter(|entry| entry.contains(needle))
            .count()
    }
}

struct RecordingGeneration {
    inner: Box<dyn AdapterGeneration>,
    log: Arc<Mutex<Vec<String>>>,
    scopes: Arc<Mutex<Vec<AbiExecutionScope>>>,
    start_error: Arc<Mutex<Option<String>>>,
    runtime_errors: Mutex<Vec<ExtensionLoadError>>,
}

#[async_trait]
impl AdapterGeneration for RecordingGeneration {
    fn generation(&self) -> u64 {
        self.inner.generation()
    }

    fn contributions(&self) -> &ExtensionContributionSet {
        self.inner.contributions()
    }

    fn load_errors(&self) -> &[ExtensionLoadError] {
        self.inner.load_errors()
    }

    fn set_active_scope(&self, scope: AbiExecutionScope) {
        lock(&self.log).push(format!("set_active_scope:{}", scope.session_id));
        lock(&self.scopes).push(scope.clone());
        self.inner.set_active_scope(scope);
    }

    fn scoped_contributions(&self, scope: AbiExecutionScope) -> ExtensionContributionSet {
        lock(&self.log).push(format!("scoped:{}", scope.session_id));
        self.inner.scoped_contributions(scope)
    }

    fn with_call_leases(
        &self,
        scope: AbiExecutionScope,
        leases: &BTreeMap<String, CallLease>,
    ) -> ExtensionContributionSet {
        lock(&self.log).push(format!("scoped:{}", scope.session_id));
        self.inner.with_call_leases(scope, leases)
    }

    fn take_runtime_errors(&self) -> Vec<ExtensionLoadError> {
        std::mem::take(&mut *lock(&self.runtime_errors))
    }

    async fn dispatch_lifecycle(
        &self,
        event: LifecycleEvent,
        scope: AbiExecutionScope,
    ) -> Result<(), LoomError> {
        let label = match &event {
            LifecycleEvent::SessionStart { reason, .. } => format!("session_start:{reason:?}"),
            LifecycleEvent::SessionShutdown { reason } => format!("session_shutdown:{reason:?}"),
            LifecycleEvent::AgentSettled { .. } => "agent_settled".to_string(),
            other => format!("{other:?}"),
        };
        lock(&self.log).push(label);
        if matches!(
            event,
            LifecycleEvent::SessionStart {
                reason: SessionStartReason::Switch,
                ..
            }
        ) && let Some(msg) = lock(&self.start_error).clone()
        {
            return Err(LoomError::new(ErrorKind::InvalidRequest, msg));
        }
        self.inner.dispatch_lifecycle(event, scope).await
    }

    async fn dispatch_lifecycle_with_leases(
        &self,
        event: LifecycleEvent,
        scope: AbiExecutionScope,
        leases: &BTreeMap<String, CallLease>,
    ) -> Result<(), LoomError> {
        let label = match &event {
            LifecycleEvent::SessionStart { reason, .. } => format!("session_start:{reason:?}"),
            LifecycleEvent::SessionShutdown { reason } => format!("session_shutdown:{reason:?}"),
            LifecycleEvent::AgentSettled { .. } => "agent_settled".to_string(),
            other => format!("{other:?}"),
        };
        lock(&self.log).push(label);
        if matches!(
            event,
            LifecycleEvent::SessionStart {
                reason: SessionStartReason::Switch,
                ..
            }
        ) && let Some(msg) = lock(&self.start_error).clone()
        {
            return Err(LoomError::new(ErrorKind::InvalidRequest, msg));
        }
        self.inner
            .dispatch_lifecycle_with_leases(event, scope, leases)
            .await
    }

    async fn dispatch_bus(&self, envelope: BusEnvelope) -> Result<(), LoomError> {
        self.inner.dispatch_bus(envelope).await
    }

    async fn dispatch_bus_with_leases(
        &self,
        envelope: BusEnvelope,
        leases: &BTreeMap<String, CallLease>,
    ) -> Result<(), LoomError> {
        self.inner.dispatch_bus_with_leases(envelope, leases).await
    }

    async fn shutdown(&self, grace: Duration) -> Result<(), LoomError> {
        lock(&self.log).push("shutdown".to_string());
        self.inner.shutdown(grace).await
    }
}

#[async_trait]
impl RuntimeAdapter for RecordingAdapter {
    fn runtime_kind(&self) -> &str {
        &self.runtime_kind
    }

    async fn preview(
        &self,
        specs: &[ExtensionLoadSpec],
        host_capabilities: &BTreeSet<String>,
    ) -> Result<AdapterPreview, LoomError> {
        self.preview_calls.fetch_add(1, Ordering::SeqCst);
        lock(&self.log).push("preview".to_string());
        let preview_override = lock(&self.preview_extensions).clone();
        let effective_exts = preview_override
            .clone()
            .unwrap_or_else(|| lock(&self.extensions).clone());
        let mut static_adapter = StaticRustAdapter::new();
        for ext in effective_exts {
            static_adapter = static_adapter.with_extension(ext);
        }
        let effective_specs = if preview_override.is_some() || specs.is_empty() {
            static_adapter.extension_specs()
        } else {
            specs.to_vec()
        };
        static_adapter
            .preview(&effective_specs, host_capabilities)
            .await
    }

    async fn load_generation(
        &self,
        generation: u64,
        specs: &[ExtensionLoadSpec],
        host_capabilities: &BTreeSet<String>,
        router: Arc<dyn HostServiceRouter>,
    ) -> Result<Box<dyn AdapterGeneration>, LoomError> {
        self.load_calls.fetch_add(1, Ordering::SeqCst);
        lock(&self.log).push(format!("load_generation:{generation}"));
        lock(&self.capabilities_seen).push(host_capabilities.clone());
        let exts = lock(&self.extensions).clone();
        let mut static_adapter = StaticRustAdapter::new();
        for ext in exts {
            static_adapter = static_adapter.with_extension(ext);
        }
        let inner = static_adapter
            .load_generation(generation, specs, host_capabilities, router)
            .await?;
        let runtime_errors = std::mem::take(&mut *lock(&self.runtime_errors));
        Ok(Box::new(RecordingGeneration {
            inner,
            log: Arc::clone(&self.log),
            scopes: Arc::clone(&self.scopes),
            start_error: Arc::clone(&self.start_error),
            runtime_errors: Mutex::new(runtime_errors),
        }))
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
        self.load_calls.fetch_add(1, Ordering::SeqCst);
        lock(&self.log).push(format!("load_generation:{generation}"));
        lock(&self.capabilities_seen).push(host_capabilities.clone());
        let exts = lock(&self.extensions).clone();
        let mut static_adapter = StaticRustAdapter::new();
        for ext in exts {
            static_adapter = static_adapter.with_extension(ext);
        }
        let inner = static_adapter
            .load_generation_with_leases(
                generation,
                specs,
                host_capabilities,
                router,
                scope,
                leases,
            )
            .await?;
        let runtime_errors = std::mem::take(&mut *lock(&self.runtime_errors));
        Ok(Box::new(RecordingGeneration {
            inner,
            log: Arc::clone(&self.log),
            scopes: Arc::clone(&self.scopes),
            start_error: Arc::clone(&self.start_error),
            runtime_errors: Mutex::new(runtime_errors),
        }))
    }
}
