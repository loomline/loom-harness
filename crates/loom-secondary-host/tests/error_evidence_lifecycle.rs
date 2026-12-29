mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use loom_core::{
    AgentEndReason, CancellationToken, ContentBlock, ErrorKind, Message, ModelEvent, Role,
    StopReason, Tool, ToolContext, ToolResult,
};
use loom_runtime::{ERROR_EVIDENCE_KIND, ErrorEvidenceConfig, RuntimeHooks};
use loom_testing::ScriptedProvider;
use serde_json::{Value, json};
use support::{HostEnv, host_config};

struct SequenceTool {
    name: &'static str,
    calls: AtomicUsize,
}

#[async_trait]
impl Tool for SequenceTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "fails on first call, succeeds thereafter"
    }

    fn parameters(&self) -> Value {
        json!({ "type": "object" })
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        let idx = self.calls.fetch_add(1, Ordering::SeqCst);
        if idx == 0 {
            ToolResult::error_kind(ErrorKind::ToolError, "ENOENT temporary missing file")
        } else {
            ToolResult::text("recovered ok")
        }
    }
}

fn call_tool(id: &str, name: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message {
        role: Role::Assistant,
        content: vec![ContentBlock::tool_call(id, name, json!({}))],
        stop_reason: Some(StopReason::ToolUse),
        usage: None,
        provider: None,
        model: None,
        provenance: None,
    })]
}

fn has_error_evidence(request: &loom_core::ModelRequest) -> bool {
    request.ephemeral_tail.iter().any(|m| {
        m.provenance
            .as_ref()
            .is_some_and(|p| p.kind == ERROR_EVIDENCE_KIND)
    })
}

#[tokio::test]
async fn secondary_host_error_evidence_tracks_only_trailing_tool_batch_and_is_disableable() {
    let env = HostEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![
        // Turn 1, step 1: invoke tool -> fails
        call_tool("c1", "probe"),
        // Turn 1, step 2 (sees error_evidence): invoke tool -> succeeds
        call_tool("c2", "probe"),
        // Turn 1, step 3 (error_evidence cleared): final assistant answer
        vec![ModelEvent::Message(Message::assistant_text("all good"))],
        // Turn 2: new user message (error_evidence stays absent)
        vec![ModelEvent::Message(Message::assistant_text("turn 2 ok"))],
    ]));
    let hooks = RuntimeHooks::new()
        .with_tool(Arc::new(SequenceTool {
            name: "probe",
            calls: AtomicUsize::new(0),
        }))
        .with_error_evidence(ErrorEvidenceConfig::default().with_retain_turns(4));
    let mut session = env.start(
        host_config("host-model", Some("bypass")),
        "host-model",
        Some(provider.clone()),
        env.options(),
        hooks,
    );

    let r1 = session
        .run_turn("turn 1", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(r1, AgentEndReason::Completed);

    let r2 = session
        .run_turn("turn 2", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(r2, AgentEndReason::Completed);

    let reqs = provider.requests();
    assert_eq!(reqs.len(), 4);
    assert!(
        !has_error_evidence(&reqs[0]),
        "initial request has no error"
    );
    assert!(
        has_error_evidence(&reqs[1]),
        "request immediately after ToolErr must include error_evidence"
    );
    assert!(
        !has_error_evidence(&reqs[2]),
        "error_evidence must clear immediately once next ToolOk completes"
    );
    assert!(
        !has_error_evidence(&reqs[3]),
        "error_evidence must remain absent on Turn 2"
    );

    // Secondary host can completely disable error_evidence without coding-agent.
    let disabled_provider = Arc::new(ScriptedProvider::new(vec![
        call_tool("d1", "probe"),
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let disabled_hooks = RuntimeHooks::new()
        .with_tool(Arc::new(SequenceTool {
            name: "probe",
            calls: AtomicUsize::new(0),
        }))
        .without_error_evidence();
    let mut disabled_session = env.start(
        host_config("host-model", Some("bypass")),
        "host-model",
        Some(disabled_provider.clone()),
        env.options(),
        disabled_hooks,
    );
    let rd = disabled_session
        .run_turn("disabled", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(rd, AgentEndReason::Completed);
    let d_reqs = disabled_provider.requests();
    assert_eq!(d_reqs.len(), 2);
    assert!(!has_error_evidence(&d_reqs[1]));
}
