use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use loom_core::{
    ContentBlock, ErrorKind, LoomError, Message, ModelEvent, ModelParams, ModelProvider,
    ModelRequest, ModelStream, Usage,
};
use loom_ext::{ExtensionEvent, Generation, ModelCompleteRequest, ModelJobStatus};
use loom_subagent::{RolloutBudget, RolloutBudgetConfig};
use loom_testing::ScriptedProvider;
use serde_json::json;

use super::{build_snapshot, default_fixture, fixture, session_entry_kinds};
use crate::config::ExtensionRuntimeSettings;
use crate::extension_runtime::{ExtensionRuntime, ModelRuntimeContext};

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
    budget: Option<Arc<RolloutBudget>>,
) {
    runtime.set_model_context(Some(ModelRuntimeContext {
        provider,
        model: "test-model".to_string(),
        params,
        max_output_tokens,
        budget,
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
    let budget = RolloutBudget::new(RolloutBudgetConfig::new(1000, true)).unwrap();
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
        Some(budget.clone()),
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
    assert_eq!(entries.len(), 1);
    match &entries[0] {
        loom_session::EntryKind::Usage { usage, model } => {
            assert_eq!(*usage, message.usage.unwrap());
            assert_eq!(model.as_deref(), Some("test-model"));
        }
        other => panic!("unexpected entry: {other:?}"),
    }
    assert!((budget.used_weighted_tokens() - 3.5).abs() < f64::EPSILON);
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
    assert!(session_entry_kinds(&fixture).is_empty());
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
    assert!(session_entry_kinds(&fixture).is_empty());

    let other = default_fixture();
    let events = capture_events(&other.runtime);
    let provider = Arc::new(ScriptedProvider::new(vec![vec![]]));
    set_context(
        &other.runtime,
        provider as Arc<dyn ModelProvider>,
        ModelParams::default(),
        None,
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
    set_context(runtime, provider, ModelParams::default(), Some(32), None);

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
    set_context(runtime, provider, ModelParams::default(), None, None);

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
    set_context(runtime, provider, ModelParams::default(), None, None);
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
    set_context(runtime, provider, ModelParams::default(), None, None);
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
    assert!(session_entry_kinds(&fixture).is_empty());
}

#[tokio::test]
async fn interrupted_turn_cancels_pending_jobs() {
    let fixture = default_fixture();
    let runtime = &fixture.runtime;
    let events = capture_events(runtime);
    let provider: Arc<dyn ModelProvider> = Arc::new(PendingProvider);
    set_context(runtime, provider, ModelParams::default(), None, None);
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
