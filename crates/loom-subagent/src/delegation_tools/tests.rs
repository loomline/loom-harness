use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use loom_core::{CancellationToken, ErrorKind, LoomError, Tool, ToolContext};
use serde_json::json;

use crate::TaskSpawner;
use crate::contracts::{
    ChildSessionHandle, ChildSessionLauncher, ChildSessionMode, ChildSessionSpec,
};
use crate::definition::{SubagentDefinition, SubagentRegistry};
use crate::runner::{ChildAgentRunner, ChildRunResult, ChildRunSpec, SubagentProgress};
use crate::runtime::{SubagentLimits, SubagentRuntime};

use super::{DelegateTool, RuntimeSubagentToolHost, StopSubagentTool, SubagentToolHost};

struct ThreadSpawner;
impl TaskSpawner for ThreadSpawner {
    fn spawn(&self, future: futures::future::BoxFuture<'static, ()>) {
        std::thread::spawn(move || {
            futures::executor::block_on(future);
        });
    }
}

struct SeqLauncher(AtomicUsize);
#[async_trait]
impl ChildSessionLauncher for SeqLauncher {
    async fn spawn_child(&self, spec: ChildSessionSpec) -> Result<ChildSessionHandle, LoomError> {
        let n = self.0.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(ChildSessionHandle {
            child_session_id: format!("c-{n}"),
            mode: spec.mode,
        })
    }
}

struct VerboseOrBlockedRunner {
    block: bool,
}

#[async_trait]
impl ChildAgentRunner for VerboseOrBlockedRunner {
    async fn run_child(
        &self,
        _spec: ChildRunSpec,
        cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        if self.block {
            cancel.cancelled().await;
            return Err(LoomError::cancel());
        }
        Ok(ChildRunResult::new("x".repeat(4000)))
    }
}

#[test]
fn foreground_delegate_respects_manifest_return_budget() {
    let runtime = Arc::new(SubagentRuntime::new(SubagentLimits::new(2, 4)));
    let mut reg = SubagentRegistry::new();
    reg.register(SubagentDefinition::named("worker")).unwrap();
    let host = Arc::new(RuntimeSubagentToolHost::new(
        runtime,
        Arc::new(SeqLauncher(AtomicUsize::new(0))),
        Arc::new(VerboseOrBlockedRunner { block: false }),
        reg,
        "root",
        Arc::new(|_| {}),
    ));
    let tool = DelegateTool::new(host);
    let result = futures::executor::block_on(tool.execute(
        json!({"prompt": "work", "subagent": "worker", "return_budget": 300}),
        ToolContext::default(),
    ));
    assert!(!result.is_error, "{result:?}");
    let text = match result.content.first() {
        Some(loom_core::ContentBlock::Text { text }) => text.as_str(),
        other => panic!("unexpected {other:?}"),
    };
    assert!(
        text.chars().count() <= 300,
        "expected <= 300 chars, got {}: {text}",
        text.chars().count()
    );
}

#[test]
fn delegate_requires_explicit_subagent_name() {
    let runtime = Arc::new(SubagentRuntime::new(SubagentLimits::new(2, 4)));
    let mut reg = SubagentRegistry::new();
    reg.register(SubagentDefinition::named("worker")).unwrap();
    let host = Arc::new(RuntimeSubagentToolHost::new(
        runtime,
        Arc::new(SeqLauncher(AtomicUsize::new(0))),
        Arc::new(VerboseOrBlockedRunner { block: false }),
        reg,
        "root",
        Arc::new(|_| {}),
    ));
    let tool = DelegateTool::new(host);
    let params = tool.parameters();
    let required = params["required"].as_array().unwrap();
    assert!(required.iter().any(|v| v == "subagent"));

    let missing = futures::executor::block_on(
        tool.execute(json!({"prompt": "work"}), ToolContext::default()),
    );
    assert!(missing.is_error);

    let empty = futures::executor::block_on(tool.execute(
        json!({"prompt": "work", "subagent": "   "}),
        ToolContext::default(),
    ));
    assert!(empty.is_error);
}

#[test]
fn sibling_cannot_message_or_stop_other_sibling() {
    let runtime = Arc::new(SubagentRuntime::with_spawner(
        SubagentLimits::new(4, 4).with_max_depth(2),
        Arc::new(ThreadSpawner),
    ));
    let mut reg = SubagentRegistry::new();
    reg.register(SubagentDefinition::named("worker")).unwrap();
    let host = Arc::new(RuntimeSubagentToolHost::new(
        runtime.clone(),
        Arc::new(SeqLauncher(AtomicUsize::new(0))),
        Arc::new(VerboseOrBlockedRunner { block: true }),
        reg,
        "root",
        Arc::new(|_| {}),
    ));
    let spec_a = ChildSessionSpec::new("root", ChildSessionMode::Fresh)
        .with_definition(SubagentDefinition::named("worker"))
        .with_depth(1);
    let handle_a =
        futures::executor::block_on(host.delegate_background(spec_a, "a", None)).unwrap();
    let err = futures::executor::block_on(host.send_message(
        "sibling-b",
        &handle_a.child_session_id,
        "hi",
        false,
    ))
    .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Permission);
    let err =
        futures::executor::block_on(host.stop_subtree("sibling-b", &handle_a.child_session_id))
            .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Permission);
    let stopped =
        futures::executor::block_on(host.stop_subtree("root", &handle_a.child_session_id)).unwrap();
    assert_eq!(stopped, vec![handle_a.child_session_id]);
    runtime.shutdown();
}

#[test]
fn stop_subagent_tool_schema_defaults_to_kill_and_supports_interrupt() {
    let runtime = Arc::new(SubagentRuntime::with_spawner(
        SubagentLimits::new(4, 4).with_max_depth(2),
        Arc::new(ThreadSpawner),
    ));
    let mut reg = SubagentRegistry::new();
    reg.register(SubagentDefinition::named("worker")).unwrap();
    let host = Arc::new(RuntimeSubagentToolHost::new(
        runtime.clone(),
        Arc::new(SeqLauncher(AtomicUsize::new(0))),
        Arc::new(VerboseOrBlockedRunner { block: true }),
        reg,
        "root",
        Arc::new(|_| {}),
    ));
    let tool = StopSubagentTool::new(host.clone());
    let schema = tool.parameters();
    assert_eq!(schema["properties"]["mode"]["default"], "kill");
    assert_eq!(
        schema["properties"]["mode"]["enum"],
        json!(["kill", "interrupt"])
    );
    let spec = ChildSessionSpec::new("root", ChildSessionMode::Fresh)
        .with_definition(SubagentDefinition::named("worker"))
        .with_depth(1);
    let handle = futures::executor::block_on(host.delegate_background(spec, "a", None)).unwrap();
    let result = futures::executor::block_on(tool.execute(
        json!({"child_session_id": handle.child_session_id, "mode": "interrupt"}),
        ToolContext::default(),
    ));
    assert!(!result.is_error, "{result:?}");
    assert_eq!(
        runtime
            .child_status(&handle.child_session_id)
            .unwrap()
            .state,
        crate::contracts::ChildState::Interrupted
    );
    runtime.shutdown();
}
