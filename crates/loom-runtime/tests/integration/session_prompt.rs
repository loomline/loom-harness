use crate::session_support;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::session_support::{TestEnv, bypass_config};
use loom_core::{AgentEndReason, ModelEvent, PromptSection};
use loom_runtime::{ContextFileEntry, ContextFilePolicy, PromptParts, RuntimeHooks};
use loom_testing::ScriptedProvider;

fn write(path: &std::path::Path, contents: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, contents).unwrap();
}

#[tokio::test]
async fn prompt_assembler_rebuilds_with_context_trust() {
    let env = TestEnv::new();
    write(&env.workspace.join("CTX.md"), "workspace secret");
    write(&env.config_dir.join("CTX.md"), "user context body");
    let policy = ContextFilePolicy::new([
        ContextFileEntry::nearest("ctx", "Context", "CTX.md").require_trust(true)
    ]);

    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        loom_core::Message::assistant_text("ok"),
    )]]));
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_for_assembler = calls.clone();
    let hooks = RuntimeHooks::new()
        .with_context_files(policy.clone())
        .with_prompt_assembler(move |context| {
            calls_for_assembler.fetch_add(1, Ordering::SeqCst);
            let mut parts =
                PromptParts::new().with_role(PromptSection::new("role", "Role", "host role"));
            parts.push_instruction(PromptSection::new(
                "tools",
                "Tools",
                format!("tool-count:{}", context.tools.len()),
            ));
            parts
        });
    let config = bypass_config("gpt-4o-mini");
    let mut session = env.start(config.clone(), "gpt-4o-mini", Some(provider), hooks);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let rendered = session.system_prompt().render();
    assert!(rendered.contains("host role"));
    assert!(rendered.contains("user context body"));
    assert!(!rendered.contains("workspace secret"));
    assert!(session.latest_prompt_snapshot().unwrap().is_none());

    // Running a turn keeps the user-file context in the request and records
    // the single post-hook prompt snapshot.
    let provider_requests = session.provider();
    assert_eq!(provider_requests.name(), "scripted");
    let reason = session
        .run_turn("hello", loom_core::CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert!(session.latest_prompt_snapshot().unwrap().is_some());

    // Trusted projects prefer the workspace file over the user fallback.
    let mut trusted = config;
    trusted.trust_project = true;
    let hooks = RuntimeHooks::new().with_context_files(policy);
    let trusted_provider = Arc::new(ScriptedProvider::new(vec![]));
    let trusted_session = env.start(trusted, "gpt-4o-mini", Some(trusted_provider), hooks);
    let prompt = trusted_session.system_prompt().render();
    assert!(prompt.contains("workspace secret"));
    assert!(!prompt.contains("user context body"));
}

#[tokio::test]
async fn prompt_request_contains_captured_system_prompt_and_tools() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        loom_core::Message::assistant_text("ok"),
    )]]));
    let hooks = RuntimeHooks::new()
        .with_prompt_parts(PromptParts::new().with_role(PromptSection::new(
            "role",
            "Role",
            "captured prompt",
        )))
        .with_tool(Arc::new(session_support::TestTool::new("echo")));
    let mut session = env.start(
        bypass_config("gpt-4o-mini"),
        "gpt-4o-mini",
        Some(provider.clone()),
        hooks,
    );
    session
        .run_turn("hi", loom_core::CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    let request = &provider.requests()[0];
    let system = request.system.as_deref().unwrap();
    assert!(system.contains("captured prompt"), "{system}");
    assert_eq!(
        request
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>(),
        vec!["echo"]
    );
    let snapshot = session.latest_prompt_snapshot().unwrap().unwrap();
    assert_eq!(snapshot.prompt, system);
    assert_eq!(snapshot.tools, vec!["echo".to_string()]);
}

#[tokio::test]
async fn turn_one_records_single_post_hook_prompt_snapshot_without_duplicate() {
    struct AppendSectionHook;

    #[async_trait::async_trait]
    impl loom_core::Hook for AppendSectionHook {
        async fn on_system_prompt(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            sections: &mut Vec<PromptSection>,
        ) -> Result<(), loom_core::LoomError> {
            sections.push(PromptSection::new(
                "dynamic",
                "Dynamic",
                "post-hook section body",
            ));
            Ok(())
        }
    }

    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        loom_core::Message::assistant_text("ok"),
    )]]));
    let hooks = RuntimeHooks::new()
        .with_prompt_parts(PromptParts::new().with_role(PromptSection::new(
            "role",
            "Role",
            "base role",
        )))
        .with_hook(Arc::new(AppendSectionHook));
    let mut session = env.start(
        bypass_config("gpt-4o-mini"),
        "gpt-4o-mini",
        Some(provider),
        hooks,
    );

    assert!(session.latest_prompt_snapshot().unwrap().is_none());
    let reason = session
        .run_turn("hello", loom_core::CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);

    let entries = env.store.entries(session.session_id()).unwrap();
    let snapshots: Vec<_> = entries
        .iter()
        .filter(|e| matches!(e.kind, loom_session::EntryKind::PromptSnapshot { .. }))
        .collect();
    assert_eq!(
        snapshots.len(),
        1,
        "turn 1 must write a single authoritative post-hook PromptSnapshot"
    );
    let latest = session.latest_prompt_snapshot().unwrap().unwrap();
    assert!(latest.prompt.contains("post-hook section body"));
    assert!(latest.sections.iter().any(|s| s.id == "dynamic"));
}

#[tokio::test]
async fn before_provider_request_system_mutation_records_changed_sections() {
    struct RewriteSystemHook {
        enabled: Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait::async_trait]
    impl loom_core::Hook for RewriteSystemHook {
        async fn before_provider_request(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            request: &mut loom_core::ModelRequest,
        ) -> Result<loom_core::Verdict, loom_core::LoomError> {
            if self.enabled.load(Ordering::SeqCst) {
                let current = request.system.as_deref().unwrap_or_default();
                request.system = Some(format!("{current}\n[raw mutated suffix]"));
            }
            Ok(loom_core::Verdict::Continue)
        }
    }

    let enabled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(loom_core::Message::assistant_text(
            "t1",
        ))],
        vec![ModelEvent::Message(loom_core::Message::assistant_text(
            "t2",
        ))],
    ]));
    let hooks = RuntimeHooks::new()
        .with_prompt_parts(PromptParts::new().with_role(PromptSection::new(
            "role",
            "Role",
            "stable role",
        )))
        .with_hook(Arc::new(RewriteSystemHook {
            enabled: Arc::clone(&enabled),
        }));
    let mut session = env.start(
        bypass_config("gpt-4o-mini"),
        "gpt-4o-mini",
        Some(provider),
        hooks,
    );

    session
        .run_turn("one", loom_core::CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    enabled.store(true, Ordering::SeqCst);
    session
        .run_turn("two", loom_core::CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();

    let entries = env.store.entries(session.session_id()).unwrap();
    let snapshots: Vec<_> = entries
        .iter()
        .filter_map(|e| match &e.kind {
            loom_session::EntryKind::PromptSnapshot {
                prompt,
                changed_sections,
                ..
            } => Some((prompt.clone(), changed_sections.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(snapshots.len(), 2);
    assert_eq!(snapshots[0].1, None);
    assert!(snapshots[1].0.contains("[raw mutated suffix]"));
    assert_eq!(snapshots[1].1, Some(vec!["system".to_string()]));
}

#[tokio::test]
async fn capture_on_accept_ignores_metadata_events_on_failed_turn() {
    struct RewriteOnTurnHook;

    #[async_trait::async_trait]
    impl loom_core::Hook for RewriteOnTurnHook {
        async fn before_provider_request(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            request: &mut loom_core::ModelRequest,
        ) -> Result<loom_core::Verdict, loom_core::LoomError> {
            request.system = Some("REJECTED_SYSTEM_PROMPT".to_string());
            Ok(loom_core::Verdict::Continue)
        }
    }

    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![vec![
        ModelEvent::CompactionStart {
            trigger: loom_core::CompactionTrigger::Manual,
        },
        ModelEvent::CompactionEnd {
            trigger: loom_core::CompactionTrigger::Manual,
            outcome: loom_core::CompactionOutcome::Skipped,
            error: None,
        },
        ModelEvent::Error(loom_core::LoomError::provider("boom").with_retryable(false)),
    ]]));
    let hooks = RuntimeHooks::new()
        .with_prompt_parts(PromptParts::new().with_role(PromptSection::new(
            "role",
            "Role",
            "base role",
        )))
        .with_hook(Arc::new(RewriteOnTurnHook));
    let mut session = env.start(
        bypass_config("gpt-4o-mini"),
        "gpt-4o-mini",
        Some(provider),
        hooks,
    );

    let reason = session
        .run_turn("go", loom_core::CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Error);
    let snapshot = session.latest_prompt_snapshot().unwrap().unwrap();
    assert_ne!(snapshot.prompt, "REJECTED_SYSTEM_PROMPT");
    assert!(snapshot.prompt.contains("base role"));
}

#[tokio::test]
async fn manual_compaction_passes_post_hook_system_prompt_to_summarizer() {
    struct PostHookSystemSuffix;

    #[async_trait::async_trait]
    impl loom_core::Hook for PostHookSystemSuffix {
        async fn on_system_prompt(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            sections: &mut Vec<PromptSection>,
        ) -> Result<(), loom_core::LoomError> {
            sections.push(PromptSection::new(
                "hook_extra",
                "Hook Extra",
                "POST_HOOK_CACHE_PREFIX_SENTINEL",
            ));
            Ok(())
        }
    }

    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(loom_core::Message::assistant_text(
            "turn 1 reply ".repeat(40),
        ))],
        vec![ModelEvent::Message(loom_core::Message::assistant_text(
            "turn 2 reply",
        ))],
        vec![ModelEvent::Message(loom_core::Message::assistant_text(
            "compacted summary",
        ))],
    ]));
    let hooks = RuntimeHooks::new()
        .with_prompt_parts(PromptParts::new().with_role(PromptSection::new(
            "role",
            "Role",
            "base role",
        )))
        .with_hook(Arc::new(PostHookSystemSuffix));
    let mut config = bypass_config("gpt-4o-mini");
    config.compaction = Some(loom_runtime::CompactionSettings {
        reserve_ratio: Some(0.0),
        keep_turns: Some(1),
        keep_recent_tokens: None,
    });
    let mut session = env.start(config, "gpt-4o-mini", Some(provider.clone()), hooks);

    session
        .run_turn(
            "hello one",
            loom_core::CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
    session
        .run_turn(
            "hello two",
            loom_core::CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
    let compact_entry = session.compact(true).await.unwrap();
    assert!(compact_entry.is_some());

    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    let turn_system = requests[0].system.as_deref().unwrap();
    let compact_system = requests[2].system.as_deref().unwrap();
    assert!(
        turn_system.contains("POST_HOOK_CACHE_PREFIX_SENTINEL"),
        "{turn_system}"
    );
    assert_eq!(
        compact_system, turn_system,
        "manual compaction must reuse exact post-hook rendered system prompt"
    );
}

#[tokio::test]
async fn cancelling_turn_one_before_provider_acceptance_skips_fallback_prompt_snapshot() {
    struct MutateBeforeSendHook;

    #[async_trait::async_trait]
    impl loom_core::Hook for MutateBeforeSendHook {
        async fn before_provider_request(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            request: &mut loom_core::ModelRequest,
        ) -> Result<loom_core::Verdict, loom_core::LoomError> {
            request.system = Some("MUTATED_BY_BEFORE_SEND".to_string());
            Ok(loom_core::Verdict::Continue)
        }
    }

    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let hooks = RuntimeHooks::new()
        .with_prompt_parts(PromptParts::new().with_role(PromptSection::new(
            "role",
            "Role",
            "base role",
        )))
        .with_hook(Arc::new(MutateBeforeSendHook));
    let mut session = env.start(
        bypass_config("gpt-4o-mini"),
        "gpt-4o-mini",
        Some(provider),
        hooks,
    );

    let cancel = loom_core::CancellationToken::new();
    cancel.cancel();
    let reason = session
        .run_turn("hello", cancel, &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Cancelled);
    assert!(
        session.latest_prompt_snapshot().unwrap().is_none(),
        "cancelling turn 1 before provider acceptance must leave latest_prompt_snapshot None"
    );
}

#[tokio::test]
async fn session_reset_switch_and_rebuild_clear_stale_post_hook_prompt_for_compaction() {
    use loom_session::SessionStore;

    struct ConditionalHookSection {
        enabled: Arc<std::sync::atomic::AtomicBool>,
        sentinel: &'static str,
    }

    #[async_trait::async_trait]
    impl loom_core::Hook for ConditionalHookSection {
        async fn on_system_prompt(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            sections: &mut Vec<PromptSection>,
        ) -> Result<(), loom_core::LoomError> {
            if self.enabled.load(Ordering::SeqCst) {
                sections.push(PromptSection::new(
                    "hook_extra",
                    "Hook Extra",
                    self.sentinel,
                ));
            }
            Ok(())
        }
    }

    let enabled = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let sentinel = "STALE_SESSION_A_POST_HOOK_SENTINEL";
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(loom_core::Message::assistant_text(
            "session A turn 1",
        ))],
        vec![ModelEvent::Message(loom_core::Message::assistant_text(
            "session B summary after reset",
        ))],
        vec![ModelEvent::Message(loom_core::Message::assistant_text(
            "session B turn 1",
        ))],
        vec![ModelEvent::Message(loom_core::Message::assistant_text(
            "session C summary after switch",
        ))],
        vec![ModelEvent::Message(loom_core::Message::assistant_text(
            "session C turn 1",
        ))],
        vec![ModelEvent::Message(loom_core::Message::assistant_text(
            "session C summary after rebuild",
        ))],
    ]));
    let hooks = RuntimeHooks::new()
        .with_prompt_parts(PromptParts::new().with_role(PromptSection::new(
            "role",
            "Role",
            "base role",
        )))
        .with_hook(Arc::new(ConditionalHookSection {
            enabled: Arc::clone(&enabled),
            sentinel,
        }));
    let mut config = bypass_config("gpt-4o-mini");
    config.compaction = Some(loom_runtime::CompactionSettings {
        reserve_ratio: Some(0.0),
        keep_turns: Some(1),
        keep_recent_tokens: None,
    });
    let mut session = env.start(config, "gpt-4o-mini", Some(provider.clone()), hooks);

    let seed_two_turns = |store: &dyn SessionStore, session_id: &str| {
        for msg in [
            loom_core::Message::user("older prompt ".repeat(20)),
            loom_core::Message::assistant_text("older reply ".repeat(20)),
            loom_core::Message::user("recent prompt"),
            loom_core::Message::assistant_text("recent reply"),
        ] {
            store
                .append(
                    session_id,
                    loom_session::EntryKind::Message { message: msg },
                )
                .unwrap();
        }
    };

    // 1. Run turn on Session A with sentinel, then reset to Session B.
    session
        .run_turn("hello A", loom_core::CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert!(
        provider.requests()[0]
            .system
            .as_deref()
            .unwrap()
            .contains(sentinel)
    );
    enabled.store(false, Ordering::SeqCst);
    let session_b_id = session.reset_to_new_session().unwrap();
    let active_store = session.store();
    seed_two_turns(active_store.as_ref(), &session_b_id);
    assert!(session.compact(true).await.unwrap().is_some());
    let requests = provider.requests();
    let reset_compact_sys = requests[1].system.as_deref().unwrap();
    assert!(
        !reset_compact_sys.contains(sentinel),
        "compact after reset_to_new_session must not leak previous session prompt: {reset_compact_sys}"
    );
    assert!(reset_compact_sys.contains("base role"));

    // 2. Run turn on Session B with sentinel, then switch to Session C.
    enabled.store(true, Ordering::SeqCst);
    session
        .run_turn("hello B", loom_core::CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert!(
        provider.requests()[2]
            .system
            .as_deref()
            .unwrap()
            .contains(sentinel)
    );
    enabled.store(false, Ordering::SeqCst);
    let session_c_id = env.store.create().unwrap().id;
    seed_two_turns(env.store.as_ref(), &session_c_id);
    session.switch_session(&session_c_id).await.unwrap();
    assert!(session.compact(true).await.unwrap().is_some());
    let requests = provider.requests();
    let switch_compact_sys = requests[3].system.as_deref().unwrap();
    assert!(
        !switch_compact_sys.contains(sentinel),
        "compact after switch_session must not leak previous session prompt: {switch_compact_sys}"
    );
    assert!(switch_compact_sys.contains("base role"));

    // 3. Run turn on Session C with sentinel, then rebuild agent before compacting.
    enabled.store(true, Ordering::SeqCst);
    session
        .run_turn("hello C", loom_core::CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert!(
        provider.requests()[4]
            .system
            .as_deref()
            .unwrap()
            .contains(sentinel)
    );
    enabled.store(false, Ordering::SeqCst);
    session.set_thinking_level("low").unwrap();
    assert!(session.compact(true).await.unwrap().is_some());
    let requests = provider.requests();
    let rebuild_compact_sys = requests[5].system.as_deref().unwrap();
    assert!(
        !rebuild_compact_sys.contains(sentinel),
        "compact after rebuild_agent must not leak pre-rebuild post-hook prompt: {rebuild_compact_sys}"
    );
    assert!(rebuild_compact_sys.contains("base role"));
}
