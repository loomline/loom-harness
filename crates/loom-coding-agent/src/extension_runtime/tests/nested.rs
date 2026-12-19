use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{
    Agent, CancellationToken, ErrorKind, NestedToolStatus, Tool, ToolAnnotations, ToolContext,
    ToolExposure, ToolOrigin, ToolResult, Toolkit,
};
use loom_ext::{Generation, NestedToolExecutor, NestedToolRequest};
use loom_testing::ScriptedProvider;
use serde_json::{Value, json};

use super::{TestRuntime, default_fixture};
use crate::extension_runtime::ExtensionRuntime;

struct EchoTool;

#[async_trait]
impl Tool for EchoTool {
    fn name(&self) -> &str {
        "echo"
    }

    fn description(&self) -> &str {
        "echo arguments"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    fn exposure(&self) -> ToolExposure {
        ToolExposure::Hidden
    }

    fn namespace(&self) -> Option<&str> {
        Some("nested")
    }

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations {
            read_only_hint: true,
            ..ToolAnnotations::default()
        }
    }

    async fn execute(&self, args: Value, ctx: ToolContext) -> ToolResult {
        ToolResult::text(format!("echo:{}:{}", ctx.nested_depth, args["value"]))
            .with_structured_output(json!({"depth": ctx.nested_depth, "args": args}))
    }
}

struct BlockingTool {
    started: Arc<AtomicBool>,
}

#[async_trait]
impl Tool for BlockingTool {
    fn name(&self) -> &str {
        "blocking"
    }

    fn description(&self) -> &str {
        "waits until cancelled"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    async fn execute(&self, _args: Value, ctx: ToolContext) -> ToolResult {
        self.started.store(true, Ordering::SeqCst);
        ctx.cancel.cancelled().await;
        ToolResult::error_kind(ErrorKind::Cancelled, "cancelled")
    }
}

fn install_agent(fixture: &TestRuntime, tool: Arc<dyn Tool>, origin: ToolOrigin) {
    let toolkit = Toolkit::new_with_origins(vec![(tool, origin)], Vec::new());
    let agent = Agent::builder(Arc::new(ScriptedProvider::new(Vec::new())), "test-model")
        .toolkit(toolkit)
        .build();
    fixture.runtime.set_nested_agent(agent);
}

fn request(tool_name: &str, parent: Option<&str>, depth: usize) -> NestedToolRequest {
    NestedToolRequest {
        tool_name: tool_name.to_string(),
        arguments: json!({"value": 7}),
        parent_call_id: parent.map(str::to_string),
        depth,
        cancel: CancellationToken::new(),
    }
}

async fn call(
    runtime: &ExtensionRuntime,
    generation: Generation,
    request: NestedToolRequest,
) -> Result<ToolResult, loom_core::LoomError> {
    runtime.execute_tool("ext", generation, request).await
}

#[tokio::test]
async fn nested_sink_executes_tool_records_origin_and_structured_output() {
    let fixture = default_fixture();
    let runtime = &fixture.runtime;
    install_agent(
        &fixture,
        Arc::new(EchoTool) as Arc<dyn Tool>,
        ToolOrigin::extension("ext"),
    );

    let result = call(
        runtime,
        fixture.generation,
        request("echo", Some("outer"), 1),
    )
    .await
    .unwrap();
    assert!(!result.is_error);
    assert_eq!(
        result.structured_output(),
        Some(&json!({"depth": 1, "args": {"value": 7}}))
    );

    let records = runtime.nested_tool_records();
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert!(record.call_id.starts_with("outer:nested-"));
    assert_eq!(record.parent_call_id.as_deref(), Some("outer"));
    assert_eq!(record.depth, 1);
    assert_eq!(record.tool_name, "echo");
    assert_eq!(record.origin, Some(ToolOrigin::extension("ext")));
    assert_eq!(record.status, NestedToolStatus::Completed);
    assert!(!record.is_error);
    assert_eq!(record.result_preview.as_deref(), Some("echo:1:7"));
    assert_eq!(
        record.structured_output,
        Some(json!({"depth": 1, "args": {"value": 7}}))
    );
}

#[tokio::test]
async fn nested_sink_rejects_depth_limit_with_stable_error_and_no_record() {
    let fixture = default_fixture();
    let runtime = &fixture.runtime;
    install_agent(
        &fixture,
        Arc::new(EchoTool) as Arc<dyn Tool>,
        ToolOrigin::extension("ext"),
    );

    let error = call(
        runtime,
        fixture.generation,
        request("echo", Some("outer"), 4),
    )
    .await
    .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert_eq!(
        error.message,
        "nested tool depth limit 4 exceeded at depth 4"
    );
    assert!(runtime.nested_tool_records().is_empty());
}

#[tokio::test]
async fn nested_sink_validates_generation_extension_state_and_agent() {
    let fixture = default_fixture();
    let runtime = &fixture.runtime;

    let stale = call(
        runtime,
        Generation::new(fixture.generation.get() + 9),
        request("echo", None, 1),
    )
    .await
    .unwrap_err();
    assert_eq!(stale.kind, ErrorKind::InvalidRequest);
    assert!(
        stale.message.contains("stale extension generation"),
        "{stale:?}"
    );

    let mut configs = BTreeMap::new();
    configs.insert("ext".to_string(), json!({"enabled": false}));
    runtime.set_configs(configs);
    let disabled = call(runtime, fixture.generation, request("echo", None, 1))
        .await
        .unwrap_err();
    assert_eq!(disabled.kind, ErrorKind::InvalidRequest);
    assert_eq!(
        disabled.message,
        "extension `ext` is not loaded or is disabled"
    );
    runtime.set_configs(BTreeMap::new());

    let missing_agent = call(runtime, fixture.generation, request("echo", None, 1))
        .await
        .unwrap_err();
    assert_eq!(missing_agent.kind, ErrorKind::Internal);
    assert_eq!(
        missing_agent.message,
        "nested tool execution has no active agent"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn nested_sink_marks_cancelled_execution_as_cancelled() {
    let fixture = default_fixture();
    let runtime = fixture.runtime.clone();
    let started = Arc::new(AtomicBool::new(false));
    install_agent(
        &fixture,
        Arc::new(BlockingTool {
            started: started.clone(),
        }) as Arc<dyn Tool>,
        ToolOrigin::extension("ext"),
    );

    let cancel = CancellationToken::new();
    let mut request = request("blocking", Some("outer"), 1);
    request.cancel = cancel.clone();
    let generation = fixture.generation;
    let task_runtime = runtime.clone();
    let handle =
        tokio::spawn(async move { task_runtime.execute_tool("ext", generation, request).await });

    tokio::time::timeout(Duration::from_secs(5), async {
        while !started.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("blocking tool did not start");
    cancel.cancel();

    let error = tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("nested call did not observe cancellation")
        .unwrap()
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Cancelled);

    let records = runtime.nested_tool_records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].status, NestedToolStatus::Cancelled);
    assert!(records[0].is_error);
    assert_eq!(records[0].origin, Some(ToolOrigin::extension("ext")));
}

#[tokio::test]
async fn nested_sink_generates_unique_call_ids_and_bounds_records() {
    let fixture = default_fixture();
    let runtime = &fixture.runtime;
    install_agent(
        &fixture,
        Arc::new(EchoTool) as Arc<dyn Tool>,
        ToolOrigin::extension("ext"),
    );

    let mut seen = std::collections::HashSet::new();
    for value in 0..70 {
        let mut req = request("echo", Some("outer"), 1);
        req.arguments = json!({"value": value});
        call(runtime, fixture.generation, req).await.unwrap();
        let records = runtime.nested_tool_records();
        let latest = records.last().unwrap();
        assert_eq!(latest.tool_name, "echo");
        assert_eq!(latest.depth, 1);
        assert!(seen.insert(latest.call_id.clone()), "duplicate call id");
    }
    assert_eq!(seen.len(), 70);
    let records = runtime.nested_tool_records();
    assert_eq!(records.len(), 64);
    assert!(records.windows(2).all(|pair| pair[0].seq < pair[1].seq));
}
