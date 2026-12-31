#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::Arc;

use loom_core::{AgentEvent, ModelProvider, Tool, ToolAnnotations, ToolContext, ToolResult};
use loom_providers::{MemoryApiKeyStore, ModelCatalog};
use loom_runtime::{
    EnvKeys, ProviderModelConfig, ProviderSettings, ResolvedModel, RuntimeConfig, RuntimeHooks,
    RuntimeSession, SessionEventSink, SessionOptions, SessionPaths, no_env, resolve_model,
    try_build_catalog_with_base,
};
use loom_testing::{MemoryBlobStore, MemorySessionStore};
use tempfile::TempDir;

pub struct TestEnv {
    pub dir: TempDir,
    pub workspace: PathBuf,
    pub config_dir: PathBuf,
    pub store: Arc<MemorySessionStore>,
    pub blob: Arc<MemoryBlobStore>,
    pub api_keys: Arc<MemoryApiKeyStore>,
}

impl TestEnv {
    pub fn new() -> Self {
        let dir = tempdir();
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
            api_keys: Arc::new(MemoryApiKeyStore::new()),
        }
    }

    pub fn paths(&self) -> SessionPaths {
        SessionPaths::new(&self.workspace, ".host-state").with_config_dir(&self.config_dir)
    }

    pub fn options(&self) -> SessionOptions {
        SessionOptions::new()
            .with_session_store(self.store.clone())
            .with_blob_store(self.blob.clone())
            .with_api_key_store(self.api_keys.clone())
    }

    pub fn resolved(&self, config: &RuntimeConfig, model: &str) -> ResolvedModel {
        let catalog = try_build_catalog_with_base(config, ModelCatalog::builtin()).unwrap();
        resolve_model(
            config,
            &catalog,
            &EnvKeys::new("HOST_MODEL", "HOST_PROVIDER", "HOST_BASE_URL"),
            model,
            &no_env,
        )
        .unwrap()
    }

    pub fn start(
        &self,
        config: RuntimeConfig,
        model: &str,
        provider: Option<Arc<dyn ModelProvider>>,
        hooks: RuntimeHooks,
    ) -> RuntimeSession {
        self.start_with_options(config, model, provider, self.options(), hooks)
    }

    pub fn start_with_options(
        &self,
        config: RuntimeConfig,
        model: &str,
        provider: Option<Arc<dyn ModelProvider>>,
        options: SessionOptions,
        hooks: RuntimeHooks,
    ) -> RuntimeSession {
        let resolved = self.resolved(&config, model);
        RuntimeSession::new(self.paths(), config, resolved, provider, options, hooks).unwrap()
    }
}

pub fn tempdir() -> TempDir {
    tempfile::tempdir().unwrap()
}

pub fn custom_provider_config(provider: &str, kind: &str, models: &[&str]) -> RuntimeConfig {
    let mut config = RuntimeConfig::default();
    config.providers.insert(
        provider.to_string(),
        ProviderSettings {
            kind: kind.to_string(),
            base_url: Some("http://localhost:1".to_string()),
            api_key_env: Some("CUSTOM_API_KEY".to_string()),
            prompt_cache: None,
            cache_retention: None,
            api: None,
            request_flavor: None,
            compat: None,
            models: models
                .iter()
                .map(|id| ProviderModelConfig {
                    id: (*id).to_string(),
                    context_window: Some(32_000),
                    max_output_tokens: Some(4_000),
                    supports_images: None,
                    reasoning: None,
                    prompt_caching: None,
                    supports_tool_call: None,
                    pricing: None,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        },
    );
    config
}

pub fn bypass_config(model: &str) -> RuntimeConfig {
    let mut config = custom_provider_config("openai", "anthropic", &[model]);
    config.model = Some(model.to_string());
    config.permission_mode = Some("bypass".to_string());
    config
}

pub fn default_mode_config(model: &str) -> RuntimeConfig {
    let mut config = custom_provider_config("openai", "anthropic", &[model]);
    config.model = Some(model.to_string());
    config
}

pub struct TestTool {
    pub name: &'static str,
    pub annotations: ToolAnnotations,
    pub read_only: bool,
    pub result: String,
}

impl TestTool {
    pub fn new(name: &'static str) -> Self {
        Self {
            name,
            annotations: ToolAnnotations::default(),
            read_only: false,
            result: format!("{name}:ok"),
        }
    }

    pub fn read_only(mut self) -> Self {
        self.read_only = true;
        self.annotations.read_only_hint = true;
        self
    }

    pub fn annotations(mut self, annotations: ToolAnnotations) -> Self {
        self.annotations = annotations;
        self
    }

    pub fn result(mut self, result: impl Into<String>) -> Self {
        self.result = result.into();
        self
    }
}

#[async_trait::async_trait]
impl Tool for TestTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "session test tool"
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }

    fn annotations(&self) -> ToolAnnotations {
        self.annotations.clone()
    }

    fn is_read_only(&self) -> bool {
        self.read_only
    }

    async fn execute(&self, _args: serde_json::Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text(self.result.clone())
    }
}

pub struct RecordingSink {
    pub events: std::sync::Mutex<Vec<AgentEvent>>,
}

impl RecordingSink {
    pub fn new() -> Self {
        Self {
            events: std::sync::Mutex::new(Vec::new()),
        }
    }

    pub fn events(&self) -> Vec<AgentEvent> {
        self.events.lock().unwrap().clone()
    }
}

impl SessionEventSink for RecordingSink {
    fn on_event(&self, event: &AgentEvent) {
        self.events.lock().unwrap().push(event.clone());
    }
}
