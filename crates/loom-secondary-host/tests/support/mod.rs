#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use loom_core::{
    Hook, LoomError, Middleware, ModelCallNext, ModelRequest, ModelStream, PromptSection, Tool,
    ToolAnnotations, ToolContext, ToolResult,
};
use loom_runtime::{
    EnvKeys, ProviderModelConfig, ProviderSettings, ResolvedModel, RuntimeConfig, RuntimeHooks,
    RuntimeSession, SessionOptions, SessionPaths, build_catalog, no_env, resolve_model,
};
use loom_testing::{MemoryBlobStore, MemorySessionStore};
use tempfile::TempDir;

pub const STATE_DIR_NAME: &str = ".secondary-state";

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
            models: vec![ProviderModelConfig {
                id: model.to_string(),
                context_window: Some(32_000),
                max_output_tokens: Some(4_000),
                ..ProviderModelConfig::default()
            }],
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
    async fn on_system_prompt(&self, sections: &mut Vec<PromptSection>) -> Result<(), LoomError> {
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
    async fn model_call(&self, request: ModelRequest, next: ModelCallNext) -> ModelStream {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        next(request).await
    }
}
