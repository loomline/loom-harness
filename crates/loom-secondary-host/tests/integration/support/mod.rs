#![allow(dead_code)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::StreamExt;
use loom_core::{
    Hook, LoomError, Message, Middleware, MiddlewareContext, ModelEvent, ModelProvider,
    ModelRequest, ModelStream, Next, PromptSection, Tool, ToolAnnotations, ToolContext, ToolResult,
};
use loom_ext::abi::{
    ABI_API_VERSION, AbiExecutionScope, AbiManifest, HostCapabilities, STANDARD_CAPABILITIES,
};
use loom_runtime::{
    EnvKeys, ProviderModelConfig, ProviderSettings, ResolvedModel, RuntimeConfig, RuntimeHooks,
    RuntimeSession, SessionOptions, SessionPaths, build_catalog, no_env, resolve_model,
};
use loom_testing::{MemoryBlobStore, MemorySessionStore};
use serde_json::Value;
use tempfile::TempDir;

pub const STATE_DIR_NAME: &str = ".secondary-state";

pub fn execution_scope(session: &str) -> AbiExecutionScope {
    AbiExecutionScope::root(session)
}

/// Writes a static package manifest, entry, and skill under `dir`.
pub fn write_host_package(dir: &Path, name: &str) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(
        dir.join("manifest.toml"),
        format!(
            "name = \"{name}\"\nversion = \"1.0.0\"\napi_version = \"1\"\nentry = \"main.lua\"\nskills = [\"skills/{name}.md\"]\n"
        ),
    )
    .unwrap();
    std::fs::write(dir.join("main.lua"), "-- package\n").unwrap();
    let skill = dir.join(format!("skills/{name}.md"));
    std::fs::create_dir_all(skill.parent().unwrap()).unwrap();
    std::fs::write(
        &skill,
        format!("---\nname: {name}-skill\ndescription: {name} skill\n---\n{name} body.\n"),
    )
    .unwrap();
    dir.to_path_buf()
}

pub struct HostEnv {
    pub dir: TempDir,
    pub workspace: PathBuf,
    pub config_dir: PathBuf,
    pub store: Arc<MemorySessionStore>,
    pub blob: Arc<MemoryBlobStore>,
}

impl HostEnv {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let config_dir = dir.path().join("config");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&config_dir).unwrap();
        Self {
            dir,
            workspace,
            config_dir,
            store: Arc::new(MemorySessionStore::new()),
            blob: Arc::new(MemoryBlobStore::new()),
        }
    }

    pub fn paths(&self) -> SessionPaths {
        SessionPaths::new(&self.workspace, STATE_DIR_NAME).with_config_dir(&self.config_dir)
    }

    pub fn options(&self) -> SessionOptions {
        SessionOptions::new()
            .with_session_store(self.store.clone())
            .with_blob_store(self.blob.clone())
    }

    pub fn resolved(&self, config: &RuntimeConfig, model: &str) -> ResolvedModel {
        let catalog = build_catalog(config);
        resolve_model(
            config,
            &catalog,
            &EnvKeys::new(
                "SECONDARY_MODEL",
                "SECONDARY_PROVIDER",
                "SECONDARY_BASE_URL",
            ),
            model,
            &no_env,
        )
        .unwrap()
    }

    pub fn start(
        &self,
        config: RuntimeConfig,
        model: &str,
        provider: Option<Arc<dyn loom_core::ModelProvider>>,
        options: SessionOptions,
        hooks: RuntimeHooks,
    ) -> RuntimeSession {
        let resolved = self.resolved(&config, model);
        RuntimeSession::new(self.paths(), config, resolved, provider, options, hooks).unwrap()
    }
}

pub fn host_config(model: &str, permission_mode: Option<&str>) -> RuntimeConfig {
    let mut config = RuntimeConfig {
        model: Some(model.to_string()),
        permission_mode: permission_mode.map(str::to_string),
        ..RuntimeConfig::default()
    };
    config.providers.insert(
        "host-openai".to_string(),
        ProviderSettings {
            kind: "anthropic".to_string(),
            base_url: Some("http://localhost:1".to_string()),
            api_key_env: Some("HOST_API_KEY".to_string()),
            prompt_cache: None,
            cache_retention: None,
            api: None,
            request_flavor: None,
            compat: None,
            models: vec![ProviderModelConfig {
                id: model.to_string(),
                context_window: Some(32_000),
                max_output_tokens: Some(4_000),
                ..ProviderModelConfig::default()
            }],
            ..Default::default()
        },
    );
    config
}

pub struct HostTool {
    pub name: &'static str,
    pub result: String,
    pub annotations: ToolAnnotations,
}

impl HostTool {
    pub fn new(name: &'static str, result: impl Into<String>) -> Self {
        Self {
            name,
            result: result.into(),
            annotations: ToolAnnotations::default(),
        }
    }

    pub fn annotations(mut self, annotations: ToolAnnotations) -> Self {
        self.annotations = annotations;
        self
    }
}

#[async_trait]
impl Tool for HostTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "secondary host test tool"
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }

    fn annotations(&self) -> ToolAnnotations {
        self.annotations.clone()
    }

    async fn execute(&self, _args: serde_json::Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text(self.result.clone())
    }
}

pub struct HostPromptHook;

#[async_trait]
impl Hook for HostPromptHook {
    async fn on_system_prompt(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        sections: &mut Vec<PromptSection>,
    ) -> Result<(), LoomError> {
        sections.push(PromptSection::new(
            "host-hook",
            "Host Hook",
            "secondary host hook prompt",
        ));
        Ok(())
    }
}

pub struct CountingMiddleware {
    pub calls: Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait]
impl Middleware for CountingMiddleware {
    async fn model_call(
        &self,
        _ctx: &MiddlewareContext<'_>,
        request: ModelRequest,
        next: Next<ModelRequest, ModelStream>,
    ) -> ModelStream {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        next.call(request).await.unwrap()
    }
}

pub fn abi_manifest(name: &str, runtime: &str) -> AbiManifest {
    AbiManifest {
        id: name.to_string(),
        name: name.to_string(),
        version: "1.0.0".to_string(),
        api_version: ABI_API_VERSION,
        runtime: Some(runtime.to_string()),
        requires: STANDARD_CAPABILITIES
            .iter()
            .map(|token| (*token).to_string())
            .collect(),
        ..AbiManifest::default()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct CapturedSourceContext {
    pub workspace_root: PathBuf,
    pub state_dir: PathBuf,
    pub state_dir_name: String,
    pub config_dir: Option<PathBuf>,
    pub extension_configs: BTreeMap<String, Value>,
    pub package_dirs: Vec<PathBuf>,
    pub workspace_trusted: bool,
    pub host_capabilities: HostCapabilities,
}

impl CapturedSourceContext {
    pub fn from_context(ctx: &loom_runtime::ExtensionSourceContext) -> Self {
        Self {
            workspace_root: ctx.layout.workspace_root().to_path_buf(),
            state_dir: ctx.layout.state_dir(),
            state_dir_name: ctx.layout.state_dir_name().to_string(),
            config_dir: ctx.layout.config_dir().map(PathBuf::from),
            extension_configs: ctx.extension_configs.clone(),
            package_dirs: ctx.package_dirs.clone(),
            workspace_trusted: ctx.workspace_trusted,
            host_capabilities: ctx.host_capabilities.clone(),
        }
    }
}

pub struct RecordingSource {
    specs: Vec<loom_ext::abi::ExtensionLoadSpec>,
    contexts: Mutex<Vec<CapturedSourceContext>>,
    calls: AtomicUsize,
}

impl RecordingSource {
    pub fn new(specs: Vec<loom_ext::abi::ExtensionLoadSpec>) -> Self {
        Self {
            specs,
            contexts: Mutex::new(Vec::new()),
            calls: AtomicUsize::new(0),
        }
    }

    pub fn contexts(&self) -> Vec<CapturedSourceContext> {
        self.contexts
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    pub fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl loom_runtime::RuntimeExtensionSource for RecordingSource {
    async fn discover(
        &self,
        ctx: &loom_runtime::ExtensionSourceContext,
    ) -> Result<loom_runtime::ExtensionSourceOutput, LoomError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.contexts
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(CapturedSourceContext::from_context(ctx));
        Ok(loom_runtime::ExtensionSourceOutput::new(self.specs.clone()))
    }
}

/// Provider that yields one partial delta and then blocks until the turn is
/// cancelled; flipping `set_hanging(false)` makes it complete immediately.
pub struct HangingProvider {
    hang: AtomicBool,
    requests: Mutex<Vec<ModelRequest>>,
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
        self.requests
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .len()
    }
}

impl ModelProvider for HangingProvider {
    fn name(&self) -> &str {
        "hanging"
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        self.requests
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(request);
        if self.hang.load(Ordering::SeqCst) {
            futures::stream::once(async {
                ModelEvent::TextDelta {
                    index: 0,
                    delta: "partial".to_string(),
                }
            })
            .chain(futures::stream::pending())
            .boxed()
        } else {
            futures::stream::once(async {
                ModelEvent::Message(Message::assistant_text("completed"))
            })
            .boxed()
        }
    }
}
