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
    BusEnvelope, ExtensionContribution, ExtensionContributionSet, ExtensionLoadError,
    ExtensionLoadSpec, ExtensionOrigin, HostServiceRouter, LifecycleEvent, RuntimeAdapter,
    SERVICE_UI, ServiceCall, SessionStartReason, UI_REQUEST,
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
        _event: LifecycleEvent,
        _scope: AbiExecutionScope,
    ) -> Result<(), LoomError> {
        Ok(())
    }

    async fn dispatch_bus(&self, _envelope: BusEnvelope) -> Result<(), LoomError> {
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
        generation: u64,
        specs: &[ExtensionLoadSpec],
        _host_capabilities: &BTreeSet<String>,
        router: Arc<dyn HostServiceRouter>,
    ) -> Result<Box<dyn AdapterGeneration>, LoomError> {
        self.load_calls.fetch_add(1, Ordering::SeqCst);
        let mut contributions = ExtensionContributionSet::new();
        for spec in specs {
            contributions.push(ExtensionContribution::new(&spec.id, spec.origin.clone()));
        }
        let _ = router;
        Ok(Box::new(BlockingShutdownGen {
            generation,
            contributions,
            block_shutdown: generation == self.block_gen,
            entered: self.entered.clone(),
            release: self.release.clone(),
        }))
    }

    async fn load_generation_with_leases(
        &self,
        generation: u64,
        specs: &[ExtensionLoadSpec],
        _host_capabilities: &BTreeSet<String>,
        router: Arc<dyn HostServiceRouter>,
        scope: &AbiExecutionScope,
        leases: &std::collections::BTreeMap<String, loom_ext::abi::CallLease>,
    ) -> Result<Box<dyn AdapterGeneration>, LoomError> {
        self.load_calls.fetch_add(1, Ordering::SeqCst);
        let mut contributions = ExtensionContributionSet::new();
        for spec in specs {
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
            };
            router
                .invoke(ServiceCall {
                    service: SERVICE_UI.to_string(),
                    method: "set_descriptor".to_string(),
                    params: json!({ "descriptor": descriptor }),
                    extension_id: spec.id.clone(),
                    generation,
                    scope: scope.clone(),
                    cancel: CancellationToken::new(),
                    lease: leases.get(&spec.id).cloned(),
                })
                .await
                .map_err(|e| LoomError::config(e.to_string()))?;
            contributions.push(ExtensionContribution::new(&spec.id, spec.origin.clone()));
        }
        Ok(Box::new(BlockingShutdownGen {
            generation,
            contributions,
            block_shutdown: generation == self.block_gen,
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
async fn cancelling_commit_reload_during_quiesce_rolls_back_staged_candidate() {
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

    // Candidate generation 2 must have been rolled back by PreparedReload::drop.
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
        "cancelled commit must roll back staged generation 2"
    );
    assert_eq!(host.current_generation(), 1);
    assert_eq!(
        ui.descriptors_for_session("s-commit-cancel")[0].text,
        "gen-1"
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
