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
