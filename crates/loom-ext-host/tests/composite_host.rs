use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use loom_core::{AgentInput, ErrorKind, LoomError};
use loom_ext::abi::{
    AbiExecutionScope, AbiManifest, AbiSessionMutationHandler, AdapterGeneration, AdapterPreview,
    ExtensionContribution, ExtensionContributionSet, ExtensionLoadError, ExtensionLoadSpec,
    ExtensionOrigin, HostServiceRouter, JobService, LifecycleEvent, RuntimeAdapter,
    SessionMutation, SessionMutationDecision, UiService,
};
use loom_ext_host::{
    CompositeExtensionHost, DefaultInputAdmissionService, ExtensionRuntimeSettings,
    ExtensionWakeInput, InMemoryExtensionSource, LazyBusService, NativeExtension, ScopedJobService,
    ScopedUiService, SessionControlRequest, StaticRustAdapter,
};
use loom_testing::{MockUiBroker, MockUiCall};
use loom_ui_contract::{UiCspPolicy, UiDescriptor, UiResourceDeclaration, UiSlot};
use serde_json::json;

fn make_manifest(id: &str, runtime: &str, requires: &[&str]) -> AbiManifest {
    AbiManifest {
        id: id.to_string(),
        name: format!("name-{id}"),
        version: "1.2.3".to_string(),
        api_version: 1,
        runtime: Some(runtime.to_string()),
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

#[tokio::test]
async fn admission_wait_for_idle_uses_notify_and_clear_session_resets_state() {
    let admission = Arc::new(DefaultInputAdmissionService::new());
    let jobs = Arc::new(ScopedJobService::new());
    admission.set_job_service(jobs.clone());

    let scope = AbiExecutionScope::root("sess-notify");
    admission.set_active_turn(&scope.session_id, true);
    assert!(
        !admission
            .wait_for_idle(&scope.session_id, Duration::from_millis(25))
            .await
    );

    let admission_bg = admission.clone();
    let sid = scope.session_id.clone();
    let start = Instant::now();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(15)).await;
        admission_bg.set_active_turn(&sid, false);
    });
    assert!(
        admission
            .wait_for_idle(&scope.session_id, Duration::from_secs(2))
            .await
    );
    assert!(start.elapsed() < Duration::from_millis(500));

    // Also wakes immediately when the last active job completes.
    let job_id = jobs
        .submit_model_job(&scope, "ext-a", 1, json!({}))
        .await
        .unwrap();
    let jobs_bg = jobs.clone();
    let sid2 = scope.session_id.clone();
    let job_start = Instant::now();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(15)).await;
        let _ = jobs_bg.complete_job(&sid2, &job_id, Ok(json!("ok"))).await;
    });
    assert!(
        admission
            .wait_for_idle(&scope.session_id, Duration::from_secs(2))
            .await
    );
    assert!(job_start.elapsed() < Duration::from_millis(500));

    // clear_session drops activity flags and cached receipts.
    admission.set_pending_wakes(&scope.session_id, 2);
    admission.set_pending_user_input(&scope.session_id, 1);
    admission.clear_session(&scope.session_id);
    assert!(admission.is_idle(&scope.session_id));
}

#[tokio::test]
async fn scoped_ui_service_forwards_resources_to_mock_ui_broker() {
    let broker = MockUiBroker::new();
    let ui = ScopedUiService::new();
    ui.set_broker_opt(Some(Arc::new(broker.clone())));

    let scope = AbiExecutionScope::root("sess-ui");
    let decl = UiResourceDeclaration {
        uri: "ui://ext-a/panel".into(),
        extension: "ext-a".into(),
        title: Some("Panel".into()),
        fallback_text: "panel".into(),
        structured_content: None,
        csp: UiCspPolicy::default(),
        permissions: Vec::new(),
    };
    ui.declare_resource(&scope, "ext-a", decl.clone())
        .await
        .unwrap();
    assert_eq!(ui.resources_for_session("sess-ui"), vec![decl.clone()]);
    assert_eq!(broker.resources(), vec![decl.clone()]);

    ui.withdraw_resource(&scope, "ext-a", "ui://ext-a/panel")
        .await
        .unwrap();
    assert!(ui.resources_for_session("sess-ui").is_empty());
    assert!(broker.resources().is_empty());
    assert!(
        broker
            .calls()
            .iter()
            .any(|c| matches!(c, MockUiCall::DeclareResource(d) if d.uri == "ui://ext-a/panel"))
    );
    assert!(
        broker
            .calls()
            .iter()
            .any(|c| matches!(c, MockUiCall::WithdrawResource(u) if u == "ui://ext-a/panel"))
    );

    // clear_ephemeral_for_session drops only ephemeral descriptors.
    ui.set_descriptor(
        &scope,
        "ext-a",
        UiDescriptor {
            extension: "ext-a".into(),
            id: "eph".into(),
            slot: UiSlot::Status,
            text: "temp".into(),
            title: None,
            detail: None,
            level: None,
            progress: None,
            custom_type: None,
            ephemeral: true,
            ttl_ms: None,
            lines: Vec::new(),
        },
    )
    .await
    .unwrap();
    ui.set_descriptor(
        &scope,
        "ext-a",
        UiDescriptor {
            extension: "ext-a".into(),
            id: "perm".into(),
            slot: UiSlot::Status,
            text: "stay".into(),
            title: None,
            detail: None,
            level: None,
            progress: None,
            custom_type: None,
            ephemeral: false,
            ttl_ms: None,
            lines: Vec::new(),
        },
    )
    .await
    .unwrap();
    ui.clear_ephemeral_for_session("sess-ui");
    let remaining = ui.descriptors_for_session("sess-ui");
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].id, "perm");

    ui.clear_session("sess-ui");
    assert!(ui.descriptors_for_session("sess-ui").is_empty());
    ui.set_broker_opt(None);
}

struct VetoMutation;

#[async_trait]
impl AbiSessionMutationHandler for VetoMutation {
    async fn before_mutation(
        &self,
        _mutation: &SessionMutation,
        _scope: &AbiExecutionScope,
    ) -> Result<SessionMutationDecision, LoomError> {
        Ok(SessionMutationDecision::Veto("unsaved".into()))
    }
}

struct VetoExt;

impl NativeExtension for VetoExt {
    fn id(&self) -> &str {
        "veto-ext"
    }

    fn origin(&self) -> ExtensionOrigin {
        ExtensionOrigin::extension("veto-ext")
    }

    fn manifest(&self) -> AbiManifest {
        make_manifest("veto-ext", "native", &["session:read"])
    }

    fn build_contributions(
        &self,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        let mut c = ExtensionContribution::new("veto-ext", self.origin());
        c.session_mutations
            .push(("veto-ext".into(), Arc::new(VetoMutation)));
        Ok(c)
    }
}

struct ScopeTrackingGeneration {
    generation: u64,
    contributions: ExtensionContributionSet,
    active_scopes: Arc<Mutex<Vec<AbiExecutionScope>>>,
    runtime_errors: Mutex<Vec<ExtensionLoadError>>,
}

#[async_trait]
impl AdapterGeneration for ScopeTrackingGeneration {
    fn generation(&self) -> u64 {
        self.generation
    }

    fn contributions(&self) -> &ExtensionContributionSet {
        &self.contributions
    }

    fn load_errors(&self) -> &[ExtensionLoadError] {
        &[]
    }

    fn set_active_scope(&self, scope: AbiExecutionScope) {
        self.active_scopes.lock().unwrap().push(scope);
    }

    fn scoped_contributions(&self, scope: AbiExecutionScope) -> ExtensionContributionSet {
        let mut set = ExtensionContributionSet::new();
        set.push(ExtensionContribution::new(
            format!("scoped-{}", scope.session_id),
            ExtensionOrigin::extension("tracker"),
        ));
        set
    }

    fn take_runtime_errors(&self) -> Vec<ExtensionLoadError> {
        std::mem::take(&mut *self.runtime_errors.lock().unwrap())
    }

    async fn dispatch_lifecycle(
        &self,
        _event: LifecycleEvent,
        _scope: AbiExecutionScope,
    ) -> Result<(), LoomError> {
        Ok(())
    }

    async fn dispatch_bus(&self, _envelope: loom_ext::abi::BusEnvelope) -> Result<(), LoomError> {
        Ok(())
    }

    async fn shutdown(&self, _grace: Duration) -> Result<(), LoomError> {
        Ok(())
    }
}

struct ScopeTrackingAdapter {
    active_scopes: Arc<Mutex<Vec<AbiExecutionScope>>>,
}

#[async_trait]
impl RuntimeAdapter for ScopeTrackingAdapter {
    fn runtime_kind(&self) -> &str {
        "track"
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
        generation: u64,
        _specs: &[ExtensionLoadSpec],
        _host_capabilities: &BTreeSet<String>,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<Box<dyn AdapterGeneration>, LoomError> {
        let mut c = ExtensionContributionSet::new();
        c.push(ExtensionContribution::new(
            "tracker",
            ExtensionOrigin::extension("tracker"),
        ));
        Ok(Box::new(ScopeTrackingGeneration {
            generation,
            contributions: c,
            active_scopes: self.active_scopes.clone(),
            runtime_errors: Mutex::new(vec![ExtensionLoadError::new(
                "tracker",
                "track",
                "transient runtime issue",
            )]),
        }))
    }
}

#[tokio::test]
async fn composite_host_exposes_infos_errors_scopes_mutations_and_services() {
    let active_scopes = Arc::new(Mutex::new(Vec::new()));
    let native = Arc::new(StaticRustAdapter::new().with_extension(Arc::new(VetoExt)));
    let tracker = Arc::new(ScopeTrackingAdapter {
        active_scopes: active_scopes.clone(),
    });
    let bus = Arc::new(LazyBusService::new());
    let jobs = Arc::new(ScopedJobService::new());
    let ui = Arc::new(ScopedUiService::new());
    let admission = Arc::new(DefaultInputAdmissionService::new());

    let host = CompositeExtensionHost::builder()
        .with_adapter(native.clone())
        .with_adapter(tracker)
        .with_capability("session:read")
        .with_lazy_bus(bus)
        .with_jobs(jobs)
        .with_ui(ui)
        .with_admission(admission)
        .build();

    assert!(host.bus().is_some());
    assert!(host.jobs().is_some());
    assert!(host.ui().is_some());
    assert!(host.admission().is_some());
    assert!(host.host_capabilities().contains("session:read"));

    let mut specs = native.extension_specs();
    specs.push(ExtensionLoadSpec {
        id: "tracker".into(),
        origin: ExtensionOrigin::extension("tracker"),
        manifest: make_manifest("tracker", "track", &[]),
        root_dir: None,
        config: json!({}),
        consented_capabilities: None,
    });
    specs.push(ExtensionLoadSpec {
        id: "broken-missing-cap".into(),
        origin: ExtensionOrigin::extension("broken-missing-cap"),
        manifest: make_manifest("broken-missing-cap", "native", &["missing:cap"]),
        root_dir: None,
        config: json!({}),
        consented_capabilities: None,
    });

    let scope = AbiExecutionScope::root("sess-comp");
    let source = InMemoryExtensionSource::new(specs);
    let report = host.load(&source, scope.clone()).await.unwrap();
    assert_eq!(report.generation, 1);

    let infos = host.extension_infos();
    let veto_info = infos.iter().find(|i| i.id == "veto-ext").unwrap();
    assert_eq!(veto_info.capabilities, vec!["session:read"]);
    assert!(veto_info.errors.is_empty());

    let broken_info = infos.iter().find(|i| i.id == "broken-missing-cap").unwrap();
    assert_eq!(broken_info.errors.len(), 1);
    assert!(broken_info.errors[0].message.contains("missing:cap"));

    // runtime_error_summary is non-destructive and must not drain take_runtime_errors.
    let summary = host.runtime_error_summary();
    assert!(
        summary
            .iter()
            .any(|e| e.extension_id == "broken-missing-cap")
    );
    let summary_again = host.runtime_error_summary();
    assert_eq!(summary, summary_again);

    // take_runtime_errors drains across active adapters.
    let runtime_errors = host.take_runtime_errors();
    assert_eq!(runtime_errors.len(), 1);
    assert_eq!(runtime_errors[0].message, "transient runtime issue");
    assert!(host.take_runtime_errors().is_empty());

    // set_active_scope & scoped_contributions delegate to adapters.
    let child = AbiExecutionScope::child(&scope, "child-9");
    host.set_active_scope(child.clone());
    assert_eq!(
        active_scopes.lock().unwrap().as_slice(),
        std::slice::from_ref(&child)
    );
    let scoped = host.scoped_contributions(child);
    assert!(
        scoped
            .entries
            .iter()
            .any(|e| e.extension_id == "scoped-child-9")
    );

    // check_session_mutation enforces vetos.
    let err = host
        .check_session_mutation(
            &SessionMutation::Fork {
                from_entry_id: "e-1".into(),
            },
            &scope,
        )
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::InvalidRequest);
    assert!(err.message.contains("veto-ext"));
    assert!(err.message.contains("unsaved"));

    // set_host_capabilities mutates host capabilities dynamically.
    let mut caps = host.host_capabilities();
    caps.insert("missing:cap".into());
    host.set_host_capabilities(caps);
    assert!(host.host_capabilities().contains("missing:cap"));

    host.shutdown(scope).await.unwrap();
    assert_eq!(host.current_generation(), 2);
    assert!(host.extension_infos().is_empty());
}

#[test]
fn runtime_types_defaults_merge_and_serde() {
    let base = ExtensionRuntimeSettings {
        max_consecutive_turns: Some(4),
        ..Default::default()
    };
    let overlay = ExtensionRuntimeSettings {
        max_pending_inputs: Some(10),
        model_job_timeout_ms: Some(500),
        ..Default::default()
    };
    let merged = base.merged_with(&overlay);
    assert_eq!(merged.max_consecutive_turns(), 4);
    assert_eq!(merged.max_pending_inputs(), 10);
    assert_eq!(merged.model_job_timeout(), Duration::from_millis(500));

    let wake = ExtensionWakeInput {
        input: AgentInput::text("ping"),
        queue_only: true,
    };
    let wake_rt: ExtensionWakeInput =
        serde_json::from_str(&serde_json::to_string(&wake).unwrap()).unwrap();
    assert_eq!(wake_rt, wake);

    for req in [
        SessionControlRequest::Compact {
            instructions: Some("brief".into()),
        },
        SessionControlRequest::Fork { entry_id: None },
        SessionControlRequest::SwitchSession {
            session_id: "s-2".into(),
        },
        SessionControlRequest::NavigateTree {
            entry_id: "e-3".into(),
        },
        SessionControlRequest::Rename {
            title: "title".into(),
        },
        SessionControlRequest::Reload,
        SessionControlRequest::Shutdown,
    ] {
        let rt: SessionControlRequest =
            serde_json::from_str(&serde_json::to_string(&req).unwrap()).unwrap();
        assert_eq!(rt, req);
    }
}
