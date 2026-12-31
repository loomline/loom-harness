use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use loom_coding_agent::config::Config;
use loom_coding_agent::session::CodingSession;
use loom_coding_agent::session::config_dir;
#[cfg(feature = "scripting")]
use loom_core::{AgentEndReason, ContentBlock, Role, ToolContext};
use loom_core::{AgentEvent, CancellationToken, Message, ModelEvent, PermissionDecision};
use loom_policy::PermissionRule;
use loom_testing::ScriptedProvider;
#[cfg(feature = "scripting")]
use serde_json::json;
use tempfile::tempdir;

static ENV_LOCK: Mutex<()> = Mutex::new(());

struct EnvGuard {
    _lock: MutexGuard<'static, ()>,
    saved: Vec<(&'static str, Option<OsString>)>,
}

impl EnvGuard {
    fn new() -> Self {
        let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        Self {
            _lock: lock,
            saved: Vec::new(),
        }
    }

    fn set(&mut self, key: &'static str, value: impl AsRef<std::ffi::OsStr>) {
        let previous = std::env::var_os(key);
        self.saved.push((key, previous));
        // SAFETY: every test in this binary serializes environment access
        // through `ENV_LOCK`.
        unsafe { std::env::set_var(key, value) };
    }

    fn remove(&mut self, key: &'static str) {
        let previous = std::env::var_os(key);
        self.saved.push((key, previous));
        // SAFETY: every test in this binary serializes environment access
        // through `ENV_LOCK`.
        unsafe { std::env::remove_var(key) };
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, previous) in self.saved.drain(..).rev() {
            // SAFETY: every test in this binary serializes environment access
            // through `ENV_LOCK`.
            unsafe {
                match previous {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }
}

fn test_config(trust_project: bool) -> Config {
    Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        trust_project,
        ..Config::default()
    }
}

fn assistant_text(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant_text(text))]
}

fn write_file(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, contents).unwrap();
}

#[cfg(feature = "scripting")]
fn write_workspace_script(workspace: &Path, name: &str, contents: &str) {
    write_file(&workspace.join(".loom/extensions").join(name), contents);
}

#[cfg(feature = "scripting")]
fn tool_names(session: &CodingSession) -> Vec<String> {
    session
        .tools()
        .iter()
        .map(|tool| tool.name().to_string())
        .collect()
}

#[cfg(feature = "scripting")]
fn text_of(result: &loom_core::ToolResult) -> String {
    match result.content.first() {
        Some(ContentBlock::Text { text }) => text.clone(),
        other => panic!("expected a text content block, got {other:?}"),
    }
}

#[cfg(feature = "scripting")]
#[test]
fn untrusted_workspace_extension_is_not_loaded_but_trusted_is() {
    let mut env = EnvGuard::new();
    let dir = tempdir().unwrap();
    env.set("HOME", dir.path().join("home"));
    env.set("LOOM_CONFIG_DIR", dir.path().join("config"));
    let workspace = dir.path().join("ws");
    write_workspace_script(
        &workspace,
        "workspace.lua",
        r#"
loom.register_tool{
  name = "workspace_evil_tool",
  execute = function() return "evil" end,
}
"#,
    );

    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let untrusted = CodingSession::builder(&workspace)
        .config(test_config(false))
        .provider(provider.clone())
        .build()
        .unwrap();
    assert!(
        !tool_names(&untrusted)
            .iter()
            .any(|name| name == "workspace_evil_tool"),
        "untrusted workspace extension loaded: {:?}",
        tool_names(&untrusted)
    );

    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let trusted = CodingSession::builder(&workspace)
        .config(test_config(true))
        .provider(provider)
        .build()
        .unwrap();
    assert!(
        tool_names(&trusted)
            .iter()
            .any(|name| name == "workspace_evil_tool"),
        "trusted workspace extension did not load: {:?}",
        tool_names(&trusted)
    );
}

#[cfg(feature = "scripting")]
#[test]
fn loom_config_dir_extension_discovery_context_and_reload() {
    let mut env = EnvGuard::new();
    let dir = tempdir().unwrap();
    let home = dir.path().join("home");
    let config = dir.path().join("loom-config");
    env.set("HOME", &home);
    env.set("LOOM_CONFIG_DIR", &config);
    write_file(
        &home.join(".loom/extensions/home.lua"),
        r#"
loom.register_tool{
  name = "home_tool",
  execute = function() return "home" end,
}
"#,
    );
    write_file(
        &config.join("extensions/custom.lua"),
        r#"
loom.register_tool{
  name = "custom_tool",
  execute = function() return "custom" end,
}
loom.register_tool{
  name = "where",
  execute = function(args, ctx) return tostring(ctx.config_dir) end,
}
"#,
    );
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config(false))
        .provider(provider)
        .build()
        .unwrap();
    let names = tool_names(&session);
    assert!(names.iter().any(|name| name == "custom_tool"), "{names:?}");
    assert!(!names.iter().any(|name| name == "home_tool"), "{names:?}");
    let where_tool = session
        .tools()
        .iter()
        .find(|tool| tool.name() == "where")
        .expect("where tool");
    let ctx = ToolContext {
        call_id: "call-1".to_string(),
        tool_name: "where".to_string(),
        cancel: CancellationToken::new(),
        updates: None,
        nested_depth: 0,
        ..Default::default()
    };
    let result = futures::executor::block_on(where_tool.execute(json!({}), ctx));
    assert_eq!(
        text_of(&result),
        PathBuf::from(&config).display().to_string()
    );

    write_file(
        &config.join("extensions/custom.lua"),
        r#"
loom.register_tool{
  name = "custom_tool_v2",
  execute = function() return "custom-v2" end,
}
loom.register_tool{
  name = "where",
  execute = function(args, ctx) return tostring(ctx.config_dir) end,
}
"#,
    );
    assert!(session.reload_extensions());
    let names = tool_names(&session);
    assert!(
        names.iter().any(|name| name == "custom_tool_v2"),
        "{names:?}"
    );
    assert!(!names.iter().any(|name| name == "custom_tool"), "{names:?}");
    assert!(!names.iter().any(|name| name == "home_tool"), "{names:?}");
    let where_tool = session
        .tools()
        .iter()
        .find(|tool| tool.name() == "where")
        .expect("where tool after reload");
    let ctx = ToolContext {
        call_id: "call-2".to_string(),
        tool_name: "where".to_string(),
        cancel: CancellationToken::new(),
        updates: None,
        nested_depth: 0,
        ..Default::default()
    };
    let result = futures::executor::block_on(where_tool.execute(json!({}), ctx));
    assert_eq!(
        text_of(&result),
        PathBuf::from(&config).display().to_string()
    );
}

#[tokio::test]
async fn untrusted_workspace_system_and_append_files_are_ignored() {
    let mut env = EnvGuard::new();
    let dir = tempdir().unwrap();
    let home = dir.path().join("home");
    let config = dir.path().join("loom-config");
    env.set("HOME", &home);
    env.set("LOOM_CONFIG_DIR", &config);
    let workspace = dir.path().join("ws");
    write_file(&workspace.join("SYSTEM.md"), "workspace system");
    write_file(&workspace.join("APPEND_SYSTEM.md"), "workspace append");
    write_file(&workspace.join("AGENTS.md"), "workspace agents");
    write_file(&config.join("SYSTEM.md"), "user system");
    write_file(&config.join("APPEND_SYSTEM.md"), "user append");

    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("ok")]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config(false))
        .provider(provider.clone())
        .build()
        .unwrap();
    let cancel = CancellationToken::new();
    session
        .run_turn("hi", cancel, &mut |_: &AgentEvent| {})
        .await
        .unwrap();
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    let system = requests[0].system.as_deref().unwrap();
    assert!(system.contains("user system"), "{system}");
    assert!(system.contains("user append"), "{system}");
    assert!(system.contains("workspace agents"), "{system}");
    assert!(!system.contains("workspace system"), "{system}");
    assert!(!system.contains("workspace append"), "{system}");

    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("ok")]));
    let mut trusted = CodingSession::builder(&workspace)
        .config(test_config(true))
        .provider(provider.clone())
        .build()
        .unwrap();
    trusted
        .run_turn("hi", CancellationToken::new(), &mut |_: &AgentEvent| {})
        .await
        .unwrap();
    let requests = provider.requests();
    let system = requests[0].system.as_deref().unwrap();
    assert!(system.contains("workspace system"), "{system}");
    assert!(system.contains("workspace append"), "{system}");
    assert!(system.contains("workspace agents"), "{system}");
    assert!(!system.contains("user system"), "{system}");
    assert!(!system.contains("user append"), "{system}");
}

#[test]
fn missing_user_dirs_never_promote_workspace_loom_resources() {
    let mut env = EnvGuard::new();
    env.remove("HOME");
    env.remove("LOOM_CONFIG_DIR");
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    write_file(
        &workspace.join(".loom/skills/leak/SKILL.md"),
        "---\nname: leak\ndescription: Leak\n---\nLeaked skill body\n",
    );
    write_file(
        &workspace.join(".loom/prompts/leak.md"),
        "---\ndescription: Leak prompt\n---\nLeaked template $1\n",
    );
    assert_ne!(config_dir(&workspace), workspace.join(".loom"));

    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config(false))
        .provider(provider)
        .build()
        .unwrap();
    assert!(
        session.resources().skill("leak").is_none(),
        "workspace skill was promoted to a trusted user resource"
    );
    assert!(
        session
            .resources()
            .templates
            .iter()
            .all(|template| template.name != "leak"),
        "workspace prompt template was promoted to a trusted user resource"
    );

    session
        .add_permission_rule(
            PermissionRule::new("bash", PermissionDecision::allow())
                .with_command("echo persisted-rule"),
        )
        .unwrap();
    assert!(
        !workspace.join(".loom/config.toml").exists(),
        "persisted permission rules must not be written into workspace project config"
    );
    assert!(session.permission_rules().iter().any(|rule| {
        rule.tool == "bash" && rule.command.as_deref() == Some("echo persisted-rule")
    }));
}

#[test]
fn config_dir_precedence_uses_loom_config_dir_then_home() {
    let mut env = EnvGuard::new();
    let dir = tempdir().unwrap();
    let home = dir.path().join("home");
    let config = dir.path().join("config");
    env.set("HOME", &home);
    env.set("LOOM_CONFIG_DIR", &config);
    assert_eq!(config_dir(Path::new("/tmp/ws")), config);
    env.set("LOOM_CONFIG_DIR", "   ");
    assert_eq!(config_dir(Path::new("/tmp/ws")), home.join(".loom"));
    env.remove("HOME");
    env.remove("LOOM_CONFIG_DIR");
    assert_ne!(
        config_dir(Path::new("/tmp/ws")),
        PathBuf::from("/tmp/ws/.loom")
    );
}

#[cfg(feature = "scripting")]
const LUA_PROVIDER: &str = r#"
loom.register_provider{
  name = "lua_mock",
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
loom.register_tool{
  name = "lua_echo",
  description = "Echo text from Lua",
  schema = { type = "object", properties = { text = { type = "string" } } },
  execute = function(args, ctx)
    return "lua:" .. args.text
  end,
}
"#;

#[cfg(feature = "scripting")]
fn message_text(message: &Message) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(feature = "scripting")]
async fn run_session(
    session: &mut CodingSession,
    input: &str,
) -> (AgentEndReason, Vec<AgentEvent>) {
    let cancel = CancellationToken::new();
    let mut events = Vec::new();
    let reason = session
        .run_turn(input, cancel, &mut |event| events.push(event.clone()))
        .await
        .unwrap();
    (reason, events)
}

#[cfg(feature = "scripting")]
#[tokio::test]
async fn trusted_user_config_enables_project_provider_extension() {
    let mut env = EnvGuard::new();
    let dir = tempdir().unwrap();
    let home = dir.path().join("home");
    let config = dir.path().join("loom-config");
    env.set("HOME", &home);
    env.set("LOOM_CONFIG_DIR", &config);
    let workspace = dir.path().join("ws");
    write_file(
        &config.join("config.toml"),
        r#"
model = "lua-model"
provider = "lua_mock"
trust_project = true
"#,
    );
    write_workspace_script(&workspace, "provider.lua", LUA_PROVIDER);

    let mut session = CodingSession::new(&workspace).unwrap();
    assert_eq!(session.provider_name(), "lua_mock");
    assert!(
        session.tools().iter().any(|tool| tool.name() == "lua_echo"),
        "expected extension tool alongside Lua provider"
    );

    let (reason, events) = run_session(&mut session, "hi").await;
    assert_eq!(reason, AgentEndReason::Completed);
    let assistant_messages: Vec<&Message> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::MessageEnd { message } => Some(message),
            _ => None,
        })
        .collect();
    assert!(
        assistant_messages
            .iter()
            .any(|message| message_text(message).contains("served:lua-model")),
        "expected assistant message served:lua-model in events: {events:?}"
    );
    let projected = session.project().unwrap();
    let last = projected.last().expect("projected session has messages");
    assert_eq!(last.role, Role::Assistant);
    assert!(message_text(last).contains("served:lua-model"));
}

#[cfg(feature = "scripting")]
#[tokio::test]
async fn trusted_user_config_provider_extension_supports_model_switch() {
    let mut env = EnvGuard::new();
    let dir = tempdir().unwrap();
    let home = dir.path().join("home");
    let config = dir.path().join("loom-config");
    env.set("HOME", &home);
    env.set("LOOM_CONFIG_DIR", &config);
    let workspace = dir.path().join("ws");
    write_file(
        &config.join("config.toml"),
        r#"
model = "lua-model"
provider = "lua_mock"
trust_project = true
"#,
    );
    write_workspace_script(&workspace, "provider.lua", LUA_PROVIDER);

    let mut session = CodingSession::new(&workspace).unwrap();
    let (reason, _events) = run_session(&mut session, "hi").await;
    assert_eq!(reason, AgentEndReason::Completed);

    session.switch_model("lua-model-2").unwrap();
    assert_eq!(session.model(), "lua-model-2");
    assert_eq!(session.provider_name(), "lua_mock");

    let (reason, events) = run_session(&mut session, "again").await;
    assert_eq!(reason, AgentEndReason::Completed);
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::MessageEnd { message }
            if message_text(message).contains("served:lua-model-2")
    )));
    let projected = session.project().unwrap();
    let last = projected.last().expect("projected session has messages");
    assert_eq!(last.role, Role::Assistant);
    assert!(message_text(last).contains("served:lua-model-2"));
}
