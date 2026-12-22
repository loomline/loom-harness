mod subagent_support;

use std::path::Path;
use std::sync::Arc;

use loom_coding_agent::config::Config;
use loom_coding_agent::session::CodingSession;
use loom_core::{AgentEndReason, ContentBlock, ModelProvider, Role};
use serde_json::json;

use subagent_support::{
    RoutingProvider, add_child_model_definition, child_session_id, run, test_config, tool_names,
    tool_result_text, worker_definition, workspace,
};

const SCOPE_SCRIPT: &str = r#"
local seen_hook = {}
local seen_mw = {}

loom.register_tool{
  name = "scope_all",
  description = "Report the callback execution scope",
  schema = { type = "object", properties = {} },
  execute = function(args, ctx)
    return table.concat({
      tostring(ctx.session_id),
      tostring(ctx.agent_id),
      tostring(ctx.parent_session_id),
      tostring(ctx.agent_kind),
      tostring(ctx.model),
      tostring(ctx.host.plan_mode),
      tostring(ctx.trigger),
      tostring(ctx.background_work.active) .. ":" .. tostring(ctx.background_work.queued),
      tostring(ctx.scope and ctx.scope.agent_id),
    }, "|")
  end,
}

loom.register_tool{
  name = "scope_main",
  description = "Main-scope only tool",
  scope = "main",
  schema = { type = "object", properties = {} },
  execute = function(args, ctx)
    return table.concat({
      tostring(ctx.session_id),
      tostring(ctx.agent_id),
      tostring(ctx.parent_session_id),
      tostring(ctx.agent_kind),
      tostring(ctx.model),
      tostring(ctx.host.plan_mode),
      tostring(ctx.trigger),
      tostring(ctx.background_work.active) .. ":" .. tostring(ctx.background_work.queued),
    }, "|")
  end,
}

loom.register_tool{
  name = "scope_seen",
  description = "Return hook and middleware scopes",
  schema = { type = "object", properties = {} },
  execute = function()
    return table.concat({
      tostring(seen_hook.main),
      tostring(seen_hook.child),
      tostring(seen_mw.main),
      tostring(seen_mw.child),
    }, "|")
  end,
}

loom.on("before_tool_call", function(ev, ctx)
  if ctx.agent_kind == "subagent" then
    seen_hook.child = tostring(ctx.agent_id) .. ":" .. tostring(ctx.parent_session_id) .. ":" .. tostring(ctx.session_id)
  else
    seen_hook.main = tostring(ctx.agent_id) .. ":" .. tostring(ctx.session_id)
  end
end)

loom.register_middleware{
  name = "scope_mw",
  tool_call = function(ev, ctx)
    if ctx.agent_kind == "subagent" then
      seen_mw.child = tostring(ctx.agent_id)
    else
      seen_mw.main = tostring(ctx.agent_id)
    end
  end,
}
"#;

fn write_script(workspace: &Path, name: &str, contents: &str) {
    let dir = workspace.join(".loom").join("extensions");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(name), contents).unwrap();
}

fn scope_config() -> Config {
    let mut config = test_config();
    config.trust_project = true;
    add_child_model_definition(
        &mut config,
        "worker",
        "child-model",
        worker_definition("child-model"),
    );
    config
}

fn tool_results(session: &CodingSession) -> Vec<(String, bool, String)> {
    let mut results = Vec::new();
    for message in session.project().unwrap() {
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
                results.push((tool_name.clone().unwrap_or_default(), *is_error, text));
            }
        }
    }
    results
}

#[tokio::test]
async fn scoped_tools_hooks_and_middlewares_receive_main_and_child_scopes() {
    let (_dir, ws) = workspace();
    write_script(&ws, "scope.lua", SCOPE_SCRIPT);
    let provider = Arc::new(RoutingProvider::new());
    provider.push_calls(
        "test-model",
        vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "child task", "subagent": "worker"}),
        )],
    );
    provider.push_calls("test-model", vec![("call_main", "scope_main", json!({}))]);
    provider.push_calls("test-model", vec![("call_seen", "scope_seen", json!({}))]);
    provider.push_text("test-model", "parent done");
    provider.push_calls(
        "child-model",
        vec![
            ("call_all", "scope_all", json!({})),
            ("call_hidden", "scope_main", json!({})),
        ],
    );
    provider.push_text("child-model", "child done");

    let mut session = CodingSession::new_with_provider(
        &ws,
        scope_config(),
        provider.clone() as Arc<dyn ModelProvider>,
    )
    .unwrap();
    assert!(session.take_extension_errors().is_empty());
    let parent_id = session.session_id().to_string();
    assert_eq!(
        run(&mut session, "delegate with scope").await,
        AgentEndReason::Completed
    );
    assert!(session.take_extension_errors().is_empty());

    let parent_requests = provider.requests_for("test-model");
    assert!(!parent_requests.is_empty());
    let parent_tools = tool_names(&parent_requests[0]);
    assert!(parent_tools.contains(&"scope_all"));
    assert!(parent_tools.contains(&"scope_main"));
    assert!(parent_tools.contains(&"delegate"));

    let child_requests = provider.requests_for("child-model");
    assert_eq!(child_requests.len(), 2);
    let child_tools = tool_names(&child_requests[0]);
    assert!(
        child_tools.contains(&"scope_all"),
        "child should keep all-scope extension tools: {child_tools:?}"
    );
    assert!(
        !child_tools.contains(&"scope_main"),
        "Main-scope tools must be hidden from children: {child_tools:?}"
    );

    let parent_results = tool_results(&session);
    let scope_main = parent_results
        .iter()
        .find(|(name, _, _)| name == "scope_main")
        .expect("parent scope_main result");
    assert!(!scope_main.1, "{}", scope_main.2);
    assert_eq!(
        scope_main.2,
        format!("{parent_id}|{parent_id}|nil|root|test-model|false|user|0:0")
    );

    let scope_seen = parent_results
        .iter()
        .find(|(name, _, _)| name == "scope_seen")
        .expect("parent scope_seen result");
    assert!(!scope_seen.1, "{}", scope_seen.2);
    let seen_fields: Vec<&str> = scope_seen.2.split('|').collect();
    assert_eq!(seen_fields.len(), 4, "{}", scope_seen.2);
    let delegate_text = tool_result_text(&session, "delegate");
    let child_id = child_session_id(&delegate_text);
    assert_ne!(child_id, parent_id);
    assert_eq!(seen_fields[0], format!("{parent_id}:{parent_id}"));
    assert_eq!(
        seen_fields[1],
        format!("{child_id}:{parent_id}:{parent_id}")
    );
    assert_eq!(seen_fields[2], parent_id);
    assert_eq!(seen_fields[3], child_id);

    let child = session.store().load(&child_id).unwrap();
    let mut child_results = Vec::new();
    for message in child.project().unwrap() {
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
                child_results.push((tool_name.clone().unwrap_or_default(), *is_error, text));
            }
        }
    }
    let child_all = child_results
        .iter()
        .find(|(name, _, _)| name == "scope_all")
        .expect("child scope_all result");
    assert!(!child_all.1, "{}", child_all.2);
    let fields: Vec<&str> = child_all.2.split('|').collect();
    assert_eq!(fields.len(), 9, "{}", child_all.2);
    assert_eq!(fields[0], child_id);
    assert_eq!(fields[1], child_id);
    assert_eq!(fields[2], parent_id);
    assert_eq!(fields[3], "subagent");
    assert_eq!(fields[4], "child-model");
    assert_eq!(fields[5], "false");
    assert_eq!(fields[6], "subagent");
    assert_eq!(fields[7], "0:0");
    assert_eq!(fields[8], child_id);

    let child_hidden = child_results
        .iter()
        .find(|(name, _, _)| name == "scope_main")
        .expect("child scope_main call");
    assert!(
        child_hidden.1,
        "Main-scope tool must fail in a child: {:?}",
        child_hidden
    );
    let _ = child_hidden.2.as_str();
}
