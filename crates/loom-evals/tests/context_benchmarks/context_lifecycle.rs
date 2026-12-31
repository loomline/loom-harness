use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use loom_artifacts::{ContextHandleRef, extract_context_handle_refs, read_artifact_page};
use loom_compaction::estimate_messages_tokens;
use loom_core::{
    AgentEndReason, CancellationToken, ContentBlock, Hook, LoomError, Message,
    ResultCompactability, Role, ToolExposure, ToolLoadout,
};
use loom_evals::{
    EvalTranscript, Expect, count_non_epoch_prefix_divergences, evaluate_transcript_assertions,
    simulate_requests_warm_hit_ratio,
};
use loom_runtime::{ContextToolsConfig, EpochSwitchReason, ProviderSummarizer, RuntimeHooks};
use loom_session::{MicroCompactionConfig, SessionStore, Summarizer, microcompact_tool_batches};
use loom_testing::ScriptedProvider;
use serde_json::{Value, json};

use crate::context_bench_support::{
    BenchEnv, RecordingObserver, StaticTool, StepEchoTool, assistant_text_event, bench_config,
    ensure_ok_reason, s3_text, tool_call_event, tool_result_text,
};
use crate::goal_hook::GoalS3Hook;

/// Scenario 1: 50-step long tool chain with sustained S3 goal retention,
/// zero non-epoch prefix divergences, and bounded S3 tokens.
#[tokio::test]
async fn bench_01_50_step_long_tool_chain_with_goal_retention() {
    let env = BenchEnv::new();
    let observer = RecordingObserver::new();
    let mut responses = Vec::with_capacity(50);
    for step in 1..=49 {
        responses.push(tool_call_event(
            &format!("s_{step}"),
            "step_op",
            json!({ "step": step }),
        ));
    }
    responses.push(assistant_text_event("completed all 50 steps"));

    let provider = Arc::new(ScriptedProvider::new(responses));
    let mut config = bench_config();
    config.max_turns = Some(60);

    let hooks = RuntimeHooks::new()
        .with_tool(Arc::new(StepEchoTool))
        .with_hook(Arc::new(
            GoalS3Hook::new("Deliver migration v2 with zero regressions")
                .with_blocker("awaiting schema lock on replica-2"),
        ));

    let mut session = env.start_with_options(
        config,
        provider.clone(),
        env.options().with_context_report_observer(observer.clone()),
        hooks,
    );
    let reason = ensure_ok_reason(
        session
            .run_turn("run 50 step chain", CancellationToken::new(), &mut |_| {})
            .await,
    );
    assert_eq!(reason, AgentEndReason::Completed);

    let requests = provider.requests();
    let reports = observer.reports();
    assert_eq!(requests.len(), 50);
    assert_eq!(reports.len(), 50);

    for (idx, (req, report)) in requests.iter().zip(reports.iter()).enumerate() {
        let s3 = s3_text(req);
        assert!(
            s3.contains("Deliver migration v2 with zero regressions"),
            "turn {idx} missing sustained S3 goal objective: {s3}"
        );
        assert!(
            s3.contains(&format!("Next step: execute step {}", idx + 1)),
            "turn {idx} missing current S3 next step: {s3}"
        );
        assert!(
            s3.contains("Blocker: awaiting schema lock on replica-2"),
            "turn {idx} missing active S3 blocker: {s3}"
        );
        assert!(
            s3.contains("[context-item source=\"ext:goal\" trust=\"trusted\" kind=\"goal\"]"),
            "turn {idx} missing trusted wire provenance envelope: {s3}"
        );
        assert_eq!(
            report.first_unexpected_divergence, None,
            "turn {idx} had unexpected prefix divergence"
        );
        assert_eq!(
            report.context_epoch, 1,
            "turn {idx} unexpectedly bumped epoch"
        );
        assert!(
            report.s3_estimated_tokens <= 2_000,
            "turn {idx} S3 exceeded 2,000 tokens: {}",
            report.s3_estimated_tokens
        );
        assert!(estimate_messages_tokens(&req.ephemeral_tail) <= 2_000);
    }

    assert_eq!(count_non_epoch_prefix_divergences(&requests), 0);
    let warm_hit = simulate_requests_warm_hit_ratio(&requests);
    assert!(
        warm_hit >= 0.85,
        "expected strong warm prefix cache hit ratio over 50 append-only turns, got {warm_hit:.4}"
    );

    let transcript = EvalTranscript { requests, reports };
    let failures = evaluate_transcript_assertions(
        &transcript,
        &Expect {
            max_s3_tokens: Some(2_000),
            min_context_epoch: Some(1),
            max_context_epoch: Some(1),
            max_non_epoch_prefix_divergences: Some(0),
            max_unexpected_divergences: Some(0),
            require_s3_contains: vec![
                "Deliver migration v2 with zero regressions".to_string(),
                "Blocker: awaiting schema lock on replica-2".to_string(),
            ],
            require_s3_source: vec!["ext:goal".to_string()],
            require_wire_provenance: Some(true),
            min_warm_cache_hit_ratio: Some(0.85),
            ..Expect::default()
        },
    );
    assert!(
        failures.is_empty(),
        "Scenario 1 transcript assertions failed: {failures:?}"
    );
}

/// Scenario 2: Large output externalized to BlobStore, 10 steps later recovered
/// verbatim via `context_read(blob:<sha256>)` with verified SHA-256 digest.
#[tokio::test]
async fn bench_02_large_output_compression_and_recovery_10_steps_later() {
    let env = BenchEnv::new();
    let middle_canary = "MIDDLE_CANARY_RECORD_99182_EXACT_MATCH";
    let huge_payload = format!(
        "HEAD_SECTION_START\n{}\n{middle_canary}\n{}\nTAIL_SECTION_END",
        "A".repeat(14_000),
        "B".repeat(14_000)
    );

    // Turn 1: call oversized tool + 10 subsequent tool steps.
    let mut turn1_responses = vec![tool_call_event("big_1", "dump_report", json!({}))];
    for step in 1..=10 {
        turn1_responses.push(tool_call_event(
            &format!("follow_{step}"),
            "step_op",
            json!({ "step": step }),
        ));
    }
    turn1_responses.push(assistant_text_event("finished 10 follow-up steps"));

    let provider = Arc::new(ScriptedProvider::new(turn1_responses));
    let mut config = bench_config();
    config.output_budget_chars = Some(18_000);
    config.max_turns = Some(20);

    let hooks = RuntimeHooks::new()
        .with_tool(Arc::new(StaticTool::ok(
            "dump_report",
            huge_payload.clone(),
        )))
        .with_tool(Arc::new(StepEchoTool))
        .with_context_tools(ContextToolsConfig::enabled());

    let mut session = env.start(config.clone(), provider.clone(), hooks.clone());
    let reason = ensure_ok_reason(
        session
            .run_turn("capture huge report", CancellationToken::new(), &mut |_| {})
            .await,
    );
    assert_eq!(reason, AgentEndReason::Completed);

    let reqs_t1 = provider.requests();
    assert_eq!(reqs_t1.len(), 12);
    let (truncated_text, is_error, synthetic) =
        tool_result_text(&reqs_t1[1], "big_1").expect("big_1 result present");
    assert!(!is_error && !synthetic);
    assert!(
        !truncated_text.contains(middle_canary),
        "middle canary should be omitted from truncated preview"
    );
    let handles = extract_context_handle_refs(&truncated_text);
    let blob_id = handles
        .iter()
        .find_map(|h| match h {
            ContextHandleRef::Blob(id) => Some(id.clone()),
            ContextHandleRef::SessionEntry(_) => None,
        })
        .expect("truncated output must carry blob:<sha256> handle");
    let canonical_handle = format!("blob:{blob_id}");

    // Verify SHA-256 digest of stored blob matches the handle digest and decodes verbatim.
    let raw_page = read_artifact_page(env.blob.as_ref(), &blob_id, 0, 64 * 1024)
        .await
        .expect("stored artifact readable");
    assert!(!raw_page.has_more);
    assert_eq!(raw_page.verified_sha256, blob_id);
    assert_eq!(raw_page.content, huge_payload);

    // Turn 2 (10 steps later, same session): recover full content through paginated `context_read`.
    let session_id = session.session_id().to_string();
    drop(session);
    let provider2 = Arc::new(ScriptedProvider::new(vec![
        tool_call_event(
            "recover_1",
            "context_read",
            json!({ "handle": canonical_handle, "offset": 0, "limit": 15_000 }),
        ),
        tool_call_event(
            "recover_2",
            "context_read",
            json!({ "handle": canonical_handle, "offset": 15_000, "limit": 15_000 }),
        ),
        assistant_text_event("recovered full report"),
    ]));
    let mut resumed = env.resume(config, &session_id, provider2.clone(), hooks);
    let reason2 = ensure_ok_reason(
        resumed
            .run_turn("recover blob", CancellationToken::new(), &mut |_| {})
            .await,
    );
    assert_eq!(reason2, AgentEndReason::Completed);

    let reqs_t2 = provider2.requests();
    assert_eq!(reqs_t2.len(), 3);
    let (page1_json, err1, _) =
        tool_result_text(&reqs_t2[1], "recover_1").expect("context_read page 1");
    assert!(!err1, "context_read page 1 failed: {page1_json}");
    let p1: Value = serde_json::from_str(&page1_json).expect("page 1 JSON");
    assert_eq!(p1["has_more"], json!(true));
    assert_eq!(p1["next_offset"], json!(15_000));
    assert_eq!(p1["handle"], json!(canonical_handle));
    assert_eq!(p1["verified_sha256"], json!(blob_id));

    let (page2_json, err2, _) =
        tool_result_text(&reqs_t2[2], "recover_2").expect("context_read page 2");
    assert!(!err2, "context_read page 2 failed: {page2_json}");
    let p2: Value = serde_json::from_str(&page2_json).expect("page 2 JSON");
    assert_eq!(p2["has_more"], json!(false));
    assert_eq!(p2["handle"], json!(canonical_handle));
    assert_eq!(p2["verified_sha256"], json!(blob_id));

    let reassembled = format!(
        "{}{}",
        p1["content"].as_str().unwrap(),
        p2["content"].as_str().unwrap()
    );
    assert_eq!(reassembled, huge_payload);
    assert!(reassembled.contains(middle_canary));
}

/// Scenario 3: Oversized failing tool output retains trailing root cause through
/// `OutputBudgetMiddleware` and `microcompact_tool_batches` (error protection),
/// with `synthetic == false`.
#[tokio::test]
async fn bench_03_trailing_error_root_cause_preservation_and_fix() {
    let env = BenchEnv::new();
    let root_cause = "ROOT_CAUSE: migration_042 failed: column tenant_id missing";
    let failing_output = format!(
        "{}\n{root_cause}",
        (0..200)
            .map(|i| format!("compiling crate_{i:03} ... ok"))
            .collect::<Vec<_>>()
            .join("\n")
    );

    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_event("err_1", "run_check", json!({})),
        tool_call_event("fix_1", "apply_fix", json!({})),
        assistant_text_event("fixed missing tenant_id column"),
    ]));
    let mut config = bench_config();
    config.output_budget_chars = Some(600);

    let hooks = RuntimeHooks::new()
        .with_tool(Arc::new(StaticTool::err("run_check", failing_output)))
        .with_tool(Arc::new(
            StaticTool::ok("apply_fix", "N".repeat(4_000))
                .with_compactability(ResultCompactability::Compactable),
        ));

    let mut session = env.start(config, provider.clone(), hooks);
    let reason = ensure_ok_reason(
        session
            .run_turn("diagnose and fix", CancellationToken::new(), &mut |_| {})
            .await,
    );
    assert_eq!(reason, AgentEndReason::Completed);

    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    let (err_text, is_error, synthetic) =
        tool_result_text(&requests[1], "err_1").expect("err_1 result present");
    assert!(is_error, "error flag must stay true");
    assert!(!synthetic, "real tool error must have synthetic == false");
    assert!(
        err_text.contains(root_cause),
        "trailing root cause lost after OutputBudgetMiddleware: {err_text}"
    );
    assert!(
        !extract_context_handle_refs(&err_text).is_empty(),
        "oversized error must retain blob:<sha256> handle: {err_text}"
    );

    // Also verify `microcompact_tool_batches` protects the error batch while
    // compacting older non-error compactable batches.
    let mut history = vec![
        Message::user("run diagnostics"),
        Message::assistant(vec![ContentBlock::tool_call(
            "err_1",
            "run_check",
            json!({}),
        )]),
        Message::new(
            Role::Tool,
            vec![ContentBlock::ToolResult {
                tool_call_id: "err_1".to_string(),
                tool_name: Some("run_check".to_string()),
                content: vec![ContentBlock::text(format!(
                    "{}\n{root_cause}",
                    "log line\n".repeat(400)
                ))],
                is_error: true,
                synthetic: false,
                failure: None,
            }],
        ),
    ];
    for batch in 1..=6 {
        let cid = format!("ok_{batch}");
        history.push(Message::assistant(vec![ContentBlock::tool_call(
            &cid,
            "noisy_read",
            json!({}),
        )]));
        history.push(Message::new(
            Role::Tool,
            vec![ContentBlock::ToolResult {
                tool_call_id: cid,
                tool_name: Some("noisy_read".to_string()),
                content: vec![ContentBlock::text("X".repeat(5_000))],
                is_error: false,
                synthetic: false,
                failure: None,
            }],
        ));
    }

    let mc_cfg = MicroCompactionConfig {
        keep_batches: 2,
        max_tool_result_chars: 400,
        min_savings_tokens: 100,
        protect_errors: true,
        ..MicroCompactionConfig::default()
    };
    let outcome = microcompact_tool_batches(
        &history,
        &mc_cfg,
        |tool| tool == "noisy_read" || tool == "run_check",
        |call_id| Some(format!("e_{call_id}")),
    );
    assert!(outcome.applied);
    assert!(outcome.compacted_count >= 1);
    let preserved_err = outcome.messages[2]
        .content
        .iter()
        .find_map(|b| match b {
            ContentBlock::ToolResult {
                tool_call_id,
                is_error: true,
                synthetic: false,
                content,
                ..
            } if tool_call_id == "err_1" => Some(content),
            _ => None,
        })
        .expect("error tool result must remain intact");
    let preserved_str: String = preserved_err
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(preserved_str.contains(root_cause));

    // Tier 3 (Durable Compaction summary): verify `ProviderSummarizer` receives
    // the trailing root cause and blob handle even for an oversized error result
    // (> 2,000 chars), and that the durable compaction summary preserves the
    // root cause into the post-compaction S1 model request.
    let err_handle = extract_context_handle_refs(&err_text)[0].canonical();
    let summarizer_provider =
        Arc::new(ScriptedProvider::new(vec![assistant_text_event(&format!(
            "## Goal\nFix migration failure.\n\n\
         ## Failed Approaches & Error Evidence\n- run_check failed: {root_cause} ({err_handle})\n\n\
         ## Recovery Handles\n- {err_handle}"
        ))]));
    let summarizer = ProviderSummarizer::new(
        summarizer_provider.clone(),
        "eval-model",
        loom_core::ModelParams::default(),
    );
    let tier3_messages = vec![
        Message::user("diagnose migration failure"),
        Message::assistant(vec![ContentBlock::tool_call(
            "err_1",
            "run_check",
            json!({}),
        )]),
        Message::new(
            Role::Tool,
            vec![ContentBlock::ToolResult {
                tool_call_id: "err_1".to_string(),
                tool_name: Some("run_check".to_string()),
                content: vec![ContentBlock::text(format!(
                    "{}\n{root_cause}\n[output truncated; handle {err_handle}]",
                    "verbose build output line\n".repeat(250)
                ))],
                is_error: true,
                synthetic: false,
                failure: None,
            }],
        ),
    ];
    let summary_text = summarizer
        .summarize(&tier3_messages)
        .await
        .expect("tier-3 summarizer succeeds");
    let summ_req = &summarizer_provider.requests()[0];
    let summ_prompt = summ_req
        .messages
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|b| match b {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        summ_prompt.contains(root_cause),
        "Tier 3 ProviderSummarizer transcript lost trailing root cause: {summ_prompt}"
    );
    assert!(
        summ_prompt.contains(&err_handle),
        "Tier 3 ProviderSummarizer transcript lost blob handle: {summ_prompt}"
    );
    assert!(summary_text.contains("## Failed Approaches & Error Evidence"));
    assert!(summary_text.contains(root_cause));

    // Persist the durable compaction entry and verify the resumed post-compaction
    // session projects the root cause in S1 so the model can act on it.
    let session_id = session.session_id().to_string();
    let leaf_id = env
        .store
        .load(&session_id)
        .unwrap()
        .leaf
        .expect("session has leaf");
    drop(session);
    env.store
        .append(
            &session_id,
            loom_session::EntryKind::Compaction {
                summary: summary_text,
                replaces_up_to: leaf_id.clone(),
                tokens_before: Some(4_000),
                first_kept_entry_id: Some(leaf_id),
            },
        )
        .unwrap();

    let post_compact_provider = Arc::new(ScriptedProvider::new(vec![assistant_text_event(
        "applied tenant_id migration fix from compacted summary",
    )]));
    let mut resumed = env.resume(
        bench_config(),
        &session_id,
        post_compact_provider.clone(),
        RuntimeHooks::new(),
    );
    let post_reason = ensure_ok_reason(
        resumed
            .run_turn(
                "confirm root cause and fix",
                CancellationToken::new(),
                &mut |_| {},
            )
            .await,
    );
    assert_eq!(post_reason, AgentEndReason::Completed);
    let s1_text = post_compact_provider.requests()[0]
        .messages
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|b| match b {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        s1_text.contains(root_cause),
        "post-compaction S1 request must retain Tier 3 root cause: {s1_text}"
    );
}

/// Scenario 4: Tiered `FailureLoopGuard` fires after 2 identical error calls and
/// 4 identical non-error calls via advisory S3 nudges with zero history rewrites.
#[tokio::test]
async fn bench_04_identical_action_repetition_loop_guard_nudge() {
    // Part A: Error tier (>= 2 repetitions).
    let env_err = BenchEnv::new();
    let observer_err = RecordingObserver::new();
    let provider_err = Arc::new(ScriptedProvider::new(vec![
        tool_call_event("e1", "flaky", json!({ "tag": "same" })),
        tool_call_event("e2", "flaky", json!({ "tag": "same" })),
        assistant_text_event("changed approach after error nudge"),
    ]));
    let mut session_err = env_err.start_with_options(
        bench_config(),
        provider_err.clone(),
        env_err
            .options()
            .with_context_report_observer(observer_err.clone()),
        RuntimeHooks::new().with_tool(Arc::new(StaticTool::err("flaky", "connection refused"))),
    );
    let reason = ensure_ok_reason(
        session_err
            .run_turn("probe error loop", CancellationToken::new(), &mut |_| {})
            .await,
    );
    assert_eq!(reason, AgentEndReason::Completed);

    let reqs_err = provider_err.requests();
    let reports_err = observer_err.reports();
    assert_eq!(reqs_err.len(), 3);
    assert!(
        !s3_text(&reqs_err[1]).contains("runtime:loop_guard"),
        "loop guard must stay silent after 1 error, got: {}",
        s3_text(&reqs_err[1])
    );
    let nudge_err = s3_text(&reqs_err[2]);
    assert!(
        nudge_err.contains("2 consecutive times"),
        "expected 2-error anti-loop nudge, got: {nudge_err}"
    );
    assert!(nudge_err.contains("source=\"runtime:loop_guard\""));
    assert_eq!(count_non_epoch_prefix_divergences(&reqs_err), 0);
    assert!(reports_err.iter().all(|r| r.context_epoch == 1));
    assert!(
        reports_err
            .iter()
            .all(|r| r.first_unexpected_divergence.is_none())
    );

    // Part B: Non-error tier (>= 4 repetitions).
    let env_ok = BenchEnv::new();
    let observer_ok = RecordingObserver::new();
    let provider_ok = Arc::new(ScriptedProvider::new(vec![
        tool_call_event("p1", "poll", json!({ "tag": "status" })),
        tool_call_event("p2", "poll", json!({ "tag": "status" })),
        tool_call_event("p3", "poll", json!({ "tag": "status" })),
        tool_call_event("p4", "poll", json!({ "tag": "status" })),
        assistant_text_event("stopped polling after non-error nudge"),
    ]));
    let mut session_ok = env_ok.start_with_options(
        bench_config(),
        provider_ok.clone(),
        env_ok
            .options()
            .with_context_report_observer(observer_ok.clone()),
        RuntimeHooks::new().with_tool(Arc::new(StaticTool::ok("poll", "still pending"))),
    );
    let reason = ensure_ok_reason(
        session_ok
            .run_turn("poll loop", CancellationToken::new(), &mut |_| {})
            .await,
    );
    assert_eq!(reason, AgentEndReason::Completed);

    let reqs_ok = provider_ok.requests();
    let reports_ok = observer_ok.reports();
    assert_eq!(reqs_ok.len(), 5);
    assert!(s3_text(&reqs_ok[3]).is_empty(), "silent after 3 non-errors");
    let nudge_ok = s3_text(&reqs_ok[4]);
    assert!(
        nudge_ok.contains("4 consecutive times"),
        "expected 4-call anti-loop nudge, got: {nudge_ok}"
    );
    assert_eq!(count_non_epoch_prefix_divergences(&reqs_ok), 0);
    assert!(reports_ok.iter().all(|r| r.context_epoch == 1));
    assert!(
        reports_ok
            .iter()
            .all(|r| r.first_unexpected_divergence.is_none())
    );
}

struct RevokingLoadoutHook {
    revoke_beta: Arc<AtomicBool>,
}

#[async_trait]
impl Hook for RevokingLoadoutHook {
    async fn tool_loadout(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        loadout: &mut ToolLoadout,
    ) -> Result<(), LoomError> {
        if self.revoke_beta.load(Ordering::SeqCst) {
            loadout.disable("beta");
        }
        Ok(())
    }
}

/// Scenario 5: Sticky tail-append deferred tool activation via `tool_search`
/// followed by immediate security revocation via `Hook::tool_loadout` bumping
/// `context_epoch` (`ToolSchemaChanged`).
#[tokio::test]
async fn bench_05_sticky_deferred_tool_activation_and_immediate_security_revocation() {
    let env = BenchEnv::new();
    let observer = RecordingObserver::new();
    let revoke_beta = Arc::new(AtomicBool::new(false));
    let provider = Arc::new(ScriptedProvider::new(vec![
        // Turn 1, request 0 -> search & activate deferred tool `gamma_secret`.
        tool_call_event("ts_1", "tool_search", json!({ "query": "gamma_secret" })),
        // Turn 1, request 1 -> finish turn 1 with `gamma_secret` appended at tail.
        assistant_text_event("activated gamma_secret"),
        // Turn 2, request 2 -> after `beta` is revoked by loadout hook.
        assistant_text_event("beta revoked"),
    ]));

    let hooks = RuntimeHooks::new()
        .with_tool(Arc::new(StaticTool::ok("alpha", "alpha ok")))
        .with_tool(Arc::new(StaticTool::ok("beta", "beta ok")))
        .with_tool(Arc::new(
            StaticTool::ok("gamma_secret", "gamma ok")
                .with_description("gamma_secret diagnostic tool")
                .with_exposure(ToolExposure::Deferred),
        ))
        .with_hook(Arc::new(RevokingLoadoutHook {
            revoke_beta: revoke_beta.clone(),
        }));

    let mut session = env.start_with_options(
        bench_config(),
        provider.clone(),
        env.options().with_context_report_observer(observer.clone()),
        hooks,
    );
    let r1 = ensure_ok_reason(
        session
            .run_turn(
                "activate deferred tool",
                CancellationToken::new(),
                &mut |_| {},
            )
            .await,
    );
    assert_eq!(r1, AgentEndReason::Completed);

    // Flip revocation flag and run Turn 2.
    revoke_beta.store(true, Ordering::SeqCst);
    let r2 = ensure_ok_reason(
        session
            .run_turn("after revocation", CancellationToken::new(), &mut |_| {})
            .await,
    );
    assert_eq!(r2, AgentEndReason::Completed);

    let reqs = provider.requests();
    let reports = observer.reports();
    assert_eq!(reqs.len(), 3);
    assert_eq!(reports.len(), 3);

    let names =
        |idx: usize| -> Vec<&str> { reqs[idx].tools.iter().map(|t| t.name.as_str()).collect() };
    let t0 = names(0);
    let t1 = names(1);
    let t2 = names(2);

    assert!(!t0.contains(&"gamma_secret"));
    assert_eq!(
        &t1[..t0.len()],
        &t0[..],
        "prior tools must remain unshifted"
    );
    assert_eq!(
        t1.last().copied(),
        Some("gamma_secret"),
        "newly activated deferred tool must append at the tail"
    );
    assert!(reports[1].tool_activation_extended);
    assert_eq!(reports[1].context_epoch, reports[0].context_epoch);
    assert_eq!(reports[1].first_unexpected_divergence, None);

    assert!(
        !t2.contains(&"beta"),
        "revoked tool beta must be immediately absent: {t2:?}"
    );
    assert!(
        reports[2].context_epoch > reports[1].context_epoch,
        "revocation must bump context_epoch"
    );
    assert_eq!(
        reports[2].epoch_switch_reason,
        Some(EpochSwitchReason::ToolSchemaChanged)
    );
}
