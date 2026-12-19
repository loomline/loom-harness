use loom_layout::WorkspaceLayout;
use loom_testing::ScriptedProvider;
use std::path::Path;
use std::sync::Arc;

use futures::StreamExt;
use loom_core::{
    Agent, AgentEvent, AgentInput, CancellationToken, ContentBlock, ErrorKind, Hook, HookRegistry,
    MediaKind, MediaSource, Message, ModelEvent, ModelProvider, Role, ToolContext, ToolResult,
};
use loom_script::{ExtensionHost, ExtensionOptions, ExtensionSet};
use serde_json::{Value, json};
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

fn hook_registry(set: &ExtensionSet) -> HookRegistry {
    let mut registry = HookRegistry::new();
    for hook in set.hooks() {
        registry.add(hook);
    }
    registry
}

fn tool_ctx(tool_name: &str) -> ToolContext {
    ToolContext {
        call_id: "call-1".to_string(),
        tool_name: tool_name.to_string(),
        cancel: CancellationToken::new(),
        updates: None,
        nested_depth: 0,
    }
}

#[tokio::test]
async fn agent_loop_receives_transformed_input() {
    let (_dir, host) = host_with_script(
        r#"
loom.on("transform_input", function(ev) return "EXT:" .. ev.input end)
"#,
    );
    let set = host.current();
    let scripted = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("ok"),
    )]]));
    let provider: Arc<dyn ModelProvider> = scripted.clone();
    let agent = Agent::builder(provider, "m")
        .hooks(hook_registry(&set))
        .build();
    let _events: Vec<AgentEvent> = agent
        .run(vec![], "hello", CancellationToken::new())
        .collect()
        .await;
    let requests = scripted.requests();
    assert_eq!(requests.len(), 1);
    let last = requests[0].messages.last().unwrap();
    assert_eq!(last.role, Role::User);
    assert_eq!(last.content, vec![ContentBlock::text("EXT:hello")]);
}

#[tokio::test]
async fn transform_input_passes_content_blocks_for_media() {
    let (_dir, host) = host_with_script(
        r#"
loom.on("transform_input", function(ev)
  if ev.input ~= nil then error("block input must not expose ev.input") end
  local second = ev.content[2]
  if second.type ~= "media" or second.kind ~= "image" then error("missing media block") end
  if ev.content[1].text == "modify" then
    return {
      decision = "modify",
      content = {
        { type = "text", text = "rewritten" },
        { type = "media", kind = "image", media_type = "image/png", source = { type = "base64", data = "QUJD" } },
      },
    }
  end
  if ev.content[1].text == "bare" then
    return { { type = "text", text = "bare-array" } }
  end
  if ev.content[1].text == "string" then return "collapsed" end
  if ev.content[1].text == "continue" then return { decision = "continue" } end
  if ev.content[1].text == "bad" then return { decision = "modify", input = "nope" } end
end)
"#,
    );
    let set = host.current();
    let hook = hook_of(&set);
    let with_image = |text: &str| {
        AgentInput::new(vec![
            ContentBlock::text(text),
            ContentBlock::image("image/png", "QUJD"),
        ])
    };

    let mut input = with_image("modify");
    hook.transform_input(&mut input).await.unwrap();
    assert_eq!(
        input.content,
        vec![
            ContentBlock::text("rewritten"),
            ContentBlock::image("image/png", "QUJD"),
        ]
    );

    let mut input = with_image("bare");
    hook.transform_input(&mut input).await.unwrap();
    assert_eq!(input.content, vec![ContentBlock::text("bare-array")]);

    let mut input = with_image("string");
    hook.transform_input(&mut input).await.unwrap();
    assert_eq!(input, AgentInput::text("collapsed"));

    let mut input = with_image("continue");
    hook.transform_input(&mut input).await.unwrap();
    assert_eq!(input, with_image("continue"));
    // The script's own assertions only pass when media arrives as blocks.
    assert!(set.take_runtime_errors().is_empty());

    let mut input = with_image("bad");
    hook.transform_input(&mut input).await.unwrap_err();
    assert_eq!(input, with_image("bad"));
    let errors = set.take_runtime_errors();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].source, "hook:transform_input");
    assert!(errors[0].message.contains("`content`"));
}

#[tokio::test]
async fn transform_input_accepts_content_block_array_for_text_input() {
    let (_dir, host) = host_with_script(
        r#"
loom.on("transform_input", function(ev)
  if ev.input == "hello" then
    return {
      { type = "text", text = "a" },
      { type = "text", text = "b" },
    }
  end
  if ev.input == "single" then return { type = "text", text = "solo" } end
  if ev.input == "bad" then return { bogus = "x" } end
end)
"#,
    );
    let set = host.current();
    let hook = hook_of(&set);

    let mut input = AgentInput::text("hello");
    hook.transform_input(&mut input).await.unwrap();
    assert_eq!(
        input.content,
        vec![ContentBlock::text("a"), ContentBlock::text("b")]
    );
    let mut input = AgentInput::text("single");
    hook.transform_input(&mut input).await.unwrap();
    assert_eq!(input.content, vec![ContentBlock::text("solo")]);
    assert!(set.take_runtime_errors().is_empty());

    let mut input = AgentInput::text("bad");
    hook.transform_input(&mut input).await.unwrap_err();
    assert_eq!(input, AgentInput::text("bad"));
    assert_eq!(set.take_runtime_errors().len(), 1);
}

#[tokio::test]
async fn transform_input_accepts_legacy_input_wrapper_for_text_and_blocks() {
    let (_dir, host) = host_with_script(
        r#"
loom.on("transform_input", function(ev)
  if ev.input ~= nil then
    if ev.input == "wrap" then return { input = "wrapped:" .. ev.input } end
    return nil
  end
  local first = ev.content[1]
  if first.text == "block_wrap" then return { input = "block-wrapped" } end
  if first.text == "block_blocks" then
    return { input = { { type = "text", text = "from-blocks" } } }
  end
end)
"#,
    );
    let set = host.current();
    let hook = hook_of(&set);
    let with_image = |text: &str| {
        AgentInput::new(vec![
            ContentBlock::text(text),
            ContentBlock::image("image/png", "QUJD"),
        ])
    };

    let mut input = AgentInput::text("wrap");
    hook.transform_input(&mut input).await.unwrap();
    assert_eq!(input, AgentInput::text("wrapped:wrap"));

    let mut input = with_image("block_wrap");
    hook.transform_input(&mut input).await.unwrap();
    assert_eq!(input, AgentInput::text("block-wrapped"));

    let mut input = with_image("block_blocks");
    hook.transform_input(&mut input).await.unwrap();
    assert_eq!(input, AgentInput::text("from-blocks"));
    assert!(set.take_runtime_errors().is_empty());
}

#[tokio::test]
async fn tool_result_blocks_preserve_media() {
    let (_dir, host) = host_with_script(
        r#"
loom.register_tool{
  name = "blocks",
  description = "Returns content blocks",
  execute = function(args, ctx)
    if args.kind == "error" then
      return {
        content = {
          { type = "text", text = "boom text" },
          { type = "image", media_type = "image/png", data = "QUJD" },
        },
        is_error = true,
      }
    end
    if args.kind == "media" then
      return {
        content = {
          { type = "media", kind = "audio", media_type = "audio/wav", source = { type = "base64", data = "UklGRg==" } },
        },
        is_error = false,
      }
    end
    if args.kind == "object_content" then
      return { content = { a = 1 } }
    end
    return {
      content = {
        { type = "text", text = "see image" },
        { type = "image", media_type = "image/png", data = "QUJD" },
      },
    }
  end,
}
"#,
    );
    let set = host.current();
    let tool = set.tools()[0].clone();

    let result: ToolResult = tool
        .execute(json!({"kind": "legacy"}), tool_ctx("blocks"))
        .await;
    assert!(!result.is_error);
    assert_eq!(
        result.content,
        vec![
            ContentBlock::text("see image"),
            ContentBlock::image("image/png", "QUJD"),
        ]
    );
    assert!(
        matches!(
            &result.content[1],
            ContentBlock::Media {
                kind: MediaKind::Image,
                media_type,
                source: MediaSource::Base64 { data },
                name: None,
            } if media_type == "image/png" && data == "QUJD"
        ),
        "legacy image block must normalize to Media"
    );
    assert!(result.error.is_none());

    let result = tool
        .execute(json!({"kind": "error"}), tool_ctx("blocks"))
        .await;
    assert!(result.is_error);
    assert_eq!(result.content.len(), 2);
    let error = result.error.as_ref().expect("error detail is preserved");
    assert_eq!(error.kind, ErrorKind::ToolError);
    assert_eq!(error.message, "boom text");

    let result = tool
        .execute(json!({"kind": "media"}), tool_ctx("blocks"))
        .await;
    assert!(!result.is_error);
    assert_eq!(
        result.content,
        vec![ContentBlock::media(
            MediaKind::Audio,
            "audio/wav",
            MediaSource::Base64 {
                data: "UklGRg==".to_string()
            },
        )]
    );

    // A non-block table content still degrades to the JSON-text rendering.
    let result = tool
        .execute(json!({"kind": "object_content"}), tool_ctx("blocks"))
        .await;
    let parsed: Value = serde_json::from_str(match result.content.first() {
        Some(ContentBlock::Text { text }) => text,
        other => panic!("expected text, got {other:?}"),
    })
    .unwrap();
    assert_eq!(parsed, json!({"a": 1}));
    assert!(set.take_runtime_errors().is_empty());
}
