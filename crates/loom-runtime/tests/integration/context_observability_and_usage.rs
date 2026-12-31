use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::StreamExt;
use loom_core::{
    ExecutionControl, ExecutionRef, Message, MiddlewareContext, MiddlewarePoint, ModelEvent,
    ModelParams, ModelRequest, Next, ProjectionInput, PromptSection, RequestProjector,
    SystemPrompt, Usage,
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
        execution: None,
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
        execution: None,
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
                    .project(
                        &loom_core::ReadonlyContext::default(),
                        &ProjectionInput {
                            messages: &msgs,
                            system_prompt: &system,
                            tools: &[],
                            tool_specs: &[],
                            params: &params,
                            compaction_attempt: 0,
                        },
                    )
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
                let next = Next::new(MiddlewarePoint::ModelCall, "test", 1, move |_| {
                    let msg = msg.clone();
                    Box::pin(async move {
                        Box::pin(futures::stream::iter(vec![ModelEvent::Message(msg)]))
                            as loom_core::ModelStream
                    })
                });
                let exec = ExecutionRef::new("t", "a", "i");
                let ctrl = ExecutionControl::default();
                let ctx = MiddlewareContext::new(&exec, &ctrl, None, MiddlewarePoint::ModelCall, 1);
                let mut stream = middleware.model_call(&ctx, req, next).await;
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

#[tokio::test]
async fn unsummarized_switch_leaf_keeps_projector_and_session_cache_telemetry_aligned() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let config = loom_runtime::RuntimeConfig {
        model: Some("gpt-4o-mini".to_string()),
        provider: Some("openai".to_string()),
        permission_mode: Some("bypass".to_string()),
        ..Default::default()
    };
    let catalog = loom_providers::ModelCatalog::default();
    let resolved = loom_runtime::resolve_model(
        &config,
        &catalog,
        &loom_runtime::EnvKeys::new("", "", ""),
        "gpt-4o-mini",
        &|_| None,
    )
    .unwrap();

    let u1 = Usage {
        input_tokens: 10_000,
        output_tokens: 20,
        cache_read_input_tokens: Some(40_000),
        cache_creation_input_tokens: Some(0),
        ..Default::default()
    };
    let u2 = Usage {
        input_tokens: 30_000,
        output_tokens: 20,
        cache_read_input_tokens: Some(10_000),
        cache_creation_input_tokens: Some(0),
        ..Default::default()
    };
    let u3 = Usage {
        input_tokens: 20_000,
        output_tokens: 20,
        cache_read_input_tokens: Some(25_000),
        cache_creation_input_tokens: Some(0),
        ..Default::default()
    };
    let msg_with = |text: &str, usage: Usage| {
        let mut msg = Message::assistant_text(text);
        msg.usage = Some(usage);
        msg
    };
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(msg_with("branch a", u1))],
        vec![ModelEvent::Message(msg_with("branch b", u2))],
        vec![ModelEvent::Message(msg_with("branch c", u3))],
    ]));
    let mut session = loom_runtime::RuntimeSession::new(
        loom_runtime::SessionPaths::new(dir.path(), ".loom").with_config_dir(dir.path()),
        config,
        resolved,
        Some(provider),
        loom_runtime::SessionOptions::new()
            .with_session_store(Arc::clone(&store))
            .without_extensions(),
        loom_runtime::RuntimeHooks::new(),
    )
    .unwrap();

    session
        .run_turn("first", loom_core::CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    let leaf_after_first = store.load(session.session_id()).unwrap().leaf.unwrap();

    session
        .run_turn("second", loom_core::CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();

    // Unsummarized switch_leaf back to leaf_after_first MUST preserve the
    // Main usage baseline (50k) instead of resetting cache_tracker.
    session.switch_leaf(&leaf_after_first, false).await.unwrap();
    let mid_tel = session.request_projector().cache_telemetry();
    assert_eq!(mid_tel.session_prompt_tokens, 50_000);
    assert_eq!(mid_tel.session_cache_read_tokens, 40_000);
    assert_eq!(mid_tel.prev_prompt_tokens, None);

    session
        .run_turn("third", loom_core::CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();

    let proj_tel = session.request_projector().cache_telemetry();
    let sess_usage = session.status().unwrap().context_usage.unwrap();
    assert_eq!(proj_tel.prev_prompt_tokens, Some(50_000));
    assert_eq!(sess_usage.prev_prompt_tokens, proj_tel.prev_prompt_tokens);
    assert_eq!(sess_usage.missed_cache_tokens, proj_tel.missed_cache_tokens);
}

#[tokio::test]
async fn durable_compaction_epoch_event_reports_saved_and_invalidated_estimates() {
    let projector = Arc::new(RuntimeRequestProjector::standalone(5));
    let middleware = projector.commit_middleware();
    let params = ModelParams::default();
    let run_call = |messages: Vec<Message>, compaction_attempt: usize| {
        let projector = Arc::clone(&projector);
        let middleware = Arc::clone(&middleware);
        let params = params.clone();
        async move {
            let system = SystemPrompt {
                sections: vec![PromptSection::new("base", "Base", "stable prompt")],
            };
            let projected = projector
                .project(
                    &loom_core::ReadonlyContext::default(),
                    &ProjectionInput {
                        messages: &messages,
                        system_prompt: &system,
                        tools: &[],
                        tool_specs: &[],
                        params: &params,
                        compaction_attempt,
                    },
                )
                .unwrap();
            let req = ModelRequest {
                model: "model-a".to_string(),
                system: Some(system.render()),
                messages: projected,
                params,
                ..Default::default()
            };
            let next = Next::new(MiddlewarePoint::ModelCall, "test", 1, move |_| {
                Box::pin(async move {
                    Box::pin(futures::stream::iter(vec![ModelEvent::Message(
                        Message::assistant_text("ok"),
                    )])) as loom_core::ModelStream
                })
            });
            let exec = ExecutionRef::new("t", "a", "i");
            let ctrl = ExecutionControl::default();
            let ctx = MiddlewareContext::new(&exec, &ctrl, None, MiddlewarePoint::ModelCall, 1);
            let mut stream = middleware.model_call(&ctx, req, next).await;
            while stream.next().await.is_some() {}
        }
    };
    let long = vec![
        Message::user("u".repeat(20_000)),
        Message::assistant_text("a".repeat(20_000)),
    ];
    run_call(long, 0).await;
    let compacted = vec![Message::user("summary")];
    run_call(compacted, 1).await;
    let events = projector.drain_context_events();
    let switch = events
        .iter()
        .find_map(|event| match event {
            SessionEvent::ContextEpochSwitched {
                reason,
                tokens_before_est,
                tokens_after_est,
                saved_tokens_est,
                invalidated_prefix_tokens_est,
                ..
            } if reason == "durable_compaction" => Some((
                *tokens_before_est,
                *tokens_after_est,
                *saved_tokens_est,
                *invalidated_prefix_tokens_est,
            )),
            _ => None,
        })
        .expect("durable compaction epoch event");
    assert!(switch.0 > switch.1, "{switch:?}");
    assert!(switch.2 > 0, "{switch:?}");
    assert!(switch.3 > 0, "{switch:?}");
}
