#![allow(dead_code)]

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::message::{ContentBlock, Message, Role, StopReason};
use loom_core::provider::ModelRequest;
use loom_core::{
    LoomError, ModelEvent, ResultCompactability, Tool, ToolAnnotations, ToolContext, ToolExposure,
    ToolResult,
};
use loom_runtime::{
    ContextReport, ContextReportObserver, EnvKeys, ProviderModelConfig, ProviderSettings,
    RuntimeConfig, RuntimeHooks, RuntimeSession, SessionOptions, SessionPaths, build_catalog,
    no_env, resolve_model,
};
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};
use serde_json::{Value, json};
use tempfile::TempDir;

pub struct BenchEnv {
    pub _dir: TempDir,
    pub workspace: std::path::PathBuf,
    pub config_dir: std::path::PathBuf,
    pub store: Arc<MemorySessionStore>,
    pub blob: Arc<MemoryBlobStore>,
}

impl BenchEnv {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let config_dir = dir.path().join("config");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&config_dir).unwrap();
        Self {
            _dir: dir,
            workspace,
            config_dir,
            store: Arc::new(MemorySessionStore::new()),
            blob: Arc::new(MemoryBlobStore::new()),
        }
    }

    pub fn options(&self) -> SessionOptions {
        SessionOptions::new()
            .with_session_store(self.store.clone())
            .with_blob_store(self.blob.clone())
    }

    pub fn start(
        &self,
        config: RuntimeConfig,
        provider: Arc<ScriptedProvider>,
        hooks: RuntimeHooks,
    ) -> RuntimeSession {
        self.start_with_options(config, provider, self.options(), hooks)
    }

    pub fn start_with_options(
        &self,
        config: RuntimeConfig,
        provider: Arc<ScriptedProvider>,
        options: SessionOptions,
        hooks: RuntimeHooks,
    ) -> RuntimeSession {
        let paths =
            SessionPaths::new(&self.workspace, ".eval-state").with_config_dir(&self.config_dir);
        let catalog = build_catalog(&config);
        let resolved = resolve_model(
            &config,
            &catalog,
            &EnvKeys::new("EVAL_MODEL", "EVAL_PROVIDER", "EVAL_BASE_URL"),
            "eval-model",
            &no_env,
        )
        .unwrap();
        RuntimeSession::new(paths, config, resolved, Some(provider), options, hooks).unwrap()
    }

    pub fn resume(
        &self,
        config: RuntimeConfig,
        session_id: &str,
        provider: Arc<ScriptedProvider>,
        hooks: RuntimeHooks,
    ) -> RuntimeSession {
        self.resume_with_options(config, session_id, provider, self.options(), hooks)
    }

    pub fn resume_with_options(
        &self,
        config: RuntimeConfig,
        session_id: &str,
        provider: Arc<ScriptedProvider>,
        options: SessionOptions,
        hooks: RuntimeHooks,
    ) -> RuntimeSession {
        let paths =
            SessionPaths::new(&self.workspace, ".eval-state").with_config_dir(&self.config_dir);
        let catalog = build_catalog(&config);
        let resolved = resolve_model(
            &config,
            &catalog,
            &EnvKeys::new("EVAL_MODEL", "EVAL_PROVIDER", "EVAL_BASE_URL"),
            "eval-model",
            &no_env,
        )
        .unwrap();
        RuntimeSession::resume(
            paths,
            config,
            resolved,
            session_id,
            Some(provider),
            options,
            hooks,
        )
        .unwrap()
    }
}

pub fn bench_config() -> RuntimeConfig {
    let mut config = RuntimeConfig {
        model: Some("eval-model".to_string()),
        permission_mode: Some("bypass".to_string()),
        prompt_cache: Some(true),
        ..RuntimeConfig::default()
    };
    config.providers.insert(
        "eval-provider".to_string(),
        ProviderSettings {
            kind: "anthropic".to_string(),
            base_url: Some("http://localhost:1".to_string()),
            api_key_env: Some("EVAL_API_KEY".to_string()),
            prompt_cache: Some(true),
            cache_retention: None,
            api: None,
            request_flavor: None,
            compat: None,
            models: vec![ProviderModelConfig {
                id: "eval-model".to_string(),
                context_window: Some(128_000),
                max_output_tokens: Some(4_096),
                ..ProviderModelConfig::default()
            }],
            ..Default::default()
        },
    );
    config
}

pub struct RecordingObserver {
    reports: Mutex<Vec<ContextReport>>,
}

impl RecordingObserver {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            reports: Mutex::new(Vec::new()),
        })
    }

    pub fn reports(&self) -> Vec<ContextReport> {
        self.reports
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl ContextReportObserver for RecordingObserver {
    fn on_report(&self, report: &ContextReport) {
        self.reports
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(report.clone());
    }
}

pub fn tool_call_event(id: &str, name: &str, arguments: Value) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message {
        role: Role::Assistant,
        content: vec![ContentBlock::tool_call(id, name, arguments)],
        stop_reason: Some(StopReason::ToolUse),
        usage: None,
        provider: None,
        model: None,
        provenance: None,
    })]
}

pub fn assistant_text_event(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant_text(text))]
}

pub fn s3_text(request: &ModelRequest) -> String {
    request
        .ephemeral_tail
        .iter()
        .flat_map(|msg| msg.content.iter())
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn tool_result_text(request: &ModelRequest, call_id: &str) -> Option<(String, bool, bool)> {
    for msg in &request.messages {
        for block in &msg.content {
            if let ContentBlock::ToolResult {
                tool_call_id,
                content,
                is_error,
                synthetic,
                ..
            } = block
                && tool_call_id == call_id
            {
                let text = content
                    .iter()
                    .filter_map(|inner| match inner {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                return Some((text, *is_error, *synthetic));
            }
        }
    }
    None
}

pub struct StaticTool {
    pub name: &'static str,
    pub description: &'static str,
    pub output: String,
    pub is_error: bool,
    pub exposure: ToolExposure,
    pub compactability: ResultCompactability,
}

impl StaticTool {
    pub fn ok(name: &'static str, output: impl Into<String>) -> Self {
        Self {
            name,
            description: "deterministic test tool",
            output: output.into(),
            is_error: false,
            exposure: ToolExposure::Direct,
            compactability: ResultCompactability::Default,
        }
    }

    pub fn err(name: &'static str, output: impl Into<String>) -> Self {
        Self {
            name,
            description: "deterministic error tool",
            output: output.into(),
            is_error: true,
            exposure: ToolExposure::Direct,
            compactability: ResultCompactability::Default,
        }
    }

    pub fn with_exposure(mut self, exposure: ToolExposure) -> Self {
        self.exposure = exposure;
        self
    }

    pub fn with_description(mut self, description: &'static str) -> Self {
        self.description = description;
        self
    }

    pub fn with_compactability(mut self, compactability: ResultCompactability) -> Self {
        self.compactability = compactability;
        self
    }
}

#[async_trait]
impl Tool for StaticTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        self.description
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "step": { "type": "integer" },
                "tag": { "type": "string" }
            }
        })
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn exposure(&self) -> ToolExposure {
        self.exposure
    }

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations {
            read_only_hint: true,
            ..ToolAnnotations::default()
        }
    }

    fn result_compactability(&self) -> ResultCompactability {
        self.compactability
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> ToolResult {
        if self.is_error {
            ToolResult::error(self.output.clone())
        } else if let Some(step) = args.get("step").and_then(Value::as_u64) {
            ToolResult::text(format!("{} step={step}", self.output))
        } else {
            ToolResult::text(self.output.clone())
        }
    }
}

pub struct StepEchoTool;

#[async_trait]
impl Tool for StepEchoTool {
    fn name(&self) -> &str {
        "step_op"
    }

    fn description(&self) -> &str {
        "Execute one numbered step deterministically"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "step": { "type": "integer" }
            },
            "required": ["step"]
        })
    }

    fn is_read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> ToolResult {
        let step = args.get("step").and_then(Value::as_u64).unwrap_or(0);
        ToolResult::text(format!("completed step {step}"))
    }
}

pub fn ensure_ok_reason(
    result: Result<loom_core::AgentEndReason, LoomError>,
) -> loom_core::AgentEndReason {
    result.expect("session turn should complete without error")
}
