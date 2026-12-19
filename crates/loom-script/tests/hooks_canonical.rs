use loom_layout::WorkspaceLayout;
use std::path::Path;
use std::sync::Arc;

use loom_core::{
    CancellationToken, ContentBlock, ContextTransform, Hook, HookDecision, Message, ModelParams,
    ModelRequest, PromptSection, SystemPrompt, ToolContext, ToolDefinition, ToolResult,
};
use loom_script::{ExtensionHost, ExtensionOptions, ExtensionSet};
use serde_json::json;
use tempfile::TempDir;

fn write_script(workspace: &Path, name: &str, source: &str) {
    let dir = workspace.join(".loom").join("extensions");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(name), source).unwrap();
}

fn host_with_script(source: &str) -> (TempDir, ExtensionHost) {
    let dir = tempfile::tempdir().unwrap();
    write_script(dir.path(), "ext.lua", source);
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default().with_workspace_trusted(true),
    );
    (dir, host)
}

fn hook_of(set: &ExtensionSet) -> Arc<dyn Hook> {
    let hooks = set.hooks();
    assert_eq!(hooks.len(), 1);
    hooks[0].clone()
}

fn request(model: &str, system: Option<&str>, text: &str) -> ModelRequest {
    ModelRequest {
        model: model.to_string(),
        system: system.map(str::to_string),
        messages: vec![Message::user(text)],
        tools: vec![ToolDefinition {
            name: "t1".to_string(),
            description: "desc".to_string(),
            parameters: json!({"type": "object", "properties": {}}),
        }],
        params: ModelParams {
            max_tokens: Some(10),
            ..ModelParams::default()
        },
        cancel: CancellationToken::new(),
    }
}

fn text_of(result: &ToolResult) -> String {
    match result.content.first() {
        Some(ContentBlock::Text { text }) => text.clone(),
        other => panic!("expected a text content block, got {other:?}"),
    }
}

async fn tool_text(set: &ExtensionSet, name: &str) -> String {
    let tool = set
        .tools()
        .into_iter()
        .find(|tool| tool.name() == name)
        .unwrap_or_else(|| panic!("tool `{name}` is not registered"));
    let result = tool
        .execute(
            json!({}),
            ToolContext {
                call_id: "inspect".to_string(),
                tool_name: name.to_string(),
                cancel: CancellationToken::new(),
                updates: None,
                nested_depth: 0,
            },
        )
        .await;
    assert!(!result.is_error, "{}", text_of(&result));
    text_of(&result)
}

#[tokio::test]
async fn context_event_exposes_full_context_and_accepts_message_array() {
    let (_dir, host) = host_with_script(
        r#"
observed = ""
loom.register_tool{
  name = "observed",
  execute = function() return observed end,
}
loom.on("context", function(ev)
  observed = table.concat({
    ev.type,
    ev.messages[1].content[1].text,
    ev.system_prompt.prompt,
    ev.system_prompt.sections[1].id,
    ev.tools[1].name,
    tostring(ev.params.temperature),
  }, "|")
  return {
    { role = "user", content = { { type = "text", text = "kind:" .. ev.type } } },
  }
end)
"#,
    );
    let set = host.current();
    let hook = hook_of(&set);
    let prompt = SystemPrompt {
        sections: vec![PromptSection::new("sys", "System", "Body")],
    };
    let tools = vec![ToolDefinition {
        name: "tool_x".to_string(),
        description: "Tool X".to_string(),
        parameters: json!({"type": "object", "properties": {}}),
    }];
    let params = ModelParams {
        temperature: Some(0.5),
        ..ModelParams::default()
    };
    let mut messages = vec![Message::user("orig")];
    let mut context = ContextTransform {
        messages: &mut messages,
        system_prompt: &prompt,
        tools: &tools,
        params: &params,
    };
    hook.transform_context(&mut context).await.unwrap();
    assert_eq!(messages, vec![Message::user("kind:context")]);
    assert!(set.take_runtime_errors().is_empty());
    assert_eq!(
        tool_text(&set, "observed").await,
        "context|orig|# System\nBody|sys|tool_x|0.5"
    );
}

#[tokio::test]
async fn convert_to_llm_rewrites_request_messages_and_fails_closed() {
    let (_dir, host) = host_with_script(
        r#"
loom.on("convert_to_llm", function(ev)
  local text = ev.messages[1].content[1].text
  if text == "poison" then
    return { { role = "user", content = { { type = "text", text = "safe" } } } }
  end
  if text == "boom" then error("convert boom") end
end)
"#,
    );
    let set = host.current();
    let hook = hook_of(&set);

    let mut messages = vec![Message::user("poison")];
    hook.convert_to_llm(&mut messages).await.unwrap();
    assert_eq!(messages, vec![Message::user("safe")]);

    let mut messages = vec![Message::user("keep")];
    hook.convert_to_llm(&mut messages).await.unwrap();
    assert_eq!(messages, vec![Message::user("keep")]);

    let mut messages = vec![Message::user("boom")];
    let error = hook.convert_to_llm(&mut messages).await.unwrap_err();
    assert!(
        error
            .message
            .contains("extension hook `convert_to_llm` failed:")
            && error.message.contains("convert boom"),
        "{error:?}"
    );
    assert_eq!(messages, vec![Message::user("boom")]);
    let errors = set.take_runtime_errors();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0].source, "hook:convert_to_llm");
}

#[tokio::test]
async fn before_provider_request_alias_exposes_complete_request() {
    let (_dir, host) = host_with_script(
        r#"
seen = ""
loom.register_tool{
  name = "seen",
  execute = function() return seen end,
}
loom.on("before_provider_request", function(ev)
  seen = table.concat({
    ev.type,
    ev.model,
    tostring(ev.system),
    ev.messages[1].content[1].text,
    ev.tools[1].name,
    tostring(ev.params.max_tokens),
    ev.tools[1].description,
  }, "|")
  if ev.model == "rewrite" then
    return {
      decision = "modify",
      model = "new-model",
      system = "new-system",
      params = { max_tokens = 222 },
      messages = { { role = "user", content = { { type = "text", text = "replaced" } } } },
    }
  end
  if ev.model == "deny" then return { deny = "blocked" } end
  if ev.model == "boom" then error("provider boom") end
end)
"#,
    );
    let set = host.current();
    let hook = hook_of(&set);

    let mut rewrite = request("rewrite", Some("orig"), "hello");
    assert_eq!(
        hook.before_provider_request(&mut rewrite).await.unwrap(),
        HookDecision::Continue
    );
    assert_eq!(rewrite.model, "new-model");
    assert_eq!(rewrite.system, Some("new-system".to_string()));
    assert_eq!(rewrite.messages, vec![Message::user("replaced")]);
    assert_eq!(rewrite.params.max_tokens, Some(222));
    assert_eq!(rewrite.tools[0].name, "t1");
    assert_eq!(
        tool_text(&set, "seen").await,
        "before_provider_request|rewrite|orig|hello|t1|10|desc"
    );

    let mut denied = request("deny", Some("orig"), "hello");
    assert_eq!(
        hook.before_provider_request(&mut denied).await.unwrap(),
        HookDecision::Deny("blocked".to_string())
    );
    assert_eq!(denied.model, "deny");

    let mut boom = request("boom", Some("orig"), "hello");
    let error = hook.before_provider_request(&mut boom).await.unwrap_err();
    assert!(
        error
            .message
            .contains("extension hook `before_provider_request` failed:")
            && error.message.contains("provider boom"),
        "{error:?}"
    );
    assert_eq!(boom.model, "boom");
    let errors = set.take_runtime_errors();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0].source, "hook:before_provider_request");
}

#[tokio::test]
async fn after_provider_response_alias_replaces_message_and_fails_closed() {
    let (_dir, host) = host_with_script(
        r#"
loom.on("after_provider_response", function(ev)
  local text = ev.message.content[1].text
  if text == "replace" then
    return { role = "assistant", content = { { type = "text", text = "replaced:" .. ev.type } } }
  end
  if text == "boom" then error("response boom") end
end)
"#,
    );
    let set = host.current();
    let hook = hook_of(&set);

    let mut message = Message::assistant_text("replace");
    hook.after_provider_response(&mut message).await.unwrap();
    assert_eq!(
        message,
        Message::assistant_text("replaced:after_provider_response")
    );

    let mut pass = Message::assistant_text("pass");
    hook.after_provider_response(&mut pass).await.unwrap();
    assert_eq!(pass, Message::assistant_text("pass"));

    let mut boom = Message::assistant_text("boom");
    let error = hook.after_provider_response(&mut boom).await.unwrap_err();
    assert!(
        error
            .message
            .contains("extension hook `after_provider_response` failed:")
            && error.message.contains("response boom"),
        "{error:?}"
    );
    assert_eq!(boom, Message::assistant_text("boom"));
    let errors = set.take_runtime_errors();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0].source, "hook:after_provider_response");
}
