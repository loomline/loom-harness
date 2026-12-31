use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;
use serde_json::{Value, json};

use loom_core::{
    Agent, AgentEndReason, AgentEvent, CancellationToken, ContentBlock, Message, ModelEvent,
    PermissionDecision, PermissionMode, PermissionPolicy, PermissionRequest, ResultCompactability,
    Tool, ToolAnnotations, ToolContext, ToolDefinition, ToolResult,
};
use loom_testing::ScriptedProvider;

struct AnnotatedTool {
    annotations: ToolAnnotations,
    executed: Arc<AtomicBool>,
}

#[async_trait]
impl Tool for AnnotatedTool {
    fn name(&self) -> &str {
        "save_file"
    }

    fn description(&self) -> &str {
        "saves a file"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    fn annotations(&self) -> ToolAnnotations {
        self.annotations.clone()
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        self.executed.store(true, Ordering::SeqCst);
        ToolResult::text("saved")
    }
}

struct RecordingPolicy {
    requests: Mutex<Vec<PermissionRequest>>,
}

impl RecordingPolicy {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
        })
    }

    fn requests(&self) -> Vec<PermissionRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl PermissionPolicy for RecordingPolicy {
    fn evaluate(&self, request: &PermissionRequest) -> PermissionDecision {
        self.requests.lock().unwrap().push(request.clone());
        PermissionDecision::allow()
    }
}

fn run_all(agent: &Agent, input: &str) -> Vec<AgentEvent> {
    let cancel = CancellationToken::new();
    block_on(
        agent
            .start(vec![], input, cancel)
            .unwrap()
            .0
            .collect::<Vec<_>>(),
    )
}

#[test]
fn tool_exec_attaches_tool_annotations_to_permission_request() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("call-1", "save_file", json!({"cmd": "hello"})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let annotations = ToolAnnotations {
        read_only_hint: true,
        file_edit_hint: true,
        shell_command_arg: Some("cmd".to_string()),
        ..ToolAnnotations::default()
    };
    let executed = Arc::new(AtomicBool::new(false));
    let tool = Arc::new(AnnotatedTool {
        annotations: annotations.clone(),
        executed: executed.clone(),
    });
    let policy = RecordingPolicy::new();
    let agent = Agent::builder(provider, "m")
        .tool(tool)
        .permission_mode(PermissionMode::from("default"))
        .permission_policy(policy.clone())
        .build();

    let events = run_all(&agent, "go");

    assert!(executed.load(Ordering::SeqCst));
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
    let requests = policy.requests();
    assert_eq!(requests.len(), 1);
    assert!(!requests[0].is_read_only);
    assert_eq!(requests[0].annotations, annotations);
}

#[test]
fn tool_annotations_new_fields_serde_round_trip() {
    let default = ToolAnnotations::default();
    assert!(!default.file_edit_hint);
    assert_eq!(default.shell_command_arg, None);
    assert_eq!(serde_json::to_value(&default).unwrap(), json!({}));

    let annotations = ToolAnnotations {
        file_edit_hint: true,
        shell_command_arg: Some("cmd".to_string()),
        ..ToolAnnotations::default()
    };
    let value = serde_json::to_value(&annotations).unwrap();
    assert_eq!(
        value,
        json!({"file_edit_hint": true, "shell_command_arg": "cmd"})
    );
    let round_trip: ToolAnnotations = serde_json::from_value(value).unwrap();
    assert_eq!(round_trip, annotations);

    let partial: ToolAnnotations = serde_json::from_value(json!({"read_only_hint": true})).unwrap();
    assert!(partial.read_only_hint);
    assert!(!partial.file_edit_hint);
    assert_eq!(partial.shell_command_arg, None);
}

#[test]
fn permission_request_new_defaults_annotations_and_with_annotations_round_trips() {
    let request = PermissionRequest::new(
        "call-1",
        "save_file",
        json!({"cmd": "hello"}),
        PermissionMode::from("default"),
        false,
    );
    assert_eq!(request.annotations, ToolAnnotations::default());

    let annotations = ToolAnnotations {
        file_edit_hint: true,
        shell_command_arg: Some("cmd".to_string()),
        ..ToolAnnotations::default()
    };
    let annotated = request.with_annotations(annotations.clone());
    assert_eq!(annotated.annotations, annotations);

    let encoded = serde_json::to_value(&annotated).unwrap();
    assert_eq!(
        encoded["annotations"],
        serde_json::to_value(&annotations).unwrap()
    );
    let decoded: PermissionRequest = serde_json::from_value(encoded).unwrap();
    assert_eq!(decoded, annotated);

    // Older payloads without annotations still deserialize to the default.
    let minimal: PermissionRequest = serde_json::from_value(json!({
        "call_id": "c",
        "tool_name": "save_file",
        "arguments": {},
        "mode": "default"
    }))
    .unwrap();
    assert_eq!(minimal.annotations, ToolAnnotations::default());
}

struct CompactabilityTool {
    read_only: bool,
    mode: ResultCompactability,
}

#[async_trait]
impl Tool for CompactabilityTool {
    fn name(&self) -> &str {
        "custom_probe"
    }

    fn description(&self) -> &str {
        "probes compactability"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations {
            read_only_hint: self.read_only,
            ..ToolAnnotations::default()
        }
    }

    fn result_compactability(&self) -> ResultCompactability {
        self.mode
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text("ok")
    }
}

#[test]
fn tool_result_compactability_populates_spec_and_never_leaks_to_definition() {
    let default_mutating = CompactabilityTool {
        read_only: false,
        mode: ResultCompactability::Default,
    }
    .spec();
    assert_eq!(
        default_mutating.result_compactability,
        ResultCompactability::Default
    );
    assert!(!default_mutating.is_result_compactable());

    let default_read_only = CompactabilityTool {
        read_only: true,
        mode: ResultCompactability::Default,
    }
    .spec();
    assert!(default_read_only.is_result_compactable());

    let forced_compactable = CompactabilityTool {
        read_only: false,
        mode: ResultCompactability::Compactable,
    }
    .spec();
    assert!(forced_compactable.is_result_compactable());

    let forced_protected = CompactabilityTool {
        read_only: true,
        mode: ResultCompactability::Protected,
    }
    .spec();
    assert!(!forced_protected.is_result_compactable());

    let definition = ToolDefinition::from(&forced_compactable);
    let wire = serde_json::to_value(&definition).unwrap();
    assert_eq!(
        wire,
        json!({
            "name": "custom_probe",
            "description": "probes compactability",
            "parameters": {"type": "object"}
        })
    );
}
