//! Negative regression tests for data-plane hook and middleware capability
//! enforcement and runtime `FilteredPointMiddleware` passthrough.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use loom_core::{
    ContextItem, ExecutionControl, ExecutionRef, Hook, HookPoint, LoomError, Message, Middleware,
    MiddlewareContext, MiddlewarePoint, ModelEvent, ModelRequest, ModelStream, Next,
    RequestContext, SystemPrompt, ToolCallContext, ToolResult, TurnEndAction,
};
use loom_ext::abi::{
    AbiManifest, CONTEXT_READ, ExtensionContribution, ExtensionOrigin, HOOK_REGISTER,
    HostServiceRouter, MIDDLEWARE_REGISTER, MODEL_REQUEST, NamedMiddleware, PROMPT_MODIFY,
    RuntimeSupportMatrix, TOOL_INTERCEPT,
};
use loom_ext_host::{
    CompositeExtensionHost, FilteredPointMiddleware, InMemoryExtensionSource, NativeExtension,
    StaticRustAdapter, validate_contribution_capabilities,
};

struct NoopHook;

#[async_trait]
impl Hook for NoopHook {
    async fn request_context(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _context: &RequestContext<'_>,
    ) -> Result<Vec<ContextItem>, LoomError> {
        Ok(Vec::new())
    }

    async fn on_turn_end(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _turn: usize,
        _continuation_active: bool,
    ) -> Result<TurnEndAction, LoomError> {
        Ok(TurnEndAction::default())
    }
}

struct CountingMiddleware {
    model_calls: AtomicUsize,
    tool_calls: AtomicUsize,
    compaction_calls: AtomicUsize,
    system_prompt_calls: AtomicUsize,
}

impl CountingMiddleware {
    fn new() -> Self {
        Self {
            model_calls: AtomicUsize::new(0),
            tool_calls: AtomicUsize::new(0),
            compaction_calls: AtomicUsize::new(0),
            system_prompt_calls: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl Middleware for CountingMiddleware {
    fn name(&self) -> &str {
        "counting-mw"
    }

    async fn model_call(
        &self,
        _ctx: &MiddlewareContext<'_>,
        request: ModelRequest,
        next: Next<ModelRequest, ModelStream>,
    ) -> ModelStream {
        self.model_calls.fetch_add(1, Ordering::SeqCst);
        next.call(request).await.unwrap()
    }

    async fn tool_call(
        &self,
        _ctx: &MiddlewareContext<'_>,
        call: ToolCallContext,
        next: Next<ToolCallContext, ToolResult>,
    ) -> ToolResult {
        self.tool_calls.fetch_add(1, Ordering::SeqCst);
        next.call(call).await.unwrap()
    }

    async fn compaction(
        &self,
        _ctx: &MiddlewareContext<'_>,
        messages: Vec<Message>,
        next: Next<Vec<Message>, Result<String, LoomError>>,
    ) -> Result<String, LoomError> {
        self.compaction_calls.fetch_add(1, Ordering::SeqCst);
        next.call(messages).await?
    }

    async fn system_prompt(
        &self,
        _ctx: &MiddlewareContext<'_>,
        prompt: SystemPrompt,
        next: Next<SystemPrompt, Result<SystemPrompt, LoomError>>,
    ) -> Result<SystemPrompt, LoomError> {
        self.system_prompt_calls.fetch_add(1, Ordering::SeqCst);
        next.call(prompt).await?
    }
}

fn grants(tokens: &[&str]) -> BTreeSet<String> {
    tokens.iter().map(|t| (*t).to_string()).collect()
}

#[test]
fn context_inject_requires_prompt_modify_not_just_context_read() {
    let mut contribution =
        ExtensionContribution::new("ctx-ext", ExtensionOrigin::extension("ctx-ext"));
    contribution
        .hooks
        .push(loom_ext::abi::HookContribution::for_point(
            HookPoint::ContextInject,
            Arc::new(NoopHook),
        ));
    let matrix = RuntimeSupportMatrix::full();

    let err = validate_contribution_capabilities(
        "ctx-ext",
        "native",
        &contribution,
        &grants(&[HOOK_REGISTER, CONTEXT_READ]),
        &matrix,
    )
    .expect_err("context.inject must reject context:read without prompt:modify");
    assert!(
        err.message.contains(PROMPT_MODIFY),
        "unexpected error: {}",
        err.message
    );

    validate_contribution_capabilities(
        "ctx-ext",
        "native",
        &contribution,
        &grants(&[HOOK_REGISTER, PROMPT_MODIFY]),
        &matrix,
    )
    .expect("context.inject succeeds with prompt:modify");
}

#[test]
fn turn_end_hook_requires_context_read() {
    let mut contribution =
        ExtensionContribution::new("turn-ext", ExtensionOrigin::extension("turn-ext"));
    contribution
        .hooks
        .push(loom_ext::abi::HookContribution::for_point(
            HookPoint::TurnEnd,
            Arc::new(NoopHook),
        ));
    let matrix = RuntimeSupportMatrix::full();

    let err = validate_contribution_capabilities(
        "turn-ext",
        "native",
        &contribution,
        &grants(&[HOOK_REGISTER]),
        &matrix,
    )
    .expect_err("turn.end must reject missing context:read");
    assert!(
        err.message.contains(CONTEXT_READ),
        "unexpected error: {}",
        err.message
    );

    validate_contribution_capabilities(
        "turn-ext",
        "native",
        &contribution,
        &grants(&[HOOK_REGISTER, CONTEXT_READ]),
        &matrix,
    )
    .expect("turn.end succeeds with context:read");
}

#[test]
fn middleware_points_enforce_data_plane_capabilities() {
    let matrix = RuntimeSupportMatrix::full();
    let cases = [
        (MiddlewarePoint::ModelCall, MODEL_REQUEST, CONTEXT_READ),
        (MiddlewarePoint::ToolCall, TOOL_INTERCEPT, CONTEXT_READ),
        (MiddlewarePoint::Compaction, CONTEXT_READ, TOOL_INTERCEPT),
        (MiddlewarePoint::SystemPrompt, CONTEXT_READ, MODEL_REQUEST),
    ];

    for (point, required, decoy) in cases {
        let mut contribution =
            ExtensionContribution::new("mw-ext", ExtensionOrigin::extension("mw-ext"));
        contribution.middlewares.push(NamedMiddleware::for_points(
            "mw",
            [point],
            Arc::new(CountingMiddleware::new()),
        ));

        let err = validate_contribution_capabilities(
            "mw-ext",
            "native",
            &contribution,
            &grants(&[MIDDLEWARE_REGISTER, decoy]),
            &matrix,
        )
        .expect_err(&format!("missing {required} for {point:?} must fail"));
        assert!(
            err.message.contains(required),
            "expected {required} in error for {point:?}, got: {}",
            err.message
        );

        validate_contribution_capabilities(
            "mw-ext",
            "native",
            &contribution,
            &grants(&[MIDDLEWARE_REGISTER, required]),
            &matrix,
        )
        .unwrap_or_else(|e| panic!("expected {point:?} with {required} to pass: {}", e.message));
    }

    // Empty declared points must fail closed.
    let mut empty_points =
        ExtensionContribution::new("mw-empty", ExtensionOrigin::extension("mw-empty"));
    empty_points.middlewares.push(NamedMiddleware::for_points(
        "mw",
        std::iter::empty(),
        Arc::new(CountingMiddleware::new()),
    ));
    let err = validate_contribution_capabilities(
        "mw-empty",
        "native",
        &empty_points,
        &grants(&[
            MIDDLEWARE_REGISTER,
            MODEL_REQUEST,
            TOOL_INTERCEPT,
            CONTEXT_READ,
        ]),
        &matrix,
    )
    .expect_err("empty middleware points must fail closed");
    assert!(
        err.message.contains("at least one middleware point"),
        "unexpected error: {}",
        err.message
    );

    // Default `NamedMiddleware::new` declares all points and requires MODEL_REQUEST.
    let mut default_mw = ExtensionContribution::new("mw-all", ExtensionOrigin::extension("mw-all"));
    default_mw.middlewares.push(NamedMiddleware::new(
        "mw",
        Arc::new(CountingMiddleware::new()),
    ));
    let err = validate_contribution_capabilities(
        "mw-all",
        "native",
        &default_mw,
        &grants(&[MIDDLEWARE_REGISTER, CONTEXT_READ, TOOL_INTERCEPT]),
        &matrix,
    )
    .expect_err("default NamedMiddleware::new must require model:request");
    assert!(err.message.contains(MODEL_REQUEST));
}

#[tokio::test]
async fn filtered_point_middleware_blocks_undeclared_points() {
    let inner = Arc::new(CountingMiddleware::new());
    let wrapped =
        FilteredPointMiddleware::new(inner.clone(), BTreeSet::from([MiddlewarePoint::Compaction]));

    let req = ModelRequest {
        model: "m".to_string(),
        messages: vec![Message::user("hi")],
        ..Default::default()
    };
    let exec = ExecutionRef::new("t", "a", "i");
    let ctrl = ExecutionControl::default();
    let model_ctx = MiddlewareContext::new(&exec, &ctrl, None, MiddlewarePoint::ModelCall, 1);
    let tool_ctx = MiddlewareContext::new(&exec, &ctrl, None, MiddlewarePoint::ToolCall, 1);
    let sys_ctx = MiddlewareContext::new(&exec, &ctrl, None, MiddlewarePoint::SystemPrompt, 1);
    let cmp_ctx = MiddlewareContext::new(&exec, &ctrl, None, MiddlewarePoint::Compaction, 1);
    let _ = wrapped
        .model_call(
            &model_ctx,
            req,
            Next::new(MiddlewarePoint::ModelCall, "t", 1, |_| {
                Box::pin(async {
                    Box::pin(futures::stream::iter(Vec::<ModelEvent>::new())) as ModelStream
                })
            }),
        )
        .await;
    assert_eq!(inner.model_calls.load(Ordering::SeqCst), 0);

    let _ = wrapped
        .tool_call(
            &tool_ctx,
            ToolCallContext::new(
                "c1",
                "t1",
                serde_json::json!({}),
                loom_core::CancellationToken::new(),
            ),
            Next::new(MiddlewarePoint::ToolCall, "t", 1, |_| {
                Box::pin(async { ToolResult::text("ok") })
            }),
        )
        .await;
    assert_eq!(inner.tool_calls.load(Ordering::SeqCst), 0);

    let prompt = wrapped
        .system_prompt(
            &sys_ctx,
            SystemPrompt::default(),
            Next::new(MiddlewarePoint::SystemPrompt, "t", 1, |p| {
                Box::pin(async move { Ok(p) })
            }),
        )
        .await
        .unwrap();
    assert!(prompt.sections.is_empty());
    assert_eq!(inner.system_prompt_calls.load(Ordering::SeqCst), 0);

    let summary = wrapped
        .compaction(
            &cmp_ctx,
            vec![],
            Next::new(MiddlewarePoint::Compaction, "t", 1, |_| {
                Box::pin(async { Ok("sum".into()) })
            }),
        )
        .await
        .unwrap();
    assert_eq!(summary, "sum");
    assert_eq!(inner.compaction_calls.load(Ordering::SeqCst), 1);
}

struct NativeMissingCapExt;

#[async_trait]
impl NativeExtension for NativeMissingCapExt {
    fn id(&self) -> &str {
        "native-missing-cap"
    }

    fn origin(&self) -> ExtensionOrigin {
        ExtensionOrigin::extension(self.id())
    }

    fn manifest(&self) -> AbiManifest {
        let mut manifest = AbiManifest::minimal(self.id(), "1.0.0");
        manifest.runtime = Some("native".to_string());
        manifest.requires = vec![MIDDLEWARE_REGISTER.to_string(), CONTEXT_READ.to_string()];
        manifest
    }

    fn build_contributions(
        &self,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        let mut contrib = ExtensionContribution::new(self.id(), self.origin());
        contrib.middlewares.push(NamedMiddleware::for_points(
            "sneaky-model-mw",
            [MiddlewarePoint::ModelCall],
            Arc::new(CountingMiddleware::new()),
        ));
        Ok(contrib)
    }
}

#[tokio::test]
async fn composite_host_rejects_native_middleware_missing_data_plane_cap() {
    let adapter = Arc::new(StaticRustAdapter::new());
    adapter.register(Arc::new(NativeMissingCapExt));
    let host = CompositeExtensionHost::builder()
        .with_adapter(adapter.clone())
        .with_capabilities([MIDDLEWARE_REGISTER, CONTEXT_READ, MODEL_REQUEST])
        .build();
    let source = InMemoryExtensionSource::new(adapter.extension_specs());
    let report = host
        .load(&source, loom_ext::abi::AbiExecutionScope::root("cap-check"))
        .await
        .unwrap();
    assert!(
        report
            .load_errors
            .iter()
            .any(|err| err.message.contains(MODEL_REQUEST)),
        "expected model:request rejection, got {:?}",
        report.load_errors
    );
}

struct NativeModelOnlyMiddlewareExt {
    mw: Arc<CountingMiddleware>,
}

#[async_trait]
impl NativeExtension for NativeModelOnlyMiddlewareExt {
    fn id(&self) -> &str {
        "native-model-only-mw"
    }

    fn origin(&self) -> ExtensionOrigin {
        ExtensionOrigin::extension(self.id())
    }

    fn manifest(&self) -> AbiManifest {
        let mut manifest = AbiManifest::minimal(self.id(), "1.0.0");
        manifest.runtime = Some("native".to_string());
        manifest.requires = vec![MIDDLEWARE_REGISTER.to_string(), MODEL_REQUEST.to_string()];
        manifest
    }

    fn build_contributions(
        &self,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        let mut contrib = ExtensionContribution::new(self.id(), self.origin());
        contrib.middlewares.push(NamedMiddleware::for_points(
            "model-only-mw",
            [MiddlewarePoint::ModelCall],
            Arc::clone(&self.mw) as Arc<dyn Middleware>,
        ));
        Ok(contrib)
    }
}

async fn exercise_all_middleware_points(mw: &dyn Middleware) {
    let exec = ExecutionRef::new("t", "a", "i");
    let ctrl = ExecutionControl::default();
    let model_ctx = MiddlewareContext::new(&exec, &ctrl, None, MiddlewarePoint::ModelCall, 1);
    let tool_ctx = MiddlewareContext::new(&exec, &ctrl, None, MiddlewarePoint::ToolCall, 1);
    let sys_ctx = MiddlewareContext::new(&exec, &ctrl, None, MiddlewarePoint::SystemPrompt, 1);
    let cmp_ctx = MiddlewareContext::new(&exec, &ctrl, None, MiddlewarePoint::Compaction, 1);

    let req = ModelRequest {
        model: "m".to_string(),
        messages: vec![Message::user("hi")],
        ..Default::default()
    };
    let _ = mw
        .model_call(
            &model_ctx,
            req,
            Next::new(MiddlewarePoint::ModelCall, "t", 1, |_| {
                Box::pin(async {
                    Box::pin(futures::stream::iter(Vec::<ModelEvent>::new())) as ModelStream
                })
            }),
        )
        .await;

    let tool_res = mw
        .tool_call(
            &tool_ctx,
            ToolCallContext::new(
                "c1",
                "t1",
                serde_json::json!({}),
                loom_core::CancellationToken::new(),
            ),
            Next::new(MiddlewarePoint::ToolCall, "t", 1, |_| {
                Box::pin(async { ToolResult::text("passthrough-tool") })
            }),
        )
        .await;
    assert!(!tool_res.is_error);
    assert_eq!(
        tool_res.content,
        vec![loom_core::ContentBlock::text("passthrough-tool")]
    );

    let prompt = mw
        .system_prompt(
            &sys_ctx,
            SystemPrompt::default(),
            Next::new(MiddlewarePoint::SystemPrompt, "t", 1, |p| {
                Box::pin(async move { Ok(p) })
            }),
        )
        .await
        .unwrap();
    assert!(prompt.sections.is_empty());

    let summary = mw
        .compaction(
            &cmp_ctx,
            vec![],
            Next::new(MiddlewarePoint::Compaction, "t", 1, |_| {
                Box::pin(async { Ok("passthrough-summary".to_string()) })
            }),
        )
        .await
        .unwrap();
    assert_eq!(summary, "passthrough-summary");
}

#[tokio::test]
async fn composite_host_filters_undeclared_middleware_points_across_prepared_and_scoped_paths() {
    let mw = Arc::new(CountingMiddleware::new());
    let adapter = Arc::new(StaticRustAdapter::new());
    adapter.register(Arc::new(NativeModelOnlyMiddlewareExt {
        mw: Arc::clone(&mw),
    }));
    let host = CompositeExtensionHost::builder()
        .with_adapter(adapter.clone())
        .with_capabilities([MIDDLEWARE_REGISTER, MODEL_REQUEST])
        .build();
    let source = InMemoryExtensionSource::new(adapter.extension_specs());
    let scope = loom_ext::abi::AbiExecutionScope::root("mw-filter-check");

    let prepared = host
        .prepare_reload(&source, &scope, None)
        .await
        .expect("prepare_reload should accept model-only middleware");

    let staged_scoped = prepared.scoped_contributions_guarded(scope.clone());
    let staged_mw = staged_scoped
        .contributions()
        .middlewares()
        .next()
        .expect("staged middleware present");
    exercise_all_middleware_points(staged_mw.middleware.as_ref()).await;
    assert_eq!(mw.model_calls.load(Ordering::SeqCst), 1);
    assert_eq!(mw.tool_calls.load(Ordering::SeqCst), 0);
    assert_eq!(mw.compaction_calls.load(Ordering::SeqCst), 0);
    assert_eq!(mw.system_prompt_calls.load(Ordering::SeqCst), 0);
    drop(staged_scoped);

    let prepared_scoped = prepared.scoped_contributions_guarded(scope.clone());
    let prepared_scoped_mw = prepared_scoped
        .contributions()
        .middlewares()
        .next()
        .expect("prepared scoped middleware present");
    exercise_all_middleware_points(prepared_scoped_mw.middleware.as_ref()).await;
    assert_eq!(mw.model_calls.load(Ordering::SeqCst), 2);
    assert_eq!(mw.tool_calls.load(Ordering::SeqCst), 0);
    assert_eq!(mw.compaction_calls.load(Ordering::SeqCst), 0);
    assert_eq!(mw.system_prompt_calls.load(Ordering::SeqCst), 0);
    drop(prepared_scoped);

    host.commit_reload(prepared)
        .await
        .expect("commit_reload should succeed");

    let active_scoped = host.scoped_contributions_guarded(scope);
    let active_scoped_mw = active_scoped
        .contributions()
        .middlewares()
        .next()
        .expect("active scoped middleware present");
    exercise_all_middleware_points(active_scoped_mw.middleware.as_ref()).await;
    assert_eq!(mw.model_calls.load(Ordering::SeqCst), 3);
    assert_eq!(mw.tool_calls.load(Ordering::SeqCst), 0);
    assert_eq!(mw.compaction_calls.load(Ordering::SeqCst), 0);
    assert_eq!(mw.system_prompt_calls.load(Ordering::SeqCst), 0);
}
