//! Regression tests for central extension ABI enforcement: data-plane
//! capabilities, point-filtering hook decoration, `StaticRustAdapter`
//! validation, `api_version_range` matching, single-load reload without
//! redundant `preview`, and atomic `invoke_extension_rpc` with call leases.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{
    CancellationToken, ContextTransform, Hook, HookEvent, HookPoint, LoomError, ModelRequest,
    PromptSection, ToolCallPayload, ToolGate, ToolSpec, Verdict,
};
use loom_ext::abi::{
    ABI_API_VERSION, AbiExecutionScope, AbiManifest, AdapterGeneration, AdapterPreview,
    BusEnvelope, CONTEXT_READ, CallLease, ExtensionContribution, ExtensionContributionSet,
    ExtensionLoadError, ExtensionLoadSpec, ExtensionOrigin, HOOK_REGISTER, HookContribution,
    HostServiceRouter, LifecycleEvent, MODEL_REQUEST, PROMPT_MODIFY, RpcMethodContribution,
    RuntimeAdapter, RuntimeSupportMatrix, ServiceCall, ServiceError, ServiceHandler,
    TOOL_INTERCEPT,
};
use loom_ext_host::{
    CompositeExtensionHost, FilteredPointHook, InMemoryExtensionSource, NativeExtension,
    StaticRustAdapter,
};
use serde_json::{Value, json};

struct RecordingHook {
    before_tool_calls: AtomicUsize,
    before_request_calls: AtomicUsize,
    context_calls: AtomicUsize,
    prompt_calls: AtomicUsize,
    event_calls: AtomicUsize,
}

impl RecordingHook {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            before_tool_calls: AtomicUsize::new(0),
            before_request_calls: AtomicUsize::new(0),
            context_calls: AtomicUsize::new(0),
            prompt_calls: AtomicUsize::new(0),
            event_calls: AtomicUsize::new(0),
        })
    }
}

#[async_trait]
impl Hook for RecordingHook {
    async fn transform_context(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _transform: &mut ContextTransform<'_>,
    ) -> Result<(), LoomError> {
        self.context_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn before_provider_request(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _req: &mut ModelRequest,
    ) -> Result<Verdict, LoomError> {
        self.before_request_calls.fetch_add(1, Ordering::SeqCst);
        Ok(Verdict::Deny {
            reason: "should not run when undeclared".to_string(),
        })
    }

    async fn before_tool_call(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _call: &mut ToolCallPayload,
    ) -> Result<ToolGate, LoomError> {
        self.before_tool_calls.fetch_add(1, Ordering::SeqCst);
        Ok(ToolGate::DenyToModel {
            reason: "should not run when undeclared".to_string(),
        })
    }

    async fn on_system_prompt(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _sections: &mut Vec<PromptSection>,
    ) -> Result<(), LoomError> {
        self.prompt_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn has_model_selection_hook(&self, _thinking: bool) -> bool {
        true
    }

    async fn on_event(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _event: &HookEvent,
    ) -> Result<(), LoomError> {
        self.event_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

fn tool_payload() -> ToolCallPayload {
    ToolCallPayload {
        call_id: "c1".to_string(),
        tool_name: "ping".to_string(),
        arguments: json!({}),
        cancel: CancellationToken::new(),
        spec: ToolSpec {
            name: "ping".to_string(),
            description: "ping tool".to_string(),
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
    }
}

struct NativeExt {
    id: String,
    manifest: AbiManifest,
    build: Box<dyn Fn(Arc<dyn HostServiceRouter>) -> ExtensionContribution + Send + Sync>,
}

#[async_trait]
impl NativeExtension for NativeExt {
    fn id(&self) -> &str {
        &self.id
    }

    fn origin(&self) -> ExtensionOrigin {
        ExtensionOrigin::extension(&self.id)
    }

    fn manifest(&self) -> AbiManifest {
        self.manifest.clone()
    }

    fn build_contributions(
        &self,
        router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        Ok((self.build)(router))
    }
}

fn spec_from_manifest(id: &str, manifest: AbiManifest) -> ExtensionLoadSpec {
    ExtensionLoadSpec {
        id: id.to_string(),
        origin: ExtensionOrigin::extension(id),
        manifest,
        root_dir: None,
        config: json!({}),
        consented_capabilities: None,
    }
}

#[tokio::test]
async fn filtered_point_hook_blocks_all_undeclared_methods() {
    let raw = RecordingHook::new();
    let wrapped = FilteredPointHook::new(raw.clone(), BTreeSet::from([HookPoint::TurnEnd]));

    assert!(!wrapped.has_model_selection_hook(false));
    assert!(!wrapped.has_model_selection_hook(true));

    let hook_ctx = loom_core::ReadonlyContext::default();
    assert!(matches!(
        wrapped
            .before_tool_call(&hook_ctx, &mut tool_payload())
            .await
            .unwrap(),
        ToolGate::Allow
    ));
    assert!(matches!(
        wrapped
            .before_provider_request(&hook_ctx, &mut ModelRequest::default())
            .await
            .unwrap(),
        Verdict::Continue
    ));
    let mut sections = Vec::new();
    wrapped
        .on_system_prompt(&hook_ctx, &mut sections)
        .await
        .unwrap();
    wrapped
        .on_event(&hook_ctx, &HookEvent::TurnStart { turn: 1 })
        .await
        .unwrap();

    assert_eq!(raw.before_tool_calls.load(Ordering::SeqCst), 0);
    assert_eq!(raw.before_request_calls.load(Ordering::SeqCst), 0);
    assert_eq!(raw.prompt_calls.load(Ordering::SeqCst), 0);
    assert_eq!(raw.event_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn data_plane_capabilities_are_enforced_across_hook_points() {
    let cases = [
        (HookPoint::ContextTransform, CONTEXT_READ),
        (HookPoint::PromptAssemble, PROMPT_MODIFY),
        (HookPoint::ModelRequest, MODEL_REQUEST),
        (HookPoint::ToolBefore, TOOL_INTERCEPT),
    ];

    for (point, required_cap) in cases {
        let adapter = Arc::new(StaticRustAdapter::new());
        let id = format!("ext-{}", point.as_str().replace('.', "-"));
        let mut manifest = AbiManifest::minimal(&id, "1.0.0");
        manifest.runtime = Some("native".to_string());
        manifest.requires = vec![HOOK_REGISTER.to_string()];
        let hook = RecordingHook::new();
        let ext_id = id.clone();
        adapter.register(Arc::new(NativeExt {
            id: id.clone(),
            manifest: manifest.clone(),
            build: Box::new(move |_| {
                let mut contrib =
                    ExtensionContribution::new(&ext_id, ExtensionOrigin::extension(&ext_id));
                contrib
                    .hooks
                    .push(HookContribution::for_point(point, hook.clone()));
                contrib
            }),
        }));

        let host = CompositeExtensionHost::builder()
            .with_adapter(adapter)
            .with_capabilities([HOOK_REGISTER, required_cap])
            .build();
        let source = InMemoryExtensionSource::new(vec![spec_from_manifest(&id, manifest)]);
        let report = host
            .load(&source, AbiExecutionScope::root("s-dp"))
            .await
            .unwrap();
        assert!(
            report
                .load_errors
                .iter()
                .any(|e| e.extension_id == id && e.message.contains(required_cap)),
            "expected missing `{required_cap}` error for {point:?}, got {:?}",
            report.load_errors
        );
        assert!(host.contributions().hooks().next().is_none());
    }
}

#[tokio::test]
async fn static_adapter_validates_api_version_range_and_capabilities() {
    let adapter = StaticRustAdapter::new();
    let mut compat_manifest = AbiManifest::minimal("ext-range-ok", "1.0.0");
    compat_manifest.runtime = Some("native".to_string());
    compat_manifest.api_version_range = Some(format!(">={ABI_API_VERSION}, <=2"));
    compat_manifest.requires = vec![HOOK_REGISTER.to_string()];
    adapter.register(Arc::new(NativeExt {
        id: "ext-range-ok".to_string(),
        manifest: compat_manifest.clone(),
        build: Box::new(|_| {
            ExtensionContribution::new("ext-range-ok", ExtensionOrigin::extension("ext-range-ok"))
        }),
    }));

    let mut bad_manifest = AbiManifest::minimal("ext-range-bad", "1.0.0");
    bad_manifest.runtime = Some("native".to_string());
    bad_manifest.api_version_range = Some(">=99".to_string());
    adapter.register(Arc::new(NativeExt {
        id: "ext-range-bad".to_string(),
        manifest: bad_manifest.clone(),
        build: Box::new(|_| {
            ExtensionContribution::new("ext-range-bad", ExtensionOrigin::extension("ext-range-bad"))
        }),
    }));

    let router = Arc::new(loom_ext_host::ScopedServiceRouter::new());
    let host_caps = BTreeSet::from([HOOK_REGISTER.to_string()]);
    let generation = adapter
        .load_generation(
            1,
            &[
                spec_from_manifest("ext-range-ok", compat_manifest),
                spec_from_manifest("ext-range-bad", bad_manifest),
            ],
            &host_caps,
            router,
        )
        .await
        .unwrap();
    assert_eq!(generation.contributions().entries.len(), 1);
    assert_eq!(
        generation.contributions().entries[0].extension_id,
        "ext-range-ok"
    );
    assert_eq!(generation.load_errors().len(), 1);
    assert_eq!(generation.load_errors()[0].extension_id, "ext-range-bad");
    assert!(generation.load_errors()[0].message.contains("API"));
}

struct CountingAdapter {
    preview_calls: Arc<AtomicUsize>,
    load_calls: Arc<AtomicUsize>,
    matrix: RuntimeSupportMatrix,
    contribution: ExtensionContribution,
}

struct CountingGeneration {
    generation: u64,
    contributions: ExtensionContributionSet,
}

#[async_trait]
impl AdapterGeneration for CountingGeneration {
    fn generation(&self) -> u64 {
        self.generation
    }

    fn contributions(&self) -> &ExtensionContributionSet {
        &self.contributions
    }

    fn load_errors(&self) -> &[ExtensionLoadError] {
        &[]
    }

    async fn dispatch_lifecycle(
        &self,
        _event: LifecycleEvent,
        _scope: AbiExecutionScope,
    ) -> Result<(), LoomError> {
        Ok(())
    }

    async fn dispatch_bus(&self, _envelope: BusEnvelope) -> Result<(), LoomError> {
        Ok(())
    }

    async fn shutdown(&self, _grace: Duration) -> Result<(), LoomError> {
        Ok(())
    }
}

#[async_trait]
impl RuntimeAdapter for CountingAdapter {
    fn runtime_kind(&self) -> &str {
        "counting"
    }

    fn support_matrix(&self) -> RuntimeSupportMatrix {
        self.matrix.clone()
    }

    async fn preview(
        &self,
        _specs: &[ExtensionLoadSpec],
        _host_capabilities: &BTreeSet<String>,
    ) -> Result<AdapterPreview, LoomError> {
        self.preview_calls.fetch_add(1, Ordering::SeqCst);
        let mut contributions = ExtensionContributionSet::new();
        contributions.push(self.contribution.clone());
        Ok(AdapterPreview {
            contributions,
            load_errors: Vec::new(),
        })
    }

    async fn load_generation(
        &self,
        generation: u64,
        _specs: &[ExtensionLoadSpec],
        _host_capabilities: &BTreeSet<String>,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<Box<dyn AdapterGeneration>, LoomError> {
        self.load_calls.fetch_add(1, Ordering::SeqCst);
        let mut contributions = ExtensionContributionSet::new();
        contributions.push(self.contribution.clone());
        Ok(Box::new(CountingGeneration {
            generation,
            contributions,
        }))
    }

    async fn load_generation_with_leases(
        &self,
        generation: u64,
        specs: &[ExtensionLoadSpec],
        host_capabilities: &BTreeSet<String>,
        router: Arc<dyn HostServiceRouter>,
        _scope: &AbiExecutionScope,
        leases: &BTreeMap<String, CallLease>,
    ) -> Result<Box<dyn AdapterGeneration>, LoomError> {
        for spec in specs {
            assert!(
                leases.contains_key(&spec.id),
                "expected setup lease for {}",
                spec.id
            );
        }
        self.load_generation(generation, specs, host_capabilities, router)
            .await
    }
}

#[tokio::test]
async fn prepare_reload_loads_once_without_redundant_preview_and_enforces_matrix() {
    let preview_calls = Arc::new(AtomicUsize::new(0));
    let load_calls = Arc::new(AtomicUsize::new(0));
    let mut contribution =
        ExtensionContribution::new("ext-once", ExtensionOrigin::extension("ext-once"));
    contribution.hooks.push(HookContribution::for_point(
        HookPoint::TurnEnd,
        RecordingHook::new(),
    ));
    let adapter = Arc::new(CountingAdapter {
        preview_calls: preview_calls.clone(),
        load_calls: load_calls.clone(),
        matrix: RuntimeSupportMatrix {
            supported_hooks: [HookPoint::TurnEnd].into_iter().collect(),
            unsupported_capabilities: [MODEL_REQUEST.to_string()].into_iter().collect(),
            ..RuntimeSupportMatrix::full()
        },
        contribution,
    });

    let host = CompositeExtensionHost::builder()
        .with_adapter(adapter)
        .with_capabilities([HOOK_REGISTER, CONTEXT_READ, MODEL_REQUEST])
        .build();
    let mut manifest = AbiManifest::minimal("ext-once", "1.0.0");
    manifest.runtime = Some("counting".to_string());
    manifest.requires = vec![HOOK_REGISTER.to_string(), CONTEXT_READ.to_string()];
    let source = InMemoryExtensionSource::new(vec![spec_from_manifest("ext-once", manifest)]);
    let prepared = host
        .prepare_reload(&source, &AbiExecutionScope::root("s-once"), None)
        .await
        .unwrap();
    assert_eq!(preview_calls.load(Ordering::SeqCst), 0);
    assert_eq!(load_calls.load(Ordering::SeqCst), 1);
    host.commit_reload(prepared).await.unwrap();

    // Unsupported capability declared in `requires` is rejected before loading.
    let mut unsupported_manifest = AbiManifest::minimal("ext-once", "1.0.0");
    unsupported_manifest.runtime = Some("counting".to_string());
    unsupported_manifest.requires = vec![
        HOOK_REGISTER.to_string(),
        CONTEXT_READ.to_string(),
        MODEL_REQUEST.to_string(),
    ];
    let bad_source =
        InMemoryExtensionSource::new(vec![spec_from_manifest("ext-once", unsupported_manifest)]);
    let report = host
        .load(&bad_source, AbiExecutionScope::root("s-once"))
        .await
        .unwrap();
    assert_eq!(preview_calls.load(Ordering::SeqCst), 0);
    assert_eq!(load_calls.load(Ordering::SeqCst), 1);
    assert!(
        report
            .load_errors
            .iter()
            .any(|e| e.message.contains(MODEL_REQUEST)),
        "expected support-matrix rejection, got {:?}",
        report.load_errors
    );
}

struct EchoService {
    seen_leases: Mutex<Vec<Option<CallLease>>>,
}

#[async_trait]
impl ServiceHandler for EchoService {
    fn service_name(&self) -> &str {
        "echo"
    }

    fn required_capability(&self, _method: &str) -> Option<&str> {
        Some("echo:call")
    }

    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        self.seen_leases.lock().unwrap().push(call.lease);
        Ok(json!({ "ok": true, "params": call.params }))
    }
}

struct NestedRpcHandler {
    router: Arc<dyn HostServiceRouter>,
}

#[async_trait]
impl ServiceHandler for NestedRpcHandler {
    fn service_name(&self) -> &str {
        "ext-rpc"
    }

    fn required_capability(&self, _method: &str) -> Option<&str> {
        None
    }

    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        assert!(call.lease.is_some(), "invoke_extension_rpc must mint lease");
        let nested = ServiceCall {
            extension_id: call.extension_id,
            generation: call.generation,
            scope: call.scope,
            cancel: call.cancel,
            service: "echo".to_string(),
            method: "ping".to_string(),
            params: call.params,
            lease: call.lease,
        };
        self.router.invoke(nested).await
    }
}

#[tokio::test]
async fn invoke_extension_rpc_enforces_capability_and_mints_revocable_lease() {
    let echo = Arc::new(EchoService {
        seen_leases: Mutex::new(Vec::new()),
    });
    let adapter = Arc::new(StaticRustAdapter::new());

    let mut manifest = AbiManifest::minimal("ext-rpc", "1.0.0");
    manifest.runtime = Some("native".to_string());
    manifest.requires = vec!["echo:call".to_string()];
    adapter.register(Arc::new(NativeExt {
        id: "ext-rpc".to_string(),
        manifest: manifest.clone(),
        build: Box::new(|router| {
            let mut contrib =
                ExtensionContribution::new("ext-rpc", ExtensionOrigin::extension("ext-rpc"));
            let handler = Arc::new(NestedRpcHandler { router });
            contrib.rpc_methods.push(RpcMethodContribution::new(
                "ext-rpc",
                "allowed",
                Some("echo:call".to_string()),
                handler.clone(),
            ));
            contrib.rpc_methods.push(RpcMethodContribution::new(
                "ext-rpc",
                "denied",
                Some("admin:secret".to_string()),
                handler,
            ));
            contrib
        }),
    }));

    let host = CompositeExtensionHost::builder()
        .with_adapter(adapter)
        .with_service(echo.clone())
        .with_capability("echo:call")
        .build();
    assert!(host.router().requires_call_leases());

    let source = InMemoryExtensionSource::new(vec![spec_from_manifest("ext-rpc", manifest)]);
    host.load(&source, AbiExecutionScope::root("s-rpc"))
        .await
        .unwrap();

    // Missing required capability fails closed before invoking handler.
    let denied = host
        .invoke_extension_rpc(
            "ext/ext-rpc/denied",
            json!({}),
            AbiExecutionScope::root("s-rpc"),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        denied,
        ServiceError::CapabilityDenied { capability } if capability == "admin:secret"
    ));

    // Allowed method receives a live lease that authorizes nested router call
    // and is revoked immediately once `invoke_extension_rpc` returns.
    let ok = host
        .invoke_extension_rpc(
            "ext/ext-rpc/allowed",
            json!({ "n": 7 }),
            AbiExecutionScope::root("s-rpc"),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(ok, json!({ "ok": true, "params": { "n": 7 } }));

    let minted = echo
        .seen_leases
        .lock()
        .unwrap()
        .pop()
        .flatten()
        .expect("nested service must observe call lease");
    let reused = host
        .router()
        .invoke(
            ServiceCall::new(
                "ext-rpc",
                host.current_generation(),
                AbiExecutionScope::root("s-rpc"),
                CancellationToken::new(),
                "echo",
                "ping",
                json!({}),
            )
            .with_lease(minted),
        )
        .await
        .unwrap_err();
    assert!(matches!(reused, ServiceError::LeaseInvalid { .. }));

    // Missing lease is rejected in production CompositeExtensionHost.
    let missing = host
        .router()
        .invoke(ServiceCall::new(
            "ext-rpc",
            host.current_generation(),
            AbiExecutionScope::root("s-rpc"),
            CancellationToken::new(),
            "echo",
            "ping",
            json!({}),
        ))
        .await
        .unwrap_err();
    assert!(matches!(missing, ServiceError::LeaseInvalid { .. }));
}

#[tokio::test]
async fn mcp_server_contribution_requires_mcp_register_capability() {
    let mut denied_manifest = AbiManifest::minimal("mcp-denied", "1.0.0");
    denied_manifest.runtime = Some("native".to_string());
    let mut allowed_manifest = AbiManifest::minimal("mcp-allowed", "1.0.0");
    allowed_manifest.runtime = Some("native".to_string());
    allowed_manifest.requires = vec![loom_ext::abi::MCP_REGISTER.to_string()];

    let adapter = Arc::new(StaticRustAdapter::new());
    adapter.register(Arc::new(NativeExt {
        id: "mcp-denied".to_string(),
        manifest: denied_manifest.clone(),
        build: Box::new(|_| {
            let mut c =
                ExtensionContribution::new("mcp-denied", ExtensionOrigin::extension("mcp-denied"));
            c.mcp_servers
                .push(loom_ext::abi::McpServerContribution::new(
                    "srv",
                    json!({ "command": "echo" }),
                ));
            c
        }),
    }));
    adapter.register(Arc::new(NativeExt {
        id: "mcp-allowed".to_string(),
        manifest: allowed_manifest.clone(),
        build: Box::new(|_| {
            let mut c = ExtensionContribution::new(
                "mcp-allowed",
                ExtensionOrigin::extension("mcp-allowed"),
            );
            c.mcp_servers
                .push(loom_ext::abi::McpServerContribution::new(
                    "srv",
                    json!({ "command": "echo" }),
                ));
            c
        }),
    }));

    let host = CompositeExtensionHost::builder()
        .with_adapter(adapter)
        .with_capability(loom_ext::abi::MCP_REGISTER)
        .build();
    let source = InMemoryExtensionSource::new(vec![
        spec_from_manifest("mcp-denied", denied_manifest),
        spec_from_manifest("mcp-allowed", allowed_manifest),
    ]);
    let report = host
        .load(&source, AbiExecutionScope::root("s-mcp"))
        .await
        .unwrap();
    assert!(
        report.load_errors.iter().any(|e| {
            e.extension_id == "mcp-denied" && e.message.contains(loom_ext::abi::MCP_REGISTER)
        }),
        "{:?}",
        report.load_errors
    );
    let contributions = host.contributions();
    let entries: Vec<_> = contributions.mcp_servers().collect();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].0, "mcp-allowed");
    assert_eq!(entries[0].2.name, "srv");
}

#[tokio::test]
async fn invoke_extension_rpc_enforces_scope_policy_for_subagent_scope() {
    let echo = Arc::new(EchoService {
        seen_leases: Mutex::new(Vec::new()),
    });
    let adapter = Arc::new(StaticRustAdapter::new());

    let mut manifest = AbiManifest::minimal("ext-rpc", "1.0.0");
    manifest.runtime = Some("native".to_string());
    manifest.requires = vec!["echo:call".to_string()];
    adapter.register(Arc::new(NativeExt {
        id: "ext-rpc".to_string(),
        manifest: manifest.clone(),
        build: Box::new(|router| {
            let mut contrib =
                ExtensionContribution::new("ext-rpc", ExtensionOrigin::extension("ext-rpc"));
            let handler = Arc::new(NestedRpcHandler { router });
            contrib.rpc_methods.push(RpcMethodContribution::new(
                "ext-rpc",
                "restricted",
                Some("echo:call".to_string()),
                handler,
            ));
            contrib
        }),
    }));

    let router = Arc::new(loom_ext_host::ScopedServiceRouter::new());
    router.set_scope_policy_resolver(Arc::new(|scope| match scope.agent_kind {
        loom_ext::abi::AgentKind::Root => loom_ext::abi::ScopePolicy::root_unrestricted(),
        _ => loom_ext::abi::ScopePolicy::subagent_default().deny("echo:call"),
    }));
    let host = CompositeExtensionHost::builder()
        .with_adapter(adapter)
        .with_router(router)
        .with_service(echo)
        .with_capability("echo:call")
        .build();

    let source = InMemoryExtensionSource::new(vec![spec_from_manifest("ext-rpc", manifest)]);
    host.load(&source, AbiExecutionScope::root("s-rpc"))
        .await
        .unwrap();

    let root_scope = AbiExecutionScope::root("s-rpc");
    let denied = host
        .invoke_extension_rpc(
            "ext/ext-rpc/restricted",
            json!({}),
            AbiExecutionScope::child(&root_scope, "s-child"),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        denied,
        ServiceError::ScopeDenied { capability, .. } if capability == "echo:call"
    ));

    let ok = host
        .invoke_extension_rpc(
            "ext/ext-rpc/restricted",
            json!({ "ok": 1 }),
            AbiExecutionScope::root("s-rpc"),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(ok, json!({ "ok": true, "params": { "ok": 1 } }));
}

#[tokio::test]
async fn hook_contribution_for_point_and_for_points_have_no_single_point_notify_cliff() {
    use loom_core::{HookRegistry, TurnEndAction};

    struct DualObserver {
        turn_end_events: AtomicUsize,
        prompt_events: AtomicUsize,
        turn_end_actions: AtomicUsize,
        prompt_actions: AtomicUsize,
    }

    impl DualObserver {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                turn_end_events: AtomicUsize::new(0),
                prompt_events: AtomicUsize::new(0),
                turn_end_actions: AtomicUsize::new(0),
                prompt_actions: AtomicUsize::new(0),
            })
        }
    }

    #[async_trait]
    impl Hook for DualObserver {
        async fn on_turn_end(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            _turn: usize,
            _continuation_active: bool,
        ) -> Result<TurnEndAction, LoomError> {
            self.turn_end_actions.fetch_add(1, Ordering::SeqCst);
            Ok(TurnEndAction::default())
        }

        async fn on_system_prompt(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            _sections: &mut Vec<loom_core::PromptSection>,
        ) -> Result<(), LoomError> {
            self.prompt_actions.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn on_event(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            event: &HookEvent,
        ) -> Result<(), LoomError> {
            match event {
                HookEvent::TurnEnd { .. } => {
                    self.turn_end_events.fetch_add(1, Ordering::SeqCst);
                }
                HookEvent::SystemPromptAssembled { .. } => {
                    self.prompt_events.fetch_add(1, Ordering::SeqCst);
                }
                _ => {}
            }
            Ok(())
        }
    }

    // 1. `for_point`, 1-element `for_points`, and 2-element `for_points` must all
    // deliver `TurnEnd` and `SystemPromptAssembled` notifications identically.
    for (point, event) in [
        (HookPoint::TurnEnd, HookEvent::TurnEnd { turn: 1 }),
        (
            HookPoint::PromptAssemble,
            HookEvent::SystemPromptAssembled { prompt: "p".into() },
        ),
    ] {
        let single = DualObserver::new();
        let vec_one = DualObserver::new();
        let vec_two = DualObserver::new();

        let mut contrib =
            ExtensionContribution::new("ext-parity", ExtensionOrigin::extension("ext-parity"));
        contrib
            .hooks
            .push(HookContribution::for_point(point, single.clone()));
        contrib
            .hooks
            .push(HookContribution::for_points([point], vec_one.clone()));
        contrib.hooks.push(HookContribution::for_points(
            [HookPoint::TurnStart, point],
            vec_two.clone(),
        ));
        loom_ext_host::wrap_contribution_hooks(&mut contrib);

        let mut registry = HookRegistry::new();
        for h in &contrib.hooks {
            registry.add_with_registration(Arc::clone(&h.hook), h.registration.clone());
        }
        registry.emit(&event).await.unwrap();

        let count = |obs: &Arc<DualObserver>| match point {
            HookPoint::TurnEnd => obs.turn_end_events.load(Ordering::SeqCst),
            HookPoint::PromptAssemble => obs.prompt_events.load(Ordering::SeqCst),
            _ => unreachable!(),
        };
        assert_eq!(
            count(&single),
            1,
            "for_point({point:?}) must deliver notify"
        );
        assert_eq!(
            count(&vec_one),
            1,
            "for_points([{point:?}]) must match for_point"
        );
        assert_eq!(
            count(&vec_two),
            1,
            "for_points([TurnStart, {point:?}]) must match single-point registration"
        );
    }

    // 2. `for_notify_point` pins strictly to `on_event` (never invokes typed transform
    // methods or consumes `once` on them).
    let notify_turn_end = DualObserver::new();
    let notify_prompt = DualObserver::new();
    let mut contrib =
        ExtensionContribution::new("ext-notify", ExtensionOrigin::extension("ext-notify"));
    let mut turn_end_c =
        HookContribution::for_notify_point(HookPoint::TurnEnd, notify_turn_end.clone());
    turn_end_c.registration.once = true;
    let mut prompt_c =
        HookContribution::for_notify_point(HookPoint::PromptAssemble, notify_prompt.clone());
    prompt_c.registration.once = true;
    contrib.hooks.push(turn_end_c);
    contrib.hooks.push(prompt_c);
    loom_ext_host::wrap_contribution_hooks(&mut contrib);

    let mut registry = HookRegistry::new();
    for h in &contrib.hooks {
        registry.add_with_registration(Arc::clone(&h.hook), h.registration.clone());
    }

    // Typed calls must neither run nor burn `once` on notify-only contributions.
    registry.on_turn_end(1, false).await.unwrap();
    let mut sections = Vec::new();
    registry.on_system_prompt(&mut sections).await.unwrap();
    assert_eq!(notify_turn_end.turn_end_actions.load(Ordering::SeqCst), 0);
    assert_eq!(notify_prompt.prompt_actions.load(Ordering::SeqCst), 0);

    // Notify events deliver once each.
    registry
        .emit(&HookEvent::TurnEnd { turn: 1 })
        .await
        .unwrap();
    registry
        .emit(&HookEvent::TurnEnd { turn: 2 })
        .await
        .unwrap();
    registry
        .emit(&HookEvent::SystemPromptAssembled { prompt: "p".into() })
        .await
        .unwrap();
    registry
        .emit(&HookEvent::SystemPromptAssembled { prompt: "p".into() })
        .await
        .unwrap();
    assert_eq!(notify_turn_end.turn_end_events.load(Ordering::SeqCst), 1);
    assert_eq!(notify_prompt.prompt_events.load(Ordering::SeqCst), 1);
}
