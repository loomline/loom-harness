use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::{
    ContentBlock, ContextItem, ContextTrust, Hook, IdentityRequestProjector, LoomError, Message,
    MessageProvenance, ModelEvent, RequestContext, Role, StopReason, Tool, ToolContext, ToolResult,
};
use loom_embed::{
    AgentEndReason, EmbeddingBuilder, MemoryApiKeyStore, ModelCapabilities, ModelCatalog,
    ModelInfo, RuntimeConfig, RuntimeHooks,
};
use loom_runtime::{
    ContextReport, ContextReportObserver, ContextToolsConfig, deterministic_session_cache_key,
};
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};
use serde_json::{Value, json};

struct CapturingObserver(Mutex<Vec<ContextReport>>);

impl CapturingObserver {
    fn new() -> Arc<Self> {
        Arc::new(Self(Mutex::new(Vec::new())))
    }

    fn reports(&self) -> Vec<ContextReport> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl ContextReportObserver for CapturingObserver {
    fn on_report(&self, report: &ContextReport) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(report.clone());
    }
}

struct EmbedGoalHook;

#[async_trait]
impl Hook for EmbedGoalHook {
    async fn request_context(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _context: &RequestContext<'_>,
    ) -> Result<Vec<ContextItem>, LoomError> {
        Ok(vec![
            ContextItem::new(
                vec![ContentBlock::text("Embed goal: stay in memory")],
                MessageProvenance {
                    source: "embed:goal".to_string(),
                    trust: ContextTrust::Trusted,
                    kind: "goal".to_string(),
                },
            )
            .with_priority(ContextItem::PRIORITY_GOAL),
        ])
    }
}

struct LargeInMemoryTool(String);

#[async_trait]
impl Tool for LargeInMemoryTool {
    fn name(&self) -> &str {
        "large_mem"
    }

    fn description(&self) -> &str {
        "emit large in-memory payload"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    fn is_read_only(&self) -> bool {
        true
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text(self.0.clone())
    }
}

fn embed_catalog() -> ModelCatalog {
    let mut catalog = ModelCatalog::new();
    catalog.insert(ModelInfo::new(
        "embed-model",
        "embed-provider",
        ModelCapabilities {
            context_window: 64_000,
            max_output_tokens: 4_096,
            input_modalities: vec![loom_providers::Modality::Text],
            output_modalities: vec![loom_providers::Modality::Text],
            tool_call: true,
            reasoning: false,
            prompt_caching: true,
            structured_output: Default::default(),
            pricing: None,
            ..Default::default()
        },
    ));
    catalog
}

fn embed_config(output_budget_chars: Option<usize>, prompt_cache: bool) -> RuntimeConfig {
    RuntimeConfig {
        model: Some("embed-model".to_string()),
        provider: Some("embed-provider".to_string()),
        permission_mode: Some("bypass".to_string()),
        output_budget_chars,
        prompt_cache: Some(prompt_cache),
        ..RuntimeConfig::default()
    }
}

#[tokio::test]
async fn in_memory_embed_host_composes_full_context_engineering_stack() {
    let observer = CapturingObserver::new();
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message {
            role: Role::Assistant,
            content: vec![ContentBlock::tool_call("c1", "large_mem", json!({}))],
            stop_reason: Some(StopReason::ToolUse),
            usage: None,
            provider: None,
            model: None,
            provenance: None,
        })],
        vec![ModelEvent::Message(Message::assistant_text("embedded ok"))],
    ]));

    let mut session = EmbeddingBuilder::in_memory()
        .with_config(embed_config(Some(400), true))
        .with_model_catalog(embed_catalog())
        .with_api_key_store(Arc::new(MemoryApiKeyStore::new()))
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_provider(provider.clone())
        .with_hooks(
            RuntimeHooks::new()
                .with_tool(Arc::new(LargeInMemoryTool("M".repeat(2_000))))
                .with_hook(Arc::new(EmbedGoalHook))
                .with_context_tools(ContextToolsConfig::enabled())
                .with_context_report_observer(observer.clone()),
        )
        .build_session()
        .expect("in-memory embedded session builds");

    let reason = session
        .run_prompt("run embedded context stack")
        .await
        .expect("prompt succeeds");
    assert_eq!(reason, AgentEndReason::Completed);

    let reqs = provider.requests();
    assert_eq!(reqs.len(), 2);
    let expected_key = deterministic_session_cache_key(session.session_id());
    assert_eq!(
        reqs[0].prompt_cache_key.as_deref(),
        Some(expected_key.as_str())
    );
    assert!(reqs[0].ephemeral_tail.iter().any(|m| {
        m.content.iter().any(|b| match b {
            ContentBlock::Text { text } => text
                .contains("[context-item source=\"embed:goal\" trust=\"trusted\" kind=\"goal\"]"),
            _ => false,
        })
    }));
    // Oversized tool output spilled to MemoryBlobStore with blob:<sha256> handle.
    let truncated_has_blob = reqs[1].messages.iter().flat_map(|m| &m.content).any(|b| {
        matches!(
            b,
            ContentBlock::ToolResult { content, .. }
                if content.iter().any(|inner| matches!(inner, ContentBlock::Text { text } if text.contains("handle blob:")))
        )
    });
    assert!(truncated_has_blob, "expected externalized blob handle");

    let reports = observer.reports();
    assert_eq!(reports.len(), 2);
    assert!(
        reports
            .iter()
            .all(|r| r.first_unexpected_divergence.is_none())
    );
}

#[tokio::test]
async fn in_memory_embed_host_can_disable_all_optional_context_policies() {
    let raw_payload = "VERBATIM_EMBED_OUTPUT_".repeat(120);
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message {
            role: Role::Assistant,
            content: vec![ContentBlock::tool_call("c1", "large_mem", json!({}))],
            stop_reason: Some(StopReason::ToolUse),
            usage: None,
            provider: None,
            model: None,
            provenance: None,
        })],
        vec![ModelEvent::Message(Message::assistant_text("disabled ok"))],
    ]));

    let mut session = EmbeddingBuilder::in_memory()
        .with_config(embed_config(None, false))
        .with_model_catalog(embed_catalog())
        .with_api_key_store(Arc::new(MemoryApiKeyStore::new()))
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_provider(provider.clone())
        .with_hooks(
            RuntimeHooks::new()
                .with_tool(Arc::new(LargeInMemoryTool(raw_payload.clone())))
                .with_hook(Arc::new(EmbedGoalHook))
                .with_request_projector(Arc::new(IdentityRequestProjector))
                .without_s3_budget()
                .without_provenance_formatter()
                .without_loop_guard()
                .with_context_tools(ContextToolsConfig::disabled()),
        )
        .build_session()
        .expect("in-memory disabled session builds");

    let reason = session
        .run_prompt("run disabled embedded stack")
        .await
        .expect("prompt succeeds");
    assert_eq!(reason, AgentEndReason::Completed);
    assert!(session.session().last_context_report().is_none());

    let reqs = provider.requests();
    assert_eq!(reqs.len(), 2);
    assert!(reqs[0].prompt_cache_key.is_none());
    let s3_raw =
        reqs[0].ephemeral_tail.iter().flat_map(|m| &m.content).any(
            |b| matches!(b, ContentBlock::Text { text } if text == "Embed goal: stay in memory"),
        );
    assert!(s3_raw, "unformatted S3 text should pass through unchanged");

    let exact_output = reqs[1].messages.iter().flat_map(|m| &m.content).any(|b| {
        matches!(
            b,
            ContentBlock::ToolResult { content, .. }
                if content.iter().any(|inner| matches!(inner, ContentBlock::Text { text } if *text == raw_payload))
        )
    });
    assert!(
        exact_output,
        "disabled output budget must not truncate tool result"
    );
}
