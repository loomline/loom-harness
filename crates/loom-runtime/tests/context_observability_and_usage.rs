use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::StreamExt;
use loom_core::{
    Message, ModelCallNext, ModelEvent, ModelParams, ModelRequest, ProjectionInput, PromptSection,
    RequestProjector, SystemPrompt, Usage,
};
use loom_ext::abi::{AbiExecutionScope, JobService};
use loom_ext_host::{ExtensionRuntimeSettings, JobStatus, ScopedJobService};
use loom_protocol::SessionEvent;
use loom_runtime::{
    ContextReport, ContextReportObserver, EpochSwitchReason, ModelRuntimeContext,
    RuntimeJobExecutor, RuntimeRequestProjector,
};
use loom_session::{EntryKind, MicroCompactionConfig, SessionStore, UsageOrigin};
use loom_testing::{MemorySessionStore, ScriptedProvider};
use serde_json::{Value, json};

struct RecordingObserver(Arc<Mutex<Vec<ContextReport>>>);

impl ContextReportObserver for RecordingObserver {
    fn on_report(&self, report: &ContextReport) {
        self.0.lock().unwrap().push(report.clone());
    }
}

fn job_request(purpose: &str) -> Value {
    json!({
        "purpose": purpose,
        "messages": [
            { "role": "user", "content": [{ "type": "text", "text": "summarize" }] }
        ]
    })
}

async fn wait_for_job_terminal(service: &ScopedJobService, session_id: &str, job_id: &str) {
    for _ in 0..200 {
        if let Some(rec) = service.get_record(session_id, job_id)
            && matches!(
                rec.status,
                JobStatus::Completed | JobStatus::Failed | JobStatus::Cancelled
            )
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("job {job_id} did not reach terminal state");
}

#[tokio::test]
async fn runtime_job_executor_tags_auxiliary_usage_and_records_provider_model() {
    let store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let session = store.create().unwrap();

    let main_usage = Usage {
        input_tokens: 1_000,
        output_tokens: 40,
        cache_read_input_tokens: Some(800),
        cache_creation_input_tokens: Some(0),
        cache_creation_5m_input_tokens: None,
        cache_creation_1h_input_tokens: None,
        budget_units: None,
        reasoning_tokens: None,
    };
    loom_session::record_usage(store.as_ref(), &session.id, &main_usage, Some("main-model"))
        .unwrap();

    let mut aux_msg = Message::assistant_text("job result");
    aux_msg.model = Some("resolved-aux-model-2026".to_string());
    aux_msg.usage = Some(Usage {
        input_tokens: 55_000,
        output_tokens: 200,
        cache_read_input_tokens: Some(0),
        cache_creation_input_tokens: Some(0),
        cache_creation_5m_input_tokens: None,
        cache_creation_1h_input_tokens: None,
        budget_units: None,
        reasoning_tokens: None,
    });
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        aux_msg,
    )]]));

    let executor = Arc::new(RuntimeJobExecutor::new(
        Arc::clone(&store),
        ExtensionRuntimeSettings::default(),
    ));
    executor.set_model_context(Some(ModelRuntimeContext {
        provider,
        model: "configured-alias".to_string(),
        params: ModelParams::default(),
        max_output_tokens: None,
    }));

    let service = ScopedJobService::new().with_runtime_handle(tokio::runtime::Handle::current());
    service.set_executor(executor);
    let scope = AbiExecutionScope::root(&session.id);
    let job_id = service
        .submit_model_job(&scope, "ext-test", 1, job_request("bg-summary"))
        .await
        .unwrap();
    wait_for_job_terminal(&service, &session.id, &job_id).await;

    let loaded = store.load(&session.id).unwrap();
    assert_eq!(
        loom_session::latest_usage(&loaded).unwrap(),
        Some(main_usage)
    );
    assert_eq!(
        loom_session::latest_usage_model(&loaded)
            .unwrap()
            .as_deref(),
        Some("main-model")
    );
    let aux_entry = loaded
        .entries
        .iter()
        .find_map(|entry| match &entry.kind {
            EntryKind::Usage {
                model,
                origin: UsageOrigin::Auxiliary { job_id: recorded },
                ..
            } => Some((model.clone(), recorded.clone())),
            _ => None,
        })
        .expect("auxiliary usage entry must be recorded");
    assert_eq!(aux_entry.0.as_deref(), Some("resolved-aux-model-2026"));
    assert_eq!(aux_entry.1.as_deref(), Some(job_id.as_str()));

    let totals = loom_session::usage_totals(&loaded).unwrap();
    assert_eq!(totals.len(), 2);
}

#[tokio::test]
async fn runtime_job_executor_falls_back_to_context_model_when_response_model_blank() {
    let store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let session = store.create().unwrap();

    let mut aux_msg = Message::assistant_text("job result");
    aux_msg.model = Some("   ".to_string());
    aux_msg.usage = Some(Usage {
        input_tokens: 100,
        output_tokens: 20,
        ..Default::default()
    });
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        aux_msg,
    )]]));

    let executor = Arc::new(RuntimeJobExecutor::new(
        Arc::clone(&store),
        ExtensionRuntimeSettings::default(),
    ));
    executor.set_model_context(Some(ModelRuntimeContext {
        provider,
        model: "fallback-model".to_string(),
        params: ModelParams::default(),
        max_output_tokens: None,
    }));

    let service = ScopedJobService::new().with_runtime_handle(tokio::runtime::Handle::current());
    service.set_executor(executor);
    let scope = AbiExecutionScope::root(&session.id);
    let job_id = service
        .submit_model_job(&scope, "ext-test", 1, job_request("bg-fallback"))
        .await
        .unwrap();
    wait_for_job_terminal(&service, &session.id, &job_id).await;

    let loaded = store.load(&session.id).unwrap();
    let aux_model = loaded.entries.iter().find_map(|entry| match &entry.kind {
        EntryKind::Usage {
            model,
            origin: UsageOrigin::Auxiliary { .. },
            ..
        } => model.clone(),
        _ => None,
    });
    assert_eq!(aux_model.as_deref(), Some("fallback-model"));
}

#[tokio::test]
async fn epoch_switch_event_and_cache_miss_diagnostic_emit_with_attribution() {
    let now = Arc::new(Mutex::new(Instant::now()));
    let clock_now = Arc::clone(&now);
    let projector = Arc::new(
        RuntimeRequestProjector::standalone(5)
            .with_clock(Arc::new(move || *clock_now.lock().unwrap()))
            .with_microcompact_config(
                MicroCompactionConfig::default().with_auto_pressure_enabled(false),
            ),
    );
    let reports = Arc::new(Mutex::new(Vec::new()));
    projector.add_observer(Arc::new(RecordingObserver(Arc::clone(&reports))));

    let first_usage = Usage {
        input_tokens: 2_000,
        output_tokens: 50,
        cache_read_input_tokens: Some(48_000),
        cache_creation_input_tokens: Some(0),
        ..Default::default()
    };
    let diluted_usage = Usage {
        input_tokens: 15_000,
        output_tokens: 50,
        cache_read_input_tokens: Some(50_000),
        cache_creation_input_tokens: Some(0),
        ..Default::default()
    };
    let miss_usage = Usage {
        input_tokens: 45_000,
        output_tokens: 50,
        cache_read_input_tokens: Some(15_000),
        cache_creation_input_tokens: Some(0),
        ..Default::default()
    };

    let middleware = projector.commit_middleware();
    let params = ModelParams::default();
    let run_call =
        |prompt_text: &'static str, model: &'static str, msgs: Vec<Message>, usage: Usage| {
            let projector = Arc::clone(&projector);
            let middleware = Arc::clone(&middleware);
            let params = params.clone();
            async move {
                let system = SystemPrompt {
                    sections: vec![PromptSection::new("base", "Base", prompt_text)],
                };
                let projected = projector
                    .project(&ProjectionInput {
                        messages: &msgs,
                        system_prompt: &system,
                        tools: &[],
                        tool_specs: &[],
                        params: &params,
                        compaction_attempt: 0,
                    })
                    .unwrap();
                let req = ModelRequest {
                    model: model.to_string(),
                    system: Some(system.render()),
                    messages: projected,
                    params,
                    ..Default::default()
                };
                let mut msg = Message::assistant_text("ok");
                msg.usage = Some(usage);
                let next: ModelCallNext = Arc::new(move |_| {
                    let msg = msg.clone();
                    Box::pin(async move {
                        Box::pin(futures::stream::iter(vec![ModelEvent::Message(msg)]))
                            as loom_core::ModelStream
                    })
                });
                let mut stream = middleware.model_call(req, next).await;
                while stream.next().await.is_some() {}
            }
        };

    let m1 = vec![Message::user("turn 1")];
    // Call 1: Initial epoch -> no ContextEpochSwitched, no CacheMissDiagnostic.
    run_call("stable prompt", "model-a", m1.clone(), first_usage).await;
    assert!(projector.drain_context_events().is_empty());

    // Call 2: Denominator dilution (50k prev retained, 15k new) -> no miss diagnostic.
    let m2 = vec![
        m1[0].clone(),
        Message::assistant_text("ok"),
        Message::user("turn 2"),
    ];
    run_call("stable prompt", "model-a", m2.clone(), diluted_usage).await;
    assert!(projector.drain_context_events().is_empty());
    let r2 = projector.last_report().unwrap();
    assert_eq!(r2.missed_cache_tokens, Some(0));
    assert_eq!(r2.prev_prompt_tokens, Some(50_000));

    // Call 3: Idle gap + system prompt change + model switch + 45k miss.
    *now.lock().unwrap() += Duration::from_secs(600);
    let mut m3 = m2;
    m3.push(Message::assistant_text("ok"));
    m3.push(Message::user("turn 3"));
    run_call("changed prompt", "model-b", m3, miss_usage).await;

    let events = projector.drain_context_events();
    assert!(
        events.iter().any(|e| matches!(
            e,
            SessionEvent::ContextEpochSwitched {
                epoch_id: 2,
                reason,
                invalidated_prefix_tokens_est,
                ..
            } if reason == "system_prompt_changed" && *invalidated_prefix_tokens_est > 0
        )),
        "expected ContextEpochSwitched, got {events:?}"
    );
    assert!(
        events.iter().any(|e| matches!(
            e,
            SessionEvent::CacheMissDiagnostic {
                context_epoch: 2,
                missed_tokens: 45_000,
                prev_prompt_tokens: 65_000,
                curr_prompt_tokens: 60_000,
                cache_read_tokens: 15_000,
                epoch_switch_reason: Some(reason),
                idle_gap_secs: Some(600),
                model_changed: true,
            } if reason == "system_prompt_changed"
        )),
        "expected CacheMissDiagnostic with full attribution, got {events:?}"
    );
    assert_eq!(
        reports.lock().unwrap().last().unwrap().epoch_switch_reason,
        Some(EpochSwitchReason::SystemPromptChanged)
    );
}
