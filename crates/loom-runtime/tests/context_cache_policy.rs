//! Regression tests for immutable-prefix defaults, opt-in hysteresis and
//! cache cost-benefit microcompaction, opt-in idle TTL, S3-inclusive pressure
//! evaluation, and batch media hysteresis in `RuntimeRequestProjector`.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use loom_core::{
    ContentBlock, ExecutionMode, MediaKind, MediaSource, Message, ModelParams, ProjectionInput,
    RequestProjector, ResultCompactability, Role, SystemPrompt, ToolAnnotations, ToolExposure,
    ToolSpec,
};
use loom_runtime::context::{AnchorState, EpochUsageAnchor, S3GateStats};
use loom_runtime::{EpochSwitchReason, RuntimeRequestProjector};
use loom_session::{
    DEFAULT_MICROCOMPACT_MIN_SAVINGS_TOKENS, EntryKind, MicroCompactionConfig, SessionStore,
};
use loom_testing::MemorySessionStore;
use serde_json::json;

fn read_tool_spec() -> ToolSpec {
    ToolSpec {
        name: "read".to_string(),
        description: "read file".to_string(),
        parameters: json!({"type": "object"}),
        timeout: None,
        execution_mode: ExecutionMode::Parallel,
        exposure: ToolExposure::Direct,
        namespace: None,
        default_active: true,
        annotations: ToolAnnotations {
            read_only_hint: true,
            ..ToolAnnotations::default()
        },
        result_compactability: ResultCompactability::Default,
    }
}

fn append_batch(
    store: &Arc<dyn SessionStore>,
    session_id: &str,
    messages: &mut Vec<Message>,
    call_id: &str,
    result_text: &str,
) {
    let call_msg = Message::assistant(vec![ContentBlock::tool_call(call_id, "read", json!({}))]);
    let res_msg = Message::tool_results(vec![ContentBlock::tool_result(
        call_id,
        Some("read".to_string()),
        vec![ContentBlock::text(result_text)],
        false,
    )]);
    store
        .append(
            session_id,
            EntryKind::Message {
                message: call_msg.clone(),
            },
        )
        .unwrap();
    store
        .append(
            session_id,
            EntryKind::Message {
                message: res_msg.clone(),
            },
        )
        .unwrap();
    messages.push(call_msg);
    messages.push(res_msg);
}

fn image_message(label: &str) -> Message {
    Message::new(
        Role::User,
        vec![
            ContentBlock::text(label),
            ContentBlock::Media {
                kind: MediaKind::Image,
                media_type: "image/png".to_string(),
                source: MediaSource::Base64 {
                    data: "aGVsbG8=".to_string(),
                },
                name: Some(format!("{label}.png")),
            },
        ],
    )
}

fn project(
    projector: &RuntimeRequestProjector,
    messages: &[Message],
    specs: &[ToolSpec],
) -> Vec<Message> {
    projector
        .project(
            &loom_core::ReadonlyContext::default(),
            &ProjectionInput {
                messages,
                system_prompt: &SystemPrompt::default(),
                tools: &[],
                tool_specs: specs,
                params: &ModelParams::default(),
                compaction_attempt: 0,
            },
        )
        .unwrap()
}

#[test]
fn default_projector_keeps_s2_prefix_immutable_past_soft_limit_and_idle_gap() {
    let store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let session_id = store.create().unwrap().id;
    let clock_now = Arc::new(Mutex::new(Instant::now()));
    let clock_reader = Arc::clone(&clock_now);
    let specs = [read_tool_spec()];

    let mut messages = vec![Message::user("start")];
    store
        .append(
            &session_id,
            EntryKind::Message {
                message: messages[0].clone(),
            },
        )
        .unwrap();

    // Seed 10 tool batches with very large output (~10k tokens each).
    for i in 0..10 {
        append_batch(
            &store,
            &session_id,
            &mut messages,
            &format!("c-{i}"),
            &"A".repeat(40_000),
        );
    }

    // Default MicroCompactionConfig has auto_pressure_enabled=false and default
    // idle_cache_ttl=None.
    let projector = RuntimeRequestProjector::new(
        Arc::clone(&store),
        Arc::new(Mutex::new(session_id.clone())),
        5,
    )
    .with_soft_limit_tokens(Some(1_000))
    .with_input_limit_tokens(Some(2_000))
    .with_clock(Arc::new(move || *clock_reader.lock().unwrap()));

    let p1 = project(&projector, &messages, &specs);
    let r1 = projector.last_report().unwrap();
    assert_eq!(r1.context_epoch, 1);
    assert_eq!(r1.microcompacted_count, 0);
    assert_eq!(p1, messages);

    // Advance past a long idle gap (30 minutes) and append another batch.
    *clock_now.lock().unwrap() += Duration::from_secs(1_800);
    append_batch(
        &store,
        &session_id,
        &mut messages,
        "c-10",
        &"B".repeat(40_000),
    );
    let p2 = project(&projector, &messages, &specs);
    let r2 = projector.last_report().unwrap();
    assert_eq!(r2.context_epoch, 1);
    assert_eq!(r2.epoch_switch_reason, None);
    assert_eq!(r2.microcompacted_count, 0);
    assert_eq!(p2, messages);
}

#[test]
fn opt_in_pressure_microcompact_blocks_net_negative_cache_payoff_and_allows_emergency() {
    let store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let session_id = store.create().unwrap().id;
    let specs = [read_tool_spec()];

    let mut messages = vec![Message::user("start")];
    store
        .append(
            &session_id,
            EntryKind::Message {
                message: messages[0].clone(),
            },
        )
        .unwrap();

    // Batch 0 is large enough to save ~9k tokens when compacted, but batches
    // 1..=5 hold ~150k chars (~37.5k tokens) of cached prefix after it.
    // With cache_payoff_turns = 3: 9k * 3 = 27k < 37.5k invalidated -> BLOCKED!
    append_batch(
        &store,
        &session_id,
        &mut messages,
        "c-0",
        &"X".repeat(38_000),
    );
    for i in 1..=5 {
        append_batch(
            &store,
            &session_id,
            &mut messages,
            &format!("c-{i}"),
            &"Y".repeat(30_000),
        );
    }

    let projector = RuntimeRequestProjector::new(
        Arc::clone(&store),
        Arc::new(Mutex::new(session_id.clone())),
        5,
    )
    .with_soft_limit_tokens(Some(45_000))
    .with_input_limit_tokens(Some(50_000))
    .with_microcompact_config(
        MicroCompactionConfig {
            keep_batches: 5,
            max_tool_result_chars: 2_000,
            min_savings_tokens: 1_000,
            ..MicroCompactionConfig::default()
        }
        .with_auto_pressure_enabled(true)
        .with_cache_payoff_turns(3)
        .with_emergency_pressure_ratio(0.92),
    );

    // Cold start populates committed prefix length with 6 batches.
    // Set soft_limit very high for the baseline commit, then lower to trigger
    // pressure evaluation against the warm cached prefix.
    projector.set_soft_limit_tokens(Some(500_000));
    project(&projector, &messages, &specs);
    assert_eq!(projector.last_report().unwrap().context_epoch, 1);

    // Lower soft_limit below current ~47k tokens, while keeping emergency_limit
    // above current tokens (input_limit = 55k -> emergency = 50.6k).
    // effective_min_savings = max(1_000, 0.15 * 55_000 = 8_250) = 8_250.
    // Savings (~9_000) >= 8_250, but 9_000 * 3 (27_000) < 37_500 invalidated!
    projector.set_input_limit_tokens(Some(55_000));
    projector.set_soft_limit_tokens(Some(40_000));
    messages.push(Message::user("follow-up"));
    let blocked = project(&projector, &messages, &specs);
    let r_blocked = projector.last_report().unwrap();
    assert_eq!(r_blocked.context_epoch, 1);
    assert_eq!(r_blocked.epoch_switch_reason, None);
    assert_eq!(r_blocked.microcompacted_count, 0);
    assert_eq!(blocked[2], messages[2]);

    // Raise pressure into the emergency band (input_limit = 50_000 -> emergency = 46_000).
    // Emergency band overrides the cache-payoff gate.
    projector.set_input_limit_tokens(Some(50_000));
    messages.push(Message::user("emergency-turn"));
    let _emergency = project(&projector, &messages, &specs);
    let r_emergency = projector.last_report().unwrap();
    assert_eq!(r_emergency.context_epoch, 2);
    assert_eq!(
        r_emergency.epoch_switch_reason,
        Some(EpochSwitchReason::Microcompact)
    );
    assert_eq!(r_emergency.microcompacted_count, 1);
}

#[test]
fn opt_in_pressure_cooldown_prevents_consecutive_thrashing_until_new_batches_or_drop() {
    let specs = [read_tool_spec()];
    let store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let sid = store.create().unwrap().id;
    let mut msgs = vec![Message::user("start")];
    store
        .append(
            &sid,
            EntryKind::Message {
                message: msgs[0].clone(),
            },
        )
        .unwrap();
    append_batch(&store, &sid, &mut msgs, "m-0", &"A".repeat(40_000));
    append_batch(&store, &sid, &mut msgs, "m-1", &"B".repeat(40_000));
    for i in 2..=4 {
        append_batch(&store, &sid, &mut msgs, &format!("m-{i}"), "ok");
    }
    let proj =
        RuntimeRequestProjector::new(Arc::clone(&store), Arc::new(Mutex::new(sid.clone())), 5)
            .with_soft_limit_tokens(Some(1_000))
            .with_input_limit_tokens(Some(50_000))
            .with_microcompact_config(
                MicroCompactionConfig {
                    keep_batches: 4,
                    max_tool_result_chars: 1_000,
                    min_savings_tokens: 1_000,
                    ..MicroCompactionConfig::default()
                }
                .with_auto_pressure_enabled(true)
                .with_cache_payoff_turns(100)
                .with_min_new_batches_since_microcompact(4),
            );

    // Initial epoch compacts m-0 (5 batches total) and arms cooldown.
    project(&proj, &msgs, &specs);
    let p1 = proj.last_report().unwrap();
    assert_eq!(p1.context_epoch, 1);
    assert_eq!(p1.microcompacted_count, 1);

    // Append 1 new batch (6 batches total -> only 1 new batch < 4): m-1 is now
    // outside keep_batches=4 and would save ~9.7k tokens, yet cooldown blocks it.
    append_batch(&store, &sid, &mut msgs, "m-5", "ok");
    project(&proj, &msgs, &specs);
    let p2 = proj.last_report().unwrap();
    assert_eq!(p2.context_epoch, 1);
    assert_eq!(p2.microcompacted_count, 1);

    // Pressure drops below soft_limit -> clears cooldown silently without bumping epoch.
    proj.set_soft_limit_tokens(Some(500_000));
    project(&proj, &msgs, &specs);
    assert_eq!(proj.last_report().unwrap().context_epoch, 1);

    // Pressure rises back above soft_limit -> cooldown cleared, so m-1 now compacts.
    proj.set_soft_limit_tokens(Some(1_000));
    project(&proj, &msgs, &specs);
    let p4 = proj.last_report().unwrap();
    assert_eq!(p4.context_epoch, 2);
    assert_eq!(
        p4.epoch_switch_reason,
        Some(EpochSwitchReason::Microcompact)
    );
    assert_eq!(p4.microcompacted_count, 2);
}

#[test]
fn opt_in_idle_ttl_enforces_elevated_min_savings_floor() {
    let store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let session_id = store.create().unwrap().id;
    let clock_now = Arc::new(Mutex::new(Instant::now()));
    let clock_reader = Arc::clone(&clock_now);
    let specs = [read_tool_spec()];

    let mut messages = vec![Message::user("start")];
    store
        .append(
            &session_id,
            EntryKind::Message {
                message: messages[0].clone(),
            },
        )
        .unwrap();

    // ~5,000 tokens of savings (20,000 chars), which is below the elevated
    // default min_savings_tokens = 8,000.
    assert_eq!(DEFAULT_MICROCOMPACT_MIN_SAVINGS_TOKENS, 8_000);
    append_batch(
        &store,
        &session_id,
        &mut messages,
        "c-0",
        &"Z".repeat(20_000),
    );
    for i in 1..=5 {
        append_batch(&store, &session_id, &mut messages, &format!("c-{i}"), "ok");
    }

    let projector = RuntimeRequestProjector::new(
        Arc::clone(&store),
        Arc::new(Mutex::new(session_id.clone())),
        5,
    )
    .with_idle_cache_ttl(Some(Duration::from_secs(60)))
    .with_clock(Arc::new(move || *clock_reader.lock().unwrap()));

    project(&projector, &messages, &specs);
    assert_eq!(projector.last_report().unwrap().context_epoch, 1);

    // Advance past opted-in idle TTL: 5k savings < 8k floor -> cache preserved!
    *clock_now.lock().unwrap() += Duration::from_secs(120);
    project(&projector, &messages, &specs);
    let r_small = projector.last_report().unwrap();
    assert_eq!(r_small.context_epoch, 1);
    assert_eq!(r_small.microcompacted_count, 0);

    // Add a 40k-char batch (~9.5k savings > 8k floor) + 5 newer batches -> compacts on idle TTL!
    append_batch(
        &store,
        &session_id,
        &mut messages,
        "c-big",
        &"W".repeat(40_000),
    );
    for i in 6..=10 {
        append_batch(&store, &session_id, &mut messages, &format!("c-{i}"), "ok");
    }
    *clock_now.lock().unwrap() += Duration::from_secs(120);
    project(&projector, &messages, &specs);
    let r_big = projector.last_report().unwrap();
    assert_eq!(r_big.context_epoch, 2);
    assert_eq!(
        r_big.epoch_switch_reason,
        Some(EpochSwitchReason::Microcompact)
    );
    assert!(r_big.microcompacted_count >= 1);
}

#[test]
fn current_s3_tokens_are_included_in_soft_limit_pressure_check() {
    let store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let session_id = store.create().unwrap().id;
    let specs = [read_tool_spec()];

    let mut messages = vec![Message::user("start")];
    store
        .append(
            &session_id,
            EntryKind::Message {
                message: messages[0].clone(),
            },
        )
        .unwrap();
    append_batch(
        &store,
        &session_id,
        &mut messages,
        "c-0",
        &"M".repeat(8_000),
    );
    for i in 1..=5 {
        append_batch(&store, &session_id, &mut messages, &format!("c-{i}"), "ok");
    }

    let projector = RuntimeRequestProjector::new(
        Arc::clone(&store),
        Arc::new(Mutex::new(session_id.clone())),
        5,
    )
    .with_soft_limit_tokens(Some(3_000))
    .with_microcompact_config(
        MicroCompactionConfig {
            keep_batches: 5,
            max_tool_result_chars: 200,
            min_savings_tokens: 500,
            ..MicroCompactionConfig::default()
        }
        .with_auto_pressure_enabled(true),
    );

    // Without S3, messages alone are ~2,020 tokens < soft_limit (3,000) -> no microcompact.
    project(&projector, &messages, &specs);
    assert_eq!(projector.last_report().unwrap().context_epoch, 1);
    assert_eq!(projector.last_report().unwrap().microcompacted_count, 0);

    // Record 1,500 S3 tokens via report stats: effective pressure becomes
    // ~2,020 + 1,500 = ~3,520 >= 3,000 -> triggers microcompact!
    projector.record_s3_stats(S3GateStats {
        estimated_tokens: 1_500,
        sources: vec!["ext:context".to_string()],
        trimmed_count: 0,
        dropped_count: 0,
    });
    project(&projector, &messages, &specs);
    let r2 = projector.last_report().unwrap();
    assert_eq!(r2.context_epoch, 2);
    assert_eq!(
        r2.epoch_switch_reason,
        Some(EpochSwitchReason::Microcompact)
    );
    assert_eq!(r2.microcompacted_count, 1);
}

#[test]
fn projector_media_hysteresis_preserves_epoch_anchor_until_high_water_and_piggybacks() {
    let projector = RuntimeRequestProjector::standalone(5);
    let mut messages = vec![image_message("img-1")];
    project(&projector, &messages, &[]);
    assert_eq!(projector.context_epoch(), 1);

    // Record an epoch usage anchor and confirm images 2..=8 keep both
    // context_epoch AND epoch_anchor intact.
    projector.record_epoch_usage_anchor(EpochUsageAnchor {
        epoch_id: 1,
        prompt_tokens: 2_000,
        anchor_s0_tokens: 0,
        anchor_message_count: 1,
        anchor_s3_tokens: 0,
    });
    for i in 2..=8 {
        messages.push(Message::assistant_text("ack"));
        messages.push(image_message(&format!("img-{i}")));
        project(&projector, &messages, &[]);
        let report = projector.last_report().unwrap();
        assert_eq!(report.context_epoch, 1, "image {i} must stay in epoch 1");
        assert_eq!(report.omitted_media_count, 0);
        assert!(matches!(
            projector.anchor_state_for_pressure(),
            AnchorState::Anchored(_)
        ));
    }

    // 9th image exceeds high_water (5 + 3 = 8) -> single batch eviction of 4 oldest.
    messages.push(Message::assistant_text("ack"));
    messages.push(image_message("img-9"));
    project(&projector, &messages, &[]);
    let r9 = projector.last_report().unwrap();
    assert_eq!(r9.context_epoch, 2);
    assert_eq!(
        r9.epoch_switch_reason,
        Some(EpochSwitchReason::Microcompact)
    );
    assert_eq!(r9.omitted_media_count, 4);
    assert_eq!(projector.anchor_state_for_pressure(), AnchorState::Cleared);

    // 10th, 11th, 12th images stay in epoch 2 with omitted_media_count frozen at 4.
    for i in 10..=12 {
        messages.push(Message::assistant_text("ack"));
        messages.push(image_message(&format!("img-{i}")));
        project(&projector, &messages, &[]);
        let r = projector.last_report().unwrap();
        assert_eq!(r.context_epoch, 2, "image {i} must stay in epoch 2");
        assert_eq!(r.omitted_media_count, 4);
    }

    // Piggyback test: explicit Microcompact epoch with 7 images evicts down to 5.
    let piggy_projector = RuntimeRequestProjector::standalone(5);
    let mut seven = Vec::new();
    for i in 1..=7 {
        seven.push(image_message(&format!("p-{i}")));
    }
    project(&piggy_projector, &seven, &[]);
    assert_eq!(
        piggy_projector.last_report().unwrap().omitted_media_count,
        0
    );

    piggy_projector.reset_epoch(EpochSwitchReason::Microcompact);
    project(&piggy_projector, &seven, &[]);
    assert_eq!(
        piggy_projector.last_report().unwrap().omitted_media_count,
        2
    );
}

#[test]
fn reset_epoch_clears_stale_s3_estimate_before_next_pressure_check() {
    let store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let session_id = store.create().unwrap().id;
    let specs = [read_tool_spec()];

    let mut messages = vec![Message::user("start")];
    store
        .append(
            &session_id,
            EntryKind::Message {
                message: messages[0].clone(),
            },
        )
        .unwrap();
    append_batch(
        &store,
        &session_id,
        &mut messages,
        "c-0",
        &"M".repeat(8_000),
    );
    for i in 1..=5 {
        append_batch(&store, &session_id, &mut messages, &format!("c-{i}"), "ok");
    }

    let projector = RuntimeRequestProjector::new(
        Arc::clone(&store),
        Arc::new(Mutex::new(session_id.clone())),
        5,
    )
    .with_soft_limit_tokens(Some(3_000))
    .with_microcompact_config(
        MicroCompactionConfig {
            keep_batches: 5,
            max_tool_result_chars: 200,
            min_savings_tokens: 500,
            ..MicroCompactionConfig::default()
        }
        .with_auto_pressure_enabled(true),
    );

    project(&projector, &messages, &specs);
    projector.record_s3_stats(S3GateStats {
        estimated_tokens: 1_500,
        sources: vec!["ext:large".to_string()],
        trimmed_count: 0,
        dropped_count: 0,
    });
    assert_eq!(projector.last_report().unwrap().s3_estimated_tokens, 1_500);

    // DurableCompaction reset clears stale S3 estimate so the next projection
    // (~2,020 tokens < soft_limit 3,000) does NOT trip pressure microcompact.
    projector.reset_epoch(EpochSwitchReason::DurableCompaction);
    assert_eq!(projector.last_report().unwrap().s3_estimated_tokens, 0);
    project(&projector, &messages, &specs);
    let after = projector.last_report().unwrap();
    assert_eq!(
        after.epoch_switch_reason,
        Some(EpochSwitchReason::DurableCompaction)
    );
    assert_eq!(
        after.microcompacted_count, 0,
        "stale pre-reset S3 estimate must not trigger post-reset microcompaction"
    );
}
