#![allow(dead_code)]

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use loom_core::{
    AgentEvent, CancellationToken, ErrorKind, Hook, LoomError, Message, Middleware, ModelProvider,
    ModelRequest, ModelStream, PromptSection, SystemPrompt, SystemPromptNext, Tool, ToolContext,
    ToolResult, UserInputBroker,
};
use loom_ext::abi::{
    ABI_API_VERSION, AbiCommand, AbiExecutionScope, AbiManifest, AbiResourceDiscoveryHook,
    AbiSessionMutationHandler, AdapterGeneration, AdapterPreview, BusEnvelope, CommandContext,
    CommandOutcome, ExtensionContribution, ExtensionContributionSet, ExtensionLoadError,
    ExtensionLoadSpec, ExtensionOrigin, HostServiceRouter, LifecycleEvent, NamedMiddleware,
    ProviderContribution, ResourceContribution, ResourceKind, RichCommandSpec, RuntimeAdapter,
    SERVICE_INPUT_ADMISSION, SERVICE_JOBS, SERVICE_SESSION_CONTROL, SERVICE_SESSION_LOG,
    SERVICE_UI, STANDARD_CAPABILITIES, ServiceCall, ServiceError, SessionMutation,
    SessionMutationDecision, SessionStartReason, ToolContribution,
};
use loom_ext_host::{CompositeExtensionHost, NativeExtension, StaticRustAdapter};
use loom_packages::{
    LockedPackage, Lockfile, PackageResult, PackageValidator, package_tree_digest,
};
use loom_resources::{
    DiscoveredResources, PromptContribution, ResourceDiscoveryContext, ResourceSet,
    SkillContribution,
};
use loom_runtime::{
    ExtensionHostSpec, ExtensionSourceContext, ExtensionSourceOutput, RuntimeExtensionSource,
};
use serde_json::{Value, json};

pub fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

pub fn standard_requires() -> Vec<String> {
    STANDARD_CAPABILITIES
        .iter()
        .copied()
        .chain([
            "jobs:submit",
            "jobs:cancel",
            "jobs:read",
            "turn:read",
            "ui:descriptor",
        ])
        .map(str::to_string)
        .collect()
}

pub fn ext_manifest(id: &str, requires: Vec<String>) -> AbiManifest {
    AbiManifest {
        id: id.to_string(),
        name: id.to_string(),
        version: "1.0.0".to_string(),
        api_version: ABI_API_VERSION,
        runtime: Some("native".to_string()),
        requires,
        ..AbiManifest::default()
    }
}

pub fn ext_spec(id: &str, requires: Vec<String>) -> ExtensionLoadSpec {
    ExtensionLoadSpec {
        id: id.to_string(),
        origin: ExtensionOrigin::extension(id),
        manifest: ext_manifest(id, requires),
        root_dir: None,
        config: json!({}),
        consented_capabilities: None,
    }
}

pub fn skill_resource(name: &str, description: &str, body: &str) -> ResourceContribution {
    ResourceContribution {
        kind: ResourceKind::Skill,
        name: name.to_string(),
        path: None,
        content: Some(body.to_string()),
        metadata: json!({ "description": description }),
    }
}

pub fn template_resource(name: &str, description: &str, body: &str) -> ResourceContribution {
    ResourceContribution {
        kind: ResourceKind::Prompt,
        name: name.to_string(),
        path: None,
        content: Some(body.to_string()),
        metadata: json!({ "description": description }),
    }
}

pub fn theme_resource(name: &str, description: &str, data: Value) -> ResourceContribution {
    ResourceContribution {
        kind: ResourceKind::Theme,
        name: name.to_string(),
        path: None,
        content: None,
        metadata: json!({ "description": description, "data": data }),
    }
}

pub async fn invoke_service(
    host: &CompositeExtensionHost,
    extension_id: &str,
    generation: u64,
    scope: AbiExecutionScope,
    service: &str,
    method: &str,
    params: Value,
) -> Result<Value, ServiceError> {
    host.router()
        .invoke(ServiceCall {
            extension_id: extension_id.to_string(),
            generation,
            scope,
            cancel: CancellationToken::new(),
            service: service.to_string(),
            method: method.to_string(),
            params,
            lease: None,
        })
        .await
}

pub fn all_service_caps() -> Vec<String> {
    standard_requires()
}

pub fn spec_with(
    adapter: Arc<dyn RuntimeAdapter>,
    source: Arc<dyn RuntimeExtensionSource>,
) -> ExtensionHostSpec {
    ExtensionHostSpec::new()
        .with_default_runtime("native")
        .with_adapter(adapter)
        .with_source(source)
}

pub fn spec_for_ext(ext: Arc<dyn NativeExtension>) -> ExtensionHostSpec {
    let adapter = Arc::new(StaticRustAdapter::new().with_extension(ext));
    let source = Arc::new(RecordingSource::new(adapter.extension_specs()));
    spec_with(adapter, source)
}

pub fn simple_ext_spec(id: &str) -> ExtensionHostSpec {
    let ext = Arc::new(TestExt::new(id));
    spec_for_ext(ext)
}

pub fn service_names() -> [&'static str; 5] {
    [
        SERVICE_INPUT_ADMISSION,
        SERVICE_JOBS,
        SERVICE_SESSION_CONTROL,
        SERVICE_SESSION_LOG,
        SERVICE_UI,
    ]
}

type LifecycleFn = Arc<
    dyn Fn(
            LifecycleEvent,
            AbiExecutionScope,
            u64,
            Arc<dyn HostServiceRouter>,
        ) -> futures::future::BoxFuture<'static, Result<(), LoomError>>
        + Send
        + Sync,
>;

type BusFn = Arc<
    dyn Fn(
            BusEnvelope,
            Arc<dyn HostServiceRouter>,
        ) -> futures::future::BoxFuture<'static, Result<(), LoomError>>
        + Send
        + Sync,
>;

pub struct TestExt {
    id: String,
    manifest: AbiManifest,
    tools: Vec<Arc<dyn Tool>>,
    hooks: Vec<Arc<dyn Hook>>,
    middlewares: Vec<NamedMiddleware>,
    providers: Vec<ProviderContribution>,
    commands: Vec<Arc<dyn AbiCommand>>,
    resources: Vec<ResourceContribution>,
    discovery_hooks: Vec<Arc<dyn AbiResourceDiscoveryHook>>,
    session_mutations: Vec<Arc<dyn AbiSessionMutationHandler>>,
    bus_topics: Vec<String>,
    lifecycle_handler: Option<LifecycleFn>,
    bus_handler: Option<BusFn>,
}

impl TestExt {
    pub fn new(id: &str) -> Self {
        Self {
            id: id.to_string(),
            manifest: ext_manifest(id, all_service_caps()),
            tools: Vec::new(),
            hooks: Vec::new(),
            middlewares: Vec::new(),
            providers: Vec::new(),
            commands: Vec::new(),
            resources: Vec::new(),
            discovery_hooks: Vec::new(),
            session_mutations: Vec::new(),
            bus_topics: Vec::new(),
            lifecycle_handler: None,
            bus_handler: None,
        }
    }

    pub fn with_requires(mut self, requires: Vec<String>) -> Self {
        self.manifest.requires = requires;
        self
    }

    pub fn with_tool(mut self, tool: Arc<dyn Tool>) -> Self {
        self.tools.push(tool);
        self
    }

    pub fn with_hook(mut self, hook: Arc<dyn Hook>) -> Self {
        self.hooks.push(hook);
        self
    }

    pub fn with_middleware(mut self, id: impl Into<String>, mw: Arc<dyn Middleware>) -> Self {
        self.middlewares.push(NamedMiddleware::new(id, mw));
        self
    }

    pub fn with_provider(
        mut self,
        name: impl Into<String>,
        provider: Arc<dyn ModelProvider>,
    ) -> Self {
        self.providers
            .push(ProviderContribution::new(name, provider));
        self
    }

    pub fn with_command(mut self, command: Arc<dyn AbiCommand>) -> Self {
        self.commands.push(command);
        self
    }

    pub fn with_resource(mut self, resource: ResourceContribution) -> Self {
        self.resources.push(resource);
        self
    }

    pub fn with_skill(self, name: &str, description: &str, body: &str) -> Self {
        self.with_resource(skill_resource(name, description, body))
    }

    pub fn with_template(self, name: &str, description: &str, body: &str) -> Self {
        self.with_resource(template_resource(name, description, body))
    }

    pub fn with_discovery_hook(mut self, hook: Arc<dyn AbiResourceDiscoveryHook>) -> Self {
        self.discovery_hooks.push(hook);
        self
    }

    pub fn with_session_mutation(mut self, handler: Arc<dyn AbiSessionMutationHandler>) -> Self {
        self.session_mutations.push(handler);
        self
    }

    pub fn with_bus_topic(mut self, topic: impl Into<String>) -> Self {
        self.bus_topics.push(topic.into());
        self
    }

    pub fn with_lifecycle<F, Fut>(mut self, f: F) -> Self
    where
        F: Fn(LifecycleEvent, AbiExecutionScope, u64, Arc<dyn HostServiceRouter>) -> Fut
            + Send
            + Sync
            + 'static,
        Fut: std::future::Future<Output = Result<(), LoomError>> + Send + 'static,
    {
        self.lifecycle_handler = Some(Arc::new(move |ev, scope, generation, router| {
            Box::pin(f(ev, scope, generation, router))
        }));
        self
    }

    pub fn with_bus_handler<F, Fut>(mut self, f: F) -> Self
    where
        F: Fn(BusEnvelope, Arc<dyn HostServiceRouter>) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<(), LoomError>> + Send + 'static,
    {
        self.bus_handler = Some(Arc::new(move |env, router| Box::pin(f(env, router))));
        self
    }
}

#[async_trait]
impl NativeExtension for TestExt {
    fn id(&self) -> &str {
        &self.id
    }

    fn origin(&self) -> ExtensionOrigin {
        ExtensionOrigin::extension(&self.id)
    }

    fn manifest(&self) -> AbiManifest {
        self.manifest.clone()
    }

    fn build_contributions(
        &self,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        let mut contribution = ExtensionContribution::new(&self.id, self.origin());
        for tool in &self.tools {
            contribution
                .tools
                .push(ToolContribution::new(self.origin(), tool.clone()));
        }
        contribution.hooks.extend(self.hooks.iter().cloned());
        contribution
            .middlewares
            .extend(self.middlewares.iter().cloned());
        contribution
            .providers
            .extend(self.providers.iter().cloned());
        contribution.commands.extend(self.commands.iter().cloned());
        contribution
            .resources
            .extend(self.resources.iter().cloned());
        contribution
            .resource_discovery_hooks
            .extend(self.discovery_hooks.iter().cloned());
        contribution.session_mutations.extend(
            self.session_mutations
                .iter()
                .map(|handler| (self.id.clone(), handler.clone())),
        );
        Ok(contribution)
    }

    async fn on_lifecycle(
        &self,
        event: LifecycleEvent,
        scope: AbiExecutionScope,
        generation: u64,
        router: Arc<dyn HostServiceRouter>,
    ) -> Result<(), LoomError> {
        if let Some(handler) = &self.lifecycle_handler {
            handler(event, scope, generation, router).await?;
        }
        Ok(())
    }

    async fn on_bus(
        &self,
        envelope: BusEnvelope,
        router: Arc<dyn HostServiceRouter>,
    ) -> Result<(), LoomError> {
        if let Some(handler) = &self.bus_handler {
            handler(envelope, router).await?;
        }
        Ok(())
    }
}

pub struct TestCommand {
    spec: RichCommandSpec,
    prefix: String,
}

impl TestCommand {
    pub fn new(name: &str, description: &str, prefix: &str) -> Self {
        Self {
            spec: RichCommandSpec {
                name: name.to_string(),
                description: Some(description.to_string()),
                ..RichCommandSpec::new(name)
            },
            prefix: prefix.to_string(),
        }
    }
}

#[async_trait]
impl AbiCommand for TestCommand {
    fn spec(&self) -> RichCommandSpec {
        self.spec.clone()
    }

    async fn execute(&self, args: &str, _ctx: CommandContext) -> Result<CommandOutcome, LoomError> {
        Ok(CommandOutcome {
            output: Some(format!("{}:{args}", self.prefix)),
            output_mode: None,
        })
    }
}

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

    async fn dispatch_bus(&self, envelope: BusEnvelope) -> Result<(), LoomError> {
        self.inner.dispatch_bus(envelope).await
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
}

pub struct NamedTool {
    name: &'static str,
}

impl NamedTool {
    pub fn new(name: &'static str) -> Self {
        Self { name }
    }
}

#[async_trait]
impl Tool for NamedTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "support test tool"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text(format!("{}:ok", self.name))
    }
}

pub struct MarkerHook;

#[async_trait]
impl Hook for MarkerHook {
    async fn on_system_prompt(&self, sections: &mut Vec<PromptSection>) -> Result<(), LoomError> {
        sections.push(PromptSection::new(
            "ext-marker-hook",
            "Extension Hook",
            "marker-hook",
        ));
        Ok(())
    }
}

pub struct MarkerMiddleware;

#[async_trait]
impl Middleware for MarkerMiddleware {
    async fn system_prompt(
        &self,
        mut prompt: SystemPrompt,
        next: SystemPromptNext,
    ) -> Result<SystemPrompt, LoomError> {
        prompt.sections.push(PromptSection::new(
            "ext-marker-middleware",
            "Extension Middleware",
            "marker-middleware",
        ));
        next(prompt).await
    }
}

pub struct RecordingAbiDiscoveryHook {
    pub contexts: Mutex<Vec<ResourceDiscoveryContext>>,
    pub calls: AtomicUsize,
    pub delay_ms: u64,
}

impl RecordingAbiDiscoveryHook {
    pub fn new() -> Self {
        Self {
            contexts: Mutex::new(Vec::new()),
            calls: AtomicUsize::new(0),
            delay_ms: 0,
        }
    }

    pub fn with_delay(delay_ms: u64) -> Self {
        Self {
            delay_ms,
            ..Self::new()
        }
    }
}

#[async_trait]
impl AbiResourceDiscoveryHook for RecordingAbiDiscoveryHook {
    async fn discover(
        &self,
        context: Value,
        _scope: &AbiExecutionScope,
    ) -> Result<Value, LoomError> {
        if self.delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(self.delay_ms)).await;
        }
        let parsed: ResourceDiscoveryContext = serde_json::from_value(context)
            .map_err(|err| LoomError::new(ErrorKind::InvalidRequest, err.to_string()))?;
        lock(&self.contexts).push(parsed);
        self.calls.fetch_add(1, Ordering::SeqCst);
        let discovered = DiscoveredResources {
            skills: vec![SkillContribution {
                name: "hook-skill".to_string(),
                description: "Hook skill".to_string(),
                body: "Hook body.".to_string(),
                disable_model_invocation: false,
                allowed_tools: None,
            }],
            templates: vec![PromptContribution {
                name: "hook-template".to_string(),
                description: Some("Hook template".to_string()),
                body: "Hook $1".to_string(),
            }],
            themes: Vec::new(),
        };
        serde_json::to_value(discovered)
            .map_err(|err| LoomError::new(ErrorKind::Internal, err.to_string()))
    }
}

pub struct RecordingUserInput {
    pub prompts: Mutex<Vec<String>>,
    answer: String,
}

impl RecordingUserInput {
    pub fn new(answer: impl Into<String>) -> Self {
        Self {
            prompts: Mutex::new(Vec::new()),
            answer: answer.into(),
        }
    }
}

#[async_trait]
impl UserInputBroker for RecordingUserInput {
    async fn request_user_input(&self, prompt: &str) -> Result<String, LoomError> {
        lock(&self.prompts).push(prompt.to_string());
        Ok(self.answer.clone())
    }
}

#[derive(Default)]
pub struct RecordingSerializer {
    pub calls: AtomicUsize,
}

impl loom_app_server::ChildEventSerializer for RecordingSerializer {
    fn serialize(&self, run: &mut dyn FnMut()) {
        self.calls.fetch_add(1, Ordering::SeqCst);
        run();
    }
}

pub struct RecordingValidator {
    pub calls: Mutex<Vec<String>>,
}

impl RecordingValidator {
    pub fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
        }
    }
}

impl PackageValidator for RecordingValidator {
    fn validate(
        &self,
        manifest: &loom_ext::abi::AbiManifest,
        _package_dir: &Path,
    ) -> PackageResult<()> {
        lock(&self.calls).push(manifest.name.clone());
        Ok(())
    }
}

pub struct RecordingMutation {
    pub mutations: Mutex<Vec<SessionMutation>>,
    veto: Option<String>,
    pub delay_ms: u64,
}

impl RecordingMutation {
    pub fn continuing() -> Self {
        Self {
            mutations: Mutex::new(Vec::new()),
            veto: None,
            delay_ms: 0,
        }
    }

    pub fn vetoing(reason: impl Into<String>) -> Self {
        Self {
            mutations: Mutex::new(Vec::new()),
            veto: Some(reason.into()),
            delay_ms: 0,
        }
    }

    pub fn with_delay(mut self, delay_ms: u64) -> Self {
        self.delay_ms = delay_ms;
        self
    }
}

#[async_trait]
impl AbiSessionMutationHandler for RecordingMutation {
    async fn before_mutation(
        &self,
        mutation: &SessionMutation,
        _scope: &AbiExecutionScope,
    ) -> Result<SessionMutationDecision, LoomError> {
        if self.delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(self.delay_ms)).await;
        }
        lock(&self.mutations).push(mutation.clone());
        Ok(match &self.veto {
            Some(reason) => SessionMutationDecision::Veto(reason.clone()),
            None => SessionMutationDecision::Continue,
        })
    }
}

pub struct HangingProvider {
    hang: AtomicBool,
    pub requests: Mutex<Vec<ModelRequest>>,
}

impl HangingProvider {
    pub fn new() -> Self {
        Self {
            hang: AtomicBool::new(true),
            requests: Mutex::new(Vec::new()),
        }
    }

    pub fn set_hanging(&self, hanging: bool) {
        self.hang.store(hanging, Ordering::SeqCst);
    }

    pub fn request_count(&self) -> usize {
        lock(&self.requests).len()
    }
}

impl ModelProvider for HangingProvider {
    fn name(&self) -> &str {
        "hanging"
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        lock(&self.requests).push(request);
        if self.hang.load(Ordering::SeqCst) {
            futures::stream::once(async {
                loom_core::ModelEvent::TextDelta {
                    index: 0,
                    delta: "partial".to_string(),
                }
            })
            .chain(futures::stream::pending())
            .boxed()
        } else {
            futures::stream::once(async {
                loom_core::ModelEvent::Message(Message::assistant_text("completed"))
            })
            .boxed()
        }
    }
}

pub fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

pub fn write_locked_user_package(
    config_dir: &Path,
    workspace: &Path,
    state_dir_name: &str,
    package: &str,
) {
    let layout =
        loom_layout::WorkspaceLayout::new(workspace, state_dir_name).with_config_dir(config_dir);
    let package_dir = layout
        .user_packages_dir()
        .unwrap()
        .join(package)
        .join("1.0.0");
    write_file(
        &package_dir.join("manifest.toml"),
        &format!("name = \"{package}\"\nversion = \"1.0.0\"\nskills = [\"skills/{package}.md\"]\n"),
    );
    write_file(&package_dir.join("main.lua"), "-- package\n");
    write_file(
        &package_dir.join(format!("skills/{package}.md")),
        &format!("---\nname: {package}-skill\ndescription: package skill\n---\nPackage body.\n"),
    );
    let root = layout.user_packages_dir().unwrap();
    let lock_path = layout.user_packages_lockfile().unwrap();
    let relative = package_dir.strip_prefix(&root).unwrap();
    let digest = package_tree_digest(&package_dir).unwrap();
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let mut lockfile = Lockfile::load(&lock_path).unwrap();
    lockfile.upsert(LockedPackage {
        name: package.to_string(),
        version: "1.0.0".to_string(),
        source: format!("local:{}", package_dir.display()),
        source_origin: None,
        resolved: Default::default(),
        capabilities: Vec::new(),
        installed_path: Some(relative.to_string_lossy().replace('\\', "/")),
        digest: Some(digest),
        dependencies: Vec::new(),
        linked: false,
        local_path: None,
        provenance: None,
        previous: None,
    });
    lockfile.save(&lock_path).unwrap();
}

pub fn extension_resources_by_name(resources: &ResourceSet) -> Vec<String> {
    resources
        .skills
        .iter()
        .map(|skill| skill.name.clone())
        .collect()
}

pub fn event_kinds(events: &[AgentEvent]) -> Vec<String> {
    events
        .iter()
        .map(|event| {
            match event {
                AgentEvent::AgentEnd { .. } => "agent_end",
                AgentEvent::MessageEnd { .. } => "message_end",
                AgentEvent::AgentStart => "agent_start",
                _ => "other",
            }
            .to_string()
        })
        .collect()
}

pub fn assistant_message_text(message: &Message) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            loom_core::ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

pub fn error_contains(error: &LoomError, needle: &str) -> bool {
    error.message.contains(needle)
}
