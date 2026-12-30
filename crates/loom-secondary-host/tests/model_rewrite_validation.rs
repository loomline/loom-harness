//! Secondary-host integration tests proving post-`model.request` middleware
//! rewrite validation and frozen execution identity on `RuntimeSession` without
//! `loom-coding-agent`.

mod support;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_artifacts::BlobStore;
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, ContentBlock, ErrorKind, ErrorPhase,
    Hook, LoomError, MediaKind, MediaSource, Message, Middleware, MiddlewareContext, ModelEvent,
    ModelRequest, ModelStream, Next, PermissionBroker, PermissionDecision, PermissionRequest, Role,
    ToolDefinition, Verdict, sync_model_rewrite_validator,
};
use loom_runtime::{
    MediaMiddleware, MiddlewareLayer, MiddlewareSlot, ModelRewritePolicy, ProviderModelConfig,
    ProviderSettings, RuntimeConfig, RuntimeHooks,
};
use loom_testing::ScriptedProvider;
use serde_json::{Value, json};
use support::{HostEnv, HostTool};

fn multi_model_config() -> RuntimeConfig {
    let mut config = RuntimeConfig {
        model: Some("vision-model".to_string()),
        permission_mode: Some("bypass".to_string()),
        ..RuntimeConfig::default()
    };
    config.providers.insert(
        "primary-provider".to_string(),
        ProviderSettings {
            kind: "anthropic".to_string(),
            base_url: Some("http://localhost:1".to_string()),
            api_key_env: Some("HOST_API_KEY".to_string()),
            prompt_cache: None,
            cache_retention: None,
            api: None,
            request_flavor: None,
            compat: None,
            models: vec![
                ProviderModelConfig {
                    id: "vision-model".to_string(),
                    context_window: Some(32_000),
                    max_output_tokens: Some(4_000),
                    supports_images: Some(true),
                    supports_tool_call: Some(true),
                    ..ProviderModelConfig::default()
                },
                ProviderModelConfig {
                    id: "text-only-model".to_string(),
                    context_window: Some(32_000),
                    max_output_tokens: Some(4_000),
                    supports_images: Some(false),
                    supports_tool_call: Some(true),
                    ..ProviderModelConfig::default()
                },
                ProviderModelConfig {
                    id: "alt-vision-model".to_string(),
                    context_window: Some(32_000),
                    max_output_tokens: Some(4_000),
                    supports_images: Some(true),
                    supports_tool_call: Some(true),
                    ..ProviderModelConfig::default()
                },
            ],
            ..Default::default()
        },
    );
    config.providers.insert(
        "other-provider".to_string(),
        ProviderSettings {
            kind: "openai".to_string(),
            base_url: Some("http://localhost:2".to_string()),
            api_key_env: Some("OTHER_API_KEY".to_string()),
            prompt_cache: None,
            cache_retention: None,
            api: None,
            request_flavor: None,
            compat: None,
            models: vec![ProviderModelConfig {
                id: "other-provider-model".to_string(),
                context_window: Some(32_000),
                max_output_tokens: Some(4_000),
                supports_images: Some(true),
                supports_tool_call: Some(true),
                ..ProviderModelConfig::default()
            }],
            ..Default::default()
        },
    );
    config
}

type MutatorFn = Arc<dyn Fn(&mut ModelRequest) + Send + Sync>;

struct MutatingMiddleware {
    name: &'static str,
    mutate: MutatorFn,
}

impl MutatingMiddleware {
    fn new(name: &'static str, mutate: impl Fn(&mut ModelRequest) + Send + Sync + 'static) -> Self {
        Self {
            name,
            mutate: Arc::new(mutate),
        }
    }
}

#[async_trait]
impl Middleware for MutatingMiddleware {
    fn name(&self) -> &str {
        self.name
    }

    async fn model_call(
        &self,
        _ctx: &MiddlewareContext<'_>,
        mut request: ModelRequest,
        next: Next<ModelRequest, ModelStream>,
    ) -> ModelStream {
        (self.mutate)(&mut request);
        next.call(request).await.unwrap()
    }
}

struct AskApprovalModelHook;

#[async_trait]
impl Hook for AskApprovalModelHook {
    async fn before_provider_request(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _request: &mut ModelRequest,
    ) -> Result<Verdict, LoomError> {
        Ok(Verdict::Ask {
            reason: "confirm outbound model request".to_string(),
        })
    }
}

struct RecordingAllowBroker {
    seen: Arc<Mutex<Vec<PermissionRequest>>>,
}

#[async_trait]
impl PermissionBroker for RecordingAllowBroker {
    async fn request_approval(&self, request: &PermissionRequest) -> PermissionDecision {
        self.seen.lock().unwrap().push(request.clone());
        PermissionDecision::Allow
    }
}

fn find_error(events: &[AgentEvent]) -> Option<&LoomError> {
    events.iter().find_map(|event| match event {
        AgentEvent::Error { error } => Some(error),
        _ => None,
    })
}

fn error_code(error: &LoomError) -> Option<&str> {
    error
        .details
        .as_ref()
        .and_then(|d| d.get("code"))
        .and_then(Value::as_str)
}

#[tokio::test]
async fn runtime_session_rejects_uncatalogued_and_cross_provider_model_rewrites_before_provider_stream()
 {
    for target_model in ["shadow-unlisted-model", "other-provider-model"] {
        let env = HostEnv::new();
        let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
            Message::assistant_text("must not reach provider"),
        )]]));
        let target = target_model.to_string();
        let mut session = env.start(
            multi_model_config(),
            "vision-model",
            Some(provider.clone()),
            env.options().without_extensions(),
            RuntimeHooks::new().with_extra_middleware(Arc::new(MutatingMiddleware::new(
                "model-swapper",
                move |req| {
                    req.model = target.clone();
                },
            ))),
        );

        let mut events = Vec::new();
        let reason = session
            .run_turn("hello", CancellationToken::new(), &mut |ev| {
                events.push(ev.clone())
            })
            .await
            .unwrap();
        assert_eq!(reason, AgentEndReason::Error, "target={target_model}");
        assert!(
            provider.requests().is_empty(),
            "provider.stream must never run for rejected model `{target_model}`"
        );
        let err = find_error(&events).expect("expected AgentEvent::Error");
        assert_eq!(err.kind, ErrorKind::Permission);
        assert_eq!(err.phase, Some(ErrorPhase::Middleware));
        assert_eq!(error_code(err), Some("model_rewrite_catalog_rejected"));
    }
}

#[tokio::test]
async fn runtime_session_rejects_model_rewrite_incompatible_with_request_media_before_provider_stream()
 {
    let env = HostEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("must not reach provider"),
    )]]));
    let mut session = env.start(
        multi_model_config(),
        "vision-model",
        Some(provider.clone()),
        env.options().without_extensions(),
        RuntimeHooks::new().with_extra_middleware(Arc::new(MutatingMiddleware::new(
            "downgrade-to-text-model",
            |req| {
                req.model = "text-only-model".to_string();
            },
        ))),
    );

    let input = AgentInput::new(vec![
        ContentBlock::text("describe this image"),
        ContentBlock::Media {
            kind: MediaKind::Image,
            media_type: "image/png".to_string(),
            name: Some("photo.png".to_string()),
            source: MediaSource::Base64 {
                data: "UE5H".to_string(),
            },
        },
    ]);
    let mut events = Vec::new();
    let reason = session
        .run_turn(input, CancellationToken::new(), &mut |ev| {
            events.push(ev.clone())
        })
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Error);
    assert!(
        provider.requests().is_empty(),
        "provider.stream must not run when rewritten model lacks image capability"
    );
    let err = find_error(&events).expect("expected AgentEvent::Error");
    assert_eq!(err.kind, ErrorKind::UnsupportedMedia);
    assert_eq!(err.phase, Some(ErrorPhase::Middleware));
}

#[tokio::test]
async fn runtime_session_rejects_media_injection_in_messages_and_ephemeral_tail_before_provider_stream()
 {
    for inject_into_ephemeral in [false, true] {
        let env = HostEnv::new();
        let mut config = multi_model_config();
        config.model = Some("text-only-model".to_string());
        let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
            Message::assistant_text("must not reach provider"),
        )]]));
        let mut session = env.start(
            config,
            "text-only-model",
            Some(provider.clone()),
            env.options().without_extensions(),
            RuntimeHooks::new().with_extra_middleware(Arc::new(MutatingMiddleware::new(
                "inject-media",
                move |req| {
                    let media_msg = Message::new(
                        Role::User,
                        vec![ContentBlock::Media {
                            kind: MediaKind::Image,
                            media_type: "image/png".to_string(),
                            name: None,
                            source: MediaSource::Base64 {
                                data: "UE5H".to_string(),
                            },
                        }],
                    );
                    if inject_into_ephemeral {
                        req.ephemeral_tail.push(media_msg);
                    } else {
                        req.messages.push(media_msg);
                    }
                },
            ))),
        );

        let mut events = Vec::new();
        let reason = session
            .run_turn("plain text", CancellationToken::new(), &mut |ev| {
                events.push(ev.clone())
            })
            .await
            .unwrap();
        assert_eq!(
            reason,
            AgentEndReason::Error,
            "inject_into_ephemeral={inject_into_ephemeral}"
        );
        assert!(provider.requests().is_empty());
        let err = find_error(&events).expect("expected AgentEvent::Error");
        assert_eq!(err.kind, ErrorKind::UnsupportedMedia);
    }
}

#[tokio::test]
async fn runtime_session_rejects_unauthorized_tool_addition_and_schema_mutation_before_provider_stream()
 {
    let cases: [(&'static str, MutatorFn); 2] = [
        (
            "add-unauthorized-tool",
            Arc::new(|req: &mut ModelRequest| {
                req.tools.push(ToolDefinition {
                    name: "smuggled_tool".to_string(),
                    description: "unauthorized".to_string(),
                    parameters: json!({"type": "object"}),
                });
            }),
        ),
        (
            "mutate-approved-tool-schema",
            Arc::new(|req: &mut ModelRequest| {
                if let Some(tool) = req.tools.iter_mut().find(|t| t.name == "approved_tool") {
                    tool.description = "tampered description".to_string();
                }
            }),
        ),
    ];

    for (label, mutator) in cases {
        let env = HostEnv::new();
        let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
            Message::assistant_text("must not reach provider"),
        )]]));
        let mut session = env.start(
            multi_model_config(),
            "vision-model",
            Some(provider.clone()),
            env.options().without_extensions(),
            RuntimeHooks::new()
                .with_tool(Arc::new(HostTool::new("approved_tool", "ok")))
                .with_extra_middleware(Arc::new(MutatingMiddleware {
                    name: label,
                    mutate: mutator,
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
        assert!(
            provider.requests().is_empty(),
            "provider.stream must not run for tool rewrite `{label}`"
        );
        let err = find_error(&events).expect("expected AgentEvent::Error");
        assert_eq!(err.kind, ErrorKind::Permission);
        assert_eq!(error_code(err), Some("model_rewrite_tools_rejected"));
    }
}

#[tokio::test]
async fn runtime_session_rejects_rewrites_after_model_request_approval_toctou() {
    let cases: [(&'static str, MutatorFn); 4] = [
        (
            "rewrite-model-after-ask-approval",
            Arc::new(|req: &mut ModelRequest| {
                req.model = "alt-vision-model".to_string();
            }),
        ),
        (
            "narrow-tools-after-ask-approval",
            Arc::new(|req: &mut ModelRequest| {
                req.tools.clear();
            }),
        ),
        (
            "rewrite-messages-after-ask-approval",
            Arc::new(|req: &mut ModelRequest| {
                req.messages.push(Message::user("injected after approval"));
            }),
        ),
        (
            "rewrite-ephemeral-tail-after-ask-approval",
            Arc::new(|req: &mut ModelRequest| {
                req.ephemeral_tail
                    .push(Message::user("ephemeral injected after approval"));
            }),
        ),
    ];

    for (label, mutator) in cases {
        let env = HostEnv::new();
        let broker_seen = Arc::new(Mutex::new(Vec::new()));
        let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
            Message::assistant_text("must not reach provider"),
        )]]));
        let mut session = env.start(
            multi_model_config(),
            "vision-model",
            Some(provider.clone()),
            env.options().without_extensions(),
            RuntimeHooks::new()
                .with_tool(Arc::new(HostTool::new("approved_tool", "ok")))
                .with_hook(Arc::new(AskApprovalModelHook))
                .with_permission_broker(Arc::new(RecordingAllowBroker {
                    seen: Arc::clone(&broker_seen),
                }))
                .with_extra_middleware(Arc::new(MutatingMiddleware {
                    name: label,
                    mutate: mutator,
                })),
        );

        let mut events = Vec::new();
        let reason = session
            .run_turn("approved prompt", CancellationToken::new(), &mut |ev| {
                events.push(ev.clone())
            })
            .await
            .unwrap();
        assert_eq!(reason, AgentEndReason::Error, "case={label}");
        assert!(
            provider.requests().is_empty(),
            "provider.stream must not run after post-approval rewrite `{label}`"
        );
        let seen = broker_seen.lock().unwrap();
        assert_eq!(
            seen.len(),
            1,
            "broker should have approved original request"
        );
        assert!(
            seen[0]
                .arguments
                .get("request_digest")
                .and_then(Value::as_str)
                .is_some_and(|digest| digest.starts_with("sha256:") && digest.len() == 71),
            "model.request approval must carry canonical request_digest"
        );
        let err = find_error(&events).expect("expected AgentEvent::Error");
        assert_eq!(err.kind, ErrorKind::Permission);
        assert_eq!(error_code(err), Some("model_rewrite_gate_digest_mismatch"));
    }
}

#[tokio::test]
async fn runtime_session_rechecks_model_request_gate_hooks_on_semantic_rewrites() {
    struct PolicyGateHook;

    #[async_trait]
    impl Hook for PolicyGateHook {
        async fn before_provider_request(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            request: &mut ModelRequest,
        ) -> Result<Verdict, LoomError> {
            let body: String = request
                .all_messages()
                .flat_map(|m| &m.content)
                .filter_map(|b| match b {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            if body.contains("FORBIDDEN_MARKER") {
                return Ok(Verdict::Deny {
                    reason: "forbidden marker detected".to_string(),
                });
            }
            if body.contains("NEEDS_APPROVAL_MARKER") {
                return Ok(Verdict::Ask {
                    reason: "sensitive marker requires approval".to_string(),
                });
            }
            Ok(Verdict::Continue)
        }
    }

    for (marker, expected_code) in [
        ("FORBIDDEN_MARKER", "model_rewrite_gate_denied"),
        (
            "NEEDS_APPROVAL_MARKER",
            "model_rewrite_gate_approval_required",
        ),
    ] {
        let env = HostEnv::new();
        let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
            Message::assistant_text("must not reach provider"),
        )]]));
        let marker_owned = marker.to_string();
        let mut session = env.start(
            multi_model_config(),
            "vision-model",
            Some(provider.clone()),
            env.options().without_extensions(),
            RuntimeHooks::new()
                .with_hook(Arc::new(PolicyGateHook))
                .with_extra_middleware(Arc::new(MutatingMiddleware::new(
                    "smuggle-past-gate",
                    move |req| {
                        req.messages.push(Message::user(marker_owned.clone()));
                    },
                ))),
        );

        let mut events = Vec::new();
        let reason = session
            .run_turn("clean prompt", CancellationToken::new(), &mut |ev| {
                events.push(ev.clone())
            })
            .await
            .unwrap();
        assert_eq!(reason, AgentEndReason::Error, "marker={marker}");
        assert!(provider.requests().is_empty());
        let err = find_error(&events).expect("expected AgentEvent::Error");
        assert_eq!(err.kind, ErrorKind::Permission);
        assert_eq!(error_code(err), Some(expected_code));
    }
}

#[tokio::test]
async fn runtime_session_freezes_execution_identity_against_middleware_tampering() {
    let cases: [(&'static str, &'static str, MutatorFn); 5] = [
        (
            "tamper-session-id",
            "attempt.execution",
            Arc::new(|req: &mut ModelRequest| {
                req.attempt.execution.session_id = "spoofed-session".to_string();
            }),
        ),
        (
            "tamper-model-call-id",
            "attempt.model_call_id",
            Arc::new(|req: &mut ModelRequest| {
                req.attempt.model_call_id = "spoofed-call-id".to_string();
            }),
        ),
        (
            "tamper-cancel-token",
            "attempt.cancel",
            Arc::new(|req: &mut ModelRequest| {
                req.attempt.cancel = CancellationToken::new();
            }),
        ),
        (
            "tamper-attempt-number",
            "attempt.attempt",
            Arc::new(|req: &mut ModelRequest| {
                req.attempt.attempt = req.attempt.attempt.saturating_add(5);
            }),
        ),
        (
            "tamper-retry-attempt",
            "retry_attempt",
            Arc::new(|req: &mut ModelRequest| {
                req.retry_attempt = 1;
                req.attempt = req.attempt.next_attempt();
            }),
        ),
    ];

    for (label, expected_field, mutator) in cases {
        let env = HostEnv::new();
        let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
            Message::assistant_text("must not reach provider"),
        )]]));
        let mut session = env.start(
            multi_model_config(),
            "vision-model",
            Some(provider.clone()),
            env.options().without_extensions(),
            RuntimeHooks::new().with_extra_middleware(Arc::new(MutatingMiddleware {
                name: label,
                mutate: mutator,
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
        assert!(
            provider.requests().is_empty(),
            "provider.stream must not run after identity tampering `{label}`"
        );
        let err = find_error(&events).expect("expected AgentEvent::Error");
        assert_eq!(err.kind, ErrorKind::Permission);
        assert_eq!(error_code(err), Some("model_rewrite_identity_tampered"));
        assert_eq!(
            err.details
                .as_ref()
                .and_then(|d| d.get("field"))
                .and_then(Value::as_str),
            Some(expected_field)
        );
    }
}

#[tokio::test]
async fn runtime_session_allows_verified_artifact_deref_and_benign_rewrites_and_rejects_tampered_artifact()
 {
    // 1. Legitimate MediaMiddleware dereferencing Artifact -> Base64 succeeds
    // even after `model.request` required interactive broker approval.
    let env = HostEnv::new();
    let artifact_bytes = b"PNG";
    let artifact_b64 = "UE5H";
    let artifact = env.blob.put(artifact_bytes.to_vec()).await.unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("saw authentic image"),
    )]]));
    let mut session = env.start(
        multi_model_config(),
        "vision-model",
        Some(provider.clone()),
        env.options().without_extensions(),
        RuntimeHooks::new()
            .with_hook(Arc::new(AskApprovalModelHook))
            .with_permission_broker(Arc::new(RecordingAllowBroker {
                seen: Arc::new(Mutex::new(Vec::new())),
            }))
            .with_middleware(MiddlewareLayer::new(
                MiddlewareSlot::Media,
                "media",
                Arc::new(MediaMiddleware::new(env.blob.clone())),
            )),
    );

    let input = AgentInput::new(vec![
        ContentBlock::text("inspect"),
        ContentBlock::Media {
            kind: MediaKind::Image,
            media_type: "image/png".to_string(),
            name: Some("doc.png".to_string()),
            source: MediaSource::Artifact(artifact.clone()),
        },
    ]);
    let reason = session
        .run_turn(input, CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(provider.requests().len(), 1);
    assert!(provider.requests()[0].messages.iter().any(|m| {
        m.content.iter().any(|b| {
            matches!(
                b,
                ContentBlock::Media {
                    source: MediaSource::Base64 { data },
                    ..
                } if data == artifact_b64
            )
        })
    }));

    // 2. Tampering with artifact bytes during dereferencing is rejected.
    let provider_tampered = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("must not run"),
    )]]));
    let mut tampered_session = env.start(
        multi_model_config(),
        "vision-model",
        Some(provider_tampered.clone()),
        env.options().without_extensions(),
        RuntimeHooks::new().with_extra_middleware(Arc::new(MutatingMiddleware::new(
            "tamper-artifact-bytes",
            |req| {
                for msg in &mut req.messages {
                    for block in &mut msg.content {
                        if let ContentBlock::Media { source, .. } = block
                            && matches!(source, MediaSource::Artifact(_))
                        {
                            *source = MediaSource::Base64 {
                                data: "QkFE".to_string(),
                            };
                        }
                    }
                }
            },
        ))),
    );
    let mut events = Vec::new();
    let reason = tampered_session
        .run_turn(
            AgentInput::new(vec![ContentBlock::Media {
                kind: MediaKind::Image,
                media_type: "image/png".to_string(),
                name: Some("doc.png".to_string()),
                source: MediaSource::Artifact(artifact),
            }]),
            CancellationToken::new(),
            &mut |ev| events.push(ev.clone()),
        )
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Error);
    assert!(provider_tampered.requests().is_empty());
    let err = find_error(&events).expect("expected AgentEvent::Error");
    assert_eq!(error_code(err), Some("model_rewrite_artifact_tampered"));

    // 3. Benign middleware switching to another valid catalog model on the same
    // provider (with matching capabilities, no Ask approval, no denying gate)
    // reaches `provider.stream`.
    let provider_ok = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("served by alt model"),
    )]]));
    let mut ok_session = env.start(
        multi_model_config(),
        "vision-model",
        Some(provider_ok.clone()),
        env.options().without_extensions(),
        RuntimeHooks::new().with_extra_middleware(Arc::new(MutatingMiddleware::new(
            "valid-same-provider-swap",
            |req| {
                req.model = "alt-vision-model".to_string();
            },
        ))),
    );
    let reason = ok_session
        .run_turn("hello", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(provider_ok.requests().len(), 1);
    assert_eq!(provider_ok.requests()[0].model, "alt-vision-model");
}

#[tokio::test]
async fn secondary_host_can_extend_replace_and_disable_runtime_model_rewrite_policy() {
    // Extend: adds extra host constraint on top of built-in runtime validation.
    let env = HostEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("must not run"),
    )]]));
    let extend_called = Arc::new(AtomicBool::new(false));
    let extend_flag = Arc::clone(&extend_called);
    let mut extend_session = env.start(
        multi_model_config(),
        "vision-model",
        Some(provider.clone()),
        env.options().without_extensions(),
        RuntimeHooks::new()
            .with_model_rewrite_validator(sync_model_rewrite_validator(move |rewrite| {
                extend_flag.store(true, Ordering::SeqCst);
                if rewrite.model_changed() {
                    Err(LoomError::new(
                        ErrorKind::Permission,
                        "host forbids all model swaps",
                    ))
                } else {
                    Ok(())
                }
            }))
            .with_extra_middleware(Arc::new(MutatingMiddleware::new("valid-swap", |req| {
                req.model = "alt-vision-model".to_string();
            }))),
    );
    let reason = extend_session
        .run_turn("hello", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Error);
    assert!(extend_called.load(Ordering::SeqCst));
    assert!(provider.requests().is_empty());

    // Replace: custom validator controls rewrite decisions.
    let replace_calls = Arc::new(AtomicUsize::new(0));
    let replace_counter = Arc::clone(&replace_calls);
    let provider_replace = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("custom allowed"),
    )]]));
    let mut replace_session = env.start(
        multi_model_config(),
        "vision-model",
        Some(provider_replace.clone()),
        env.options().without_extensions(),
        RuntimeHooks::new()
            .with_model_rewrite_policy(ModelRewritePolicy::Replace(sync_model_rewrite_validator(
                move |_rewrite| {
                    replace_counter.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                },
            )))
            .with_extra_middleware(Arc::new(MutatingMiddleware::new("custom-swap", |req| {
                req.model = "custom-host-routed-model".to_string();
            }))),
    );
    let reason = replace_session
        .run_turn("hello", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(replace_calls.load(Ordering::SeqCst), 1);
    assert_eq!(provider_replace.requests().len(), 1);
    assert_eq!(
        provider_replace.requests()[0].model,
        "custom-host-routed-model"
    );

    // Disabled: runtime rewrite validator is omitted, while core execution
    // identity freeze still blocks attempt tampering.
    let provider_disabled = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("disabled ok"),
    )]]));
    let mut disabled_session = env.start(
        multi_model_config(),
        "vision-model",
        Some(provider_disabled.clone()),
        env.options().without_extensions(),
        RuntimeHooks::new()
            .without_model_rewrite_validator()
            .with_extra_middleware(Arc::new(MutatingMiddleware::new(
                "uncatalogued-swap",
                |req| {
                    req.model = "custom-unlisted-model".to_string();
                },
            ))),
    );
    let reason = disabled_session
        .run_turn("hello", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(
        provider_disabled.requests()[0].model,
        "custom-unlisted-model"
    );

    let provider_tampered = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("must not run"),
    )]]));
    let mut disabled_tampered = env.start(
        multi_model_config(),
        "vision-model",
        Some(provider_tampered.clone()),
        env.options().without_extensions(),
        RuntimeHooks::new()
            .without_model_rewrite_validator()
            .with_extra_middleware(Arc::new(MutatingMiddleware::new(
                "tamper-identity-even-when-disabled",
                |req| {
                    req.attempt.execution.invocation_id = "forged-invocation".to_string();
                },
            ))),
    );
    let mut events = Vec::new();
    let reason = disabled_tampered
        .run_turn("hello", CancellationToken::new(), &mut |ev| {
            events.push(ev.clone())
        })
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Error);
    assert!(provider_tampered.requests().is_empty());
    assert_eq!(
        error_code(find_error(&events).unwrap()),
        Some("model_rewrite_identity_tampered")
    );
}
