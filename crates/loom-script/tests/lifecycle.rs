use loom_layout::WorkspaceLayout;
use std::path::Path;
use std::sync::{Arc, Mutex};

use loom_core::LoomError;
use loom_script::{
    EntrySink, ExtensionHost, ExtensionOptions, SessionShutdownReason, SessionStartReason,
};
use serde_json::{Value, json};
use tempfile::TempDir;

fn write_script(workspace: &Path, name: &str, source: &str) {
    let dir = workspace.join(".loom").join("extensions");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(name), source).unwrap();
}

#[derive(Default)]
struct RecordingSink {
    entries: Mutex<Vec<(String, Value)>>,
}

impl RecordingSink {
    fn entries(&self) -> Vec<(String, Value)> {
        self.entries.lock().unwrap().clone()
    }
}

impl EntrySink for RecordingSink {
    fn append_entry(&self, namespace: &str, data: Value) -> Result<String, LoomError> {
        let mut entries = self.entries.lock().unwrap();
        entries.push((namespace.to_string(), data));
        Ok(format!("entry-{}", entries.len()))
    }
}

fn host_with_sink(workspace: &Path, sink: Arc<RecordingSink>) -> ExtensionHost {
    let sink_dyn: Arc<dyn EntrySink> = sink;
    ExtensionHost::load_with_layout(
        WorkspaceLayout::new(workspace, ".loom"),
        ExtensionOptions::default()
            .with_entry_sink(sink_dyn)
            .with_workspace_trusted(true),
    )
}

const V1: &str = r#"
loom.append_entry{ namespace = "life", data = { stage = "v1_load" } }
loom.on("session_start", function(ev)
  loom.append_entry{ namespace = "life", data = {
    stage = "v1_start", type = ev.type, reason = ev.reason,
  } }
end)
loom.on("session_shutdown", function(ev)
  loom.append_entry{ namespace = "life", data = {
    stage = "v1_shutdown", type = ev.type, reason = ev.reason,
  } }
end)
loom.register_tool{
  name = "version",
  execute = function() return "v1" end,
}
"#;

const V2: &str = r#"
loom.append_entry{ namespace = "life", data = { stage = "v2_load" } }
loom.on("session_start", function(ev)
  loom.append_entry{ namespace = "life", data = {
    stage = "v2_start", type = ev.type, reason = ev.reason,
  } }
end)
loom.on("session_shutdown", function(ev)
  loom.append_entry{ namespace = "life", data = {
    stage = "v2_shutdown", type = ev.type, reason = ev.reason,
  } }
end)
loom.register_tool{
  name = "version",
  execute = function() return "v2" end,
}
"#;

fn stage(entry: &(String, Value)) -> &str {
    entry.1.get("stage").and_then(Value::as_str).unwrap_or("")
}

#[test]
fn lifecycle_dispatch_orders_initial_reload_and_shutdown() {
    let dir = tempfile::tempdir().unwrap();
    write_script(dir.path(), "life.lua", V1);
    let sink = Arc::new(RecordingSink::default());
    let host = host_with_sink(dir.path(), sink.clone());

    let initial = sink.entries();
    assert_eq!(
        initial.iter().map(stage).collect::<Vec<_>>(),
        vec!["v1_load", "v1_start"]
    );
    assert_eq!(initial[0].0, "life");
    assert_eq!(
        initial[1].1,
        json!({
            "stage": "v1_start",
            "type": "session_start",
            "reason": "initial",
        })
    );

    write_script(dir.path(), "life.lua", V2);
    assert!(host.reload_if_changed());
    assert_eq!(host.current().generation(), 2);
    let after_reload = sink.entries();
    assert_eq!(
        after_reload.iter().map(stage).collect::<Vec<_>>(),
        vec!["v1_load", "v1_start", "v1_shutdown", "v2_load", "v2_start",]
    );
    assert_eq!(
        after_reload[2].1,
        json!({
            "stage": "v1_shutdown",
            "type": "session_shutdown",
            "reason": "reload",
        })
    );
    assert_eq!(
        after_reload[4].1,
        json!({
            "stage": "v2_start",
            "type": "session_start",
            "reason": "reload",
        })
    );

    host.session_start(SessionStartReason::Reload).unwrap();
    host.session_shutdown(SessionShutdownReason::Reload)
        .unwrap();
    let after_manual = sink.entries();
    assert_eq!(
        after_manual.iter().map(stage).collect::<Vec<_>>(),
        vec![
            "v1_load",
            "v1_start",
            "v1_shutdown",
            "v2_load",
            "v2_start",
            "v2_start",
            "v2_shutdown",
        ]
    );
    assert_eq!(after_manual[5].1["reason"], json!("reload"));
    assert_eq!(after_manual[6].1["reason"], json!("reload"));

    drop(host);
    let after_drop = sink.entries();
    assert_eq!(
        after_drop.iter().map(stage).collect::<Vec<_>>(),
        vec![
            "v1_load",
            "v1_start",
            "v1_shutdown",
            "v2_load",
            "v2_start",
            "v2_start",
            "v2_shutdown",
            "v2_shutdown",
        ]
    );
    assert_eq!(after_drop[7].1["reason"], json!("shutdown"));
}

#[tokio::test]
async fn lifecycle_handler_errors_are_recorded_and_other_handlers_still_run() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "life.lua",
        r#"
loom.on("session_start", function(ev)
  error("start boom")
end)
loom.on("session_start", function(ev)
  loom.append_entry{ namespace = "life", data = { stage = "after_error", reason = ev.reason } }
end)
loom.register_tool{
  name = "ok",
  execute = function() return "ok" end,
}
"#,
    );
    let sink = Arc::new(RecordingSink::default());
    let host = host_with_sink(dir.path(), sink.clone());
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
    assert_eq!(set.tools().len(), 1);

    let entries = sink.entries();
    assert_eq!(entries.len(), 1, "{entries:?}");
    assert_eq!(entries[0].1["stage"], json!("after_error"));
    assert_eq!(entries[0].1["reason"], json!("initial"));
    let errors = set.take_runtime_errors();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0].source, "hook:session_start");
    assert!(errors[0].message.contains("start boom"), "{errors:?}");

    assert!(host.session_start(SessionStartReason::Reload).is_ok());
    let entries = sink.entries();
    assert_eq!(entries.len(), 2, "{entries:?}");
    assert_eq!(entries[1].1["reason"], json!("reload"));
    let errors = set.take_runtime_errors();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0].source, "hook:session_start");
}

#[test]
fn lifecycle_events_dispatch_agent_and_custom_notifications() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "life.lua",
        r#"
loom.on("agent_start", function(ev)
  loom.append_entry{ namespace = "events", data = { name = ev.type } }
end)
loom.on("custom", function(ev)
  loom.append_entry{ namespace = "events", data = { name = ev.name, payload = ev.payload.value } }
end)
loom.on("system_prompt_assembled", function(ev)
  loom.append_entry{ namespace = "events", data = { prompt = ev.prompt } }
end)
loom.register_tool{ name = "ok", execute = function() return "ok" end }
"#,
    );
    let sink = Arc::new(RecordingSink::default());
    let host = host_with_sink(dir.path(), sink.clone());
    let set = host.current();
    let snapshot = set.snapshot();
    futures::executor::block_on(async {
        snapshot
            .notify_event(&loom_ext::ExtensionEvent::AgentStart)
            .await
            .unwrap();
        snapshot
            .notify_event(&loom_ext::ExtensionEvent::Custom {
                name: "tick".to_string(),
                payload: json!({"value": 7}),
            })
            .await
            .unwrap();
        snapshot
            .notify_event(&loom_ext::ExtensionEvent::SystemPrompt {
                prompt: "# Role\nbody".to_string(),
            })
            .await
            .unwrap();
    });
    assert!(set.take_runtime_errors().is_empty());
    let entries = sink.entries();
    assert_eq!(entries.len(), 3, "{entries:?}");
    assert_eq!(entries[0].1, json!({"name": "agent_start"}));
    assert_eq!(entries[1].1, json!({"name": "tick", "payload": 7}));
    assert_eq!(entries[2].1, json!({"prompt": "# Role\nbody"}));
}

#[test]
fn host_load_without_extension_files_dispatches_no_errors() {
    let dir = TempDir::new().unwrap();
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(dir.path(), ".loom"),
        ExtensionOptions::default(),
    );
    assert!(host.current().is_empty());
    assert!(host.current().load_errors().is_empty());
}
