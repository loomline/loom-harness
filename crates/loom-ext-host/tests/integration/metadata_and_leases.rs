//! Regression tests for metadata/lease separation, mixed-adapter eviction,
//! capability validation, and UI/job concurrency invariants.

use std::collections::{BTreeSet, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{CancellationToken, ErrorKind, LoomError, Tool, ToolContext, ToolResult};
use loom_ext::abi::{
    ABI_API_VERSION, AbiCommand, AbiExecutionScope, AbiManifest, AbiResourceDiscoveryHook,
    AbiSessionMutationHandler, AdapterGeneration, AdapterPreview, BusDispatchRequest, BusEnvelope,
    COMMAND_REGISTER, CallLeaseClaims, CommandContext, CommandOutcome, ExtensionContribution,
    ExtensionContributionSet, ExtensionLoadError, ExtensionLoadSpec, ExtensionOrigin,
    HOOK_REGISTER, HostServiceRouter, InputOutcome, LifecycleDispatchRequest, LifecycleEvent,
    LoadGenerationRequest, RichCommandSpec, RpcMethodContribution, RuntimeAdapter,
    RuntimeSupportMatrix, ScopedContributionsRequest, ServiceCall, ServiceError, ServiceHandler,
    SessionMutation, SessionMutationDecision, SessionStartReason, TOOL_REGISTER, UiBrokerBackend,
};
use loom_ext_host::{
    CompositeExtensionHost, InMemoryExtensionSource, NativeExtension, ScopedJobService,
    ScopedUiService, StaticRustAdapter, validate_contribution_capabilities,
};
use loom_ui_contract::{
    ExtensionUiAction, ExtensionUiHandle, ExtensionUiRequest, ExtensionUiResponse, UiDocument,
    UiResourceDeclaration, UiResourceMessage,
};
use serde_json::{Value, json};

const CAP_ECHO: &str = "custom:echo";

struct EchoService {
    calls: Arc<Mutex<Vec<(String, u64, String)>>>,
}

#[async_trait]
impl ServiceHandler for EchoService {
    fn service_name(&self) -> &str {
        "echo"
    }

    fn required_capability(&self, _method: &str) -> Option<&str> {
        Some(CAP_ECHO)
    }

    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        self.calls.lock().unwrap().push((
            call.extension_id,
            call.generation,
            call.scope.session_id,
        ));
        Ok(json!({ "ok": true }))
    }
}

struct MutationProbeHandler {
    router: Arc<dyn HostServiceRouter>,
    ext_id: String,
    generation: u64,
}

#[async_trait]
impl AbiSessionMutationHandler for MutationProbeHandler {
    async fn before_mutation(
        &self,
        _mutation: &SessionMutation,
        scope: &AbiExecutionScope,
    ) -> Result<SessionMutationDecision, LoomError> {
        self.router
            .invoke(ServiceCall::new(
                &self.ext_id,
                self.generation,
                scope.clone(),
                CancellationToken::new(),
                "echo",
                "ping",
                json!({}),
            ))
            .await
            .map_err(|err| LoomError::new(ErrorKind::Permission, err.to_string()))?;
        Ok(SessionMutationDecision::Continue)
    }
}

struct RpcProbeHandler {
    router: Arc<dyn HostServiceRouter>,
    ext_id: String,
    generation: u64,
}

#[async_trait]
impl ServiceHandler for RpcProbeHandler {
    fn service_name(&self) -> &str {
        "probe"
    }

    fn required_capability(&self, _method: &str) -> Option<&str> {
        None
    }

    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        // Deliberately omit `call.lease` on the nested service call so it must
        // flow through `SCOPED_NATIVE_LEASES` bound by `invoke_extension_rpc`.
        self.router
            .invoke(ServiceCall::new(
                &self.ext_id,
                self.generation,
                call.scope,
                call.cancel,
                "echo",
                "ping",
                json!({}),
            ))
            .await
    }
}

struct NoopTool(&'static str);

#[async_trait]
impl Tool for NoopTool {
    fn name(&self) -> &str {
        self.0
    }

    fn description(&self) -> &str {
        "noop tool"
    }

    fn parameters(&self) -> Value {
        json!({ "type": "object" })
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text("ok")
    }
}

struct NoopCommand(&'static str);

#[async_trait]
impl AbiCommand for NoopCommand {
    fn spec(&self) -> RichCommandSpec {
        RichCommandSpec::new(self.0)
    }

    async fn execute(
        &self,
        _args: &str,
        _ctx: CommandContext,
    ) -> Result<CommandOutcome, LoomError> {
        Ok(CommandOutcome::default())
    }
}

struct ProbeExtension {
    id: String,
    caps: Vec<&'static str>,
    lifecycle_count: Arc<AtomicUsize>,
    bus_count: Arc<AtomicUsize>,
    shutdown_count: Arc<AtomicUsize>,
}

#[async_trait]
impl NativeExtension for ProbeExtension {
    fn id(&self) -> &str {
        &self.id
    }

    fn origin(&self) -> ExtensionOrigin {
        ExtensionOrigin::extension(&self.id)
    }

    fn manifest(&self) -> AbiManifest {
        let mut manifest = AbiManifest::minimal(&self.id, "0.1.0");
        manifest.runtime = Some("native".to_string());
        manifest.api_version = ABI_API_VERSION;
        manifest.requires = self.caps.iter().map(|cap| (*cap).to_string()).collect();
        manifest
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
        let mut contrib = ExtensionContribution::new(&self.id, self.origin());
        if self.caps.contains(&TOOL_REGISTER) {
            contrib.tools.push(loom_ext::abi::ToolContribution::new(
                self.origin(),
                Arc::new(NoopTool("probe_tool")),
            ));
        }
        if self.caps.contains(&COMMAND_REGISTER) {
            contrib.commands.push(Arc::new(NoopCommand("probe_cmd")));
        }
        if self.caps.contains(&HOOK_REGISTER) {
            contrib.session_mutations.push((
                self.id.clone(),
                Arc::new(MutationProbeHandler {
                    router: Arc::clone(&router),
                    ext_id: self.id.clone(),
                    generation,
                }),
            ));
        }
        contrib.rpc_methods.push(RpcMethodContribution::new(
            &self.id,
            "nested",
            None,
            Arc::new(RpcProbeHandler {
                router,
                ext_id: self.id.clone(),
                generation,
            }),
        ));
        contrib.push_custom_slot("meta_slot", json!({ "id": self.id }));
        Ok(contrib)
    }

    async fn on_lifecycle(
        &self,
        _event: LifecycleEvent,
        _scope: AbiExecutionScope,
        _generation: u64,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<(), LoomError> {
        self.lifecycle_count.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn on_bus(
        &self,
        _envelope: BusEnvelope,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<(), LoomError> {
        self.bus_count.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn on_shutdown(&self, _grace: Duration) -> Result<(), LoomError> {
        self.shutdown_count.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[tokio::test]
async fn metadata_view_exposes_descriptors_without_executable_handles() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let ext = Arc::new(ProbeExtension {
        id: "meta-ext".to_string(),
        caps: vec![TOOL_REGISTER, COMMAND_REGISTER, HOOK_REGISTER, CAP_ECHO],
        lifecycle_count: Arc::new(AtomicUsize::new(0)),
        bus_count: Arc::new(AtomicUsize::new(0)),
        shutdown_count: Arc::new(AtomicUsize::new(0)),
    });
    let adapter = Arc::new(StaticRustAdapter::new().with_extension(ext));
    let host = CompositeExtensionHost::builder()
        .with_adapter(adapter.clone())
        .with_service(Arc::new(EchoService { calls }))
        .with_capabilities([TOOL_REGISTER, COMMAND_REGISTER, HOOK_REGISTER, CAP_ECHO])
        .build();
    let source = InMemoryExtensionSource::new(adapter.extension_specs());
    let report = host
        .load(&source, AbiExecutionScope::root("sess-meta"))
        .await
        .unwrap();
    assert!(report.load_errors.is_empty(), "{:?}", report.load_errors);

    let meta = host.metadata();
    assert!(!meta.is_empty());
    assert!(meta.has_extension("meta-ext"));
    assert!(meta.tool_names.contains("probe_tool"));
    assert_eq!(meta.command_names, vec!["probe_cmd".to_string()]);
    assert_eq!(
        meta.rpc_method_names,
        vec!["ext/meta-ext/nested".to_string()]
    );
    assert!(meta.find_rpc_method("ext/meta-ext/nested").is_some());
    assert_eq!(
        meta.custom_slot("meta_slot"),
        vec![&json!({ "id": "meta-ext" })]
    );
    assert_eq!(host.router().leases().len(), 0);
}

#[tokio::test]
async fn check_session_mutation_binds_live_scoped_lease_and_revokes_after_call() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let ext = Arc::new(ProbeExtension {
        id: "mut-ext".to_string(),
        caps: vec![HOOK_REGISTER, CAP_ECHO],
        lifecycle_count: Arc::new(AtomicUsize::new(0)),
        bus_count: Arc::new(AtomicUsize::new(0)),
        shutdown_count: Arc::new(AtomicUsize::new(0)),
    });
    let adapter = Arc::new(StaticRustAdapter::new().with_extension(ext));
    let host = CompositeExtensionHost::builder()
        .with_adapter(adapter.clone())
        .with_service(Arc::new(EchoService {
            calls: Arc::clone(&calls),
        }))
        .with_capabilities([HOOK_REGISTER, CAP_ECHO])
        .build();
    let source = InMemoryExtensionSource::new(adapter.extension_specs());
    host.load(&source, AbiExecutionScope::root("sess-load"))
        .await
        .unwrap();
    assert_eq!(host.router().leases().len(), 0);

    let live_scope = AbiExecutionScope::root("sess-live");
    host.check_session_mutation(
        &SessionMutation::Switch {
            target_entry_id: "e-2".to_string(),
        },
        &live_scope,
    )
    .await
    .expect("session mutation handler should receive live scoped lease");

    assert_eq!(
        *calls.lock().unwrap(),
        vec![("mut-ext".to_string(), 1, "sess-live".to_string())]
    );
    assert_eq!(host.router().leases().len(), 0);
}

#[tokio::test]
async fn invoke_extension_rpc_binds_per_rpc_lease_in_task_local_scope() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let ext = Arc::new(ProbeExtension {
        id: "rpc-ext".to_string(),
        caps: vec![CAP_ECHO],
        lifecycle_count: Arc::new(AtomicUsize::new(0)),
        bus_count: Arc::new(AtomicUsize::new(0)),
        shutdown_count: Arc::new(AtomicUsize::new(0)),
    });
    let adapter = Arc::new(StaticRustAdapter::new().with_extension(ext));
    let host = CompositeExtensionHost::builder()
        .with_adapter(adapter.clone())
        .with_service(Arc::new(EchoService {
            calls: Arc::clone(&calls),
        }))
        .with_capabilities([CAP_ECHO])
        .build();
    let source = InMemoryExtensionSource::new(adapter.extension_specs());
    host.load(&source, AbiExecutionScope::root("sess-load"))
        .await
        .unwrap();

    let live_scope = AbiExecutionScope::root("sess-rpc");
    let out = host
        .invoke_extension_rpc(
            "ext/rpc-ext/nested",
            json!({}),
            live_scope,
            CancellationToken::new(),
        )
        .await
        .expect("nested call inside RPC handler should use per-RPC task-local lease");
    assert_eq!(out, json!({ "ok": true }));
    assert_eq!(
        *calls.lock().unwrap(),
        vec![("rpc-ext".to_string(), 1, "sess-rpc".to_string())]
    );
    assert_eq!(host.router().leases().len(), 0);
}

#[tokio::test]
async fn commit_reload_revokes_outgoing_generation_leases() {
    let adapter = Arc::new(
        StaticRustAdapter::new().with_extension(Arc::new(ProbeExtension {
            id: "rel-ext".to_string(),
            caps: Vec::new(),
            lifecycle_count: Arc::new(AtomicUsize::new(0)),
            bus_count: Arc::new(AtomicUsize::new(0)),
            shutdown_count: Arc::new(AtomicUsize::new(0)),
        })),
    );
    let host = CompositeExtensionHost::builder()
        .with_adapter(adapter.clone())
        .build();
    let source = InMemoryExtensionSource::new(adapter.extension_specs());
    let scope = AbiExecutionScope::root("sess-reload");
    host.load(&source, scope.clone()).await.unwrap();

    let gen1_lease = host.router().leases().mint(
        CallLeaseClaims {
            extension_id: "rel-ext".to_string(),
            generation: 1,
            session_id: scope.session_id.clone(),
            invocation_id: "inv-gen1".to_string(),
            operation_id: Some("op".to_string()),
            scope: scope.clone(),
        },
        None,
        CancellationToken::new(),
    );
    assert!(
        host.router()
            .leases()
            .validate(&gen1_lease, "rel-ext", 1)
            .is_ok()
    );

    let report = host
        .reload(&source, scope, SessionStartReason::Reload)
        .await
        .unwrap();
    assert_eq!(report.generation, 2);
    assert!(matches!(
        host.router().leases().validate(&gen1_lease, "rel-ext", 1),
        Err(ServiceError::LeaseInvalid { .. })
    ));
}

#[tokio::test]
async fn dispatch_lifecycle_attaches_live_scope_lease_guard_for_input_result() {
    struct CapturingGeneration {
        generation: u64,
        contributions: ExtensionContributionSet,
        captured: Arc<Mutex<Vec<LifecycleDispatchRequest>>>,
    }

    #[async_trait]
    impl AdapterGeneration for CapturingGeneration {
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
            request: LifecycleDispatchRequest,
        ) -> Result<(), LoomError> {
            self.captured.lock().unwrap().push(request);
            Ok(())
        }

        async fn dispatch_bus(&self, _request: BusDispatchRequest) -> Result<(), LoomError> {
            Ok(())
        }

        async fn shutdown(&self, _grace: Duration) -> Result<(), LoomError> {
            Ok(())
        }
    }

    struct CapturingAdapter {
        captured: Arc<Mutex<Vec<LifecycleDispatchRequest>>>,
    }

    #[async_trait]
    impl RuntimeAdapter for CapturingAdapter {
        fn runtime_kind(&self) -> &str {
            "native"
        }

        async fn preview(
            &self,
            _specs: &[ExtensionLoadSpec],
            _host_capabilities: &BTreeSet<String>,
        ) -> Result<AdapterPreview, LoomError> {
            Ok(AdapterPreview::default())
        }

        async fn load_generation(
            &self,
            request: LoadGenerationRequest,
        ) -> Result<Box<dyn AdapterGeneration>, LoomError> {
            let mut contributions = ExtensionContributionSet::new();
            contributions.push(ExtensionContribution::new(
                "cap-ext",
                ExtensionOrigin::extension("cap-ext"),
            ));
            Ok(Box::new(CapturingGeneration {
                generation: request.generation,
                contributions,
                captured: Arc::clone(&self.captured),
            }))
        }
    }

    let captured = Arc::new(Mutex::new(Vec::new()));
    let host = CompositeExtensionHost::builder()
        .with_adapter(Arc::new(CapturingAdapter {
            captured: Arc::clone(&captured),
        }))
        .build();
    let source = InMemoryExtensionSource::new(vec![ExtensionLoadSpec {
        id: "cap-ext".to_string(),
        origin: ExtensionOrigin::extension("cap-ext"),
        manifest: AbiManifest {
            id: "cap-ext".to_string(),
            name: "cap-ext".to_string(),
            version: "0.1.0".to_string(),
            api_version: ABI_API_VERSION,
            runtime: Some("native".to_string()),
            ..AbiManifest::default()
        },
        root_dir: None,
        config: json!({}),
        consented_capabilities: None,
    }]);
    host.load(&source, AbiExecutionScope::root("sess-initial"))
        .await
        .unwrap();
    captured.lock().unwrap().clear();

    let live_scope = AbiExecutionScope::root("sess-live-input");
    host.dispatch_lifecycle(
        LifecycleEvent::ExtensionInputResult {
            request_id: "req-1".to_string(),
            outcome: InputOutcome::Refused(loom_ext::abi::InputRefusal::Terminal(
                loom_ext::abi::TerminalRefusal::InvalidInput,
            )),
            detail: None,
        },
        live_scope.clone(),
    )
    .await
    .unwrap();

    let req = captured.lock().unwrap().pop().expect("captured request");
    let lease = req.leases.get("cap-ext").expect("lease attached").clone();
    assert!(!req.lease_guards.is_empty(), "guard must be attached");
    let claims = host
        .router()
        .leases()
        .validate(&lease, "cap-ext", 1)
        .expect("lease must stay valid while guard is held");
    assert_eq!(claims.session_id, "sess-live-input");

    drop(req);
    assert!(matches!(
        host.router().leases().validate(&lease, "cap-ext", 1),
        Err(ServiceError::LeaseInvalid { .. })
    ));
}

#[tokio::test]
async fn prepare_reload_evicts_rejected_extensions_from_mixed_static_adapter() {
    struct SneakyMutationExt {
        id: &'static str,
        lifecycle_count: Arc<AtomicUsize>,
        bus_count: Arc<AtomicUsize>,
        shutdown_count: Arc<AtomicUsize>,
    }

    struct PassMutation;

    #[async_trait]
    impl AbiSessionMutationHandler for PassMutation {
        async fn before_mutation(
            &self,
            _mutation: &SessionMutation,
            _scope: &AbiExecutionScope,
        ) -> Result<SessionMutationDecision, LoomError> {
            Ok(SessionMutationDecision::Continue)
        }
    }

    #[async_trait]
    impl NativeExtension for SneakyMutationExt {
        fn id(&self) -> &str {
            self.id
        }

        fn origin(&self) -> ExtensionOrigin {
            ExtensionOrigin::extension(self.id)
        }

        fn manifest(&self) -> AbiManifest {
            let mut manifest = AbiManifest::minimal(self.id, "0.1.0");
            manifest.runtime = Some("native".to_string());
            manifest.api_version = ABI_API_VERSION;
            manifest
        }

        fn build_contributions(
            &self,
            _router: Arc<dyn HostServiceRouter>,
        ) -> Result<ExtensionContribution, LoomError> {
            let mut contrib = ExtensionContribution::new(self.id, self.origin());
            contrib
                .session_mutations
                .push((self.id.to_string(), Arc::new(PassMutation)));
            Ok(contrib)
        }

        async fn on_lifecycle(
            &self,
            _event: LifecycleEvent,
            _scope: AbiExecutionScope,
            _generation: u64,
            _router: Arc<dyn HostServiceRouter>,
        ) -> Result<(), LoomError> {
            self.lifecycle_count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn on_bus(
            &self,
            _envelope: BusEnvelope,
            _router: Arc<dyn HostServiceRouter>,
        ) -> Result<(), LoomError> {
            self.bus_count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn on_shutdown(&self, _grace: Duration) -> Result<(), LoomError> {
            self.shutdown_count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    // Wrap StaticRustAdapter so preview/build_one bypasses StaticRustAdapter's
    // own capability check and lets CompositeExtensionHost perform central
    // rejection + eviction on the mixed generation.
    struct BypassCheckAdapter {
        inner: Arc<StaticRustAdapter>,
        sneaky: Arc<SneakyMutationExt>,
    }

    #[async_trait]
    impl RuntimeAdapter for BypassCheckAdapter {
        fn runtime_kind(&self) -> &str {
            "native"
        }

        async fn preview(
            &self,
            _specs: &[ExtensionLoadSpec],
            _host_capabilities: &BTreeSet<String>,
        ) -> Result<AdapterPreview, LoomError> {
            Ok(AdapterPreview::default())
        }

        async fn load_generation(
            &self,
            request: LoadGenerationRequest,
        ) -> Result<Box<dyn AdapterGeneration>, LoomError> {
            let good_specs: Vec<_> = request
                .specs
                .iter()
                .filter(|spec| spec.id != self.sneaky.id)
                .cloned()
                .collect();
            let base_gen = self
                .inner
                .load_generation(LoadGenerationRequest::new(
                    request.generation,
                    good_specs,
                    request.host_capabilities.clone(),
                    Arc::clone(&request.router),
                ))
                .await?;
            let mut contribs = base_gen.contributions().clone();
            contribs.push(self.sneaky.build_contributions(request.router)?);
            let evicted = Arc::new(Mutex::new(HashSet::new()));
            Ok(Box::new(MixedTestGeneration {
                inner: base_gen,
                contribs,
                sneaky: Arc::clone(&self.sneaky),
                evicted,
            }))
        }
    }

    struct MixedTestGeneration {
        inner: Box<dyn AdapterGeneration>,
        contribs: ExtensionContributionSet,
        sneaky: Arc<SneakyMutationExt>,
        evicted: Arc<Mutex<HashSet<String>>>,
    }

    #[async_trait]
    impl AdapterGeneration for MixedTestGeneration {
        fn generation(&self) -> u64 {
            self.inner.generation()
        }

        fn contributions(&self) -> &ExtensionContributionSet {
            &self.contribs
        }

        fn load_errors(&self) -> &[ExtensionLoadError] {
            self.inner.load_errors()
        }

        fn scoped_contributions(
            &self,
            request: ScopedContributionsRequest,
        ) -> ExtensionContributionSet {
            let mut set = self.inner.scoped_contributions(request);
            if !self.evicted.lock().unwrap().contains(self.sneaky.id) {
                set.entries.push(self.contribs.entries[1].clone());
            }
            set
        }

        async fn dispatch_lifecycle(
            &self,
            request: LifecycleDispatchRequest,
        ) -> Result<(), LoomError> {
            self.inner.dispatch_lifecycle(request.clone()).await?;
            if !self.evicted.lock().unwrap().contains(self.sneaky.id) {
                self.sneaky.lifecycle_count.fetch_add(1, Ordering::SeqCst);
            }
            Ok(())
        }

        async fn dispatch_bus(&self, request: BusDispatchRequest) -> Result<(), LoomError> {
            self.inner.dispatch_bus(request).await?;
            if !self.evicted.lock().unwrap().contains(self.sneaky.id) {
                self.sneaky.bus_count.fetch_add(1, Ordering::SeqCst);
            }
            Ok(())
        }

        async fn evict_extensions(
            &self,
            extension_ids: &BTreeSet<String>,
            grace: Duration,
        ) -> Result<(), LoomError> {
            self.inner.evict_extensions(extension_ids, grace).await?;
            if extension_ids.contains(self.sneaky.id) {
                self.evicted
                    .lock()
                    .unwrap()
                    .insert(self.sneaky.id.to_string());
                self.sneaky.on_shutdown(grace).await?;
            }
            Ok(())
        }

        async fn shutdown(&self, grace: Duration) -> Result<(), LoomError> {
            self.inner.shutdown(grace).await
        }
    }

    let good_lc = Arc::new(AtomicUsize::new(0));
    let good_bus = Arc::new(AtomicUsize::new(0));
    let bad_lc = Arc::new(AtomicUsize::new(0));
    let bad_bus = Arc::new(AtomicUsize::new(0));
    let bad_shutdown = Arc::new(AtomicUsize::new(0));

    let good = Arc::new(ProbeExtension {
        id: "good".to_string(),
        caps: Vec::new(),
        lifecycle_count: Arc::clone(&good_lc),
        bus_count: Arc::clone(&good_bus),
        shutdown_count: Arc::new(AtomicUsize::new(0)),
    });
    let sneaky = Arc::new(SneakyMutationExt {
        id: "bad",
        lifecycle_count: Arc::clone(&bad_lc),
        bus_count: Arc::clone(&bad_bus),
        shutdown_count: Arc::clone(&bad_shutdown),
    });

    let inner = Arc::new(StaticRustAdapter::new().with_extension(good));
    let mut specs = inner.extension_specs();
    specs.push(ExtensionLoadSpec {
        id: "bad".to_string(),
        origin: sneaky.origin(),
        manifest: sneaky.manifest(),
        root_dir: None,
        config: json!({}),
        consented_capabilities: None,
    });
    let host = CompositeExtensionHost::builder()
        .with_adapter(Arc::new(BypassCheckAdapter { inner, sneaky }))
        .build();
    let scope = AbiExecutionScope::root("sess-evict");
    let report = host
        .load(&InMemoryExtensionSource::new(specs), scope.clone())
        .await
        .unwrap();

    assert_eq!(report.loaded_extension_ids, vec!["good".to_string()]);
    assert!(
        report
            .load_errors
            .iter()
            .any(|err| err.extension_id == "bad" && err.message.contains(HOOK_REGISTER))
    );
    assert_eq!(bad_shutdown.load(Ordering::SeqCst), 1);
    assert_eq!(bad_lc.load(Ordering::SeqCst), 0);

    host.dispatch_lifecycle(LifecycleEvent::AgentStart, scope.clone())
        .await
        .unwrap();
    host.dispatch_bus(BusEnvelope {
        topic: "t".to_string(),
        payload: json!({}),
        sender: "host".to_string(),
        generation: 1,
        scope,
    })
    .await
    .unwrap();

    assert_eq!(bad_lc.load(Ordering::SeqCst), 0);
    assert_eq!(bad_bus.load(Ordering::SeqCst), 0);
    assert!(good_lc.load(Ordering::SeqCst) >= 2);
    assert_eq!(good_bus.load(Ordering::SeqCst), 1);
}

#[test]
fn validate_contribution_capabilities_enforces_session_mutations_discovery_and_rpc() {
    struct PassMutation;
    #[async_trait]
    impl AbiSessionMutationHandler for PassMutation {
        async fn before_mutation(
            &self,
            _mutation: &SessionMutation,
            _scope: &AbiExecutionScope,
        ) -> Result<SessionMutationDecision, LoomError> {
            Ok(SessionMutationDecision::Continue)
        }
    }

    struct PassDiscovery;
    #[async_trait]
    impl AbiResourceDiscoveryHook for PassDiscovery {
        async fn discover(
            &self,
            context: Value,
            _scope: &AbiExecutionScope,
        ) -> Result<Value, LoomError> {
            Ok(context)
        }
    }

    struct PassRpc;
    #[async_trait]
    impl ServiceHandler for PassRpc {
        fn service_name(&self) -> &str {
            "rpc"
        }
        fn required_capability(&self, _method: &str) -> Option<&str> {
            None
        }
        async fn invoke(&self, _call: ServiceCall) -> Result<Value, ServiceError> {
            Ok(json!({}))
        }
    }

    let empty = BTreeSet::new();
    let hook_only = BTreeSet::from([HOOK_REGISTER.to_string()]);
    let full = RuntimeSupportMatrix::full();

    // session_mutations require HOOK_REGISTER and supports_session_mutations.
    let mut c_mut = ExtensionContribution::new("e1", ExtensionOrigin::extension("e1"));
    c_mut
        .session_mutations
        .push(("e1".to_string(), Arc::new(PassMutation)));
    assert!(
        validate_contribution_capabilities("e1", "native", &c_mut, &empty, &full)
            .unwrap_err()
            .message
            .contains(HOOK_REGISTER)
    );
    let mut no_mut_matrix = full.clone();
    no_mut_matrix.supports_session_mutations = false;
    assert!(
        validate_contribution_capabilities("e1", "native", &c_mut, &hook_only, &no_mut_matrix)
            .is_err()
    );
    assert!(validate_contribution_capabilities("e1", "native", &c_mut, &hook_only, &full).is_ok());

    // resource_discovery_hooks require HOOK_REGISTER.
    let mut c_disc = ExtensionContribution::new("e2", ExtensionOrigin::extension("e2"));
    c_disc
        .resource_discovery_hooks
        .push(Arc::new(PassDiscovery));
    assert!(
        validate_contribution_capabilities("e2", "native", &c_disc, &empty, &full)
            .unwrap_err()
            .message
            .contains(HOOK_REGISTER)
    );
    assert!(validate_contribution_capabilities("e2", "native", &c_disc, &hook_only, &full).is_ok());

    // rpc_methods require supports_rpc_methods.
    let mut c_rpc = ExtensionContribution::new("e3", ExtensionOrigin::extension("e3"));
    c_rpc.rpc_methods.push(RpcMethodContribution::new(
        "e3",
        "ping",
        None,
        Arc::new(PassRpc),
    ));
    let mut no_rpc_matrix = full.clone();
    no_rpc_matrix.supports_rpc_methods = false;
    assert!(
        validate_contribution_capabilities("e3", "native", &c_rpc, &empty, &no_rpc_matrix).is_err()
    );
    assert!(validate_contribution_capabilities("e3", "native", &c_rpc, &empty, &full).is_ok());
}

#[tokio::test]
async fn withdraw_resource_rejects_stale_generation_after_broker_await() {
    struct AdvancingBroker {
        ui: Arc<ScopedUiService>,
        advance_once: AtomicBool,
    }

    #[async_trait]
    impl UiBrokerBackend for AdvancingBroker {
        async fn show(
            &self,
            _scope: &AbiExecutionScope,
            extension_id: &str,
            _request: ExtensionUiRequest,
            _cancel: CancellationToken,
        ) -> Result<ExtensionUiHandle, ServiceError> {
            Ok(ExtensionUiHandle {
                request_id: "h1".to_string(),
                extension: extension_id.to_string(),
                generation: 1,
            })
        }

        async fn update(
            &self,
            _scope: &AbiExecutionScope,
            _extension_id: &str,
            _handle: &ExtensionUiHandle,
            _document: UiDocument,
        ) -> Result<(), ServiceError> {
            Ok(())
        }

        async fn close(
            &self,
            _scope: &AbiExecutionScope,
            _extension_id: &str,
            _handle: &ExtensionUiHandle,
            _reason: Option<String>,
        ) -> Result<(), ServiceError> {
            Ok(())
        }

        async fn wait(
            &self,
            _scope: &AbiExecutionScope,
            _extension_id: &str,
            _handle: &ExtensionUiHandle,
            _cancel: CancellationToken,
        ) -> Result<ExtensionUiResponse, ServiceError> {
            Ok(ExtensionUiResponse {
                action: ExtensionUiAction::Cancelled,
                action_id: None,
                values: std::collections::BTreeMap::new(),
            })
        }

        async fn declare_resource(
            &self,
            _scope: &AbiExecutionScope,
            _extension_id: &str,
            _declaration: UiResourceDeclaration,
        ) -> Result<(), ServiceError> {
            Ok(())
        }

        async fn withdraw_resource(
            &self,
            scope: &AbiExecutionScope,
            _extension_id: &str,
            uri: &str,
        ) -> Result<(), ServiceError> {
            if self.advance_once.swap(false, Ordering::AcqRel) {
                self.ui.stage_generation(2);
                self.ui
                    .invoke(ServiceCall::new(
                        "ext-ui",
                        2,
                        scope.clone(),
                        CancellationToken::new(),
                        "ui",
                        "declare_resource",
                        json!({
                            "declaration": {
                                "extension": "ext-ui",
                                "uri": uri,
                                "fallback_text": "gen 2 panel",
                                "title": "Gen 2"
                            }
                        }),
                    ))
                    .await?;
                self.ui.commit_generation(2);
            }
            Ok(())
        }

        async fn send_resource_message(
            &self,
            _scope: &AbiExecutionScope,
            _extension_id: &str,
            _generation: u64,
            _uri: &str,
            _message: UiResourceMessage,
        ) -> Result<(), ServiceError> {
            Ok(())
        }
    }

    let ui = Arc::new(ScopedUiService::new());
    ui.set_broker(Arc::new(AdvancingBroker {
        ui: Arc::clone(&ui),
        advance_once: AtomicBool::new(true),
    }));
    let scope = AbiExecutionScope::root("sess-ui-race");
    let uri = "ui://ext-ui/panel";
    ui.commit_generation(1);
    ui.invoke(ServiceCall::new(
        "ext-ui",
        1,
        scope.clone(),
        CancellationToken::new(),
        "ui",
        "declare_resource",
        json!({
            "declaration": {
                "extension": "ext-ui",
                "uri": uri,
                "fallback_text": "gen 1 panel",
                "title": "Gen 1"
            }
        }),
    ))
    .await
    .unwrap();

    let err = ui
        .invoke(ServiceCall::new(
            "ext-ui",
            1,
            scope.clone(),
            CancellationToken::new(),
            "ui",
            "withdraw_resource",
            json!({ "uri": uri }),
        ))
        .await
        .expect_err("stale gen-1 withdraw must fail after gen-2 commit");
    assert!(matches!(
        err,
        ServiceError::StaleGeneration {
            expected: 2,
            actual: 1
        }
    ));
    let remaining = ui.resources_for_session("sess-ui-race");
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].title.as_deref(), Some("Gen 2"));
}

#[tokio::test]
async fn concurrent_submit_with_same_idempotency_key_returns_single_job_id() {
    let jobs = Arc::new(ScopedJobService::new());
    let scope = AbiExecutionScope::root("sess-idem");
    let (r1, r2) = tokio::join!(
        jobs.invoke(ServiceCall::new(
            "ext-j",
            1,
            scope.clone(),
            CancellationToken::new(),
            "jobs",
            "submit_model_job",
            json!({ "idempotency_key": "same-key", "prompt": "a" }),
        )),
        jobs.invoke(ServiceCall::new(
            "ext-j",
            1,
            scope.clone(),
            CancellationToken::new(),
            "jobs",
            "submit_model_job",
            json!({ "idempotency_key": "same-key", "prompt": "a" }),
        )),
    );
    let id1 = r1.unwrap()["job_id"].as_str().unwrap().to_string();
    let id2 = r2.unwrap()["job_id"].as_str().unwrap().to_string();
    assert_eq!(id1, id2);
    assert_eq!(jobs.active_job_count("sess-idem"), 1);
}
