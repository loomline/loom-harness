//! Full-chain secondary-host proof without `loom-coding-agent`:
//! - Enabling, replacing, and disabling `ObservabilitySink` +
//!   `DiagnosticSnapshot` on `RuntimeSession`.
//! - Secret/lease redaction across `ContextSummary`, `Middleware`,
//!   `ApprovalAudit`, and `HookAudit` records.
//! - Composing multi-client embedded app-server, detached background tasks
//!   (`loom-tasks`), subagent delegation (`loom-subagent`), and unified
//!   observability in one harness-only host.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::future::BoxFuture;
use loom_core::{
    AgentEndReason, CancellationToken, ContentBlock, Hook, LoomError, Message, ModelEvent,
    ModelProvider, ObservabilityRecord, ObservabilitySink, PermissionDecision, Role, StopReason,
    Tool, ToolCallPayload, ToolContext, ToolGate, ToolResult,
};
use loom_embed::{
    EmbeddingBuilder, InMemoryObservabilitySink, JsonlObservabilitySink, ModelCapabilities,
    ModelCatalog, ModelInfo, RuntimeConfig, RuntimeHooks, RuntimeSession, SessionOptions,
    SessionOwnershipRegistry, SessionPaths,
};
use loom_providers::Modality;
use loom_runtime::{PermissionOverlayFn, catalog::fallback_model_info};
use loom_session::SessionStore;
use loom_subagent::{
    ChildAgentRunner, ChildReturnEnvelope, ChildRunResult, ChildRunSpec, ChildSessionHandle,
    ChildSessionLauncher, ChildSessionSpec, DelegateTool, RuntimeSubagentToolHost,
    SubagentDefinition, SubagentLimits, SubagentProgress, SubagentRegistry, SubagentRuntime,
    TaskSpawner as SubagentTaskSpawner,
};
use loom_tasks::{
    LaunchAuthorityDescriptor, RunningTask, TaskBackend, TaskCancelReason, TaskClocks, TaskId,
    TaskNotifications, TaskOutcome, TaskOutputSink, TaskRegistry, TaskSpec,
};
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::sync::Notify;

struct RecordingCustomSink {
    records: Arc<Mutex<Vec<ObservabilityRecord>>>,
}

impl ObservabilitySink for RecordingCustomSink {
    fn record(&self, record: ObservabilityRecord) {
        self.records.lock().unwrap().push(record);
    }
}

struct SecretReasonHook;

#[async_trait]
impl Hook for SecretReasonHook {
    async fn before_tool_call(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        call: &mut ToolCallPayload,
    ) -> Result<ToolGate, LoomError> {
        if call.tool_name == "guarded_fetch" {
            return Ok(ToolGate::DenyToModel {
                reason: "blocked api_key=super-secret-value Bearer secret-bearer-tok call_lease=lease-raw-99".to_string(),
            });
        }
        Ok(ToolGate::Allow)
    }
}

struct SampleTool {
    name: &'static str,
}

#[async_trait]
impl Tool for SampleTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "Secondary-host sample tool"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {"note": {"type": "string"}}})
    }

    async fn execute(&self, args: Value, _ctx: ToolContext) -> ToolResult {
        let note = args.get("note").and_then(Value::as_str).unwrap_or("ok");
        ToolResult::text(format!("done:{note}"))
    }
}

struct TokioSubagentSpawner;

impl SubagentTaskSpawner for TokioSubagentSpawner {
    fn spawn(&self, future: BoxFuture<'static, ()>) {
        tokio::spawn(future);
    }
}

struct FakeLauncher;

#[async_trait]
impl ChildSessionLauncher for FakeLauncher {
    async fn spawn_child(&self, spec: ChildSessionSpec) -> Result<ChildSessionHandle, LoomError> {
        Ok(ChildSessionHandle {
            child_session_id: "obs-child-1".to_string(),
            mode: spec.mode,
        })
    }
}

struct FakeRunner;

#[async_trait]
impl ChildAgentRunner for FakeRunner {
    async fn run_child(
        &self,
        spec: ChildRunSpec,
        _cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        let env = ChildReturnEnvelope::from_plain_text(&spec.child_session_id, "child finished");
        Ok(ChildRunResult::new("child finished").with_envelope(env))
    }
}

struct PendingTask {
    outcome: Arc<Mutex<Option<TaskOutcome>>>,
    done: Arc<Notify>,
}

impl RunningTask for PendingTask {
    fn wait(&self) -> BoxFuture<'static, Result<TaskOutcome, LoomError>> {
        let outcome = Arc::clone(&self.outcome);
        let done = Arc::clone(&self.done);
        Box::pin(async move {
            loop {
                let notified = done.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if let Some(value) = outcome.lock().unwrap().clone() {
                    return Ok(value);
                }
                notified.await;
            }
        })
    }

    fn stop(&self) -> BoxFuture<'static, Result<(), LoomError>> {
        let outcome = Arc::clone(&self.outcome);
        let done = Arc::clone(&self.done);
        Box::pin(async move {
            let mut slot = outcome.lock().unwrap();
            if slot.is_none() {
                *slot = Some(TaskOutcome::Cancelled(TaskCancelReason::Requested));
                done.notify_waiters();
            }
            Ok(())
        })
    }
}

struct PendingBackend;

impl TaskBackend for PendingBackend {
    fn spawn(
        &self,
        _spec: TaskSpec,
        _cancel: CancellationToken,
        _output: TaskOutputSink,
    ) -> BoxFuture<'static, Result<Box<dyn RunningTask>, LoomError>> {
        Box::pin(async {
            Ok(Box::new(PendingTask {
                outcome: Arc::new(Mutex::new(None)),
                done: Arc::new(Notify::new()),
            }) as Box<dyn RunningTask>)
        })
    }
}

fn resolved_model(id: &str) -> loom_runtime::ResolvedModel {
    loom_runtime::ResolvedModel {
        model: id.to_string(),
        provider: "stub".to_string(),
        base_url: None,
        params: loom_core::ModelParams::default(),
        info: fallback_model_info(id, "stub"),
    }
}

fn tool_call_reply(id: &str, name: &str, args: Value) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message {
        provenance: None,
        provider: None,
        model: None,
        role: Role::Assistant,
        content: vec![ContentBlock::tool_call(id, name, args)],
        stop_reason: Some(StopReason::ToolUse),
        usage: None,
    })]
}

fn text_reply(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant_text(text))]
}

fn runtime_config() -> RuntimeConfig {
    RuntimeConfig {
        model: Some("obs-model".to_string()),
        provider: Some("stub".to_string()),
        ..RuntimeConfig::default()
    }
}

fn model_catalog(model: &str) -> ModelCatalog {
    let mut catalog = ModelCatalog::new();
    catalog.insert(ModelInfo::new(
        model,
        "stub",
        ModelCapabilities {
            context_window: 32_000,
            max_output_tokens: 2_048,
            input_modalities: vec![Modality::Text],
            output_modalities: vec![Modality::Text],
            tool_call: true,
            reasoning: false,
            prompt_caching: false,
            structured_output: Default::default(),
            pricing: None,
            ..Default::default()
        },
    ));
    catalog
}

#[tokio::test]
async fn enable_replace_and_disable_observability_sink_with_redaction() {
    let dir = tempdir().unwrap();
    let paths = SessionPaths::new(dir.path(), ".sec-obs");
    let store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let blobs: Arc<dyn loom_artifacts::BlobStore> = Arc::new(MemoryBlobStore::new());

    // 1. Enabled with InMemoryObservabilitySink + JsonlObservabilitySink proof.
    let mem_sink = Arc::new(InMemoryObservabilitySink::new());
    let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![
        tool_call_reply("c1", "allowed_op", json!({"note": "ok"})),
        tool_call_reply("c2", "guarded_fetch", json!({"note": "secret"})),
        text_reply("turn one complete"),
        text_reply("turn two complete"),
    ]));
    let mut hooks = RuntimeHooks::default();
    hooks
        .tools
        .base_tools
        .push(Arc::new(SampleTool { name: "allowed_op" }));
    hooks.tools.base_tools.push(Arc::new(SampleTool {
        name: "guarded_fetch",
    }));
    hooks.hooks.add(Arc::new(SecretReasonHook));
    hooks = hooks.with_permission_overlay(Arc::new(PermissionOverlayFn::new(
        |_req: &loom_core::PermissionRequest, _base, _has_rule| PermissionDecision::Allow,
    )));

    let options = SessionOptions::new()
        .with_session_store(Arc::clone(&store))
        .with_blob_store(Arc::clone(&blobs))
        .with_observability_sink(Arc::clone(&mem_sink) as Arc<dyn ObservabilitySink>)
        .without_extensions();

    let mut session = RuntimeSession::new(
        paths.clone(),
        runtime_config(),
        resolved_model("obs-model"),
        Some(provider),
        options,
        hooks,
    )
    .unwrap();

    let reason = session
        .run_turn("exercise tools", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);

    let records = mem_sink.records();
    assert!(
        records
            .iter()
            .any(|r| matches!(r, ObservabilityRecord::ContextSummary { .. })),
        "expected ContextSummary record, got {records:?}"
    );
    assert!(
        records
            .iter()
            .any(|r| matches!(r, ObservabilityRecord::Middleware(_))),
        "expected Middleware record, got {records:?}"
    );
    assert!(
        records
            .iter()
            .any(|r| matches!(r, ObservabilityRecord::ApprovalAudit(_))),
        "expected ApprovalAudit record, got {records:?}"
    );
    assert!(
        records
            .iter()
            .any(|r| matches!(r, ObservabilityRecord::HookAudit(_))),
        "expected HookAudit record, got {records:?}"
    );

    let serialized = serde_json::to_string(&records).unwrap();
    assert!(!serialized.contains("super-secret-value"), "{serialized}");
    assert!(!serialized.contains("secret-bearer-tok"), "{serialized}");
    assert!(!serialized.contains("lease-raw-99"), "{serialized}");

    let snapshot = session.diagnostic_snapshot();
    assert!(snapshot.context_report.is_some());
    assert!(snapshot.middleware_report.is_some());
    assert!(snapshot.hook_summary.is_some());
    assert!(snapshot.commit_seq.as_u64() > 0);
    assert_eq!(snapshot.active_background_tasks, 0);

    // 2. JSONL sink writes redacted records cleanly.
    let jsonl_path = dir.path().join("obs.jsonl");
    let jsonl_sink = Arc::new(JsonlObservabilitySink::new(&jsonl_path).unwrap());
    for rec in &records {
        jsonl_sink.record(rec.clone());
    }
    let jsonl_text = std::fs::read_to_string(&jsonl_path).unwrap();
    assert_eq!(jsonl_text.lines().count(), records.len());
    assert!(!jsonl_text.contains("super-secret-value"));
    assert!(!jsonl_text.contains("lease-raw-99"));

    // 3. Replace with custom host sink; new turn routes only to replacement sink.
    let custom_records = Arc::new(Mutex::new(Vec::new()));
    let custom_sink = Arc::new(RecordingCustomSink {
        records: Arc::clone(&custom_records),
    });
    let prev_mem_count = mem_sink.len();
    session.set_observability_sink(Some(custom_sink));
    let reason2 = session
        .run_turn("second turn", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason2, AgentEndReason::Completed);
    assert_eq!(mem_sink.len(), prev_mem_count);
    assert!(!custom_records.lock().unwrap().is_empty());

    // 4. Disable completely: no sink, no files created, turn succeeds cleanly.
    let disabled_dir = tempdir().unwrap();
    let disabled_paths = SessionPaths::new(disabled_dir.path(), ".sec-disabled");
    let disabled_provider: Arc<dyn ModelProvider> =
        Arc::new(ScriptedProvider::new(vec![text_reply("quiet ok")]));
    let disabled_options = SessionOptions::new()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .without_observability_sink()
        .without_extensions();
    let mut disabled_session = RuntimeSession::new(
        disabled_paths,
        runtime_config(),
        resolved_model("obs-model"),
        Some(disabled_provider),
        disabled_options,
        RuntimeHooks::default(),
    )
    .unwrap();
    let disabled_reason = disabled_session
        .run_turn("quiet", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(disabled_reason, AgentEndReason::Completed);
    assert!(disabled_session.services().observability_sink().is_none());
    assert!(
        std::fs::read_dir(disabled_dir.path())
            .unwrap()
            .next()
            .is_none()
    );
}

#[tokio::test]
async fn full_chain_server_tasks_subagents_and_observability_compose() {
    let dir = tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let blobs: Arc<dyn loom_artifacts::BlobStore> = Arc::new(MemoryBlobStore::new());
    let ownership = Arc::new(SessionOwnershipRegistry::new());
    let sink = Arc::new(InMemoryObservabilitySink::new());

    // Configure detached background task registry with one active task.
    let notifications = TaskNotifications::new(Arc::clone(&store)).with_blob_store(blobs.clone());
    let task_registry = Arc::new(
        TaskRegistry::new(Arc::new(PendingBackend))
            .with_notifications(notifications.clone())
            .with_clocks(TaskClocks {
                spawn_yield_ms: 50,
                default_wait_ms: 50,
                ..TaskClocks::default()
            }),
    );

    // Configure subagent runtime cleanly with zero coding-agent assumptions.
    let mut sub_registry = SubagentRegistry::new();
    sub_registry
        .register(SubagentDefinition::named("researcher"))
        .unwrap();
    let sub_runtime = Arc::new(SubagentRuntime::with_spawner(
        SubagentLimits::new(2, 5),
        Arc::new(TokioSubagentSpawner),
    ));
    let sub_host = Arc::new(RuntimeSubagentToolHost::new(
        sub_runtime,
        Arc::new(FakeLauncher),
        Arc::new(FakeRunner),
        sub_registry,
        "parent-s",
        Arc::new(|_| {}),
    ));
    let delegate_tool = DelegateTool::new(sub_host);
    let sub_res = delegate_tool
        .execute(
            json!({"prompt": "check invariants", "subagent": "researcher"}),
            ToolContext::new("sub-c1", "delegate", CancellationToken::new()),
        )
        .await;
    assert!(!sub_res.is_error, "subagent delegate failed: {sub_res:?}");

    let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![text_reply(
        "full-chain composed ok",
    )]));

    let builder = EmbeddingBuilder::new(dir.path())
        .with_state_dir_name(".sec-chain")
        .with_config(runtime_config())
        .with_model_catalog(model_catalog("obs-model"))
        .with_provider(provider)
        .with_session_store(Arc::clone(&store))
        .with_blob_store(Arc::clone(&blobs))
        .with_ownership(ownership)
        .with_task_registry(Arc::clone(&task_registry))
        .with_observability_sink(Arc::clone(&sink) as Arc<dyn ObservabilitySink>)
        .without_extensions();

    let mut embedded = builder.build_session().expect("build embedded session");
    let sid = embedded.session().session_id().to_string();
    notifications.set_store(embedded.session().store());
    notifications.set_owner(sid.clone());

    // Spawn a detached background task bound to this session.
    let spec = TaskSpec::new(
        &sid,
        "background_check",
        "pending check",
        json!({"target": "alpha"}),
        LaunchAuthorityDescriptor::new(&sid, "secondary_tool", "d1", 1),
    )
    .with_id(TaskId::new("chain-task-1"));
    let _task = task_registry.spawn(spec).await.expect("spawn task");

    let snap_busy = embedded.session().diagnostic_snapshot();
    assert_eq!(snap_busy.active_background_tasks, 1);
    assert!(!embedded.session().is_session_idle());

    let reason = embedded
        .session_mut()
        .run_turn("hello chain", CancellationToken::new(), &mut |_| {})
        .await
        .expect("run turn");
    assert_eq!(reason, AgentEndReason::Completed);

    let snap_after = embedded.session().diagnostic_snapshot();
    assert!(snap_after.context_report.is_some());
    assert!(snap_after.middleware_report.is_some());
    assert!(snap_after.hook_summary.is_some());
    assert!(snap_after.commit_seq.as_u64() > 0);
    assert_eq!(snap_after.active_background_tasks, 1);

    // Stop the task and verify diagnostic snapshot returns to zero active tasks.
    task_registry.shutdown_session(&sid);
    tokio::time::sleep(Duration::from_millis(20)).await;
    let snap_idle = embedded.session().diagnostic_snapshot();
    assert_eq!(snap_idle.active_background_tasks, 0);
    assert!(embedded.session().is_session_idle());

    // Observability sink collected ContextSummary and Middleware records cleanly.
    let collected = sink.records();
    assert!(
        collected
            .iter()
            .any(|r| matches!(r, ObservabilityRecord::ContextSummary { .. }))
    );
    assert!(
        collected
            .iter()
            .any(|r| matches!(r, ObservabilityRecord::Middleware(_)))
    );
}
