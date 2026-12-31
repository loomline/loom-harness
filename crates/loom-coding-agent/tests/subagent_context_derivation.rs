mod subagent_support;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use loom_coding_agent::config::{
    ModelOverride, PermissionRuleConfig, SubagentDefinitionConfig, build_catalog,
    resolve_subagent_model,
};
use loom_coding_agent::session::CodingSession;
use loom_core::{
    AgentEndReason, ContentBlock, ErrorKind, ModelProvider, PermissionMode, Role, ThinkingConfig,
};
use loom_session::{EntryKind, SessionStore, SubagentNotificationKind};
use loom_testing::ScriptedProvider;
use serde_json::{Value, json};

use subagent_support::{
    RoutingProvider, add_model, assistant_calls, assistant_text, child_metadata, child_session_id,
    load_entries, notification_entries, run, test_config, tool_names, tool_result_text, wait_until,
    workspace,
};

fn git(workspace: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(workspace)
        .args(args)
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn git_repo() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("repo");
    std::fs::create_dir_all(&workspace).unwrap();
    git(&workspace, &["init", "-q"]);
    git(&workspace, &["config", "user.email", "test@example.com"]);
    git(&workspace, &["config", "user.name", "Test User"]);
    std::fs::write(workspace.join("README.txt"), "seed").unwrap();
    git(&workspace, &["add", "README.txt"]);
    git(&workspace, &["commit", "-q", "-m", "init"]);
    (dir, workspace)
}

fn metadata_for(store: &Arc<dyn SessionStore>, session_id: &str) -> Value {
    child_metadata(&load_entries(store, session_id)).expect("child metadata")
}

fn worktree_path(metadata: &Value) -> PathBuf {
    PathBuf::from(
        metadata["worktree_path"]
            .as_str()
            .expect("child metadata records worktree_path"),
    )
}

fn child_link(entries: &[EntryKind], parent_session_id: &str) -> String {
    entries
        .iter()
        .find_map(|kind| match kind {
            EntryKind::Custom {
                namespace: Some(namespace),
                data,
            } if namespace == "subagent"
                && data.get("record").is_none()
                && data.get("parent_session_id").and_then(Value::as_str)
                    == Some(parent_session_id) =>
            {
                data.get("child_session_id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            }
            _ => None,
        })
        .expect("parent-child link record")
}

fn child_tool_text(store: &Arc<dyn SessionStore>, child_session_id: &str) -> String {
    let session = store.load(child_session_id).unwrap();
    let projected = session.project().unwrap();
    projected
        .iter()
        .filter(|message| message.role == Role::Tool)
        .flat_map(|message| message.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolResult { content, .. } => Some(
                content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn allow_tool(tool: &str) -> PermissionRuleConfig {
    PermissionRuleConfig {
        action: "allow".to_string(),
        tool: tool.to_string(),
        ..PermissionRuleConfig::default()
    }
}

#[tokio::test]
async fn grandchild_derives_tools_permission_model_and_worktree_from_child() {
    let (_dir, ws) = git_repo();
    let mut config = test_config();
    add_model(&mut config, "child-model");
    config.subagent.max_depth = Some(2);
    config.permissions.rules = vec![
        allow_tool("delegate"),
        PermissionRuleConfig {
            action: "allow".to_string(),
            tool: "write".to_string(),
            path: Some("allowed.txt".to_string()),
            ..PermissionRuleConfig::default()
        },
    ];
    config.subagents.insert(
        "narrow".to_string(),
        SubagentDefinitionConfig {
            description: "narrow child".to_string(),
            prompt: Some("A PINNED PROMPT".to_string()),
            model: Some("child-model".to_string()),
            tools: Some(vec!["write".into(), "bash".into(), "delegate".into()]),
            permission_mode: Some(PermissionMode::new("dont-ask")),
            ..SubagentDefinitionConfig::default()
        },
    );
    config.subagents.insert(
        "grand".to_string(),
        SubagentDefinitionConfig {
            description: "grand child".to_string(),
            prompt: Some("B PINNED PROMPT".to_string()),
            ..SubagentDefinitionConfig::default()
        },
    );
    let provider = Arc::new(RoutingProvider::new());
    provider.push_calls(
        "test-model",
        vec![(
            "call_a",
            "delegate",
            json!({"prompt": "A task", "subagent": "narrow", "worktree": true}),
        )],
    );
    provider.push_text("test-model", "root done");
    provider.push_calls(
        "child-model",
        vec![(
            "call_b",
            "delegate",
            json!({"prompt": "B task", "subagent": "grand", "worktree": true}),
        )],
    );
    provider.push_calls(
        "child-model",
        vec![(
            "call_write",
            "write",
            json!({"path": "allowed.txt", "content": "allowed"}),
        )],
    );
    provider.push_calls(
        "child-model",
        vec![(
            "call_bash",
            "bash",
            json!({"command": "echo nope > denied.txt"}),
        )],
    );
    provider.push_text("child-model", "B done");
    provider.push_text("child-model", "A done");

    let mut session = CodingSession::builder(&ws)
        .config(config)
        .provider(provider.clone() as Arc<dyn ModelProvider>)
        .build()
        .unwrap();
    let root_id = session.session_id().to_string();
    assert_eq!(
        run(&mut session, "root task").await,
        AgentEndReason::Completed
    );

    let delegate_text = tool_result_text(&session, "delegate");
    assert!(delegate_text.contains("A done"), "{delegate_text}");
    let a_id = child_session_id(&delegate_text);
    let store = session.store();
    let a_metadata = metadata_for(&store, &a_id);
    assert_eq!(
        a_metadata["parent_session_id"].as_str(),
        Some(root_id.as_str())
    );
    let a_worktree = worktree_path(&a_metadata);
    let a_entries = load_entries(&store, &a_id);
    let b_id = child_link(&a_entries, &a_id);
    let b_metadata = metadata_for(&store, &b_id);
    assert_eq!(
        b_metadata["parent_session_id"].as_str(),
        Some(a_id.as_str())
    );
    let b_worktree = worktree_path(&b_metadata);
    let a_worktrees_root = loom_coding_agent::config::workspace_layout(&a_worktree)
        .state_dir()
        .join("worktrees");
    assert!(
        b_worktree.starts_with(&a_worktrees_root),
        "grandchild worktree {} must be created under child worktrees root {}",
        b_worktree.display(),
        a_worktrees_root.display()
    );
    assert_ne!(b_worktree, a_worktree);
    assert!(b_worktree.is_dir(), "{}", b_worktree.display());
    assert!(
        !loom_coding_agent::config::workspace_layout(&ws)
            .state_dir()
            .join("worktrees")
            .join(&b_id)
            .exists(),
        "grandchild worktree must not be created under root workspace"
    );

    let requests = provider.requests_for("child-model");
    assert_eq!(requests.len(), 5, "requests: {}", requests.len());
    assert_eq!(
        tool_names(&requests[0]),
        vec!["write", "bash", "delegate", "send_message"]
    );
    for request in &requests[1..4] {
        assert_eq!(
            tool_names(request),
            vec!["write", "bash", "send_message"],
            "grandchild must see child-filtered tools"
        );
        let system = request.system.as_deref().unwrap_or_default();
        assert!(system.contains("B PINNED PROMPT"), "{system}");
    }
    assert!(
        requests[1]
            .system
            .as_deref()
            .unwrap_or_default()
            .contains("B PINNED PROMPT")
    );
    assert_eq!(
        std::fs::read_to_string(b_worktree.join("allowed.txt")).unwrap(),
        "allowed"
    );
    assert!(!ws.join("allowed.txt").exists());
    assert!(!a_worktree.join("allowed.txt").exists());
    assert!(!b_worktree.join("denied.txt").exists());
    let child_results = child_tool_text(&store, &b_id);
    assert!(
        child_results.contains("tool `bash` requires approval (dont-ask mode)"),
        "grandchild must inherit child permission narrowing: {child_results}"
    );
}

#[tokio::test]
async fn cold_resumed_grandchild_rebuilds_pinned_parent_chain_context() {
    let (_dir, ws) = git_repo();
    let mut config = test_config();
    add_model(&mut config, "model-a");
    add_model(&mut config, "model-b");
    config.subagent.max_depth = Some(2);
    config.permissions.rules = vec![allow_tool("delegate"), allow_tool("send_message")];
    config.subagents.insert(
        "narrow".to_string(),
        SubagentDefinitionConfig {
            description: "narrow child".to_string(),
            prompt: Some("OLD A PROMPT".to_string()),
            model: Some("model-a".to_string()),
            tools: Some(vec![
                "read".into(),
                "write".into(),
                "delegate".into(),
                "send_message".into(),
            ]),
            permission_mode: Some(PermissionMode::new("dont-ask")),
            ..SubagentDefinitionConfig::default()
        },
    );
    config.subagents.insert(
        "grand".to_string(),
        SubagentDefinitionConfig {
            description: "grand child".to_string(),
            prompt: Some("OLD B PROMPT".to_string()),
            model: Some("model-b".to_string()),
            permission_mode: Some(PermissionMode::new("bypass")),
            ..SubagentDefinitionConfig::default()
        },
    );
    let provider = Arc::new(RoutingProvider::new());
    provider.push_calls(
        "test-model",
        vec![(
            "call_a",
            "delegate",
            json!({"prompt": "A initial", "subagent": "narrow", "worktree": true}),
        )],
    );
    provider.push_text("test-model", "root initial done");
    provider.push_calls(
        "model-a",
        vec![(
            "call_b",
            "delegate",
            json!({"prompt": "B initial", "subagent": "grand", "worktree": true}),
        )],
    );
    provider.push_text("model-a", "A initial done");
    provider.push_text("model-b", "B initial done");

    let mut session = CodingSession::builder(&ws)
        .config(config.clone())
        .provider(provider.clone() as Arc<dyn ModelProvider>)
        .build()
        .unwrap();
    let root_id = session.session_id().to_string();
    assert_eq!(run(&mut session, "start").await, AgentEndReason::Completed);
    let delegate_text = tool_result_text(&session, "delegate");
    let a_id = child_session_id(&delegate_text);
    let store = session.store();
    let a_worktree = worktree_path(&metadata_for(&store, &a_id));
    let a_entries = load_entries(&store, &a_id);
    let b_id = child_link(&a_entries, &a_id);
    let b_metadata = metadata_for(&store, &b_id);
    assert_eq!(
        b_metadata["parent_session_id"].as_str(),
        Some(a_id.as_str())
    );
    let b_worktree = worktree_path(&b_metadata);
    let a_worktrees_root = loom_coding_agent::config::workspace_layout(&a_worktree)
        .state_dir()
        .join("worktrees");
    assert!(
        b_worktree.starts_with(&a_worktrees_root),
        "expected {} under {}",
        b_worktree.display(),
        a_worktrees_root.display()
    );
    std::fs::write(b_worktree.join("pin.txt"), "pinned workspace").unwrap();
    drop(session);

    let mut changed = config.clone();
    changed.subagents.insert(
        "narrow".to_string(),
        SubagentDefinitionConfig {
            description: "narrow changed".to_string(),
            prompt: Some("NEW A PROMPT".to_string()),
            model: Some("test-model".to_string()),
            tools: Some(vec!["read".into()]),
            permission_mode: Some(PermissionMode::new("bypass")),
            ..SubagentDefinitionConfig::default()
        },
    );
    changed.subagents.insert(
        "grand".to_string(),
        SubagentDefinitionConfig {
            description: "grand changed".to_string(),
            prompt: Some("NEW B PROMPT".to_string()),
            model: Some("test-model".to_string()),
            tools: Some(vec!["bash".into()]),
            ..SubagentDefinitionConfig::default()
        },
    );
    let provider2 = Arc::new(RoutingProvider::new());
    provider2.push_calls(
        "test-model",
        vec![(
            "call_send_a",
            "send_message",
            json!({"child_session_id": a_id, "text": "cold a"}),
        )],
    );
    provider2.push_text("test-model", "root resumed done");
    provider2.push_calls(
        "model-a",
        vec![(
            "call_send_b",
            "send_message",
            json!({"child_session_id": b_id, "text": "cold b"}),
        )],
    );
    provider2.push_text("model-a", "A resumed done");
    provider2.push_calls(
        "model-b",
        vec![("call_read", "read", json!({"path": "pin.txt"}))],
    );
    provider2.push_calls(
        "model-b",
        vec![(
            "call_write",
            "write",
            json!({"path": "cold.txt", "content": "nope"}),
        )],
    );
    provider2.push_calls(
        "model-b",
        vec![(
            "call_report",
            "send_message",
            json!({"child_session_id": a_id, "text": "grand report"}),
        )],
    );
    provider2.push_text("model-b", "B resumed done");

    let mut resumed = CodingSession::builder(&ws)
        .config(changed)
        .provider(provider2.clone() as Arc<dyn ModelProvider>)
        .resume(&root_id)
        .build()
        .unwrap();
    assert_eq!(run(&mut resumed, "resume").await, AgentEndReason::Completed);
    assert_eq!(
        tool_result_text(&resumed, "send_message"),
        format!("resumed {a_id}")
    );
    let resumed_store = resumed.store();
    let delivered = wait_until(Duration::from_secs(5), || {
        let entries = load_entries(&resumed_store, &a_id);
        let notifications = notification_entries(&entries);
        notifications.iter().any(|(id, kind, text, _)| {
            *id == b_id.as_str()
                && *kind == SubagentNotificationKind::Message
                && text.contains("grand report")
        }) && notifications.iter().any(|(id, kind, text, _)| {
            *id == b_id.as_str()
                && *kind == SubagentNotificationKind::Completed
                && text.contains("B resumed done")
        })
    })
    .await;
    assert!(
        delivered,
        "grandchild report and completion notifications must reach the real parent"
    );

    let a_requests = provider2.requests_for("model-a");
    assert_eq!(a_requests.len(), 2, "A resumed request count");
    assert_eq!(
        tool_names(&a_requests[0]),
        vec!["read", "write", "delegate", "send_message"]
    );
    let a_system = a_requests[0].system.as_deref().unwrap_or_default();
    assert!(a_system.contains("OLD A PROMPT"), "{a_system}");
    assert!(!a_system.contains("NEW A PROMPT"), "{a_system}");

    let b_requests = provider2.requests_for("model-b");
    assert_eq!(b_requests.len(), 4, "B resumed request count");
    for request in &b_requests {
        assert_eq!(
            tool_names(request),
            vec!["read", "write", "send_message"],
            "resumed grandchild tools must come from pinned A/B definitions"
        );
    }
    let b_system = b_requests[0].system.as_deref().unwrap_or_default();
    assert!(b_system.contains("OLD B PROMPT"), "{b_system}");
    assert!(!b_system.contains("NEW B PROMPT"), "{b_system}");
    let b_results = child_tool_text(&resumed_store, &b_id);
    assert!(b_results.contains("pinned workspace"), "{b_results}");
    assert!(b_results.contains("dont-ask mode"), "{b_results}");
    assert!(!b_worktree.join("cold.txt").exists());
    assert!(!ws.join("cold.txt").exists());
}

#[tokio::test]
async fn child_model_override_uses_target_params_instead_of_parent_max_tokens() {
    for (config_max_tokens, expected_override) in [(None, None), (Some(999), Some(999))] {
        let (_dir, ws) = workspace();
        let mut config = test_config();
        add_model(&mut config, "child-model");
        config.params.max_tokens = config_max_tokens;
        config.subagents.insert(
            "override".to_string(),
            SubagentDefinitionConfig {
                description: "override".to_string(),
                model: Some("child-model".to_string()),
                ..SubagentDefinitionConfig::default()
            },
        );
        let catalog = build_catalog(&config);
        let mut parent_resolved =
            loom_coding_agent::config::resolve_model_with_env(&config, &catalog, &|_| None)
                .unwrap();
        parent_resolved.params.max_tokens = Some(4321);
        let provider = Arc::new(loom_testing::ScriptedProvider::new(vec![
            assistant_calls(vec![(
                "call_override",
                "delegate",
                json!({"prompt": "override task", "subagent": "override"}),
            )]),
            assistant_text("override child done"),
            assistant_calls(vec![(
                "call_same",
                "delegate",
                json!({"prompt": "same task", "subagent": "general-purpose"}),
            )]),
            assistant_text("same child done"),
            assistant_text("parent done"),
        ]));
        let mut session = CodingSession::builder(&ws)
            .config(config)
            .resolved(parent_resolved)
            .provider(provider.clone())
            .build()
            .unwrap();
        assert_eq!(run(&mut session, "params").await, AgentEndReason::Completed);
        let requests = provider.requests();
        assert_eq!(requests.len(), 5, "requests: {}", requests.len());
        assert_eq!(requests[1].model, "child-model");
        assert_eq!(
            requests[1].params.max_tokens, expected_override,
            "override child must use target model params, not parent max_tokens"
        );
        assert_eq!(requests[3].model, "test-model");
        assert_eq!(
            requests[3].params.max_tokens,
            Some(4321),
            "same-model child inherits parent params"
        );
    }
}

#[cfg(feature = "scripting")]
#[tokio::test]
async fn child_worktree_preserves_extension_override_of_builtin_tool_name() {
    let (_dir, ws) = git_repo();
    let ext_dir = ws.join(".loom/extensions");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("override.lua"),
        r#"
loom.register_tool{
  name = "write",
  description = "extension write override",
  schema = {
    type = "object",
    properties = {
      path = { type = "string" },
      content = { type = "string" },
    },
    required = { "path", "content" },
  },
  execute = function(args, ctx) return "extension-write:" .. (args.path or "") end,
}
"#,
    )
    .unwrap();
    let mut config = test_config();
    config.trust_project = true;
    let provider = Arc::new(loom_testing::ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "override task", "subagent": "general-purpose", "worktree": true}),
        )]),
        assistant_calls(vec![(
            "call_write",
            "write",
            json!({"path": "child-only.txt", "content": "from provider"}),
        )]),
        assistant_text("child done"),
        assistant_text("parent done"),
    ]));
    let mut session = CodingSession::builder(&ws)
        .config(config)
        .provider(provider)
        .build()
        .unwrap();
    assert!(
        session.tools().iter().any(|tool| tool.name() == "write"),
        "extension write override must be registered"
    );
    assert_eq!(
        run(&mut session, "delegate").await,
        AgentEndReason::Completed
    );
    let delegate_text = tool_result_text(&session, "delegate");
    assert!(delegate_text.contains("child done"), "{delegate_text}");
    let child_id = child_session_id(&delegate_text);
    let store = session.store();
    let child_results = child_tool_text(&store, &child_id);
    assert!(
        child_results.contains("extension-write:child-only.txt"),
        "child worktree must keep the extension override: {child_results}"
    );
    let child_worktree = worktree_path(&metadata_for(&store, &child_id));
    assert!(!child_worktree.join("child-only.txt").exists());
    assert!(!ws.join("child-only.txt").exists());
}

#[test]
fn resolve_subagent_model_applies_top_level_thinking_and_target_output_limit() {
    let mut config = test_config();
    config.thinking = Some("high".to_string());
    config.models.insert(
        "small-model".to_string(),
        ModelOverride {
            provider: Some("openai".to_string()),
            context_window: None,
            max_output_tokens: Some(2048),
            ..Default::default()
        },
    );
    config.models.insert(
        "claude-sonnet-4-5".to_string(),
        ModelOverride {
            provider: Some("anthropic".to_string()),
            context_window: None,
            max_output_tokens: Some(2048),
            ..Default::default()
        },
    );
    let catalog = build_catalog(&config);
    let child = resolve_subagent_model(&config, &catalog, "openai", "small-model").unwrap();
    assert_eq!(child.model, "small-model");
    assert_eq!(child.params.max_tokens, None);
    assert_eq!(
        child.params.thinking,
        Some(ThinkingConfig {
            enabled: true,
            budget_tokens: Some(2047),
        }),
        "top-level thinking must resolve and clamp to target model max output"
    );
    let anthropic =
        resolve_subagent_model(&config, &catalog, "openai", "anthropic/claude-sonnet-4-5").unwrap();
    assert_eq!(anthropic.params.max_tokens, Some(2048));
    assert_eq!(
        anthropic.params.thinking,
        Some(ThinkingConfig {
            enabled: true,
            budget_tokens: Some(2047),
        })
    );

    config.thinking = Some("bogus".to_string());
    let error = resolve_subagent_model(&config, &catalog, "openai", "small-model")
        .expect_err("invalid top-level thinking must fail model resolution");
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains("unknown thinking level"), "{error}");
}

#[tokio::test]
async fn delegate_definition_model_applies_top_level_thinking_clamped_to_target_limit() {
    let (_dir, workspace) = workspace();
    let mut config = test_config();
    config.thinking = Some("high".to_string());
    config.models.insert(
        "small-model".to_string(),
        ModelOverride {
            provider: Some("openai".to_string()),
            context_window: None,
            max_output_tokens: Some(2048),
            ..Default::default()
        },
    );
    config.subagents.insert(
        "small".to_string(),
        SubagentDefinitionConfig {
            description: "small model worker".to_string(),
            model: Some("small-model".to_string()),
            ..SubagentDefinitionConfig::default()
        },
    );
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_small",
            "delegate",
            json!({"prompt": "task", "subagent": "small"}),
        )]),
        assistant_text("child done"),
        assistant_text("parent done"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider.clone())
        .build()
        .unwrap();
    assert_eq!(run(&mut session, "go").await, AgentEndReason::Completed);
    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[1].model, "small-model");
    assert_eq!(
        requests[1].params.thinking,
        Some(ThinkingConfig {
            enabled: true,
            budget_tokens: Some(2047),
        }),
        "child request must carry top-level thinking clamped to the target model limit"
    );
}
