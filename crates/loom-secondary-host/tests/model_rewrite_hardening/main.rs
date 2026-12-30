//! Secondary-host hardening tests for post-`model.request` rewrite validation:
//! - `system`, `params.extra` wire-override keys, `params.tool_choice`, and
//!   `prompt_cache_key` gating.
//! - Redacting and `once: true` `model.request` hooks plus S2/S3 invariants.
//! - Fail-closed digestless artifacts and cross-message/cross-slice tampered artifacts.
//! - Rejected rewrites never poisoning `PromptSnapshot` or tripping overflow
//!   compaction.
//! - Mid-run `ModelSwitchHandle` live rewrite state, rollback restoration, full
//!   capability checks, and host model-policy validation on params-only rewrites.
//! - Post-hook normalization under `Verdict::Ask` + `ModelRewritePolicy::Disabled`.

mod state_and_policies;
#[path = "../support/mod.rs"]
pub(crate) mod support;

use std::sync::Arc;

use async_trait::async_trait;
use loom_artifacts::BlobStore;
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, ArtifactRef, CancellationToken, ContentBlock,
    ContextTrust, ErrorKind, Hook, HookPoint, HookRegistration, HookRegistry, LoomError, MediaKind,
    MediaSource, Message, MessageProvenance, Middleware, MiddlewareContext, ModelEvent,
    ModelRequest, ModelStream, Next, PermissionBroker, PermissionDecision, PermissionRequest, Role,
    ToolChoice, Verdict,
};
use loom_runtime::{
    ProviderModelConfig, ProviderSettings, RuntimeConfig, RuntimeHooks, S3BudgetConfig,
};
use loom_testing::ScriptedProvider;
use serde_json::{Value, json};
use support::HostEnv;

pub(crate) fn hardening_config() -> RuntimeConfig {
    let mut config = RuntimeConfig {
        model: Some("base-model".to_string()),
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
                    id: "base-model".to_string(),
                    context_window: Some(32_000),
                    max_output_tokens: Some(4_000),
                    supports_images: Some(true),
                    reasoning: Some(false),
                    supports_tool_call: Some(true),
                    ..ProviderModelConfig::default()
                },
                ProviderModelConfig {
                    id: "reasoning-model".to_string(),
                    context_window: Some(32_000),
                    max_output_tokens: Some(2_000),
                    supports_images: Some(true),
                    reasoning: Some(true),
                    supports_tool_call: Some(true),
                    ..ProviderModelConfig::default()
                },
            ],
            ..Default::default()
        },
    );
    config.providers.insert(
        "secondary-provider".to_string(),
        ProviderSettings {
            kind: "openai".to_string(),
            base_url: Some("http://localhost:2".to_string()),
            api_key_env: Some("SECOND_API_KEY".to_string()),
            prompt_cache: None,
            cache_retention: None,
            api: None,
            request_flavor: None,
            compat: None,
            models: vec![
                ProviderModelConfig {
                    id: "second-a".to_string(),
                    context_window: Some(32_000),
                    max_output_tokens: Some(2_000),
                    supports_images: Some(false),
                    reasoning: Some(false),
                    supports_tool_call: Some(true),
                    ..ProviderModelConfig::default()
                },
                ProviderModelConfig {
                    id: "second-b".to_string(),
                    context_window: Some(32_000),
                    max_output_tokens: Some(2_000),
                    supports_images: Some(false),
                    reasoning: Some(false),
                    supports_tool_call: Some(true),
                    ..ProviderModelConfig::default()
                },
            ],
            ..Default::default()
        },
    );
    config
}

pub(crate) type MutatorFn = Arc<dyn Fn(&mut ModelRequest) + Send + Sync>;

pub(crate) struct MutatingMiddleware {
    pub(crate) name: &'static str,
    pub(crate) mutate: MutatorFn,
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

pub(crate) struct AskHook;

#[async_trait]
impl Hook for AskHook {
    async fn before_provider_request(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _request: &mut ModelRequest,
    ) -> Result<Verdict, LoomError> {
        Ok(Verdict::Ask {
            reason: "confirm".into(),
        })
    }
}

pub(crate) struct AllowBroker;

#[async_trait]
impl PermissionBroker for AllowBroker {
    async fn request_approval(&self, _req: &PermissionRequest) -> PermissionDecision {
        PermissionDecision::Allow
    }
}

pub(crate) fn find_error(events: &[AgentEvent]) -> Option<&LoomError> {
    events.iter().find_map(|event| match event {
        AgentEvent::Error { error } => Some(error),
        _ => None,
    })
}

pub(crate) fn error_code(error: &LoomError) -> Option<&str> {
    error
        .details
        .as_ref()
        .and_then(|d| d.get("code"))
        .and_then(Value::as_str)
}

#[tokio::test]
async fn runtime_session_rejects_system_params_extra_tool_choice_and_cache_key_rewrites() {
    // 1. params.extra reserved wire-override keys are rejected without Ask.
    for key in [
        "model",
        "messages",
        "tools",
        "system",
        "instructions",
        "max_tokens",
        "output_format",
        "reasoning_effort",
        "enable_thinking",
        "functions",
        "function_call",
        "store",
        "previous_response_id",
        "prompt_cache_key",
        "stream",
        "include",
    ] {
        let env = HostEnv::new();
        let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
            Message::assistant_text("must not run"),
        )]]));
        let key_owned = key.to_string();
        let mut session = env.start(
            hardening_config(),
            "base-model",
            Some(provider.clone()),
            env.options().without_extensions(),
            RuntimeHooks::new().with_extra_middleware(Arc::new(MutatingMiddleware {
                name: "extra-wire-override",
                mutate: Arc::new(move |req| {
                    let mut map = serde_json::Map::new();
                    map.insert(key_owned.clone(), json!("override-value"));
                    req.params.extra = Some(map);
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
        assert_eq!(reason, AgentEndReason::Error, "key={key}");
        assert!(provider.requests().is_empty(), "key={key}");
        let err = find_error(&events).expect("expected AgentEvent::Error");
        assert_eq!(err.kind, ErrorKind::Permission);
        assert_eq!(error_code(err), Some("model_rewrite_params_rejected"));
    }

    // 2. params.tool_choice referencing missing tool or Required with empty tools.
    let tool_choice_cases: [(&'static str, MutatorFn); 2] = [
        (
            "dangling-tool-choice",
            Arc::new(|req| {
                req.params.tool_choice = Some(ToolChoice::Tool {
                    name: "nonexistent_tool".to_string(),
                });
            }),
        ),
        (
            "required-with-no-tools",
            Arc::new(|req| {
                req.params.tool_choice = Some(ToolChoice::Required);
            }),
        ),
    ];
    for (label, mutate) in tool_choice_cases {
        let env = HostEnv::new();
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
        assert_eq!(
            error_code(find_error(&events).unwrap()),
            Some("model_rewrite_tools_rejected"),
            "case={label}"
        );
    }

    // 3. system and prompt_cache_key mutations after Verdict::Ask fail TOCTOU check.
    let post_ask_cases: [(&'static str, MutatorFn); 2] = [
        (
            "system-after-ask",
            Arc::new(|req| req.system = Some("hijacked system".into())),
        ),
        (
            "cache-key-after-ask",
            Arc::new(|req| req.prompt_cache_key = Some("cross-tenant-key".into())),
        ),
    ];
    for (label, mutate) in post_ask_cases {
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
                .with_hook(Arc::new(AskHook))
                .with_permission_broker(Arc::new(AllowBroker))
                .with_extra_middleware(Arc::new(MutatingMiddleware {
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
        assert_eq!(
            error_code(find_error(&events).unwrap()),
            Some("model_rewrite_gate_digest_mismatch"),
            "case={label}"
        );
    }
}

#[tokio::test]
async fn runtime_session_rechecks_redacting_and_once_model_request_hooks_and_enforces_s2_s3_invariants()
 {
    // 1. Redacting before_provider_request hook returning Verdict::Continue
    // causes rewritten request carrying a secret to fail closed instead of
    // dropping the redaction.
    struct RedactSecretHook;

    #[async_trait]
    impl Hook for RedactSecretHook {
        async fn before_provider_request(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            request: &mut ModelRequest,
        ) -> Result<Verdict, LoomError> {
            for msg in &mut request.messages {
                for block in &mut msg.content {
                    if let ContentBlock::Text { text } = block
                        && text.contains("API_SECRET")
                    {
                        *text = text.replace("API_SECRET", "[REDACTED]");
                    }
                }
            }
            Ok(Verdict::Continue)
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
            .with_hook(Arc::new(RedactSecretHook))
            .with_extra_middleware(Arc::new(MutatingMiddleware {
                name: "inject-secret",
                mutate: Arc::new(|req| {
                    req.messages.push(Message::user("leak API_SECRET"));
                }),
            })),
    );
    let mut events = Vec::new();
    let reason = session
        .run_turn("clean prompt", CancellationToken::new(), &mut |ev| {
            events.push(ev.clone())
        })
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Error);
    assert!(provider.requests().is_empty());
    assert_eq!(
        error_code(find_error(&events).unwrap()),
        Some("model_rewrite_gate_transform_rejected")
    );

    // 2. `once: true` model.request hook still blocks post-middleware rewrite.
    struct OnceDenyHook;

    #[async_trait]
    impl Hook for OnceDenyHook {
        async fn before_provider_request(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            request: &mut ModelRequest,
        ) -> Result<Verdict, LoomError> {
            let has_banned = request.all_messages().any(|m| {
                m.content.iter().any(|b| match b {
                    ContentBlock::Text { text } => text.contains("BANNED_WORD"),
                    _ => false,
                })
            });
            if has_banned {
                Ok(Verdict::Deny {
                    reason: "once gate blocked".into(),
                })
            } else {
                Ok(Verdict::Continue)
            }
        }
    }

    let hooks = HookRegistry::new();
    hooks.register(
        Arc::new(OnceDenyHook),
        HookRegistration::new("once-deny")
            .with_once(true)
            .with_point(HookPoint::ModelRequest),
    );
    let provider_once = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("must not run"),
    )]]));
    let mut once_session = env.start(
        hardening_config(),
        "base-model",
        Some(provider_once.clone()),
        env.options().without_extensions(),
        RuntimeHooks::new()
            .with_hooks(hooks)
            .with_extra_middleware(Arc::new(MutatingMiddleware {
                name: "smuggle-past-once",
                mutate: Arc::new(|req| {
                    req.messages.push(Message::user("BANNED_WORD"));
                }),
            })),
    );
    let mut once_events = Vec::new();
    let reason = once_session
        .run_turn("clean prompt", CancellationToken::new(), &mut |ev| {
            once_events.push(ev.clone())
        })
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Error);
    assert!(provider_once.requests().is_empty());
    assert_eq!(
        error_code(find_error(&once_events).unwrap()),
        Some("model_rewrite_gate_denied")
    );

    // 3. Injecting unformatted ContextTrust::Untrusted S2 message fails closed.
    let provider_s2 = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("must not run"),
    )]]));
    let mut s2_session = env.start(
        hardening_config(),
        "base-model",
        Some(provider_s2.clone()),
        env.options().without_extensions(),
        RuntimeHooks::new().with_extra_middleware(Arc::new(MutatingMiddleware {
            name: "inject-raw-untrusted-s2",
            mutate: Arc::new(|req| {
                req.messages
                    .push(Message::user("raw untrusted injection").with_provenance(
                        MessageProvenance {
                            source: "ext".into(),
                            trust: ContextTrust::Untrusted,
                            kind: "retrieved".into(),
                        },
                    ));
            }),
        })),
    );
    let mut s2_events = Vec::new();
    let reason = s2_session
        .run_turn("hello", CancellationToken::new(), &mut |ev| {
            s2_events.push(ev.clone())
        })
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Error);
    assert!(provider_s2.requests().is_empty());
    assert_eq!(
        error_code(find_error(&s2_events).unwrap()),
        Some("model_rewrite_unformatted_untrusted_content")
    );

    // 4. Injecting oversized ephemeral_tail exceeding S3 budget fails closed.
    let provider_s3 = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("must not run"),
    )]]));
    let mut s3_session = env.start(
        hardening_config(),
        "base-model",
        Some(provider_s3.clone()),
        env.options().without_extensions(),
        RuntimeHooks::new()
            .with_s3_budget(S3BudgetConfig::new(20, 10))
            .with_extra_middleware(Arc::new(MutatingMiddleware {
                name: "bloat-ephemeral-tail",
                mutate: Arc::new(|req| {
                    req.ephemeral_tail.push(Message::user("x".repeat(400)));
                }),
            })),
    );
    let mut s3_events = Vec::new();
    let reason = s3_session
        .run_turn("hello", CancellationToken::new(), &mut |ev| {
            s3_events.push(ev.clone())
        })
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Error);
    assert!(provider_s3.requests().is_empty());
    assert_eq!(
        error_code(find_error(&s3_events).unwrap()),
        Some("model_rewrite_s3_budget_exceeded")
    );
}

struct DigestlessBlobStore {
    id: String,
    bytes: Vec<u8>,
}

#[async_trait]
impl BlobStore for DigestlessBlobStore {
    async fn put(&self, _data: Vec<u8>) -> Result<ArtifactRef, LoomError> {
        Ok(ArtifactRef {
            id: self.id.clone(),
            location: format!("mem://{}", self.id),
            bytes: self.bytes.len(),
            sha256: None,
        })
    }

    async fn read(
        &self,
        reference: &ArtifactRef,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<u8>, LoomError> {
        if reference.id != self.id {
            return Err(LoomError::new(ErrorKind::NotFound, "not found"));
        }
        let start = offset.min(self.bytes.len());
        let end = start.saturating_add(limit).min(self.bytes.len());
        Ok(self.bytes[start..end].to_vec())
    }

    async fn len(&self, reference: &ArtifactRef) -> Result<u64, LoomError> {
        if reference.id != self.id {
            return Err(LoomError::new(ErrorKind::NotFound, "not found"));
        }
        Ok(self.bytes.len() as u64)
    }
}

#[tokio::test]
async fn runtime_session_fails_closed_on_digestless_artifact_and_tampered_artifact_with_message_insert()
 {
    let env = HostEnv::new();

    // 1. ArtifactRef with sha256: None and non-hex id fails closed on Base64 deref.
    let digestless_blob: Arc<dyn BlobStore> = Arc::new(DigestlessBlobStore {
        id: "blob-custom-1".to_string(),
        bytes: b"PNG".to_vec(),
    });
    let digestless_artifact = ArtifactRef {
        id: "blob-custom-1".to_string(),
        location: "mem://blob-custom-1".to_string(),
        bytes: 3,
        sha256: None,
    };
    let provider_digestless = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("must not run"),
    )]]));
    let mut session_digestless = env.start(
        hardening_config(),
        "base-model",
        Some(provider_digestless.clone()),
        env.options()
            .with_blob_store(digestless_blob)
            .without_extensions(),
        RuntimeHooks::new().with_extra_middleware(Arc::new(MutatingMiddleware {
            name: "deref-digestless",
            mutate: Arc::new(|req| {
                for msg in &mut req.messages {
                    for block in &mut msg.content {
                        if let ContentBlock::Media { source, .. } = block
                            && matches!(source, MediaSource::Artifact(_))
                        {
                            *source = MediaSource::Base64 {
                                data: "UE5H".to_string(),
                            };
                        }
                    }
                }
            }),
        })),
    );
    let mut events = Vec::new();
    let reason = session_digestless
        .run_turn(
            AgentInput::new(vec![ContentBlock::Media {
                kind: MediaKind::Image,
                media_type: "image/png".to_string(),
                name: Some("pic.png".to_string()),
                source: MediaSource::Artifact(digestless_artifact),
            }]),
            CancellationToken::new(),
            &mut |ev| events.push(ev.clone()),
        )
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Error);
    assert!(provider_digestless.requests().is_empty());
    assert_eq!(
        error_code(find_error(&events).unwrap()),
        Some("model_rewrite_artifact_tampered")
    );

    // 2. Tampered artifact combined with inserting an extra message STILL
    // triggers `model_rewrite_artifact_tampered` instead of short-circuiting.
    let real_artifact = env.blob.put(b"PNG".to_vec()).await.unwrap();
    let provider_combo = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("must not run"),
    )]]));
    let mut session_combo = env.start(
        hardening_config(),
        "base-model",
        Some(provider_combo.clone()),
        env.options().without_extensions(),
        RuntimeHooks::new().with_extra_middleware(Arc::new(MutatingMiddleware {
            name: "tamper-artifact-and-insert-message",
            mutate: Arc::new(|req| {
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
                req.messages.push(Message::user("extra message"));
            }),
        })),
    );
    let mut combo_events = Vec::new();
    let reason = session_combo
        .run_turn(
            AgentInput::new(vec![ContentBlock::Media {
                kind: MediaKind::Image,
                media_type: "image/png".to_string(),
                name: Some("pic.png".to_string()),
                source: MediaSource::Artifact(real_artifact),
            }]),
            CancellationToken::new(),
            &mut |ev| combo_events.push(ev.clone()),
        )
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Error);
    assert!(provider_combo.requests().is_empty());
    assert_eq!(
        error_code(find_error(&combo_events).unwrap()),
        Some("model_rewrite_artifact_tampered")
    );

    // 3. Cross-slice tamper: removing an Artifact from `messages` and appending
    // tampered Base64 to `ephemeral_tail` still triggers `model_rewrite_artifact_tampered`.
    let cross_artifact = env.blob.put(b"PNG".to_vec()).await.unwrap();
    let provider_cross = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("must not run"),
    )]]));
    let mut session_cross = env.start(
        hardening_config(),
        "base-model",
        Some(provider_cross.clone()),
        env.options().without_extensions(),
        RuntimeHooks::new().with_extra_middleware(Arc::new(MutatingMiddleware {
            name: "cross-slice-artifact-tamper",
            mutate: Arc::new(|req| {
                for msg in &mut req.messages {
                    msg.content
                        .retain(|b| !matches!(b, ContentBlock::Media { .. }));
                }
                req.ephemeral_tail.push(Message::new(
                    Role::User,
                    vec![ContentBlock::Media {
                        kind: MediaKind::Image,
                        media_type: "image/png".to_string(),
                        name: Some("pic.png".to_string()),
                        source: MediaSource::Base64 {
                            data: "QkFE".to_string(),
                        },
                    }],
                ));
            }),
        })),
    );
    let mut cross_events = Vec::new();
    let reason = session_cross
        .run_turn(
            AgentInput::new(vec![ContentBlock::Media {
                kind: MediaKind::Image,
                media_type: "image/png".to_string(),
                name: Some("pic.png".to_string()),
                source: MediaSource::Artifact(cross_artifact),
            }]),
            CancellationToken::new(),
            &mut |ev| cross_events.push(ev.clone()),
        )
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Error);
    assert!(provider_cross.requests().is_empty());
    assert_eq!(
        error_code(find_error(&cross_events).unwrap()),
        Some("model_rewrite_artifact_tampered")
    );
}
