use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use loom_coding_agent::config::{Config, ModelOverride, SubagentDefinitionConfig};
use loom_coding_agent::permission::PlanModeState;
use loom_coding_agent::session::{CodingSession, sessions_dir};
use loom_coding_agent::{CodingPermissionSnapshot, SubagentContext, SubagentHost};
use loom_core::{
    AgentEndReason, CancellationToken, ContentBlock, HookRegistry, Message, ModelEvent,
    ModelParams, ModelProvider, PermissionMode, Role, Tool, ToolContext, ToolResult, Toolkit,
};
use loom_resources::ResourceSet;
use loom_session::{EntryKind, FileSessionStore, SessionStore, SubagentNotificationKind};
use loom_subagent::{ChildSessionMode, ChildSessionSpec, SubagentDefinition};
use loom_testing::ScriptedProvider;
use serde_json::json;

fn test_config() -> Config {
    let mut config = Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        permission_mode: Some("bypass".to_string()),
        ..Config::default()
    };
    config.models.insert(
        "test-model".to_string(),
        ModelOverride {
            provider: Some("openai".to_string()),
            context_window: None,
            max_output_tokens: None,
            ..Default::default()
        },
    );
    config
}

fn host_context(workspace: &Path, config: Config) -> SubagentContext {
    host_context_with_definitions(workspace, config, Vec::new())
}

fn host_context_with_definitions(
    workspace: &Path,
    config: Config,
    extension_definitions: Vec<SubagentDefinition>,
) -> SubagentContext {
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(sessions_dir(workspace)));
    let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![]));
    SubagentContext {
        workspace: workspace.to_path_buf(),
        store,
        services: None,
        provider,
        provider_name: "openai".to_string(),
        model: "test-model".to_string(),
        params: ModelParams::default(),
        config,
        session_id: "parent".to_string(),
        permission_snapshot: CodingPermissionSnapshot::new(
            PermissionMode::new("bypass"),
            Vec::new(),
            PlanModeState::new(workspace, "parent"),
        ),
        resources_snapshot: loom_resources::ResourceSnapshotHandle::from_resource_set(Arc::new(
            ResourceSet::default(),
        )),
        skills_config: loom_runtime::SkillsRuntimeConfig::enabled(),
        skill_allowlist: None,
        skill_tool_excluded: false,
        toolkit: Toolkit::new(Vec::new(), Vec::new()),
        hooks: HookRegistry::new(),
        middlewares: Vec::new(),
        context_hook: None,
        provider_resolver: None,
        notifications: None,
        budget: None,
        extension_definitions,
        model_info: None,
        builtin_tool_names: Default::default(),
        extension_hooks: loom_core::HookRegistry::new(),
        extension_set: None,
        scoped_contributions: None,
        mcp_servers_snapshot: None,
        user_mcp_servers: None,
        parent_prompt_sections: None,
        resolved_rules: Vec::new(),
    }
}

fn registry_names(host: &SubagentHost) -> Vec<String> {
    let mut names: Vec<String> = host
        .registry()
        .iter()
        .map(|definition| definition.name.clone())
        .collect();
    names.sort();
    names
}

#[test]
fn host_registry_applies_global_timeout_and_refreshes_on_context_update() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let mut config = test_config();
    config.subagent.timeout_ms = Some(700);
    config.subagents.insert(
        "general-purpose".to_string(),
        SubagentDefinitionConfig {
            description: "override default".to_string(),
            ..SubagentDefinitionConfig::default()
        },
    );
    config.subagents.insert(
        "reviewer".to_string(),
        SubagentDefinitionConfig {
            description: "reviews".to_string(),
            max_turns: Some(3),
            ..SubagentDefinitionConfig::default()
        },
    );
    config.subagents.insert(
        "fast".to_string(),
        SubagentDefinitionConfig {
            timeout_ms: Some(25),
            ..SubagentDefinitionConfig::default()
        },
    );
    let host = SubagentHost::new(host_context(&workspace, config.clone())).unwrap();
    assert_eq!(
        registry_names(&host),
        vec!["fast", "general-purpose", "research", "reviewer", "self"]
    );
    let default = host.registry().get("general-purpose").cloned().unwrap();
    assert_eq!(default.description, "override default");
    assert_eq!(default.timeout_ms, Some(700));
    let reviewer = host.resolve_definition("reviewer").unwrap();
    assert_eq!(reviewer.description, "reviews");
    assert_eq!(reviewer.max_turns, Some(3));
    assert_eq!(reviewer.timeout_ms, Some(700));
    assert_eq!(host.registry().get("fast").unwrap().timeout_ms, Some(25));
    let error = host.resolve_definition("missing").unwrap_err();
    assert!(
        error
            .message
            .contains("available: fast, general-purpose, research, reviewer, self"),
        "{error}"
    );

    let mut updated = config;
    updated.subagents.remove("fast");
    updated
        .subagents
        .insert("extra".to_string(), SubagentDefinitionConfig::default());
    host.update_context(host_context(&workspace, updated))
        .unwrap();
    assert_eq!(
        registry_names(&host),
        vec!["extra", "general-purpose", "research", "reviewer", "self"]
    );
    assert_eq!(host.registry().get("extra").unwrap().timeout_ms, Some(700));
}

#[test]
fn host_registry_rejects_invalid_context_update_atomically() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let config = test_config();
    let host = SubagentHost::new(host_context_with_definitions(
        &workspace,
        config.clone(),
        vec![SubagentDefinition::named("lint").with_description("lint v1")],
    ))
    .unwrap();
    assert_eq!(
        registry_names(&host),
        vec!["general-purpose", "lint", "research", "self"]
    );

    let error = host
        .update_context(host_context_with_definitions(
            &workspace,
            config.clone(),
            vec![
                SubagentDefinition::named("reviewer").with_description("reviewer v2"),
                SubagentDefinition::named("bad").with_model("missing-model"),
            ],
        ))
        .unwrap_err();
    assert_eq!(error.kind, loom_core::ErrorKind::Config);
    assert!(
        error.message.contains("unknown model `missing-model`"),
        "{error}"
    );
    assert_eq!(
        registry_names(&host),
        vec!["general-purpose", "lint", "research", "self"]
    );
    assert_eq!(host.registry().get("lint").unwrap().description, "lint v1");
    assert!(host.registry().get("reviewer").is_none());

    host.update_context(host_context_with_definitions(
        &workspace,
        config,
        vec![SubagentDefinition::named("reviewer").with_description("reviewer v2")],
    ))
    .unwrap();
    assert_eq!(
        registry_names(&host),
        vec!["general-purpose", "research", "reviewer", "self"]
    );
}

#[test]
fn host_registry_merges_extension_definitions_below_config_and_validates_them() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let mut config = test_config();
    config.subagent.timeout_ms = Some(700);
    config.subagents.insert(
        "worker".to_string(),
        SubagentDefinitionConfig {
            description: "config worker".to_string(),
            prompt: Some("CONFIG PROMPT".to_string()),
            max_turns: Some(2),
            ..SubagentDefinitionConfig::default()
        },
    );
    let extension_definitions = vec![
        SubagentDefinition::named("general-purpose")
            .with_description("extension default")
            .with_prompt("EXT DEFAULT")
            .with_max_turns(1),
        SubagentDefinition::named("worker")
            .with_description("extension worker")
            .with_timeout_ms(50)
            .with_max_turns(9),
        SubagentDefinition::named("reviewer")
            .with_description("extension reviewer")
            .with_max_turns(3),
    ];
    let host = SubagentHost::new(host_context_with_definitions(
        &workspace,
        config.clone(),
        extension_definitions,
    ))
    .unwrap();
    assert_eq!(
        registry_names(&host),
        vec!["general-purpose", "research", "reviewer", "self", "worker"]
    );
    let default = host.registry().get("general-purpose").cloned().unwrap();
    assert_eq!(default.description, "extension default");
    assert_eq!(default.timeout_ms, Some(700));
    assert_eq!(default.max_turns, Some(1));
    let reviewer = host.resolve_definition("reviewer").unwrap();
    assert_eq!(reviewer.description, "extension reviewer");
    assert_eq!(reviewer.timeout_ms, Some(700));
    let worker = host.resolve_definition("worker").unwrap();
    assert_eq!(worker.description, "config worker");
    assert_eq!(worker.prompt.as_deref(), Some("CONFIG PROMPT"));
    assert_eq!(worker.max_turns, Some(2));
    assert_eq!(worker.timeout_ms, Some(700));

    for (definition, needle) in [
        (
            SubagentDefinition::named("bad").with_model("missing-model"),
            "unknown model `missing-model`",
        ),
        (
            SubagentDefinition::named("bad").with_max_turns(0),
            "max_turns must be at least 1",
        ),
    ] {
        let error = SubagentHost::new(host_context_with_definitions(
            &workspace,
            config.clone(),
            vec![definition],
        ))
        .err()
        .expect("invalid extension definition must fail host construction");
        assert_eq!(error.kind, loom_core::ErrorKind::Config);
        assert!(
            error.message.contains("invalid subagent definition `bad`"),
            "{error}"
        );
        assert!(error.message.contains(needle), "{error}");
    }
}

async fn run_timeout_case(global_ms: Option<u64>, definition_ms: Option<u64>) -> (String, bool) {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let mut config = test_config();
    config.subagent.timeout_ms = global_ms;
    let subagent = if let Some(ms) = definition_ms {
        config.subagents.insert(
            "slow".to_string(),
            SubagentDefinitionConfig {
                timeout_ms: Some(ms),
                ..SubagentDefinitionConfig::default()
            },
        );
        "slow"
    } else {
        "general-purpose"
    };
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call(
                "call_delegate",
                "delegate",
                json!({"prompt": "sleep", "subagent": subagent}),
            ),
        ]))],
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("call_bash", "bash", json!({"command": "sleep 5"})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("parent done"))],
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider.clone())
        .build()
        .unwrap();
    let reason = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        session.run_turn("delegate slow", CancellationToken::new(), &mut |_| {}),
    )
    .await
    .expect("timeout case must not hang")
    .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    let messages = session.project().unwrap();
    messages
        .iter()
        .filter(|message| message.role == Role::Tool)
        .flat_map(|message| &message.content)
        .find_map(|block| match block {
            ContentBlock::ToolResult {
                tool_name,
                content,
                is_error,
                ..
            } if tool_name.as_deref() == Some("delegate") => {
                let text = assistant_text_of(content);
                Some((text, *is_error))
            }
            _ => None,
        })
        .expect("delegate tool result")
}

fn assistant_text_of(content: &[ContentBlock]) -> String {
    content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn global_and_definition_timeout_ms_fail_the_delegate_call() {
    for (global_ms, definition_ms) in [(Some(200), None), (Some(10_000), Some(200))] {
        let (text, is_error) = run_timeout_case(global_ms, definition_ms).await;
        assert!(is_error, "{text}");
        assert!(
            text.contains("delegation failed: subagent timed out after 200ms"),
            "{text}"
        );
    }
}

#[test]
fn config_load_accepts_bare_model_before_final_parent_provider_is_known() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("user.toml");
    std::fs::write(
        &path,
        r#"
provider = "anthropic"

[subagents.bare]
model = "gpt-4o"
"#,
    )
    .unwrap();
    let config = Config::load_paths(None, Some(&path))
        .expect("bare model load must not assume the config provider overrides env/CLI");
    assert!(config.subagents.contains_key("bare"));

    std::fs::write(
        &path,
        r#"
provider = "anthropic"

[subagents.bad]
model = "anthropic/gpt-4o"
"#,
    )
    .unwrap();
    let error = Config::load_paths(None, Some(&path)).unwrap_err();
    assert!(
        error.message.contains("belongs to provider `openai`"),
        "{error}"
    );
}

#[tokio::test]
async fn switch_model_rejects_definition_invalid_for_new_parent_provider() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let mut config = test_config();
    config.subagents.insert(
        "bare".to_string(),
        SubagentDefinitionConfig {
            model: Some("gpt-4o".to_string()),
            ..SubagentDefinitionConfig::default()
        },
    );
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider)
        .build()
        .unwrap();
    // openai parent keeps the bare gpt-4o definition valid; switching to
    // anthropic must fail before mutating session state.
    session
        .switch_model("gpt-4o-mini")
        .expect("openai switch ok");
    let error = session
        .switch_model("claude-sonnet-4-5")
        .expect_err("anthropic switch must reject openai-only definition");
    assert!(error.message.contains("gpt-4o"), "{error}");
}

#[test]
fn host_runtime_uses_configured_max_background_children() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let default_host = SubagentHost::new(host_context(&workspace, test_config())).unwrap();
    assert_eq!(
        default_host.runtime().max_background_children(),
        loom_subagent::DEFAULT_MAX_BACKGROUND_CHILDREN
    );

    let mut config = test_config();
    config.subagent.max_background_children = Some(3);
    let host = SubagentHost::new(host_context(&workspace, config)).unwrap();
    assert_eq!(host.runtime().max_background_children(), 3);
}

struct EchoTool;

#[async_trait]
impl Tool for EchoTool {
    fn name(&self) -> &str {
        "echo"
    }

    fn description(&self) -> &str {
        "echo"
    }

    fn parameters(&self) -> serde_json::Value {
        json!({"type": "object"})
    }

    async fn execute(&self, _args: serde_json::Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text("ok")
    }
}

#[tokio::test]
async fn delegate_background_prunes_finished_children_before_next_delegation() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let mut config = test_config();
    config.subagent.max_background_children = Some(2);
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(sessions_dir(&workspace)));
    let parent_id = store.create().unwrap().id;
    let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant_text("first"))],
        vec![ModelEvent::Message(Message::assistant_text("second"))],
    ]));
    let mut context = host_context(&workspace, config);
    context.store = store.clone();
    context.session_id = parent_id.clone();
    context.provider = provider;
    context.toolkit = Toolkit::new(vec![Arc::new(EchoTool)], Vec::new());
    let host = SubagentHost::new(context).unwrap();
    let spec = ChildSessionSpec::new(parent_id.clone(), ChildSessionMode::Fresh)
        .with_definition(host.resolve_definition("general-purpose").unwrap());

    let first = host
        .delegate_background(spec.clone(), "one", false, None)
        .await
        .unwrap();
    wait_for_completed_notifications(&store, &parent_id, 1).await;
    assert_eq!(host.runtime().background_child_count(), 1);

    let second = host
        .delegate_background(spec, "two", false, None)
        .await
        .unwrap();
    assert_ne!(first.child_session_id, second.child_session_id);
    wait_for_completed_notifications(&store, &parent_id, 2).await;
    // The finished first child was pruned before the second delegation, so
    // it does not remain tracked alongside the second under the cap.
    assert_eq!(host.runtime().background_child_count(), 1);
}

async fn wait_for_completed_notifications(
    store: &Arc<dyn SessionStore>,
    session_id: &str,
    expected: usize,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let completed = store
            .load(session_id)
            .unwrap()
            .entries
            .iter()
            .filter(|entry| {
                matches!(
                    &entry.kind,
                    EntryKind::SubagentNotification {
                        kind: SubagentNotificationKind::Completed,
                        ..
                    }
                )
            })
            .count();
        if completed >= expected {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "expected {expected} completed notifications, saw {completed}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
