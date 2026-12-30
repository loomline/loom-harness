use loom_core::CancellationToken;

use super::*;

fn call_and_result(
    id: &str,
    name: &str,
    args: Value,
    output: &str,
    is_error: bool,
    synthetic: bool,
) -> [Message; 2] {
    let result = if synthetic {
        ContentBlock::synthetic_tool_result(
            id,
            Some(name.to_string()),
            vec![ContentBlock::text(output)],
            is_error,
        )
    } else {
        ContentBlock::tool_result(
            id,
            Some(name.to_string()),
            vec![ContentBlock::text(output)],
            is_error,
        )
    };
    [
        Message::assistant(vec![ContentBlock::tool_call(id, name, args)]),
        Message::tool_results(vec![result]),
    ]
}

fn call_and_structured_error(
    id: &str,
    name: &str,
    args: Value,
    output: &str,
    failure: ToolFailure,
) -> [Message; 2] {
    let result = ContentBlock::ToolResult {
        tool_call_id: id.to_string(),
        tool_name: Some(name.to_string()),
        content: vec![ContentBlock::text(output)],
        is_error: true,
        synthetic: false,
        failure: Some(failure),
    };
    [
        Message::assistant(vec![ContentBlock::tool_call(id, name, args)]),
        Message::tool_results(vec![result]),
    ]
}

fn make_payload(id: &str, name: &str, args: Value) -> ToolCallPayload {
    ToolCallPayload {
        call_id: id.to_string(),
        tool_name: name.to_string(),
        arguments: args,
        cancel: CancellationToken::new(),
        spec: loom_core::ToolSpec {
            name: name.to_string(),
            description: "test".to_string(),
            parameters: json!({"type": "object"}),
            timeout: None,
            execution_mode: loom_core::ExecutionMode::Parallel,
            exposure: loom_core::ToolExposure::Direct,
            namespace: None,
            default_active: true,
            annotations: loom_core::ToolAnnotations::default(),
            result_compactability: loom_core::ResultCompactability::default(),
        },
        origin: None,
        namespace: None,
        exposure: loom_core::ToolExposure::Direct,
        annotations: loom_core::ToolAnnotations::default(),
        read_only: false,
    }
}

#[test]
fn canonical_json_hash_ignores_object_key_insertion_order() {
    let a: Value = serde_json::from_str(r#"{"z":1,"a":{"d":4,"c":3}}"#).unwrap();
    let b: Value = serde_json::from_str(r#"{"a":{"c":3,"d":4},"z":1}"#).unwrap();
    assert_eq!(canonical_value_digest(&a), canonical_value_digest(&b));
}

#[test]
fn ignores_synthetic_tool_results() {
    let guard = FailureLoopGuard::default();
    let mut messages = vec![Message::user("go")];
    messages.extend(call_and_result(
        "c1",
        "run",
        json!({"a": 1}),
        "err",
        true,
        false,
    ));
    messages.extend(call_and_result(
        "c2",
        "run",
        json!({"a": 1}),
        "err",
        true,
        true,
    ));
    assert!(guard.detect(&messages).is_none());
}

#[test]
fn varying_error_text_with_same_tool_failure_class_triggers_nudge() {
    let guard = FailureLoopGuard::default();
    let failure = ToolFailure::from_error(
        &LoomError::new(ErrorKind::ToolError, "first")
            .with_phase(ErrorPhase::Tool)
            .with_details(json!({"code": "e_conn"})),
        FailureOrigin::Tool,
        SideEffectState::None,
        None,
    );
    let mut messages = vec![Message::user("go")];
    messages.extend(call_and_structured_error(
        "c1",
        "fetch",
        json!({"url": "https://example.invalid"}),
        "connection reset at attempt 1 (nonce 111)",
        failure.clone(),
    ));
    messages.extend(call_and_structured_error(
        "c2",
        "fetch",
        json!({"url": "https://example.invalid"}),
        "connection reset at attempt 2 (nonce 999)",
        failure,
    ));
    let item = guard
        .detect(&messages)
        .expect("same failure class triggers");
    assert_eq!(item.provenance.source, LOOP_GUARD_SOURCE);
    assert_eq!(item.priority, PRIORITY_LOOP_GUARD);
}

#[test]
fn interleaved_a_b_a_b_errors_trigger_loop_guard() {
    let guard = FailureLoopGuard::default();
    let mut messages = vec![Message::user("go")];
    messages.extend(call_and_result(
        "c1",
        "alpha",
        json!({}),
        "boom",
        true,
        false,
    ));
    messages.extend(call_and_result(
        "c2",
        "beta",
        json!({}),
        "bang",
        true,
        false,
    ));
    messages.extend(call_and_result(
        "c3",
        "alpha",
        json!({}),
        "boom",
        true,
        false,
    ));
    messages.extend(call_and_result(
        "c4",
        "beta",
        json!({}),
        "bang",
        true,
        false,
    ));
    let item = guard
        .detect(&messages)
        .expect("interleaved A-B-A-B triggers");
    let text = match &item.content[0] {
        ContentBlock::Text { text } => text,
        _ => panic!("expected text"),
    };
    assert!(
        text.contains("repeated 2 times within the last 4 calls"),
        "{text}"
    );
}

#[test]
fn respects_window_size_and_disabled_config() {
    let mut messages = vec![Message::user("go")];
    for i in 0..4 {
        messages.extend(call_and_result(
            &format!("c{i}"),
            "poll",
            json!({}),
            "pending",
            false,
            false,
        ));
    }
    assert!(FailureLoopGuard::default().detect(&messages).is_some());
    assert!(
        FailureLoopGuard::new(FailureLoopConfig::default().with_window_size(3))
            .detect(&messages)
            .is_none()
    );
    assert!(
        FailureLoopGuard::new(FailureLoopConfig::disabled())
            .detect(&messages)
            .is_none()
    );
}

#[test]
fn max_nudges_caps_only_delivered_s3_items_and_aborted_or_dropped_requests_do_not_burn() {
    let cfg = FailureLoopConfig::default().with_max_nudges(2);
    let mut state = FailureLoopState::new();
    let mut messages = vec![Message::user("go")];
    messages.extend(call_and_result(
        "c1",
        "fail",
        json!({}),
        "boom",
        true,
        false,
    ));
    messages.extend(call_and_result(
        "c2",
        "fail",
        json!({}),
        "boom",
        true,
        false,
    ));

    // Aborted / never-accepted request: select_nudge without record_nudge_sent burns 0.
    let first = state.select_nudge(&messages, cfg).expect("nudge 1");
    assert_eq!(state.stats().nudges_emitted, 0);

    // Request accepted, but S3BudgetGate dropped the nudge: burns 0.
    assert!(!state.record_nudge_sent(&[], &[]));
    assert_eq!(state.stats().nudges_emitted, 0);

    // Spoofed/replaced text under the same provenance does not burn.
    let _ = state.select_nudge(&messages, cfg).expect("nudge 1 retry");
    let spoofed =
        Message::user("completely different content").with_provenance(first.provenance.clone());
    assert!(!state.record_nudge_sent(&[spoofed], &[]));
    assert_eq!(state.stats().nudges_emitted, 0);

    // Accepted request carrying the wrapped nudge burns 1.
    let item1 = state.select_nudge(&messages, cfg).expect("nudge 1 sent");
    let wrapped_text = format!(
        "[context-item source=\"runtime:loop_guard\" trust=\"trusted\" kind=\"loop_guard\"]\n{}\n[/context-item]",
        match &item1.content[0] {
            ContentBlock::Text { text } => text.as_str(),
            _ => panic!("expected text"),
        }
    );
    let delivered1 = Message::user(wrapped_text).with_provenance(item1.provenance.clone());
    assert!(state.record_nudge_sent(&[delivered1], &[]));
    assert_eq!(state.stats().nudges_emitted, 1);

    // Calling record_nudge_sent again without a new select_nudge is a no-op (retry safety).
    assert!(!state.record_nudge_sent(&[], &[]));
    assert_eq!(state.stats().nudges_emitted, 1);

    // Second accepted nudge reaches max_nudges=2.
    let item2 = state.select_nudge(&messages, cfg).expect("nudge 2 sent");
    let delivered2 = Message::new(Role::User, item2.content).with_provenance(item2.provenance);
    let meta2 = vec![EphemeralItemMeta {
        priority: PRIORITY_LOOP_GUARD,
        dedupe_key: Some(LOOP_GUARD_SOURCE.to_string()),
        estimated_tokens: None,
        content_digest: String::new(),
        provenance: delivered2.provenance.clone(),
    }];
    assert!(state.record_nudge_sent(&[delivered2], &meta2));
    assert!(state.select_nudge(&messages, cfg).is_none());
    assert_eq!(state.stats().nudges_emitted, 2);
}

#[tokio::test]
async fn deny_to_model_ask_reset_and_abort_run_escalations() {
    let fail_res = || {
        ToolResult::error_kind(ErrorKind::ToolError, "boom")
            .with_origin(FailureOrigin::Tool)
            .with_side_effect(SideEffectState::None)
    };

    // DenyToModel returns Conflict + repeated_failure_loop.
    let cfg = Arc::new(Mutex::new(
        FailureLoopConfig::default()
            .with_escalate_after(2)
            .with_escalation(LoopEscalation::DenyToModel),
    ));
    let state = Arc::new(Mutex::new(FailureLoopState::new()));
    let hook = RuntimeFailureLoopGuardHook::new(Arc::clone(&cfg), Arc::clone(&state));
    let ctx = loom_core::ReadonlyContext::default();
    for i in 1..=2 {
        let mut call = make_payload(&format!("c{i}"), "fail", json!({"k": 1}));
        assert_eq!(
            hook.before_tool_call(&ctx, &mut call).await.unwrap(),
            ToolGate::Allow
        );
        let mut res = fail_res();
        hook.after_tool_call(&ctx, &call, &mut res).await.unwrap();
    }
    let mut call3 = make_payload("c3", "fail", json!({"k": 1}));
    let err = hook.before_tool_call(&ctx, &mut call3).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Conflict);
    assert_eq!(
        err.details
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str),
        Some("repeated_failure_loop")
    );

    // Ask escalation resets counter once approved call runs after_tool_call.
    *cfg.lock().unwrap() = FailureLoopConfig::default()
        .with_escalate_after(2)
        .with_escalation(LoopEscalation::Ask);
    let mut call4 = make_payload("c4", "fail", json!({"k": 1}));
    assert!(matches!(
        hook.before_tool_call(&ctx, &mut call4).await.unwrap(),
        ToolGate::Ask { .. }
    ));
    let mut approved_res = fail_res();
    hook.after_tool_call(&ctx, &call4, &mut approved_res)
        .await
        .unwrap();
    let mut call5 = make_payload("c5", "fail", json!({"k": 1}));
    assert_eq!(
        hook.before_tool_call(&ctx, &mut call5).await.unwrap(),
        ToolGate::Allow
    );

    // AbortRun returns ToolGate::AbortRun and records harness FailureRecord.
    *cfg.lock().unwrap() = FailureLoopConfig::default()
        .with_escalate_after(1)
        .with_escalation(LoopEscalation::AbortRun);
    let mut call6 = make_payload("c6", "fail", json!({"k": 1}));
    assert!(matches!(
        hook.before_tool_call(&ctx, &mut call6).await.unwrap(),
        ToolGate::AbortRun { .. }
    ));
    let record = state
        .lock()
        .unwrap()
        .take_last_abort_record()
        .expect("abort record");
    assert_eq!(record.origin, FailureOrigin::Harness);
    assert_eq!(record.disposition, ErrorDisposition::AbortTurn);
}

#[test]
fn does_not_carry_stale_loop_warning_into_new_user_turn() {
    let guard = FailureLoopGuard::default();
    let mut messages = vec![Message::user("turn 1")];
    messages.extend(call_and_result(
        "c1",
        "fail",
        json!({}),
        "boom",
        true,
        false,
    ));
    messages.extend(call_and_result(
        "c2",
        "fail",
        json!({}),
        "boom",
        true,
        false,
    ));
    assert!(guard.detect(&messages).is_some());

    messages.push(Message::assistant_text("giving up on turn 1"));
    messages.push(Message::user("start a different task"));
    assert!(guard.detect(&messages).is_none());
}

#[tokio::test]
async fn disabled_tier_and_in_flight_cleanup() {
    let ok_res = || ToolResult::text("same");
    let cfg = Arc::new(Mutex::new(
        FailureLoopConfig::default()
            .with_error_threshold(2)
            .with_non_error_threshold(0)
            .with_escalate_after(1)
            .with_escalation(LoopEscalation::DenyToModel),
    ));
    let state = Arc::new(Mutex::new(FailureLoopState::new()));
    let hook = RuntimeFailureLoopGuardHook::new(Arc::clone(&cfg), Arc::clone(&state));

    let ctx = loom_core::ReadonlyContext::default();
    let mut c1 = make_payload("c1", "ok", json!({}));
    assert_eq!(
        hook.before_tool_call(&ctx, &mut c1).await.unwrap(),
        ToolGate::Allow
    );
    let mut r1 = ok_res();
    hook.after_tool_call(&ctx, &c1, &mut r1).await.unwrap();

    // non_error_threshold == 0 skips non-error entries in escalation check.
    let mut c2 = make_payload("c2", "ok", json!({}));
    assert_eq!(
        hook.before_tool_call(&ctx, &mut c2).await.unwrap(),
        ToolGate::Allow
    );
    assert_eq!(state.lock().unwrap().in_flight_counts(), (1, 0));

    // clear_in_flight drops both in-flight and pending-ask entries.
    state.lock().unwrap().clear_in_flight();
    assert_eq!(state.lock().unwrap().in_flight_counts(), (0, 0));

    // DenyToModel removes its own call id from in_flight_calls immediately.
    let mut c3 = make_payload("c3", "fail", json!({}));
    assert_eq!(
        hook.before_tool_call(&ctx, &mut c3).await.unwrap(),
        ToolGate::Allow
    );
    let mut fail = ToolResult::error_kind(ErrorKind::ToolError, "boom");
    hook.after_tool_call(&ctx, &c3, &mut fail).await.unwrap();
    let mut c4 = make_payload("c4", "fail", json!({}));
    assert!(hook.before_tool_call(&ctx, &mut c4).await.is_err());
    assert_eq!(state.lock().unwrap().in_flight_counts(), (0, 0));
}

#[test]
fn record_nudge_sent_rejects_untrusted_spoofed_provenance_and_meta() {
    let cfg = FailureLoopConfig::default().with_max_nudges(2);
    let mut state = FailureLoopState::new();
    let mut messages = vec![Message::user("go")];
    messages.extend(call_and_result(
        "c1",
        "fail",
        json!({}),
        "boom",
        true,
        false,
    ));
    messages.extend(call_and_result(
        "c2",
        "fail",
        json!({}),
        "boom",
        true,
        false,
    ));

    let item = state.select_nudge(&messages, cfg).expect("nudge 1");
    let untrusted_prov = MessageProvenance {
        source: LOOP_GUARD_SOURCE.to_string(),
        trust: ContextTrust::Untrusted,
        kind: LOOP_GUARD_KIND.to_string(),
    };
    let spoofed_msg =
        Message::new(Role::User, item.content.clone()).with_provenance(untrusted_prov.clone());
    assert!(
        !state.record_nudge_sent(&[spoofed_msg], &[]),
        "untrusted message provenance must not hijack record_nudge_sent"
    );
    assert_eq!(state.stats().nudges_emitted, 0);

    // Trusted message provenance paired with untrusted aligned meta must also be rejected.
    let _ = state.select_nudge(&messages, cfg).expect("nudge 1 retry");
    let trusted_msg = Message::new(Role::User, item.content).with_provenance(item.provenance);
    let untrusted_meta = vec![EphemeralItemMeta {
        priority: PRIORITY_LOOP_GUARD,
        dedupe_key: Some(LOOP_GUARD_SOURCE.to_string()),
        estimated_tokens: None,
        content_digest: String::new(),
        provenance: Some(untrusted_prov),
    }];
    assert!(
        !state.record_nudge_sent(&[trusted_msg], &untrusted_meta),
        "untrusted aligned ephemeral_tail_meta provenance must reject record_nudge_sent"
    );
    assert_eq!(state.stats().nudges_emitted, 0);
}
