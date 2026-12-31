//! Verifies `loom-embed` re-exports post-`model.request` middleware rewrite
//! validation contracts and enforces them through `EmbeddingBuilder`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use loom_core::{
    AgentEndReason, CancellationToken, ErrorKind, LoomError, Message, Middleware,
    MiddlewareContext, ModelEvent, ModelRequest, ModelStream, Next,
};
use loom_embed::{
    EmbeddingBuilder, LiveModelRewriteState, ModelCallRewrite, ModelCallRewriteValidator,
    ModelRewritePolicy, RuntimeConfig, RuntimeHooks, RuntimeModelRewriteContext,
    model_request_gate_digest, resolve_model_rewrite_validator, runtime_model_rewrite_validator,
    sync_model_rewrite_validator,
};
use loom_runtime::{ProviderModelConfig, ProviderSettings};
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};

struct SwapModelMiddleware(&'static str);

#[async_trait]
impl Middleware for SwapModelMiddleware {
    fn name(&self) -> &str {
        "embed-swapper"
    }

    async fn model_call(
        &self,
        _ctx: &MiddlewareContext<'_>,
        mut request: ModelRequest,
        next: Next<ModelRequest, ModelStream>,
    ) -> ModelStream {
        request.model = self.0.to_string();
        next.call(request).await.unwrap()
    }
}

fn embed_config() -> RuntimeConfig {
    let mut config = RuntimeConfig {
        model: Some("embed-model".to_string()),
        permission_mode: Some("bypass".to_string()),
        ..RuntimeConfig::default()
    };
    config.providers.insert(
        "embed-provider".to_string(),
        ProviderSettings {
            kind: "anthropic".to_string(),
            base_url: Some("http://localhost:1".to_string()),
            api_key_env: Some("EMBED_KEY".to_string()),
            prompt_cache: None,
            cache_retention: None,
            api: None,
            request_flavor: None,
            compat: None,
            models: vec![
                ProviderModelConfig {
                    id: "embed-model".to_string(),
                    context_window: Some(32_000),
                    max_output_tokens: Some(4_000),
                    ..ProviderModelConfig::default()
                },
                ProviderModelConfig {
                    id: "embed-alt".to_string(),
                    context_window: Some(32_000),
                    max_output_tokens: Some(4_000),
                    ..ProviderModelConfig::default()
                },
            ],
            ..Default::default()
        },
    );
    config
}

#[tokio::test]
async fn loom_embed_reexports_and_enforces_model_rewrite_validation() {
    // Verify exported symbols are directly usable from `loom_embed`.
    let _digest: String = model_request_gate_digest(&ModelRequest::default());
    let _fn_refs = (
        resolve_model_rewrite_validator
            as fn(
                &ModelRewritePolicy,
                RuntimeModelRewriteContext,
            ) -> Option<ModelCallRewriteValidator>,
        runtime_model_rewrite_validator
            as fn(RuntimeModelRewriteContext) -> ModelCallRewriteValidator,
    );
    let _type_check: Option<(LiveModelRewriteState, ModelCallRewrite)> = None;

    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("must not run"),
    )]]));
    let seen_custom = Arc::new(AtomicBool::new(false));
    let seen_flag = Arc::clone(&seen_custom);

    let custom_validator: ModelCallRewriteValidator =
        sync_model_rewrite_validator(move |rewrite: &ModelCallRewrite| {
            seen_flag.store(true, Ordering::SeqCst);
            if rewrite.model_changed() {
                Err(LoomError::new(
                    ErrorKind::Permission,
                    "embed host forbids model swap",
                ))
            } else {
                Ok(())
            }
        });

    let mut session = EmbeddingBuilder::in_memory()
        .with_config(embed_config())
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_provider(provider.clone())
        .with_hooks(
            RuntimeHooks::new()
                .with_model_rewrite_policy(ModelRewritePolicy::Extend(custom_validator))
                .with_extra_middleware(Arc::new(SwapModelMiddleware("embed-alt"))),
        )
        .build_session()
        .unwrap();

    let reason = session
        .run_turn(loom_embed::TurnRequest::new("hello").with_cancel(CancellationToken::new()))
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Error);
    assert!(seen_custom.load(Ordering::SeqCst));
    assert!(provider.requests().is_empty());
}
