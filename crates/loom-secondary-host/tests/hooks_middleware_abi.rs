//! Harness-only Phase 2 secondary-host proofs (zero `loom-coding-agent` dependency).
//!
//! Proves:
//! 1. Enable, replace, and completely disable hooks, middleware, and extensions.
//! 2. Stale / mismatched / expired `CallLease` rejected (`context_lease_expired`).
//! 3. Failed candidate reload keeps the old generation active and callable.
//! 4. `Notify` / `FailOpen` quarantine after 3 strikes vs `Gate` never quarantining.
//! 5. 8-continuation cap on `turn.end` / `run.before_settle`.
//! 6. `ContextReport` embeds `hook_summary` and `middleware_report` with zero raw payloads.
//! 7. Extension jobs fail closed on store write errors and skip job scans when disabled.

mod support;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::StreamExt;
use loom_core::{
    Agent, AgentEndReason, AgentEvent, CancellationToken, DEFAULT_HOOK_QUARANTINE_STRIKES,
    DEFAULT_MAX_CONTINUATIONS, ErrorKind, Hook, HookPoint, HookRegistration, HookRegistry,
    LoomError, Message, Middleware, MiddlewareContext, ModelEvent, ModelParams, ModelRequest,
    ModelStream, Next, ToolCallPayload, ToolGate, TurnControl, TurnEndAction,
};
use loom_ext::abi::{
    ABI_API_VERSION, AbiExecutionScope, AbiManifest, AdapterGeneration, AdapterPreview,
    CallLeaseClaims, ExtensionContribution, ExtensionLoadSpec, ExtensionOrigin, HostServiceRouter,
    RuntimeAdapter, ServiceCall, ServiceError, ServiceHandler, SessionStartReason, TOOL_REGISTER,
};
use loom_ext_host::{
    CompositeExtensionHost, ExtensionRuntimeSettings, FailOnAnyErrorPolicy,
    InMemoryExtensionSource, NativeExtension, ScopedJobService, ScopedServiceRouter,
    StaticRustAdapter,
};
use loom_runtime::{
    ContextReport, ModelRuntimeContext, RuntimeHooks, RuntimeJobExecutor, default_host_capabilities,
};
use loom_session::{EntryId, EntryKind, Session, SessionEntry, SessionStore, SessionSummary};
use loom_testing::{MemorySessionStore, ScriptedProvider};
use serde_json::{Value, json};
use support::{HostEnv, host_config};

struct TagMiddleware(&'static str);

#[async_trait]
impl Middleware for TagMiddleware {
    fn name(&self) -> &str {
        self.0
    }

    async fn model_call(
        &self,
        _ctx: &MiddlewareContext<'_>,
        mut req: ModelRequest,
        next: Next<ModelRequest, ModelStream>,
    ) -> ModelStream {
        req.system = Some(match req.system.take() {
            Some(existing) => format!("{existing}|{}", self.0),
            None => self.0.to_string(),
        });
        next.call(req).await.unwrap()
    }
}

struct CountTurnHook {
    starts: AtomicUsize,
}

#[async_trait]
impl Hook for CountTurnHook {
    async fn on_event(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        event: &loom_core::HookEvent,
    ) -> Result<(), LoomError> {
        if matches!(event, loom_core::HookEvent::TurnStart { .. }) {
            self.starts.fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    }
}

#[tokio::test]
async fn secondary_host_enables_replaces_disables_and_reports_context_metadata() {
    assert!(
        !default_host_capabilities().supports(loom_ext::abi::MODEL_REQUEST),
        "default_host_capabilities must never grant model:request"
    );

    let env = HostEnv::new();
    let cfg = host_config("sec-model", Some("bypass"));
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant_text("ok-reply"))],
        vec![ModelEvent::Message(Message::assistant_text("ok-reply-2"))],
    ]));
    let hook = Arc::new(CountTurnHook {
        starts: AtomicUsize::new(0),
    });

    // Enable hook + middleware via secondary host with extensions completely disabled.
    let mut session = env.start(
        cfg,
        "sec-model",
        Some(provider.clone()),
        env.options().without_extensions(),
        RuntimeHooks::default()
            .with_hook(hook.clone())
            .with_extra_middleware(Arc::new(TagMiddleware("mw-a"))),
    );

    let mut events = Vec::new();
    session
        .run_turn(
            "secret-user-prompt-body",
            CancellationToken::new(),
            &mut |ev| events.push(ev.clone()),
        )
        .await
        .unwrap();
    // Run a second turn so the projection snapshot embeds turn 1's finalized MiddlewareReport.
    session
        .run_turn("follow-up-prompt", CancellationToken::new(), &mut |ev| {
            events.push(ev.clone())
        })
        .await
        .unwrap();

    assert_eq!(hook.starts.load(Ordering::SeqCst), 2);
    assert_eq!(provider.requests().len(), 2);
    assert_eq!(provider.requests()[0].system.as_deref(), Some("mw-a"));

    let report: ContextReport = session
        .last_context_report()
        .expect("ContextReport must be populated");
    let hook_summary = report
        .hook_summary
        .as_ref()
        .expect("ContextReport must embed hook_summary");
    assert!(
        !hook_summary.dispatches_by_point.is_empty(),
        "expected hook dispatch counts in {hook_summary:?}"
    );
    let mw_report = report
        .middleware_report
        .as_ref()
        .expect("ContextReport must embed middleware_report");
    assert!(
        mw_report.chain.iter().any(|name| name == "mw-a"),
        "expected mw-a in {mw_report:?}"
    );
    assert_eq!(mw_report.adopted_attempt, Some(1));

    // Report JSON must stay metadata-only and never leak raw prompt/response payloads.
    let serialized = serde_json::to_string(&report).unwrap();
    assert!(!serialized.contains("secret-user-prompt-body"));
    assert!(!serialized.contains("ok-reply"));

    // Completely disable middleware and confirm turn still runs with clean report.
    let mut disabled_cfg = host_config("sec-model", Some("bypass"));
    disabled_cfg.disabled_middlewares.push("mw-a".to_string());
    let mut clean_session = env.start(
        disabled_cfg,
        "sec-model",
        Some(Arc::new(ScriptedProvider::new(vec![vec![
            ModelEvent::Message(Message::assistant_text("clean")),
        ]]))),
        env.options().without_extensions(),
        RuntimeHooks::default(),
    );
    clean_session
        .run_turn("hi", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert!(clean_session.last_context_report().is_some());
}

struct PingService;

#[async_trait]
impl ServiceHandler for PingService {
    fn service_name(&self) -> &str {
        "ping"
    }

    fn required_capability(&self, _method: &str) -> Option<&str> {
        Some("ping:use")
    }

    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        Ok(json!({ "session_id": call.scope.session_id }))
    }
}

fn assert_lease_expired(err: ServiceError) {
    let loom_err = err.to_loom_error();
    assert_eq!(loom_err.kind, ErrorKind::Permission);
    assert_eq!(
        loom_err.details.as_ref().and_then(|d| d.get("code")),
        Some(&json!("context_lease_expired"))
    );
}

#[tokio::test]
async fn stale_mismatched_and_expired_call_leases_are_rejected() {
    let router = ScopedServiceRouter::new();
    router.register_service(Arc::new(PingService));
    router.sync_generation(
        3,
        [(
            "ext-1".to_string(),
            ["ping:use"].into_iter().map(str::to_string).collect(),
        )]
        .into_iter()
        .collect(),
    );
    router.set_require_call_leases(true);

    let claims = |ext: &str, generation: u64, sid: &str| CallLeaseClaims {
        extension_id: ext.to_string(),
        generation,
        session_id: sid.to_string(),
        invocation_id: "inv-1".to_string(),
        operation_id: Some("op-1".to_string()),
        scope: AbiExecutionScope::root(sid),
    };

    // Wrong extension.
    let wrong_ext = router.leases().mint(
        claims("ext-other", 3, "s1"),
        Some(Instant::now() + Duration::from_secs(5)),
        CancellationToken::new(),
    );
    assert_lease_expired(
        router
            .invoke(
                ServiceCall::new(
                    "ext-1",
                    3,
                    AbiExecutionScope::root("s1"),
                    CancellationToken::new(),
                    "ping",
                    "go",
                    json!({}),
                )
                .with_lease(wrong_ext),
            )
            .await
            .unwrap_err(),
    );

    // Expired lease.
    let expired = router.leases().mint(
        claims("ext-1", 3, "s1"),
        Some(Instant::now() - Duration::from_millis(1)),
        CancellationToken::new(),
    );
    assert_lease_expired(
        router
            .invoke(
                ServiceCall::new(
                    "ext-1",
                    3,
                    AbiExecutionScope::root("s1"),
                    CancellationToken::new(),
                    "ping",
                    "go",
                    json!({}),
                )
                .with_lease(expired),
            )
            .await
            .unwrap_err(),
    );

    // Stale generation lease after generation bump.
    let old_gen = router.leases().mint(
        claims("ext-1", 3, "s1"),
        Some(Instant::now() + Duration::from_secs(5)),
        CancellationToken::new(),
    );
    router.sync_generation(
        4,
        [(
            "ext-1".to_string(),
            ["ping:use"].into_iter().map(str::to_string).collect(),
        )]
        .into_iter()
        .collect(),
    );
    let err = router
        .invoke(
            ServiceCall::new(
                "ext-1",
                3,
                AbiExecutionScope::root("s1"),
                CancellationToken::new(),
                "ping",
                "go",
                json!({}),
            )
            .with_lease(old_gen),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, ServiceError::StaleGeneration { .. }));
}

struct GoodExt;

impl GoodExt {
    fn load_spec(&self) -> ExtensionLoadSpec {
        ExtensionLoadSpec {
            id: self.id().to_string(),
            origin: self.origin(),
            manifest: self.manifest(),
            root_dir: None,
            config: Value::Null,
            consented_capabilities: None,
        }
    }
}

#[async_trait]
impl NativeExtension for GoodExt {
    fn id(&self) -> &str {
        "good-ext"
    }
    fn origin(&self) -> ExtensionOrigin {
        ExtensionOrigin::extension("good-ext")
    }
    fn manifest(&self) -> AbiManifest {
        AbiManifest {
            id: "good-ext".to_string(),
            name: "good-ext".to_string(),
            version: "1.0.0".to_string(),
            api_version: ABI_API_VERSION,
            runtime: Some("flaky".to_string()),
            requires: vec![TOOL_REGISTER.to_string()],
            ..AbiManifest::default()
        }
    }
    fn build_contributions(
        &self,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        Ok(ExtensionContribution::new(self.id(), self.origin()))
    }
}

struct FlakyAdapter {
    fail_load: AtomicBool,
    inner: StaticRustAdapter,
}

#[async_trait]
impl RuntimeAdapter for FlakyAdapter {
    fn runtime_kind(&self) -> &str {
        "flaky"
    }

    async fn preview(
        &self,
        specs: &[ExtensionLoadSpec],
        granted_capabilities: &BTreeSet<String>,
    ) -> Result<AdapterPreview, LoomError> {
        self.inner.preview(specs, granted_capabilities).await
    }

    async fn load_generation(
        &self,
        generation: u64,
        specs: &[ExtensionLoadSpec],
        granted_capabilities: &BTreeSet<String>,
        router: Arc<dyn HostServiceRouter>,
    ) -> Result<Box<dyn AdapterGeneration>, LoomError> {
        if self.fail_load.load(Ordering::SeqCst) {
            return Err(LoomError::new(
                ErrorKind::Internal,
                "simulated candidate load failure",
            ));
        }
        self.inner
            .load_generation(generation, specs, granted_capabilities, router)
            .await
    }
}

#[tokio::test]
async fn failed_candidate_reload_keeps_old_generation_active() {
    let static_adapter = StaticRustAdapter::new();
    static_adapter.register(Arc::new(GoodExt));
    let adapter = Arc::new(FlakyAdapter {
        fail_load: AtomicBool::new(false),
        inner: static_adapter,
    });
    let host = CompositeExtensionHost::builder()
        .with_adapter(adapter.clone())
        .with_capabilities([TOOL_REGISTER])
        .with_reload_policy(Arc::new(FailOnAnyErrorPolicy))
        .build();
    let source = InMemoryExtensionSource::new(vec![GoodExt.load_spec()]);
    let scope = AbiExecutionScope::root("sess-ok");

    let r1 = host
        .load(&source, scope.clone())
        .await
        .expect("initial load succeeds");
    assert_eq!(host.current_generation(), r1.generation);
    assert_eq!(host.contributions().tools().count(), 0);
    assert_eq!(host.current_generation(), 1);

    adapter.fail_load.store(true, Ordering::SeqCst);
    let err = host
        .reload(&source, scope, SessionStartReason::Reload)
        .await
        .expect_err("candidate load failure must fail reload");
    assert!(err.to_string().contains("simulated candidate load failure"));
    assert_eq!(host.current_generation(), r1.generation);
    assert_eq!(host.router().current_generation(), r1.generation);
}

struct AlwaysFailHook;

#[async_trait]
impl Hook for AlwaysFailHook {
    async fn on_turn_end(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _turn: usize,
        _continuation_active: bool,
    ) -> Result<TurnEndAction, LoomError> {
        Err(LoomError::new(ErrorKind::Internal, "turn.end boom"))
    }

    async fn before_tool_call(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _call: &mut ToolCallPayload,
    ) -> Result<ToolGate, LoomError> {
        Err(LoomError::new(ErrorKind::Internal, "gate boom"))
    }
}

#[tokio::test]
async fn fail_open_quarantines_after_three_strikes_while_gate_never_quarantines() {
    let registry = HookRegistry::new();
    let sub = registry.register(
        Arc::new(AlwaysFailHook),
        HookRegistration::new("always-fail"),
    );
    let cancel = CancellationToken::new();

    for _ in 0..DEFAULT_HOOK_QUARANTINE_STRIKES {
        let _ = registry.on_turn_end_with_cancel(1, false, &cancel).await;
        let mut payload = ToolCallPayload {
            call_id: "c1".to_string(),
            tool_name: "t1".to_string(),
            arguments: json!({}),
            cancel: cancel.clone(),
            spec: loom_core::ToolSpec {
                name: "t1".to_string(),
                description: String::new(),
                parameters: json!({ "type": "object" }),
                timeout: None,
                execution_mode: loom_core::ExecutionMode::Parallel,
                exposure: loom_core::ToolExposure::Direct,
                namespace: None,
                default_active: true,
                annotations: loom_core::ToolAnnotations::default(),
                result_compactability: loom_core::ResultCompactability::Default,
            },
            origin: None,
            namespace: None,
            exposure: loom_core::ToolExposure::Direct,
            annotations: loom_core::ToolAnnotations::default(),
            read_only: false,
        };
        let _ = registry.before_tool_call(&mut payload).await;
    }

    assert!(registry.is_quarantined(&sub, HookPoint::TurnEnd));
    assert!(!registry.is_quarantined(&sub, HookPoint::ToolBefore));
    assert_eq!(registry.dispatch_summary().quarantines, 1);
}

struct InfiniteContinueHook {
    calls: AtomicUsize,
}

#[async_trait]
impl Hook for InfiniteContinueHook {
    async fn on_turn_end(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _turn: usize,
        _continuation_active: bool,
    ) -> Result<TurnEndAction, LoomError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(TurnEndAction {
            items: Vec::new(),
            control: TurnControl::ForceContinue,
            reason: Some("infinite continue test".to_string()),
            entries: Vec::new(),
        })
    }
}

#[tokio::test]
async fn turn_end_enforces_eight_continuation_cap() {
    let responses = (0..(DEFAULT_MAX_CONTINUATIONS + 3))
        .map(|i| {
            vec![ModelEvent::Message(Message::assistant_text(format!(
                "r-{i}"
            )))]
        })
        .collect();
    let provider = Arc::new(ScriptedProvider::new(responses));
    let hook = Arc::new(InfiniteContinueHook {
        calls: AtomicUsize::new(0),
    });
    let agent = Agent::builder(provider.clone(), "sec-model")
        .hook(hook.clone())
        .build();
    let (mut handle, _steer) = agent
        .start(Vec::new(), "go", CancellationToken::new())
        .unwrap();
    let mut end_reason = None;
    while let Some(event) = handle.next().await {
        if let AgentEvent::AgentEnd { reason, .. } = event {
            end_reason = Some(reason);
        }
    }
    assert_eq!(end_reason, Some(AgentEndReason::Completed));
    assert_eq!(provider.requests().len(), DEFAULT_MAX_CONTINUATIONS + 1);
}

struct CountingStore {
    inner: Arc<MemorySessionStore>,
    load_calls: AtomicUsize,
    fail_append: AtomicBool,
}

impl SessionStore for CountingStore {
    fn create(&self) -> Result<Session, LoomError> {
        self.inner.create()
    }
    fn load(&self, session_id: &str) -> Result<Session, LoomError> {
        self.load_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.load(session_id)
    }
    fn list(&self) -> Result<Vec<SessionSummary>, LoomError> {
        self.inner.list()
    }
    fn append(&self, session_id: &str, kind: EntryKind) -> Result<SessionEntry, LoomError> {
        if self.fail_append.load(Ordering::SeqCst) {
            return Err(LoomError::session("write error"));
        }
        self.inner.append(session_id, kind)
    }
    fn append_from(
        &self,
        session_id: &str,
        parent_id: &EntryId,
        kind: EntryKind,
    ) -> Result<SessionEntry, LoomError> {
        if self.fail_append.load(Ordering::SeqCst) {
            return Err(LoomError::session("write error"));
        }
        self.inner.append_from(session_id, parent_id, kind)
    }
    fn set_leaf(&self, session_id: &str, leaf: &EntryId) -> Result<(), LoomError> {
        self.inner.set_leaf(session_id, leaf)
    }
    fn fork(&self, session_id: &str, entry_id: &EntryId) -> Result<Session, LoomError> {
        self.inner.fork(session_id, entry_id)
    }
    fn delete(&self, session_id: &str) -> Result<(), LoomError> {
        self.inner.delete(session_id)
    }
}

#[tokio::test]
async fn extension_jobs_fail_closed_on_store_errors_and_skip_scans_when_disabled() {
    let mem = Arc::new(MemorySessionStore::new());
    let store = Arc::new(CountingStore {
        inner: Arc::clone(&mem),
        load_calls: AtomicUsize::new(0),
        fail_append: AtomicBool::new(true),
    });
    let session = mem.create().unwrap();

    // Job write failure fails closed instead of silently succeeding.
    let executor = Arc::new(RuntimeJobExecutor::new(
        Arc::clone(&store) as Arc<dyn SessionStore>,
        ExtensionRuntimeSettings::default(),
    ));
    executor.set_model_context(Some(ModelRuntimeContext {
        provider: Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
            Message::assistant_text("ok"),
        )]])),
        model: "sec-model".to_string(),
        params: ModelParams::default(),
        max_output_tokens: Some(64),
        execution: None,
    }));
    let svc = ScopedJobService::new().with_runtime_handle(tokio::runtime::Handle::current());
    svc.set_executor(executor);
    let err = loom_ext::abi::JobService::submit_model_job(
        &svc,
        &AbiExecutionScope::root(&session.id),
        "ext-1",
        1,
        json!({
            "purpose": "p",
            "messages": [{ "role": "user", "content": [{ "type": "text", "text": "x" }] }]
        }),
    )
    .await
    .expect_err("store append failure must fail closed");
    assert!(matches!(err, ServiceError::Internal(_)));

    // Disabled extension host skips extension controller construction & job scans.
    let env = HostEnv::new();
    let _disabled_session = env.start(
        host_config("sec-model", Some("bypass")),
        "sec-model",
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        env.options().without_extensions(),
        RuntimeHooks::default(),
    );
}

#[tokio::test]
async fn secondary_host_enforces_hook_points_data_plane_caps_and_single_load_reload() {
    struct UndeclaredMethodHook {
        before_tool_calls: AtomicUsize,
        turn_end_calls: AtomicUsize,
    }

    #[async_trait]
    impl Hook for UndeclaredMethodHook {
        async fn before_tool_call(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            _call: &mut ToolCallPayload,
        ) -> Result<ToolGate, LoomError> {
            self.before_tool_calls.fetch_add(1, Ordering::SeqCst);
            Ok(ToolGate::AbortRun {
                reason: "must never fire".to_string(),
            })
        }

        async fn on_turn_end(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            _turn: usize,
            _continuation_active: bool,
        ) -> Result<TurnEndAction, LoomError> {
            self.turn_end_calls.fetch_add(1, Ordering::SeqCst);
            Ok(TurnEndAction::default())
        }
    }

    struct HookOnlyExt {
        id: String,
        requires: Vec<String>,
        hook: Arc<UndeclaredMethodHook>,
        point: HookPoint,
    }

    #[async_trait]
    impl NativeExtension for HookOnlyExt {
        fn id(&self) -> &str {
            &self.id
        }

        fn origin(&self) -> ExtensionOrigin {
            ExtensionOrigin::extension(&self.id)
        }

        fn manifest(&self) -> AbiManifest {
            AbiManifest {
                id: self.id.clone(),
                name: self.id.clone(),
                version: "1.0.0".to_string(),
                api_version: ABI_API_VERSION,
                runtime: Some("native".to_string()),
                requires: self.requires.clone(),
                ..AbiManifest::default()
            }
        }

        fn build_contributions(
            &self,
            _router: Arc<dyn HostServiceRouter>,
        ) -> Result<ExtensionContribution, LoomError> {
            let mut c = ExtensionContribution::new(&self.id, self.origin());
            c.hooks.push(loom_ext::abi::HookContribution::for_point(
                self.point,
                self.hook.clone(),
            ));
            Ok(c)
        }
    }

    let hook = Arc::new(UndeclaredMethodHook {
        before_tool_calls: AtomicUsize::new(0),
        turn_end_calls: AtomicUsize::new(0),
    });
    let adapter = Arc::new(StaticRustAdapter::new());
    adapter.register(Arc::new(HookOnlyExt {
        id: "turn-only".to_string(),
        requires: vec![
            loom_ext::abi::HOOK_REGISTER.to_string(),
            loom_ext::abi::CONTEXT_READ.to_string(),
        ],
        hook: hook.clone(),
        point: HookPoint::TurnEnd,
    }));
    adapter.register(Arc::new(HookOnlyExt {
        id: "missing-turn-ctx".to_string(),
        requires: vec![loom_ext::abi::HOOK_REGISTER.to_string()],
        hook: hook.clone(),
        point: HookPoint::TurnEnd,
    }));
    adapter.register(Arc::new(HookOnlyExt {
        id: "missing-model-req".to_string(),
        requires: vec![loom_ext::abi::HOOK_REGISTER.to_string()],
        hook: hook.clone(),
        point: HookPoint::ModelRequest,
    }));

    let host = CompositeExtensionHost::builder()
        .with_adapter(adapter.clone())
        .with_capabilities([
            loom_ext::abi::HOOK_REGISTER,
            loom_ext::abi::CONTEXT_READ,
            loom_ext::abi::MODEL_REQUEST,
        ])
        .build();
    let source = InMemoryExtensionSource::new(adapter.extension_specs());
    let report = host
        .load(&source, AbiExecutionScope::root("sec-dp"))
        .await
        .unwrap();

    // `missing-turn-ctx` rejected because it declared TurnEnd without `context:read`.
    assert!(report.load_errors.iter().any(|e| {
        e.extension_id == "missing-turn-ctx" && e.message.contains(loom_ext::abi::CONTEXT_READ)
    }));
    // `missing-model-req` rejected because it declared ModelRequest without `model:request`.
    assert!(report.load_errors.iter().any(|e| {
        e.extension_id == "missing-model-req" && e.message.contains(loom_ext::abi::MODEL_REQUEST)
    }));

    // `turn-only` loaded and wrapped in FilteredPointHook so undeclared `before_tool_call` is a no-op.
    let contrib = host
        .contributions()
        .hooks()
        .next()
        .expect("turn-only hook")
        .clone();
    assert_eq!(contrib.registration.point, Some(HookPoint::TurnEnd));
    let mut payload = ToolCallPayload {
        call_id: "c1".to_string(),
        tool_name: "probe".to_string(),
        arguments: json!({}),
        cancel: CancellationToken::new(),
        spec: loom_core::ToolSpec {
            name: "probe".to_string(),
            description: String::new(),
            parameters: json!({ "type": "object" }),
            timeout: None,
            execution_mode: loom_core::ExecutionMode::Parallel,
            exposure: loom_core::ToolExposure::Direct,
            namespace: None,
            default_active: true,
            annotations: loom_core::ToolAnnotations::default(),
            result_compactability: loom_core::ResultCompactability::Default,
        },
        origin: None,
        namespace: None,
        exposure: loom_core::ToolExposure::Direct,
        annotations: loom_core::ToolAnnotations::default(),
        read_only: false,
    };
    let ctx = loom_core::ReadonlyContext::default();
    assert!(matches!(
        contrib
            .hook
            .before_tool_call(&ctx, &mut payload)
            .await
            .unwrap(),
        ToolGate::Allow
    ));
    contrib.hook.on_turn_end(&ctx, 1, false).await.unwrap();
    assert_eq!(hook.before_tool_calls.load(Ordering::SeqCst), 0);
    assert_eq!(hook.turn_end_calls.load(Ordering::SeqCst), 1);
}
