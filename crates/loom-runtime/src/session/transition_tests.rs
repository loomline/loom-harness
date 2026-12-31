//! Table-driven reset/preservation matrix for [`SessionTransition`].

use std::sync::Arc;
use std::time::Instant;

use loom_core::{Message, ModelProvider, PermissionMode, PromptSection, SystemPrompt, Usage};
use loom_resources::SkillCacheKey;
use loom_session::EntryKind;
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};

use crate::catalog::{EnvKeys, build_catalog, no_env, resolve_model};
use crate::config::{ProviderModelConfig, ProviderSettings, RuntimeConfig};
use crate::context::EpochSwitchReason;
use crate::context::error_evidence::RuntimeErrorEvidenceHook;
use crate::context::pressure::{AnchorState, EpochUsageAnchor};
use crate::context::projector_commit::StagedProjection;
use crate::paths::SessionPaths;
use crate::services::SessionOptions;

use super::super::RuntimeSession;
use super::super::hooks::RuntimeHooks;
use super::SessionTransition;

#[derive(Debug, Clone, Copy)]
struct Expectations {
    transition: SessionTransition,
    label: &'static str,
    clears_staged: bool,
    clears_anchor: bool,
    clears_s3_estimate: bool,
    resets_prompt_capture: bool,
    clears_skill_cache: bool,
    clears_model_switch_slot: bool,
    purges_session_cap_health: bool,
    resets_settled_wakes: bool,
    syncs_permission_mode: bool,
    clears_thrash_streaks: bool,
    clears_thrash_totals: bool,
    resets_error_evidence: bool,
    expected_epoch_reason: Option<EpochSwitchReason>,
    /// Expected `prev_prompt_tokens` in `cache_tracker` after transition.
    /// `Some(1009)` means the pre-transition live tracker survived intact (999 + 10 cache read).
    /// `Some(520)` means full replay from the persisted session log ran (420 + 100 cache read).
    /// `None` means the tracker was cleared empty.
    expected_cache_prev_prompt: Option<u64>,
}

fn make_session(
    shared_skill_cache: Arc<dyn loom_resources::SkillLoadCache>,
) -> (RuntimeSession, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let mut config = RuntimeConfig {
        model: Some("m".to_string()),
        provider: Some("p".to_string()),
        ..Default::default()
    };
    config.providers.insert(
        "p".to_string(),
        ProviderSettings {
            kind: "openai".to_string(),
            models: vec![ProviderModelConfig {
                id: "m".to_string(),
                context_window: Some(8192),
                max_output_tokens: Some(512),
                ..Default::default()
            }],
            ..Default::default()
        },
    );
    let catalog = build_catalog(&config);
    let resolved = resolve_model(
        &config,
        &catalog,
        &EnvKeys::new("T_M", "T_P", "T_U"),
        "m",
        &no_env,
    )
    .unwrap();
    let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![]));
    let store = Arc::new(MemorySessionStore::new());
    let mut hooks = RuntimeHooks::new();
    hooks.prompt.skill_load_cache = Some(shared_skill_cache);
    let options = SessionOptions::new()
        .with_session_store(store)
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .without_extensions();
    let session = RuntimeSession::new(
        SessionPaths::new(dir.path().join("ws"), ".state"),
        config,
        resolved,
        Some(provider),
        options,
        hooks,
    )
    .unwrap();
    (session, dir)
}

fn seed_dirty_state(session: &mut RuntimeSession) {
    // Persist two main Usage entries in the store so full replay yields
    // prev_prompt_tokens = Some(420) (the first entry's prompt tokens),
    // distinct from the in-memory live tracker's Some(999).
    let sid = session.session_id().to_string();
    session
        .store
        .append(
            &sid,
            EntryKind::Usage {
                usage: Usage {
                    input_tokens: 420,
                    output_tokens: 10,
                    cache_read_input_tokens: Some(100),
                    cache_creation_input_tokens: None,
                    ..Default::default()
                },
                model: Some("m".to_string()),
                origin: loom_session::UsageOrigin::Main,
            },
        )
        .unwrap();
    session
        .store
        .append(
            &sid,
            EntryKind::Usage {
                usage: Usage {
                    input_tokens: 500,
                    output_tokens: 10,
                    cache_read_input_tokens: Some(100),
                    cache_creation_input_tokens: None,
                    ..Default::default()
                },
                model: Some("m".to_string()),
                origin: loom_session::UsageOrigin::Main,
            },
        )
        .unwrap();

    // Seed live in-memory tracker with distinct prev_prompt_tokens = Some(999).
    let mut live_tracker = loom_session::CacheMissTracker::new();
    live_tracker.record_main(&Usage {
        input_tokens: 999,
        output_tokens: 5,
        cache_read_input_tokens: Some(10),
        cache_creation_input_tokens: None,
        ..Default::default()
    });
    live_tracker.record_main(&Usage {
        input_tokens: 1100,
        output_tokens: 5,
        cache_read_input_tokens: Some(10),
        cache_creation_input_tokens: None,
        ..Default::default()
    });
    session.request_projector.seed_cache_tracker(live_tracker);

    // Seed initialized ledger, anchor, staged projection, and stale S3 report.
    {
        let mut ledger = session
            .request_projector
            .ledger
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        ledger.initialized = true;
        ledger.epoch_id = 3;
        ledger.epoch_anchor = AnchorState::Anchored(EpochUsageAnchor {
            epoch_id: 3,
            prompt_tokens: 777,
            anchor_s0_tokens: 10,
            anchor_message_count: 1,
            anchor_s3_tokens: 5,
        });
    }
    let staged = StagedProjection {
        candidate_ledger: session
            .request_projector
            .ledger
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone(),
        epoch_switch_reason: None,
        tool_activation_extended: false,
        microcompacted_count: 0,
        omitted_media_count: 0,
        now: Instant::now(),
        ttl_triggered: false,
        prev_last_request_at: None,
        tokens_before_mc_est: 0,
        compacted_batches: 0,
        invalidated_prefix_tokens_est: 0,
        model: None,
        s3_stats: None,
    };
    *session
        .request_projector
        .staged_projection
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(staged);
    let mut report = session.request_projector.empty_report();
    report.context_epoch = 3;
    report.s3_estimated_tokens = 321;
    *session
        .request_projector
        .last_report
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(report);

    let mut prompt = SystemPrompt::new();
    prompt.push(PromptSection::new("s", "S", "hello"));
    session.prompt_capture.seed_for_test(prompt);
    session
        .skill_load_cache
        .record(SkillCacheKey::new("demo-skill", "rev1", 0, 128));
    session
        .model_switch_slot
        .request_switch(loom_core::PendingModelSwitch::new(
            Arc::new(ScriptedProvider::new(vec![])),
            "other-model",
            Default::default(),
        ));
    {
        let mut cap = session
            .capability_health
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        cap.set_process_unavailable("proc:cap", "down");
        cap.set_session_unavailable("sess:cap", "secret");
    }
    session.settled_wake_continuations = 4;
    session
        .live_permissions
        .set_mode(PermissionMode::new("acceptEdits"));
    session.permission_mode = PermissionMode::new("default");
    {
        let mut thrash = session
            .compaction_thrash
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        thrash.observe_compaction_result(100, 99, Some(50));
        thrash.record_failure();
    }
    session.error_evidence.record_compaction_error("boom");
    let _ = Message::user("seed");
}

#[test]
fn transition_matrix_resets_and_preserves_expected_subsystems() {
    let cases = [
        Expectations {
            transition: SessionTransition::NewSession,
            label: "NewSession",
            clears_staged: true,
            clears_anchor: true,
            clears_s3_estimate: true,
            resets_prompt_capture: true,
            clears_skill_cache: true,
            clears_model_switch_slot: true,
            purges_session_cap_health: true,
            resets_settled_wakes: true,
            syncs_permission_mode: true,
            clears_thrash_streaks: true,
            clears_thrash_totals: true,
            resets_error_evidence: true,
            expected_epoch_reason: Some(EpochSwitchReason::ExplicitReset),
            expected_cache_prev_prompt: None,
        },
        Expectations {
            transition: SessionTransition::SwitchSession,
            label: "SwitchSession",
            clears_staged: true,
            clears_anchor: true,
            clears_s3_estimate: true,
            resets_prompt_capture: true,
            clears_skill_cache: true,
            clears_model_switch_slot: true,
            purges_session_cap_health: true,
            resets_settled_wakes: true,
            syncs_permission_mode: true,
            clears_thrash_streaks: true,
            clears_thrash_totals: true,
            resets_error_evidence: true,
            expected_epoch_reason: Some(EpochSwitchReason::ExplicitReset),
            expected_cache_prev_prompt: Some(520),
        },
        Expectations {
            transition: SessionTransition::SwitchLeaf,
            label: "SwitchLeaf",
            clears_staged: true,
            clears_anchor: true,
            clears_s3_estimate: true,
            resets_prompt_capture: true,
            clears_skill_cache: true,
            clears_model_switch_slot: false,
            purges_session_cap_health: false,
            resets_settled_wakes: false,
            syncs_permission_mode: false,
            clears_thrash_streaks: true,
            clears_thrash_totals: false,
            resets_error_evidence: true,
            expected_epoch_reason: Some(EpochSwitchReason::BranchSwitch),
            expected_cache_prev_prompt: Some(520),
        },
        Expectations {
            transition: SessionTransition::ModelChanged,
            label: "ModelChanged",
            clears_staged: true,
            clears_anchor: true,
            clears_s3_estimate: true,
            resets_prompt_capture: true,
            clears_skill_cache: false,
            clears_model_switch_slot: true,
            purges_session_cap_health: false,
            resets_settled_wakes: false,
            syncs_permission_mode: false,
            clears_thrash_streaks: false,
            clears_thrash_totals: false,
            resets_error_evidence: false,
            expected_epoch_reason: None,
            expected_cache_prev_prompt: Some(1009),
        },
        Expectations {
            transition: SessionTransition::ExtensionsReloaded {
                resources_changed: true,
            },
            label: "ExtensionsReloaded(changed)",
            clears_staged: false,
            clears_anchor: false,
            clears_s3_estimate: false,
            resets_prompt_capture: false,
            clears_skill_cache: true,
            clears_model_switch_slot: false,
            purges_session_cap_health: false,
            resets_settled_wakes: false,
            syncs_permission_mode: true,
            clears_thrash_streaks: false,
            clears_thrash_totals: false,
            resets_error_evidence: false,
            expected_epoch_reason: None,
            expected_cache_prev_prompt: Some(1009),
        },
        Expectations {
            transition: SessionTransition::ExtensionsReloaded {
                resources_changed: false,
            },
            label: "ExtensionsReloaded(unchanged)",
            clears_staged: false,
            clears_anchor: false,
            clears_s3_estimate: false,
            resets_prompt_capture: false,
            clears_skill_cache: false,
            clears_model_switch_slot: false,
            purges_session_cap_health: false,
            resets_settled_wakes: false,
            syncs_permission_mode: true,
            clears_thrash_streaks: false,
            clears_thrash_totals: false,
            resets_error_evidence: false,
            expected_epoch_reason: None,
            expected_cache_prev_prompt: Some(1009),
        },
        Expectations {
            transition: SessionTransition::AgentRebuilt,
            label: "AgentRebuilt",
            clears_staged: false,
            clears_anchor: false,
            clears_s3_estimate: false,
            resets_prompt_capture: true,
            clears_skill_cache: false,
            clears_model_switch_slot: false,
            purges_session_cap_health: false,
            resets_settled_wakes: false,
            syncs_permission_mode: true,
            clears_thrash_streaks: false,
            clears_thrash_totals: false,
            resets_error_evidence: false,
            expected_epoch_reason: None,
            expected_cache_prev_prompt: Some(1009),
        },
        Expectations {
            transition: SessionTransition::SecurityErasure,
            label: "SecurityErasure",
            clears_staged: true,
            clears_anchor: true,
            clears_s3_estimate: true,
            resets_prompt_capture: true,
            clears_skill_cache: true,
            clears_model_switch_slot: false,
            purges_session_cap_health: true,
            resets_settled_wakes: false,
            syncs_permission_mode: false,
            clears_thrash_streaks: true,
            clears_thrash_totals: true,
            resets_error_evidence: true,
            expected_epoch_reason: Some(EpochSwitchReason::SecurityErasure),
            expected_cache_prev_prompt: Some(520),
        },
        Expectations {
            transition: SessionTransition::Shutdown,
            label: "Shutdown",
            clears_staged: true,
            clears_anchor: false,
            clears_s3_estimate: false,
            resets_prompt_capture: true,
            clears_skill_cache: true,
            clears_model_switch_slot: true,
            purges_session_cap_health: false,
            resets_settled_wakes: false,
            syncs_permission_mode: false,
            clears_thrash_streaks: false,
            clears_thrash_totals: false,
            resets_error_evidence: false,
            expected_epoch_reason: None,
            expected_cache_prev_prompt: Some(1009),
        },
    ];

    for case in cases {
        let shared_cache: Arc<dyn loom_resources::SkillLoadCache> =
            Arc::new(loom_resources::BoundedSkillLoadCache::new());
        let (mut session, _dir) = make_session(Arc::clone(&shared_cache));
        seed_dirty_state(&mut session);

        session.apply_transition(case.transition);

        let staged_cleared = session
            .request_projector
            .staged_projection
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_none();
        assert_eq!(staged_cleared, case.clears_staged, "{}: staged", case.label);

        let anchor_cleared = !matches!(
            session.request_projector.anchor_state_for_pressure(),
            AnchorState::Anchored(_)
        );
        assert_eq!(anchor_cleared, case.clears_anchor, "{}: anchor", case.label);

        let s3_cleared = session
            .request_projector
            .last_report()
            .is_none_or(|r| r.s3_estimated_tokens == 0);
        assert_eq!(
            s3_cleared, case.clears_s3_estimate,
            "{}: s3_estimated_tokens",
            case.label
        );

        assert_eq!(
            session.prompt_capture.snapshot().is_none(),
            case.resets_prompt_capture,
            "{}: prompt_capture",
            case.label
        );

        assert_eq!(
            shared_cache.is_empty(),
            case.clears_skill_cache,
            "{}: shared skill_load_cache",
            case.label
        );

        assert_eq!(
            session.model_switch_slot.take().is_none(),
            case.clears_model_switch_slot,
            "{}: model_switch_slot",
            case.label
        );

        let cap_lines = session.capability_health_snapshot().render_lines(8);
        assert!(
            cap_lines.iter().any(|l| l.contains("proc:cap")),
            "{}: process capability health must survive",
            case.label
        );
        assert_eq!(
            !cap_lines.iter().any(|l| l.contains("sess:cap")),
            case.purges_session_cap_health,
            "{}: session capability health",
            case.label
        );

        assert_eq!(
            session.settled_wake_continuations == 0,
            case.resets_settled_wakes,
            "{}: settled_wake_continuations",
            case.label
        );

        let mode_synced = session.permission_mode.as_str() == "acceptEdits";
        assert_eq!(
            mode_synced, case.syncs_permission_mode,
            "{}: permission_mode sync",
            case.label
        );

        let (total_failures, _) = session
            .compaction_thrash
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stats();
        assert_eq!(
            total_failures == 0,
            case.clears_thrash_totals,
            "{}: compaction_thrash totals",
            case.label
        );
        let second_hit_ok = session
            .compaction_thrash
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .record_compaction_result(100, 99, Some(50))
            .is_ok();
        assert_eq!(
            second_hit_ok, case.clears_thrash_streaks,
            "{}: compaction_thrash streaks",
            case.label
        );

        let evidence_empty = RuntimeErrorEvidenceHook::from_store(session.error_evidence.clone())
            .collect(&[])
            .is_empty();
        assert_eq!(
            evidence_empty, case.resets_error_evidence,
            "{}: error_evidence",
            case.label
        );

        if let Some(expected_reason) = case.expected_epoch_reason {
            let ledger = session
                .request_projector
                .ledger
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            assert_eq!(
                ledger.pending_switch_reason,
                Some(expected_reason),
                "{}: pending_switch_reason",
                case.label
            );
        }

        assert_eq!(
            session
                .request_projector
                .cache_telemetry()
                .prev_prompt_tokens,
            case.expected_cache_prev_prompt,
            "{}: cache_tracker prev_prompt_tokens",
            case.label
        );
    }
}

#[test]
fn switch_leaf_clears_error_evidence_and_cache_tracker_when_load_fails() {
    use loom_core::LoomError;
    use loom_session::{Session, SessionEntry, SessionStore, SessionSummary};
    use std::sync::atomic::{AtomicBool, Ordering};

    struct FailLoadStore {
        inner: MemorySessionStore,
        fail_load: AtomicBool,
    }

    impl SessionStore for FailLoadStore {
        fn create(&self) -> Result<Session, LoomError> {
            self.inner.create()
        }
        fn load(&self, id: &str) -> Result<Session, LoomError> {
            if self.fail_load.load(Ordering::SeqCst) {
                return Err(LoomError::session("simulated load failure"));
            }
            self.inner.load(id)
        }
        fn list(&self) -> Result<Vec<SessionSummary>, LoomError> {
            self.inner.list()
        }
        fn append(&self, id: &str, kind: EntryKind) -> Result<SessionEntry, LoomError> {
            self.inner.append(id, kind)
        }
        fn append_from(
            &self,
            id: &str,
            parent_id: &loom_session::EntryId,
            kind: EntryKind,
        ) -> Result<SessionEntry, LoomError> {
            self.inner.append_from(id, parent_id, kind)
        }
        fn set_leaf(&self, id: &str, leaf: &loom_session::EntryId) -> Result<(), LoomError> {
            self.inner.set_leaf(id, leaf)
        }
        fn fork(&self, id: &str, entry_id: &loom_session::EntryId) -> Result<Session, LoomError> {
            self.inner.fork(id, entry_id)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let mut config = RuntimeConfig {
        model: Some("m".to_string()),
        provider: Some("p".to_string()),
        ..Default::default()
    };
    config.providers.insert(
        "p".to_string(),
        ProviderSettings {
            kind: "openai".to_string(),
            models: vec![ProviderModelConfig {
                id: "m".to_string(),
                context_window: Some(8192),
                max_output_tokens: Some(512),
                ..Default::default()
            }],
            ..Default::default()
        },
    );
    let catalog = build_catalog(&config);
    let resolved = resolve_model(
        &config,
        &catalog,
        &EnvKeys::new("T_M", "T_P", "T_U"),
        "m",
        &no_env,
    )
    .unwrap();
    let store = Arc::new(FailLoadStore {
        inner: MemorySessionStore::new(),
        fail_load: AtomicBool::new(false),
    });
    let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![]));
    let options = SessionOptions::new()
        .with_session_store(store.clone())
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .without_extensions();
    let mut session = RuntimeSession::new(
        SessionPaths::new(dir.path().join("ws"), ".state"),
        config,
        resolved,
        Some(provider),
        options,
        RuntimeHooks::new(),
    )
    .unwrap();

    seed_dirty_state(&mut session);
    assert!(
        !RuntimeErrorEvidenceHook::from_store(session.error_evidence.clone())
            .collect(&[])
            .is_empty()
    );
    assert_eq!(
        session
            .request_projector
            .cache_telemetry()
            .prev_prompt_tokens,
        Some(1009)
    );

    store.fail_load.store(true, Ordering::SeqCst);
    session.apply_transition(SessionTransition::SwitchLeaf);

    assert!(
        RuntimeErrorEvidenceHook::from_store(session.error_evidence.clone())
            .collect(&[])
            .is_empty(),
        "SwitchLeaf must clear stale error_evidence even when load_session fails"
    );
    assert_eq!(
        session
            .request_projector
            .cache_telemetry()
            .prev_prompt_tokens,
        None,
        "SwitchLeaf must clear stale cache_tracker even when load_session fails"
    );
}
