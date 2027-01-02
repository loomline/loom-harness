//! Regression tests verifying `StaticAdapterGeneration::with_call_leases`
//! never mutates live generation leases or races across concurrent scopes.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::{CancellationToken, HookRegistration, LoomError, Tool, ToolContext, ToolResult};
use loom_ext::abi::{
    AbiCustomPointHandler, AbiExecutionScope, AbiManifest, AgentKind, CustomPointContribution,
    CustomPointDescriptor, CustomPointKind, ExtensionContribution, ExtensionLoadSpec,
    ExtensionOrigin, HOOK_REGISTER, HostServiceRouter, ScopePolicy, ServiceCall, ServiceError,
    ServiceHandler, TOOL_REGISTER, ToolContribution,
};
use loom_ext_host::{
    CompositeExtensionHost, InMemoryExtensionSource, NativeExtension, ScopedServiceRouter,
    StaticRustAdapter,
};
use serde_json::{Value, json};

const CAP_PROBE: &str = "probe:invoke";
const CAP_POINT: &str = "probe:point";
const POINT_NAME: &str = "probe.event";

struct ProbeService {
    seen_kinds: Arc<Mutex<Vec<(String, AgentKind)>>>,
}

#[async_trait]
impl ServiceHandler for ProbeService {
    fn service_name(&self) -> &str {
        "probe"
    }

    fn required_capability(&self, _method: &str) -> Option<&str> {
        Some(CAP_PROBE)
    }

    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        self.seen_kinds
            .lock()
            .expect("seen_kinds poisoned")
            .push((call.extension_id.clone(), call.scope.agent_kind.clone()));
        Ok(json!({
            "extension_id": call.extension_id,
            "agent_kind": format!("{:?}", call.scope.agent_kind),
            "session_id": call.scope.session_id,
        }))
    }
}

struct RouterProbeTool {
    name: &'static str,
    extension_id: String,
    generation: u64,
    router: Arc<dyn HostServiceRouter>,
}

#[async_trait]
impl Tool for RouterProbeTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "invokes probe service through extension router"
    }

    fn parameters(&self) -> Value {
        json!({ "type": "object" })
    }

    async fn execute(&self, _args: Value, ctx: ToolContext) -> ToolResult {
        let call = ServiceCall::new(
            self.extension_id.clone(),
            self.generation,
            AbiExecutionScope::root("ignored-by-lease"),
            ctx.cancel,
            "probe",
            "ping",
            json!({}),
        );
        match self.router.invoke(call).await {
            Ok(val) => ToolResult::text(val.to_string()),
            Err(err) => ToolResult::error(err.to_string()),
        }
    }
}

struct ProbePointHandler {
    extension_id: String,
    generation: u64,
    router: Arc<dyn HostServiceRouter>,
}

#[async_trait]
impl AbiCustomPointHandler for ProbePointHandler {
    async fn invoke(
        &self,
        _payload: Value,
        _scope: &AbiExecutionScope,
        cancel: CancellationToken,
    ) -> Result<Value, LoomError> {
        let call = ServiceCall::new(
            self.extension_id.clone(),
            self.generation,
            AbiExecutionScope::root("ignored-by-lease"),
            cancel,
            "probe",
            "ping",
            json!({}),
        );
        self.router
            .invoke(call)
            .await
            .map_err(|err| LoomError::config(err.to_string()))
    }
}

struct ProbeNativeExt {
    id: String,
    tool_name: &'static str,
    subscribe_point: bool,
    caps: Vec<&'static str>,
}

impl NativeExtension for ProbeNativeExt {
    fn id(&self) -> &str {
        &self.id
    }

    fn origin(&self) -> ExtensionOrigin {
        ExtensionOrigin::extension(&self.id)
    }

    fn manifest(&self) -> AbiManifest {
        let mut m = AbiManifest::minimal(&self.id, "1.0.0");
        m.runtime = Some("native".to_string());
        m.requires = self.caps.iter().map(|s| (*s).to_string()).collect();
        m
    }

    fn build_contributions(
        &self,
        router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        self.build_contributions_for(0, router)
    }

    fn build_contributions_for(
        &self,
        generation: u64,
        router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        let mut c = ExtensionContribution::new(&self.id, self.origin());
        c.tools.push(ToolContribution::new(
            self.origin(),
            Arc::new(RouterProbeTool {
                name: self.tool_name,
                extension_id: self.id.clone(),
                generation,
                router: router.clone(),
            }),
        ));
        if self.subscribe_point {
            c.custom_points.push(CustomPointContribution::new(
                POINT_NAME,
                HookRegistration::new("sub"),
                Arc::new(ProbePointHandler {
                    extension_id: self.id.clone(),
                    generation,
                    router,
                }),
            ));
        }
        Ok(c)
    }
}

fn spec(ext: &ProbeNativeExt) -> ExtensionLoadSpec {
    ExtensionLoadSpec {
        id: ext.id.clone(),
        origin: ext.origin(),
        manifest: ext.manifest(),
        root_dir: None,
        config: json!({}),
        consented_capabilities: None,
    }
}

fn first_text(res: &ToolResult) -> &str {
    res.content
        .iter()
        .find_map(|block| match block {
            loom_core::ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .expect("expected text block")
}

fn tool_ctx(call_id: &str, tool_name: &str) -> ToolContext {
    ToolContext {
        call_id: call_id.to_string(),
        tool_name: tool_name.to_string(),
        cancel: CancellationToken::new(),
        updates: None,
        nested_depth: 0,
        execution: loom_core::ExecutionRef::new("s", "a", "i"),
        attempt: 1,
        resume: None,
        context: None,
    }
}

#[tokio::test]
async fn dispatch_custom_point_preserves_live_generation_leases_for_all_native_extensions() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let router = Arc::new(ScopedServiceRouter::new());
    router.register_service(Arc::new(ProbeService {
        seen_kinds: Arc::clone(&seen),
    }));

    let nonsub = Arc::new(ProbeNativeExt {
        id: "ext-nonsub".to_string(),
        tool_name: "nonsub_probe",
        subscribe_point: false,
        caps: vec![TOOL_REGISTER, CAP_PROBE],
    });
    let sub = Arc::new(ProbeNativeExt {
        id: "ext-sub".to_string(),
        tool_name: "sub_probe",
        subscribe_point: true,
        caps: vec![TOOL_REGISTER, HOOK_REGISTER, CAP_PROBE, CAP_POINT],
    });

    let adapter = Arc::new(StaticRustAdapter::new());
    adapter.register(nonsub.clone());
    adapter.register(sub.clone());

    let host = CompositeExtensionHost::builder()
        .with_adapter(adapter)
        .with_router(router)
        .with_capabilities([TOOL_REGISTER, HOOK_REGISTER, CAP_PROBE, CAP_POINT])
        .with_custom_point(CustomPointDescriptor {
            point: POINT_NAME.to_string(),
            kind: CustomPointKind::Notify,
            input_schema: None,
            output_schema: None,
            required_capability: Some(CAP_POINT.to_string()),
            default_timeout_ms: None,
        })
        .unwrap()
        .build();

    let source = InMemoryExtensionSource::new(vec![spec(&nonsub), spec(&sub)]);
    let root_scope = AbiExecutionScope::root("sess-root");
    host.load(&source, root_scope.clone()).await.unwrap();

    // Dispatch custom point with a different scope (only `ext-sub` subscribes).
    let sub_scope = AbiExecutionScope::child(&root_scope, "sess-child");
    host.dispatch_custom_point(POINT_NAME, json!({}), sub_scope, CancellationToken::new())
        .await
        .unwrap();

    // Both non-subscribing and subscribing extensions' live scoped tools
    // must hold valid root leases afterward.
    let live_scoped = host.scoped_contributions_guarded(root_scope.clone());
    let live = live_scoped.contributions();
    let nonsub_tool = live
        .tools()
        .find(|t| t.tool.name() == "nonsub_probe")
        .unwrap()
        .tool
        .clone();
    let sub_tool = live
        .tools()
        .find(|t| t.tool.name() == "sub_probe")
        .unwrap()
        .tool
        .clone();

    let r1 = nonsub_tool
        .execute(json!({}), tool_ctx("c1", "nonsub_probe"))
        .await;
    assert!(!r1.is_error, "non-subscriber lease wiped: {r1:?}");
    let v1: Value = serde_json::from_str(first_text(&r1)).unwrap();
    assert_eq!(v1["agent_kind"], "Root");
    assert_eq!(v1["session_id"], "sess-root");

    let r2 = sub_tool
        .execute(json!({}), tool_ctx("c2", "sub_probe"))
        .await;
    assert!(
        !r2.is_error,
        "subscriber generation lease clobbered: {r2:?}"
    );
    let v2: Value = serde_json::from_str(first_text(&r2)).unwrap();
    assert_eq!(v2["agent_kind"], "Root");
    assert_eq!(v2["session_id"], "sess-root");
}

#[tokio::test]
async fn concurrent_scoped_contributions_isolate_subagent_and_root_leases() {
    let router = Arc::new(ScopedServiceRouter::new());
    router.set_scope_policy_resolver(Arc::new(|scope| match scope.agent_kind {
        AgentKind::Root => ScopePolicy::root_unrestricted(),
        _ => ScopePolicy::subagent_default().deny(CAP_PROBE),
    }));
    let seen = Arc::new(Mutex::new(Vec::new()));
    router.register_service(Arc::new(ProbeService {
        seen_kinds: Arc::clone(&seen),
    }));

    let ext = Arc::new(ProbeNativeExt {
        id: "ext-scope".to_string(),
        tool_name: "scope_probe",
        subscribe_point: false,
        caps: vec![TOOL_REGISTER, CAP_PROBE],
    });
    let adapter = Arc::new(StaticRustAdapter::new());
    adapter.register(ext.clone());

    let host = CompositeExtensionHost::builder()
        .with_adapter(adapter)
        .with_router(router)
        .with_capabilities([TOOL_REGISTER, CAP_PROBE])
        .build();

    let source = InMemoryExtensionSource::new(vec![spec(&ext)]);
    host.load(&source, AbiExecutionScope::root("sess-root"))
        .await
        .unwrap();

    // Materialize subagent first, then root concurrently — previously the
    // second call overwrote `entry.active_lease` so the subagent tool escalated to Root!
    let root_scope = AbiExecutionScope::root("sess-root");
    let sub_scoped =
        host.scoped_contributions_guarded(AbiExecutionScope::child(&root_scope, "sess-sub"));
    let root_scoped = host.scoped_contributions_guarded(root_scope);
    let sub_contribs = sub_scoped.contributions();
    let root_contribs = root_scoped.contributions();

    let sub_tool = sub_contribs
        .tools()
        .find(|t| t.tool.name() == "scope_probe")
        .unwrap()
        .tool
        .clone();
    let root_tool = root_contribs
        .tools()
        .find(|t| t.tool.name() == "scope_probe")
        .unwrap()
        .tool
        .clone();

    let (sub_res, root_res) = tokio::join!(
        sub_tool.execute(json!({}), tool_ctx("cs", "scope_probe")),
        root_tool.execute(json!({}), tool_ctx("cr", "scope_probe")),
    );

    assert!(
        sub_res.is_error,
        "subagent tool must be denied by ScopePolicy instead of escalating to root: {sub_res:?}"
    );
    assert!(
        first_text(&sub_res).contains("Subagent"),
        "expected subagent denial, got: {sub_res:?}"
    );
    assert!(
        !root_res.is_error,
        "root tool must succeed with root lease: {root_res:?}"
    );
    let root_val: Value = serde_json::from_str(first_text(&root_res)).unwrap();
    assert_eq!(root_val["agent_kind"], "Root");
    assert_eq!(root_val["session_id"], "sess-root");
}

struct ProbeProvider {
    extension_id: String,
    generation: u64,
    router: Arc<dyn HostServiceRouter>,
}

impl loom_core::ModelProvider for ProbeProvider {
    fn name(&self) -> &str {
        "probe-provider"
    }

    fn stream(&self, request: loom_core::ModelRequest) -> loom_core::ModelStream {
        let extension_id = self.extension_id.clone();
        let generation = self.generation;
        let router = Arc::clone(&self.router);
        let cancel = request.cancel().clone();
        Box::pin(futures::stream::once(async move {
            let call = ServiceCall::new(
                extension_id,
                generation,
                AbiExecutionScope::root("ignored-by-lease"),
                cancel,
                "probe",
                "ping",
                json!({}),
            );
            match router.invoke(call).await {
                Ok(val) => loom_core::ModelEvent::Message(loom_core::Message::assistant_text(
                    val.to_string(),
                )),
                Err(err) => loom_core::ModelEvent::Error(LoomError::config(err.to_string())),
            }
        }))
    }
}

struct ProbeMutationHandler {
    extension_id: String,
    generation: u64,
    router: Arc<dyn HostServiceRouter>,
}

#[async_trait]
impl loom_ext::abi::AbiSessionMutationHandler for ProbeMutationHandler {
    async fn before_mutation(
        &self,
        _mutation: &loom_ext::abi::SessionMutation,
        _scope: &AbiExecutionScope,
    ) -> Result<loom_ext::abi::SessionMutationDecision, LoomError> {
        let call = ServiceCall::new(
            self.extension_id.clone(),
            self.generation,
            AbiExecutionScope::root("ignored-by-lease"),
            CancellationToken::new(),
            "probe",
            "ping",
            json!({}),
        );
        self.router
            .invoke(call)
            .await
            .map_err(|err| LoomError::config(err.to_string()))?;
        Ok(loom_ext::abi::SessionMutationDecision::Continue)
    }
}

struct ProbeDiscoveryHook {
    extension_id: String,
    generation: u64,
    router: Arc<dyn HostServiceRouter>,
}

#[async_trait]
impl loom_ext::abi::AbiResourceDiscoveryHook for ProbeDiscoveryHook {
    async fn discover(
        &self,
        _context: Value,
        _scope: &AbiExecutionScope,
    ) -> Result<Value, LoomError> {
        let call = ServiceCall::new(
            self.extension_id.clone(),
            self.generation,
            AbiExecutionScope::root("ignored-by-lease"),
            CancellationToken::new(),
            "probe",
            "ping",
            json!({}),
        );
        self.router
            .invoke(call)
            .await
            .map_err(|err| LoomError::config(err.to_string()))
    }
}

struct ProbeCompactionHandler {
    extension_id: String,
    generation: u64,
    router: Arc<dyn HostServiceRouter>,
}

#[async_trait]
impl loom_ext::abi::AbiCompactionHandler for ProbeCompactionHandler {
    async fn compact(
        &self,
        _request: loom_ext::abi::AbiCompactionRequest,
        _scope: &AbiExecutionScope,
        cancel: &CancellationToken,
    ) -> Result<loom_ext::abi::AbiCompactionResult, LoomError> {
        let call = ServiceCall::new(
            self.extension_id.clone(),
            self.generation,
            AbiExecutionScope::root("ignored-by-lease"),
            cancel.clone(),
            "probe",
            "ping",
            json!({}),
        );
        self.router
            .invoke(call)
            .await
            .map_err(|err| LoomError::config(err.to_string()))?;
        Ok(loom_ext::abi::AbiCompactionResult { messages: None })
    }
}

struct AllFourNativeExt {
    id: String,
}

impl NativeExtension for AllFourNativeExt {
    fn id(&self) -> &str {
        &self.id
    }

    fn origin(&self) -> ExtensionOrigin {
        ExtensionOrigin::extension(&self.id)
    }

    fn manifest(&self) -> AbiManifest {
        let mut m = AbiManifest::minimal(&self.id, "1.0.0");
        m.runtime = Some("native".to_string());
        m.requires = vec![
            loom_ext::abi::PROVIDER_REGISTER.to_string(),
            loom_ext::abi::HOOK_REGISTER.to_string(),
            loom_ext::abi::SESSION_READ.to_string(),
            loom_ext::abi::COMPACTION_REGISTER.to_string(),
            CAP_PROBE.to_string(),
        ];
        m
    }

    fn build_contributions(
        &self,
        router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        self.build_contributions_for(0, router)
    }

    fn build_contributions_for(
        &self,
        generation: u64,
        router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        let mut c = ExtensionContribution::new(&self.id, self.origin());
        c.providers.push(loom_ext::abi::ProviderContribution::new(
            "probe-provider",
            Arc::new(ProbeProvider {
                extension_id: self.id.clone(),
                generation,
                router: router.clone(),
            }),
        ));
        c.session_mutations.push((
            self.id.clone(),
            Arc::new(ProbeMutationHandler {
                extension_id: self.id.clone(),
                generation,
                router: router.clone(),
            }),
        ));
        c.resource_discovery_hooks
            .push(Arc::new(ProbeDiscoveryHook {
                extension_id: self.id.clone(),
                generation,
                router: router.clone(),
            }));
        c.compaction_handler = Some(Arc::new(ProbeCompactionHandler {
            extension_id: self.id.clone(),
            generation,
            router,
        }));
        Ok(c)
    }
}

#[tokio::test]
async fn scoped_contributions_isolate_leases_for_provider_mutation_discovery_and_compaction() {
    use futures::StreamExt;
    use loom_ext::abi::{
        AbiCompactionRequest, COMPACTION_REGISTER, PROVIDER_REGISTER, RuntimeAdapter, SESSION_READ,
        SessionMutation,
    };

    let router = Arc::new(ScopedServiceRouter::new());
    router.set_require_call_leases(true);
    router.set_scope_policy_resolver(Arc::new(|scope| match scope.agent_kind {
        AgentKind::Root => ScopePolicy::root_unrestricted(),
        _ => ScopePolicy::subagent_default().deny(CAP_PROBE),
    }));
    let seen = Arc::new(Mutex::new(Vec::new()));
    router.register_service(Arc::new(ProbeService {
        seen_kinds: Arc::clone(&seen),
    }));

    let ext = Arc::new(AllFourNativeExt {
        id: "ext-all-four".to_string(),
    });
    let adapter = Arc::new(StaticRustAdapter::new());
    adapter.register(ext.clone());
    let ext_spec = ExtensionLoadSpec {
        id: ext.id.clone(),
        origin: ext.origin(),
        manifest: ext.manifest(),
        root_dir: None,
        config: json!({}),
        consented_capabilities: None,
    };

    let host = CompositeExtensionHost::builder()
        .with_adapter(adapter.clone())
        .with_router(router.clone())
        .with_capabilities([
            PROVIDER_REGISTER,
            HOOK_REGISTER,
            SESSION_READ,
            COMPACTION_REGISTER,
            CAP_PROBE,
        ])
        .build();

    let source = InMemoryExtensionSource::new(vec![ext_spec.clone()]);
    let root_scope = AbiExecutionScope::root("sess-root");
    host.load(&source, root_scope.clone()).await.unwrap();

    let sub_scope = AbiExecutionScope::child(&root_scope, "sess-sub");
    let sub_scoped = host.scoped_contributions_guarded(sub_scope.clone());
    let root_scoped = host.scoped_contributions_guarded(root_scope.clone());
    let sub_contribs = sub_scoped.contributions();
    let root_contribs = root_scoped.contributions();

    let mutation = SessionMutation::Switch {
        target_entry_id: "entry-1".to_string(),
    };
    let compact_req = AbiCompactionRequest {
        trigger: loom_core::CompactionTrigger::Manual,
        instructions: None,
        messages: Vec::new(),
    };

    // 1. Provider: subagent stream poll denied; root stream poll allowed.
    let sub_provider = sub_contribs.providers().next().unwrap().provider.clone();
    let root_provider = root_contribs.providers().next().unwrap().provider.clone();
    let sub_ev = sub_provider
        .stream(loom_core::ModelRequest::default())
        .next()
        .await
        .unwrap();
    assert!(
        matches!(sub_ev, loom_core::ModelEvent::Error(ref e) if e.message.contains("Subagent")),
        "subagent provider must be denied by ScopePolicy, got: {sub_ev:?}"
    );
    let root_ev = root_provider
        .stream(loom_core::ModelRequest::default())
        .next()
        .await
        .unwrap();
    assert!(
        matches!(root_ev, loom_core::ModelEvent::Message(_)),
        "root provider must succeed, got: {root_ev:?}"
    );

    // 2. Session mutation handler: subagent denied; root allowed.
    let (_, sub_mut) = sub_contribs.session_mutations().next().unwrap();
    let (_, root_mut) = root_contribs.session_mutations().next().unwrap();
    let sub_mut_err = sub_mut
        .before_mutation(&mutation, &sub_scope)
        .await
        .unwrap_err();
    assert!(sub_mut_err.message.contains("Subagent"), "{sub_mut_err}");
    assert!(
        root_mut
            .before_mutation(&mutation, &root_scope)
            .await
            .is_ok()
    );

    // 3. Resource discovery hook: subagent denied; root allowed.
    let sub_disc = sub_contribs.resource_discovery_hooks().next().unwrap();
    let root_disc = root_contribs.resource_discovery_hooks().next().unwrap();
    let sub_disc_err = sub_disc.discover(json!({}), &sub_scope).await.unwrap_err();
    assert!(sub_disc_err.message.contains("Subagent"), "{sub_disc_err}");
    let root_disc_val = root_disc.discover(json!({}), &root_scope).await.unwrap();
    assert_eq!(root_disc_val["agent_kind"], "Root");

    // 4. Compaction handler: subagent denied; root allowed.
    let (_, sub_cmp) = sub_contribs.compaction_handler().unwrap();
    let (_, root_cmp) = root_contribs.compaction_handler().unwrap();
    let sub_cmp_err = sub_cmp
        .compact(compact_req.clone(), &sub_scope, &CancellationToken::new())
        .await
        .unwrap_err();
    assert!(sub_cmp_err.message.contains("Subagent"), "{sub_cmp_err}");
    assert!(
        root_cmp
            .compact(compact_req.clone(), &root_scope, &CancellationToken::new())
            .await
            .is_ok()
    );

    // 5. Omitting an extension from scoped leases fails closed instead of
    //    falling back to `active_lease`.
    let caps = std::collections::BTreeSet::from([
        PROVIDER_REGISTER.to_string(),
        HOOK_REGISTER.to_string(),
        SESSION_READ.to_string(),
        COMPACTION_REGISTER.to_string(),
        CAP_PROBE.to_string(),
    ]);
    let loaded = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            7,
            vec![ext_spec],
            caps.clone(),
            router.clone(),
        ))
        .await
        .unwrap();
    let root_claims = loom_ext::abi::CallLeaseClaims {
        extension_id: ext.id.clone(),
        generation: 7,
        session_id: "sess-root".to_string(),
        invocation_id: "inv-root".to_string(),
        operation_id: None,
        scope: root_scope.clone(),
    };
    let root_lease = router
        .leases()
        .mint(root_claims, None, CancellationToken::new());
    let mut gen_leases = std::collections::BTreeMap::new();
    gen_leases.insert(ext.id.clone(), root_lease);
    router.sync_generation(7, std::collections::HashMap::from([(ext.id.clone(), caps)]));
    loaded.set_generation_leases(&gen_leases);

    let omitted = loaded.scoped_contributions(loom_ext::abi::ScopedContributionsRequest::new(
        sub_scope.clone(),
    ));
    let o_provider = omitted.providers().next().unwrap().provider.clone();
    let o_ev = o_provider
        .stream(loom_core::ModelRequest::default())
        .next()
        .await
        .unwrap();
    assert!(
        matches!(o_ev, loom_core::ModelEvent::Error(ref e) if e.message.contains("missing required call lease")),
        "omitted provider must fail closed, got: {o_ev:?}"
    );
    let (_, o_mut) = omitted.session_mutations().next().unwrap();
    assert!(
        o_mut
            .before_mutation(&mutation, &sub_scope)
            .await
            .unwrap_err()
            .message
            .contains("missing required call lease")
    );
    let o_disc = omitted.resource_discovery_hooks().next().unwrap();
    assert!(
        o_disc
            .discover(json!({}), &sub_scope)
            .await
            .unwrap_err()
            .message
            .contains("missing required call lease")
    );
    let (_, o_cmp) = omitted.compaction_handler().unwrap();
    assert!(
        o_cmp
            .compact(compact_req, &sub_scope, &CancellationToken::new())
            .await
            .unwrap_err()
            .message
            .contains("missing required call lease")
    );
}

#[tokio::test]
async fn lease_scoped_wrappers_delegate_all_tool_metadata_and_middleware_retry_flag() {
    use loom_core::{Middleware, MiddlewarePoint, StreamMode};
    use loom_ext::abi::{MIDDLEWARE_REGISTER, MODEL_REQUEST, NamedMiddleware, RuntimeAdapter};

    struct RetryAwareMiddleware {
        allows_retry: bool,
    }

    #[async_trait]
    impl Middleware for RetryAwareMiddleware {
        fn name(&self) -> &str {
            "retry-aware-mw"
        }

        fn stream_mode(&self) -> StreamMode {
            StreamMode::WrapStream
        }

        fn max_next_calls(&self, point: MiddlewarePoint) -> Option<u32> {
            (point == MiddlewarePoint::ModelCall).then_some(4)
        }

        fn allows_retry_attempt_increment(&self) -> bool {
            self.allows_retry
        }
    }

    struct DelegationExt {
        probe: loom_testing::FullMetadataProbeTool,
    }

    impl NativeExtension for DelegationExt {
        fn id(&self) -> &str {
            "ext-delegation"
        }

        fn origin(&self) -> ExtensionOrigin {
            ExtensionOrigin::extension("ext-delegation")
        }

        fn manifest(&self) -> AbiManifest {
            let mut m = AbiManifest::minimal("ext-delegation", "1.0.0");
            m.runtime = Some("native".to_string());
            m.requires = vec![
                TOOL_REGISTER.to_string(),
                MIDDLEWARE_REGISTER.to_string(),
                MODEL_REQUEST.to_string(),
            ];
            m
        }

        fn build_contributions(
            &self,
            _router: Arc<dyn HostServiceRouter>,
        ) -> Result<ExtensionContribution, LoomError> {
            let mut c = ExtensionContribution::new(self.id(), self.origin());
            c.tools.push(ToolContribution::new(
                self.origin(),
                Arc::new(self.probe.clone()),
            ));
            c.middlewares.push(NamedMiddleware::for_points(
                "retry-mw-true",
                [MiddlewarePoint::ModelCall],
                Arc::new(RetryAwareMiddleware { allows_retry: true }),
            ));
            c.middlewares.push(NamedMiddleware::for_points(
                "retry-mw-false",
                [MiddlewarePoint::ModelCall],
                Arc::new(RetryAwareMiddleware {
                    allows_retry: false,
                }),
            ));
            Ok(c)
        }
    }

    let probe = loom_testing::FullMetadataProbeTool::new().with_probe_token(0x1EA5_E001);
    let ext = Arc::new(DelegationExt {
        probe: probe.clone(),
    });
    let adapter = Arc::new(StaticRustAdapter::new());
    adapter.register(ext.clone());
    let caps = std::collections::BTreeSet::from([
        TOOL_REGISTER.to_string(),
        MIDDLEWARE_REGISTER.to_string(),
        MODEL_REQUEST.to_string(),
    ]);
    let router = Arc::new(ScopedServiceRouter::new());
    let ext_spec = ExtensionLoadSpec {
        id: ext.id().to_string(),
        origin: ext.origin(),
        manifest: ext.manifest(),
        root_dir: None,
        config: json!({}),
        consented_capabilities: None,
    };

    let loaded = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            11,
            vec![ext_spec],
            caps,
            router,
        ))
        .await
        .unwrap();
    assert!(
        loaded.load_errors().is_empty(),
        "{:?}",
        loaded.load_errors()
    );
    let scoped = loaded.scoped_contributions(loom_ext::abi::ScopedContributionsRequest::new(
        AbiExecutionScope::root("sess-delegation"),
    ));

    let wrapped_tool = scoped.tools().next().expect("wrapped tool").tool.clone();
    loom_testing::assert_tool_delegates_all(&probe, wrapped_tool.as_ref());

    let mut mws = scoped.middlewares();
    let mw_true = mws.next().expect("retry-mw-true").middleware.clone();
    let mw_false = mws.next().expect("retry-mw-false").middleware.clone();
    assert_eq!(mw_true.name(), "retry-aware-mw");
    assert_eq!(mw_true.stream_mode(), StreamMode::WrapStream);
    assert_eq!(mw_true.max_next_calls(MiddlewarePoint::ModelCall), Some(4));
    assert!(
        mw_true.allows_retry_attempt_increment(),
        "LeaseScopedMiddleware must forward allows_retry_attempt_increment() == true"
    );
    assert!(
        !mw_false.allows_retry_attempt_increment(),
        "LeaseScopedMiddleware must forward allows_retry_attempt_increment() == false"
    );
}
