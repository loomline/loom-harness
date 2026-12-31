//! Secondary-host proof exercising BM25 `tool_search`, `LazyGroupLoader`, and
//! branch-aware persisted activation without `loom-coding-agent`.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::event::ModelEvent;
use loom_core::{
    AgentEndReason, CancellationToken, ContentBlock, Message, Tool, ToolContext, ToolExposure,
    ToolGroup, ToolOrigin, ToolResult, Toolkit,
};
use loom_providers::{MemoryApiKeyStore, ModelCatalog};
use loom_runtime::tools::{
    LazyGroupLoadOutcome, LazyGroupLoader, toolkit_with_tool_search_and_loader,
};
use loom_runtime::{
    EnvKeys, ProviderModelConfig, ProviderSettings, RuntimeConfig, RuntimeHooks, RuntimeSession,
    SessionOptions, SessionPaths, no_env, resolve_model, try_build_catalog_with_base,
};
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};
use serde_json::{Value, json};
use tempfile::tempdir;

struct HostTool {
    name: &'static str,
    description: &'static str,
}

#[async_trait]
impl Tool for HostTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        self.description
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    fn exposure(&self) -> ToolExposure {
        ToolExposure::Deferred
    }

    fn namespace(&self) -> Option<&str> {
        Some("custom")
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text(format!("host:{}", self.name))
    }
}

struct HostLazyLoader {
    loaded: Mutex<bool>,
}

#[async_trait]
impl LazyGroupLoader for HostLazyLoader {
    fn pending_groups(&self) -> Vec<(String, String)> {
        if *self.loaded.lock().unwrap() {
            Vec::new()
        } else {
            vec![("host:calendar".to_string(), "Calendar events".to_string())]
        }
    }

    async fn load_groups(
        &self,
        group_names: &[String],
        toolkit: &Toolkit,
        _cancel: CancellationToken,
    ) -> LazyGroupLoadOutcome {
        let mut outcome = LazyGroupLoadOutcome::default();
        if group_names.iter().any(|n| n == "host:calendar") {
            *self.loaded.lock().unwrap() = true;
            toolkit.register_dynamic_group(
                ToolGroup::new("host:calendar", "Calendar events", ["create_event"], false),
                vec![(
                    Arc::new(HostTool {
                        name: "create_event",
                        description: "Create a calendar event",
                    }) as Arc<dyn Tool>,
                    ToolOrigin::custom("calendar"),
                )],
            );
            outcome.loaded_groups.push("host:calendar".to_string());
        }
        outcome
    }
}

#[tokio::test]
async fn secondary_host_uses_bm25_tool_search_lazy_loader_and_persisted_activation() {
    let loader = Arc::new(HostLazyLoader {
        loaded: Mutex::new(false),
    });
    let toolkit = toolkit_with_tool_search_and_loader(vec![], vec![], true, Some(loader));
    let search = toolkit
        .all_tools()
        .into_iter()
        .find(|tool| tool.name() == "tool_search")
        .expect("tool_search injected for secondary host lazy loader");
    let result = search
        .execute(
            json!({"query": "calendar", "limit": 2}),
            ToolContext {
                call_id: "s1".to_string(),
                tool_name: "tool_search".to_string(),
                cancel: CancellationToken::new(),
                updates: None,
                nested_depth: 0,
                ..Default::default()
            },
        )
        .await;
    assert!(!result.is_error);
    assert!(toolkit.is_tool_active("create_event"));
    assert_eq!(
        toolkit.origin_of("create_event"),
        Some(ToolOrigin::custom("calendar"))
    );

    // Persisted activation round-trips through RuntimeSession::resume.
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let store = Arc::new(MemorySessionStore::new());
    let paths = SessionPaths::new(&workspace, ".secondary-state");
    let options = SessionOptions::new()
        .with_session_store(store.clone())
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_api_key_store(Arc::new(MemoryApiKeyStore::new()));
    let mut config = RuntimeConfig::default();
    config.providers.insert(
        "mock".to_string(),
        ProviderSettings {
            kind: "anthropic".to_string(),
            base_url: Some("http://localhost:1".to_string()),
            api_key_env: Some("MOCK_KEY".to_string()),
            prompt_cache: None,
            cache_retention: None,
            api: None,
            request_flavor: None,
            compat: None,
            models: vec![ProviderModelConfig {
                id: "m1".to_string(),
                context_window: Some(32_000),
                max_output_tokens: Some(4_000),
                supports_images: None,
                reasoning: None,
                prompt_caching: None,
                supports_tool_call: None,
                pricing: None,
                ..Default::default()
            }],
            ..Default::default()
        },
    );
    config.model = Some("m1".to_string());
    config.permission_mode = Some("bypass".to_string());
    let catalog = try_build_catalog_with_base(&config, ModelCatalog::builtin()).unwrap();
    let resolved = resolve_model(
        &config,
        &catalog,
        &EnvKeys::new("SEC_MODEL", "SEC_PROVIDER", "SEC_BASE"),
        "m1",
        &no_env,
    )
    .unwrap();
    let hooks = || {
        RuntimeHooks::new().with_base_tools(vec![Arc::new(HostTool {
            name: "create_event",
            description: "Create a calendar event",
        }) as Arc<dyn Tool>])
    };
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("c1", "tool_search", json!({"query": "calendar"})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));

    let mut session = RuntimeSession::new(
        paths.clone(),
        config.clone(),
        resolved.clone(),
        Some(provider),
        options.clone(),
        hooks(),
    )
    .unwrap();
    let id = session.session_id().to_string();
    assert_eq!(
        session
            .run_turn("find calendar", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap(),
        AgentEndReason::Completed
    );
    assert_eq!(session.activated_tools(), vec!["create_event"]);
    drop(session);

    let resumed = RuntimeSession::resume(
        paths,
        config,
        resolved,
        id,
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        options,
        hooks(),
    )
    .unwrap();
    assert_eq!(resumed.activated_tools(), vec!["create_event"]);
    assert!(resumed.toolkit().is_tool_active("create_event"));
}
