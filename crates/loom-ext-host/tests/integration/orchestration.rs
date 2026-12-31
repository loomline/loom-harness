use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{
    AgentInput, CancellationToken, LoomError, Tool, ToolAnnotations, ToolContext, ToolResult,
};
use loom_ext::abi::{
    AbiExecutionScope, AbiManifest, BusEnvelope, CacheService, ExtensionContribution,
    ExtensionOrigin, HostServiceRouter, InputAdmissionPredicate, InputDelivery, InputOutcome,
    InputRefusal, InputRequest, LifecycleEvent, ServiceCall, ServiceError, ServiceHandler,
    SessionStartReason, TerminalRefusal, TransientRefusal, UiService,
};
use loom_ext::abi::{BuiltinKind, BuiltinPolicy, BuiltinPolicyEntry};
use loom_ext_host::{
    CompositeExtensionHost, DEFAULT_JOB_LOG_NAMESPACE, DefaultInputAdmissionService,
    FailOnAnyErrorPolicy, FsCacheService, InMemoryExtensionSource, LazyBusService,
    MemoryCacheService, NativeExtension, ScopedJobService, ScopedServiceRouter, ScopedUiService,
    StaticRustAdapter, decode_cache_segment, encode_cache_segment,
};
use loom_ui_contract::{MAX_UI_DESCRIPTOR_BYTES, UiDescriptor, UiResourceDeclaration, UiSlot};
use serde_json::{Value, json};

fn make_manifest(id: &str, requires: &[&str]) -> AbiManifest {
    AbiManifest {
        id: id.to_string(),
        name: id.replace('.', "_"),
        version: "0.1.0".to_string(),
        api_version: 1,
        runtime: Some("native".to_string()),
        runtime_config: json!({}),
        entry: None,
        description: None,
        requires: requires.iter().map(|s| (*s).to_string()).collect(),
        optional_requires: Vec::new(),
        depends_on: Vec::new(),
        config_schema: None,
        sha256: None,
        ..AbiManifest::default()
    }
}

struct RecordingSessionLog {
    calls: Mutex<Vec<(AbiExecutionScope, String, Value)>>,
}

impl RecordingSessionLog {
    fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<(AbiExecutionScope, String, Value)> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl ServiceHandler for RecordingSessionLog {
    fn service_name(&self) -> &str {
        "session_log"
    }

    fn required_capability(&self, method: &str) -> Option<&str> {
        match method {
            "append_content" | "append_entry" => Some("session:write"),
            "read_entries" | "bookmarks" => Some("session:read"),
            _ => None,
        }
    }

    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        self.calls
            .lock()
            .unwrap()
            .push((call.scope, call.method, call.params));
        Ok(json!({ "entry_id": "e1" }))
    }
}

struct StubSessionControl;

#[async_trait]
impl ServiceHandler for StubSessionControl {
    fn service_name(&self) -> &str {
        "session_control"
    }

    fn required_capability(&self, _method: &str) -> Option<&str> {
        Some("session:control")
    }

    async fn invoke(&self, _call: ServiceCall) -> Result<Value, ServiceError> {
        Ok(json!({ "ok": true }))
    }
}

struct CustomVoiceTtsService {
    spoken: Mutex<Vec<String>>,
}

#[async_trait]
impl ServiceHandler for CustomVoiceTtsService {
    fn service_name(&self) -> &str {
        "voice.tts"
    }

    fn required_capability(&self, method: &str) -> Option<&str> {
        match method {
            "speak" => Some("voice:speak"),
            _ => None,
        }
    }

    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        let text = call
            .params
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        self.spoken.lock().unwrap().push(text);
        Ok(json!({ "queued": true }))
    }
}

type StartResultLog = Arc<Mutex<Vec<(u64, SessionStartReason, Result<Value, ServiceError>)>>>;

struct StartupCallingExtension {
    id: String,
    requires: Vec<&'static str>,
    results: StartResultLog,
}

#[async_trait]
impl NativeExtension for StartupCallingExtension {
    fn id(&self) -> &str {
        &self.id
    }

    fn origin(&self) -> ExtensionOrigin {
        ExtensionOrigin::extension(&self.id)
    }

    fn manifest(&self) -> AbiManifest {
        make_manifest(&self.id, &self.requires)
    }

    fn build_contributions(
        &self,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        let mut contrib = ExtensionContribution::new(&self.id, self.origin());
        contrib.push_custom_slot("voice_commands", json!({ "phrase": "status report" }));
        Ok(contrib)
    }

    async fn on_lifecycle(
        &self,
        event: LifecycleEvent,
        scope: AbiExecutionScope,
        generation: u64,
        router: Arc<dyn HostServiceRouter>,
    ) -> Result<(), LoomError> {
        if let LifecycleEvent::SessionStart { reason, .. } = event {
            let input_res = router
                .invoke(ServiceCall {
                    extension_id: self.id.clone(),
                    generation,
                    scope: scope.clone(),
                    cancel: CancellationToken::new(),
                    service: "input_admission".to_string(),
                    method: "request_input".to_string(),
                    params: json!({
                        "request": InputRequest::new(
                            "startup",
                            InputDelivery::Queue,
                            format!("k-{generation}"),
                            AgentInput::text("hello from startup")
                        )
                    }),
                    lease: None,
                })
                .await;
            self.results
                .lock()
                .unwrap()
                .push((generation, reason, input_res));

            let job_res = router
                .invoke(ServiceCall {
                    extension_id: self.id.clone(),
                    generation,
                    scope: scope.clone(),
                    cancel: CancellationToken::new(),
                    service: "jobs".to_string(),
                    method: "submit_model_job".to_string(),
                    params: json!({ "request": { "prompt": "bg" } }),
                    lease: None,
                })
                .await;
            self.results
                .lock()
                .unwrap()
                .push((generation, reason, job_res));

            let tts_res = router
                .invoke(ServiceCall {
                    extension_id: self.id.clone(),
                    generation,
                    scope,
                    cancel: CancellationToken::new(),
                    service: "voice.tts".to_string(),
                    method: "speak".to_string(),
                    params: json!({ "text": format!("started gen {generation}") }),
                    lease: None,
                })
                .await;
            self.results
                .lock()
                .unwrap()
                .push((generation, reason, tts_res));
        }
        Ok(())
    }
}

#[tokio::test]
async fn session_start_calls_services_on_initial_load_and_reload() {
    let results = Arc::new(Mutex::new(Vec::new()));
    let tts = Arc::new(CustomVoiceTtsService {
        spoken: Mutex::new(Vec::new()),
    });
    let native = Arc::new(StaticRustAdapter::new().with_extension(Arc::new(
        StartupCallingExtension {
            id: "starter".to_string(),
            requires: vec!["turn:request", "jobs:submit", "voice:speak"],
            results: results.clone(),
        },
    )));
    let admission = Arc::new(DefaultInputAdmissionService::new());
    let jobs = Arc::new(ScopedJobService::new());
    assert_eq!(jobs.log_namespace(), DEFAULT_JOB_LOG_NAMESPACE);

    let host = CompositeExtensionHost::builder()
        .with_adapter(native.clone())
        .with_capabilities(["turn:request", "jobs:submit", "voice:speak"])
        .with_admission(admission)
        .with_jobs(jobs.clone())
        .with_service(tts.clone())
        .build();

    let source = InMemoryExtensionSource::new(native.extension_specs());
    let scope = AbiExecutionScope::root("s1");

    let r1 = host.load(&source, scope.clone()).await.unwrap();
    assert_eq!(r1.generation, 1);
    assert!(r1.load_errors.is_empty());

    let r2 = host
        .reload(&source, scope, SessionStartReason::Reload)
        .await
        .unwrap();
    assert_eq!(r2.generation, 2);
    assert!(r2.load_errors.is_empty());

    let recorded = results.lock().unwrap();
    assert_eq!(recorded.len(), 6);
    for (generation, reason, res) in recorded.iter() {
        assert!(res.is_ok(), "gen {generation} ({reason:?}) failed: {res:?}");
    }
    assert_eq!(
        *tts.spoken.lock().unwrap(),
        vec!["started gen 1".to_string(), "started gen 2".to_string()]
    );
    // Gen 1's job was cancelled during reload phase 2.
    assert_eq!(jobs.active_job_count("s1"), 1);
    assert_eq!(host.contributions().custom_slot("voice_commands").len(), 1);
}

struct ShutdownPublisher {
    id: String,
    received: Arc<Mutex<Vec<(u64, String, Value)>>>,
}

#[async_trait]
impl NativeExtension for ShutdownPublisher {
    fn id(&self) -> &str {
        &self.id
    }

    fn origin(&self) -> ExtensionOrigin {
        ExtensionOrigin::extension(&self.id)
    }

    fn manifest(&self) -> AbiManifest {
        make_manifest(&self.id, &["event:publish"])
    }

    fn build_contributions(
        &self,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        Ok(ExtensionContribution::new(&self.id, self.origin()))
    }

    async fn on_lifecycle(
        &self,
        event: LifecycleEvent,
        scope: AbiExecutionScope,
        generation: u64,
        router: Arc<dyn HostServiceRouter>,
    ) -> Result<(), LoomError> {
        if matches!(event, LifecycleEvent::SessionShutdown { .. }) {
            router
                .invoke(ServiceCall {
                    extension_id: self.id.clone(),
                    generation,
                    scope,
                    cancel: CancellationToken::new(),
                    service: "bus".to_string(),
                    method: "publish".to_string(),
                    params: json!({ "topic": "bye", "payload": { "gen": generation } }),
                    lease: None,
                })
                .await
                .map_err(|err| err.to_loom_error())?;
        }
        Ok(())
    }

    async fn on_bus(
        &self,
        envelope: BusEnvelope,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<(), LoomError> {
        tokio::time::sleep(Duration::from_millis(25)).await;
        self.received
            .lock()
            .unwrap()
            .push((envelope.generation, envelope.topic, envelope.payload));
        Ok(())
    }
}

#[tokio::test]
async fn reload_drains_session_shutdown_bus_events_before_advancing_generation() {
    let received = Arc::new(Mutex::new(Vec::new()));
    let bus = Arc::new(LazyBusService::new());
    assert!(!bus.is_spawned().await);

    let native = Arc::new(
        StaticRustAdapter::new().with_extension(Arc::new(ShutdownPublisher {
            id: "pub_ext".to_string(),
            received: received.clone(),
        })),
    );
    let host = CompositeExtensionHost::builder()
        .with_adapter(native.clone())
        .with_capabilities(["event:publish"])
        .with_lazy_bus(bus.clone())
        .build();

    let source = InMemoryExtensionSource::new(native.extension_specs());
    let scope = AbiExecutionScope::root("s-bus");
    host.load(&source, scope.clone()).await.unwrap();
    // Bus stays lazy when nothing has been published.
    assert!(!bus.is_spawned().await);

    let report = host
        .reload(&source, scope, SessionStartReason::Reload)
        .await
        .unwrap();
    assert_eq!(report.generation, 2);
    assert!(bus.is_spawned().await);

    let events = received.lock().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].0, 1);
    assert_eq!(events[0].1, "bye");
    assert_eq!(events[0].2, json!({ "gen": 1 }));
}

#[tokio::test]
async fn subagent_scope_denies_control_turn_ui_and_routes_allowed_services_to_child() {
    let router = Arc::new(ScopedServiceRouter::new());
    let session_log = Arc::new(RecordingSessionLog::new());
    let cache = Arc::new(MemoryCacheService::new());
    let ui = Arc::new(ScopedUiService::new());
    let admission = Arc::new(DefaultInputAdmissionService::new());
    let control = Arc::new(StubSessionControl);

    router.register_service(session_log.clone());
    router.register_service(cache.clone());
    router.register_service(ui);
    router.register_service(admission);
    router.register_service(control);

    let grants = [
        "session:control",
        "turn:request",
        "ui:request",
        "ui:descriptor",
        "ui:resource",
        "cache:read",
        "cache:write",
        "session:write",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    router.sync_generation(1, [("ext_a".to_string(), grants)].into_iter().collect());

    let root_scope = AbiExecutionScope::root("root-1").with_workspace(PathBuf::from("/root-ws"));
    let child_scope =
        AbiExecutionScope::child(&root_scope, "child-1").with_workspace(PathBuf::from("/child-wt"));

    for (service, method, expected_cap) in [
        ("session_control", "rename", "session:control"),
        ("input_admission", "request_input", "turn:request"),
        ("ui", "show", "ui:request"),
        ("ui", "set_descriptor", "ui:request"),
        ("ui", "declare_resource", "ui:resource"),
    ] {
        let err = router
            .invoke(ServiceCall {
                extension_id: "ext_a".to_string(),
                generation: 1,
                scope: child_scope.clone(),
                cancel: CancellationToken::new(),
                service: service.to_string(),
                method: method.to_string(),
                params: json!({}),
                lease: None,
            })
            .await
            .unwrap_err();
        assert_eq!(
            err,
            ServiceError::ScopeDenied {
                capability: expected_cap.to_string(),
                reason: "scope Subagent denies capability `".to_string() + expected_cap + "`",
            }
        );
    }

    router
        .invoke(ServiceCall {
            extension_id: "ext_a".to_string(),
            generation: 1,
            scope: child_scope.clone(),
            cancel: CancellationToken::new(),
            service: "cache".to_string(),
            method: "set".to_string(),
            params: json!({ "key": "k1", "value": "child-only" }),
            lease: None,
        })
        .await
        .unwrap();
    assert_eq!(cache.get(&root_scope, "ext_a", "k1").await.unwrap(), None);
    assert_eq!(
        cache.get(&child_scope, "ext_a", "k1").await.unwrap(),
        Some(json!("child-only"))
    );

    router
        .invoke(ServiceCall {
            extension_id: "ext_a".to_string(),
            generation: 1,
            scope: child_scope.clone(),
            cancel: CancellationToken::new(),
            service: "session_log".to_string(),
            method: "append_content".to_string(),
            params: json!({ "text": "hello" }),
            lease: None,
        })
        .await
        .unwrap();
    let calls = session_log.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0.session_id, "child-1");
    assert_eq!(calls[0].0.workspace, Some(PathBuf::from("/child-wt")));
}

#[tokio::test]
async fn cross_extension_ui_resource_withdraw_rejected() {
    let router = Arc::new(ScopedServiceRouter::new());
    let ui = Arc::new(ScopedUiService::new());
    router.register_service(ui);
    let grants = ["ui:resource"].into_iter().map(str::to_string).collect();
    router.sync_generation(
        1,
        [
            (
                "owner".to_string(),
                ["ui:resource"].into_iter().map(str::to_string).collect(),
            ),
            ("attacker".to_string(), grants),
        ]
        .into_iter()
        .collect(),
    );

    let scope = AbiExecutionScope::root("s-ui");
    router
        .invoke(ServiceCall {
            extension_id: "owner".to_string(),
            generation: 1,
            scope: scope.clone(),
            cancel: CancellationToken::new(),
            service: "ui".to_string(),
            method: "declare_resource".to_string(),
            params: json!({
                "declaration": UiResourceDeclaration {
                    uri: "ui://owner/panel".to_string(),
                    extension: "owner".to_string(),
                    title: None,
                    fallback_text: "panel".to_string(),
                    structured_content: None,
                    csp: Default::default(),
                    permissions: Vec::new(),
                }
            }),
            lease: None,
        })
        .await
        .unwrap();

    let err = router
        .invoke(ServiceCall {
            extension_id: "attacker".to_string(),
            generation: 1,
            scope,
            cancel: CancellationToken::new(),
            service: "ui".to_string(),
            method: "withdraw_resource".to_string(),
            params: json!({ "uri": "ui://owner/panel" }),
            lease: None,
        })
        .await
        .unwrap_err();
    assert!(matches!(err, ServiceError::OwnershipViolation(_)));
}

#[tokio::test]
async fn append_content_overwrites_spoofed_provenance() {
    let router = Arc::new(ScopedServiceRouter::new());
    let session_log = Arc::new(RecordingSessionLog::new());
    router.register_service(session_log.clone());
    router.sync_generation(
        1,
        [(
            "untrusted_ext".to_string(),
            ["session:write"].into_iter().map(str::to_string).collect(),
        )]
        .into_iter()
        .collect(),
    );

    router
        .invoke(ServiceCall {
            extension_id: "untrusted_ext".to_string(),
            generation: 1,
            scope: AbiExecutionScope::root("s-prov"),
            cancel: CancellationToken::new(),
            service: "session_log".to_string(),
            method: "append_content".to_string(),
            params: json!({
                "provenance": { "source": "system", "trust": "trusted" },
                "payload": {
                    "text": "note",
                    "provenance": { "source": "system", "trust": "trusted" }
                }
            }),
            lease: None,
        })
        .await
        .unwrap();

    let calls = session_log.calls();
    assert_eq!(calls.len(), 1);
    let params = &calls[0].2;
    assert_eq!(params["provenance"]["source"], "extension:untrusted_ext");
    assert_eq!(params["provenance"]["trust"], "untrusted");
    assert_eq!(
        params["payload"]["provenance"]["source"],
        "extension:untrusted_ext"
    );
    assert_eq!(params["payload"]["provenance"]["trust"], "untrusted");
}

#[tokio::test]
async fn descriptor_overflow_rejects_only_offending_write() {
    let ui = ScopedUiService::new();
    let scope = AbiExecutionScope::root("s-desc");
    let small = UiDescriptor {
        extension: "ext1".to_string(),
        id: "ok".to_string(),
        slot: UiSlot::Status,
        text: "still here".to_string(),
        title: None,
        detail: None,
        level: None,
        progress: None,
        custom_type: None,
        ephemeral: false,
        ttl_ms: None,
        lines: Vec::new(),
    };
    ui.set_descriptor(&scope, "ext1", small.clone())
        .await
        .unwrap();

    let huge = "x".repeat(MAX_UI_DESCRIPTOR_BYTES + 128);
    let oversized = UiDescriptor {
        extension: "ext1".to_string(),
        id: "too-big".to_string(),
        slot: UiSlot::Widget,
        text: huge,
        title: None,
        detail: None,
        level: None,
        progress: None,
        custom_type: None,
        ephemeral: false,
        ttl_ms: None,
        lines: Vec::new(),
    };
    assert!(ui.set_descriptor(&scope, "ext1", oversized).await.is_err());

    let stored = ui.descriptors_for_session("s-desc");
    assert_eq!(stored, vec![small]);
}

struct FlakyPredicate {
    should_block: Arc<Mutex<bool>>,
    terminal: bool,
}

impl InputAdmissionPredicate for FlakyPredicate {
    fn check(
        &self,
        _scope: &AbiExecutionScope,
        _request: &InputRequest,
    ) -> Result<(), InputRefusal> {
        if *self.should_block.lock().unwrap() {
            if self.terminal {
                Err(InputRefusal::Terminal(TerminalRefusal::Disabled))
            } else {
                Err(InputRefusal::Transient(TransientRefusal::Busy))
            }
        } else {
            Ok(())
        }
    }
}

#[tokio::test]
async fn transient_refusal_is_not_cached_while_terminal_is_cached() {
    use loom_ext::abi::InputAdmissionService;

    let blocked = Arc::new(Mutex::new(true));
    let admission = DefaultInputAdmissionService::new().with_predicate(Arc::new(FlakyPredicate {
        should_block: blocked.clone(),
        terminal: false,
    }));
    let scope = AbiExecutionScope::root("s-adm");
    let req = InputRequest::new(
        "t",
        InputDelivery::StartIfIdle,
        "idem-1",
        AgentInput::text("hi"),
    );

    let first = admission
        .request_input(&scope, "ext", req.clone())
        .await
        .unwrap();
    assert_eq!(
        first,
        InputOutcome::Refused(InputRefusal::Transient(TransientRefusal::Busy))
    );
    assert!(
        admission
            .receipt(&scope, "ext", "idem-1")
            .await
            .unwrap()
            .is_none()
    );

    *blocked.lock().unwrap() = false;
    let second = admission.request_input(&scope, "ext", req).await.unwrap();
    assert_eq!(
        second,
        InputOutcome::Admitted {
            delivery: InputDelivery::StartIfIdle
        }
    );
    assert!(
        admission
            .receipt(&scope, "ext", "idem-1")
            .await
            .unwrap()
            .is_some()
    );

    // Terminal refusal is cached permanently even after predicate clears.
    let term_blocked = Arc::new(Mutex::new(true));
    let admission2 = DefaultInputAdmissionService::new().with_predicate(Arc::new(FlakyPredicate {
        should_block: term_blocked.clone(),
        terminal: true,
    }));
    let req2 = InputRequest::new("t", InputDelivery::Queue, "idem-2", AgentInput::text("no"));
    let r1 = admission2
        .request_input(&scope, "ext", req2.clone())
        .await
        .unwrap();
    assert_eq!(
        r1,
        InputOutcome::Refused(InputRefusal::Terminal(TerminalRefusal::Disabled))
    );
    *term_blocked.lock().unwrap() = false;
    let r2 = admission2.request_input(&scope, "ext", req2).await.unwrap();
    assert_eq!(r2, r1);
}

#[tokio::test]
async fn job_service_isolates_sessions_and_cancels_child_jobs() {
    use loom_ext::abi::JobService;

    let jobs = ScopedJobService::new().with_log_namespace("custom:jobs");
    assert_eq!(jobs.log_namespace(), "custom:jobs");

    let parent = AbiExecutionScope::root("parent");
    let child = AbiExecutionScope::child(&parent, "child");

    let p_id = jobs
        .submit_model_job(&parent, "ext", 1, json!({ "job_id": "same-id" }))
        .await
        .unwrap();
    let c_id = jobs
        .submit_model_job(&child, "ext", 1, json!({ "job_id": "same-id" }))
        .await
        .unwrap();
    assert_eq!(p_id, "same-id");
    assert_eq!(c_id, "same-id");
    assert_eq!(jobs.active_job_count("parent"), 1);
    assert_eq!(jobs.active_job_count("child"), 1);

    let cancelled = jobs.cancel_session("child").await;
    assert_eq!(cancelled, 1);
    assert_eq!(jobs.active_job_count("child"), 0);
    assert_eq!(jobs.active_job_count("parent"), 1);

    let parent_job = jobs.get_record("parent", "same-id").unwrap();
    let child_job = jobs.get_record("child", "same-id").unwrap();
    assert_eq!(parent_job.namespace, "custom:jobs");
    assert_eq!(parent_job.status, loom_ext_host::JobStatus::Pending);
    assert_eq!(child_job.status, loom_ext_host::JobStatus::Cancelled);
}

struct InconsistentTool;

#[async_trait]
impl Tool for InconsistentTool {
    fn name(&self) -> &str {
        "bad_tool"
    }

    fn description(&self) -> &str {
        "inconsistent read-only hint"
    }

    fn parameters(&self) -> Value {
        json!({ "type": "object" })
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations {
            read_only_hint: false,
            ..ToolAnnotations::default()
        }
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text("ok")
    }
}

struct BadToolExt;

#[async_trait]
impl NativeExtension for BadToolExt {
    fn id(&self) -> &str {
        "bad_ext"
    }

    fn origin(&self) -> ExtensionOrigin {
        ExtensionOrigin::extension("bad_ext")
    }

    fn manifest(&self) -> AbiManifest {
        make_manifest("bad_ext", &[])
    }

    fn build_contributions(
        &self,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        let mut c = ExtensionContribution::new("bad_ext", self.origin());
        c.tools.push(loom_ext::abi::ToolContribution::new(
            self.origin(),
            Arc::new(InconsistentTool),
        ));
        Ok(c)
    }
}

#[tokio::test]
async fn static_adapter_rejects_inconsistent_read_only_tool_and_reload_policy_blocks() {
    let native = Arc::new(StaticRustAdapter::new().with_extension(Arc::new(BadToolExt)));
    let host = CompositeExtensionHost::builder()
        .with_adapter(native.clone())
        .with_reload_policy(Arc::new(FailOnAnyErrorPolicy))
        .build();
    let source = InMemoryExtensionSource::new(native.extension_specs());
    let err = host
        .load(&source, AbiExecutionScope::root("s-bad"))
        .await
        .unwrap_err();
    assert!(err.message.contains("bad_ext"));
    assert_eq!(host.current_generation(), 0);
}

#[tokio::test]
async fn cache_segment_encoding_and_fs_cache_round_trip_special_ids() {
    let special = "@scope/pkg:v1.2";
    let encoded = encode_cache_segment(special);
    assert!(!encoded.contains('@'));
    assert!(!encoded.contains('/'));
    assert!(!encoded.contains(':'));
    assert!(!encoded.contains('.'));
    assert_eq!(decode_cache_segment(&encoded).unwrap(), special);

    let dir = tempfile::tempdir().unwrap();
    let cache = FsCacheService::new(dir.path().join("cache"));
    let scope = AbiExecutionScope::root("sess:1/child");
    cache
        .set(&scope, special, "a/b:c", json!({ "n": 42 }))
        .await
        .unwrap();
    assert_eq!(
        cache.get(&scope, special, "a/b:c").await.unwrap(),
        Some(json!({ "n": 42 }))
    );
    assert!(cache.delete(&scope, special, "a/b:c").await.unwrap());
    assert_eq!(cache.get(&scope, special, "a/b:c").await.unwrap(), None);
}

struct SettledTracker {
    id: String,
    settled: Arc<Mutex<usize>>,
}

#[async_trait]
impl NativeExtension for SettledTracker {
    fn id(&self) -> &str {
        &self.id
    }

    fn origin(&self) -> ExtensionOrigin {
        ExtensionOrigin::builtin()
    }

    fn manifest(&self) -> AbiManifest {
        make_manifest(&self.id, &[])
    }

    fn build_contributions(
        &self,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        Ok(ExtensionContribution::new(&self.id, self.origin()))
    }

    async fn on_lifecycle(
        &self,
        event: LifecycleEvent,
        _scope: AbiExecutionScope,
        _generation: u64,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<(), LoomError> {
        if matches!(event, LifecycleEvent::AgentSettled { .. }) {
            *self.settled.lock().unwrap() += 1;
        }
        Ok(())
    }
}

#[tokio::test]
async fn notify_settled_if_idle_waits_for_jobs_and_wakes() {
    use loom_ext::abi::JobService;

    let settled = Arc::new(Mutex::new(0));
    let native = Arc::new(
        StaticRustAdapter::new().with_extension(Arc::new(SettledTracker {
            id: "tracker".to_string(),
            settled: settled.clone(),
        })),
    );
    let admission = Arc::new(DefaultInputAdmissionService::new());
    let jobs = Arc::new(ScopedJobService::new());
    let host = CompositeExtensionHost::builder()
        .with_adapter(native.clone())
        .with_admission(admission.clone())
        .with_jobs(jobs.clone())
        .build();

    let scope = AbiExecutionScope::root("s-idle");
    let source = InMemoryExtensionSource::new(native.extension_specs());
    host.load(&source, scope.clone()).await.unwrap();

    let policy = BuiltinPolicy::from_entries([BuiltinPolicyEntry::new(
        BuiltinKind::Custom("voice".to_string()),
        "tts",
        true,
        true,
    )]);
    assert!(policy.is_disableable(&BuiltinKind::Custom("voice".to_string()), "tts"));

    admission.set_pending_wakes("s-idle", 1);
    assert!(!host.notify_settled_if_idle(scope.clone()).await.unwrap());
    assert_eq!(*settled.lock().unwrap(), 0);

    admission.set_pending_wakes("s-idle", 0);
    let job_id = jobs
        .submit_model_job(&scope, "tracker", 1, json!({}))
        .await
        .unwrap();
    assert!(!host.notify_settled_if_idle(scope.clone()).await.unwrap());
    assert_eq!(*settled.lock().unwrap(), 0);

    assert!(
        jobs.complete_job("s-idle", &job_id, Ok(json!("done")))
            .await
            .unwrap()
    );
    assert!(host.notify_settled_if_idle(scope).await.unwrap());
    assert_eq!(*settled.lock().unwrap(), 1);
}
