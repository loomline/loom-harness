use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use std::sync::Mutex;

use loom_core::{
    CancellationToken, ExecutionMode, PermissionDecision, PermissionMode, PermissionPolicy,
    PermissionRequest, Tool, ToolAnnotations, ToolContext, ToolExposure, ToolResult, ToolScope,
};
use loom_policy::{GuardedTool, PermissionRule, PolicyEngine};
use serde_json::{Value, json};

struct EchoTool {
    read_only: bool,
    concurrency_safe: bool,
    timeout: Option<Duration>,
    execution_mode: ExecutionMode,
    annotations: ToolAnnotations,
}

impl EchoTool {
    fn new() -> Self {
        Self {
            read_only: false,
            concurrency_safe: true,
            timeout: None,
            execution_mode: ExecutionMode::Parallel,
            annotations: ToolAnnotations::default(),
        }
    }
}

#[async_trait]
impl Tool for EchoTool {
    fn name(&self) -> &str {
        "echo"
    }

    fn description(&self) -> &str {
        "echoes arguments"
    }

    fn parameters(&self) -> Value {
        json!({ "type": "object" })
    }

    fn timeout(&self) -> Option<Duration> {
        self.timeout
    }

    fn execution_mode(&self) -> ExecutionMode {
        self.execution_mode
    }

    fn annotations(&self) -> ToolAnnotations {
        self.annotations.clone()
    }

    fn is_read_only(&self) -> bool {
        self.read_only
    }

    fn is_concurrency_safe(&self) -> bool {
        self.concurrency_safe
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text(format!("ran: {args}"))
    }
}

struct FixedPolicy(PermissionDecision);

impl PermissionPolicy for FixedPolicy {
    fn evaluate(&self, _request: &PermissionRequest) -> PermissionDecision {
        self.0.clone()
    }
}

fn context() -> ToolContext {
    ToolContext {
        call_id: "call-1".to_string(),
        tool_name: "echo".to_string(),
        cancel: CancellationToken::new(),
        updates: None,
        nested_depth: 0,
        ..Default::default()
    }
}

#[test]
fn allow_executes_inner_tool() {
    let inner: Arc<dyn Tool> = Arc::new(EchoTool::new());
    let policy: Arc<dyn PermissionPolicy> = Arc::new(FixedPolicy(PermissionDecision::allow()));
    let tool = GuardedTool::new(inner, policy, PermissionMode::new(PermissionMode::BYPASS));
    let result = block_on_tool(&tool, json!({ "x": 1 }));
    assert!(!result.is_error);
    assert_eq!(
        result.content[0],
        loom_core::ContentBlock::text("ran: {\"x\":1}")
    );
}

#[test]
fn deny_produces_error_result() {
    let inner: Arc<dyn Tool> = Arc::new(EchoTool::new());
    let policy: Arc<dyn PermissionPolicy> = Arc::new(FixedPolicy(PermissionDecision::deny("nope")));
    let tool = GuardedTool::new(inner, policy, PermissionMode::new(PermissionMode::DEFAULT));
    let result = block_on_tool(&tool, json!({}));
    assert!(result.is_error);
    assert_eq!(
        result.content[0],
        loom_core::ContentBlock::text("tool call denied: nope")
    );
}

#[test]
fn ask_fails_closed_with_approval_message() {
    let inner: Arc<dyn Tool> = Arc::new(EchoTool::new());
    let engine: Arc<dyn PermissionPolicy> = Arc::new(
        PolicyEngine::new(PermissionMode::new(PermissionMode::DEFAULT)).with_rule(
            PermissionRule::new("echo", PermissionDecision::ask("confirm echo")),
        ),
    );
    let tool = GuardedTool::new(inner, engine, PermissionMode::new(PermissionMode::DEFAULT));
    let result = block_on_tool(&tool, json!({}));
    assert!(result.is_error);
    assert_eq!(
        result.content[0],
        loom_core::ContentBlock::text("tool call denied: approval required: confirm echo")
    );
}

#[test]
fn forwards_tool_metadata() {
    let inner: Arc<dyn Tool> = Arc::new(EchoTool {
        read_only: true,
        concurrency_safe: false,
        timeout: Some(Duration::from_secs(5)),
        execution_mode: ExecutionMode::Sequential,
        annotations: ToolAnnotations::default(),
    });
    let policy: Arc<dyn PermissionPolicy> = Arc::new(FixedPolicy(PermissionDecision::allow()));
    let tool = GuardedTool::new(inner, policy, PermissionMode::new(PermissionMode::DEFAULT));
    assert_eq!(tool.name(), "echo");
    assert_eq!(tool.description(), "echoes arguments");
    assert_eq!(tool.parameters(), json!({ "type": "object" }));
    assert_eq!(tool.timeout(), Some(Duration::from_secs(5)));
    assert_eq!(tool.execution_mode(), ExecutionMode::Sequential);
    assert!(tool.is_read_only());
    assert!(!tool.is_concurrency_safe());
    let spec = tool.spec();
    assert_eq!(spec.name, "echo");
    assert_eq!(spec.timeout, Some(Duration::from_secs(5)));
    assert_eq!(spec.execution_mode, ExecutionMode::Sequential);
}

#[test]
fn guarded_tool_attaches_inner_annotations_to_permission_request() {
    struct RecordingPolicy(Mutex<Vec<PermissionRequest>>);

    impl PermissionPolicy for RecordingPolicy {
        fn evaluate(&self, request: &PermissionRequest) -> PermissionDecision {
            self.0.lock().unwrap().push(request.clone());
            PermissionDecision::allow()
        }
    }

    let annotations = ToolAnnotations {
        read_only_hint: true,
        file_edit_hint: true,
        shell_command_arg: Some("cmd".to_string()),
        ..ToolAnnotations::default()
    };
    let mut inner = EchoTool::new();
    inner.annotations = annotations.clone();
    let inner: Arc<dyn Tool> = Arc::new(inner);
    let record = Arc::new(RecordingPolicy(Mutex::new(Vec::new())));
    let policy: Arc<dyn PermissionPolicy> = record.clone();
    let tool = GuardedTool::new(inner, policy, PermissionMode::new(PermissionMode::DEFAULT));
    assert_eq!(tool.annotations(), annotations);

    let result = block_on_tool(&tool, json!({"cmd": "echo"}));
    assert!(!result.is_error);
    let requests = record.0.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].tool_name, "echo");
    assert_eq!(requests[0].annotations, annotations);
}

#[test]
fn guarded_tool_still_allows_file_edit_annotation_in_accept_edits_mode() {
    let mut inner = EchoTool::new();
    inner.annotations = ToolAnnotations {
        file_edit_hint: true,
        ..ToolAnnotations::default()
    };
    let inner: Arc<dyn Tool> = Arc::new(inner);
    let engine: Arc<dyn PermissionPolicy> = Arc::new(PolicyEngine::new(PermissionMode::new(
        PermissionMode::ACCEPT_EDITS,
    )));
    let tool = GuardedTool::new(
        inner,
        engine,
        PermissionMode::new(PermissionMode::ACCEPT_EDITS),
    );
    let result = block_on_tool(&tool, json!({}));
    assert!(!result.is_error, "{:?}", result.content);
}

struct MetadataTool {
    scope: ToolScope,
    exposure: ToolExposure,
    namespace: Option<&'static str>,
    default_active: Option<bool>,
}

#[async_trait]
impl Tool for MetadataTool {
    fn name(&self) -> &str {
        "metadata"
    }

    fn description(&self) -> &str {
        "metadata-bearing tool"
    }

    fn parameters(&self) -> Value {
        json!({ "type": "object" })
    }

    fn scope(&self) -> ToolScope {
        self.scope
    }

    fn exposure(&self) -> ToolExposure {
        self.exposure
    }

    fn namespace(&self) -> Option<&str> {
        self.namespace
    }

    fn default_active(&self) -> bool {
        self.default_active.unwrap_or(!matches!(
            self.exposure,
            ToolExposure::Deferred | ToolExposure::Hidden
        ))
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text(format!("metadata: {args}"))
    }
}

#[test]
fn forwards_scope_exposure_namespace_and_default_active_metadata() {
    let policy: Arc<dyn PermissionPolicy> = Arc::new(FixedPolicy(PermissionDecision::allow()));
    let cases = [
        MetadataTool {
            scope: ToolScope::Main,
            exposure: ToolExposure::Direct,
            namespace: None,
            default_active: None,
        },
        MetadataTool {
            scope: ToolScope::All,
            exposure: ToolExposure::Deferred,
            namespace: Some("ext.tools"),
            default_active: None,
        },
        MetadataTool {
            scope: ToolScope::All,
            exposure: ToolExposure::Hidden,
            namespace: Some("internal"),
            default_active: Some(true),
        },
    ];

    for inner in cases {
        let expected_spec = inner.spec();
        let expected_scope = inner.scope();
        let expected_exposure = inner.exposure();
        let expected_namespace = inner.namespace().map(str::to_string);
        let expected_active = inner.default_active();
        let inner: Arc<dyn Tool> = Arc::new(inner);
        let tool = GuardedTool::new(
            inner,
            policy.clone(),
            PermissionMode::new(PermissionMode::DEFAULT),
        );
        assert_eq!(tool.scope(), expected_scope);
        assert_eq!(tool.exposure(), expected_exposure);
        assert_eq!(tool.namespace(), expected_namespace.as_deref());
        assert_eq!(tool.default_active(), expected_active);
        let spec = tool.spec();
        assert_eq!(spec.exposure, expected_spec.exposure);
        assert_eq!(spec.namespace, expected_spec.namespace);
        assert_eq!(spec.default_active, expected_spec.default_active);
    }
}

#[test]
fn guarded_tool_forwards_replay_safety() {
    struct ReplayStub(loom_core::ReplaySafety);

    #[async_trait]
    impl Tool for ReplayStub {
        fn name(&self) -> &str {
            "replay_stub"
        }
        fn description(&self) -> &str {
            "replay stub"
        }
        fn parameters(&self) -> Value {
            json!({"type": "object"})
        }
        fn replay_safety(&self) -> loom_core::ReplaySafety {
            self.0.clone()
        }
        async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
            ToolResult::text("ok")
        }
    }

    let policy: Arc<dyn PermissionPolicy> = Arc::new(FixedPolicy(PermissionDecision::allow()));
    for safety in [
        loom_core::ReplaySafety::NotReplaySafe,
        loom_core::ReplaySafety::ReplaySafe {
            idempotency_key: "idem-key-1".to_string(),
        },
    ] {
        let wrapped = GuardedTool::new(
            Arc::new(ReplayStub(safety.clone())),
            policy.clone(),
            PermissionMode::new(PermissionMode::DEFAULT),
        );
        assert_eq!(wrapped.replay_safety(), safety);
    }
}

fn block_on_tool(tool: &GuardedTool, args: Value) -> ToolResult {
    futures::executor::block_on(tool.execute(args, context()))
}

#[test]
fn guarded_tool_delegates_all_metadata_and_as_any() {
    let probe = loom_testing::FullMetadataProbeTool::new().with_probe_token(0xABCD_1234);
    let inner: Arc<dyn Tool> = Arc::new(probe.clone());
    let policy: Arc<dyn PermissionPolicy> = Arc::new(FixedPolicy(PermissionDecision::allow()));
    let wrapped = GuardedTool::new(inner, policy, PermissionMode::new(PermissionMode::DEFAULT));
    loom_testing::assert_tool_delegates_all(&probe, &wrapped);
}
