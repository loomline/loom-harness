//! Behavioral tests for atomic boundary entry persistence and cross-wake
//! settle continuation budgeting in `loom-runtime`.

mod session_support;

use std::sync::Arc;

use loom_core::{ErrorKind, MAX_BOUNDARY_ENTRY_BYTES, PendingBoundaryEntry};
use loom_runtime::{RuntimeHooks, RuntimeSession};
use loom_session::EntryKind;
use loom_testing::ScriptedProvider;
use serde_json::json;
use session_support::{TestEnv, bypass_config};

#[test]
fn boundary_entries_validate_atomically_before_session_append() {
    let env = TestEnv::new();
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let session = RuntimeSession::new(
        env.paths().clone(),
        config,
        resolved,
        Some(provider),
        env.options(),
        RuntimeHooks::new(),
    )
    .expect("session");
    let before = session.load_session().unwrap().entries.len();

    let err = session
        .commit_boundary_entries(&[
            PendingBoundaryEntry::Custom {
                custom_type: "valid".to_string(),
                data: json!({"ok": true}),
            },
            PendingBoundaryEntry::Custom {
                custom_type: "  ".to_string(),
                data: json!({"bad": true}),
            },
        ])
        .expect_err("blank custom_type must fail validation");
    assert_eq!(err.kind, ErrorKind::InvalidRequest);
    assert_eq!(session.load_session().unwrap().entries.len(), before);

    let oversized = "x".repeat(MAX_BOUNDARY_ENTRY_BYTES + 16);
    let err = session
        .commit_boundary_entries(&[
            PendingBoundaryEntry::Custom {
                custom_type: "valid".to_string(),
                data: json!({"ok": true}),
            },
            PendingBoundaryEntry::CustomMessage {
                custom_type: "huge".to_string(),
                content: json!(oversized),
                display: true,
                details: None,
            },
        ])
        .expect_err("oversized entry must fail validation");
    assert_eq!(err.kind, ErrorKind::InvalidRequest);
    assert_eq!(session.load_session().unwrap().entries.len(), before);

    session
        .commit_boundary_entries(&[
            PendingBoundaryEntry::Custom {
                custom_type: "checkpoint".to_string(),
                data: json!({"step": 2}),
            },
            PendingBoundaryEntry::CustomMessage {
                custom_type: "visible_note".to_string(),
                content: json!("shown to client and model"),
                display: true,
                details: Some(json!({"k": "v"})),
            },
            PendingBoundaryEntry::CustomMessage {
                custom_type: "hidden_note".to_string(),
                content: json!("model only note"),
                display: false,
                details: None,
            },
        ])
        .expect("valid batch commits atomically");

    let loaded = session.load_session().unwrap();
    assert_eq!(loaded.entries.len(), before + 3);
    assert!(matches!(
        &loaded.entries[before].kind,
        EntryKind::Custom {
            namespace: Some(ns),
            data,
        } if ns == "checkpoint" && data["step"] == 2
    ));
    assert!(matches!(
        &loaded.entries[before + 1].kind,
        EntryKind::CustomMessage {
            custom_type,
            display: true,
            ..
        } if custom_type == "visible_note"
    ));
    assert!(matches!(
        &loaded.entries[before + 2].kind,
        EntryKind::CustomMessage {
            custom_type,
            display: false,
            ..
        } if custom_type == "hidden_note"
    ));

    let model_text: String = loaded
        .project()
        .unwrap()
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|b| match b {
            loom_core::ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(model_text.contains("shown to client and model"));
    assert!(model_text.contains("model only note"));

    let client_text: String = loaded
        .project_client()
        .unwrap()
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|b| match b {
            loom_core::ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(client_text.contains("shown to client and model"));
    assert!(!client_text.contains("model only note"));
}

#[tokio::test]
async fn turn_end_and_before_settle_injected_user_messages_persist_and_survive_compaction() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use loom_core::{
        AgentEndReason, CancellationToken, ContentBlock, ContextItem, ContextTrust, Hook,
        LoomError, Message, MessageProvenance, ModelEvent, Role, TurnControl, TurnEndAction,
    };
    use loom_runtime::CompactionSettings;
    use loom_session::Summarizer;

    struct InjectBoundaryMessagesHook {
        turn_end_calls: AtomicUsize,
        before_settle_calls: AtomicUsize,
    }

    #[async_trait]
    impl Hook for InjectBoundaryMessagesHook {
        async fn on_turn_end(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            turn: usize,
            _continuation_active: bool,
        ) -> Result<TurnEndAction, LoomError> {
            let n = self.turn_end_calls.fetch_add(1, Ordering::SeqCst);
            if turn == 1 && n == 0 {
                return Ok(TurnEndAction {
                    items: vec![ContextItem::new(
                        vec![ContentBlock::text("turn-end injected reminder")],
                        MessageProvenance {
                            source: "hook:turn_end".to_string(),
                            trust: ContextTrust::Trusted,
                            kind: "turn_end_injection".to_string(),
                        },
                    )],
                    control: TurnControl::Continue,
                    reason: None,
                    entries: Vec::new(),
                });
            }
            Ok(TurnEndAction::default())
        }

        async fn before_settle(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            continuation_active: bool,
        ) -> Result<Option<TurnEndAction>, LoomError> {
            let n = self.before_settle_calls.fetch_add(1, Ordering::SeqCst);
            if !continuation_active && n == 0 {
                return Ok(Some(TurnEndAction {
                    items: vec![ContextItem::new(
                        vec![ContentBlock::text("before-settle verification check")],
                        MessageProvenance {
                            source: "hook:before_settle".to_string(),
                            trust: ContextTrust::Trusted,
                            kind: "settle_injection".to_string(),
                        },
                    )],
                    control: TurnControl::ForceContinue,
                    reason: Some("verify results".to_string()),
                    entries: Vec::new(),
                }));
            }
            Ok(None)
        }
    }

    struct StubSummarizer;
    #[async_trait]
    impl Summarizer for StubSummarizer {
        async fn summarize(&self, _messages: &[Message]) -> Result<String, LoomError> {
            Ok("earlier summary".to_string())
        }
    }

    let env = TestEnv::new();
    let mut config = bypass_config("gpt-4o-mini");
    config.compaction = Some(CompactionSettings {
        reserve_ratio: None,
        keep_turns: Some(3),
        keep_recent_tokens: None,
    });
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant_text("old reply"))],
        vec![ModelEvent::Message(Message::assistant_text("draft reply"))],
        vec![ModelEvent::Message(Message::assistant_text(
            "verified reply",
        ))],
    ]));
    let mut hooks = RuntimeHooks::new();
    hooks.hooks.add(Arc::new(InjectBoundaryMessagesHook {
        turn_end_calls: AtomicUsize::new(0),
        before_settle_calls: AtomicUsize::new(0),
    }));
    let options = env
        .options()
        .without_extensions()
        .with_summarizer(Arc::new(StubSummarizer));
    let mut session = RuntimeSession::new(
        env.paths().clone(),
        config,
        resolved,
        Some(provider),
        options,
        hooks,
    )
    .expect("session");

    // Seed an earlier turn so durable compaction has an older turn to compact
    // while keeping the recent injected user messages verbatim.
    assert_eq!(
        session
            .run_turn("earlier prompt", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap(),
        AgentEndReason::Completed
    );

    let loaded_before_compact = session.load_session().unwrap();
    let persisted_users: Vec<(String, Option<String>)> = loaded_before_compact
        .entries
        .iter()
        .filter_map(|entry| match &entry.kind {
            EntryKind::Message { message } if message.role == Role::User => {
                let text = message
                    .content
                    .iter()
                    .filter_map(|b| match b {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("");
                Some((text, message.provenance_source().map(str::to_string)))
            }
            _ => None,
        })
        .collect();
    assert!(
        persisted_users.iter().any(|(text, source)| {
            text == "turn-end injected reminder" && source.as_deref() == Some("hook:turn_end")
        }),
        "on_turn_end injected User message must be persisted to SessionStore: {persisted_users:?}"
    );
    assert!(
        persisted_users.iter().any(|(text, source)| {
            text == "before-settle verification check"
                && source.as_deref() == Some("hook:before_settle")
        }),
        "before_settle injected User message must be persisted to SessionStore: {persisted_users:?}"
    );

    // Run a second user prompt so compaction keeps the injected messages in the
    // recent suffix after compacting the oldest turn.
    assert_eq!(
        session
            .run_turn("follow-up", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap(),
        AgentEndReason::Completed
    );

    let compacted = session.compact(true).await.unwrap();
    assert!(compacted.is_some(), "compaction should commit an entry");

    let projected_texts: Vec<String> = session
        .project()
        .unwrap()
        .into_iter()
        .filter(|m| m.role == Role::User)
        .map(|m| {
            m.content
                .into_iter()
                .filter_map(|b| match b {
                    ContentBlock::Text { text } => Some(text),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("")
        })
        .collect();
    assert!(
        projected_texts
            .iter()
            .any(|text| text == "turn-end injected reminder"),
        "on_turn_end injected User message must survive compaction projection: {projected_texts:?}"
    );
    assert!(
        projected_texts
            .iter()
            .any(|text| text == "before-settle verification check"),
        "before_settle injected User message must survive compaction projection: {projected_texts:?}"
    );
}

#[tokio::test]
async fn turn_end_injected_user_message_does_not_steal_queued_steer_slot() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use loom_core::{
        AgentEndReason, CancellationToken, ContentBlock, ContextItem, ContextTrust, Hook,
        LoomError, Message, MessageProvenance, ModelEvent, Role, TurnControl, TurnEndAction,
    };

    struct TurnEndInjectOnceHook {
        calls: AtomicUsize,
    }

    #[async_trait]
    impl Hook for TurnEndInjectOnceHook {
        async fn on_turn_end(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            turn: usize,
            _continuation_active: bool,
        ) -> Result<TurnEndAction, LoomError> {
            if turn == 1 && self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                return Ok(TurnEndAction {
                    items: vec![ContextItem::new(
                        vec![ContentBlock::text("turn-end hook note")],
                        MessageProvenance {
                            source: "hook:turn_end".to_string(),
                            trust: ContextTrust::Trusted,
                            kind: "turn_end_injection".to_string(),
                        },
                    )],
                    control: TurnControl::Continue,
                    reason: None,
                    entries: Vec::new(),
                });
            }
            Ok(TurnEndAction::default())
        }
    }

    let env = TestEnv::new();
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant_text("reply one"))],
        vec![ModelEvent::Message(Message::assistant_text("reply two"))],
    ]));
    let mut hooks = RuntimeHooks::new();
    hooks.hooks.add(Arc::new(TurnEndInjectOnceHook {
        calls: AtomicUsize::new(0),
    }));
    let mut session = RuntimeSession::new(
        env.paths().clone(),
        config,
        resolved,
        Some(provider),
        env.options().without_extensions(),
        hooks,
    )
    .expect("session");

    let steer = session.prepare_turn_steering();
    assert!(steer.steer("queued user steer"));

    let reason = session
        .run_turn("initial prompt", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);

    let persisted_users: Vec<String> = session
        .project()
        .unwrap()
        .into_iter()
        .filter(|m| m.role == Role::User)
        .map(|m| {
            m.content
                .into_iter()
                .filter_map(|b| match b {
                    ContentBlock::Text { text } => Some(text),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("")
        })
        .collect();
    assert_eq!(
        persisted_users,
        vec![
            "initial prompt".to_string(),
            "turn-end hook note".to_string(),
            "queued user steer".to_string(),
        ],
        "on_turn_end injection and queued steer must both persist in causal order without colliding"
    );
}

#[cfg(feature = "extensions")]
mod extension_budget {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use loom_core::{AgentEndReason, AgentInput, CancellationToken, Message, ModelEvent};
    use loom_ext::abi::{
        ABI_API_VERSION, AbiExecutionScope, AbiManifest, EVENT_SUBSCRIBE, ExtensionContribution,
        ExtensionOrigin, HostServiceRouter, InputDelivery, InputRequest, LifecycleEvent,
        SERVICE_INPUT_ADMISSION, ServiceCall, TURN_REQUEST,
    };
    use loom_ext_host::{NativeExtension, StaticRustAdapter};
    use loom_runtime::extensions::InMemoryRuntimeSource;
    use loom_runtime::{DEFAULT_MAX_SETTLED_WAKE_CONTINUATIONS, ExtensionHostSpec};

    struct SelfExcitingExt {
        settled_calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl NativeExtension for SelfExcitingExt {
        fn id(&self) -> &str {
            "self-exciter"
        }

        fn origin(&self) -> ExtensionOrigin {
            ExtensionOrigin::extension("self-exciter")
        }

        fn manifest(&self) -> AbiManifest {
            AbiManifest {
                id: "self-exciter".to_string(),
                name: "self-exciter".to_string(),
                version: "0.1.0".to_string(),
                api_version: ABI_API_VERSION,
                runtime: Some("native".to_string()),
                requires: vec![EVENT_SUBSCRIBE.to_string(), TURN_REQUEST.to_string()],
                ..AbiManifest::default()
            }
        }

        fn build_contributions(
            &self,
            _router: Arc<dyn HostServiceRouter>,
        ) -> Result<ExtensionContribution, loom_core::LoomError> {
            Ok(ExtensionContribution::new("self-exciter", self.origin()))
        }

        async fn on_lifecycle(
            &self,
            event: LifecycleEvent,
            scope: AbiExecutionScope,
            generation: u64,
            router: Arc<dyn HostServiceRouter>,
        ) -> Result<(), loom_core::LoomError> {
            if matches!(event, LifecycleEvent::AgentSettled { .. }) {
                let n = self.settled_calls.fetch_add(1, Ordering::SeqCst);
                let req = InputRequest::new(
                    "extension:self-exciter",
                    InputDelivery::Queue,
                    format!("wake-{n}"),
                    AgentInput::text(format!("wake-{n}")),
                );
                let _ = router
                    .invoke(ServiceCall::new(
                        "self-exciter",
                        generation,
                        scope,
                        CancellationToken::new(),
                        SERVICE_INPUT_ADMISSION,
                        "request_input",
                        serde_json::to_value(req).unwrap(),
                    ))
                    .await;
            }
            Ok(())
        }
    }

    fn make_spec(settled_calls: Arc<AtomicUsize>) -> ExtensionHostSpec {
        let adapter = Arc::new(
            StaticRustAdapter::new().with_extension(Arc::new(SelfExcitingExt { settled_calls })),
        );
        let specs = adapter.extension_specs();
        ExtensionHostSpec::new()
            .with_adapter(adapter)
            .with_source(Arc::new(InMemoryRuntimeSource::new(specs)))
    }

    #[tokio::test]
    async fn cross_wake_settle_budget_halts_loop_and_resets_on_user_turn() {
        let env = TestEnv::new();
        let settled_calls = Arc::new(AtomicUsize::new(0));
        let config = bypass_config("gpt-4o-mini");
        let resolved = env.resolved(&config, "gpt-4o-mini");
        let provider = Arc::new(ScriptedProvider::new(vec![
            vec![ModelEvent::Message(Message::assistant_text("t1"))],
            vec![ModelEvent::Message(Message::assistant_text("t2"))],
        ]));
        let options = env
            .options()
            .with_extension_host_spec(make_spec(Arc::clone(&settled_calls)))
            .with_max_settled_wake_continuations(2);
        let mut session = RuntimeSession::new(
            env.paths().clone(),
            config,
            resolved,
            Some(provider),
            options,
            RuntimeHooks::new(),
        )
        .expect("session");
        assert_eq!(session.max_settled_wake_continuations(), 2);

        assert_eq!(
            session
                .dispatch_settled("user", Some(AgentEndReason::Completed), None)
                .await
                .unwrap(),
            1
        );
        assert_eq!(session.settled_wake_continuations(), 1);
        assert_eq!(
            session
                .dispatch_settled("wake", Some(AgentEndReason::Completed), None)
                .await
                .unwrap(),
            1
        );
        assert_eq!(session.settled_wake_continuations(), 2);
        assert_eq!(
            session
                .dispatch_settled("wake", Some(AgentEndReason::Completed), None)
                .await
                .unwrap(),
            0
        );
        assert_eq!(settled_calls.load(Ordering::SeqCst), 2);

        let reason = session
            .run_turn("new prompt", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap();
        assert_eq!(reason, AgentEndReason::Completed);
        assert_eq!(session.settled_wake_continuations(), 0);
        assert_eq!(
            session
                .dispatch_settled("user", Some(AgentEndReason::Completed), None)
                .await
                .unwrap(),
            1
        );
        assert_eq!(settled_calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn cross_wake_settle_budget_zero_disables_post_settle_wakes() {
        let env = TestEnv::new();
        let settled_calls = Arc::new(AtomicUsize::new(0));
        let config = bypass_config("gpt-4o-mini");
        let resolved = env.resolved(&config, "gpt-4o-mini");
        let provider = Arc::new(ScriptedProvider::new(vec![]));
        let options = env
            .options()
            .with_extension_host_spec(make_spec(Arc::clone(&settled_calls)))
            .with_max_settled_wake_continuations(0);
        let mut session = RuntimeSession::new(
            env.paths().clone(),
            config,
            resolved,
            Some(provider),
            options,
            RuntimeHooks::new(),
        )
        .expect("session");
        assert_eq!(session.max_settled_wake_continuations(), 0);
        assert_eq!(
            session
                .dispatch_settled("user", Some(AgentEndReason::Completed), None)
                .await
                .unwrap(),
            0
        );
        assert_eq!(settled_calls.load(Ordering::SeqCst), 0);
        assert_eq!(DEFAULT_MAX_SETTLED_WAKE_CONTINUATIONS, 4);
    }
}
