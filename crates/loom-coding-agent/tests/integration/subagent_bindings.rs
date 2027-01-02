use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use loom_artifacts::BlobStore;
use loom_coding_agent::artifacts::FileBlobStore;
use loom_coding_agent::config::{
    CompactionSettings, Config, ModelOverride, ProviderModelConfig, ProviderSettings,
    SubagentDefinitionConfig,
};
use loom_coding_agent::permission::PlanModeState;
use loom_coding_agent::session::CodingSession;
use loom_coding_agent::{CodingPermissionSnapshot, SubagentContext, SubagentHost};
use loom_core::{
    AgentEndReason, CancellationToken, ContentBlock, HookRegistry, MediaKind, MediaSource, Message,
    ModelEvent, ModelParams, ModelProvider, PermissionMode, Role, StopReason, Toolkit, Usage,
};
use loom_resources::ResourceSet;
use loom_session::{EntryKind, FileSessionStore, SessionStore};
use loom_subagent::{ChildRunSpec, ChildSessionMode, ChildSessionSpec, SubagentDefinition};
use loom_testing::ScriptedProvider;
use serde_json::{Value, json};

use crate::subagent_support::{
    RoutingProvider, assistant_calls, assistant_text, child_metadata, child_session_id,
    load_entries, run, test_config, tool_result_text, workspace,
};

fn encode_tiny_png() -> Vec<u8> {
    let mut out = Vec::new();
    image::DynamicImage::new_rgba8(1, 1)
        .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
        .expect("encode 1x1 test png");
    out
}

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

fn git_repo_with(files: &[(&str, &[u8])]) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("repo");
    std::fs::create_dir_all(&workspace).unwrap();
    git(&workspace, &["init", "-q"]);
    git(&workspace, &["config", "user.email", "test@example.com"]);
    git(&workspace, &["config", "user.name", "Test User"]);
    let mut paths = Vec::new();
    for (name, bytes) in files {
        std::fs::write(workspace.join(name), bytes).unwrap();
        paths.push(*name);
    }
    for path in &paths {
        git(&workspace, &["add", path]);
    }
    git(&workspace, &["commit", "-q", "-m", "init"]);
    (dir, workspace)
}

fn worktree_path(metadata: &Value) -> PathBuf {
    PathBuf::from(
        metadata["worktree_path"]
            .as_str()
            .expect("child metadata records worktree_path"),
    )
}

fn child_tool_text(store: &Arc<dyn SessionStore>, child_id: &str) -> String {
    let session = store.load(child_id).unwrap();
    let projected = session.project().unwrap();
    projected
        .iter()
        .filter(|message| message.role == Role::Tool)
        .flat_map(|message| &message.content)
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

fn assistant_calls_with_usage(
    calls: Vec<(&str, &str, Value)>,
    input_tokens: u64,
    output_tokens: u64,
) -> Vec<ModelEvent> {
    let content = calls
        .into_iter()
        .map(|(id, name, arguments)| ContentBlock::tool_call(id, name, arguments))
        .collect();
    vec![ModelEvent::Message(Message {
        provenance: None,
        provider: None,
        model: None,
        role: Role::Assistant,
        content,
        stop_reason: Some(StopReason::ToolUse),
        usage: Some(Usage {
            input_tokens,
            output_tokens,
            cache_read_input_tokens: None,
            cache_creation_input_tokens: None,
            cache_creation_5m_input_tokens: None,
            cache_creation_1h_input_tokens: None,
            budget_units: None,
            reasoning_tokens: None,
        }),
    })]
}

#[tokio::test]
async fn child_threshold_compaction_touches_only_child_session() {
    let (_dir, ws) = workspace();
    let mut config = test_config();
    config.models.insert(
        "child-model".to_string(),
        ModelOverride {
            provider: Some("openai".to_string()),
            context_window: Some(100),
            max_output_tokens: None,
            ..Default::default()
        },
    );
    config.compaction = Some(CompactionSettings {
        reserve_ratio: None,
        keep_turns: Some(1),
        keep_recent_tokens: Some(1),
    });
    config.subagents.insert(
        "small".to_string(),
        SubagentDefinitionConfig {
            description: "small context child".to_string(),
            model: Some("child-model".to_string()),
            ..SubagentDefinitionConfig::default()
        },
    );
    let provider = Arc::new(RoutingProvider::new());
    provider.push_calls(
        "test-model",
        vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "do work", "subagent": "small"}),
        )],
    );
    provider.push_text("test-model", "parent done");
    provider.push(
        "child-model",
        assistant_calls_with_usage(
            vec![("call_bash", "bash", json!({"command": "echo hi"}))],
            500,
            10,
        ),
    );
    provider.push_text("child-model", "CHILD COMPACTION SUMMARY");
    provider.push_text("child-model", "child done");

    let mut session = CodingSession::builder(&ws)
        .config(config)
        .provider(provider.clone() as Arc<dyn ModelProvider>)
        .build()
        .unwrap();
    let parent_id = session.session_id().to_string();
    assert_eq!(
        run(&mut session, "please delegate").await,
        AgentEndReason::Completed
    );
    let delegate_text = tool_result_text(&session, "delegate");
    assert!(delegate_text.contains("child done"), "{delegate_text}");
    let child_id = child_session_id(&delegate_text);
    let store = session.store();

    let child_entries = load_entries(&store, &child_id);
    let compaction_summaries: Vec<&str> = child_entries
        .iter()
        .filter_map(|kind| match kind {
            EntryKind::Compaction { summary, .. } => Some(summary.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(compaction_summaries.len(), 1, "{compaction_summaries:?}");
    assert!(
        compaction_summaries[0].contains("CHILD COMPACTION SUMMARY"),
        "{}",
        compaction_summaries[0]
    );
    let child_projection = store.load(&child_id).unwrap().project().unwrap();
    assert!(
        child_projection
            .iter()
            .any(|message| message.content.iter().any(|block| matches!(
                block,
                ContentBlock::Text { text } if text.contains("CHILD COMPACTION SUMMARY")
            ))),
        "child projection must carry the compaction summary"
    );

    let parent_entries = load_entries(&store, &parent_id);
    assert!(
        !parent_entries
            .iter()
            .any(|kind| matches!(kind, EntryKind::Compaction { .. })),
        "parent session must not receive a compaction entry"
    );
    let parent_projection = session.project().unwrap();
    assert!(
        parent_projection
            .iter()
            .all(|message| message.content.iter().all(|block| match block {
                ContentBlock::Text { text } => !text.contains("CHILD COMPACTION SUMMARY"),
                _ => true,
            })),
        "parent projection must not contain the child summary"
    );
    let parent_requests = provider.requests_for("test-model");
    assert_eq!(parent_requests.len(), 2);
    for request in &parent_requests {
        assert!(
            request
                .messages
                .iter()
                .all(|message| message.content.iter().all(|block| match block {
                    ContentBlock::Text { text } => !text.contains("CHILD COMPACTION SUMMARY"),
                    _ => true,
                })),
            "parent model requests must not contain the child summary"
        );
    }
}

#[tokio::test]
async fn child_context_hook_rebinds_to_child_workspace() {
    let (_dir, ws) = git_repo_with(&[("AGENTS.md", b"PARENT MARKER")]);
    let config = test_config();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "write agents", "worktree": true, "subagent": "general-purpose"}),
        )]),
        assistant_calls(vec![(
            "call_write",
            "write",
            json!({"path": "AGENTS.md", "content": "WORKTREE MARKER"}),
        )]),
        assistant_text("child done"),
        assistant_text("parent done"),
    ]));
    let mut session = CodingSession::builder(&ws)
        .config(config)
        .provider(provider.clone())
        .build()
        .unwrap();
    assert_eq!(
        run(&mut session, "delegate write").await,
        AgentEndReason::Completed
    );
    let delegate_text = tool_result_text(&session, "delegate");
    assert!(delegate_text.contains("child done"), "{delegate_text}");
    let child_id = child_session_id(&delegate_text);
    let child_worktree =
        worktree_path(&child_metadata(&load_entries(&session.store(), &child_id)).unwrap());
    assert_eq!(
        std::fs::read_to_string(child_worktree.join("AGENTS.md")).unwrap(),
        "WORKTREE MARKER"
    );

    let requests = provider.requests();
    assert_eq!(requests.len(), 4);
    let child_first_system = requests[1].system.as_deref().unwrap_or_default();
    let child_second_system = requests[2].system.as_deref().unwrap_or_default();
    assert!(
        child_first_system.contains("PARENT MARKER"),
        "{child_first_system}"
    );
    assert!(
        child_second_system.contains("WORKTREE MARKER"),
        "child context hook must re-read the child worktree: {child_second_system}"
    );
    let parent_system = requests[3].system.as_deref().unwrap_or_default();
    assert!(
        parent_system.contains("PARENT MARKER"),
        "parent stays bound to its own workspace: {parent_system}"
    );
    assert!(
        !parent_system.contains("WORKTREE MARKER"),
        "parent must not see worktree instructions: {parent_system}"
    );
}

#[tokio::test]
async fn child_output_budget_stores_artifacts_in_child_workspace() {
    let (_dir, ws) = git_repo_with(&[("README.txt", b"seed")]);
    let mut config = test_config();
    config.output_budget_chars = Some(1000);
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "print zeros", "worktree": true, "subagent": "general-purpose"}),
        )]),
        assistant_calls(vec![(
            "call_bash",
            "bash",
            json!({"command": "printf '%02000d' 0"}),
        )]),
        assistant_text("child done"),
        assistant_text("parent done"),
    ]));
    let mut session = CodingSession::builder(&ws)
        .config(config)
        .provider(provider.clone())
        .build()
        .unwrap();
    assert_eq!(
        run(&mut session, "delegate print").await,
        AgentEndReason::Completed
    );
    let delegate_text = tool_result_text(&session, "delegate");
    assert!(delegate_text.contains("child done"), "{delegate_text}");
    let child_id = child_session_id(&delegate_text);
    let store = session.store();
    let child_worktree = worktree_path(&child_metadata(&load_entries(&store, &child_id)).unwrap());
    let results = child_tool_text(&store, &child_id);
    assert!(results.contains("[output truncated:"), "{results}");
    let child_blobs = loom_coding_agent::config::workspace_layout(&child_worktree)
        .state_dir()
        .join("blobs");
    assert!(
        results.contains(&child_blobs.display().to_string()),
        "artifact note must point at child worktree blobs: {results}"
    );
    let files: Vec<_> = std::fs::read_dir(&child_blobs)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(files.len(), 1, "{files:?}");
    assert!(
        !loom_coding_agent::config::workspace_layout(&ws)
            .state_dir()
            .join("blobs")
            .exists(),
        "parent blob store must not receive child artifacts"
    );
}

#[tokio::test]
async fn child_media_capabilities_come_from_child_model() {
    let png = encode_tiny_png();
    let (_dir, ws) = git_repo_with(&[("pixel.png", png.as_slice())]);
    let mut config = Config {
        model: Some("parent-vision".to_string()),
        provider: Some("openai".to_string()),
        permission_mode: Some("bypass".to_string()),
        resources: loom_coding_agent::config::ResourcesSettings {
            include_agents_skills: Some(false),
            ..Default::default()
        },
        ..Config::default()
    };
    config.providers.insert(
        "openai".to_string(),
        ProviderSettings {
            kind: "openai".to_string(),
            models: vec![
                ProviderModelConfig {
                    id: "parent-vision".to_string(),
                    supports_images: Some(true),
                    ..ProviderModelConfig::default()
                },
                ProviderModelConfig {
                    id: "child-text".to_string(),
                    supports_images: Some(false),
                    ..ProviderModelConfig::default()
                },
            ],
            ..ProviderSettings::default()
        },
    );
    config.subagents.insert(
        "visionless".to_string(),
        SubagentDefinitionConfig {
            description: "text only child".to_string(),
            model: Some("child-text".to_string()),
            ..SubagentDefinitionConfig::default()
        },
    );
    let provider = Arc::new(RoutingProvider::new());
    provider.push_calls(
        "parent-vision",
        vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "look", "subagent": "visionless", "worktree": true}),
        )],
    );
    provider.push_text("parent-vision", "parent done");
    provider.push_calls(
        "child-text",
        vec![("call_read", "read", json!({"path": "pixel.png"}))],
    );
    let mut session = CodingSession::builder(&ws)
        .config(config)
        .provider(provider.clone() as Arc<dyn ModelProvider>)
        .build()
        .unwrap();
    assert_eq!(
        run(&mut session, "delegate look").await,
        AgentEndReason::Completed
    );
    let delegate_text = tool_result_text(&session, "delegate");
    assert!(
        delegate_text.contains("does not support image input"),
        "child media must be gated by the child model capabilities: {delegate_text}"
    );
    assert_eq!(
        provider.requests_for("child-text").len(),
        1,
        "unsupported image must fail before a second child model request"
    );
    assert_eq!(provider.requests_for("parent-vision").len(), 2);
}

fn host_context(
    workspace: &Path,
    store: Arc<dyn SessionStore>,
    session_id: String,
) -> SubagentContext {
    let mut config = Config {
        model: Some("parent-vision".to_string()),
        provider: Some("openai".to_string()),
        ..Config::default()
    };
    config.providers.insert(
        "openai".to_string(),
        ProviderSettings {
            kind: "openai".to_string(),
            models: vec![
                ProviderModelConfig {
                    id: "parent-vision".to_string(),
                    supports_images: Some(true),
                    ..ProviderModelConfig::default()
                },
                ProviderModelConfig {
                    id: "child-vision".to_string(),
                    supports_images: Some(true),
                    ..ProviderModelConfig::default()
                },
            ],
            ..ProviderSettings::default()
        },
    );
    let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![assistant_text(
        "child saw image",
    )]));
    SubagentContext {
        workspace: workspace.to_path_buf(),
        store,
        services: None,
        provider,
        provider_name: "openai".to_string(),
        model: "parent-vision".to_string(),
        params: ModelParams::default(),
        config,
        session_id: session_id.clone(),
        permission_snapshot: CodingPermissionSnapshot::new(
            PermissionMode::new("bypass"),
            Vec::new(),
            PlanModeState::new(workspace, &session_id),
        ),
        resources_snapshot: loom_resources::ResourceSnapshotHandle::from_resource_set(Arc::new(
            ResourceSet::default(),
        )),
        skills_config: loom_runtime::SkillsRuntimeConfig::enabled(),
        skill_allowlist: None,
        skill_tool_excluded: false,
        toolkit: {
            let read: Arc<dyn loom_core::Tool> = Arc::new(loom_coding_agent::tools::ReadTool::new(
                workspace.to_path_buf(),
            ));
            Toolkit::new(vec![read], Vec::new())
        },
        hooks: HookRegistry::new(),
        middlewares: Vec::new(),
        context_hook: None,
        provider_resolver: None,
        notifications: None,
        budget: None,
        extension_definitions: Vec::new(),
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

#[tokio::test]
async fn child_artifact_media_resolves_from_child_workspace_blob_store() {
    let (_dir, ws) = git_repo_with(&[("README.txt", b"seed")]);
    let sessions_root = _dir.path().join("sessions");
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(sessions_root));
    let parent = store.create().unwrap();
    let scripted = Arc::new(ScriptedProvider::new(vec![assistant_text(
        "child saw image",
    )]));
    let provider: Arc<dyn ModelProvider> = scripted.clone();
    let mut context = host_context(&ws, store.clone(), parent.id.clone());
    context.provider = provider;
    let host = SubagentHost::new(context).unwrap();
    let definition = SubagentDefinition::named("vision")
        .with_description("image child")
        .with_model("child-vision");
    let spec = ChildSessionSpec::new(parent.id.clone(), ChildSessionMode::Fresh)
        .with_name("vision")
        .with_definition(definition.clone());
    let handle = host.spawn_child_with_worktree(spec, true).await.unwrap();
    let child_id = handle.child_session_id;
    let child_worktree = worktree_path(&child_metadata(&load_entries(&store, &child_id)).unwrap());
    let blob_store = FileBlobStore::for_layout(&loom_coding_agent::config::workspace_layout(
        &child_worktree,
    ));
    let artifact = blob_store.put(b"child-image-bytes".to_vec()).await.unwrap();
    store
        .append(
            &child_id,
            EntryKind::Message {
                message: Message::new(
                    Role::User,
                    vec![ContentBlock::Media {
                        kind: MediaKind::Image,
                        media_type: "image/png".to_string(),
                        source: MediaSource::Artifact(artifact),
                        name: Some("child.png".to_string()),
                    }],
                ),
            },
        )
        .unwrap();
    let run_spec = ChildRunSpec {
        child_session_id: child_id,
        definition,
        depth: 1,
        prompt: "describe".to_string(),
        max_turns: 2,
        timeout_ms: None,
        context_manifest: None,
        extra_content: Vec::new(),
    };
    let result = host
        .resume_child_with_worktree(&run_spec, CancellationToken::new(), None)
        .await
        .unwrap();
    assert_eq!(result.final_text, "child saw image");
    let requests = scripted.requests();
    assert_eq!(requests.len(), 1);
    let data = requests[0]
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .find_map(|block| match block {
            ContentBlock::Media {
                source: MediaSource::Base64 { data },
                ..
            } => Some(data.clone()),
            _ => None,
        })
        .expect("child artifact media must be resolved for the provider");
    assert_eq!(data, STANDARD.encode(b"child-image-bytes"));
    assert!(
        !ws.join(".loom/blobs").exists(),
        "artifact resolution must not read the parent blob store"
    );
}
