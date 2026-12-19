#![allow(dead_code)]

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::{
    BoxFuture, Hook, HookDecision, HookEvent, LoomError, Middleware, ModelProvider, ModelRequest,
    ModelStream, PromptSection, SystemPrompt, Tool, ToolCallContext, ToolContext, ToolResult,
};
use loom_ext::{
    CommandContext, CommandHandler, DEFAULT_ENTRY, EntrySink, EventHandler, Extension,
    ExtensionContext, ExtensionEvent, ExtensionManifest, STANDARD_CAPABILITIES,
    SessionShutdownReason,
};
use serde_json::{Value, json};

pub fn manifest_with_requires(name: &str, requires: &[&str]) -> ExtensionManifest {
    ExtensionManifest {
        name: name.to_string(),
        version: "1.0.0".to_string(),
        api_version: None,
        entry: DEFAULT_ENTRY.to_string(),
        runtime: None,
        requires: requires.iter().map(|token| token.to_string()).collect(),
        sha256: None,
        description: None,
        skills: Vec::new(),
        prompts: Vec::new(),
        themes: Vec::new(),
        subagents: Vec::new(),
        resource_filters: Vec::new(),
        metadata: Default::default(),
        host_compat: None,
        config_schema: None,
        depends_on: Vec::new(),
        order: None,
    }
}

pub fn manifest(name: &str) -> ExtensionManifest {
    manifest_with_requires(name, STANDARD_CAPABILITIES)
}

pub struct TestTool {
    pub name: String,
    pub description: String,
}

#[async_trait]
impl Tool for TestTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> Value {
        json!({ "type": "object" })
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text(format!("tool:{}", self.name))
    }
}

pub fn tool(name: &str) -> Arc<dyn Tool> {
    Arc::new(TestTool {
        name: name.to_string(),
        description: format!("tool {name}"),
    })
}

pub struct TestProvider {
    pub name: String,
}

impl ModelProvider for TestProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn stream(&self, _request: ModelRequest) -> ModelStream {
        use futures::StreamExt;
        futures::stream::empty().boxed()
    }
}

pub fn provider(name: &str) -> Arc<dyn ModelProvider> {
    Arc::new(TestProvider {
        name: name.to_string(),
    })
}

pub struct EchoCommand {
    pub prefix: String,
}

#[async_trait]
impl CommandHandler for EchoCommand {
    async fn execute(&self, args: &str, _ctx: &CommandContext) -> Result<String, LoomError> {
        Ok(format!("{}:{args}", self.prefix))
    }
}

pub struct RecordingHandler {
    pub label: String,
    pub log: Arc<Mutex<Vec<String>>>,
    pub fail: bool,
}

#[async_trait]
impl EventHandler for RecordingHandler {
    async fn handle(
        &self,
        event: &ExtensionEvent,
        ctx: &ExtensionContext,
    ) -> Result<(), LoomError> {
        self.log.lock().unwrap().push(format!(
            "{}:{}:{}:g{}",
            self.label,
            event.kind(),
            ctx.extension_id(),
            ctx.generation()
        ));
        if self.fail {
            Err(LoomError::new(
                loom_core::ErrorKind::Internal,
                "handler boom",
            ))
        } else {
            Ok(())
        }
    }
}

pub fn recording_handler(
    label: &str,
    log: &Arc<Mutex<Vec<String>>>,
    fail: bool,
) -> Arc<dyn EventHandler> {
    Arc::new(RecordingHandler {
        label: label.to_string(),
        log: Arc::clone(log),
        fail,
    })
}

pub struct RecordingHook {
    pub label: String,
    pub log: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Hook for RecordingHook {
    async fn before_tool_call(
        &self,
        _call: &mut ToolCallContext,
    ) -> Result<HookDecision, LoomError> {
        Ok(HookDecision::Continue)
    }

    async fn on_event(&self, _event: &HookEvent) -> Result<(), LoomError> {
        self.log.lock().unwrap().push(self.label.clone());
        Ok(())
    }
}

pub fn recording_hook(label: &str, log: &Arc<Mutex<Vec<String>>>) -> Arc<dyn Hook> {
    Arc::new(RecordingHook {
        label: label.to_string(),
        log: Arc::clone(log),
    })
}

pub struct RecordingMiddleware {
    pub label: String,
}

#[async_trait]
impl Middleware for RecordingMiddleware {
    async fn system_prompt(
        &self,
        mut prompt: SystemPrompt,
        next: loom_core::SystemPromptNext,
    ) -> Result<SystemPrompt, loom_core::LoomError> {
        prompt
            .sections
            .push(PromptSection::new(self.label.clone(), "", ""));
        next(prompt).await
    }
}

pub fn recording_middleware(label: &str) -> Arc<dyn Middleware> {
    Arc::new(RecordingMiddleware {
        label: label.to_string(),
    })
}

pub async fn run_system_prompt_chain(registry: &loom_core::MiddlewareRegistry) -> Vec<String> {
    let terminal = |prompt: SystemPrompt| -> BoxFuture<'static, SystemPrompt> {
        Box::pin(async move { prompt })
    };
    let prompt = registry
        .run_system_prompt(SystemPrompt::default(), terminal)
        .await
        .expect("system prompt chain succeeds");
    prompt
        .sections
        .into_iter()
        .map(|section| section.id)
        .collect()
}

pub struct MemorySink {
    entries: Mutex<Vec<(String, Value)>>,
}

impl MemorySink {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            entries: Mutex::new(Vec::new()),
        })
    }

    pub fn entries(&self) -> Vec<(String, Value)> {
        self.entries.lock().unwrap().clone()
    }
}

impl EntrySink for MemorySink {
    fn append_entry(&self, namespace: &str, data: Value) -> Result<String, LoomError> {
        let mut entries = self.entries.lock().unwrap();
        entries.push((namespace.to_string(), data));
        Ok(format!("entry-{}", entries.len()))
    }
}

pub struct LifecycleExtension {
    pub label: String,
    pub log: Arc<Mutex<Vec<String>>>,
    pub fail_start: bool,
    pub fail_shutdown: bool,
}

#[async_trait]
impl Extension for LifecycleExtension {
    async fn session_start(&mut self, ctx: &ExtensionContext) -> Result<(), LoomError> {
        self.log
            .lock()
            .unwrap()
            .push(format!("{}:start:g{}", self.label, ctx.generation()));
        if self.fail_start {
            Err(LoomError::new(
                loom_core::ErrorKind::Internal,
                "start failed",
            ))
        } else {
            Ok(())
        }
    }

    async fn session_shutdown(
        &mut self,
        reason: SessionShutdownReason,
        ctx: &ExtensionContext,
    ) -> Result<(), LoomError> {
        self.log.lock().unwrap().push(format!(
            "{}:shutdown:{reason:?}:g{}",
            self.label,
            ctx.generation()
        ));
        if self.fail_shutdown {
            Err(LoomError::new(
                loom_core::ErrorKind::Internal,
                "shutdown failed",
            ))
        } else {
            Ok(())
        }
    }
}
