use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{CancellationToken, ContentBlock, LoomError, ToolContext, ToolResult};
use loom_ext::{
    AgentKind, BackgroundWorkSummary, BusSink, EntrySink, ExecutionScope, ExtensionHostFactory,
    ExtensionHostRequest, ExtensionRuntimeHost, Generation, HostCapabilities,
};
use loom_layout::WorkspaceLayout;
use loom_script::LoomScriptHostFactory;
use serde_json::{Value, json};

fn write_script(workspace: &Path, name: &str, source: &str) {
    let dir = workspace.join(".loom").join("extensions");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(name), source).unwrap();
}

fn scope(session: &str) -> ExecutionScope {
    ExecutionScope {
        session_id: session.to_string(),
        agent_id: session.to_string(),
        parent_session_id: None,
        agent_kind: AgentKind::Main,
        model: None,
        trigger: None,
        background_work: BackgroundWorkSummary::default(),
        host: BTreeMap::new(),
    }
}

fn tool_ctx(name: &str) -> ToolContext {
    ToolContext {
        call_id: "call-1".to_string(),
        tool_name: name.to_string(),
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

fn request(layout: WorkspaceLayout) -> ExtensionHostRequest {
    ExtensionHostRequest::new(layout, scope("session-1"), HostCapabilities::standard())
        .with_workspace_trusted(true)
        .with_session_id("session-1")
}

#[derive(Default)]
struct RecordingEntrySink {
    entries: Mutex<Vec<(String, Value)>>,
}

impl RecordingEntrySink {
    fn entries(&self) -> Vec<(String, Value)> {
        self.entries.lock().unwrap().clone()
    }
}

impl EntrySink for RecordingEntrySink {
    fn append_entry(&self, namespace: &str, data: Value) -> Result<String, LoomError> {
        let mut entries = self.entries.lock().unwrap();
        entries.push((namespace.to_string(), data));
        Ok(format!("entry-{}", entries.len()))
    }
}

#[tokio::test]
async fn preview_is_side_effect_free_for_sink_dependent_scripts() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "sink_dependent.lua",
        r#"
started = false
loom.append_entry{ namespace = "load", data = { stage = "preview_load" } }
loom.register_tool{
  name = "probe",
  execute = function() return tostring(started) end,
}
loom.on("session_start", function()
  started = true
  loom.append_entry{ namespace = "life", data = { stage = "start" } }
end)
"#,
    );
    let sink = Arc::new(RecordingEntrySink::default());
    let sink_dyn: Arc<dyn EntrySink> = sink.clone();
    let request = request(WorkspaceLayout::new(dir.path(), ".loom")).with_entry_sink(sink_dyn);

    let preview = LoomScriptHostFactory::new().preview(&request).unwrap();
    assert!(
        sink.entries().is_empty(),
        "preview must not call the real entry sink: {:?}",
        sink.entries()
    );
    let probe = preview
        .tools()
        .into_iter()
        .find(|tool| tool.name() == "probe")
        .expect("sink-dependent script registrations must survive preview");
    let result = probe.execute(json!({}), tool_ctx("probe")).await;
    assert!(!result.is_error, "{}", text_of(&result));
    assert_eq!(
        text_of(&result),
        "false",
        "preview must not dispatch session_start lifecycle events"
    );

    let host = LoomScriptHostFactory::new().create(request).unwrap();
    let stages = sink
        .entries()
        .into_iter()
        .map(|(_, value)| value["stage"].as_str().unwrap_or_default().to_string())
        .collect::<Vec<_>>();
    assert_eq!(stages, vec!["preview_load", "start"]);
    let live_probe = host
        .snapshot()
        .tools()
        .into_iter()
        .find(|tool| tool.name() == "probe")
        .unwrap();
    let result = live_probe.execute(json!({}), tool_ctx("probe")).await;
    assert_eq!(text_of(&result), "true");
}

#[test]
fn preview_exposes_invalid_candidate_definition_before_live_swap() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "candidate.lua",
        r#"
loom.append_entry{ namespace = "load", data = { stage = "candidate_load" } }
loom.register_subagent{
  name = "broken",
  description = "references an unknown model",
  model = "missing-model",
}
"#,
    );
    let sink = Arc::new(RecordingEntrySink::default());
    let sink_dyn: Arc<dyn EntrySink> = sink.clone();
    let request = request(WorkspaceLayout::new(dir.path(), ".loom")).with_entry_sink(sink_dyn);

    let preview = LoomScriptHostFactory::new().preview(&request).unwrap();
    assert!(sink.entries().is_empty());
    let definitions = loom_subagent::subagent_definitions(&preview);
    let candidate = definitions
        .iter()
        .find(|definition| definition.name == "broken")
        .expect("candidate definition must be visible to validation before swap");
    assert_eq!(candidate.model.as_deref(), Some("missing-model"));
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TimelineEvent {
    Entry {
        stage: String,
        observed_generation: Option<u64>,
    },
    Bus {
        stage: String,
        sink_generation: u64,
        observed_generation: Option<u64>,
    },
}

#[derive(Default)]
struct OrderingRecorder {
    events: Mutex<Vec<TimelineEvent>>,
    host: Mutex<Option<std::sync::Weak<dyn ExtensionRuntimeHost>>>,
}

impl OrderingRecorder {
    fn set_host(&self, host: std::sync::Weak<dyn ExtensionRuntimeHost>) {
        *self.host.lock().unwrap() = Some(host);
    }

    fn take_events(&self) -> Vec<TimelineEvent> {
        std::mem::take(&mut *self.events.lock().unwrap())
    }

    fn observe_generation(&self) -> Option<u64> {
        let host = self.host.lock().unwrap().clone()?;
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let generation = host.upgrade().map(|host| host.generation());
            let _ = tx.send(generation);
        });
        rx.recv_timeout(Duration::from_millis(300)).ok().flatten()
    }

    fn push(&self, event: TimelineEvent) {
        self.events.lock().unwrap().push(event);
    }
}

impl EntrySink for OrderingRecorder {
    fn append_entry(&self, _namespace: &str, data: Value) -> Result<String, LoomError> {
        let stage = data["stage"].as_str().unwrap_or_default().to_string();
        let observed_generation = self.observe_generation();
        self.push(TimelineEvent::Entry {
            stage,
            observed_generation,
        });
        Ok("entry".to_string())
    }
}

#[async_trait]
impl BusSink for OrderingRecorder {
    async fn publish(
        &self,
        _extension_id: &str,
        generation: Generation,
        _topic: &str,
        payload: Value,
        _scope: Option<ExecutionScope>,
    ) -> Result<(), LoomError> {
        let stage = payload["stage"].as_str().unwrap_or_default().to_string();
        if stage == "v1_shutdown_bus" {
            std::thread::sleep(Duration::from_millis(20));
        }
        let observed_generation = self.observe_generation();
        self.push(TimelineEvent::Bus {
            stage,
            sink_generation: generation.get(),
            observed_generation,
        });
        Ok(())
    }
}

const ORDER_V1: &str = r#"
loom.append_entry{ namespace = "order", data = { stage = "v1_load" } }
loom.register_tool{ name = "ping", execute = function() return "v1" end }
loom.on("session_start", function()
  loom.append_entry{ namespace = "order", data = { stage = "v1_start" } }
end)
loom.on("session_shutdown", function()
  loom.append_entry{ namespace = "order", data = { stage = "v1_shutdown" } }
  loom.bus.publish("order/out", { stage = "v1_shutdown_bus" })
end)
"#;

const ORDER_V2: &str = r#"
loom.append_entry{ namespace = "order", data = { stage = "v2_load" } }
loom.register_tool{ name = "ping", execute = function() return "v2" end }
loom.on("session_start", function(ev)
  if ev.reason == "reload" then
    loom.append_entry{ namespace = "order", data = { stage = "v2_start" } }
    loom.bus.publish("order/out", { stage = "v2_start_bus" })
  end
end)
"#;

#[test]
fn reload_orders_shutdown_swap_and_start_without_blocking_getters() {
    let dir = tempfile::tempdir().unwrap();
    write_script(dir.path(), "order.lua", ORDER_V1);
    let recorder = Arc::new(OrderingRecorder::default());
    let entry_sink: Arc<dyn EntrySink> = recorder.clone();
    let bus_sink: Arc<dyn BusSink> = recorder.clone();
    let request = request(WorkspaceLayout::new(dir.path(), ".loom"))
        .with_entry_sink(entry_sink)
        .with_bus_sink(bus_sink);
    let host = LoomScriptHostFactory::new().create(request).unwrap();
    recorder.set_host(Arc::downgrade(&host));
    let initial = recorder.take_events();
    assert_eq!(
        initial,
        vec![
            TimelineEvent::Entry {
                stage: "v1_load".to_string(),
                observed_generation: None,
            },
            TimelineEvent::Entry {
                stage: "v1_start".to_string(),
                observed_generation: None,
            },
        ]
    );

    write_script(dir.path(), "order.lua", ORDER_V2);
    let (tx, rx) = mpsc::channel();
    let reload_host = Arc::clone(&host);
    let reload = std::thread::spawn(move || {
        let changed = reload_host.reload_if_changed();
        let _ = tx.send(changed);
    });
    let changed = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("reload blocked on lifecycle callbacks");
    reload.join().unwrap();
    assert!(changed);

    let events = recorder.take_events();
    assert_eq!(
        events,
        vec![
            TimelineEvent::Entry {
                stage: "v1_shutdown".to_string(),
                observed_generation: Some(1),
            },
            TimelineEvent::Bus {
                stage: "v1_shutdown_bus".to_string(),
                sink_generation: 1,
                observed_generation: Some(1),
            },
            TimelineEvent::Entry {
                stage: "v2_load".to_string(),
                observed_generation: Some(1),
            },
            TimelineEvent::Entry {
                stage: "v2_start".to_string(),
                observed_generation: Some(2),
            },
            TimelineEvent::Bus {
                stage: "v2_start_bus".to_string(),
                sink_generation: 2,
                observed_generation: Some(2),
            },
        ]
    );
    assert_eq!(host.generation(), 2);
}
