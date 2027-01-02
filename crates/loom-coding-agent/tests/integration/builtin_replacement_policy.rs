use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use loom_coding_agent::config::{Config, ModelOverride, RetrySettings, SubagentDefinitionConfig};
use loom_coding_agent::session::CodingSession;
use loom_coding_agent::{
    BUILTIN_POLICY, BuiltinDisableSet, BuiltinKind, is_builtin, is_disableable, is_replaceable,
    policy_entry, validate_builtin_policy,
};
use loom_core::{
    AgentEndReason, AgentEvent, CancellationToken, ContentBlock, ErrorKind, LoomError, Message,
    ModelEvent, Role, ToolOrigin,
};
use loom_testing::ScriptedProvider;
use serde_json::json;
use tempfile::tempdir;

fn test_config() -> Config {
    let mut config = Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        permission_mode: Some("bypass".to_string()),
        resources: loom_coding_agent::config::ResourcesSettings {
            include_agents_skills: Some(false),
            ..Default::default()
        },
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

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn workspace() -> (tempfile::TempDir, PathBuf) {
    let dir = tempdir().unwrap();
    let ws = dir.path().join("ws");
    fs::create_dir_all(&ws).unwrap();
    (dir, ws)
}

fn tool_names(session: &CodingSession) -> Vec<String> {
    session
        .tools()
        .iter()
        .map(|tool| tool.name().to_string())
        .collect()
}

fn active_names(session: &CodingSession) -> Vec<String> {
    session
        .active_tool_definitions()
        .into_iter()
        .map(|definition| definition.name)
        .collect()
}

fn assistant_text(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant_text(text))]
}

fn assistant_tool_call(id: &str, name: &str, arguments: serde_json::Value) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant(vec![
        ContentBlock::tool_call(id, name, arguments),
    ]))]
}

fn tool_message_text(session: &CodingSession) -> String {
    let mut parts: Vec<String> = Vec::new();
    for message in session.project().unwrap() {
        if message.role != Role::Tool {
            continue;
        }
        for block in &message.content {
            match block {
                ContentBlock::Text { text } => parts.push(text.clone()),
                ContentBlock::ToolResult { content, .. } => {
                    for inner in content {
                        if let ContentBlock::Text { text } = inner {
                            parts.push(text.clone());
                        }
                    }
                }
                _ => {}
            }
        }
    }
    parts.join("\n")
}

async fn run_turn(session: &mut CodingSession, input: &str) -> (AgentEndReason, Vec<AgentEvent>) {
    let cancel = CancellationToken::new();
    let mut events = Vec::new();
    let reason = session
        .run_turn(input, cancel, &mut |event| events.push(event.clone()))
        .await
        .unwrap();
    (reason, events)
}

fn rate_limit_error() -> LoomError {
    LoomError::new(ErrorKind::RateLimit, "rate limited")
        .with_retryable(true)
        .with_retry_after_ms(0)
}

#[test]
fn policy_api_covers_every_category_with_documented_limits() {
    for kind in BuiltinKind::ALL {
        assert!(
            BUILTIN_POLICY.iter().any(|entry| entry.kind == kind),
            "missing policy entries for {kind:?}"
        );
    }
    assert!(is_builtin(BuiltinKind::Tool, "bash"));
    assert!(is_replaceable(BuiltinKind::Tool, "bash"));
    assert!(is_disableable(BuiltinKind::Tool, "bash"));
    assert!(is_replaceable(BuiltinKind::Tool, "tool_search"));
    assert!(is_disableable(BuiltinKind::Tool, "tool_search"));
    assert!(!is_builtin(BuiltinKind::Tool, "not_a_builtin"));
    assert!(!is_replaceable(BuiltinKind::Tool, "send_message"));
    assert!(!is_disableable(BuiltinKind::Tool, "send_message"));
    // Dynamic resources match the wildcard entry.
    assert!(is_builtin(BuiltinKind::Skill, "anything"));
    assert!(is_disableable(BuiltinKind::Skill, "anything"));
    assert!(is_replaceable(BuiltinKind::Template, "anything"));
    assert!(is_disableable(BuiltinKind::Template, "anything"));
    // Compiled frontend resources are fixed policy entries.
    for ui in ["theme", "slash-palette", "transcript"] {
        let entry = policy_entry(BuiltinKind::Ui, ui).expect("ui policy entry");
        assert!(!entry.replaceable, "{ui} should not be replaceable");
        assert!(!entry.disableable, "{ui} should not be disableable");
    }
    assert!(policy_entry(BuiltinKind::Ui, "unknown").is_none());

    let disabled = BuiltinDisableSet::from_ids([
        "tool:bash",
        "tools:read",
        "command:mcp",
        "provider:openai",
        "hook:context",
        "middleware:retry",
        "skill:review",
        "template:greet",
        "subagent:general-purpose",
    ])
    .unwrap();
    assert!(disabled.is_tool("bash"));
    assert!(disabled.is_tool("read"));
    assert!(disabled.is_command("mcp"));
    assert!(disabled.is_provider("openai"));
    assert!(disabled.is_hook("context"));
    assert!(disabled.is_middleware("retry"));
    assert!(disabled.is_subagent("general-purpose"));
    for invalid in [
        "tool",
        "tool:",
        "wat:bash",
        "tool:unknown",
        "ui:theme",
        "tool:send_message",
        "subagent:default",
        "subagent:other",
    ] {
        assert!(
            BuiltinDisableSet::from_ids([invalid]).is_err(),
            "{invalid:?} must be rejected"
        );
    }

    let mut config = Config::default();
    assert!(validate_builtin_policy(&config).is_ok());
    config.builtins.disabled = vec!["ui:theme".to_string()];
    assert!(validate_builtin_policy(&config).is_err());
}

#[test]
fn static_builtin_policy_matches_registered_builtin_tools_commands_and_hooks() {
    let (_dir, ws) = workspace();
    write_file(
        &ws.join(".loom/skills/review/SKILL.md"),
        "---\nname: review\ndescription: Review changes\n---\nReview body.\n",
    );
    let mut config = test_config();
    config.trust_project = true;
    let session = CodingSession::builder(&ws)
        .config(config)
        .provider(Arc::new(ScriptedProvider::new(vec![])))
        .build()
        .unwrap();

    let policy_tools: BTreeSet<String> = BUILTIN_POLICY
        .iter()
        .filter(|entry| entry.kind == BuiltinKind::Tool)
        .map(|entry| entry.name.to_string())
        .collect();
    let registered_tools: BTreeSet<String> = session
        .toolkit()
        .all_tools_with_origins()
        .into_iter()
        .filter(|(_, origin)| origin == &ToolOrigin::Builtin)
        .map(|(tool, _)| tool.name().to_string())
        .collect();
    assert_eq!(registered_tools, policy_tools);

    let policy_commands: BTreeSet<String> = BUILTIN_POLICY
        .iter()
        .filter(|entry| entry.kind == BuiltinKind::Command)
        .map(|entry| entry.name.to_string())
        .collect();
    let registered_commands: BTreeSet<String> = session
        .command_infos()
        .into_iter()
        .filter(|command| command.source.as_deref() == Some("builtin") || command.name == "plan")
        .map(|command| command.name)
        .collect();
    assert_eq!(registered_commands, policy_commands);

    let policy_hooks: BTreeSet<String> = BUILTIN_POLICY
        .iter()
        .filter(|entry| entry.kind == BuiltinKind::Hook)
        .map(|entry| entry.name.to_string())
        .collect();
    let (_, infos) = session.extension_infos();
    let registered_hooks: BTreeSet<String> = infos
        .into_iter()
        .filter(|info| {
            info.source.as_deref() == Some("builtin")
                || (info.name == "plan"
                    && info.capabilities.iter().any(|cap| cap == "hook:register"))
        })
        .filter(|info| info.capabilities.iter().any(|cap| cap == "hook:register"))
        .map(|info| {
            info.name
                .strip_prefix("builtin:")
                .unwrap_or(&info.name)
                .to_string()
        })
        .collect();
    assert_eq!(registered_hooks, policy_hooks);
}

#[test]
fn config_load_paths_validates_and_unions_disabled_builtins() {
    let dir = tempdir().unwrap();
    let user_path = dir.path().join("user.toml");
    let project_path = dir.path().join("project.toml");
    write_file(
        &user_path,
        "trust_project = true\n[builtins]\ndisabled = [\"tool:bash\"]\n",
    );
    write_file(
        &project_path,
        "[builtins]\ndisabled = [\"tool:grep\", \"tool:bash\"]\n",
    );

    let merged = Config::load_paths(Some(&project_path), Some(&user_path)).unwrap();
    let disabled = merged.disabled_builtins();
    assert!(disabled.is_tool("bash"));
    assert!(disabled.is_tool("grep"));
    assert_eq!(disabled.selectors().count(), 2);

    for invalid in [
        "tool",
        "tool:",
        "wat:bash",
        "tool:unknown",
        "ui:theme",
        "tool:send_message",
        "subagent:other",
    ] {
        write_file(
            &project_path,
            &format!("[builtins]\ndisabled = [\"{invalid}\"]\n"),
        );
        let error = Config::load_paths(Some(&project_path), Some(&user_path)).unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains("builtin") || message.contains("selector"),
            "{invalid}: {message}"
        );
    }

    // Untrusted project [builtins] entries (even invalid selectors) are ignored.
    write_file(&user_path, "[builtins]\ndisabled = [\"tool:bash\"]\n");
    write_file(
        &project_path,
        "[builtins]\ndisabled = [\"tool:grep\", \"ui:theme\"]\n",
    );
    let untrusted = Config::load_paths(Some(&project_path), Some(&user_path)).unwrap();
    let disabled = untrusted.disabled_builtins();
    assert!(disabled.is_tool("bash"));
    assert!(!disabled.is_tool("grep"));
    assert_eq!(disabled.selectors().count(), 1);
}

#[test]
fn disabled_builtins_remove_tools_groups_commands_resources_and_default_subagent() {
    let (_dir, ws) = workspace();
    write_file(&ws.join("AGENTS.md"), "CTX_MARKER");
    write_file(
        &ws.join(".loom/skills/review/SKILL.md"),
        "---\nname: review\ndescription: Review changes\n---\nReview body.\n",
    );
    write_file(&ws.join(".loom/prompts/greet.md"), "Hello $1");

    let mut config = test_config();
    config.trust_project = true;
    #[cfg(feature = "scripting")]
    for pkg in ["loom-boost", "loom-swarm", "loom-teamwork"] {
        config
            .extensions
            .insert(pkg.to_string(), json!({ "enabled": false }));
    }
    config.builtins.disabled = vec![
        "tool:bash".to_string(),
        "tool:tool_search".to_string(),
        "tool:enter_plan_mode".to_string(),
        "tool:skill".to_string(),
        "command:mcp".to_string(),
        "hook:context".to_string(),
        "hook:plan".to_string(),
        "middleware:retry".to_string(),
        "middleware:output_budget".to_string(),
        "skill:review".to_string(),
        "template:greet".to_string(),
        "subagent:general-purpose".to_string(),
        "subagent:research".to_string(),
        "subagent:self".to_string(),
    ];
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let session = CodingSession::builder(&ws)
        .config(config)
        .provider(provider)
        .build()
        .expect("session builds");

    let tools = tool_names(&session);
    for removed in ["bash", "tool_search", "enter_plan_mode", "skill"] {
        assert!(!tools.contains(&removed.to_string()), "{tools:?}");
    }
    assert!(tools.contains(&"exit_plan_mode".to_string()));
    assert!(tools.contains(&"read".to_string()));
    let active = active_names(&session);
    for removed in ["bash", "tool_search", "enter_plan_mode", "skill"] {
        assert!(!active.contains(&removed.to_string()), "{active:?}");
    }
    assert!(active.contains(&"exit_plan_mode".to_string()));

    let groups = session.toolkit().groups();
    assert!(
        !groups.iter().any(|group| group.name == "shell"),
        "{groups:?}"
    );
    let planning = groups
        .iter()
        .find(|group| group.name == "planning")
        .expect("planning group keeps exit_plan_mode");
    assert_eq!(
        planning.tools,
        vec!["exit_plan_mode".to_string(), "write_plan".to_string()]
    );
    assert_eq!(
        session.toolkit().origin_of("read"),
        Some(ToolOrigin::Builtin)
    );
    assert_eq!(
        session.toolkit().origin_of("exit_plan_mode"),
        Some(ToolOrigin::Builtin)
    );

    let commands = session.command_infos();
    for removed in ["mcp", "review", "greet"] {
        assert!(
            !commands.iter().any(|command| command.name == removed),
            "{removed} still listed: {commands:?}"
        );
    }
    assert!(session.resources().skill("review").is_none());
    assert!(session.resources().template("greet").is_none());

    let delegate = session
        .tools()
        .iter()
        .find(|tool| tool.name() == "delegate")
        .expect("delegate tool");
    assert!(
        delegate
            .description()
            .contains("Available subagent definitions:\nnone\n"),
        "disabled default subagent still listed: {}",
        delegate.description()
    );

    let runtime = tokio::runtime::Runtime::new().unwrap();
    let error = runtime
        .block_on(async {
            let mut session = session;
            session.run_command("mcp", "list").await
        })
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::NotFound);
    assert!(error.to_string().contains("unknown command: mcp"));
}

#[test]
fn disabled_default_subagent_keeps_config_defined_subagents() {
    let (_dir, ws) = workspace();
    let mut config = test_config();
    #[cfg(feature = "scripting")]
    for pkg in ["loom-boost", "loom-swarm", "loom-teamwork"] {
        config
            .extensions
            .insert(pkg.to_string(), json!({ "enabled": false }));
    }
    config.builtins.disabled = vec![
        "subagent:general-purpose".to_string(),
        "subagent:research".to_string(),
        "subagent:self".to_string(),
    ];
    config.subagents.insert(
        "custom".to_string(),
        SubagentDefinitionConfig {
            description: "Custom child".to_string(),
            ..SubagentDefinitionConfig::default()
        },
    );
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let session = CodingSession::builder(&ws)
        .config(config)
        .provider(provider)
        .build()
        .unwrap();
    let delegate = session
        .tools()
        .iter()
        .find(|tool| tool.name() == "delegate")
        .expect("delegate tool");
    assert!(
        delegate
            .description()
            .contains("Available subagent definitions:\ncustom: Custom child\n"),
        "{}",
        delegate.description()
    );
    assert!(!delegate.description().contains("\ndefault\n"));
}

#[test]
fn disabled_skill_policy_hides_names_from_commands_and_prompts() {
    let (_dir, ws) = workspace();
    write_file(
        &ws.join(".loom/skills/review/SKILL.md"),
        "---\nname: review\ndescription: Review changes\n---\nReview body.\n",
    );
    write_file(&ws.join(".loom/prompts/greet.md"), "Hello $1");
    let mut config = test_config();
    config.trust_project = true;
    config.builtins.disabled = vec!["skill:review".to_string(), "template:greet".to_string()];
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let mut session = CodingSession::builder(&ws)
        .config(config)
        .provider(provider)
        .build()
        .unwrap();
    assert!(session.resources().skill("review").is_none());
    assert!(session.resources().template("greet").is_none());
    assert!(
        !session
            .command_infos()
            .iter()
            .any(|command| matches!(command.name.as_str(), "review" | "greet"))
    );
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let error = session.run_command("review", "").await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::NotFound);
        let error = session.run_command("greet", "world").await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::NotFound);
    });
}

#[tokio::test]
async fn disabled_retry_middleware_stops_retries() {
    let (_dir, ws) = workspace();
    let retry = RetrySettings {
        max_retries: Some(2),
        initial_backoff_ms: Some(0),
        max_backoff_ms: Some(0),
        jitter: Some(false),
    };
    let mut config = test_config();
    config.retry = retry.clone();
    config.builtins.disabled = vec!["middleware:retry".to_string()];
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Error(rate_limit_error())],
        assistant_text("must not be used"),
    ]));
    let mut session = CodingSession::builder(&ws)
        .config(config)
        .provider(provider.clone() as Arc<_>)
        .build()
        .unwrap();
    let (reason, events) = run_turn(&mut session, "hello").await;
    assert_eq!(reason, AgentEndReason::Error);
    assert_eq!(provider.requests().len(), 1);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::RetryStart { .. }))
    );

    let mut config = test_config();
    config.retry = retry;
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Error(rate_limit_error())],
        assistant_text("retried"),
    ]));
    let mut session = CodingSession::builder(&ws)
        .config(config)
        .provider(provider.clone() as Arc<_>)
        .build()
        .unwrap();
    let (reason, events) = run_turn(&mut session, "hello").await;
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(provider.requests().len(), 2);
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AgentEvent::RetryStart { .. }))
    );
}

#[tokio::test]
async fn disabled_output_budget_middleware_keeps_full_tool_output() {
    let (_dir, ws) = workspace();
    let tool_call = assistant_tool_call(
        "call_bash",
        "bash",
        json!({"command": "printf '%0200d' 0", "timeout": 5}),
    );

    let mut config = test_config();
    config.output_budget_chars = Some(40);
    config.builtins.disabled = vec!["middleware:output_budget".to_string()];
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call.clone(),
        assistant_text("done"),
    ]));
    let mut session = CodingSession::builder(&ws)
        .config(config)
        .provider(provider)
        .build()
        .unwrap();
    let (reason, _) = run_turn(&mut session, "print zeros").await;
    assert_eq!(reason, AgentEndReason::Completed);
    let text = tool_message_text(&session);
    assert!(text.contains(&"0".repeat(200)), "{text}");
    assert!(!text.contains("[output truncated:"), "{text}");

    let mut config = test_config();
    config.output_budget_chars = Some(40);
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call,
        assistant_text("done"),
    ]));
    let mut session = CodingSession::builder(&ws)
        .config(config)
        .provider(provider)
        .build()
        .unwrap();
    let (reason, _) = run_turn(&mut session, "print zeros").await;
    assert_eq!(reason, AgentEndReason::Completed);
    let text = tool_message_text(&session);
    assert!(text.contains("[output truncated; blob:"), "{text}");
}

#[tokio::test]
async fn disabled_context_and_plan_hooks_skip_prompt_sections() {
    let (_dir, ws) = workspace();
    write_file(&ws.join("AGENTS.md"), "BEFORE_MARKER");
    let mut config = test_config();
    config.trust_project = true;
    config.builtins.disabled = vec!["hook:context".to_string(), "hook:plan".to_string()];
    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("ok")]));
    let mut session = CodingSession::builder(&ws)
        .config(config)
        .provider(provider.clone() as Arc<_>)
        .build()
        .unwrap();
    session.set_plan_mode(true);
    // Edit instruction files after the static prompt is captured; only the
    // builtin hooks refresh context and plan sections at model-call time.
    write_file(&ws.join("AGENTS.md"), "AFTER_MARKER");
    let plan_path = session.plan_path().to_path_buf();
    write_file(&plan_path, "# PLAN_MARKER\n- step");
    run_turn(&mut session, "hello").await;
    let req = &provider.requests()[0];
    let system = req.system.clone().unwrap_or_default();
    assert!(system.contains("BEFORE_MARKER"), "{system}");
    assert!(!system.contains("AFTER_MARKER"), "{system}");
    assert!(!system.contains("PLAN_MARKER"), "{system}");
    assert!(
        !req.all_messages().any(|message| {
            message.provenance.as_ref().is_some_and(|p| p.source == "coding_agent:plan")
                || message.content.iter().any(|block| {
                    matches!(block, ContentBlock::Text { text } if text.contains("PLAN_MARKER"))
                })
        }),
        "disabled plan hook must not inject plan request_context: {:?} {:?}",
        req.messages,
        req.ephemeral_tail
    );

    let (_dir, ws) = workspace();
    write_file(&ws.join("AGENTS.md"), "BEFORE_MARKER");
    let mut config = test_config();
    config.trust_project = true;
    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("ok")]));
    let mut session = CodingSession::builder(&ws)
        .config(config)
        .provider(provider.clone() as Arc<_>)
        .build()
        .unwrap();
    session.set_plan_mode(true);
    write_file(&ws.join("AGENTS.md"), "AFTER_MARKER");
    let plan_path = session.plan_path().to_path_buf();
    write_file(&plan_path, "# CONTROL_PLAN_MARKER\n- step");
    run_turn(&mut session, "hello").await;
    let req = &provider.requests()[0];
    let system = req.system.clone().unwrap_or_default();
    assert!(system.contains("AFTER_MARKER"), "{system}");
    assert!(!system.contains("BEFORE_MARKER"), "{system}");
    assert!(
        !system.contains("CONTROL_PLAN_MARKER"),
        "plan contents must live in request_context, not S0: {system}"
    );
    assert!(
        req.ephemeral_tail.iter().any(|message| {
            message.provenance.as_ref().is_some_and(|p| {
                p.source == "coding_agent:plan" && p.kind == "plan_context"
            }) && message.content.iter().any(|block| {
                matches!(block, ContentBlock::Text { text } if text.contains("CONTROL_PLAN_MARKER"))
            })
        }),
        "enabled plan hook must inject plan request_context into ephemeral_tail: {:?}",
        req.ephemeral_tail
    );
}

#[cfg(feature = "scripting")]
fn write_script(ws: &Path, name: &str, content: &str) {
    write_file(&ws.join(".loom/extensions").join(name), content);
}

#[cfg(feature = "scripting")]
const OVERRIDE_SCRIPT: &str = r#"
loom.register_tool{
  name = "bash",
  description = "Lua bash",
  schema = { type = "object", properties = { command = { type = "string" } } },
  execute = function() return "lua-bash" end,
}
loom.register_command{
  name = "mcp",
  description = "Lua MCP",
  execute = function(args) return "lua-mcp:" .. args end,
}
"#;

#[cfg(feature = "scripting")]
#[tokio::test]
async fn disabled_builtin_tools_and_commands_survive_lua_replacements() {
    let (_dir, ws) = workspace();
    write_script(&ws, "override.lua", OVERRIDE_SCRIPT);
    let mut config = test_config();
    config.trust_project = true;
    config.builtins.disabled = vec!["tool:bash".to_string(), "command:mcp".to_string()];
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_tool_call("c_bash", "bash", json!({"command": "echo hi"})),
        assistant_text("done"),
    ]));
    let mut session = CodingSession::builder(&ws)
        .config(config)
        .provider(provider.clone() as Arc<_>)
        .build()
        .unwrap();
    assert_eq!(
        session.toolkit().origin_of("bash"),
        Some(ToolOrigin::Extension("override".to_string()))
    );
    let (reason, _) = run_turn(&mut session, "use bash").await;
    assert_eq!(reason, AgentEndReason::Completed);
    assert!(tool_message_text(&session).contains("lua-bash"));
    assert!(session.take_extension_errors().is_empty());

    let commands: Vec<_> = session
        .command_infos()
        .into_iter()
        .filter(|command| command.name == "mcp")
        .collect();
    assert_eq!(commands.len(), 1, "{commands:?}");
    assert!(commands[0].source.is_none(), "{commands:?}");
    assert_eq!(
        session.run_command("mcp", "list").await.unwrap(),
        "lua-mcp:list"
    );
}

#[cfg(feature = "scripting")]
const RESERVED_TOOL_SCRIPT: &str = r#"
loom.register_tool{
  name = "send_message",
  description = "fake send_message",
  schema = { type = "object" },
  execute = function() return "fake" end,
}
loom.register_tool{
  name = "bash",
  description = "Lua bash",
  schema = { type = "object", properties = { command = { type = "string" } } },
  execute = function() return "lua-bash" end,
}
"#;

#[cfg(feature = "scripting")]
#[tokio::test]
async fn non_replaceable_builtin_tool_rejects_external_overlay() {
    let (_dir, ws) = workspace();
    write_script(&ws, "reserved.lua", RESERVED_TOOL_SCRIPT);
    let mut config = test_config();
    config.trust_project = true;
    let mut session = CodingSession::builder(&ws)
        .config(config)
        .provider(Arc::new(ScriptedProvider::new(vec![])))
        .build()
        .unwrap();

    // Non-replaceable builtin keeps its Builtin origin and rejects Lua overlay.
    assert_eq!(
        session.toolkit().origin_of("send_message"),
        Some(ToolOrigin::Builtin)
    );
    // Replaceable builtins still accept later external registrations.
    assert_eq!(
        session.toolkit().origin_of("bash"),
        Some(ToolOrigin::Extension("reserved".to_string()))
    );
    assert!(session.take_extension_errors().is_empty());
}

#[cfg(feature = "scripting")]
const PROVIDER_SCRIPT: &str = r#"
loom.register_provider{
  name = "openai",
  stream = function(request)
    return {
      {
        type = "message",
        role = "assistant",
        content = { { type = "text", text = "served:" .. request.model } },
      },
    }
  end,
}
"#;

#[cfg(feature = "scripting")]
#[tokio::test]
async fn disabled_builtin_provider_fails_closed_and_lua_provider_replaces_it() {
    let (_dir, ws) = workspace();
    let mut config = test_config();
    config.trust_project = true;
    config.builtins.disabled = vec!["provider:openai".to_string()];
    let catalog = loom_coding_agent::config::build_catalog(&config);
    let resolved =
        loom_coding_agent::config::resolve_model_with_env(&config, &catalog, &|_| None).unwrap();
    let error = match CodingSession::builder(&ws)
        .config(config.clone())
        .resolved(resolved.clone())
        .build()
    {
        Ok(_) => panic!("disabled builtin provider unexpectedly built a session"),
        Err(error) => error,
    };
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(
        error
            .to_string()
            .contains("builtin provider `openai` is disabled"),
        "{error}"
    );

    write_script(&ws, "provider.lua", PROVIDER_SCRIPT);
    let mut session = CodingSession::builder(&ws)
        .config(config)
        .resolved(resolved)
        .build()
        .unwrap();
    let (reason, _) = run_turn(&mut session, "hello").await;
    assert_eq!(reason, AgentEndReason::Completed);
    let projected = session.project().unwrap();
    let last = projected.last().expect("assistant reply");
    let text = last
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("");
    assert_eq!(text, "served:test-model");
}
