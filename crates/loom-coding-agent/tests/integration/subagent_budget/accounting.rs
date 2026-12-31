use super::*;

#[test]
fn config_parses_merges_validates_and_resolves_budget() {
    let parsed: Config = toml::from_str(
        r#"
[subagent.budget]
enabled = true
enforce_limit = false
limit_tokens = 1000
reminder_at_remaining_tokens = [800, 300]
sampling_token_weight = 2.0
prefill_token_weight = 0.5
"#,
    )
    .unwrap();
    let resolved = parsed.subagent.resolved_budget().unwrap();
    assert_eq!(resolved.limit_tokens, 1000);
    assert!(!resolved.enforce_limit);
    assert_eq!(resolved.reminder_at_remaining_tokens, vec![800, 300]);
    assert_eq!(resolved.sampling_token_weight, 2.0);
    assert_eq!(resolved.prefill_token_weight, 0.5);

    let minimal: Config = toml::from_str(
        r#"
[subagent.budget]
enabled = true
limit_tokens = 100
"#,
    )
    .unwrap();
    let resolved = minimal.subagent.resolved_budget().unwrap();
    assert!(resolved.enforce_limit);
    assert!(resolved.reminder_at_remaining_tokens.is_empty());
    assert_eq!(resolved.sampling_token_weight, 1.0);
    assert_eq!(resolved.prefill_token_weight, 1.0);

    let disabled: Config = toml::from_str(
        r#"
[subagent.budget]
enabled = false
limit_tokens = 100
"#,
    )
    .unwrap();
    assert!(disabled.subagent.resolved_budget().is_none());

    let mut base = Config {
        trust_project: true,
        ..Config::default()
    };
    base.subagent.budget = Some(SubagentBudgetSettings {
        enabled: Some(true),
        enforce_limit: None,
        limit_tokens: Some(1000),
        reminder_at_remaining_tokens: Some(vec![500]),
        sampling_token_weight: Some(2.0),
        prefill_token_weight: None,
    });
    let mut overlay = Config {
        trust_project: true,
        ..Config::default()
    };
    overlay.subagent.budget = Some(SubagentBudgetSettings {
        enabled: None,
        enforce_limit: Some(false),
        limit_tokens: Some(2000),
        reminder_at_remaining_tokens: None,
        sampling_token_weight: None,
        prefill_token_weight: Some(0.5),
    });
    let merged = base.merged_with(&overlay).subagent.budget.unwrap();
    assert_eq!(merged.enabled, Some(true));
    assert_eq!(merged.enforce_limit, Some(false));
    assert_eq!(merged.limit_tokens, Some(2000));
    assert_eq!(merged.reminder_at_remaining_tokens, Some(vec![500]));
    assert_eq!(merged.sampling_token_weight, Some(2.0));
    assert_eq!(merged.prefill_token_weight, Some(0.5));

    let valid = |budget: SubagentBudgetSettings| {
        let mut config = test_config();
        config.subagent.budget = Some(budget);
        validate_subagent_config(&config, &build_catalog(&config), "openai")
    };
    assert!(valid(budget_settings(true, true, None, None)).is_err());
    assert!(valid(budget_settings(true, true, Some(0), None)).is_err());
    assert!(valid(budget_settings(false, true, Some(0), None)).is_err());
    assert!(valid(budget_settings(true, true, Some(100), Some(vec![0]))).is_err());
    assert!(valid(budget_settings(true, true, Some(100), Some(vec![100]))).is_err());
    let mut negative_weight = budget_settings(true, true, Some(100), None);
    negative_weight.prefill_token_weight = Some(-0.1);
    assert!(valid(negative_weight).is_err());
    let mut nan_weight = budget_settings(true, true, Some(100), None);
    nan_weight.sampling_token_weight = Some(f64::NAN);
    assert!(valid(nan_weight).is_err());
    assert!(valid(budget_settings(true, true, Some(100), Some(vec![1, 99]))).is_ok());

    let unknown: Result<Config, _> =
        toml::from_str("[subagent.budget]\nenabled = true\nnope = 1\n");
    assert!(unknown.is_err());
}

#[tokio::test]
async fn advisory_budget_records_usage_without_failing_turn() {
    let (_dir, ws) = workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![usage_text("ok", 5, 100)]));
    let mut session = CodingSession::builder(&ws)
        .config(budget_config(false, 10, vec![]))
        .provider(provider.clone() as Arc<dyn ModelProvider>)
        .build()
        .unwrap();
    let mut events = Vec::new();
    let end = session
        .run_turn("hello", CancellationToken::new(), &mut |event| {
            events.push(event.clone())
        })
        .await
        .unwrap();
    assert_eq!(end, AgentEndReason::Completed);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::Error { .. })),
        "{events:?}"
    );
    let budget = session.budget().unwrap();
    assert_eq!(budget.used_weighted_tokens(), 105.0);
    assert_eq!(budget.remaining_tokens(), 0.0);
    assert!(!budget.is_exhausted());
}

#[tokio::test]
async fn enforced_budget_ends_turn_with_non_retryable_error_and_no_retry() {
    let (_dir, ws) = workspace();
    let mut config = budget_config(true, 10, vec![]);
    config.retry = RetrySettings {
        max_retries: Some(3),
        initial_backoff_ms: Some(1),
        max_backoff_ms: Some(1),
        jitter: Some(false),
    };
    let provider = Arc::new(ScriptedProvider::new(vec![usage_text("over", 0, 100)]));
    let mut session = CodingSession::builder(&ws)
        .config(config)
        .provider(provider.clone() as Arc<dyn ModelProvider>)
        .build()
        .unwrap();
    let mut events = Vec::new();
    let end = session
        .run_turn("hello", CancellationToken::new(), &mut |event| {
            events.push(event.clone())
        })
        .await
        .unwrap();
    assert_eq!(end, AgentEndReason::Error);
    assert_eq!(provider.requests().len(), 1, "budget error must not retry");
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::RetryStart { .. })),
        "{events:?}"
    );
    let error = events
        .iter()
        .find_map(|event| match event {
            AgentEvent::Error { error } => Some(error.clone()),
            _ => None,
        })
        .expect("budget error event");
    assert!(!error.retryable);
    assert!(
        error.message.contains("budget exceeded"),
        "{}",
        error.message
    );
    let budget = session.budget().unwrap();
    assert!(budget.is_exhausted());
    assert_eq!(budget.remaining_tokens(), 0.0);
}

#[tokio::test]
async fn reminder_tracks_remaining_tokens_and_never_persists() {
    let (_dir, ws) = workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        usage_text("one", 100, 100),
        usage_text("two", 100, 300),
        usage_text("three", 100, 150),
        usage_text("four", 0, 0),
    ]));
    let mut session = CodingSession::builder(&ws)
        .config(budget_config(false, 1000, vec![800, 600, 300]))
        .provider(provider.clone() as Arc<dyn ModelProvider>)
        .build()
        .unwrap();
    for text in ["u1", "u2", "u3", "u4"] {
        assert_eq!(run(&mut session, text).await, AgentEndReason::Completed);
    }
    let requests = provider.requests();
    assert_eq!(requests.len(), 4);
    assert!(reminder_message(&requests[0]).is_none());
    assert_eq!(
        reminder_message(&requests[1]).as_deref(),
        Some(expects_reminder(800).as_str())
    );
    assert_eq!(
        reminder_message(&requests[2]).as_deref(),
        Some(expects_reminder(400).as_str())
    );
    assert_eq!(
        reminder_message(&requests[3]).as_deref(),
        Some(expects_reminder(150).as_str())
    );
    assert_eq!(session.budget().unwrap().used_weighted_tokens(), 850.0);
    let entries = session_entries(&session);
    assert!(
        !contains_reminder_text(&entries),
        "session log must never store reminder text"
    );
}

#[tokio::test]
async fn budget_reminder_activates_in_s3_without_prefix_diverged_epoch_switch() {
    use std::sync::Mutex;

    struct RecordingObserver {
        reports: Mutex<Vec<loom_runtime::ContextReport>>,
    }

    impl loom_runtime::ContextReportObserver for RecordingObserver {
        fn on_report(&self, report: &loom_runtime::ContextReport) {
            self.reports.lock().unwrap().push(report.clone());
        }
    }

    let (_dir, ws) = workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        usage_text("one", 100, 100),
        usage_text("two", 100, 300),
        usage_text("three", 50, 50),
    ]));
    let mut session = CodingSession::builder(&ws)
        .config(budget_config(false, 1000, vec![800, 400]))
        .provider(provider.clone() as Arc<dyn ModelProvider>)
        .build()
        .unwrap();
    let observer = Arc::new(RecordingObserver {
        reports: Mutex::new(Vec::new()),
    });
    session.set_context_report_observer(Some(observer.clone()));

    for text in ["u1", "u2", "u3"] {
        assert_eq!(run(&mut session, text).await, AgentEndReason::Completed);
    }
    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    assert!(reminder_message(&requests[0]).is_none());
    assert_eq!(
        reminder_message(&requests[1]).as_deref(),
        Some(expects_reminder(800).as_str())
    );
    assert_eq!(
        reminder_message(&requests[2]).as_deref(),
        Some(expects_reminder(400).as_str())
    );

    let reports = observer.reports.lock().unwrap().clone();
    assert_eq!(reports.len(), 3);
    assert_eq!(reports[0].context_epoch, 1);
    assert_eq!(reports[1].context_epoch, 1);
    assert_eq!(reports[2].context_epoch, 1);
    for report in &reports[1..] {
        assert_eq!(
            report.epoch_switch_reason, None,
            "activating or updating S3 budget reminder must not switch context epoch: {report:?}"
        );
        assert_eq!(report.first_unexpected_divergence, None);
    }
}

#[tokio::test]
async fn provider_budget_units_charge_units_instead_of_weighted_tokens() {
    let (_dir, ws) = workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![usage_text_with_units(
        "ok", 100, 100, 12.5,
    )]));
    let mut session = CodingSession::builder(&ws)
        .config(budget_config(false, 1000, vec![]))
        .provider(provider as Arc<dyn ModelProvider>)
        .build()
        .unwrap();
    assert_eq!(run(&mut session, "hello").await, AgentEndReason::Completed);
    let budget = session.budget().unwrap();
    assert_eq!(
        budget.used_weighted_tokens(),
        12.5,
        "provider units must replace weighted tokens (which would be 200)"
    );
    assert_eq!(budget.remaining_tokens(), 987.5);
}

#[tokio::test]
async fn summarizer_budget_units_charge_units_instead_of_weighted_tokens() {
    let (_dir, ws) = workspace();
    let mut config = budget_config(false, 1000, vec![]);
    config.compaction = Some(CompactionSettings {
        reserve_ratio: None,
        keep_turns: Some(1),
        keep_recent_tokens: None,
    });
    let provider = Arc::new(ScriptedProvider::new(vec![
        usage_text("one", 100, 50),
        usage_text("two", 100, 50),
        usage_text_with_units("summary text", 100, 200, 42.5),
    ]));
    let mut session = CodingSession::builder(&ws)
        .config(config)
        .provider(provider as Arc<dyn ModelProvider>)
        .build()
        .unwrap();
    assert_eq!(run(&mut session, "u1").await, AgentEndReason::Completed);
    assert_eq!(run(&mut session, "u2").await, AgentEndReason::Completed);
    assert_eq!(session.budget().unwrap().used_weighted_tokens(), 300.0);
    session
        .compact(true)
        .await
        .unwrap()
        .expect("compaction entry");
    assert_eq!(
        session.budget().unwrap().used_weighted_tokens(),
        342.5,
        "summarizer provider units must replace weighted tokens (which would add 300)"
    );
}

#[tokio::test]
async fn compaction_usage_is_charged_and_reminder_reflects_remaining() {
    let (_dir, ws) = workspace();
    let mut config = budget_config(false, 1000, vec![800]);
    config.compaction = Some(CompactionSettings {
        reserve_ratio: None,
        keep_turns: Some(1),
        keep_recent_tokens: None,
    });
    let provider = Arc::new(ScriptedProvider::new(vec![
        usage_text("one", 100, 50),
        usage_text("two", 100, 50),
        usage_text("summary text", 100, 200),
        usage_text("three", 10, 0),
    ]));
    let mut session = CodingSession::builder(&ws)
        .config(config)
        .provider(provider.clone() as Arc<dyn ModelProvider>)
        .build()
        .unwrap();
    assert_eq!(run(&mut session, "u1").await, AgentEndReason::Completed);
    assert_eq!(run(&mut session, "u2").await, AgentEndReason::Completed);
    assert_eq!(session.budget().unwrap().used_weighted_tokens(), 300.0);

    session
        .compact(true)
        .await
        .unwrap()
        .expect("compaction entry");
    assert_eq!(
        session.budget().unwrap().used_weighted_tokens(),
        600.0,
        "summarizer usage must be charged to the shared budget"
    );
    assert_eq!(session.budget().unwrap().remaining_tokens(), 400.0);

    assert_eq!(run(&mut session, "u3").await, AgentEndReason::Completed);
    let requests = provider.requests();
    assert_eq!(requests.len(), 4);
    assert!(reminder_message(&requests[1]).is_none());
    assert_eq!(
        reminder_message(&requests[3]).as_deref(),
        Some(expects_reminder(400).as_str()),
        "reminder after compaction must reflect current remaining tokens"
    );
    assert_eq!(session.budget().unwrap().used_weighted_tokens(), 610.0);
    assert!(!contains_reminder_text(&session_entries(&session)));
}

#[tokio::test]
async fn foreground_child_exhaustion_ends_child_with_parent_continuing_then_failing() {
    let (_dir, ws) = workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            serde_json::json!({"prompt": "task", "subagent": "general-purpose"}),
        )]),
        usage_text("child reply", 10, 200),
        usage_text("parent reply", 0, 1),
    ]));
    let mut session = CodingSession::builder(&ws)
        .config(budget_config(true, 100, vec![]))
        .provider(provider.clone() as Arc<dyn ModelProvider>)
        .build()
        .unwrap();
    let mut events = Vec::new();
    let end = session
        .run_turn("delegate", CancellationToken::new(), &mut |event| {
            events.push(event.clone())
        })
        .await
        .unwrap();
    assert_eq!(end, AgentEndReason::Error);
    assert_eq!(
        provider.requests().len(),
        2,
        "parent must stop before making another model call once budget is exhausted"
    );
    let delegate_result = tool_result_text(&session, "delegate");
    assert!(
        delegate_result.contains("budget exceeded"),
        "{delegate_result}"
    );
    let error = events
        .iter()
        .find_map(|event| match event {
            AgentEvent::Error { error } => Some(error.clone()),
            _ => None,
        })
        .expect("parent budget error");
    assert!(
        error.message.contains("budget exceeded"),
        "{}",
        error.message
    );
    let budget = session.budget().unwrap();
    assert!(budget.is_exhausted());
    assert_eq!(
        budget.used_weighted_tokens(),
        210.0,
        "child usage (210) already exhausted the budget before parent's next call"
    );
}

#[tokio::test]
async fn background_child_exhaustion_emits_failed_notification() {
    let (_dir, ws) = workspace();
    let mut config = budget_config(true, 100, vec![]);
    add_child_model_definition(
        &mut config,
        "worker",
        "child-model",
        worker_definition("child-model"),
    );
    let provider = Arc::new(RoutingProvider::new());
    provider.gate_next("child-model");
    provider.push(
        "test-model",
        tool_call(
            "call_bg",
            "delegate",
            serde_json::json!({"prompt": "task", "subagent": "worker", "run_in_background": true}),
        ),
    );
    provider.push_text("test-model", "parent done");
    provider.push("child-model", usage_text("child reply", 10, 200));
    let mut session = CodingSession::builder(&ws)
        .config(config)
        .provider(provider.clone() as Arc<dyn ModelProvider>)
        .build()
        .unwrap();
    assert_eq!(run(&mut session, "start").await, AgentEndReason::Completed);
    assert!(
        wait_until(TIMEOUT, || provider.request_count("child-model") == 1).await,
        "background child request was not started"
    );
    provider.release_gate("child-model");
    let store = session.store();
    let notification = wait_for_notification(
        &store,
        session.session_id(),
        SubagentNotificationKind::Failed,
        TIMEOUT,
    )
    .await;
    let EntryKind::SubagentNotification { text, .. } = &notification else {
        panic!("expected failed notification");
    };
    assert!(text.contains("budget exceeded"), "{text}");
    assert_eq!(provider.requests_for("child-model").len(), 1);
    assert!(session.budget().unwrap().is_exhausted());
}

#[tokio::test]
async fn exhaustion_does_not_cancel_sibling_and_new_delegation_fails_on_own_response() {
    let (_dir, ws) = workspace();
    let mut config = budget_config(true, 100, vec![]);
    add_child_model_definition(
        &mut config,
        "exhaust",
        "exhaust-model",
        worker_definition("exhaust-model"),
    );
    add_child_model_definition(
        &mut config,
        "slow",
        "slow-model",
        worker_definition("slow-model"),
    );
    let provider = Arc::new(RoutingProvider::new());
    provider.gate_next("exhaust-model");
    provider.gate_next("slow-model");
    provider.push_calls(
        "test-model",
        vec![
            (
                "call_a",
                "delegate",
                serde_json::json!({"prompt": "a", "subagent": "exhaust", "run_in_background": true}),
            ),
            (
                "call_b",
                "delegate",
                serde_json::json!({"prompt": "b", "subagent": "slow", "run_in_background": true}),
            ),
        ],
    );
    provider.push_text("test-model", "parent done");
    provider.push("exhaust-model", usage_text("a reply", 10, 200));
    provider.push("slow-model", usage_text("b reply", 0, 0));
    let mut session = CodingSession::builder(&ws)
        .config(config)
        .provider(provider.clone() as Arc<dyn ModelProvider>)
        .build()
        .unwrap();
    assert_eq!(run(&mut session, "start").await, AgentEndReason::Completed);
    assert!(
        wait_until(TIMEOUT, || {
            provider.request_count("exhaust-model") == 1
                && provider.request_count("slow-model") == 1
        })
        .await,
        "both background children must reach the provider"
    );
    provider.release_gate("exhaust-model");
    let store = session.store();
    wait_for_notification(
        &store,
        session.session_id(),
        SubagentNotificationKind::Failed,
        TIMEOUT,
    )
    .await;
    let first_entries = load_entries(&store, session.session_id());
    let after_first = notification_entries(&first_entries);
    let failed: Vec<_> = after_first
        .iter()
        .filter(|(_, kind, text, _)| {
            *kind == SubagentNotificationKind::Failed && text.contains("budget exceeded")
        })
        .collect();
    assert_eq!(failed.len(), 1);
    assert_eq!(
        provider.requests_for("slow-model").len(),
        1,
        "sibling must remain running and not be cancelled by the failed child"
    );

    provider.release_gate("slow-model");
    let notifications = wait_for_notification_count(
        &store,
        session.session_id(),
        SubagentNotificationKind::Failed,
        2,
        TIMEOUT,
    )
    .await;
    let ids: std::collections::HashSet<_> = notifications
        .iter()
        .filter_map(|entry| match entry {
            EntryKind::SubagentNotification {
                child_session_id,
                text,
                ..
            } if text.contains("budget exceeded") => Some(child_session_id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(ids.len(), 2, "both spawned children failed independently");
    assert_eq!(
        provider.requests_for("slow-model").len(),
        1,
        "slow child fails on its own response rather than being blocked at spawn"
    );
}

#[tokio::test]
async fn budget_exhaustion_persists_final_message_and_usage_and_skips_tool_calls() {
    let (_dir, ws) = workspace();
    let mut config = budget_config(true, 10, vec![]);
    config.retry = RetrySettings {
        max_retries: Some(3),
        initial_backoff_ms: Some(1),
        max_backoff_ms: Some(1),
        jitter: Some(false),
    };
    let mut final_msg = Message::assistant(vec![
        loom_core::ContentBlock::text("final text before budget halt"),
        loom_core::ContentBlock::tool_call(
            "call_after_budget",
            "bash",
            serde_json::json!({"command": "echo must-not-run"}),
        ),
    ]);
    final_msg.stop_reason = Some(loom_core::StopReason::ToolUse);
    final_msg.usage = Some(Usage {
        input_tokens: 7,
        output_tokens: 15,
        cache_read_input_tokens: None,
        cache_creation_input_tokens: None,
        cache_creation_5m_input_tokens: None,
        cache_creation_1h_input_tokens: None,
        budget_units: None,
        reasoning_tokens: None,
    });
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        final_msg,
    )]]));
    let mut session = CodingSession::builder(&ws)
        .config(config)
        .provider(provider.clone() as Arc<dyn ModelProvider>)
        .build()
        .unwrap();

    let mut events = Vec::new();
    let end = session
        .run_turn("hello", CancellationToken::new(), &mut |event| {
            events.push(event.clone())
        })
        .await
        .unwrap();

    assert_eq!(end, AgentEndReason::Error);
    assert_eq!(provider.requests().len(), 1, "must not retry budget error");
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::ToolExecutionStart { .. })),
        "tool calls on exhausted assistant message must not execute: {events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::RetryStart { .. })),
        "must not retry: {events:?}"
    );

    let entries = session_entries(&session);
    let assistant = entries
        .iter()
        .find_map(|entry| match entry {
            EntryKind::Message { message } if message.role == loom_core::Role::Assistant => {
                Some(message)
            }
            _ => None,
        })
        .expect("final assistant message must be persisted");
    // After migrating off retired `after_assistant_message` to the
    // `model.response` hook (`after_provider_response`), exhausting the budget
    // interrupts the message with `StopReason::Error` while still persisting
    // its content and usage and skipping tool calls.
    assert_eq!(assistant.stop_reason, Some(loom_core::StopReason::Error));
    assert!(assistant.content.iter().any(|block| matches!(
        block,
        loom_core::ContentBlock::Text { text } if text == "final text before budget halt"
    )));

    let recorded_usage = entries
        .iter()
        .find_map(|entry| match entry {
            EntryKind::Usage { usage, .. } => Some(*usage),
            _ => None,
        })
        .expect("final Usage entry must be persisted");
    assert_eq!(recorded_usage.input_tokens, 7);
    assert_eq!(recorded_usage.output_tokens, 15);

    let report = session.cost_report().unwrap();
    assert_eq!(report.models.len(), 1);
    assert_eq!(report.models[0].input_tokens, 7);
    assert_eq!(report.models[0].output_tokens, 15);
}
