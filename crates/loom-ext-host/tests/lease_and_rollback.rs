use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use loom_core::{CancellationToken, ErrorKind, LoomError};
use loom_ext::abi::{
    AbiExecutionScope, AbiManifest, AdapterGeneration, AdapterPreview, BusEnvelope,
    CallLeaseClaims, ExtensionContribution, ExtensionContributionSet, ExtensionLoadError,
    ExtensionLoadSpec, ExtensionOrigin, HostServiceRouter, LifecycleEvent, RuntimeAdapter,
    ServiceCall, ServiceError, ServiceHandler, SessionStartReason,
};
use loom_ext_host::{
    CompositeExtensionHost, FailOnAnyErrorPolicy, InMemoryExtensionSource, NativeExtension,
    ScopedServiceRouter, StaticRustAdapter,
};
use serde_json::{Value, json};

struct EchoSessionService {
    seen_sessions: Mutex<Vec<String>>,
}

impl EchoSessionService {
    fn new() -> Self {
        Self {
            seen_sessions: Mutex::new(Vec::new()),
        }
    }

    fn sessions(&self) -> Vec<String> {
        self.seen_sessions.lock().unwrap().clone()
    }
}

#[async_trait]
impl ServiceHandler for EchoSessionService {
    fn service_name(&self) -> &str {
        "echo_session"
    }

    fn required_capability(&self, _method: &str) -> Option<&str> {
        Some("echo:use")
    }

    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        self.seen_sessions
            .lock()
            .unwrap()
            .push(call.scope.session_id.clone());
        Ok(json!({ "session_id": call.scope.session_id }))
    }
}

fn claims(ext: &str, generation: u64, session_id: &str) -> CallLeaseClaims {
    CallLeaseClaims {
        extension_id: ext.to_string(),
        generation,
        session_id: session_id.to_string(),
        invocation_id: "inv-1".to_string(),
        operation_id: Some("op-1".to_string()),
        scope: AbiExecutionScope::root(session_id),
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
async fn call_lease_validation_fails_closed_and_overrides_spoofed_scope() {
    let router = ScopedServiceRouter::new();
    let echo = Arc::new(EchoSessionService::new());
    router.register_service(echo.clone());
    router.sync_generation(
        2,
        [(
            "ext-a".to_string(),
            ["echo:use"].into_iter().map(str::to_string).collect(),
        )]
        .into_iter()
        .collect(),
    );
    router.set_require_call_leases(true);

    let spoofed = AbiExecutionScope::root("spoofed-session");

    // Missing lease fails closed when required.
    let err = router
        .invoke(ServiceCall::new(
            "ext-a",
            2,
            spoofed.clone(),
            CancellationToken::new(),
            "echo_session",
            "ping",
            json!({}),
        ))
        .await
        .unwrap_err();
    assert!(matches!(err, ServiceError::LeaseInvalid { .. }));
    assert_lease_expired(err);

    // Valid lease overrides spoofed session ID with authoritative scope.
    let valid_guard = router.leases().mint_guarded(
        claims("ext-a", 2, "real-session"),
        Some(Instant::now() + Duration::from_secs(5)),
        CancellationToken::new(),
    );
    let out = router
        .invoke(
            ServiceCall::new(
                "ext-a",
                2,
                spoofed.clone(),
                CancellationToken::new(),
                "echo_session",
                "ping",
                json!({}),
            )
            .with_lease(valid_guard.lease().clone()),
        )
        .await
        .unwrap();
    assert_eq!(out["session_id"], json!("real-session"));
    assert_eq!(echo.sessions(), vec!["real-session".to_string()]);

    // Extension mismatch fails closed.
    let wrong_ext = router.leases().mint(
        claims("ext-b", 2, "real-session"),
        None,
        CancellationToken::new(),
    );
    let err = router
        .invoke(
            ServiceCall::new(
                "ext-a",
                2,
                spoofed.clone(),
                CancellationToken::new(),
                "echo_session",
                "ping",
                json!({}),
            )
            .with_lease(wrong_ext),
        )
        .await
        .unwrap_err();
    assert_lease_expired(err);

    // Generation mismatch fails closed (stale lease).
    let wrong_gen = router.leases().mint(
        claims("ext-a", 1, "real-session"),
        None,
        CancellationToken::new(),
    );
    let err = router
        .invoke(
            ServiceCall::new(
                "ext-a",
                2,
                spoofed.clone(),
                CancellationToken::new(),
                "echo_session",
                "ping",
                json!({}),
            )
            .with_lease(wrong_gen),
        )
        .await
        .unwrap_err();
    assert_lease_expired(err);

    // Expired lease fails closed.
    let expired = router.leases().mint(
        claims("ext-a", 2, "real-session"),
        Some(Instant::now() - Duration::from_millis(1)),
        CancellationToken::new(),
    );
    let err = router
        .invoke(
            ServiceCall::new(
                "ext-a",
                2,
                spoofed.clone(),
                CancellationToken::new(),
                "echo_session",
                "ping",
                json!({}),
            )
            .with_lease(expired),
        )
        .await
        .unwrap_err();
    assert_lease_expired(err);

    // Cancelled lease fails closed.
    let lease_cancel = CancellationToken::new();
    let cancelled = router.leases().mint(
        claims("ext-a", 2, "real-session"),
        None,
        lease_cancel.clone(),
    );
    lease_cancel.cancel();
    let err = router
        .invoke(
            ServiceCall::new(
                "ext-a",
                2,
                spoofed.clone(),
                CancellationToken::new(),
                "echo_session",
                "ping",
                json!({}),
            )
            .with_lease(cancelled),
        )
        .await
        .unwrap_err();
    assert_lease_expired(err);

    // Guard drop revokes the lease immediately.
    let revoked_token = valid_guard.lease().clone();
    drop(valid_guard);
    let err = router
        .invoke(
            ServiceCall::new(
                "ext-a",
                2,
                spoofed,
                CancellationToken::new(),
                "echo_session",
                "ping",
                json!({}),
            )
            .with_lease(revoked_token),
        )
        .await
        .unwrap_err();
    assert_lease_expired(err);
}

struct FlakyAdapter {
    fail_load: AtomicBool,
    return_load_error: AtomicBool,
}

struct FlakyGeneration {
    generation: u64,
    contributions: ExtensionContributionSet,
    load_errors: Vec<ExtensionLoadError>,
}

#[async_trait]
impl AdapterGeneration for FlakyGeneration {
    fn generation(&self) -> u64 {
        self.generation
    }

    fn contributions(&self) -> &ExtensionContributionSet {
        &self.contributions
    }

    fn load_errors(&self) -> &[ExtensionLoadError] {
        &self.load_errors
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
impl RuntimeAdapter for FlakyAdapter {
    fn runtime_kind(&self) -> &str {
        "flaky"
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
        specs: &[ExtensionLoadSpec],
        _host_capabilities: &BTreeSet<String>,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<Box<dyn AdapterGeneration>, LoomError> {
        if self.fail_load.load(Ordering::Acquire) {
            return Err(LoomError::config("candidate load exploded"));
        }
        let mut contributions = ExtensionContributionSet::new();
        let mut load_errors = Vec::new();
        for spec in specs {
            if self.return_load_error.load(Ordering::Acquire) {
                load_errors.push(ExtensionLoadError::new(
                    &spec.id,
                    "flaky",
                    "candidate extension load error",
                ));
            } else {
                let mut contrib = ExtensionContribution::new(&spec.id, spec.origin.clone());
                contrib.push_custom_slot("marker", json!({ "gen": generation }));
                contributions.push(contrib);
            }
        }
        Ok(Box::new(FlakyGeneration {
            generation,
            contributions,
            load_errors,
        }))
    }
}

struct StableExt;

#[async_trait]
impl NativeExtension for StableExt {
    fn id(&self) -> &str {
        "stable"
    }

    fn origin(&self) -> ExtensionOrigin {
        ExtensionOrigin::extension("stable")
    }

    fn manifest(&self) -> AbiManifest {
        AbiManifest {
            id: "stable".to_string(),
            name: "stable".to_string(),
            version: "0.1.0".to_string(),
            api_version: 1,
            runtime: Some("native".to_string()),
            requires: vec!["echo:use".to_string()],
            ..AbiManifest::default()
        }
    }

    fn build_contributions(
        &self,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        Ok(ExtensionContribution::new("stable", self.origin()))
    }
}

#[tokio::test]
async fn failed_candidate_reload_preserves_old_generation_and_router_grants() {
    let flaky = Arc::new(FlakyAdapter {
        fail_load: AtomicBool::new(false),
        return_load_error: AtomicBool::new(false),
    });
    let native = Arc::new(StaticRustAdapter::new().with_extension(Arc::new(StableExt)));
    let echo = Arc::new(EchoSessionService::new());

    let host = CompositeExtensionHost::builder()
        .with_adapter(native.clone())
        .with_adapter(flaky.clone())
        .with_capabilities(["echo:use"])
        .with_service(echo)
        .with_reload_policy(Arc::new(FailOnAnyErrorPolicy))
        .build();

    let mut specs = native.extension_specs();
    specs.push(ExtensionLoadSpec {
        id: "flaky-1".to_string(),
        origin: ExtensionOrigin::extension("flaky-1"),
        manifest: AbiManifest {
            id: "flaky-1".to_string(),
            name: "flaky-1".to_string(),
            version: "0.1.0".to_string(),
            api_version: 1,
            runtime: Some("flaky".to_string()),
            ..AbiManifest::default()
        },
        root_dir: None,
        config: Value::Null,
        consented_capabilities: None,
    });
    let source = InMemoryExtensionSource::new(specs);
    let scope = AbiExecutionScope::root("sess-ok");

    let r1 = host.load(&source, scope.clone()).await.unwrap();
    assert_eq!(r1.generation, 1);
    assert_eq!(host.current_generation(), 1);
    assert_eq!(
        host.contributions().custom_slot("marker"),
        vec![&json!({ "gen": 1 })]
    );

    // 1. Adapter returns Err during load_generation: gen 1 remains active & callable.
    flaky.fail_load.store(true, Ordering::Release);
    let err = host
        .reload(&source, scope.clone(), SessionStartReason::Reload)
        .await
        .unwrap_err();
    assert!(err.message.contains("candidate load exploded"));
    assert_eq!(host.current_generation(), 1);
    assert_eq!(host.router().current_generation(), 1);
    assert_eq!(
        host.contributions().custom_slot("marker"),
        vec![&json!({ "gen": 1 })]
    );
    let missing_lease = host
        .router()
        .invoke(ServiceCall::new(
            "stable",
            1,
            scope.clone(),
            CancellationToken::new(),
            "echo_session",
            "ping",
            json!({}),
        ))
        .await
        .unwrap_err();
    assert!(matches!(missing_lease, ServiceError::LeaseInvalid { .. }));

    let lease_guard = host.router().leases().mint_guarded(
        CallLeaseClaims {
            extension_id: "stable".to_string(),
            generation: 1,
            session_id: scope.session_id.clone(),
            invocation_id: "inv-stable".to_string(),
            operation_id: Some("ping".to_string()),
            scope: scope.clone(),
        },
        None,
        CancellationToken::new(),
    );
    let out = host
        .router()
        .invoke(
            ServiceCall::new(
                "stable",
                1,
                scope.clone(),
                CancellationToken::new(),
                "echo_session",
                "ping",
                json!({}),
            )
            .with_lease(lease_guard.lease().clone()),
        )
        .await
        .unwrap();
    assert_eq!(out["session_id"], json!("sess-ok"));

    // 2. Adapter returns Ok with load_errors under FailOnAnyErrorPolicy: gen 1 remains active.
    flaky.fail_load.store(false, Ordering::Release);
    flaky.return_load_error.store(true, Ordering::Release);
    let err = host
        .reload(&source, scope.clone(), SessionStartReason::Reload)
        .await
        .unwrap_err();
    assert!(err.message.contains("candidate extension load error"));
    assert_eq!(host.current_generation(), 1);
    assert_eq!(host.router().current_generation(), 1);
    assert_eq!(
        host.contributions().custom_slot("marker"),
        vec![&json!({ "gen": 1 })]
    );

    // 3. Subsequent healthy reload succeeds and advances monotonically past the
    // two aborted candidate generations (2 and 3) to generation 4.
    flaky.return_load_error.store(false, Ordering::Release);
    let r2 = host
        .reload(&source, scope, SessionStartReason::Reload)
        .await
        .unwrap();
    assert_eq!(r2.generation, 4);
    assert_eq!(host.current_generation(), 4);
    assert_eq!(
        host.contributions().custom_slot("marker"),
        vec![&json!({ "gen": 4 })]
    );
}
