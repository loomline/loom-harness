use loom_layout::WorkspaceLayout;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::{
    CancellationToken, ContentBlock, ExecutionMode, LoomError, Tool, ToolAnnotations, ToolContext,
    ToolExposure, ToolResult, ToolScope,
};
use loom_ext::{
    BusSink, EntrySink, ExtensionStateLevel, ExtensionStateStatus, Generation, NestedToolExecutor,
    NestedToolRequest, UiDescriptor, UiDescriptorLevel, UiDescriptorSink, UiRenderDescriptor,
    UiRenderKind, UiSlot, publish_bus_event,
};
use loom_script::{ExtensionHost, ExtensionOptions, validate_lua_file};
use serde_json::{Value, json};
use tempfile::TempDir;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn example_dir(name: &str) -> PathBuf {
    repo_root().join("extensions/examples").join(name)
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
        other => panic!("expected a text content block, got {other:?}"),
    }
}

#[derive(Debug, Clone, PartialEq)]
struct RecordedState {
    extension: String,
    key: String,
    value: Value,
    status: Option<ExtensionStateStatus>,
}

#[derive(Default)]
struct RecordingEntrySink {
    states: Mutex<Vec<RecordedState>>,
    next: AtomicUsize,
}

impl RecordingEntrySink {
    fn states(&self) -> Vec<RecordedState> {
        self.states.lock().unwrap().clone()
    }
}

impl EntrySink for RecordingEntrySink {
    fn append_entry(&self, _namespace: &str, _data: Value) -> Result<String, LoomError> {
        let next = self.next.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(format!("entry-{next}"))
    }

    fn append_state(
        &self,
        extension: &str,
        key: &str,
        value: Value,
        status: Option<ExtensionStateStatus>,
    ) -> Result<String, LoomError> {
        let next = self.next.fetch_add(1, Ordering::SeqCst) + 1;
        self.states.lock().unwrap().push(RecordedState {
            extension: extension.to_string(),
            key: key.to_string(),
            value,
            status,
        });
        Ok(format!("entry-{next}"))
    }
}

#[derive(Debug, Clone, PartialEq)]
struct RecordedDescriptor {
    extension: String,
    generation: Generation,
    descriptor: UiDescriptor,
}

#[derive(Default)]
struct RecordingDescriptorSink {
    descriptors: Mutex<Vec<RecordedDescriptor>>,
}

impl RecordingDescriptorSink {
    fn descriptors(&self) -> Vec<RecordedDescriptor> {
        self.descriptors.lock().unwrap().clone()
    }
}

impl UiDescriptorSink for RecordingDescriptorSink {
    fn set_descriptor(
        &self,
        extension: &str,
        generation: Generation,
        descriptor: UiDescriptor,
    ) -> Result<(), LoomError> {
        self.descriptors.lock().unwrap().push(RecordedDescriptor {
            extension: extension.to_string(),
            generation,
            descriptor,
        });
        Ok(())
    }

    fn remove_descriptor(
        &self,
        _extension: &str,
        _generation: Generation,
        _id: &str,
    ) -> Result<bool, LoomError> {
        Ok(false)
    }

    fn set_render_descriptor(
        &self,
        _extension: &str,
        _generation: Generation,
        _descriptor: UiRenderDescriptor,
    ) -> Result<(), LoomError> {
        Ok(())
    }

    fn remove_render_descriptor(
        &self,
        _extension: &str,
        _generation: Generation,
        _kind: UiRenderKind,
        _custom_type: &str,
    ) -> Result<bool, LoomError> {
        Ok(false)
    }

    fn clear(&self, _extension: &str, _generation: Generation) -> Result<(), LoomError> {
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq)]
struct PublishedEvent {
    extension: String,
    generation: Generation,
    topic: String,
    payload: Value,
}

#[derive(Default)]
struct RecordingBusSink {
    published: Mutex<Vec<PublishedEvent>>,
}

impl RecordingBusSink {
    fn published(&self) -> Vec<PublishedEvent> {
        self.published.lock().unwrap().clone()
    }
}

#[async_trait]
impl BusSink for RecordingBusSink {
    async fn publish(
        &self,
        extension_id: &str,
        generation: Generation,
        topic: &str,
        payload: Value,
        _scope: Option<loom_ext::ExecutionScope>,
    ) -> Result<(), LoomError> {
        self.published.lock().unwrap().push(PublishedEvent {
            extension: extension_id.to_string(),
            generation,
            topic: topic.to_string(),
            payload,
        });
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq)]
struct RecordedNested {
    extension: String,
    generation: Generation,
    tool_name: String,
    arguments: Value,
    parent_call_id: Option<String>,
    depth: usize,
}

struct RecordingExecutor {
    requests: Mutex<Vec<RecordedNested>>,
}

impl RecordingExecutor {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
        })
    }

    fn requests(&self) -> Vec<RecordedNested> {
        self.requests.lock().unwrap().clone()
    }
}

#[async_trait]
impl NestedToolExecutor for RecordingExecutor {
    async fn execute_tool(
        &self,
        extension_id: &str,
        generation: Generation,
        request: NestedToolRequest,
    ) -> Result<ToolResult, LoomError> {
        self.requests.lock().unwrap().push(RecordedNested {
            extension: extension_id.to_string(),
            generation,
            tool_name: request.tool_name.clone(),
            arguments: request.arguments.clone(),
            parent_call_id: request.parent_call_id.clone(),
            depth: request.depth,
        });
        if request.tool_name == "missing" {
            return Ok(ToolResult {
                content: vec![ContentBlock::text("missing body")],
                is_error: true,
                error: Some(LoomError::tool("missing host tool")),
                structured_output: None,
            });
        }
        let path = request
            .arguments
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or("none");
        Ok(ToolResult::text(format!(
            "nested:{}:{}",
            request.tool_name, path
        )))
    }
}

fn load_example(name: &str, options: ExtensionOptions) -> (TempDir, ExtensionHost) {
    let workspace = tempfile::tempdir().unwrap();
    let host = ExtensionHost::load_with_layout(
        WorkspaceLayout::new(workspace.path(), ".loom"),
        options.with_package_dirs(vec![example_dir(name)]),
    );
    (workspace, host)
}

#[test]
fn example_package_manifests_parse_and_scripts_compile() {
    let hello = example_dir("loom-hello");
    let hello_manifest = loom_ext::parse_manifest_toml(
        &std::fs::read_to_string(hello.join("manifest.toml")).unwrap(),
    )
    .unwrap();
    assert_eq!(hello_manifest.name, "loom-hello");
    assert_eq!(hello_manifest.version, "0.1.0");
    assert_eq!(hello_manifest.api_version.as_deref(), Some("1"));
    assert_eq!(hello_manifest.entry, "main.lua");
    assert!(hello_manifest.description.is_some());
    for required in [
        "tool:register",
        "command:register",
        "state:write",
        "event:subscribe",
        "event:publish",
        "ui:request",
    ] {
        assert!(
            hello_manifest
                .requires
                .iter()
                .any(|token| token == required),
            "missing requirement {required}"
        );
    }

    let codemode = example_dir("loom-codemode");
    let codemode_manifest = loom_ext::parse_manifest_toml(
        &std::fs::read_to_string(codemode.join("manifest.toml")).unwrap(),
    )
    .unwrap();
    assert_eq!(codemode_manifest.name, "loom-codemode");
    assert_eq!(codemode_manifest.version, "0.1.0");
    assert_eq!(codemode_manifest.api_version.as_deref(), Some("1"));
    assert_eq!(codemode_manifest.entry, "main.lua");
    assert_eq!(
        codemode_manifest.requires,
        vec![
            "tool:register".to_string(),
            "command:register".to_string(),
            "tool:execute".to_string(),
        ]
    );

    for dir in [&hello, &codemode] {
        assert!(!dir.join("Cargo.toml").exists());
        validate_lua_file(&dir.join("main.lua")).unwrap();
    }
}

#[tokio::test]
async fn hello_example_exposes_command_tool_metadata_state_ui_and_bus() {
    let entries = Arc::new(RecordingEntrySink::default());
    let descriptors = Arc::new(RecordingDescriptorSink::default());
    let bus = Arc::new(RecordingBusSink::default());
    let options = ExtensionOptions::default()
        .with_entry_sink(entries.clone() as Arc<dyn EntrySink>)
        .with_ui_descriptor_sink(descriptors.clone() as Arc<dyn UiDescriptorSink>)
        .with_bus_sink(bus.clone() as Arc<dyn BusSink>);
    let (_workspace, host) = load_example("loom-hello", options);
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());
    assert_eq!(set.generation(), 1);

    let tools = set.tools();
    let tool: Arc<dyn Tool> = tools
        .iter()
        .find(|tool| tool.name() == "hello_echo")
        .unwrap_or_else(|| panic!("missing hello_echo: {:?}", tools.len()))
        .clone();
    assert!(tool.description().contains("loom-hello"));
    assert_eq!(tool.parameters()["properties"]["name"]["type"], "string");
    assert_eq!(tool.execution_mode(), ExecutionMode::Parallel);
    assert_eq!(tool.scope(), ToolScope::All);
    assert_eq!(tool.exposure(), ToolExposure::Direct);
    assert_eq!(tool.namespace(), Some("hello"));
    assert!(tool.default_active());
    assert!(tool.is_read_only());
    assert_eq!(
        tool.annotations(),
        ToolAnnotations {
            read_only_hint: true,
            idempotent_hint: true,
            ..ToolAnnotations::default()
        }
    );

    let result = tool
        .execute(json!({"name": "Ada"}), tool_ctx("hello_echo"))
        .await;
    assert!(!result.is_error, "{}", text_of(&result));
    assert_eq!(text_of(&result), "hello, Ada");
    let result = tool.execute(json!({}), tool_ctx("hello_echo")).await;
    assert_eq!(text_of(&result), "hello, world");

    let output = set.run_command("hello", " Ada ").await.unwrap().unwrap();
    assert_eq!(output, "hello, Ada");
    let states = entries.states();
    assert_eq!(
        states,
        vec![RecordedState {
            extension: "loom-hello".to_string(),
            key: "hello.greeting".to_string(),
            value: json!({"name": "Ada", "greeting": "hello, Ada"}),
            status: Some(ExtensionStateStatus {
                text: "hello: Ada".to_string(),
                level: ExtensionStateLevel::Success,
            }),
        }]
    );
    let descriptors = descriptors.descriptors();
    assert_eq!(descriptors.len(), 1);
    let descriptor = &descriptors[0];
    assert_eq!(descriptor.extension, "loom-hello");
    assert_eq!(descriptor.generation, Generation::new(1));
    assert_eq!(descriptor.descriptor.extension, "loom-hello");
    assert_eq!(descriptor.descriptor.id, "hello-status");
    assert_eq!(descriptor.descriptor.slot, UiSlot::Status);
    assert_eq!(descriptor.descriptor.text, "hello, Ada");
    assert_eq!(descriptor.descriptor.title.as_deref(), Some("Hello"));
    assert_eq!(
        descriptor.descriptor.detail.as_deref(),
        Some("loom-hello example")
    );
    assert_eq!(descriptor.descriptor.level, Some(UiDescriptorLevel::Info));
    assert_eq!(
        bus.published(),
        vec![PublishedEvent {
            extension: "loom-hello".to_string(),
            generation: Generation::new(1),
            topic: "hello/announce".to_string(),
            payload: json!({"name": "Ada", "entry_id": "entry-1"}),
        }]
    );
    assert_eq!(
        set.run_command("hello-bus", "").await.unwrap().unwrap(),
        "no hello/echo messages"
    );

    publish_bus_event(
        &set.snapshot(),
        "hello/echo",
        &json!({"name": "Grace"}),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        set.run_command("hello-bus", "").await.unwrap().unwrap(),
        "last echo: Grace"
    );
    assert!(set.take_runtime_errors().is_empty());
}

#[tokio::test]
async fn codemode_example_runs_composite_host_tool_steps() {
    let executor = RecordingExecutor::new();
    let options = ExtensionOptions::default()
        .with_nested_tool_executor(executor.clone() as Arc<dyn NestedToolExecutor>);
    let (_workspace, host) = load_example("loom-codemode", options);
    let set = host.current();
    assert!(set.load_errors().is_empty(), "{:?}", set.load_errors());

    let tools = set.tools();
    let tool: Arc<dyn Tool> = tools
        .iter()
        .find(|tool| tool.name() == "codemode_run")
        .unwrap_or_else(|| panic!("missing codemode_run: {:?}", tools.len()))
        .clone();
    assert!(tool.description().contains("ctx.execute_tool"));
    assert_eq!(tool.execution_mode(), ExecutionMode::Sequential);
    assert_eq!(tool.exposure(), ToolExposure::Direct);
    assert_eq!(tool.namespace(), Some("codemode"));
    assert!(tool.default_active());

    let result = tool
        .execute(
            json!({
                "steps": [
                    {"tool": "read", "arguments": {"path": "src/main.rs"}},
                    {"tool": "glob", "arguments": {"path": "docs"}},
                ],
            }),
            tool_ctx("codemode_run"),
        )
        .await;
    assert!(!result.is_error, "{}", text_of(&result));
    let output: Value = serde_json::from_str(&text_of(&result)).unwrap();
    assert_eq!(
        output,
        json!({
            "completed": 2,
            "requested": 2,
            "stopped_early": false,
            "results": [
                {"tool": "read", "is_error": false, "text": "nested:read:src/main.rs"},
                {"tool": "glob", "is_error": false, "text": "nested:glob:docs"},
            ],
        })
    );
    let requests = executor.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0],
        RecordedNested {
            extension: "loom-codemode".to_string(),
            generation: Generation::new(1),
            tool_name: "read".to_string(),
            arguments: json!({"path": "src/main.rs"}),
            parent_call_id: Some("call-1".to_string()),
            depth: 1,
        }
    );
    assert_eq!(requests[1].tool_name, "glob");
    assert_eq!(requests[1].arguments, json!({"path": "docs"}));
    assert_eq!(requests[1].parent_call_id.as_deref(), Some("call-1"));
    assert_eq!(requests[1].depth, 1);

    let result = tool
        .execute(
            json!({
                "steps": [
                    {"tool": "missing", "arguments": {"path": "x"}},
                    {"tool": "read", "arguments": {"path": "never"}},
                ],
                "stop_on_error": true,
            }),
            tool_ctx("codemode_run"),
        )
        .await;
    assert!(!result.is_error, "{}", text_of(&result));
    let output: Value = serde_json::from_str(&text_of(&result)).unwrap();
    assert_eq!(output["completed"], json!(1));
    assert_eq!(output["requested"], json!(2));
    assert_eq!(output["stopped_early"], json!(true));
    assert_eq!(output["results"][0]["tool"], json!("missing"));
    assert_eq!(output["results"][0]["is_error"], json!(true));
    assert_eq!(output["results"][0]["error"], json!("missing host tool"));
    assert_eq!(executor.requests().len(), 3);

    let output = set
        .run_command("codemode", " read ")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(output, "nested:read:none");
    let requests = executor.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[3].tool_name, "read");
    assert_eq!(requests[3].arguments, json!({}));
    assert_eq!(requests[3].depth, 1);
    assert_eq!(
        set.run_command("codemode", "").await.unwrap().unwrap(),
        "usage: /codemode <host-tool-name>"
    );
    assert!(set.take_runtime_errors().is_empty());
}
