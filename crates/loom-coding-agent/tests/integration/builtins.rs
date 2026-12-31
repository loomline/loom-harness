use loom_app_server::BackendRequest;
use loom_coding_agent::app_server::app_server_factory;
use loom_coding_agent::config::Config;
use loom_coding_agent::session::CodingSession;
use loom_core::{
    AgentEndReason, AgentEvent, CancellationToken, ContentBlock, Message, ModelEvent, Role,
};
use loom_protocol::results::CommandKind;
use loom_testing::ScriptedProvider;
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;

fn test_config() -> Config {
    Config {
        model: Some("test-model".to_string()),
        provider: Some("anthropic".to_string()),
        resources: loom_coding_agent::config::ResourcesSettings {
            include_agents_skills: Some(false),
            ..Default::default()
        },
        ..Config::default()
    }
}

fn make_workspace() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(workspace.join(".loom")).unwrap();
    (dir, workspace)
}

fn assistant_text(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant(vec![
        ContentBlock::text(text),
    ]))]
}

fn assistant_tool_call(id: &str, name: &str, arguments: serde_json::Value) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant(vec![
        ContentBlock::tool_call(id, name, arguments),
    ]))]
}

#[tokio::test]
async fn builtin_extensions_metadata_and_mcp_command_are_exposed() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider)
        .build()
        .unwrap();

    let (generation, infos) = session.extension_infos();
    assert_eq!(generation, 1);
    let builtin_names: Vec<&str> = infos
        .iter()
        .filter(|info| info.source.as_deref() == Some("builtin"))
        .map(|info| info.name.as_str())
        .collect();
    assert_eq!(
        builtin_names,
        [
            "builtin:context",
            "builtin:ask_user",
            "builtin:delegate",
            "builtin:skill",
            "builtin:tool_search",
            "builtin:mcp",
            "builtin:compaction",
        ]
    );
    assert!(
        infos.iter().any(|info| info.name == "plan"),
        "expected native plan extension in extension infos: {infos:?}"
    );
    for info in infos
        .iter()
        .filter(|info| info.source.as_deref() == Some("builtin"))
    {
        assert_eq!(info.version, env!("CARGO_PKG_VERSION"));
        assert_eq!(info.api_version.as_deref(), Some("1"));
        assert!(!info.capabilities.is_empty(), "{info:?}");
        assert!(info.errors.is_empty(), "{info:?}");
    }

    let commands = session.command_infos();
    let mcp = commands
        .iter()
        .find(|command| command.name == "mcp")
        .expect("built-in mcp command is listed");
    assert_eq!(mcp.kind, CommandKind::Extension);
    assert_eq!(mcp.source.as_deref(), Some("builtin"));
    assert!(!mcp.description.is_empty());

    let output = session.run_command("mcp", "list").await.unwrap();
    assert!(output.contains("mcp.json"), "{output}");

    let tool_names: Vec<String> = session
        .tools()
        .iter()
        .map(|tool| tool.name().to_string())
        .collect();
    for expected in [
        "read",
        "write",
        "edit",
        "bash",
        "glob",
        "grep",
        "enter_plan_mode",
        "exit_plan_mode",
        "ask_user",
        "delegate",
        "send_message",
        "stop_subagent",
        "list_subagents",
        "define_subagent",
    ] {
        assert!(
            tool_names.iter().any(|name| name == expected),
            "missing {expected}: {tool_names:?}"
        );
    }
    assert!(!tool_names.iter().any(|name| name == "skill"));
    let active_names: Vec<String> = session
        .active_tool_definitions()
        .into_iter()
        .map(|definition| definition.name)
        .collect();
    assert!(active_names.contains(&"tool_search".to_string()));
}

#[tokio::test]
async fn builtin_mcp_command_flows_through_app_server_command_methods() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let factory = app_server_factory(workspace, test_config(), Some(provider));
    let mut backend = factory(BackendRequest::default()).unwrap();
    let session_id = backend.session_id();

    let commands = backend
        .command_facet_mut()
        .expect("command facet")
        .list_commands(&session_id)
        .await
        .unwrap();
    let mcp = commands
        .iter()
        .find(|command| command.name == "mcp")
        .expect("command/list includes built-in mcp command");
    assert_eq!(mcp.kind, CommandKind::Extension);
    assert_eq!(mcp.source.as_deref(), Some("builtin"));

    let result = backend
        .command_facet_mut()
        .expect("command facet")
        .run_command(&session_id, "mcp", "list")
        .await
        .unwrap();
    assert!(result.output.contains("mcp.json"), "{}", result.output);

    let (_, extensions) = backend
        .extension_facet_mut()
        .expect("extension facet")
        .list_extensions(&session_id)
        .await
        .unwrap();
    let mut seen_ids = std::collections::BTreeSet::new();
    for info in &extensions {
        let canonical = info.name.strip_prefix("builtin:").unwrap_or(&info.name);
        assert!(
            seen_ids.insert(canonical.to_string()),
            "extension/list returned duplicate extension `{canonical}`: {extensions:?}"
        );
    }
    assert!(
        extensions
            .iter()
            .any(|info| info.name == "builtin:mcp" && info.source.as_deref() == Some("builtin"))
    );
}

#[tokio::test]
async fn new_session_rebuilds_builtin_plan_state() {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_tool_call(
            "write_1",
            "write",
            json!({"path": "after-new.txt", "content": "written"}),
        ),
        assistant_text("written"),
    ]));
    let mut cfg = test_config();
    cfg.permission_mode = Some("bypass".to_string());
    let mut session = CodingSession::builder(&workspace)
        .config(cfg)
        .provider(provider.clone())
        .build()
        .unwrap();

    session.set_plan_mode(true);
    let old_plan = session.plan_path().to_path_buf();
    std::fs::create_dir_all(old_plan.parent().unwrap()).unwrap();
    std::fs::write(&old_plan, "# Old plan\nstale").unwrap();

    let new_id = session.new_session().unwrap();
    assert!(!session.is_plan_mode());
    assert_ne!(session.plan_path(), old_plan);
    assert!(
        session
            .plan_path()
            .to_string_lossy()
            .contains(new_id.as_str())
    );

    let cancel = CancellationToken::new();
    let reason = session
        .run_turn("write after new session", cancel, &mut |_: &AgentEvent| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(
        std::fs::read_to_string(workspace.join("after-new.txt")).unwrap(),
        "written"
    );

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let system = requests[0].system.as_deref().unwrap_or_default();
    assert!(!system.contains("Old plan"), "{system}");
    assert!(!system.contains("stale"), "{system}");

    let projected = session.project().unwrap();
    assert!(
        projected
            .iter()
            .filter(|message| message.role == Role::Tool)
            .flat_map(|message| &message.content)
            .all(|block| !matches!(block, ContentBlock::ToolResult { is_error: true, .. }))
    );
}

#[tokio::test]
async fn reload_rebuilds_builtin_skill_tool_from_refreshed_resources() {
    let (_dir, workspace) = make_workspace();
    let mut config = test_config();
    config.trust_project = true;
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider)
        .build()
        .unwrap();

    assert!(!session.resources().skill("review").is_some());
    assert!(!session.tools().iter().any(|tool| tool.name() == "skill"));

    let skill_dir = workspace.join(".loom/skills/review");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: review\ndescription: Review changes\n---\nInspect the diff carefully.\n",
    )
    .unwrap();

    assert!(session.reload_extensions());
    assert_eq!(
        session
            .resources()
            .skill("review")
            .unwrap()
            .read_body_sync()
            .unwrap(),
        "Inspect the diff carefully."
    );
    assert!(session.tools().iter().any(|tool| tool.name() == "skill"));

    let commands = session.command_infos();
    assert!(
        commands.iter().any(|command| {
            command.name == "skill:review" && command.kind == CommandKind::Skill
        })
    );
    let (_, infos) = session.extension_infos();
    assert!(infos.iter().any(|info| info.name == "builtin:skill"));
}
