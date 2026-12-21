use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::{ExtensionEvent, Generation, JobInfo, JobStatus, ModelCompleteRequest, ModelJobStatus};
use loom_core::{
    ContentBlock, ErrorKind, LoomError, Message, ModelEvent, ModelParams, ModelProvider,
    ModelRequest, ModelStream, Usage,
};
use loom_testing::ScriptedProvider;
use serde_json::json;

use super::{
    append_custom, build_snapshot, default_fixture, fixture, job_records, session_entry_kinds,
};
use crate::extension_session::ExtensionRuntimeSettings;
use crate::extension_session::{ExtensionRuntime, ModelRuntimeContext};

struct PendingProvider;

impl ModelProvider for PendingProvider {
    fn name(&self) -> &str {
        "pending"
    }

    fn stream(&self, _request: ModelRequest) -> ModelStream {
        Box::pin(futures::stream::pending())
    }
}

fn request(purpose: &str) -> ModelCompleteRequest {
    ModelCompleteRequest {
        purpose: purpose.to_string(),
        system: Some("system prompt".to_string()),
        messages: vec![Message::user("complete this")],
        max_tokens: None,
        idempotency_key: None,
    }
}

fn assistant_with_usage(text: &str, usage: Usage) -> Message {
    Message {
        usage: Some(usage),
        ..Message::assistant_text(text)
    }
}

fn capture_events(runtime: &ExtensionRuntime) -> Arc<Mutex<Vec<ExtensionEvent>>> {
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    runtime.set_event_emitter(Some(Arc::new(move |event| {
        sink.lock().unwrap().push(event);
    })));
    events
}

async fn wait_events(
    events: &Arc<Mutex<Vec<ExtensionEvent>>>,
    expected: usize,
) -> Vec<ExtensionEvent> {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let len = events.lock().unwrap().len();
            if len >= expected {
                return events.lock().unwrap().clone();
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {expected} extension events"))
}

fn set_context(
    runtime: &ExtensionRuntime,
    provider: Arc<dyn ModelProvider>,
    params: ModelParams,
    max_output_tokens: Option<u32>,
) {
    runtime.set_model_context(Some(ModelRuntimeContext {
        provider,
        model: "test-model".to_string(),
        params,
        max_output_tokens,
    }));
}

#[tokio::test]
async fn completed_job_records_usage_budget_and_emits_event() {
    let fixture = default_fixture();
    let runtime = &fixture.runtime;
    let events = capture_events(runtime);
    let usage = Usage {
        input_tokens: 12,
        output_tokens: 8,
        budget_units: Some(3.5),
        ..Usage::default()
    };
    let message = assistant_with_usage("answer", usage);
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        message.clone(),
    )]]));
    let observed = Arc::new(Mutex::new(Vec::new()));
    let observer = observed.clone();
    runtime.set_usage_observer(Some(Arc::new(move |usage| {
        observer.lock().unwrap().push(*usage);
    })));
    let params = ModelParams {
        max_tokens: Some(200),
        temperature: Some(0.5),
        ..ModelParams::default()
    };
    set_context(
        runtime,
        provider.clone() as Arc<dyn ModelProvider>,
        params,
        Some(256),
    );
    let mut complete = request("summarize");
    complete.max_tokens = Some(64);
    let job_id = runtime
        .submit_model_complete("ext", fixture.generation, complete)
        .unwrap();
    assert_eq!(job_id, "job-1");

    let events = wait_events(&events, 1).await;
    assert_eq!(events.len(), 1);
    match &events[0] {
        ExtensionEvent::ModelComplete {
            job_id: id,
            purpose,
            status,
            result,
            error,
        } => {
            assert_eq!(id, "job-1");
            assert_eq!(purpose, "summarize");
            assert_eq!(*status, ModelJobStatus::Completed);
            assert_eq!(result.as_ref(), Some(&message));
            assert!(error.is_none());
        }
        other => panic!("unexpected event: {other:?}"),
    }
    assert_eq!(runtime.active_job_count(), 0);

    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    let sent = &requests[0];
    assert_eq!(sent.model, "test-model");
    assert_eq!(sent.system.as_deref(), Some("system prompt"));
    assert_eq!(sent.messages, vec![Message::user("complete this")]);
    assert!(sent.tools.is_empty());
    assert_eq!(sent.params.max_tokens, Some(64));
    assert_eq!(sent.params.temperature, Some(0.5));

    let entries = session_entry_kinds(&fixture);
    assert_eq!(entries.len(), 3);
    let usage_entries: Vec<_> = entries
        .iter()
        .filter_map(|entry| match entry {
            loom_session::EntryKind::Usage { usage, model } => Some((*usage, model.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(usage_entries.len(), 1);
    let (recorded_usage, model) = &usage_entries[0];
    assert_eq!(*recorded_usage, message.usage.unwrap());
    assert_eq!(model.as_deref(), Some("test-model"));
    let records = job_records(&fixture);
    assert_eq!(records.len(), 2);
    assert_eq!(records[0]["status"], "started");
    assert_eq!(records[1]["status"], "completed");
    assert!(records[1]["result"].is_object());
    assert_eq!(observed.lock().unwrap().as_slice(), &[usage]);
}

#[tokio::test]
async fn completed_job_without_usage_keeps_context_max_tokens() {
    let fixture = default_fixture();
    let runtime = &fixture.runtime;
    let events = capture_events(runtime);
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("no usage"),
    )]]));
    let params = ModelParams {
        max_tokens: Some(200),
        ..ModelParams::default()
    };
    set_context(
        runtime,
        provider.clone() as Arc<dyn ModelProvider>,
        params,
        None,
    );
    runtime
        .submit_model_complete("ext", fixture.generation, request("purpose"))
        .unwrap();
    let events = wait_events(&events, 1).await;
    assert!(matches!(
        &events[0],
        ExtensionEvent::ModelComplete {
            status: ModelJobStatus::Completed,
            result: Some(message),
            ..
        } if message.content == vec![ContentBlock::text("no usage")]
    ));
    let sent = &provider.requests()[0];
    assert_eq!(sent.params.max_tokens, Some(200));
    assert_eq!(session_entry_kinds(&fixture).len(), 2);
    let records = job_records(&fixture);
    assert_eq!(records.len(), 2);
    assert_eq!(records[1]["status"], "completed");
}

#[tokio::test]
async fn failed_job_emits_error_event_and_empty_stream_fails() {
    let fixture = default_fixture();
    let runtime = &fixture.runtime;
    let events = capture_events(runtime);
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Error(
        LoomError::new(ErrorKind::Upstream, "boom"),
    )]]));
    set_context(
        runtime,
        provider as Arc<dyn ModelProvider>,
        ModelParams::default(),
        None,
    );
    runtime
        .submit_model_complete("ext", fixture.generation, request("fail"))
        .unwrap();
    let events = wait_events(&events, 1).await;
    match &events[0] {
        ExtensionEvent::ModelComplete {
            status,
            result,
            error,
            ..
        } => {
            assert_eq!(*status, ModelJobStatus::Failed);
            assert!(result.is_none());
            let error = error.as_ref().unwrap();
            assert_eq!(error.kind, ErrorKind::Upstream);
            assert!(error.message.contains("boom"));
        }
        other => panic!("unexpected event: {other:?}"),
    }
    assert_eq!(runtime.active_job_count(), 0);
    let records = job_records(&fixture);
    assert_eq!(records.len(), 2);
    assert_eq!(records[1]["status"], "failed");
    assert_eq!(records[1]["error"]["kind"], "upstream");

    let other = default_fixture();
    let events = capture_events(&other.runtime);
    let provider = Arc::new(ScriptedProvider::new(vec![vec![]]));
    set_context(
        &other.runtime,
        provider as Arc<dyn ModelProvider>,
        ModelParams::default(),
        None,
    );
    other
        .runtime
        .submit_model_complete("ext", other.generation, request("empty"))
        .unwrap();
    let events = wait_events(&events, 1).await;
    match &events[0] {
        ExtensionEvent::ModelComplete { status, error, .. } => {
            assert_eq!(*status, ModelJobStatus::Failed);
            let error = error.as_ref().unwrap();
            assert_eq!(error.kind, ErrorKind::Upstream);
            assert!(error.message.contains("ended without a terminal message"));
        }
        other => panic!("unexpected event: {other:?}"),
    }
}

#[test]
fn submit_validates_extension_generation_and_request_shape() {
    let fixture = default_fixture();
    let runtime = &fixture.runtime;
    let missing_context = runtime
        .submit_model_complete("ext", fixture.generation, request("purpose"))
        .unwrap_err();
    assert_eq!(missing_context.kind, ErrorKind::Config);
    assert!(missing_context.message.contains("no model context"));

    let provider: Arc<dyn ModelProvider> = Arc::new(PendingProvider);
    set_context(runtime, provider, ModelParams::default(), Some(32));

    let stale = Generation::new(fixture.generation.get() + 1);
    let error = runtime
        .submit_model_complete("ext", stale, request("purpose"))
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("stale extension generation"));

    let error = runtime
        .submit_model_complete("missing", fixture.generation, request("purpose"))
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("not loaded or is disabled"));

    let mut configs = BTreeMap::new();
    configs.insert("ext".to_string(), json!({"enabled": false}));
    runtime.set_configs(configs);
    let error = runtime
        .submit_model_complete("ext", fixture.generation, request("purpose"))
        .unwrap_err();
    assert!(error.message.contains("not loaded or is disabled"));
    runtime.set_configs(BTreeMap::new());

    let error = runtime
        .submit_model_complete("ext", fixture.generation, request("  "))
        .unwrap_err();
    assert!(error.message.contains("purpose must not be empty"));

    let mut empty_messages = request("purpose");
    empty_messages.messages.clear();
    let error = runtime
        .submit_model_complete("ext", fixture.generation, empty_messages)
        .unwrap_err();
    assert!(error.message.contains("messages must not be empty"));

    let mut zero_tokens = request("purpose");
    zero_tokens.max_tokens = Some(0);
    let error = runtime
        .submit_model_complete("ext", fixture.generation, zero_tokens)
        .unwrap_err();
    assert!(
        error
            .message
            .contains("max_tokens must be greater than zero")
    );

    let mut too_many_tokens = request("purpose");
    too_many_tokens.max_tokens = Some(33);
    let error = runtime
        .submit_model_complete("ext", fixture.generation, too_many_tokens)
        .unwrap_err();
    assert!(
        error
            .message
            .contains("exceeds effective max_output_tokens 32")
    );
    assert_eq!(runtime.active_job_count(), 0);
}

#[tokio::test]
async fn cancel_tracks_ownership_and_generation() {
    let fixture = default_fixture();
    let runtime = &fixture.runtime;
    let (snapshot, _) = build_snapshot(&[("ext", &[]), ("other", &[])]);
    runtime.set_snapshot(Some(snapshot));
    let events = capture_events(runtime);
    let provider: Arc<dyn ModelProvider> = Arc::new(PendingProvider);
    set_context(runtime, provider, ModelParams::default(), None);

    let job_id = runtime
        .submit_model_complete("ext", fixture.generation, request("long"))
        .unwrap();
    assert_eq!(runtime.active_job_count(), 1);
    assert!(
        !runtime
            .cancel_job("other", fixture.generation, &job_id)
            .unwrap()
    );
    assert_eq!(
        runtime.active_job_count(),
        1,
        "an extension cannot cancel another extension's job"
    );
    let stale = Generation::new(fixture.generation.get() + 1);
    let error = runtime.cancel_job("ext", stale, &job_id).unwrap_err();
    assert!(error.message.contains("stale extension generation"));
    assert!(events.lock().unwrap().is_empty());

    assert!(
        runtime
            .cancel_job("ext", fixture.generation, &job_id)
            .unwrap()
    );
    let received = wait_events(&events, 1).await;
    match &received[0] {
        ExtensionEvent::ModelComplete {
            job_id: id,
            status,
            result,
            error,
            ..
        } => {
            assert_eq!(id, &job_id);
            assert_eq!(*status, ModelJobStatus::Cancelled);
            assert!(result.is_none());
            assert!(error.is_none());
        }
        other => panic!("unexpected event: {other:?}"),
    }
    assert_eq!(runtime.active_job_count(), 0);
    assert!(
        !runtime
            .cancel_job("ext", fixture.generation, &job_id)
            .unwrap()
    );
    assert_eq!(events.lock().unwrap().len(), 1);
    assert_eq!(
        runtime
            .submit_model_complete("ext", fixture.generation, request("next"))
            .unwrap(),
        "job-2"
    );
    runtime.cancel_all_jobs();
    wait_events(&events, 2).await;
}

#[tokio::test]
async fn cancel_all_and_reset_cancel_every_active_job() {
    let fixture = default_fixture();
    let runtime = &fixture.runtime;
    let events = capture_events(runtime);
    let provider: Arc<dyn ModelProvider> = Arc::new(PendingProvider);
    set_context(runtime, provider, ModelParams::default(), None);
    runtime
        .submit_model_complete("ext", fixture.generation, request("one"))
        .unwrap();
    runtime
        .submit_model_complete("ext", fixture.generation, request("two"))
        .unwrap();
    runtime
        .submit_model_complete("ext", fixture.generation, request("three"))
        .unwrap();
    assert_eq!(runtime.active_job_count(), 3);
    runtime.cancel_all_jobs();
    assert_eq!(runtime.active_job_count(), 0);
    let received = wait_events(&events, 3).await;
    for event in &received {
        assert!(matches!(
            event,
            ExtensionEvent::ModelComplete {
                status: ModelJobStatus::Cancelled,
                ..
            }
        ));
    }

    runtime
        .submit_model_complete("ext", fixture.generation, request("reset"))
        .unwrap();
    runtime.reset_for_session();
    assert_eq!(runtime.active_job_count(), 0);
    wait_events(&events, 4).await;
}

#[tokio::test]
async fn job_timeout_emits_timeout_failure() {
    let fixture = fixture(ExtensionRuntimeSettings {
        model_job_timeout_ms: Some(25),
        ..ExtensionRuntimeSettings::default()
    });
    let runtime = &fixture.runtime;
    let events = capture_events(runtime);
    let provider: Arc<dyn ModelProvider> = Arc::new(PendingProvider);
    set_context(runtime, provider, ModelParams::default(), None);
    runtime
        .submit_model_complete("ext", fixture.generation, request("timeout"))
        .unwrap();
    let events = wait_events(&events, 1).await;
    match &events[0] {
        ExtensionEvent::ModelComplete { status, error, .. } => {
            assert_eq!(*status, ModelJobStatus::Failed);
            let error = error.as_ref().unwrap();
            assert_eq!(error.kind, ErrorKind::Timeout);
            assert!(error.message.contains("timed out after 25ms"));
        }
        other => panic!("unexpected event: {other:?}"),
    }
    assert_eq!(runtime.active_job_count(), 0);
    let records = job_records(&fixture);
    assert_eq!(records.len(), 2);
    assert_eq!(records[1]["status"], "failed");
    assert_eq!(records[1]["error"]["kind"], "timeout");
}

#[tokio::test]
async fn interrupted_turn_cancels_pending_jobs() {
    let fixture = default_fixture();
    let runtime = &fixture.runtime;
    let events = capture_events(runtime);
    let provider: Arc<dyn ModelProvider> = Arc::new(PendingProvider);
    set_context(runtime, provider, ModelParams::default(), None);
    runtime
        .submit_model_complete("ext", fixture.generation, request("verify"))
        .unwrap();
    runtime.begin_turn();
    assert_eq!(runtime.active_job_count(), 1);

    runtime.finish_turn(true);
    assert_eq!(runtime.active_job_count(), 0);
    let received = wait_events(&events, 1).await;
    assert!(matches!(
        &received[0],
        ExtensionEvent::ModelComplete {
            status: ModelJobStatus::Cancelled,
            ..
        }
    ));
}

fn durable_job_value(info: &JobInfo, reason: Option<&str>) -> serde_json::Value {
    let mut value = serde_json::to_value(info).unwrap();
    let object = value.as_object_mut().unwrap();
    object.insert("record".to_string(), json!("job"));
    if let Some(reason) = reason {
        object.insert("reason".to_string(), json!(reason));
    }
    value
}

fn sample_job_info(
    fixture: &super::TestRuntime,
    generation: Generation,
    job_id: &str,
    branch: Option<String>,
) -> JobInfo {
    JobInfo {
        job_id: job_id.to_string(),
        extension_id: "ext".to_string(),
        generation,
        session_id: fixture.session.clone(),
        branch,
        purpose: "work".to_string(),
        idempotency_key: Some("key".to_string()),
        status: JobStatus::Started,
        result: None,
        error: None,
    }
}

#[tokio::test]
async fn job_status_list_metadata_visibility_and_ownership() {
    let fixture = default_fixture();
    let (snapshot, generation) = build_snapshot(&[("ext", &[]), ("other", &[])]);
    fixture.runtime.set_snapshot(Some(snapshot));
    let runtime = &fixture.runtime;
    let provider: Arc<dyn ModelProvider> = Arc::new(PendingProvider);
    set_context(runtime, provider, ModelParams::default(), None);

    let mut req = request("long");
    req.idempotency_key = Some("  key-1  ".to_string());
    let job_id = runtime
        .submit_model_complete("ext", generation, req)
        .unwrap();
    assert_eq!(job_id, "job-1");

    let status = runtime
        .job_status("ext", generation, &job_id)
        .unwrap()
        .unwrap();
    assert_eq!(status.job_id, job_id);
    assert_eq!(status.extension_id, "ext");
    assert_eq!(status.generation, generation);
    assert_eq!(status.session_id, fixture.session);
    assert_eq!(status.branch, None);
    assert_eq!(status.purpose, "long");
    assert_eq!(status.idempotency_key.as_deref(), Some("key-1"));
    assert_eq!(status.status, JobStatus::Started);
    assert!(status.result.is_none());
    assert!(status.error.is_none());

    assert_eq!(
        runtime.list_jobs("ext", generation).unwrap(),
        vec![status.clone()]
    );
    assert!(runtime.list_jobs("other", generation).unwrap().is_empty());
    assert_eq!(
        runtime.job_status("other", generation, &job_id).unwrap(),
        None
    );
    let stale = Generation::new(generation.get() + 1);
    assert!(
        runtime
            .job_status("ext", stale, &job_id)
            .unwrap_err()
            .message
            .contains("stale extension generation")
    );
    assert!(
        runtime
            .list_jobs("missing", generation)
            .unwrap_err()
            .message
            .contains("not loaded or is disabled")
    );

    let mut duplicate = request("long");
    duplicate.idempotency_key = Some("key-1".to_string());
    assert_eq!(
        runtime
            .submit_model_complete("ext", generation, duplicate)
            .unwrap(),
        job_id
    );
    assert_eq!(runtime.active_job_count(), 1);
    assert_eq!(job_records(&fixture).len(), 1);

    let mut empty_key = request("long");
    empty_key.idempotency_key = Some("   ".to_string());
    let error = runtime
        .submit_model_complete("ext", generation, empty_key)
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("idempotency_key"));

    assert!(runtime.cancel_job("ext", generation, &job_id).unwrap());
    let status = runtime
        .job_status("ext", generation, &job_id)
        .unwrap()
        .unwrap();
    assert_eq!(status.status, JobStatus::Cancelled);
    assert!(status.result.is_none());
    assert!(status.error.is_none());
    let records = job_records(&fixture);
    assert_eq!(records.len(), 2);
    assert_eq!(records[0]["status"], "started");
    assert_eq!(records[1]["status"], "cancelled");
    assert!(!runtime.cancel_job("ext", generation, &job_id).unwrap());
}

#[tokio::test]
async fn idempotency_is_scoped_by_branch_and_terminal_records() {
    let fixture = default_fixture();
    let runtime = &fixture.runtime;
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("done"),
    )]]));
    set_context(
        runtime,
        provider.clone() as Arc<dyn ModelProvider>,
        ModelParams::default(),
        None,
    );
    let events = capture_events(runtime);
    let mut req = request("complete");
    req.idempotency_key = Some("dup".to_string());
    let first = runtime
        .submit_model_complete("ext", fixture.generation, req.clone())
        .unwrap();
    wait_events(&events, 1).await;
    assert_eq!(
        runtime
            .submit_model_complete("ext", fixture.generation, req)
            .unwrap(),
        first
    );
    assert_eq!(provider.requests().len(), 1);
    assert_eq!(job_records(&fixture).len(), 2);
    let status = runtime
        .job_status("ext", fixture.generation, &first)
        .unwrap()
        .unwrap();
    assert_eq!(status.status, JobStatus::Completed);
    assert!(status.result.is_some());
    assert!(status.error.is_none());

    let branch_entry = fixture
        .store
        .append(
            &fixture.session,
            loom_session::EntryKind::Message {
                message: Message::user("one"),
            },
        )
        .unwrap();
    let pending: Arc<dyn ModelProvider> = Arc::new(PendingProvider);
    set_context(runtime, pending, ModelParams::default(), None);
    let mut req = request("branch");
    req.idempotency_key = Some("shared".to_string());
    let first = runtime
        .submit_model_complete("ext", fixture.generation, req.clone())
        .unwrap();
    assert_eq!(
        runtime
            .submit_model_complete("ext", fixture.generation, req.clone())
            .unwrap(),
        first
    );
    loom_session::switch_leaf(fixture.store.as_ref(), &fixture.session, &branch_entry.id).unwrap();
    fixture
        .store
        .append(
            &fixture.session,
            loom_session::EntryKind::Message {
                message: Message::user("two"),
            },
        )
        .unwrap();
    let second = runtime
        .submit_model_complete("ext", fixture.generation, req)
        .unwrap();
    assert_ne!(first, second);
    assert_eq!(runtime.active_job_count(), 2);
    runtime.cancel_all_jobs();
    assert_eq!(runtime.active_job_count(), 0);
}

#[tokio::test]
async fn idempotency_survives_resume_after_abandoned_job_recovery() {
    let fixture = default_fixture();
    let branch = fixture
        .store
        .append(
            &fixture.session,
            loom_session::EntryKind::Message {
                message: Message::user("branch"),
            },
        )
        .unwrap();
    let mut orphan = sample_job_info(
        &fixture,
        fixture.generation,
        "job-orphan",
        Some(branch.id.clone()),
    );
    orphan.idempotency_key = Some("resume-key".to_string());
    append_custom(
        fixture.store.as_ref(),
        &fixture.session,
        "loom:jobs",
        durable_job_value(&orphan, None),
    );

    // A fresh runtime simulates a process restart: construction recovers the
    // abandoned record before the extension resubmits with the same key.
    let resumed = ExtensionRuntime::new(
        fixture.store.clone(),
        fixture.session_id.clone(),
        ExtensionRuntimeSettings::default(),
    );
    resumed.set_snapshot(Some(fixture.runtime.snapshot().unwrap()));
    let provider: Arc<dyn ModelProvider> = Arc::new(PendingProvider);
    set_context(&resumed, provider, ModelParams::default(), None);
    let mut req = request("after resume");
    req.idempotency_key = Some("resume-key".to_string());
    let job_id = resumed
        .submit_model_complete("ext", fixture.generation, req)
        .unwrap();
    assert_eq!(job_id, "job-orphan");
    assert_eq!(resumed.active_job_count(), 0);
    let records = job_records(&fixture);
    assert_eq!(records.len(), 2);
    assert_eq!(records[0]["job_id"], "job-orphan");
    assert_eq!(records[0]["status"], "started");
    assert_eq!(records[1]["job_id"], "job-orphan");
    assert_eq!(records[1]["status"], "cancelled");
    assert_eq!(records[1]["reason"], "resumed");
    assert_eq!(records[1]["branch"], branch.id);
}

#[tokio::test]
async fn cancel_all_writes_terminal_records_to_bound_session() {
    let fixture = default_fixture();
    let runtime = &fixture.runtime;
    let events = capture_events(runtime);
    let provider: Arc<dyn ModelProvider> = Arc::new(PendingProvider);
    set_context(runtime, provider, ModelParams::default(), None);
    let job_id = runtime
        .submit_model_complete("ext", fixture.generation, request("bound"))
        .unwrap();
    let other = fixture.store.create().unwrap();
    *fixture.session_id.lock().unwrap() = other.id.clone();
    runtime.cancel_all_jobs();
    assert_eq!(runtime.active_job_count(), 0);
    let bound_records = job_records(&fixture);
    assert_eq!(bound_records.len(), 2);
    assert_eq!(bound_records[0]["job_id"], job_id);
    assert_eq!(bound_records[1]["status"], "cancelled");
    assert!(
        fixture.store.load(&other.id).unwrap().entries.is_empty(),
        "cancel_all must append to the job's bound session, not the current one"
    );
    wait_events(&events, 1).await;
    assert_eq!(job_records(&fixture).len(), 2);
    assert_eq!(fixture.store.load(&other.id).unwrap().entries.len(), 0);
}

#[test]
fn recovery_cancels_abandoned_records_and_hydrates_history() {
    let fixture = default_fixture();
    let (snapshot, generation) = build_snapshot(&[("ext", &[]), ("other", &[])]);
    fixture.runtime.set_snapshot(Some(snapshot));
    let runtime = &fixture.runtime;
    let first = fixture
        .store
        .append(
            &fixture.session,
            loom_session::EntryKind::Message {
                message: Message::user("root"),
            },
        )
        .unwrap();
    let branch = fixture
        .store
        .append(
            &fixture.session,
            loom_session::EntryKind::Message {
                message: Message::user("branch"),
            },
        )
        .unwrap();
    let mut orphan = sample_job_info(&fixture, generation, "job-orphan", Some(branch.id.clone()));
    orphan.idempotency_key = Some("orphan-key".to_string());
    append_custom(
        fixture.store.as_ref(),
        &fixture.session,
        "loom:jobs",
        durable_job_value(&orphan, None),
    );
    append_custom(
        fixture.store.as_ref(),
        &fixture.session,
        "loom:jobs",
        json!({"record": "job", "job_id": 7, "broken": true}),
    );
    let mut done = sample_job_info(&fixture, generation, "job-done", Some(branch.id.clone()));
    done.status = JobStatus::Completed;
    done.result = Some(Message::assistant_text("done"));
    done.idempotency_key = None;
    append_custom(
        fixture.store.as_ref(),
        &fixture.session,
        "loom:jobs",
        durable_job_value(&done, None),
    );
    runtime.recover_abandoned_jobs().unwrap();
    let entries = fixture.store.load(&fixture.session).unwrap().entries;
    let durable: Vec<_> = entries
        .iter()
        .filter_map(|entry| match &entry.kind {
            loom_session::EntryKind::Custom {
                namespace: Some(namespace),
                data,
            } if namespace == "loom:jobs" => Some(data.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(durable.len(), 4);
    let cancelled: Vec<_> = durable
        .iter()
        .filter(|record| record["job_id"] == "job-orphan" && record["status"] == "cancelled")
        .collect();
    assert_eq!(cancelled.len(), 1);
    assert_eq!(cancelled[0]["branch"], branch.id);
    assert_eq!(cancelled[0]["reason"], "resumed");
    assert_eq!(
        durable
            .iter()
            .filter(|record| record["job_id"] == "job-done")
            .count(),
        1
    );

    let orphan_status = runtime
        .job_status("ext", generation, "job-orphan")
        .unwrap()
        .unwrap();
    assert_eq!(orphan_status.status, JobStatus::Cancelled);
    assert_eq!(orphan_status.branch, Some(branch.id.clone()));
    assert!(orphan_status.result.is_none());
    let done_status = runtime
        .job_status("ext", generation, "job-done")
        .unwrap()
        .unwrap();
    assert_eq!(done_status.status, JobStatus::Completed);
    assert_eq!(done_status.result, Some(Message::assistant_text("done")));
    let listed: Vec<String> = runtime
        .list_jobs("ext", generation)
        .unwrap()
        .into_iter()
        .map(|job| job.job_id)
        .collect();
    assert_eq!(
        listed,
        vec!["job-done".to_string(), "job-orphan".to_string()]
    );
    assert_eq!(
        runtime.job_status("other", generation, "job-done").unwrap(),
        None
    );

    let entries_after_recovery = fixture.store.load(&fixture.session).unwrap().entries.len();
    runtime.recover_abandoned_jobs().unwrap();
    assert_eq!(
        fixture.store.load(&fixture.session).unwrap().entries.len(),
        entries_after_recovery,
        "repeated recovery must not append duplicate terminal records"
    );
    assert_eq!(runtime.list_jobs("ext", generation).unwrap().len(), 2);

    loom_session::switch_leaf(fixture.store.as_ref(), &fixture.session, &first.id).unwrap();
    assert!(runtime.list_jobs("ext", generation).unwrap().is_empty());
    assert_eq!(
        runtime.job_status("ext", generation, "job-orphan").unwrap(),
        None
    );
}
