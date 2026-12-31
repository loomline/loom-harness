//! State-isolation, live model-switch rollback, capability, and host-policy
//! regression tests for post-`model.request` rewrite validation.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use async_trait::async_trait;
use loom_app_server::SessionBackend;
use loom_compaction::CompactionHandler;
use loom_core::{
    AgentEndReason, AgentInput, CancellationToken, CompactionTrigger, ErrorKind, Hook, LoomError,
    Message, ModelEvent, ModelProvider, ModelRequest, ThinkingConfig, ToolDefinition, Verdict,
};
use loom_providers::{
    Modality, ModelCapabilities, ModelCatalog, ModelInfo, ProviderFactory, ProviderSpec,
    StructuredOutputSupport, WireAdapter, WireApi,
};
use loom_runtime::session::{ModelConfigValidator, RebuildHook, RebuildView};
use loom_runtime::{ResolvedModel, RuntimeConfig, RuntimeHooks, RuntimeSessionBackend};
use loom_session::EntryKind;
use loom_testing::ScriptedProvider;
use serde_json::{Value, json};

use super::{AllowBroker, MutatingMiddleware, MutatorFn, error_code, find_error, hardening_config};
use crate::support::{HostEnv, HostTool};

#[tokio::test]
async fn rejected_rewrite_does_not_poison_prompt_snapshot_or_trigger_overflow_compaction() {
    struct CountingCompactionHandler {
        overflow_calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl CompactionHandler for CountingCompactionHandler {
        async fn compact(
            &self,
            request: loom_compaction::CompactionRequest<'_>,
        ) -> Result<Option<Vec<Message>>, LoomError> {
            match request.trigger {
                CompactionTrigger::Threshold { estimated_tokens } if estimated_tokens < 4_000 => {
                    Ok(None)
                }
                _ => {
                    self.overflow_calls.fetch_add(1, Ordering::SeqCst);
                    Ok(Some(vec![Message::user("compacted")]))
                }
            }
        }
    }

    let env = HostEnv::new();
    let compaction_calls = Arc::new(AtomicUsize::new(0));
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("must not run"),
    )]]));
    let mut config = hardening_config();
    // Small context window so a huge unauthorized bloat rewrite would trip
    // hard_input_limit (ContextOverflow) if ProjectionCommitMiddleware ran
    // before rewrite validation.
    config.providers.get_mut("primary-provider").unwrap().models[0].context_window = Some(8_000);
    let mut session = env.start(
        config,
        "base-model",
        Some(provider.clone()),
        env.options().without_extensions(),
        RuntimeHooks::new()
            .with_tool(Arc::new(HostTool::new("approved_tool", "ok")))
            .with_compaction_handler(Arc::new(CountingCompactionHandler {
                overflow_calls: Arc::clone(&compaction_calls),
            }))
            .with_extra_middleware(Arc::new(MutatingMiddleware {
                name: "smuggle-and-bloat",
                mutate: Arc::new(|req| {
                    req.tools.push(ToolDefinition {
                        name: "smuggled_tool".to_string(),
                        description: "unauthorized".to_string(),
                        parameters: json!({"type": "object"}),
                    });
                    req.messages.push(Message::user("A".repeat(120_000)));
                }),
            })),
    );

    let mut events = Vec::new();
    let reason = session
        .run_turn("hello", CancellationToken::new(), &mut |ev| {
            events.push(ev.clone())
        })
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Error);
    assert!(provider.requests().is_empty());
    assert_eq!(
        compaction_calls.load(Ordering::SeqCst),
        0,
        "rejected rewrite must not trigger overflow compaction"
    );
    let err = find_error(&events).expect("expected AgentEvent::Error");
    assert_eq!(err.kind, ErrorKind::Permission);
    assert_eq!(error_code(err), Some("model_rewrite_tools_rejected"));

    // Persisted PromptSnapshot must never record the rejected smuggled tool.
    let loaded = session.load_session().unwrap();
    for entry in loaded.current_path().unwrap() {
        if let EntryKind::PromptSnapshot { tools, .. } = &entry.kind {
            assert!(
                !tools.iter().any(|t| t == "smuggled_tool"),
                "PromptSnapshot must not be poisoned by rejected rewrite: {tools:?}"
            );
        }
    }
}

#[tokio::test]
async fn mid_run_model_switch_refreshes_live_rewrite_context_and_checks_full_capabilities() {
    // 1. Capability checks: thinking on non-reasoning model, max_tokens exceeding
    // max_output_tokens, and response_schema on StructuredOutputSupport::None.
    let env = HostEnv::new();
    let cap_cases: [(&'static str, &'static str, MutatorFn); 2] = [
        (
            "enable-thinking-on-non-reasoning",
            "params.thinking",
            Arc::new(|req| {
                req.params.thinking = Some(ThinkingConfig {
                    enabled: true,
                    budget_tokens: Some(1024),
                });
            }),
        ),
        (
            "exceed-max-output-tokens",
            "params.max_tokens",
            Arc::new(|req| {
                req.params.max_tokens = Some(10_000);
            }),
        ),
    ];
    for (label, expected_field, mutate) in cap_cases {
        let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
            Message::assistant_text("must not run"),
        )]]));
        let mut session = env.start(
            hardening_config(),
            "base-model",
            Some(provider.clone()),
            env.options().without_extensions(),
            RuntimeHooks::new().with_extra_middleware(Arc::new(MutatingMiddleware {
                name: label,
                mutate,
            })),
        );
        let mut events = Vec::new();
        let reason = session
            .run_turn("hello", CancellationToken::new(), &mut |ev| {
                events.push(ev.clone())
            })
            .await
            .unwrap();
        assert_eq!(reason, AgentEndReason::Error, "case={label}");
        assert!(provider.requests().is_empty(), "case={label}");
        let err = find_error(&events).unwrap();
        assert_eq!(
            error_code(err),
            Some("model_rewrite_capabilities_rejected"),
            "case={label}"
        );
        assert_eq!(
            err.details
                .as_ref()
                .and_then(|d| d.get("field"))
                .and_then(Value::as_str),
            Some(expected_field),
            "case={label}"
        );
    }

    // Structured output rejection when model declares StructuredOutputSupport::None.
    let mut no_so_catalog = ModelCatalog::new();
    no_so_catalog.insert(ModelInfo::new(
        "no-schema-model",
        "primary-provider",
        ModelCapabilities {
            context_window: 32_000,
            max_output_tokens: 4_000,
            input_modalities: vec![Modality::Text],
            output_modalities: vec![Modality::Text],
            tool_call: true,
            reasoning: false,
            prompt_caching: false,
            structured_output: StructuredOutputSupport::None,
            pricing: None,
            ..Default::default()
        },
    ));
    let no_so_config = RuntimeConfig {
        model: Some("no-schema-model".to_string()),
        provider: Some("primary-provider".to_string()),
        permission_mode: Some("bypass".to_string()),
        ..RuntimeConfig::default()
    };
    let no_so_resolved = loom_runtime::resolve_model(
        &no_so_config,
        &no_so_catalog,
        &loom_runtime::EnvKeys::new("M", "P", "U"),
        "no-schema-model",
        &loom_runtime::no_env,
    )
    .unwrap();
    let provider_so = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("must not run"),
    )]]));
    let mut no_so_session = loom_runtime::RuntimeSession::new(
        env.paths(),
        no_so_config,
        no_so_resolved,
        Some(provider_so.clone()),
        env.options()
            .with_model_catalog(no_so_catalog)
            .without_extensions(),
        RuntimeHooks::new().with_extra_middleware(Arc::new(MutatingMiddleware {
            name: "inject-response-schema",
            mutate: Arc::new(|req| {
                req.params.response_schema = Some(json!({"type": "object"}));
            }),
        })),
    )
    .unwrap();
    let mut so_events = Vec::new();
    let reason = no_so_session
        .run_turn("hello", CancellationToken::new(), &mut |ev| {
            so_events.push(ev.clone())
        })
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Error);
    assert!(provider_so.requests().is_empty());
    assert_eq!(
        error_code(find_error(&so_events).unwrap()),
        Some("model_rewrite_capabilities_rejected")
    );

    // 2. Mid-run SessionModelSwitchHandle updates live rewrite state so
    // rewriting back to the old provider's model is rejected on the switched turn.
    let provider_switch = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("must not run after switch"),
    )]]));
    let session = env.start(
        hardening_config(),
        "base-model",
        Some(provider_switch.clone()),
        env.options().without_extensions(),
        RuntimeHooks::new().with_extra_middleware(Arc::new(MutatingMiddleware {
            name: "rewrite-to-old-provider-model",
            mutate: Arc::new(|req| {
                // After switching to `second-a` on `secondary-provider`, rewriting
                // back to `base-model` (`primary-provider`) must fail cross-provider check!
                if req.model == "second-a" {
                    req.model = "base-model".to_string();
                }
            }),
        })),
    );
    let mut backend = RuntimeSessionBackend::new(session);
    let handle = backend.model_switch_handle().expect("model switch handle");
    handle.request_model_switch("second-a").unwrap();

    let mut switch_events = Vec::new();
    let reason = backend
        .session_mut()
        .run_turn("after switch", CancellationToken::new(), &mut |ev| {
            switch_events.push(ev.clone())
        })
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Error);
    assert!(provider_switch.requests().is_empty());
    let err = find_error(&switch_events).expect("expected cross-provider rejection");
    assert_eq!(error_code(err), Some("model_rewrite_catalog_rejected"));
    assert_eq!(
        err.details
            .as_ref()
            .and_then(|d| d.get("active_provider"))
            .and_then(Value::as_str),
        Some("secondary-provider")
    );
}

#[tokio::test]
async fn verdict_ask_with_before_provider_request_append_succeeds_when_runtime_validator_disabled()
{
    struct AppendAndAskHook;

    #[async_trait]
    impl Hook for AppendAndAskHook {
        async fn before_provider_request(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            request: &mut ModelRequest,
        ) -> Result<Verdict, LoomError> {
            request.messages.push(Message::user("added by hook"));
            Ok(Verdict::Ask {
                reason: "confirm".into(),
            })
        }
    }

    let env = HostEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("ok"),
    )]]));
    let mut session = env.start(
        hardening_config(),
        "base-model",
        Some(provider.clone()),
        env.options().without_extensions(),
        RuntimeHooks::new()
            .without_model_rewrite_validator()
            .with_hook(Arc::new(AppendAndAskHook))
            .with_permission_broker(Arc::new(AllowBroker)),
    );
    let reason = session
        .run_turn("user prompt", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(provider.requests().len(), 1);
}

#[tokio::test]
async fn model_switch_rollback_restores_live_rewrite_state_on_subsequent_turn() {
    struct ToggleRejectRebuildHook(Arc<AtomicBool>);
    impl RebuildHook for ToggleRejectRebuildHook {
        fn before_commit(&self, _view: &RebuildView<'_>) -> Result<(), LoomError> {
            if self.0.load(Ordering::SeqCst) {
                return Err(LoomError::new(
                    ErrorKind::InvalidRequest,
                    "host rejected post-switch rebuild",
                ));
            }
            Ok(())
        }
    }

    let env = HostEnv::new();
    let reject_rebuild = Arc::new(AtomicBool::new(false));
    let rewrite_active = Arc::new(AtomicBool::new(false));
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant_text("turn 1 ok"))],
        vec![ModelEvent::Message(Message::assistant_text("must not run"))],
    ]));
    let rewrite_flag = Arc::clone(&rewrite_active);
    let session = env.start(
        hardening_config(),
        "base-model",
        Some(provider.clone()),
        env.options().without_extensions(),
        RuntimeHooks::new()
            .with_rebuild_hook(Arc::new(ToggleRejectRebuildHook(Arc::clone(
                &reject_rebuild,
            ))))
            .with_extra_middleware(Arc::new(MutatingMiddleware {
                name: "rewrite-to-secondary-after-rollback",
                mutate: Arc::new(move |req| {
                    if rewrite_flag.load(Ordering::SeqCst) {
                        req.model = "second-b".to_string();
                    }
                }),
            })),
    );
    let mut backend = RuntimeSessionBackend::new(session);
    backend
        .model_switch_handle()
        .unwrap()
        .request_model_switch("second-a")
        .unwrap();
    reject_rebuild.store(true, Ordering::SeqCst);

    let r1 = backend
        .run_turn(
            AgentInput::text("turn 1"),
            CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
    assert_eq!(r1, AgentEndReason::Completed);
    assert_eq!(provider.requests().len(), 1);
    assert_eq!(provider.requests()[0].model, "second-a");

    // Post-turn rebuild failed and rolled back to primary-provider/base-model;
    // live rewrite state must reflect primary-provider so rewriting to second-b
    // fails cross-provider validation.
    rewrite_active.store(true, Ordering::SeqCst);
    let mut turn2_events = Vec::new();
    let r2 = backend
        .run_turn(
            AgentInput::text("turn 2"),
            CancellationToken::new(),
            &mut |ev| turn2_events.push(ev.clone()),
        )
        .await
        .unwrap();
    assert_eq!(r2, AgentEndReason::Error);
    assert_eq!(provider.requests().len(), 1);
    let err = find_error(&turn2_events).expect("expected cross-provider rejection");
    assert_eq!(error_code(err), Some("model_rewrite_catalog_rejected"));
    assert_eq!(
        err.details
            .as_ref()
            .and_then(|d| d.get("active_provider"))
            .and_then(Value::as_str),
        Some("primary-provider")
    );
}

#[tokio::test]
async fn params_only_rewrite_invokes_model_config_validator_and_provider_policy() {
    struct RejectHighTempValidator;
    impl ModelConfigValidator for RejectHighTempValidator {
        fn validate(
            &self,
            _config: &RuntimeConfig,
            _catalog: &ModelCatalog,
            resolved: &ResolvedModel,
        ) -> Result<(), LoomError> {
            if resolved.params.temperature == Some(0.95) {
                return Err(LoomError::new(
                    ErrorKind::Permission,
                    "temperature rejected by model config validator",
                ));
            }
            Ok(())
        }
    }

    let env = HostEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("must not run"),
    )]]));
    let mut session = env.start(
        hardening_config(),
        "base-model",
        Some(provider.clone()),
        env.options().without_extensions(),
        RuntimeHooks::new()
            .with_model_config_validator(Arc::new(RejectHighTempValidator))
            .with_extra_middleware(Arc::new(MutatingMiddleware {
                name: "bump-temp-only",
                mutate: Arc::new(|req| req.params.temperature = Some(0.95)),
            })),
    );
    let mut events = Vec::new();
    let reason = session
        .run_turn("hello", CancellationToken::new(), &mut |ev| {
            events.push(ev.clone())
        })
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Error);
    assert!(provider.requests().is_empty());
    let err = find_error(&events).expect("expected validator rejection");
    assert_eq!(err.kind, ErrorKind::Permission);
    assert!(err.message.contains("model config validator"));

    // ProviderPolicy runs when no provider override is supplied (real ProviderFactory).
    struct ScriptedWireAdapter(Arc<ScriptedProvider>);
    impl WireAdapter for ScriptedWireAdapter {
        fn api(&self) -> WireApi {
            WireApi::Custom("policy-wire".to_string())
        }
        fn default_models(&self) -> Vec<ModelInfo> {
            vec![
                ModelInfo::new(
                    "policy-model",
                    "policy-provider",
                    ModelCapabilities {
                        context_window: 32_000,
                        max_output_tokens: 4_000,
                        input_modalities: vec![Modality::Text],
                        output_modalities: vec![Modality::Text],
                        tool_call: true,
                        reasoning: false,
                        prompt_caching: false,
                        structured_output: StructuredOutputSupport::Tool,
                        pricing: None,
                        ..Default::default()
                    },
                )
                .with_api(self.api()),
            ]
        }
        fn build(&self, _spec: &ProviderSpec) -> Result<Arc<dyn ModelProvider>, LoomError> {
            Ok(self.0.clone())
        }
    }

    let policy_provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("must not run"),
    )]]));
    let mut factory = ProviderFactory::builtin();
    factory.register(Arc::new(ScriptedWireAdapter(Arc::clone(&policy_provider))));
    let policy_catalog = factory.builtin_catalog();
    let policy_config = RuntimeConfig {
        model: Some("policy-model".to_string()),
        provider: Some("policy-provider".to_string()),
        permission_mode: Some("bypass".to_string()),
        ..RuntimeConfig::default()
    };
    let policy_resolved = loom_runtime::resolve_model(
        &policy_config,
        &policy_catalog,
        &loom_runtime::EnvKeys::new("M", "P", "U"),
        "policy-model",
        &loom_runtime::no_env,
    )
    .unwrap();
    let mut policy_session = loom_runtime::RuntimeSession::new(
        env.paths(),
        policy_config,
        policy_resolved,
        None,
        env.options()
            .with_provider_factory(Arc::new(factory))
            .with_model_catalog(policy_catalog)
            .without_extensions(),
        RuntimeHooks::new()
            .with_provider_policy(Arc::new(|resolved: &ResolvedModel| {
                if resolved.params.temperature == Some(0.95) {
                    return Err(LoomError::new(
                        ErrorKind::Permission,
                        "temperature rejected by provider policy",
                    ));
                }
                Ok(())
            }))
            .with_extra_middleware(Arc::new(MutatingMiddleware {
                name: "bump-temp-for-policy",
                mutate: Arc::new(|req| req.params.temperature = Some(0.95)),
            })),
    )
    .unwrap();
    let mut policy_events = Vec::new();
    let reason = policy_session
        .run_turn("hello", CancellationToken::new(), &mut |ev| {
            policy_events.push(ev.clone())
        })
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Error);
    assert!(policy_provider.requests().is_empty());
    let err = find_error(&policy_events).expect("expected provider policy rejection");
    assert_eq!(err.kind, ErrorKind::Permission);
    assert!(err.message.contains("provider policy"));
}
