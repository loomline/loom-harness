use loom_layout::WorkspaceLayout;
use std::path::Path;
use std::time::Duration;

use futures::StreamExt;
use loom_core::{
    CancellationToken, ContentBlock, ModelRequest, ToolCallContext, ToolContext, ToolResult,
};
use loom_script::{ExtensionHost, ExtensionOptions};
use serde_json::json;

fn write_script(workspace: &Path, name: &str, source: &str) {
    let dir = workspace.join(".loom").join("extensions");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(name), source).unwrap();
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

fn text_of(result: &ToolResult) -> String {
    match result.content.first() {
        Some(ContentBlock::Text { text }) => text.clone(),
        other => panic!("expected text block, got {other:?}"),
    }
}

#[tokio::test]
async fn callback_timeouts_fail_closed_and_leave_the_actor_usable() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "timeout.lua",
        r#"
loom.register_tool{
  name = "spin",
  execute = function() while true do end end,
}
loom.register_tool{
  name = "ok",
  execute = function() return "alive" end,
}
loom.on("before_tool_call", function(ev)
  if ev.tool_name == "spin_hook" then while true do end end
end)
loom.register_provider{
  name = "spin_provider",
  stream = function(request, emit)
    while true do end
  end,
}
"#,
    );
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default()
            .with_callback_timeout(Duration::from_millis(50))
            .with_workspace_trusted(true),
    );
    let set = host.current();
    let tools = set.tools();
    let spin = tools
        .iter()
        .find(|tool| tool.name() == "spin")
        .unwrap()
        .clone();
    let ok = tools
        .iter()
        .find(|tool| tool.name() == "ok")
        .unwrap()
        .clone();

    let result = tokio::time::timeout(
        Duration::from_secs(5),
        spin.execute(json!({}), tool_ctx("spin")),
    )
    .await
    .expect("spin tool did not time out");
    assert!(result.is_error);
    assert!(
        text_of(&result).contains("timed out"),
        "{}",
        text_of(&result)
    );

    let result = tokio::time::timeout(
        Duration::from_secs(5),
        ok.execute(json!({}), tool_ctx("ok")),
    )
    .await
    .expect("actor was not usable after timeout");
    assert!(!result.is_error);
    assert_eq!(text_of(&result), "alive");

    let hooks = set.hooks();
    let hook = hooks
        .iter()
        .find(|_| true)
        .expect("event/hook adapter")
        .clone();
    let mut call = ToolCallContext {
        call_id: "hook-1".to_string(),
        tool_name: "spin_hook".to_string(),
        arguments: json!({}),
        cancel: CancellationToken::new(),
    };
    let error = tokio::time::timeout(Duration::from_secs(5), hook.before_tool_call(&mut call))
        .await
        .expect("hook callback did not time out")
        .unwrap_err();
    assert!(
        error
            .message
            .contains("extension hook `before_tool_call` failed:")
            && error.message.contains("timed out"),
        "{error:?}"
    );
    assert_eq!(error.phase, Some(loom_core::ErrorPhase::Hook));

    let provider = set
        .providers()
        .into_iter()
        .find(|(name, _)| name == "spin_provider")
        .map(|(_, provider)| provider)
        .expect("spin_provider");
    let request = ModelRequest {
        model: "m".to_string(),
        system: None,
        messages: vec![loom_core::Message::user("hi")],
        tools: vec![],
        params: loom_core::ModelParams::default(),
        cancel: CancellationToken::new(),
    };
    let events: Vec<loom_core::ModelEvent> =
        tokio::time::timeout(Duration::from_secs(5), provider.stream(request).collect())
            .await
            .expect("provider stream did not time out");
    assert_eq!(events.len(), 1);
    match &events[0] {
        loom_core::ModelEvent::Error(error) => {
            assert!(error.message.contains("timed out"), "{error:?}");
        }
        other => panic!("expected provider error event, got {other:?}"),
    }

    let errors = set.take_runtime_errors();
    assert!(
        errors
            .iter()
            .any(|error| error.source == "tool:spin" && error.message.contains("timed out")),
        "{errors:?}"
    );
    assert!(
        errors
            .iter()
            .any(|error| error.source == "hook:before_tool_call"
                && error.message.contains("timed out")),
        "{errors:?}"
    );
    assert!(
        errors
            .iter()
            .any(|error| error.source == "provider:spin_provider"
                && error.message.contains("timed out")),
        "{errors:?}"
    );
}
