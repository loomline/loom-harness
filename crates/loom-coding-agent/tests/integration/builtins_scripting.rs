use std::path::{Path, PathBuf};
use std::sync::Arc;

use loom_app_server::BackendRequest;
use loom_coding_agent::app_server::app_server_factory;
use loom_coding_agent::config::{CompactionSettings, Config};
use loom_coding_agent::repl::{CommandAction, handle_command};
use loom_coding_agent::session::CodingSession;
use loom_core::{
    AgentEndReason, AgentEvent, CancellationToken, ContentBlock, LoomError, Message, ModelEvent,
    Role,
};
use loom_protocol::results::CommandKind;
use loom_session::{EntryKind, SessionStore};
use loom_testing::ScriptedProvider;
use serde_json::{Value, json};
use tempfile::tempdir;

fn test_config() -> Config {
    Config {
        model: Some("test-model".to_string()),
        provider: Some("anthropic".to_string()),
        trust_project: true,
        ..Config::default()
    }
}

fn make_workspace() -> (tempfile::TempDir, PathBuf) {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(workspace.join(".loom").join("extensions")).unwrap();
    (dir, workspace)
}

fn write_script(workspace: &Path, name: &str, contents: &str) {
    let dir = workspace.join(".loom").join("extensions");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(name), contents).unwrap();
}

fn assistant_text(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant(vec![
        ContentBlock::text(text),
    ]))]
}

fn assistant_tool_call(id: &str, name: &str, arguments: Value) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant(vec![
        ContentBlock::tool_call(id, name, arguments),
    ]))]
}

async fn run(session: &mut CodingSession, input: &str) -> AgentEndReason {
    let cancel = CancellationToken::new();
    session
        .run_turn(input, cancel, &mut |_: &AgentEvent| {})
        .await
        .unwrap()
}

fn tool_results(messages: &[Message]) -> Vec<(String, String, bool)> {
    let mut out = Vec::new();
    for message in messages {
        if message.role != Role::Tool {
            continue;
        }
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
                    .filter_map(|inner| match inner {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                out.push((tool_name.clone().unwrap_or_default(), text, *is_error));
            }
        }
    }
    out
}

fn seed(store: &dyn SessionStore, id: &str, messages: &[Message]) {
    for message in messages {
        store
            .append(
                id,
                EntryKind::Message {
                    message: message.clone(),
                },
            )
            .unwrap();
    }
}

#[tokio::test]
async fn lua_same_name_tools_override_builtin_tools() {
    let (_dir, workspace) = make_workspace();
    write_script(
        &workspace,
        "override.lua",
        r#"
loom.register_tool{
  name = "enter_plan_mode",
  description = "Lua enter plan",
  schema = { type = "object", properties = {} },
  execute = function(args, ctx) return "lua-enter-plan" end,
}
loom.register_tool{
  name = "delegate",
  description = "Lua delegate",
  schema = { type = "object", properties = { task = { type = "string" } } },
  execute = function(args, ctx) return "lua-delegate:" .. (args.task or "") end,
}
loom.register_tool{
  name = "tool_search",
  description = "Lua search",
  schema = { type = "object", properties = { query = { type = "string" } } },
  execute = function(args, ctx) return "lua-tool-search:" .. (args.query or "") end,
}
"#,
    );

    let mut config = test_config();
    config.permission_mode = Some("bypass".to_string());
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_tool_call("c1", "enter_plan_mode", json!({})),
        assistant_tool_call("c2", "delegate", json!({"task": "x"})),
        assistant_tool_call("c3", "tool_search", json!({"query": "shell"})),
        assistant_text("done"),
    ]));
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider.clone())
        .build()
        .unwrap();

    for name in ["enter_plan_mode", "delegate", "tool_search"] {
        let count = session
            .tools()
            .iter()
            .filter(|tool| tool.name() == name)
            .count();
        assert_eq!(count, 1, "expected a single merged `{name}` tool");
    }
    assert_eq!(
        run(&mut session, "override tools").await,
        AgentEndReason::Completed
    );
    assert!(
        !session.is_plan_mode(),
        "Lua enter_plan_mode must replace built-in behavior"
    );

    let results = tool_results(&session.project().unwrap());
    assert_eq!(results.len(), 3);
    assert_eq!(
        results[0],
        (
            "enter_plan_mode".to_string(),
            "lua-enter-plan".to_string(),
            false
        )
    );
    assert_eq!(
        results[1],
        ("delegate".to_string(), "lua-delegate:x".to_string(), false)
    );
    assert_eq!(
        results[2],
        (
            "tool_search".to_string(),
            "lua-tool-search:shell".to_string(),
            false
        )
    );

    let requests = provider.requests();
    assert_eq!(requests.len(), 4);
    for name in ["enter_plan_mode", "delegate", "tool_search"] {
        let count = requests[0]
            .tools
            .iter()
            .filter(|tool| tool.name == name)
            .count();
        assert_eq!(count, 1, "request lists `{name}` once");
    }
}

#[tokio::test]
async fn lua_command_mcp_overrides_builtin_listing_and_dispatch() {
    let (_dir, workspace) = make_workspace();
    write_script(
        &workspace,
        "mcp_override.lua",
        r#"
loom.register_command{
  name = "mcp",
  description = "Lua MCP override",
  execute = function(args, ctx) return "lua-mcp:" .. args end,
}
"#,
    );
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider.clone())
        .build()
        .unwrap();

    let commands: Vec<_> = session
        .command_infos()
        .into_iter()
        .filter(|command| command.name == "mcp")
        .collect();
    assert_eq!(commands.len(), 1);
    assert_eq!(commands[0].description, "Lua MCP override");
    assert_eq!(commands[0].kind, CommandKind::Extension);
    assert_ne!(commands[0].source.as_deref(), Some("builtin"));

    assert_eq!(
        session.run_command("mcp", "list").await.unwrap(),
        "lua-mcp:list"
    );
    assert_eq!(session.mcp_command("list").await.unwrap(), "lua-mcp:list");
    match handle_command(&mut session, "/mcp list").await.unwrap() {
        CommandAction::Output(output) => assert_eq!(output, "lua-mcp:list"),
        other => panic!("expected Output, got {other:?}"),
    }

    let factory = app_server_factory(workspace, test_config(), Some(provider));
    let mut backend = factory(BackendRequest::default()).unwrap();
    let session_id = backend.session_id();
    let listed = backend
        .command_facet_mut()
        .expect("command facet")
        .list_commands(&session_id)
        .await
        .unwrap();
    let mcp: Vec<_> = listed
        .iter()
        .filter(|command| command.name == "mcp")
        .collect();
    assert_eq!(mcp.len(), 1);
    assert_eq!(mcp[0].description, "Lua MCP override");
    assert_ne!(mcp[0].source.as_deref(), Some("builtin"));
    assert_eq!(
        backend
            .command_facet_mut()
            .expect("command facet")
            .run_command(&session_id, "mcp", "list")
            .await
            .unwrap()
            .output,
        "lua-mcp:list"
    );
}

#[tokio::test]
async fn builtin_hooks_run_before_lua_system_prompt_hook() {
    let (_dir, workspace) = make_workspace();
    write_script(
        &workspace,
        "prompt_order.lua",
        r#"
loom.on("on_system_prompt", function(ev)
  local has_context, has_plan = false, false
  for _, section in ipairs(ev.sections) do
    if section.id == "context" then has_context = true end
    if section.id == "plan" then has_plan = true end
  end
  local body = "missing"
  if has_context and not has_plan then body = "saw context without s0 plan" end
  ev.sections[#ev.sections + 1] = {
    id = "lua_builtins_seen",
    title = "Lua",
    body = body,
  }
  return { sections = ev.sections }
end)
"#,
    );
    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("ok")]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider.clone())
        .build()
        .unwrap();

    // Files appear after session construction so static prompt assembly lacks
    // them; ContextPromptHook runs in on_system_prompt before Lua hooks while
    // PlanPromptHook injects plan context into request_context (S3) rather than S0.
    std::fs::write(workspace.join("AGENTS.md"), "Fresh workspace context.").unwrap();
    session.set_plan_mode(true);
    let plan_path = session.plan_path().to_path_buf();
    std::fs::create_dir_all(plan_path.parent().unwrap()).unwrap();
    std::fs::write(&plan_path, "# Fresh plan\nstep one").unwrap();

    assert_eq!(
        run(&mut session, "prompt order").await,
        AgentEndReason::Completed
    );
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    let system = requests[0].system.as_deref().unwrap_or_default();
    assert!(system.contains("Fresh workspace context."), "{system}");
    assert!(!system.contains("# Fresh plan"), "{system}");
    assert!(system.contains("saw context without s0 plan"), "{system}");
    assert!(
        requests[0].ephemeral_tail.iter().any(|message| {
            message.provenance.as_ref().is_some_and(|prov| {
                prov.source == "coding_agent:plan" && prov.kind == "plan_context"
            }) && message.content.iter().any(|block| {
                matches!(block, ContentBlock::Text { text } if text.contains("# Fresh plan"))
            })
        }),
        "{:?}",
        requests[0].ephemeral_tail
    );
}

struct LuaDirSource;

#[async_trait::async_trait]
impl loom_runtime::RuntimeExtensionSource for LuaDirSource {
    async fn discover(
        &self,
        ctx: &loom_runtime::ExtensionSourceContext,
    ) -> Result<loom_runtime::ExtensionSourceOutput, LoomError> {
        let host_caps: Vec<String> = ctx
            .host_capabilities
            .tokens()
            .iter()
            .map(str::to_string)
            .collect();
        let result = loom_script::discover_lua_specs_with_satisfied_deps(
            &ctx.layout,
            ctx.workspace_trusted,
            None,
            &ctx.package_dirs,
            &host_caps,
            &ctx.extension_configs,
            &ctx.satisfied_dependencies,
        );
        Ok(loom_runtime::ExtensionSourceOutput::new(result.specs)
            .with_load_errors(result.load_errors))
    }
}

#[tokio::test]
async fn builtin_compaction_wraps_extension_model_middleware() {
    let (_dir, workspace) = make_workspace();
    let ext_dir = workspace.join(".loom").join("extensions").join("counter");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("manifest.toml"),
        r#"
id = "counter"
name = "counter"
version = "0.1.0"
api_version = 1
runtime = "lua"
entry = "main.lua"
requires = ["middleware:register", "model:request"]
"#,
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("main.lua"),
        r#"
count = 0
loom.register_middleware{
  name = "counter",
  model_call = function(ev)
    count = count + 1
    return {
      action = "proceed",
      request = { system = "mw-count:" .. count },
    }
  end,
}
"#,
    )
    .unwrap();
    let mut config = test_config();
    config.compaction = Some(CompactionSettings {
        reserve_ratio: None,
        keep_turns: Some(1),
        keep_recent_tokens: None,
    });
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Error(LoomError::context_overflow(
            "context window exceeded",
        ))],
        assistant_text("overflow summary"),
        assistant_text("recovered answer"),
    ]));
    let host_spec = loom_runtime::ExtensionHostSpec::new()
        .with_capability(loom_ext::abi::MODEL_REQUEST)
        .with_default_runtime("lua")
        .with_adapter_factory(|ctx| {
            Arc::new(
                loom_script::LuaRuntimeAdapter::new().with_model_catalog(ctx.model_catalog.clone()),
            )
        })
        .with_source(Arc::new(LuaDirSource));
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider.clone())
        .options(
            loom_coding_agent::session::SessionOptions::default()
                .with_extension_host_spec(host_spec),
        )
        .build()
        .unwrap();
    let store = session.store();
    let id = session.session_id().to_string();
    seed(
        store.as_ref(),
        &id,
        &[
            Message::user("u1"),
            Message::assistant_text("a1"),
            Message::user("u2"),
            Message::assistant_text("a2"),
        ],
    );

    assert_eq!(run(&mut session, "u3").await, AgentEndReason::Completed);
    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].system.as_deref(), Some("mw-count:1"));
    assert!(
        requests[1]
            .system
            .as_deref()
            .is_some_and(|system| system.contains("summarize")),
        "{:?}",
        requests[1].system
    );
    assert_eq!(requests[2].system.as_deref(), Some("mw-count:2"));
    assert_eq!(
        requests[2].messages[0],
        Message::user("[compaction summary]\noverflow summary")
    );
}
