use loom_layout::WorkspaceLayout;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::StreamExt;
use loom_core::{
    CancellationToken, ContentBlock, Hook, HookDecision, Message, ModelEvent, ModelParams,
    ModelRequest,
};
use loom_script::{ExtensionHost, ExtensionOptions, ExtensionSet};
use tempfile::TempDir;

fn write_script(workspace: &Path, name: &str, source: &str) -> PathBuf {
    let dir = workspace.join(".loom").join("extensions");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, source).unwrap();
    path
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

fn request(model: &str, system: Option<&str>) -> ModelRequest {
    ModelRequest {
        model: model.to_string(),
        system: system.map(str::to_string),
        messages: vec![Message::user("there")],
        tools: vec![],
        params: ModelParams::default(),
        cancel: CancellationToken::new(),
    }
}

#[tokio::test]
async fn provider_receives_system_prompt_field() {
    let (_dir, host) = host_with_script(
        r#"
loom.register_provider{
  name = "sys-echo",
  stream = function(request)
    local text = "nil"
    if request.system ~= nil then text = request.system end
    return {
      {
        type = "message",
        role = "assistant",
        content = { { type = "text", text = text } },
      },
    }
  end,
}
"#,
    );
    let set = host.current();
    let provider = set.providers()[0].1.clone();

    let events: Vec<ModelEvent> = provider
        .stream(request("model-x", Some("be nice")))
        .collect()
        .await;
    match &events[0] {
        ModelEvent::Message(message) => {
            assert_eq!(message.content, vec![ContentBlock::text("be nice")]);
        }
        other => panic!("expected message event, got {other:?}"),
    }

    let events: Vec<ModelEvent> = provider.stream(request("model-x", None)).collect().await;
    match &events[0] {
        ModelEvent::Message(message) => {
            assert_eq!(message.content, vec![ContentBlock::text("nil")]);
        }
        other => panic!("expected message event, got {other:?}"),
    }
    assert!(set.take_runtime_errors().is_empty());
}

#[tokio::test]
async fn before_model_call_exposes_rewrites_and_preserves_omitted_system() {
    let (_dir, host) = host_with_script(
        r#"
loom.on("before_model_call", function(ev)
  if ev.model == "rewrite" then
    return { system = "rewritten:" .. ev.system }
  end
  if ev.model == "clear" then
    return { model = "cleared" }
  end
  if ev.model == "inspect" then
    return { model = "seen:" .. tostring(ev.system) }
  end
end)
"#,
    );
    let set = host.current();
    let hook = hook_of(&set);

    let mut rewrite = request("rewrite", Some("orig"));
    assert_eq!(
        hook.before_provider_request(&mut rewrite).await.unwrap(),
        HookDecision::Continue
    );
    assert_eq!(rewrite.system, Some("rewritten:orig".to_string()));

    // Omitting `system` (Lua nil) in the returned table keeps the prompt.
    let mut clear = request("clear", Some("drop me"));
    assert_eq!(
        hook.before_provider_request(&mut clear).await.unwrap(),
        HookDecision::Continue
    );
    assert_eq!(clear.model, "cleared");
    assert_eq!(clear.system, Some("drop me".to_string()));

    // A missing system prompt is exposed to Lua as nil.
    let mut inspect = request("inspect", None);
    assert_eq!(
        hook.before_provider_request(&mut inspect).await.unwrap(),
        HookDecision::Continue
    );
    assert_eq!(inspect.model, "seen:nil");
    assert_eq!(inspect.system, None);

    assert!(set.take_runtime_errors().is_empty());
}
