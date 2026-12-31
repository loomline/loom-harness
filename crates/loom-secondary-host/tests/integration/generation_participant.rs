//! Secondary-host verification (without `loom-coding-agent`) of the
//! `GenerationParticipant` lifecycle protocol on `CompositeExtensionHost`.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::LoomError;
use loom_ext::abi::{
    ABI_API_VERSION, AbiExecutionScope, AbiManifest, AdapterGeneration, AdapterPreview,
    ExtensionContribution, ExtensionContributionSet, ExtensionLoadError, ExtensionLoadSpec,
    ExtensionOrigin, LifecycleEvent, RuntimeAdapter, ServiceCall, ServiceError, ServiceHandler,
    SessionStartReason,
};
use loom_ext_host::{
    CompositeExtensionHost, FailOnAnyErrorPolicy, GenerationCommitContext, GenerationParticipant,
    InMemoryExtensionSource, ParticipantState,
};
use serde_json::{Value, json};
use tokio::sync::Notify;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Event {
    Stage(u64),
    RollbackSync(u64),
    RollbackAsync(u64),
    Quiesce(u64),
    CommitSync {
        outgoing: Option<u64>,
        new_gen: u64,
        contrib_count: usize,
    },
    PostCommit {
        plan_gen: u64,
        observed_active_gen: u64,
    },
    AfterActivate(u64),
    Shutdown(u64),
}

struct RecordingParticipantService {
    events: Mutex<Vec<Event>>,
    committed_gen: AtomicU64,
    host_ref: Mutex<Option<Arc<CompositeExtensionHost>>>,
    quiesce_started: Option<Arc<Notify>>,
    quiesce_release: Option<Arc<Notify>>,
    post_commit_started: Option<Arc<Notify>>,
    post_commit_release: Option<Arc<Notify>>,
    rollback_async_done: Arc<Notify>,
}

impl RecordingParticipantService {
    fn new() -> Self {
        Self {
            events: Mutex::new(Vec::new()),
            committed_gen: AtomicU64::new(0),
            host_ref: Mutex::new(None),
            quiesce_started: None,
            quiesce_release: None,
            post_commit_started: None,
            post_commit_release: None,
            rollback_async_done: Arc::new(Notify::new()),
        }
    }

    fn with_quiesce_gate(mut self, started: Arc<Notify>, release: Arc<Notify>) -> Self {
        self.quiesce_started = Some(started);
        self.quiesce_release = Some(release);
        self
    }

    fn with_post_commit_gate(mut self, started: Arc<Notify>, release: Arc<Notify>) -> Self {
        self.post_commit_started = Some(started);
        self.post_commit_release = Some(release);
        self
    }

    fn attach_host(&self, host: Arc<CompositeExtensionHost>) {
        *self.host_ref.lock().unwrap() = Some(host);
    }

    fn events(&self) -> Vec<Event> {
        self.events.lock().unwrap().clone()
    }

    fn clear_events(&self) {
        self.events.lock().unwrap().clear();
    }

    fn committed_gen(&self) -> u64 {
        self.committed_gen.load(Ordering::SeqCst)
    }

    fn record(&self, event: Event) {
        self.events.lock().unwrap().push(event);
    }
}

#[async_trait]
impl ServiceHandler for RecordingParticipantService {
    fn service_name(&self) -> &str {
        "secondary_state"
    }

    fn required_capability(&self, _method: &str) -> Option<&str> {
        None
    }

    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        match call.method.as_str() {
            "active_gen" => Ok(json!({ "generation": self.committed_gen() })),
            other => Err(ServiceError::NotFound(format!(
                "unknown secondary_state method `{other}`"
            ))),
        }
    }
}

#[async_trait]
impl GenerationParticipant for RecordingParticipantService {
    fn on_stage(&self, candidate_generation: u64) {
        self.record(Event::Stage(candidate_generation));
    }

    fn on_rollback_sync(&self, staged_generation: u64) {
        self.record(Event::RollbackSync(staged_generation));
    }

    async fn on_rollback_async(&self, staged_generation: u64, _grace: Duration) {
        self.record(Event::RollbackAsync(staged_generation));
        self.rollback_async_done.notify_waiters();
    }

    async fn on_quiesce(
        &self,
        outgoing_generation: u64,
        _grace: Duration,
    ) -> Option<ParticipantState> {
        self.record(Event::Quiesce(outgoing_generation));
        if let (Some(started), Some(release)) = (&self.quiesce_started, &self.quiesce_release) {
            started.notify_waiters();
            release.notified().await;
        }
        Some(Box::new(outgoing_generation))
    }

    fn on_commit_sync(&self, ctx: &GenerationCommitContext<'_>) -> Option<ParticipantState> {
        self.committed_gen
            .store(ctx.new_generation, Ordering::SeqCst);
        self.record(Event::CommitSync {
            outgoing: ctx.outgoing_generation,
            new_gen: ctx.new_generation,
            contrib_count: ctx.contributions.entries.len(),
        });
        Some(Box::new(ctx.new_generation))
    }

    async fn on_post_commit(&self, plan: ParticipantState) {
        let plan_gen = *plan.downcast::<u64>().expect("post-commit u64 plan");
        let observed_active_gen = self
            .host_ref
            .lock()
            .unwrap()
            .as_ref()
            .map_or(0, |host| host.current_generation());
        self.record(Event::PostCommit {
            plan_gen,
            observed_active_gen,
        });
        if let (Some(started), Some(release)) =
            (&self.post_commit_started, &self.post_commit_release)
        {
            started.notify_waiters();
            release.notified().await;
        }
    }

    async fn on_after_activate(&self, quiesce_state: ParticipantState) {
        let outgoing = *quiesce_state.downcast::<u64>().expect("quiesce u64 state");
        self.record(Event::AfterActivate(outgoing));
    }

    async fn on_shutdown(&self, active_generation: u64, _grace: Duration) {
        self.record(Event::Shutdown(active_generation));
    }
}

struct FakeGen {
    generation: u64,
    contributions: ExtensionContributionSet,
    errors: Vec<ExtensionLoadError>,
    lifecycle_log: Arc<Mutex<Vec<(u64, String)>>>,
}

#[async_trait]
impl AdapterGeneration for FakeGen {
    fn generation(&self) -> u64 {
        self.generation
    }
    fn contributions(&self) -> &ExtensionContributionSet {
        &self.contributions
    }
    fn load_errors(&self) -> &[ExtensionLoadError] {
        &self.errors
    }
    async fn dispatch_lifecycle(
        &self,
        request: loom_ext::abi::LifecycleDispatchRequest,
    ) -> Result<(), LoomError> {
        let label = match request.event {
            LifecycleEvent::SessionStart { .. } => "session_start",
            LifecycleEvent::SessionShutdown { .. } => "session_shutdown",
            _ => "other",
        };
        self.lifecycle_log
            .lock()
            .unwrap()
            .push((self.generation, label.to_string()));
        Ok(())
    }
    async fn dispatch_bus(
        &self,
        _request: loom_ext::abi::BusDispatchRequest,
    ) -> Result<(), LoomError> {
        Ok(())
    }
    async fn shutdown(&self, _grace: Duration) -> Result<(), LoomError> {
        Ok(())
    }
}

struct FakeAdapter {
    lifecycle_log: Arc<Mutex<Vec<(u64, String)>>>,
    fail_on_load: Arc<Mutex<bool>>,
}

#[async_trait]
impl RuntimeAdapter for FakeAdapter {
    fn runtime_kind(&self) -> &str {
        "fake"
    }

    async fn preview(
        &self,
        specs: &[ExtensionLoadSpec],
        _host_capabilities: &BTreeSet<String>,
    ) -> Result<AdapterPreview, LoomError> {
        let mut contributions = ExtensionContributionSet::new();
        for spec in specs {
            contributions.push(ExtensionContribution::new(&spec.id, spec.origin.clone()));
        }
        Ok(AdapterPreview {
            contributions,
            load_errors: Vec::new(),
        })
    }

    async fn load_generation(
        &self,
        request: loom_ext::abi::LoadGenerationRequest,
    ) -> Result<Box<dyn AdapterGeneration>, LoomError> {
        if *self.fail_on_load.lock().unwrap() {
            return Err(LoomError::config("injected load failure"));
        }
        let mut contributions = ExtensionContributionSet::new();
        for spec in &request.specs {
            contributions.push(ExtensionContribution::new(&spec.id, spec.origin.clone()));
        }
        Ok(Box::new(FakeGen {
            generation: request.generation,
            contributions,
            errors: Vec::new(),
            lifecycle_log: self.lifecycle_log.clone(),
        }))
    }
}

fn test_spec(id: &str) -> ExtensionLoadSpec {
    ExtensionLoadSpec {
        id: id.to_string(),
        origin: ExtensionOrigin::extension(id),
        manifest: AbiManifest {
            id: id.to_string(),
            name: id.to_string(),
            version: "1.0.0".to_string(),
            api_version: ABI_API_VERSION,
            runtime: Some("fake".to_string()),
            ..AbiManifest::default()
        },
        root_dir: None,
        config: json!({}),
        consented_capabilities: None,
    }
}

#[tokio::test]
async fn custom_participant_observes_strict_load_reload_and_shutdown_order() {
    let participant = Arc::new(RecordingParticipantService::new());
    let lifecycle_log = Arc::new(Mutex::new(Vec::new()));
    let adapter = Arc::new(FakeAdapter {
        lifecycle_log: lifecycle_log.clone(),
        fail_on_load: Arc::new(Mutex::new(false)),
    });
    let host = Arc::new(
        CompositeExtensionHost::builder()
            .with_adapter(adapter)
            .with_participant_service(participant.clone())
            .build(),
    );
    participant.attach_host(host.clone());

    let scope = AbiExecutionScope::root("sess-participant");
    let source = InMemoryExtensionSource::new(vec![test_spec("ext-a")]);

    let report1 = host.load(&source, scope.clone()).await.unwrap();
    assert_eq!(report1.generation, 1);
    assert_eq!(participant.committed_gen(), 1);
    // Verify `with_participant_service` registered the service handler on the router.
    let claims = loom_ext::abi::CallLeaseClaims {
        extension_id: "ext-a".to_string(),
        generation: 1,
        session_id: scope.session_id.clone(),
        invocation_id: "check-active-gen".to_string(),
        operation_id: Some("active_gen".to_string()),
        scope: scope.clone(),
    };
    let lease_guard =
        host.router()
            .leases()
            .mint_guarded(claims, None, loom_core::CancellationToken::new());
    let value = loom_ext::abi::HostServiceRouter::invoke(
        host.router().as_ref(),
        ServiceCall {
            service: "secondary_state".to_string(),
            method: "active_gen".to_string(),
            params: json!({}),
            extension_id: "ext-a".to_string(),
            generation: 1,
            scope: scope.clone(),
            cancel: loom_core::CancellationToken::new(),
            lease: Some(lease_guard.lease().clone()),
        },
    )
    .await
    .unwrap();
    assert_eq!(value, json!({ "generation": 1 }));
    drop(lease_guard);
    assert_eq!(
        participant.events(),
        vec![
            Event::Stage(1),
            Event::CommitSync {
                outgoing: None,
                new_gen: 1,
                contrib_count: 1,
            },
            Event::PostCommit {
                plan_gen: 1,
                observed_active_gen: 1,
            },
        ]
    );

    participant.clear_events();
    let report2 = host
        .reload(&source, scope.clone(), SessionStartReason::Reload)
        .await
        .unwrap();
    assert_eq!(report2.generation, 2);
    assert_eq!(participant.committed_gen(), 2);
    assert_eq!(
        participant.events(),
        vec![
            Event::Stage(2),
            Event::Quiesce(1),
            Event::CommitSync {
                outgoing: Some(1),
                new_gen: 2,
                contrib_count: 1,
            },
            Event::PostCommit {
                plan_gen: 2,
                observed_active_gen: 2,
            },
            Event::AfterActivate(1),
        ]
    );

    participant.clear_events();
    host.shutdown(scope).await.unwrap();
    assert_eq!(host.current_generation(), 3);
    assert_eq!(participant.committed_gen(), 3);
    assert_eq!(
        participant.events(),
        vec![
            Event::Shutdown(2),
            Event::CommitSync {
                outgoing: Some(2),
                new_gen: 3,
                contrib_count: 0,
            },
            Event::PostCommit {
                plan_gen: 3,
                observed_active_gen: 3,
            },
        ]
    );
}

#[tokio::test]
async fn drop_abort_and_failed_load_roll_back_participant_without_commit() {
    let participant = Arc::new(RecordingParticipantService::new());
    let fail_on_load = Arc::new(Mutex::new(false));
    let adapter = Arc::new(FakeAdapter {
        lifecycle_log: Arc::new(Mutex::new(Vec::new())),
        fail_on_load: fail_on_load.clone(),
    });
    let host = Arc::new(
        CompositeExtensionHost::builder()
            .with_adapter(adapter)
            .with_reload_policy(Arc::new(FailOnAnyErrorPolicy))
            .with_participant_service(participant.clone())
            .build(),
    );
    participant.attach_host(host.clone());

    let scope = AbiExecutionScope::root("sess-rollback");
    let source = InMemoryExtensionSource::new(vec![test_spec("ext-a")]);
    host.load(&source, scope.clone()).await.unwrap();
    assert_eq!(host.current_generation(), 1);

    // Case 1: Drop PreparedReload without committing or aborting.
    participant.clear_events();
    let rollback_notified = participant.rollback_async_done.notified();
    tokio::pin!(rollback_notified);
    rollback_notified.as_mut().enable();
    let prepared = host.prepare_reload(&source, &scope, None).await.unwrap();
    assert_eq!(prepared.generation(), 2);
    drop(prepared);
    tokio::time::timeout(Duration::from_secs(2), rollback_notified)
        .await
        .expect("async rollback should run after PreparedReload drop");
    assert_eq!(host.current_generation(), 1);
    assert_eq!(participant.committed_gen(), 1);
    assert_eq!(
        participant.events(),
        vec![
            Event::Stage(2),
            Event::RollbackSync(2),
            Event::RollbackAsync(2),
        ]
    );

    // Case 2: Explicit abort_reload.
    participant.clear_events();
    let prepared = host.prepare_reload(&source, &scope, None).await.unwrap();
    assert_eq!(prepared.generation(), 3);
    host.abort_reload(prepared).await;
    assert_eq!(host.current_generation(), 1);
    assert_eq!(participant.committed_gen(), 1);
    assert_eq!(
        participant.events(),
        vec![
            Event::Stage(3),
            Event::RollbackSync(3),
            Event::RollbackAsync(3),
        ]
    );

    // Case 3: Candidate adapter load fails.
    participant.clear_events();
    *fail_on_load.lock().unwrap() = true;
    let err = host
        .reload(&source, scope, SessionStartReason::Reload)
        .await;
    assert!(err.is_err());
    assert_eq!(host.current_generation(), 1);
    assert_eq!(participant.committed_gen(), 1);
    assert_eq!(
        participant.events(),
        vec![
            Event::Stage(4),
            Event::RollbackSync(4),
            Event::RollbackAsync(4),
        ]
    );
}

#[tokio::test]
async fn cancelling_commit_during_quiesce_rolls_back_and_during_post_commit_stays_committed() {
    // Subtest A: cancel during on_quiesce (PreparedReload still armed).
    let quiesce_started = Arc::new(Notify::new());
    let quiesce_release = Arc::new(Notify::new());
    let participant = Arc::new(
        RecordingParticipantService::new()
            .with_quiesce_gate(quiesce_started.clone(), quiesce_release.clone()),
    );
    let adapter = Arc::new(FakeAdapter {
        lifecycle_log: Arc::new(Mutex::new(Vec::new())),
        fail_on_load: Arc::new(Mutex::new(false)),
    });
    let host = Arc::new(
        CompositeExtensionHost::builder()
            .with_adapter(adapter)
            .with_participant_service(participant.clone())
            .build(),
    );
    participant.attach_host(host.clone());

    let scope = AbiExecutionScope::root("sess-cancel-quiesce");
    let source = InMemoryExtensionSource::new(vec![test_spec("ext-a")]);
    host.load(&source, scope.clone()).await.unwrap();
    participant.clear_events();

    let prepared = host.prepare_reload(&source, &scope, None).await.unwrap();
    assert_eq!(prepared.generation(), 2);
    let rollback_notified = participant.rollback_async_done.notified();
    tokio::pin!(rollback_notified);
    rollback_notified.as_mut().enable();
    let quiesce_wait = quiesce_started.notified();
    tokio::pin!(quiesce_wait);
    quiesce_wait.as_mut().enable();
    let host_clone = host.clone();
    let commit_task = tokio::spawn(async move { host_clone.commit_reload(prepared).await });
    tokio::time::timeout(Duration::from_secs(2), quiesce_wait)
        .await
        .expect("on_quiesce should start");
    commit_task.abort();
    let _ = commit_task.await;
    tokio::time::timeout(Duration::from_secs(2), rollback_notified)
        .await
        .expect("async rollback should run after cancelled commit");
    assert_eq!(host.current_generation(), 1);
    assert_eq!(participant.committed_gen(), 1);
    assert_eq!(
        participant.events(),
        vec![
            Event::Stage(2),
            Event::Quiesce(1),
            Event::RollbackSync(2),
            Event::RollbackAsync(2),
        ]
    );

    // Subtest B: cancel during on_post_commit (PreparedReload already disarmed).
    let post_started = Arc::new(Notify::new());
    let post_release = Arc::new(Notify::new());
    let participant2 = Arc::new(
        RecordingParticipantService::new()
            .with_post_commit_gate(post_started.clone(), post_release.clone()),
    );
    let adapter2 = Arc::new(FakeAdapter {
        lifecycle_log: Arc::new(Mutex::new(Vec::new())),
        fail_on_load: Arc::new(Mutex::new(false)),
    });
    let host2 = Arc::new(
        CompositeExtensionHost::builder()
            .with_adapter(adapter2)
            .with_participant_service(participant2.clone())
            .build(),
    );
    participant2.attach_host(host2.clone());

    let scope2 = AbiExecutionScope::root("sess-cancel-post-commit");
    let prepared1 = host2.prepare_reload(&source, &scope2, None).await.unwrap();
    let post_wait = post_started.notified();
    tokio::pin!(post_wait);
    post_wait.as_mut().enable();
    let host2_clone = host2.clone();
    let commit_task2 = tokio::spawn(async move { host2_clone.commit_reload(prepared1).await });
    tokio::time::timeout(Duration::from_secs(2), post_wait)
        .await
        .expect("on_post_commit should start");
    commit_task2.abort();
    let _ = commit_task2.await;

    assert_eq!(host2.current_generation(), 1);
    assert_eq!(participant2.committed_gen(), 1);
    assert_eq!(
        participant2.events(),
        vec![
            Event::Stage(1),
            Event::CommitSync {
                outgoing: None,
                new_gen: 1,
                contrib_count: 1,
            },
            Event::PostCommit {
                plan_gen: 1,
                observed_active_gen: 1,
            },
        ]
    );
}
