use loom_layout::WorkspaceLayout;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt;
use loom_core::{
    CancellationToken, ContentBlock, LoomError, Message, ModelEvent, ModelParams, ModelRequest,
    ToolContext, ToolResult, ToolUpdateSender,
};
use loom_script::{EntrySink, ExtensionHost, ExtensionOptions};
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

fn request(model: &str) -> ModelRequest {
    ModelRequest {
        model: model.to_string(),
        system: None,
        messages: vec![Message::user("hi")],
        tools: vec![],
        params: ModelParams::default(),
        cancel: CancellationToken::new(),
    }
}

fn text_of_text_message(event: &ModelEvent) -> String {
    match event {
        ModelEvent::Message(message) => message
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        other => panic!("expected message event, got {other:?}"),
    }
}

fn tool_ctx(tool_name: &str, updates: Option<ToolUpdateSender>) -> ToolContext {
    ToolContext {
        call_id: "call-1".to_string(),
        tool_name: tool_name.to_string(),
        cancel: CancellationToken::new(),
        updates,
        nested_depth: 0,
    }
}

fn text_of(result: &ToolResult) -> String {
    match result.content.first() {
        Some(ContentBlock::Text { text }) => text.clone(),
        other => panic!("expected a text content block, got {other:?}"),
    }
}

struct BlockingSink {
    entered_tx: std::sync::mpsc::Sender<()>,
    release_rx: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    saw_entry: AtomicBool,
}

impl EntrySink for BlockingSink {
    fn append_entry(&self, _namespace: &str, _data: Value) -> Result<String, LoomError> {
        self.saw_entry.store(true, Ordering::SeqCst);
        let _ = self.entered_tx.send(());
        let guard = self.release_rx.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(receiver) = guard.as_ref() {
            let _ = receiver.recv_timeout(Duration::from_secs(5));
        }
        Ok("entry-sync".to_string())
    }
}

#[tokio::test]
async fn tool_emit_update_bridges_to_tool_context_updates() {
    let (_dir, host) = host_with_script(
        r#"
loom.register_tool{
  name = "progress",
  execute = function(args, ctx)
    local ok1 = ctx.emit_update({ progress = 10, note = args.note })
    local ok2 = ctx.emit_update({ nested = { a = 1 }, list = { 1, 2 } })
    return "sent:" .. tostring(ok1) .. ":" .. tostring(ok2)
  end,
}
"#,
    );
    let set = host.current();
    let tool = set.tools()[0].clone();
    let (tx, mut rx) = futures::channel::mpsc::unbounded::<Value>();
    let result = tool
        .execute(
            json!({"note": "half"}),
            tool_ctx("progress", Some(ToolUpdateSender::new(tx))),
        )
        .await;
    assert!(!result.is_error);
    assert_eq!(text_of(&result), "sent:true:true");
    let mut updates = Vec::new();
    while let Ok(update) = rx.try_recv() {
        updates.push(update);
    }
    assert_eq!(
        updates,
        vec![
            json!({"progress": 10, "note": "half"}),
            json!({"nested": {"a": 1}, "list": [1, 2]}),
        ]
    );

    let result = tool
        .execute(json!({"note": "x"}), tool_ctx("progress", None))
        .await;
    assert!(!result.is_error);
    assert_eq!(text_of(&result), "sent:false:false");
    assert!(set.take_runtime_errors().is_empty());
}

#[tokio::test]
async fn provider_emit_streams_before_callback_completes() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "provider.lua",
        r#"
loom.register_provider{
  name = "streamy",
  stream = function(request, emit)
    emit{ type = "message", role = "assistant", content = { { type = "text", text = "first" } } }
    loom.append_entry{ namespace = "sync", data = { stage = "emitted" } }
    emit{ type = "message", role = "assistant", content = { { type = "text", text = "second" } } }
    return {
      { type = "message", role = "assistant", content = { { type = "text", text = "ignored" } } },
    }
  end,
}
"#,
    );
    let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let sink = Arc::new(BlockingSink {
        entered_tx,
        release_rx: Mutex::new(Some(release_rx)),
        saw_entry: AtomicBool::new(false),
    });
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default()
            .with_entry_sink(sink.clone())
            .with_workspace_trusted(true),
    );
    let set = host.current();
    let provider = set
        .providers()
        .into_iter()
        .find(|(name, _)| name == "streamy")
        .map(|(_, provider)| provider)
        .expect("streamy provider");

    let mut stream = provider.stream(request("stream-model"));
    let first = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .expect("first event timed out")
        .expect("stream produced no event");
    assert_eq!(text_of_text_message(&first), "first");

    // The callback is blocked inside `loom.append_entry` after the first
    // emit, so the first event was delivered while the callback is still
    // running and the second event cannot have been produced yet.
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("callback did not reach append_entry");
    assert!(sink.saw_entry.load(Ordering::SeqCst));
    assert!(
        futures::poll!(stream.next()).is_pending(),
        "second event appeared before the callback resumed"
    );

    release_tx.send(()).expect("release callback");
    let second = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .expect("second event timed out")
        .expect("stream ended early");
    assert_eq!(text_of_text_message(&second), "second");
    let end = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .expect("stream end timed out");
    assert!(
        end.is_none(),
        "returned array must be ignored after emit was called: {end:?}"
    );
    assert!(set.take_runtime_errors().is_empty());
}

#[tokio::test]
async fn provider_legacy_array_and_error_shorthand_are_preserved() {
    let (_dir, host) = host_with_script(
        r#"
loom.register_provider{
  name = "legacy",
  stream = function(request)
    return {
      { type = "message", role = "assistant", content = { { type = "text", text = "legacy:" .. request.model } } },
    }
  end,
}
loom.register_provider{
  name = "errors",
  stream = function(request)
    return { { type = "error", error = "short failure" } }
  end,
}
loom.register_provider{
  name = "boom",
  stream = function(request)
    error("provider callback boom")
  end,
}
"#,
    );
    let set = host.current();
    let providers = set.providers();
    let find = |name: &str| {
        providers
            .iter()
            .find(|(candidate, _)| candidate == name)
            .map(|(_, provider)| provider.clone())
            .unwrap()
    };

    let events: Vec<ModelEvent> = find("legacy").stream(request("m1")).collect().await;
    assert_eq!(events.len(), 1);
    assert_eq!(text_of_text_message(&events[0]), "legacy:m1");

    let events: Vec<ModelEvent> = find("errors").stream(request("m1")).collect().await;
    assert_eq!(events.len(), 1);
    match &events[0] {
        ModelEvent::Error(error) => {
            assert_eq!(error.kind, loom_core::ErrorKind::Upstream);
            assert_eq!(error.message, "short failure");
        }
        other => panic!("expected error event, got {other:?}"),
    }

    let events: Vec<ModelEvent> = find("boom").stream(request("m1")).collect().await;
    assert_eq!(events.len(), 1);
    match &events[0] {
        ModelEvent::Error(error) => {
            assert!(
                error.message.contains("extension provider `boom` failed:")
                    && error.message.contains("provider callback boom"),
                "{}",
                error.message
            );
        }
        other => panic!("expected error event, got {other:?}"),
    }
    let errors = set.take_runtime_errors();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0].source, "provider:boom");
    assert!(errors[0].message.contains("provider callback boom"));
}

#[tokio::test]
async fn provider_invalid_emitted_event_reports_error() {
    let (_dir, host) = host_with_script(
        r#"
loom.register_provider{
  name = "bad_event",
  stream = function(request, emit)
    emit{ type = "text_delta", index = 0, delta = "ok" }
    return {}
  end,
}
"#,
    );
    let set = host.current();
    let provider = set.providers().into_iter().next().unwrap().1;
    let events: Vec<ModelEvent> = provider.stream(request("m")).collect().await;
    assert_eq!(events.len(), 1);
    match &events[0] {
        ModelEvent::TextDelta { delta, .. } if delta == "ok" => {}
        other => panic!("expected text delta, got {other:?}"),
    }
}
