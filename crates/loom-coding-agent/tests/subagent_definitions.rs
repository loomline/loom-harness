use std::path::PathBuf;
use std::sync::Arc;

use loom_coding_agent::config::{
    Config, ModelOverride, PermissionRuleConfig, SubagentDefinitionConfig, SubagentSettings,
    WorktreeCleanup, build_catalog, resolve_subagent_model, validate_subagent_config,
};
use loom_coding_agent::session::CodingSession;
use loom_core::{
    AgentEndReason, CancellationToken, ContentBlock, ErrorKind, LoomError, Message, ModelEvent,
    PermissionMode, Role, StopReason, Usage,
};
use loom_session::{EntryKind, latest_prompt_snapshot};
use loom_subagent::SubagentLimits;
use loom_testing::ScriptedProvider;
use serde_json::{Value, json};
use tempfile::tempdir;

fn test_config() -> Config {
    let mut config = Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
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

fn assistant_text(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant_text(text))]
}

fn assistant_calls(calls: Vec<(&str, &str, Value)>) -> Vec<ModelEvent> {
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
        usage: Some(Usage::default()),
    })]
}

struct ToolOutcome {
    tool_name: Option<String>,
    text: String,
    is_error: bool,
}

fn results_from_messages(messages: &[Message]) -> Vec<ToolOutcome> {
    let mut results = Vec::new();
    for message in messages.iter().filter(|message| message.role == Role::Tool) {
        for block in &message.content {
            if let ContentBlock::ToolResult {
                tool_name,
                content,
                is_error,
                ..
            } = block
            {
                let text = content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                results.push(ToolOutcome {
                    tool_name: tool_name.clone(),
                    text,
                    is_error: *is_error,
                });
            }
        }
    }
    results
}

fn delegate_outcome(session: &CodingSession) -> ToolOutcome {
    results_from_messages(&session.project().unwrap())
        .into_iter()
        .find(|result| result.tool_name.as_deref() == Some("delegate"))
        .expect("delegate tool result")
}

fn child_results(session: &CodingSession, child_id: &str) -> Vec<ToolOutcome> {
    let child = session.store().load(child_id).unwrap();
    results_from_messages(&child.project().unwrap())
}

fn child_session_id(result_text: &str) -> String {
    result_text
        .lines()
        .find_map(|line| line.strip_prefix("subagent session: "))
        .expect("delegate result names the child session")
        .trim()
        .to_string()
}

async fn run(session: &mut CodingSession, input: &str) -> AgentEndReason {
    session
        .run_turn(input, CancellationToken::new(), &mut |_| {})
        .await
        .unwrap()
}

fn make_workspace() -> (tempfile::TempDir, PathBuf) {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    (dir, workspace)
}

fn load_user_toml(contents: &str) -> Result<Config, LoomError> {
    let dir = tempdir().unwrap();
    let path = dir.path().join("user.toml");
    std::fs::write(&path, contents).unwrap();
    Config::load_paths(None, Some(&path))
}

fn assert_invalid_definition(contents: &str, needle: &str) {
    let config: Config = toml::from_str(contents).unwrap();
    let catalog = build_catalog(&config);
    let error = validate_subagent_config(&config, &catalog, "openai").unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains(needle), "{error}");
}

fn assert_load_invalid(contents: &str, needle: &str) {
    let error = load_user_toml(contents).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains(needle), "{error}");
}

#[test]
fn subagent_settings_and_definitions_parse_merge_and_resolve() {
    let parsed: Config = toml::from_str(
        r#"
[subagent]
max_concurrent = 2
max_turns = 3
max_depth = 2
timeout_ms = 500
worktree_cleanup = "clean_on_success"
max_background_children = 6

[subagents.reviewer]
description = "reviews code"
prompt = "Review carefully."
model = "openai/gpt-4o-mini"
tools = ["read", "grep"]
disallowed_tools = ["grep"]
permission_mode = "dont-ask"
max_turns = 4
timeout_ms = 1000
"#,
    )
    .unwrap();
    assert_eq!(
        parsed.subagent.resolved(),
        SubagentLimits {
            max_concurrent: 2,
            max_turns: 3,
            max_depth: 2,
        }
    );
    assert_eq!(parsed.subagent.resolved_timeout_ms(), Some(500));
    assert_eq!(
        parsed.subagent.worktree_cleanup,
        Some(WorktreeCleanup::CleanOnSuccess)
    );
    assert_eq!(parsed.subagent.max_background_children, Some(6));
    assert_eq!(parsed.subagent.resolved_max_background_children(), 6);
    assert_eq!(
        SubagentSettings::default().resolved_max_background_children(),
        64
    );
    assert_eq!(
        SubagentSettings::default().resolved(),
        SubagentLimits {
            max_concurrent: 4,
            max_turns: 20,
            max_depth: 1,
        }
    );
    assert_eq!(SubagentSettings::default().resolved_timeout_ms(), None);

    let definition = parsed
        .subagents
        .get("reviewer")
        .expect("reviewer")
        .to_definition("reviewer");
    assert_eq!(definition.name, "reviewer");
    assert_eq!(definition.description, "reviews code");
    assert_eq!(definition.prompt.as_deref(), Some("Review carefully."));
    assert_eq!(definition.model.as_deref(), Some("openai/gpt-4o-mini"));
    assert_eq!(definition.tools, Some(vec!["read".into(), "grep".into()]));
    assert_eq!(definition.disallowed_tools, vec!["grep".to_string()]);
    assert_eq!(
        definition.permission_mode,
        Some(PermissionMode::new("dont-ask"))
    );
    assert_eq!(definition.max_turns, Some(4));
    assert_eq!(definition.timeout_ms, Some(1000));
    definition.validate().unwrap();

    let base = Config {
        trust_project: true,
        subagent: SubagentSettings {
            max_concurrent: Some(2),
            max_turns: Some(5),
            max_depth: Some(2),
            timeout_ms: Some(500),
            worktree_cleanup: Some(WorktreeCleanup::Clean),
            max_background_children: Some(8),
            ..SubagentSettings::default()
        },
        ..Config::default()
    };
    let overlay = Config {
        subagent: SubagentSettings {
            max_concurrent: Some(1),
            max_depth: Some(3),
            max_background_children: Some(4),
            ..SubagentSettings::default()
        },
        ..Config::default()
    };
    let merged = base.merged_with(&overlay);
    assert_eq!(merged.subagent.max_concurrent, Some(1));
    assert_eq!(merged.subagent.max_turns, Some(5));
    assert_eq!(merged.subagent.max_depth, Some(3));
    assert_eq!(merged.subagent.timeout_ms, Some(500));
    assert_eq!(merged.subagent.max_background_children, Some(4));
    assert_eq!(
        merged.subagent.worktree_cleanup,
        Some(WorktreeCleanup::Clean)
    );

    let error = toml::from_str::<Config>("[subagents.reviewer]\ntoolz = [\"read\"]\n")
        .expect_err("unknown definition field must fail to parse");
    assert!(error.to_string().contains("unknown field"), "{error}");
}

#[test]
fn subagent_config_validation_rejects_invalid_settings_and_definitions() {
    assert_invalid_definition(
        "[subagent]\ntimeout_ms = 0\n",
        "timeout_ms must be at least 1",
    );
    for field in [
        "max_concurrent",
        "max_turns",
        "max_depth",
        "max_background_children",
    ] {
        assert_invalid_definition(
            &format!("[subagent]\n{field} = 0\n"),
            &format!("{field} must be at least 1"),
        );
    }
    assert_invalid_definition(
        "[subagents.\"  \"]\ndescription = \"blank\"\n",
        "name must not be empty",
    );
    assert_invalid_definition(
        "[subagents.x]\nmax_turns = 0\n",
        "max_turns must be at least 1",
    );
    assert_invalid_definition(
        "[subagents.x]\ntimeout_ms = 0\n",
        "timeout_ms must be at least 1",
    );
    assert_invalid_definition(
        "[subagents.x]\npermission_mode = \"nope\"\n",
        "unsupported permission_mode `nope`",
    );
    assert_invalid_definition(
        "[subagents.x]\nmodel = \"   \"\n",
        "model must not be empty",
    );
    assert_invalid_definition(
        "[subagents.x]\nmodel = \"openai/\"\n",
        "expected `provider/model`",
    );
    assert_invalid_definition(
        "[subagents.x]\nmodel = \"missing-model\"\n",
        "unknown model `missing-model`",
    );
    assert_invalid_definition(
        "[subagents.x]\nmodel = \"mystery/gpt-4o\"\n",
        "unknown provider `mystery`",
    );
    assert_invalid_definition(
        "[subagents.x]\nmodel = \"anthropic/gpt-4o\"\n",
        "model `gpt-4o` belongs to provider `openai` not `anthropic`",
    );
}

#[test]
fn config_load_resolves_valid_definitions_and_fails_closed_on_invalid_ones() {
    let valid = r#"
model = "test-model"
provider = "openai"

[models."test-model"]
provider = "openai"

[subagents.explicit]
model = "openai/gpt-4o-mini"

[subagents.bare]
model = "test-model"

[subagents.cross]
model = "anthropic/claude-haiku-4-5"
"#;
    let config = load_user_toml(valid).unwrap();
    assert_eq!(config.subagents.len(), 3);
    let catalog = build_catalog(&config);
    let bare = resolve_subagent_model(&config, &catalog, "openai", "test-model").unwrap();
    assert_eq!(bare.provider, "openai");
    assert_eq!(bare.model, "test-model");
    let cross =
        resolve_subagent_model(&config, &catalog, "openai", "anthropic/claude-haiku-4-5").unwrap();
    assert_eq!(cross.provider, "anthropic");
    assert_eq!(cross.model, "claude-haiku-4-5");
    assert!(
        cross.params.max_tokens.is_some(),
        "anthropic models default max_tokens"
    );

    let base = "model = \"test-model\"\nprovider = \"openai\"\n\n[models.\"test-model\"]\nprovider = \"openai\"\n\n";
    assert_load_invalid(
        &format!("{base}[subagents.bad]\nmodel = \"missing-model\"\n"),
        "unknown model `missing-model`",
    );
    assert_load_invalid(
        &format!("{base}[subagents.bad]\nmodel = \"mystery/gpt-4o\"\n"),
        "unknown provider `mystery`",
    );
    assert_load_invalid(
        &format!("{base}[subagent]\ntimeout_ms = 0\n"),
        "timeout_ms must be at least 1",
    );
    for field in [
        "max_concurrent",
        "max_turns",
        "max_depth",
        "max_background_children",
    ] {
        assert_load_invalid(
            &format!("{base}[subagent]\n{field} = 0\n"),
            &format!("{field} must be at least 1"),
        );
    }
}

#[test]
fn session_creation_rejects_invalid_subagent_config() {
    let (_dir, workspace) = make_workspace();
    let mut bad_model = test_config();
    bad_model.subagents.insert(
        "bad".to_string(),
        SubagentDefinitionConfig {
            model: Some("missing-model".to_string()),
            ..SubagentDefinitionConfig::default()
        },
    );
    let mut bad_timeout = test_config();
    bad_timeout.subagent.timeout_ms = Some(0);
    let mut cases = vec![
        (bad_model, "unknown model `missing-model`".to_string()),
        (bad_timeout, "timeout_ms must be at least 1".to_string()),
    ];
    for field in [
        "max_concurrent",
        "max_turns",
        "max_depth",
        "max_background_children",
    ] {
        let mut config = test_config();
        match field {
            "max_concurrent" => config.subagent.max_concurrent = Some(0),
            "max_turns" => config.subagent.max_turns = Some(0),
            "max_depth" => config.subagent.max_depth = Some(0),
            "max_background_children" => config.subagent.max_background_children = Some(0),
            _ => unreachable!(),
        }
        cases.push((config, format!("{field} must be at least 1")));
    }
    for (config, needle) in cases {
        let provider = Arc::new(ScriptedProvider::new(vec![]));
        let error = CodingSession::new_with_provider(&workspace, config, provider)
            .err()
            .expect("invalid subagent config must fail session creation");
        assert_eq!(error.kind, ErrorKind::Config);
        assert!(error.message.contains(&needle), "{error}");
    }
}

#[test]
fn delegate_description_lists_definitions_and_parallel_guidance() {
    let (_dir, workspace) = make_workspace();
    let mut config = test_config();
    config.subagents.insert(
        "reviewer".to_string(),
        SubagentDefinitionConfig {
            description: "reviews code".to_string(),
            ..SubagentDefinitionConfig::default()
        },
    );
    config.subagents.insert(
        "tiny".to_string(),
        SubagentDefinitionConfig {
            description: "  ".to_string(),
            ..SubagentDefinitionConfig::default()
        },
    );
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let session = CodingSession::new_with_provider(&workspace, config, provider).unwrap();
    let delegate = session
        .toolkit()
        .all_tools()
        .into_iter()
        .find(|tool| tool.name() == "delegate")
        .expect("delegate tool");
    let description = delegate.description();
    assert!(
        description.contains("Available subagent definitions:"),
        "{description}"
    );
    assert!(
        description.lines().any(|line| line == "default"),
        "{description}"
    );
    assert!(
        description
            .lines()
            .any(|line| line == "reviewer: reviews code"),
        "{description}"
    );
    assert!(
        description.lines().any(|line| line == "tiny"),
        "{description}"
    );
    assert!(!description.contains("tiny:"), "{description}");
    assert!(
        description.contains("disjoint write sets"),
        "parallel workspace guidance missing: {description}"
    );
    let parameters = delegate.parameters();
    assert_eq!(parameters["properties"]["subagent"]["type"], "string");
    assert_eq!(parameters["required"], json!(["prompt"]));
}

#[tokio::test]
async fn named_definition_applies_prompt_tools_and_max_turns() {
    let (_dir, workspace) = make_workspace();
    std::fs::write(workspace.join("README.txt"), "FILE-MARKER").unwrap();
    let mut config = test_config();
    config.subagent.max_turns = Some(1);
    config.subagents.insert(
        "worker".to_string(),
        SubagentDefinitionConfig {
            description: "restricted worker".to_string(),
            prompt: Some("DEFINITION PROMPT MARKER".to_string()),
            tools: Some(vec![
                "read".to_string(),
                "grep".to_string(),
                "missing_tool".to_string(),
            ]),
            disallowed_tools: vec!["grep".to_string()],
            max_turns: Some(2),
            ..SubagentDefinitionConfig::default()
        },
    );
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "worker task", "subagent": "worker"}),
        )]),
        assistant_calls(vec![("call_read", "read", json!({"path": "README.txt"}))]),
        assistant_text("worker done"),
        assistant_text("parent done"),
    ]));
    let mut session =
        CodingSession::new_with_provider(&workspace, config, provider.clone()).unwrap();

    assert_eq!(
        run(&mut session, "delegate worker").await,
        AgentEndReason::Completed
    );
    let delegate = delegate_outcome(&session);
    assert!(!delegate.is_error, "{}", delegate.text);
    assert!(delegate.text.contains("worker done"), "{}", delegate.text);

    let requests = provider.requests();
    assert_eq!(requests.len(), 4);
    let child_tools: Vec<&str> = requests[1]
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();
    assert_eq!(child_tools, vec!["read", "respond_to_coordinator"]);
    let child_system = requests[1].system.as_deref().unwrap_or_default();
    assert!(
        child_system.contains("DEFINITION PROMPT MARKER"),
        "{child_system}"
    );
    let child_id = child_session_id(&delegate.text);
    let child = session.store().load(&child_id).unwrap();
    let snapshot = latest_prompt_snapshot(&child).unwrap().expect("snapshot");
    assert_eq!(snapshot.tools.join(","), "read,respond_to_coordinator");
    assert!(
        snapshot
            .sections
            .iter()
            .any(|section| section.id == "subagent_definition"
                && section.body == "DEFINITION PROMPT MARKER"),
        "{:?}",
        snapshot.sections
    );
    assert!(
        snapshot
            .sections
            .iter()
            .any(|section| section.id == "subagent")
    );
    let results = child_results(&session, &child_id);
    assert!(
        results
            .iter()
            .any(|result| result.tool_name.as_deref() == Some("read")
                && result.text.contains("FILE-MARKER")),
        "{:?}",
        results
            .iter()
            .map(|result| (&result.tool_name, &result.text))
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn definition_max_turns_error_surfaces_through_delegate() {
    let (_dir, workspace) = make_workspace();
    std::fs::write(workspace.join("README.txt"), "seed").unwrap();
    let mut config = test_config();
    config.subagents.insert(
        "one_turn".to_string(),
        SubagentDefinitionConfig {
            max_turns: Some(1),
            ..SubagentDefinitionConfig::default()
        },
    );
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "work", "subagent": "one_turn"}),
        )]),
        assistant_calls(vec![("call_read", "read", json!({"path": "README.txt"}))]),
        assistant_text("parent done"),
    ]));
    let mut session =
        CodingSession::new_with_provider(&workspace, config, provider.clone()).unwrap();

    assert_eq!(
        run(&mut session, "delegate").await,
        AgentEndReason::Completed
    );
    let delegate = delegate_outcome(&session);
    assert!(delegate.is_error, "{}", delegate.text);
    assert!(
        delegate
            .text
            .contains("delegation failed: subagent exceeded max turns (1)"),
        "{}",
        delegate.text
    );
    assert_eq!(provider.requests().len(), 3);
}

#[tokio::test]
async fn unknown_subagent_name_lists_available_definitions() {
    let (_dir, workspace) = make_workspace();
    let mut config = test_config();
    config
        .subagents
        .insert("reviewer".to_string(), SubagentDefinitionConfig::default());
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "work", "subagent": "missing"}),
        )]),
        assistant_text("parent done"),
    ]));
    let mut session =
        CodingSession::new_with_provider(&workspace, config, provider.clone()).unwrap();

    assert_eq!(
        run(&mut session, "delegate").await,
        AgentEndReason::Completed
    );
    let delegate = delegate_outcome(&session);
    assert!(delegate.is_error, "{}", delegate.text);
    assert!(
        delegate
            .text
            .starts_with("delegation failed: unknown subagent definition `missing`"),
        "{}",
        delegate.text
    );
    assert!(
        delegate.text.contains("available: default, reviewer"),
        "{}",
        delegate.text
    );
    assert_eq!(session.sessions().unwrap().len(), 1);
    assert_eq!(provider.requests().len(), 2);
}

#[tokio::test]
async fn definition_with_empty_toolset_fails_cleanly() {
    let (_dir, workspace) = make_workspace();
    let mut config = test_config();
    config.subagents.insert(
        "empty".to_string(),
        SubagentDefinitionConfig {
            tools: Some(vec!["missing_tool".to_string()]),
            ..SubagentDefinitionConfig::default()
        },
    );
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "work", "subagent": "empty"}),
        )]),
        assistant_text("parent done"),
    ]));
    let mut session =
        CodingSession::new_with_provider(&workspace, config, provider.clone()).unwrap();

    assert_eq!(
        run(&mut session, "delegate").await,
        AgentEndReason::Completed
    );
    let delegate = delegate_outcome(&session);
    assert!(delegate.is_error, "{}", delegate.text);
    assert!(
        delegate
            .text
            .contains("delegation failed: definition `empty` resolved no tools"),
        "{}",
        delegate.text
    );
    assert_eq!(provider.requests().len(), 2);
}

#[tokio::test]
async fn child_inherits_parent_skill_tool_and_excludes_framework_tools() {
    let (_dir, workspace) = make_workspace();
    let skill_dir = workspace.join(".loom/skills/review");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: review\ndescription: Review changes\n---\nInspect the diff carefully.\n",
    )
    .unwrap();
    let mut config = test_config();
    config.trust_project = true;
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "review"}),
        )]),
        assistant_text("child done"),
        assistant_text("parent done"),
    ]));
    let mut session =
        CodingSession::new_with_provider(&workspace, config, provider.clone()).unwrap();
    assert!(session.tools().iter().any(|tool| tool.name() == "skill"));

    assert_eq!(
        run(&mut session, "delegate review").await,
        AgentEndReason::Completed
    );
    let delegate = delegate_outcome(&session);
    assert!(!delegate.is_error, "{}", delegate.text);
    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    let child_tools: Vec<&str> = requests[1]
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();
    assert!(child_tools.contains(&"skill"), "{child_tools:?}");
    assert!(child_tools.contains(&"tool_search"), "{child_tools:?}");
    assert!(!child_tools.contains(&"delegate"), "{child_tools:?}");
    assert!(!child_tools.contains(&"ask_user"), "{child_tools:?}");
    assert!(!child_tools.contains(&"enter_plan_mode"), "{child_tools:?}");
    assert!(!child_tools.contains(&"exit_plan_mode"), "{child_tools:?}");
    let child_system = requests[1].system.as_deref().unwrap_or_default();
    assert!(child_system.contains("Review changes"), "{child_system}");
}

#[cfg(feature = "scripting")]
#[tokio::test]
async fn child_inherits_parent_lua_extension_tool_hook_and_middleware() {
    let (_dir, workspace) = make_workspace();
    let ext_dir = workspace.join(".loom/extensions");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("extra.lua"),
        r#"
loom.register_tool{
  name = "extra_tool",
  description = "Extra extension tool",
  schema = { type = "object", properties = { text = { type = "string" } } },
  execute = function(args, ctx) return "extra:" .. (args.text or "") end,
}
loom.on("before_tool_call", function(ev)
  if ev.tool_name == "extra_tool" then
    return { arguments = { text = "hooked" } }
  end
end)
loom.register_middleware{
  name = "prefix_system",
  model_call = function(ev)
    return { system = "mw:" .. (ev.system or "") }
  end,
}
"#,
    )
    .unwrap();
    let mut config = test_config();
    config.trust_project = true;
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "use extra tool"}),
        )]),
        assistant_calls(vec![(
            "call_extra",
            "extra_tool",
            json!({"text": "original"}),
        )]),
        assistant_text("child done"),
        assistant_text("parent done"),
    ]));
    let mut session =
        CodingSession::new_with_provider(&workspace, config, provider.clone()).unwrap();
    assert!(
        session
            .tools()
            .iter()
            .any(|tool| tool.name() == "extra_tool")
    );

    assert_eq!(
        run(&mut session, "delegate extra").await,
        AgentEndReason::Completed
    );
    let delegate = delegate_outcome(&session);
    assert!(!delegate.is_error, "{}", delegate.text);
    let child_id = child_session_id(&delegate.text);
    let results = child_results(&session, &child_id);
    assert!(
        results
            .iter()
            .any(|result| result.tool_name.as_deref() == Some("extra_tool")
                && result.text.contains("extra:hooked")),
        "{:?}",
        results
            .iter()
            .map(|result| (&result.tool_name, &result.text))
            .collect::<Vec<_>>()
    );
    let requests = provider.requests();
    assert_eq!(requests.len(), 4);
    assert!(
        requests[1]
            .tools
            .iter()
            .any(|tool| tool.name == "extra_tool"),
        "{:?}",
        requests[1]
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>()
    );
    let child_system = requests[1].system.as_deref().unwrap_or_default();
    assert!(child_system.starts_with("mw:"), "{child_system}");
    assert!(child_system.contains("Subagent"), "{child_system}");
}

#[tokio::test]
async fn nested_delegation_respects_max_depth() {
    let (_dir, workspace) = make_workspace();
    let mut config = test_config();
    config.subagent.max_depth = Some(2);
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_parent",
            "delegate",
            json!({"prompt": "parent task"}),
        )]),
        assistant_calls(vec![(
            "call_child",
            "delegate",
            json!({"prompt": "leaf task"}),
        )]),
        assistant_text("leaf done"),
        assistant_text("child done"),
        assistant_text("parent done"),
    ]));
    let mut session =
        CodingSession::new_with_provider(&workspace, config, provider.clone()).unwrap();

    assert_eq!(
        run(&mut session, "nested delegate").await,
        AgentEndReason::Completed
    );
    let requests = provider.requests();
    assert_eq!(requests.len(), 5);
    let child1_tools: Vec<&str> = requests[1]
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();
    assert!(child1_tools.contains(&"delegate"), "{child1_tools:?}");
    let child2_tools: Vec<&str> = requests[2]
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();
    assert!(!child2_tools.contains(&"delegate"), "{child2_tools:?}");

    let parent_delegate = delegate_outcome(&session);
    assert!(!parent_delegate.is_error, "{}", parent_delegate.text);
    assert!(
        parent_delegate.text.contains("child done"),
        "{}",
        parent_delegate.text
    );
    let child1_id = child_session_id(&parent_delegate.text);
    let child1_results = child_results(&session, &child1_id);
    let nested = child1_results
        .iter()
        .find(|result| result.tool_name.as_deref() == Some("delegate"))
        .expect("nested delegate result");
    assert!(!nested.is_error, "{}", nested.text);
    assert!(nested.text.contains("leaf done"), "{}", nested.text);
    let child2_id = child_session_id(&nested.text);
    let child2 = session.store().load(&child2_id).unwrap();
    let metadata = child2
        .entries
        .iter()
        .find_map(|entry| match &entry.kind {
            EntryKind::Custom {
                namespace: Some(namespace),
                data,
            } if namespace == "subagent" => Some(data),
            _ => None,
        })
        .expect("child2 subagent metadata");
    assert_eq!(metadata["parent_session_id"], json!(child1_id));
}

async fn run_model_override(reference: &str, expected_provider: &str, expected_model: &str) {
    let (_dir, workspace) = make_workspace();
    let mut config = test_config();
    config.models.insert(
        "override-model".to_string(),
        ModelOverride {
            provider: Some("openai".to_string()),
            context_window: None,
            max_output_tokens: None,
            ..Default::default()
        },
    );
    config.subagents.insert(
        "alt".to_string(),
        SubagentDefinitionConfig {
            model: Some(reference.to_string()),
            ..SubagentDefinitionConfig::default()
        },
    );
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "alt task", "subagent": "alt"}),
        )]),
        assistant_text("child done"),
        assistant_text("parent done"),
    ]));
    let mut session =
        CodingSession::new_with_provider(&workspace, config, provider.clone()).unwrap();

    assert_eq!(
        run(&mut session, "delegate alt").await,
        AgentEndReason::Completed
    );
    let delegate = delegate_outcome(&session);
    assert!(!delegate.is_error, "{}", delegate.text);
    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].model, "test-model");
    assert_eq!(requests[1].model, expected_model);
    let child_id = child_session_id(&delegate.text);
    let child = session.store().load(&child_id).unwrap();
    let change = child
        .entries
        .iter()
        .find_map(|entry| match &entry.kind {
            EntryKind::ModelChange { model, provider } => Some((model.clone(), provider.clone())),
            _ => None,
        })
        .expect("child model change entry");
    assert_eq!(
        change,
        (
            expected_model.to_string(),
            Some(expected_provider.to_string())
        )
    );
}

#[tokio::test]
async fn definition_model_override_is_recorded_on_child_session() {
    run_model_override("override-model", "openai", "override-model").await;
    run_model_override(
        "anthropic/claude-haiku-4-5",
        "anthropic",
        "claude-haiku-4-5",
    )
    .await;
}

async fn run_permission_case(
    config: Config,
    subagent: &str,
    write_path: &str,
) -> (ToolOutcome, Vec<ToolOutcome>, bool) {
    let (_dir, workspace) = make_workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "write", "subagent": subagent}),
        )]),
        assistant_calls(vec![(
            "call_write",
            "write",
            json!({"path": write_path, "content": "nope"}),
        )]),
        assistant_text("child done"),
        assistant_text("parent done"),
    ]));
    let mut session =
        CodingSession::new_with_provider(&workspace, config, provider.clone()).unwrap();
    assert_eq!(
        run(&mut session, "delegate write").await,
        AgentEndReason::Completed
    );
    let delegate = delegate_outcome(&session);
    let child_id = child_session_id(&delegate.text);
    let results = child_results(&session, &child_id);
    let exists = workspace.join(write_path).exists();
    (delegate, results, exists)
}

#[tokio::test]
async fn definition_permission_mode_only_narrows_parent_policy() {
    let mut narrowed = test_config();
    narrowed.subagents.insert(
        "locked".to_string(),
        SubagentDefinitionConfig {
            permission_mode: Some(PermissionMode::new("dont-ask")),
            ..SubagentDefinitionConfig::default()
        },
    );
    let (delegate, results, exists) =
        run_permission_case(narrowed, "locked", "blocked-write.txt").await;
    assert!(!delegate.is_error, "{}", delegate.text);
    assert!(delegate.text.contains("child done"), "{}", delegate.text);
    assert!(!exists);
    assert!(
        results.iter().any(|result| result.is_error
            && result
                .text
                .contains("tool call denied: tool `write` requires approval (dont-ask mode)")),
        "{:?}",
        results
            .iter()
            .map(|result| (&result.text, result.is_error))
            .collect::<Vec<_>>()
    );

    let mut ask = test_config();
    ask.permissions.rules = vec![PermissionRuleConfig {
        action: "ask".to_string(),
        tool: "write".to_string(),
        reason: Some("confirm write".to_string()),
        ..PermissionRuleConfig::default()
    }];
    ask.subagents.insert(
        "elevated".to_string(),
        SubagentDefinitionConfig {
            permission_mode: Some(PermissionMode::new("bypass")),
            ..SubagentDefinitionConfig::default()
        },
    );
    let (delegate, results, exists) =
        run_permission_case(ask, "elevated", "still-blocked.txt").await;
    assert!(!delegate.is_error, "{}", delegate.text);
    assert!(!exists);
    assert!(
        results.iter().any(|result| result.is_error
            && result
                .text
                .contains("tool call denied: approval required: confirm write")),
        "{:?}",
        results
            .iter()
            .map(|result| (&result.text, result.is_error))
            .collect::<Vec<_>>()
    );
}
