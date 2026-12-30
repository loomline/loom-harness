mod support;

use std::sync::Arc;

use loom_core::{CancellationToken, Message, ModelEvent, ModelParams, Usage};
use loom_ext::abi::{AbiExecutionScope, JobService};
use loom_ext_host::{ExtensionRuntimeSettings, JobStatus, ScopedJobService};
use loom_protocol::SessionEvent;
use loom_runtime::{ModelRuntimeContext, RuntimeHooks, RuntimeJobExecutor};
use loom_testing::ScriptedProvider;
use serde_json::json;
use support::{HostEnv, host_config};

#[tokio::test]
async fn secondary_host_background_job_preserves_parent_usage_and_emits_epoch_switch() {
    let env = HostEnv::new();
    let main_usage = Usage {
        input_tokens: 2_000,
        output_tokens: 30,
        cache_read_input_tokens: Some(18_000),
        cache_creation_input_tokens: Some(0),
        ..Default::default()
    };
    let mut main_msg = Message::assistant_text("main ok");
    main_msg.usage = Some(main_usage);
    let mut second_msg = Message::assistant_text("main after switch");
    second_msg.usage = Some(Usage {
        input_tokens: 20_000,
        output_tokens: 30,
        cache_read_input_tokens: Some(0),
        cache_creation_input_tokens: Some(0),
        ..Default::default()
    });
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(main_msg)],
        vec![ModelEvent::Message(second_msg)],
    ]));

    let mut session = env.start(
        host_config("host-model", Some("bypass")),
        "host-model",
        Some(provider),
        env.options(),
        RuntimeHooks::new(),
    );
    session
        .run_turn("first", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();

    // Run an auxiliary background job against the same session store.
    let mut aux_msg = Message::assistant_text("aux done");
    aux_msg.model = Some("aux-resolved-model".to_string());
    aux_msg.usage = Some(Usage {
        input_tokens: 90_000,
        output_tokens: 500,
        cache_read_input_tokens: Some(0),
        cache_creation_input_tokens: Some(0),
        ..Default::default()
    });
    let aux_provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        aux_msg,
    )]]));
    let executor = Arc::new(RuntimeJobExecutor::new(
        session.store(),
        ExtensionRuntimeSettings::default(),
    ));
    executor.set_model_context(Some(ModelRuntimeContext {
        provider: aux_provider,
        model: "aux-alias".to_string(),
        params: ModelParams::default(),
        max_output_tokens: None,
        execution: None,
    }));
    let job_service =
        ScopedJobService::new().with_runtime_handle(tokio::runtime::Handle::current());
    job_service.set_executor(executor);
    let scope = AbiExecutionScope::root(session.session_id());
    let job_id = job_service
        .submit_model_job(
            &scope,
            "ext-bg",
            1,
            json!({
                "purpose": "bg-work",
                "messages": [{ "role": "user", "content": [{ "type": "text", "text": "go" }] }]
            }),
        )
        .await
        .unwrap();
    for _ in 0..200 {
        if let Some(rec) = job_service.get_record(session.session_id(), &job_id)
            && rec.status == JobStatus::Completed
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    // Parent context_usage and latest_usage remain completely untouched by auxiliary job.
    assert_eq!(session.latest_usage().unwrap(), Some(main_usage));
    let ctx = session.context_usage().unwrap().unwrap();
    assert_eq!(ctx.prompt_tokens, 20_000);
    assert_eq!(ctx.cache_read_input_tokens, Some(18_000));
    assert_eq!(ctx.session_cache_read_tokens, Some(18_000));
    assert_eq!(ctx.session_prompt_tokens, Some(20_000));

    // Explicit epoch switch produces a ContextEpochSwitched event on next turn.
    session.reset_context_epoch(loom_runtime::EpochSwitchReason::ExplicitReset);
    session
        .run_turn("second", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    let events = session.request_projector().drain_context_events();
    assert!(
        events.iter().any(|e| matches!(
            e,
            SessionEvent::ContextEpochSwitched { reason, .. } if reason == "explicit_reset"
        )),
        "expected ContextEpochSwitched event, got {events:?}"
    );
}
