//! Regression tests for cancellation-safe `commit_reload`/`abort_reload` and
//! preflight `preview_validator` ordering in `CompositeExtensionHost`.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{CancellationToken, LoomError};
use loom_ext::abi::{
    ABI_API_VERSION, AbiExecutionScope, AbiManifest, AdapterGeneration, AdapterPreview,
    ExtensionContribution, ExtensionContributionSet, ExtensionLoadError, ExtensionLoadSpec,
    ExtensionOrigin, HostServiceRouter, RuntimeAdapter, SERVICE_UI, ServiceCall,
    SessionStartReason, UI_REQUEST,
};
use loom_ext_host::{CompositeExtensionHost, InMemoryExtensionSource, ScopedUiService};
use loom_ui_contract::{UiDescriptor, UiSlot};
use serde_json::json;

struct BlockingShutdownGen {
    generation: u64,
    contributions: ExtensionContributionSet,
    block_shutdown: bool,
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl AdapterGeneration for BlockingShutdownGen {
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
        _request: loom_ext::abi::LifecycleDispatchRequest,
    ) -> Result<(), LoomError> {
        Ok(())
    }

    async fn dispatch_bus(
        &self,
        _request: loom_ext::abi::BusDispatchRequest,
    ) -> Result<(), LoomError> {
        Ok(())
    }

    async fn shutdown(&self, _grace: Duration) -> Result<(), LoomError> {
        if self.block_shutdown {
            self.entered.notify_one();
            self.release.notified().await;
        }
        Ok(())
    }
}

struct BlockingShutdownAdapter {
    load_calls: Arc<AtomicUsize>,
    block_gen: u64,
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl RuntimeAdapter for BlockingShutdownAdapter {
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
        self.load_calls.fetch_add(1, Ordering::SeqCst);
        let mut contributions = ExtensionContributionSet::new();
        let scope = request
            .scope
            .unwrap_or_else(|| AbiExecutionScope::root("default"));
        for spec in &request.specs {
            let descriptor = UiDescriptor {
                id: "status".to_string(),
                extension: spec.id.clone(),
                slot: UiSlot::Status,
                text: format!("gen-{}", request.generation),
                title: None,
                detail: None,
                level: None,
                progress: None,
                custom_type: None,
                ephemeral: false,
                ttl_ms: None,
                lines: Vec::new(),
            };
            request
                .router
                .invoke(ServiceCall {
                    service: SERVICE_UI.to_string(),
                    method: "set_descriptor".to_string(),
                    params: json!({ "descriptor": descriptor }),
                    extension_id: spec.id.clone(),
                    generation: request.generation,
                    scope: scope.clone(),
                    cancel: CancellationToken::new(),
                    lease: request.leases.get(&spec.id).cloned(),
                })
                .await
                .map_err(|e| LoomError::config(e.to_string()))?;
            contributions.push(ExtensionContribution::new(&spec.id, spec.origin.clone()));
        }
        Ok(Box::new(BlockingShutdownGen {
            generation: request.generation,
            contributions,
            block_shutdown: request.generation == self.block_gen,
            entered: self.entered.clone(),
            release: self.release.clone(),
        }))
    }
}

fn spec(id: &str, runtime: &str) -> ExtensionLoadSpec {
    ExtensionLoadSpec {
        id: id.to_string(),
        origin: ExtensionOrigin::extension(id),
        manifest: AbiManifest {
            id: id.to_string(),
            name: id.to_string(),
            version: "1.0.0".to_string(),
            api_version: ABI_API_VERSION,
            runtime: Some(runtime.to_string()),
            requires: vec![UI_REQUEST.to_string()],
            ..AbiManifest::default()
        },
        root_dir: None,
        config: json!({}),
        consented_capabilities: None,
    }
}

#[tokio::test]
async fn dropping_commit_reload_before_commit_keeps_outgoing_generation_intact() {
    let ui = Arc::new(ScopedUiService::new());
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let adapter = Arc::new(BlockingShutdownAdapter {
        load_calls: Arc::new(AtomicUsize::new(0)),
        block_gen: 1,
        entered: entered.clone(),
        release: release.clone(),
    });
    let host = Arc::new(
        CompositeExtensionHost::builder()
            .with_adapter(adapter)
            .with_ui(ui.clone())
            .with_capability(UI_REQUEST)
            .build(),
    );

    let scope = AbiExecutionScope::root("s-commit-drop-pre");
    let source = InMemoryExtensionSource::new(vec![spec("ext-a", "fake")]);
    host.load(&source, scope.clone()).await.unwrap();
    let prepared = host.prepare_reload(&source, &scope, None).await.unwrap();
    assert_eq!(prepared.generation(), 2);

    // Drop the commit future before polling it past the synchronous commit point.
    let commit_future = host.commit_reload(prepared);
    drop(commit_future);

    // Outgoing generation 1 stays completely intact (never shut down), while
    // candidate generation 2 is rolled back by PreparedReload::drop.
    assert_eq!(host.current_generation(), 1);
    assert_eq!(ui.active_generation(), 1);
    assert_eq!(
        ui.descriptors_for_session("s-commit-drop-pre")[0].text,
        "gen-1"
    );
    let stale = host
        .router()
        .invoke(ServiceCall::new(
            "ext-a",
            2,
            scope.clone(),
            CancellationToken::new(),
            SERVICE_UI,
            "clear_descriptors",
            json!({}),
        ))
        .await;
    assert!(
        stale.is_err(),
        "dropped pre-commit reload must roll back staged generation 2"
    );
    let lease_guard = host.router().leases().mint_guarded(
        loom_ext::abi::CallLeaseClaims {
            extension_id: "ext-a".to_string(),
            generation: 1,
            session_id: scope.session_id.clone(),
            invocation_id: "test-live-gen1".to_string(),
            operation_id: Some("clear_descriptors".to_string()),
            scope: scope.clone(),
        },
        None,
        CancellationToken::new(),
    );
    let live_gen1 = host
        .router()
        .invoke(
            ServiceCall::new(
                "ext-a",
                1,
                scope,
                CancellationToken::new(),
                SERVICE_UI,
                "clear_descriptors",
                json!({}),
            )
            .with_lease(lease_guard.lease().clone()),
        )
        .await;
    drop(lease_guard);
    assert!(
        live_gen1.is_ok(),
        "outgoing generation 1 must remain usable when commit is dropped before commit: {live_gen1:?}"
    );
    release.notify_one();
}

#[tokio::test]
async fn cancelling_commit_reload_during_post_commit_teardown_keeps_new_generation_live() {
    let ui = Arc::new(ScopedUiService::new());
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let adapter = Arc::new(BlockingShutdownAdapter {
        load_calls: Arc::new(AtomicUsize::new(0)),
        block_gen: 1,
        entered: entered.clone(),
        release: release.clone(),
    });
    let host = Arc::new(
        CompositeExtensionHost::builder()
            .with_adapter(adapter)
            .with_ui(ui.clone())
            .with_capability(UI_REQUEST)
            .build(),
    );

    let scope = AbiExecutionScope::root("s-commit-cancel");
    let source = InMemoryExtensionSource::new(vec![spec("ext-a", "fake")]);
    host.load(&source, scope.clone()).await.unwrap();
    let prepared = host.prepare_reload(&source, &scope, None).await.unwrap();
    assert_eq!(prepared.generation(), 2);

    let host_clone = host.clone();
    let task = tokio::spawn(async move {
        let _ = host_clone.commit_reload(prepared).await;
    });
    entered.notified().await;
    task.abort();
    let _ = task.await;

    // Destructive outgoing teardown now runs strictly post-commit, so aborting
    // during outgoing adapter shutdown leaves generation 2 atomically live and
    // generation 1 stale.
    let stale = host
        .router()
        .invoke(ServiceCall::new(
            "ext-a",
            1,
            scope.clone(),
            CancellationToken::new(),
            SERVICE_UI,
            "clear_descriptors",
            json!({}),
        ))
        .await;
    assert!(
        matches!(
            stale,
            Err(loom_ext::abi::ServiceError::StaleGeneration {
                expected: 2,
                actual: 1
            })
        ),
        "outgoing generation 1 must be stale once teardown begins: {stale:?}"
    );
    assert_eq!(host.current_generation(), 2);
    assert_eq!(ui.active_generation(), 2);
    assert_eq!(
        ui.descriptors_for_session("s-commit-cancel")[0].text,
        "gen-2"
    );
    release.notify_one();
}

#[tokio::test]
async fn cancelling_abort_reload_during_shutdown_rolls_back_staged_candidate() {
    let ui = Arc::new(ScopedUiService::new());
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let adapter = Arc::new(BlockingShutdownAdapter {
        load_calls: Arc::new(AtomicUsize::new(0)),
        block_gen: 2,
        entered: entered.clone(),
        release: release.clone(),
    });
    let host = Arc::new(
        CompositeExtensionHost::builder()
            .with_adapter(adapter)
            .with_ui(ui.clone())
            .with_capability(UI_REQUEST)
            .build(),
    );

    let scope = AbiExecutionScope::root("s-abort-cancel");
    let source = InMemoryExtensionSource::new(vec![spec("ext-a", "fake")]);
    host.load(&source, scope.clone()).await.unwrap();
    let prepared = host.prepare_reload(&source, &scope, None).await.unwrap();
    assert_eq!(prepared.generation(), 2);

    let host_clone = host.clone();
    let task = tokio::spawn(async move {
        host_clone.abort_reload(prepared).await;
    });
    entered.notified().await;
    task.abort();
    let _ = task.await;

    let stale = host
        .router()
        .invoke(ServiceCall::new(
            "ext-a",
            2,
            scope.clone(),
            CancellationToken::new(),
            SERVICE_UI,
            "clear_descriptors",
            json!({}),
        ))
        .await;
    assert!(
        stale.is_err(),
        "cancelled abort_reload must still roll back staged generation 2"
    );
    assert_eq!(host.current_generation(), 1);
    assert_eq!(
        ui.descriptors_for_session("s-abort-cancel")[0].text,
        "gen-1"
    );
    release.notify_one();
}

#[tokio::test]
async fn preview_validator_runs_before_load_when_preflight_has_errors() {
    let load_calls = Arc::new(AtomicUsize::new(0));
    let adapter = Arc::new(BlockingShutdownAdapter {
        load_calls: load_calls.clone(),
        block_gen: 99,
        entered: Arc::new(tokio::sync::Notify::new()),
        release: Arc::new(tokio::sync::Notify::new()),
    });
    let host = CompositeExtensionHost::builder()
        .with_adapter(adapter)
        .with_capability(UI_REQUEST)
        .build();

    let bad_source = InMemoryExtensionSource::new(vec![
        spec("good-ext", "fake"),
        spec("bad-runtime-ext", "nonexistent"),
    ]);
    let validator_calls = AtomicUsize::new(0);
    let err = match host
        .prepare_reload_with_validator(
            &bad_source,
            &AbiExecutionScope::root("s-preflight"),
            None,
            SessionStartReason::Reload,
            |preview| {
                validator_calls.fetch_add(1, Ordering::SeqCst);
                if preview.has_errors() {
                    return Err(LoomError::config("preflight rejected"));
                }
                Ok(())
            },
        )
        .await
    {
        Ok(_) => panic!("validator must reject preflight errors"),
        Err(err) => err,
    };
    assert!(err.message.contains("preflight rejected"));
    assert_eq!(validator_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        load_calls.load(Ordering::SeqCst),
        0,
        "candidate adapters must not be spawned when preflight validator rejects errors"
    );
}

struct BlockingUiBroker {
    block_withdraw: bool,
    withdraw_entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
    declared: std::sync::Mutex<Vec<String>>,
    withdrawn: std::sync::Mutex<Vec<String>>,
}

#[async_trait]
impl loom_ext_host::UiBrokerBackend for BlockingUiBroker {
    async fn show(
        &self,
        _scope: &AbiExecutionScope,
        _extension_id: &str,
        _request: loom_ui_contract::ExtensionUiRequest,
        _cancel: CancellationToken,
    ) -> Result<loom_ui_contract::ExtensionUiHandle, loom_ext::abi::ServiceError> {
        Err(loom_ext::abi::ServiceError::ServiceUnavailable {
            service: "ui".to_string(),
        })
    }

    async fn update(
        &self,
        _scope: &AbiExecutionScope,
        _extension_id: &str,
        _handle: &loom_ui_contract::ExtensionUiHandle,
        _document: loom_ui_contract::UiDocument,
    ) -> Result<(), loom_ext::abi::ServiceError> {
        Ok(())
    }

    async fn close(
        &self,
        _scope: &AbiExecutionScope,
        _extension_id: &str,
        _handle: &loom_ui_contract::ExtensionUiHandle,
        _reason: Option<String>,
    ) -> Result<(), loom_ext::abi::ServiceError> {
        Ok(())
    }

    async fn wait(
        &self,
        _scope: &AbiExecutionScope,
        _extension_id: &str,
        _handle: &loom_ui_contract::ExtensionUiHandle,
        _cancel: CancellationToken,
    ) -> Result<loom_ui_contract::ExtensionUiResponse, loom_ext::abi::ServiceError> {
        Err(loom_ext::abi::ServiceError::ServiceUnavailable {
            service: "ui".to_string(),
        })
    }

    async fn declare_resource(
        &self,
        _scope: &AbiExecutionScope,
        _extension_id: &str,
        declaration: loom_ui_contract::UiResourceDeclaration,
    ) -> Result<(), loom_ext::abi::ServiceError> {
        self.declared.lock().unwrap().push(declaration.uri);
        Ok(())
    }

    async fn withdraw_resource(
        &self,
        _scope: &AbiExecutionScope,
        _extension_id: &str,
        uri: &str,
    ) -> Result<(), loom_ext::abi::ServiceError> {
        self.withdrawn.lock().unwrap().push(uri.to_string());
        if self.block_withdraw {
            self.withdraw_entered.notify_one();
            self.release.notified().await;
        }
        Ok(())
    }
}

struct ResourceAdapter;

#[async_trait]
impl RuntimeAdapter for ResourceAdapter {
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
        let mut contributions = ExtensionContributionSet::new();
        let scope = request
            .scope
            .unwrap_or_else(|| AbiExecutionScope::root("default"));
        let generation = request.generation;
        for spec in &request.specs {
            let descriptor = UiDescriptor {
                id: "status".to_string(),
                extension: spec.id.clone(),
                slot: UiSlot::Status,
                text: format!("gen-{generation}"),
                title: None,
                detail: None,
                level: None,
                progress: None,
                custom_type: None,
                ephemeral: false,
                ttl_ms: None,
                lines: Vec::new(),
            };
            let declaration = loom_ui_contract::UiResourceDeclaration {
                uri: format!("ui://{}/v{generation}", spec.id),
                extension: spec.id.clone(),
                title: Some(format!("v{generation}")),
                fallback_text: format!("fallback v{generation}"),
                structured_content: None,
                csp: loom_ui_contract::UiCspPolicy::default(),
                permissions: Vec::new(),
            };
            request
                .router
                .invoke(ServiceCall {
                    service: SERVICE_UI.to_string(),
                    method: "set_descriptor".to_string(),
                    params: json!({ "descriptor": descriptor }),
                    extension_id: spec.id.clone(),
                    generation,
                    scope: scope.clone(),
                    cancel: CancellationToken::new(),
                    lease: request.leases.get(&spec.id).cloned(),
                })
                .await
                .map_err(|e| LoomError::config(e.to_string()))?;
            request
                .router
                .invoke(ServiceCall {
                    service: SERVICE_UI.to_string(),
                    method: "declare_resource".to_string(),
                    params: json!({ "declaration": declaration }),
                    extension_id: spec.id.clone(),
                    generation,
                    scope: scope.clone(),
                    cancel: CancellationToken::new(),
                    lease: request.leases.get(&spec.id).cloned(),
                })
                .await
                .map_err(|e| LoomError::config(e.to_string()))?;
            contributions.push(ExtensionContribution::new(&spec.id, spec.origin.clone()));
        }
        Ok(Box::new(BlockingShutdownGen {
            generation,
            contributions,
            block_shutdown: false,
            entered: Arc::new(tokio::sync::Notify::new()),
            release: Arc::new(tokio::sync::Notify::new()),
        }))
    }
}

#[tokio::test]
async fn cancelling_commit_reload_during_ui_broker_notification_keeps_host_and_ui_consistent() {
    let withdraw_entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let broker = Arc::new(BlockingUiBroker {
        block_withdraw: true,
        withdraw_entered: withdraw_entered.clone(),
        release: release.clone(),
        declared: std::sync::Mutex::new(Vec::new()),
        withdrawn: std::sync::Mutex::new(Vec::new()),
    });
    let ui = Arc::new(ScopedUiService::new());
    ui.set_broker(broker);
    let host = Arc::new(
        CompositeExtensionHost::builder()
            .with_adapter(Arc::new(ResourceAdapter))
            .with_ui(ui.clone())
            .with_capabilities([UI_REQUEST, loom_ext::abi::UI_RESOURCE])
            .build(),
    );

    let scope = AbiExecutionScope::root("s-broker-cancel");
    let mut res_spec = spec("ext-a", "fake");
    res_spec
        .manifest
        .requires
        .push(loom_ext::abi::UI_RESOURCE.to_string());
    let source = InMemoryExtensionSource::new(vec![res_spec]);
    host.load(&source, scope.clone()).await.unwrap();
    assert_eq!(host.current_generation(), 1);
    assert_eq!(ui.active_generation(), 1);

    let prepared = host.prepare_reload(&source, &scope, None).await.unwrap();
    assert_eq!(prepared.generation(), 2);

    let host_clone = host.clone();
    let task = tokio::spawn(async move {
        let _ = host_clone.commit_reload(prepared).await;
    });
    withdraw_entered.notified().await;
    task.abort();
    let _ = task.await;

    // The in-memory swap already committed synchronously before broker awaits,
    // so aborting during broker notification must never leave host and UI split-brained.
    assert_eq!(host.current_generation(), 2);
    assert_eq!(ui.active_generation(), 2);
    assert_eq!(
        ui.descriptors_for_session("s-broker-cancel")[0].text,
        "gen-2"
    );
    let old_gen_call = host
        .router()
        .invoke(ServiceCall::new(
            "ext-a",
            1,
            scope.clone(),
            CancellationToken::new(),
            SERVICE_UI,
            "clear_descriptors",
            json!({}),
        ))
        .await;
    assert!(
        matches!(
            old_gen_call,
            Err(loom_ext::abi::ServiceError::StaleGeneration {
                expected: 2,
                actual: 1
            })
        ),
        "generation 1 must be stale, got: {old_gen_call:?}"
    );
    let lease_2 = host.router().leases().mint(
        loom_ext::abi::CallLeaseClaims {
            extension_id: "ext-a".to_string(),
            generation: 2,
            session_id: scope.session_id.clone(),
            invocation_id: "inv-check-2".to_string(),
            operation_id: None,
            scope: scope.clone(),
        },
        None,
        CancellationToken::new(),
    );
    let new_gen_call = host
        .router()
        .invoke(
            ServiceCall::new(
                "ext-a",
                2,
                scope,
                CancellationToken::new(),
                SERVICE_UI,
                "clear_descriptors",
                json!({}),
            )
            .with_lease(lease_2),
        )
        .await;
    assert!(
        new_gen_call.is_ok(),
        "generation 2 must be live, got: {new_gen_call:?}"
    );
    release.notify_one();
}

struct MixedEvictGen {
    generation: u64,
    contributions: ExtensionContributionSet,
    block_evict: bool,
    evict_entered: Arc<tokio::sync::Notify>,
    evict_release: Arc<tokio::sync::Notify>,
    shutdown_count: Arc<AtomicUsize>,
    shutdown_notify: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl AdapterGeneration for MixedEvictGen {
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
        _request: loom_ext::abi::LifecycleDispatchRequest,
    ) -> Result<(), LoomError> {
        Ok(())
    }

    async fn dispatch_bus(
        &self,
        _request: loom_ext::abi::BusDispatchRequest,
    ) -> Result<(), LoomError> {
        Ok(())
    }

    async fn evict_extensions(
        &self,
        _extension_ids: &BTreeSet<String>,
        _grace: Duration,
    ) -> Result<(), LoomError> {
        if self.block_evict {
            self.evict_entered.notify_one();
            self.evict_release.notified().await;
        }
        Ok(())
    }

    async fn shutdown(&self, _grace: Duration) -> Result<(), LoomError> {
        self.shutdown_count.fetch_add(1, Ordering::SeqCst);
        self.shutdown_notify.notify_waiters();
        Ok(())
    }
}

struct MixedEvictAdapter {
    runtime: &'static str,
    rejected_ext_id: &'static str,
    block_evict: bool,
    evict_entered: Arc<tokio::sync::Notify>,
    evict_release: Arc<tokio::sync::Notify>,
    shutdown_count: Arc<AtomicUsize>,
    shutdown_notify: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl RuntimeAdapter for MixedEvictAdapter {
    fn runtime_kind(&self) -> &str {
        self.runtime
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
        request: loom_ext::abi::LoadGenerationRequest,
    ) -> Result<Box<dyn AdapterGeneration>, LoomError> {
        let mut contributions = ExtensionContributionSet::new();
        for spec in &request.specs {
            let mut entry = ExtensionContribution::new(&spec.id, spec.origin.clone());
            if spec.id == self.rejected_ext_id {
                // Undeclared custom point triggers central rejection after load.
                entry
                    .custom_points
                    .push(loom_ext::abi::CustomPointContribution::new(
                        "unregistered:point",
                        loom_core::HookRegistration::new("bad"),
                        Arc::new(NoopCustomPoint),
                    ));
            }
            contributions.push(entry);
        }
        Ok(Box::new(MixedEvictGen {
            generation: request.generation,
            contributions,
            block_evict: self.block_evict,
            evict_entered: self.evict_entered.clone(),
            evict_release: self.evict_release.clone(),
            shutdown_count: self.shutdown_count.clone(),
            shutdown_notify: self.shutdown_notify.clone(),
        }))
    }
}

struct NoopCustomPoint;

#[async_trait]
impl loom_ext::abi::AbiCustomPointHandler for NoopCustomPoint {
    async fn invoke(
        &self,
        _payload: serde_json::Value,
        _scope: &AbiExecutionScope,
        _cancel: CancellationToken,
    ) -> Result<serde_json::Value, LoomError> {
        Ok(json!({}))
    }
}

#[tokio::test]
async fn cancelling_prepare_reload_during_evict_shuts_down_all_sibling_adapters() {
    let evict_entered = Arc::new(tokio::sync::Notify::new());
    let evict_release = Arc::new(tokio::sync::Notify::new());
    let slow_shutdowns = Arc::new(AtomicUsize::new(0));
    let rejected_shutdowns = Arc::new(AtomicUsize::new(0));
    let notify = Arc::new(tokio::sync::Notify::new());

    let slow_adapter = Arc::new(MixedEvictAdapter {
        runtime: "a-slow",
        rejected_ext_id: "bad-mixed",
        block_evict: true,
        evict_entered: evict_entered.clone(),
        evict_release: evict_release.clone(),
        shutdown_count: slow_shutdowns.clone(),
        shutdown_notify: notify.clone(),
    });
    let sibling_adapter = Arc::new(MixedEvictAdapter {
        runtime: "b-rejected",
        rejected_ext_id: "bad-only",
        block_evict: false,
        evict_entered: Arc::new(tokio::sync::Notify::new()),
        evict_release: Arc::new(tokio::sync::Notify::new()),
        shutdown_count: rejected_shutdowns.clone(),
        shutdown_notify: notify.clone(),
    });
    let host = Arc::new(
        CompositeExtensionHost::builder()
            .with_adapter(slow_adapter)
            .with_adapter(sibling_adapter)
            .with_capability(UI_REQUEST)
            .build(),
    );
    let source = InMemoryExtensionSource::new(vec![
        spec("good-mixed", "a-slow"),
        spec("bad-mixed", "a-slow"),
        spec("bad-only", "b-rejected"),
    ]);
    let scope = AbiExecutionScope::root("s-evict-cancel");
    let host_clone = host.clone();
    let task = tokio::spawn(async move {
        let _ = host_clone.prepare_reload(&source, &scope, None).await;
    });
    tokio::time::timeout(Duration::from_secs(3), evict_entered.notified())
        .await
        .expect("mixed adapter should enter evict_extensions");
    task.abort();
    let _ = task.await;

    tokio::time::timeout(Duration::from_secs(3), async {
        while slow_shutdowns.load(Ordering::SeqCst) < 1
            || rejected_shutdowns.load(Ordering::SeqCst) < 1
        {
            notify.notified().await;
        }
    })
    .await
    .expect("drop rollback must shut down both the slow and sibling adapters");
}
