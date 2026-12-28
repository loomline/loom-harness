use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use loom_core::{CancellationToken, LoomError};
use loom_ext::abi::{
    ABI_API_VERSION, AbiExecutionScope, AbiManifest, AdapterGeneration, AdapterPreview,
    BusEnvelope, ExtensionContribution, ExtensionContributionSet, ExtensionLoadError,
    ExtensionLoadSpec, ExtensionOrigin, HostCapabilities, HostServiceRouter, LifecycleEvent,
    RESOURCE_REGISTER, ResourceContribution, ResourceKind, RuntimeAdapter, SERVICE_UI,
    SKILL_REGISTER, ServiceCall, TEMPLATE_REGISTER, THEME_REGISTER, UI_REQUEST,
};
use loom_ext_host::{
    CompositeExtensionHost, InMemoryExtensionSource, NativeExtension, ScopedUiService,
    StaticRustAdapter,
};
use loom_ui_contract::{UiDescriptor, UiSlot};
use serde_json::json;

fn make_descriptor(extension: &str, id: &str, text: &str) -> UiDescriptor {
    UiDescriptor {
        id: id.to_string(),
        extension: extension.to_string(),
        slot: UiSlot::Status,
        text: text.to_string(),
        title: None,
        detail: None,
        level: None,
        progress: None,
        custom_type: None,
        ephemeral: false,
        ttl_ms: None,
        lines: Vec::new(),
    }
}

struct UiWritingAdapter {
    runtime: String,
    descriptor_text: String,
    shutdowns: Arc<AtomicUsize>,
    preview_calls: Arc<AtomicUsize>,
}

struct UiWritingGeneration {
    generation: u64,
    contributions: ExtensionContributionSet,
    shutdowns: Arc<AtomicUsize>,
}

#[async_trait]
impl AdapterGeneration for UiWritingGeneration {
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

    async fn shutdown(&self, _grace: std::time::Duration) -> Result<(), LoomError> {
        self.shutdowns.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[async_trait]
impl RuntimeAdapter for UiWritingAdapter {
    fn runtime_kind(&self) -> &str {
        &self.runtime
    }

    async fn preview(
        &self,
        specs: &[ExtensionLoadSpec],
        _host_capabilities: &BTreeSet<String>,
    ) -> Result<AdapterPreview, LoomError> {
        self.preview_calls.fetch_add(1, Ordering::SeqCst);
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
        self.load_generation_with_scope(
            generation,
            specs,
            _host_capabilities,
            router,
            &AbiExecutionScope::root("sess-ui"),
        )
        .await
    }

    async fn load_generation_with_scope(
        &self,
        generation: u64,
        specs: &[ExtensionLoadSpec],
        host_capabilities: &BTreeSet<String>,
        router: Arc<dyn HostServiceRouter>,
        scope: &AbiExecutionScope,
    ) -> Result<Box<dyn AdapterGeneration>, LoomError> {
        let empty = std::collections::BTreeMap::new();
        self.load_generation_with_leases(
            generation,
            specs,
            host_capabilities,
            router,
            scope,
            &empty,
        )
        .await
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
        let mut contributions = ExtensionContributionSet::new();
        for spec in specs {
            let text = format!("{}:gen-{generation}", self.descriptor_text);
            let descriptor = make_descriptor(&spec.id, "banner", &text);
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
                .map_err(|err| LoomError::config(format!("ui write failed: {err}")))?;
            contributions.push(ExtensionContribution::new(&spec.id, spec.origin.clone()));
        }
        Ok(Box::new(UiWritingGeneration {
            generation,
            contributions,
            shutdowns: self.shutdowns.clone(),
        }))
    }
}

fn ui_spec(id: &str, runtime: &str) -> ExtensionLoadSpec {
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
            optional_requires: vec![SKILL_REGISTER.to_string()],
            ..AbiManifest::default()
        },
        root_dir: None,
        config: json!({}),
        consented_capabilities: None,
    }
}

#[tokio::test]
async fn staged_ui_isolation_keeps_live_descriptors_intact_on_abort_and_promotes_on_commit() {
    let ui = Arc::new(ScopedUiService::new());
    let shutdowns = Arc::new(AtomicUsize::new(0));
    let preview_calls = Arc::new(AtomicUsize::new(0));
    let adapter = Arc::new(UiWritingAdapter {
        runtime: "fake".to_string(),
        descriptor_text: "status".to_string(),
        shutdowns: shutdowns.clone(),
        preview_calls: preview_calls.clone(),
    });
    let host = CompositeExtensionHost::builder()
        .with_adapter(adapter)
        .with_ui(ui.clone())
        .with_capability(UI_REQUEST)
        .build();

    let scope = AbiExecutionScope::root("sess-1");
    let source = InMemoryExtensionSource::new(vec![ui_spec("ext-ui", "fake")]);
    let initial = host.load(&source, scope.clone()).await.unwrap();
    assert_eq!(initial.generation, 1);
    assert_eq!(host.current_generation(), 1);
    assert_eq!(ui.active_generation(), 1);
    let live_gen1 = ui.descriptors_for_session("sess-1");
    assert_eq!(live_gen1.len(), 1);
    assert_eq!(live_gen1[0].text, "status:gen-1");
    // Drain initial update so we can prove an aborted reload does not dirty live UI.
    assert!(ui.take_updates_for_session("sess-1").is_some());
    assert!(ui.take_updates_for_session("sess-1").is_none());

    // Prepare candidate generation 2 with expanded candidate host capabilities.
    let candidate_caps = HostCapabilities::new()
        .with_capability(UI_REQUEST)
        .with_capability(SKILL_REGISTER);
    let prepared = host
        .prepare_reload(&source, &scope, Some(candidate_caps.clone()))
        .await
        .unwrap();
    assert_eq!(prepared.generation(), 2);
    assert!(
        prepared
            .effective_grants()
            .get("ext-ui")
            .unwrap()
            .contains(SKILL_REGISTER)
    );

    // While staged, live host generation, live capabilities, and live UI remain at gen 1!
    assert_eq!(host.current_generation(), 1);
    assert!(!host.host_capabilities().contains(SKILL_REGISTER));
    assert_eq!(ui.descriptors_for_session("sess-1")[0].text, "status:gen-1");
    assert!(ui.take_updates_for_session("sess-1").is_none());

    // Abort candidate generation 2: live state stays untouched and candidate shuts down.
    host.abort_reload(prepared).await;
    assert_eq!(host.current_generation(), 1);
    assert_eq!(ui.active_generation(), 1);
    assert!(!host.host_capabilities().contains(SKILL_REGISTER));
    assert_eq!(ui.descriptors_for_session("sess-1")[0].text, "status:gen-1");
    assert!(ui.take_updates_for_session("sess-1").is_none());
    assert_eq!(shutdowns.load(Ordering::SeqCst), 1);

    // Prepare and commit next candidate: generation advances monotonically to 3
    // (aborted generation 2 is never reused) and staged UI + capabilities promote atomically.
    let prepared = host
        .prepare_reload(&source, &scope, Some(candidate_caps))
        .await
        .unwrap();
    assert_eq!(prepared.generation(), 3);
    let report = host.commit_reload(prepared).await.unwrap();
    assert_eq!(report.generation, 3);
    assert_eq!(host.current_generation(), 3);
    assert_eq!(ui.active_generation(), 3);
    assert!(host.host_capabilities().contains(SKILL_REGISTER));
    assert!(
        host.effective_grants()
            .get("ext-ui")
            .unwrap()
            .contains(SKILL_REGISTER)
    );
    let live_gen3 = ui.descriptors_for_session("sess-1");
    assert_eq!(live_gen3.len(), 1);
    assert_eq!(live_gen3[0].text, "status:gen-3");
    assert!(ui.take_updates_for_session("sess-1").is_some());
}

#[tokio::test]
async fn dropping_prepared_reload_revokes_staged_router_grants_and_discards_staged_ui() {
    let ui = Arc::new(ScopedUiService::new());
    let shutdowns = Arc::new(AtomicUsize::new(0));
    let adapter = Arc::new(UiWritingAdapter {
        runtime: "fake".to_string(),
        descriptor_text: "drop-check".to_string(),
        shutdowns: shutdowns.clone(),
        preview_calls: Arc::new(AtomicUsize::new(0)),
    });
    let host = CompositeExtensionHost::builder()
        .with_adapter(adapter)
        .with_ui(ui.clone())
        .with_capability(UI_REQUEST)
        .build();

    let scope = AbiExecutionScope::root("sess-drop");
    let source = InMemoryExtensionSource::new(vec![ui_spec("ext-ui", "fake")]);
    host.load(&source, scope.clone()).await.unwrap();
    assert_eq!(
        ui.descriptors_for_session("sess-drop")[0].text,
        "drop-check:gen-1"
    );

    {
        let prepared = host.prepare_reload(&source, &scope, None).await.unwrap();
        assert_eq!(prepared.generation(), 2);
        // Drop without calling commit_reload or abort_reload.
    }

    // Live UI is untouched, staged generation 2 calls are now rejected as stale by router.
    assert_eq!(host.current_generation(), 1);
    assert_eq!(
        ui.descriptors_for_session("sess-drop")[0].text,
        "drop-check:gen-1"
    );
    let stale_call = host
        .router()
        .invoke(ServiceCall {
            service: SERVICE_UI.to_string(),
            method: "clear_descriptors".to_string(),
            params: json!({}),
            extension_id: "ext-ui".to_string(),
            generation: 2,
            scope,
            cancel: CancellationToken::new(),
            lease: None,
        })
        .await;
    assert!(
        stale_call.is_err(),
        "dropped staged generation must be rejected"
    );
}

struct ResourceNativeExt {
    id: String,
    requires: Vec<String>,
    optional_requires: Vec<String>,
    resources: Vec<ResourceContribution>,
}

impl NativeExtension for ResourceNativeExt {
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
            version: "0.1.0".to_string(),
            api_version: ABI_API_VERSION,
            runtime: Some("native".to_string()),
            requires: self.requires.clone(),
            optional_requires: self.optional_requires.clone(),
            ..AbiManifest::default()
        }
    }

    fn build_contributions(
        &self,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        let mut contrib = ExtensionContribution::new(&self.id, self.origin());
        contrib.resources = self.resources.clone();
        Ok(contrib)
    }
}

#[tokio::test]
async fn static_rust_adapter_honors_optional_requires_and_validates_resource_capabilities() {
    let ext_opt_skill = Arc::new(ResourceNativeExt {
        id: "opt-skill-ext".to_string(),
        requires: vec![],
        optional_requires: vec![SKILL_REGISTER.to_string()],
        resources: vec![ResourceContribution {
            kind: ResourceKind::Skill,
            name: "optional-skill".to_string(),
            path: None,
            content: Some("Skill body".to_string()),
            metadata: json!({ "description": "Loaded via optional_requires" }),
        }],
    });
    let ext_via_resource_cap = Arc::new(ResourceNativeExt {
        id: "res-cap-ext".to_string(),
        requires: vec![RESOURCE_REGISTER.to_string()],
        optional_requires: vec![],
        resources: vec![
            ResourceContribution {
                kind: ResourceKind::Skill,
                name: "s".to_string(),
                path: None,
                content: Some("b".to_string()),
                metadata: json!({ "description": "d" }),
            },
            ResourceContribution {
                kind: ResourceKind::Prompt,
                name: "p".to_string(),
                path: None,
                content: Some("b".to_string()),
                metadata: json!({ "description": "d" }),
            },
            ResourceContribution {
                kind: ResourceKind::Theme,
                name: "t".to_string(),
                path: None,
                content: None,
                metadata: json!({ "accent": "green" }),
            },
        ],
    });
    let ext_empty_name = Arc::new(ResourceNativeExt {
        id: "empty-name-ext".to_string(),
        requires: vec![SKILL_REGISTER.to_string()],
        optional_requires: vec![],
        resources: vec![ResourceContribution {
            kind: ResourceKind::Skill,
            name: "   ".to_string(),
            path: None,
            content: Some("body".to_string()),
            metadata: json!({ "description": "desc" }),
        }],
    });
    let ext_no_cap = Arc::new(ResourceNativeExt {
        id: "no-cap-ext".to_string(),
        requires: vec![],
        optional_requires: vec![],
        resources: vec![ResourceContribution {
            kind: ResourceKind::Theme,
            name: "unauthorized-theme".to_string(),
            path: None,
            content: None,
            metadata: json!({}),
        }],
    });

    let adapter = StaticRustAdapter::new()
        .with_extension(ext_opt_skill)
        .with_extension(ext_via_resource_cap)
        .with_extension(ext_empty_name)
        .with_extension(ext_no_cap);
    let specs = adapter.extension_specs();

    let caps: BTreeSet<String> = [
        SKILL_REGISTER,
        TEMPLATE_REGISTER,
        THEME_REGISTER,
        RESOURCE_REGISTER,
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    let preview = adapter.preview(&specs, &caps).await.unwrap();

    let loaded_ids: Vec<&str> = preview
        .contributions
        .entries
        .iter()
        .map(|entry| entry.extension_id.as_str())
        .collect();
    assert_eq!(loaded_ids, vec!["opt-skill-ext", "res-cap-ext"]);
    assert_eq!(preview.load_errors.len(), 2, "{:?}", preview.load_errors);
    assert!(
        preview.load_errors.iter().any(|err| {
            err.extension_id == "empty-name-ext" && err.message.contains("empty name")
        })
    );
    assert!(
        preview.load_errors.iter().any(|err| {
            err.extension_id == "no-cap-ext" && err.message.contains("theme:register")
        })
    );

    // When host omits skill:register, optional_requires is not granted and opt-skill-ext fails.
    let reduced_caps: BTreeSet<String> = [THEME_REGISTER.to_string()].into_iter().collect();
    let opt_specs: Vec<_> = specs
        .into_iter()
        .filter(|spec| spec.id == "opt-skill-ext")
        .collect();
    let preview_denied = adapter.preview(&opt_specs, &reduced_caps).await.unwrap();
    assert!(preview_denied.contributions.is_empty());
    assert_eq!(preview_denied.load_errors.len(), 1);
    assert!(
        preview_denied.load_errors[0]
            .message
            .contains("skill:register"),
        "{:?}",
        preview_denied.load_errors
    );
}

struct GatedShutdownGeneration {
    generation: u64,
    contributions: ExtensionContributionSet,
    shutdown_started: Arc<tokio::sync::Notify>,
    release_shutdown: Arc<tokio::sync::Notify>,
    shutdown_completed: Arc<std::sync::atomic::AtomicBool>,
}

#[async_trait]
impl AdapterGeneration for GatedShutdownGeneration {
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

    async fn shutdown(&self, _grace: std::time::Duration) -> Result<(), LoomError> {
        self.shutdown_started.notify_one();
        self.release_shutdown.notified().await;
        self.shutdown_completed.store(true, Ordering::SeqCst);
        Ok(())
    }
}

struct GatedShutdownAdapter {
    shutdown_started: Arc<tokio::sync::Notify>,
    release_shutdown: Arc<tokio::sync::Notify>,
    shutdown_completed: Arc<std::sync::atomic::AtomicBool>,
    block_on_generation: u64,
}

#[async_trait]
impl RuntimeAdapter for GatedShutdownAdapter {
    fn runtime_kind(&self) -> &str {
        "gated"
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
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<Box<dyn AdapterGeneration>, LoomError> {
        let mut contributions = ExtensionContributionSet::new();
        for spec in specs {
            contributions.push(ExtensionContribution::new(&spec.id, spec.origin.clone()));
        }
        if generation == self.block_on_generation {
            Ok(Box::new(GatedShutdownGeneration {
                generation,
                contributions,
                shutdown_started: self.shutdown_started.clone(),
                release_shutdown: self.release_shutdown.clone(),
                shutdown_completed: self.shutdown_completed.clone(),
            }))
        } else {
            Ok(Box::new(UiWritingGeneration {
                generation,
                contributions,
                shutdowns: Arc::new(AtomicUsize::new(0)),
            }))
        }
    }
}

#[tokio::test]
async fn dropping_prepared_reload_holds_reload_lock_until_teardown_and_advances_generation() {
    let shutdown_started = Arc::new(tokio::sync::Notify::new());
    let release_shutdown = Arc::new(tokio::sync::Notify::new());
    let shutdown_completed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let adapter = Arc::new(GatedShutdownAdapter {
        shutdown_started: shutdown_started.clone(),
        release_shutdown: release_shutdown.clone(),
        shutdown_completed: shutdown_completed.clone(),
        block_on_generation: 2,
    });
    let host = Arc::new(
        CompositeExtensionHost::builder()
            .with_adapter(adapter)
            .with_capability(UI_REQUEST)
            .build(),
    );

    let scope = AbiExecutionScope::root("sess-lock");
    let source = Arc::new(InMemoryExtensionSource::new(vec![ui_spec(
        "ext-lock", "gated",
    )]));
    let initial = host.load(source.as_ref(), scope.clone()).await.unwrap();
    assert_eq!(initial.generation, 1);

    // Stage generation 2 and drop it without commit or abort.
    {
        let prepared = host
            .prepare_reload(source.as_ref(), &scope, None)
            .await
            .unwrap();
        assert_eq!(prepared.generation(), 2);
    }

    // Wait until async teardown begins shutting down generation 2's adapter.
    shutdown_started.notified().await;
    assert!(!shutdown_completed.load(Ordering::SeqCst));

    // A subsequent prepare_reload must block on reload_lock until gen 2 teardown finishes.
    let host_for_next = host.clone();
    let source_for_next = source.clone();
    let scope_for_next = scope.clone();
    let mut next_task = tokio::spawn(async move {
        host_for_next
            .prepare_reload(source_for_next.as_ref(), &scope_for_next, None)
            .await
            .unwrap()
    });
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), &mut next_task)
            .await
            .is_err(),
        "subsequent prepare_reload must not overlap dropped candidate teardown"
    );
    assert!(!shutdown_completed.load(Ordering::SeqCst));

    // Release gen 2 teardown -> next prepare completes with strictly greater generation 3.
    release_shutdown.notify_one();
    let next_prepared = next_task.await.unwrap();
    assert!(shutdown_completed.load(Ordering::SeqCst));
    assert_eq!(next_prepared.generation(), 3);
    let committed = host.commit_reload(next_prepared).await.unwrap();
    assert_eq!(committed.generation, 3);
    assert_eq!(host.current_generation(), 3);
}

struct BlockingLoadAdapter {
    entered_load: Arc<tokio::sync::Notify>,
    release_load: Arc<tokio::sync::Notify>,
    block_on_generation: u64,
}

#[async_trait]
impl RuntimeAdapter for BlockingLoadAdapter {
    fn runtime_kind(&self) -> &str {
        "slow"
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
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<Box<dyn AdapterGeneration>, LoomError> {
        if generation == self.block_on_generation {
            self.entered_load.notify_one();
            self.release_load.notified().await;
        }
        let mut contributions = ExtensionContributionSet::new();
        for spec in specs {
            contributions.push(ExtensionContribution::new(&spec.id, spec.origin.clone()));
        }
        Ok(Box::new(UiWritingGeneration {
            generation,
            contributions,
            shutdowns: Arc::new(AtomicUsize::new(0)),
        }))
    }
}

#[tokio::test]
async fn cancelling_prepare_reload_mid_load_rolls_back_staged_state_and_shuts_down_loaded_adapters()
{
    let ui = Arc::new(ScopedUiService::new());
    let fast_shutdowns = Arc::new(AtomicUsize::new(0));
    let fast_adapter = Arc::new(UiWritingAdapter {
        runtime: "aaa-fast".to_string(),
        descriptor_text: "fast".to_string(),
        shutdowns: fast_shutdowns.clone(),
        preview_calls: Arc::new(AtomicUsize::new(0)),
    });
    let entered_load = Arc::new(tokio::sync::Notify::new());
    let release_load = Arc::new(tokio::sync::Notify::new());
    let slow_adapter = Arc::new(BlockingLoadAdapter {
        entered_load: entered_load.clone(),
        release_load: release_load.clone(),
        block_on_generation: 2,
    });
    let host = Arc::new(
        CompositeExtensionHost::builder()
            .with_adapter(fast_adapter)
            .with_adapter(slow_adapter)
            .with_ui(ui.clone())
            .with_capability(UI_REQUEST)
            .build(),
    );

    let scope = AbiExecutionScope::root("sess-cancel");
    let source = Arc::new(InMemoryExtensionSource::new(vec![
        ui_spec("ext-fast", "aaa-fast"),
        ui_spec("ext-slow", "slow"),
    ]));
    host.load(source.as_ref(), scope.clone()).await.unwrap();
    assert_eq!(
        ui.descriptors_for_session("sess-cancel")[0].text,
        "fast:gen-1"
    );
    assert!(ui.take_updates_for_session("sess-cancel").is_some());

    // Start prepare_reload (gen 2): `aaa-fast` loads first and writes staged UI,
    // then `slow` blocks inside `load_generation`. Abort the task mid-await!
    let host_for_cancel = host.clone();
    let source_for_cancel = source.clone();
    let scope_for_cancel = scope.clone();
    let task = tokio::spawn(async move {
        let _ = host_for_cancel
            .prepare_reload(source_for_cancel.as_ref(), &scope_for_cancel, None)
            .await;
    });
    entered_load.notified().await;
    task.abort();
    let _ = task.await;

    // Live UI stays untouched, staged gen 2 is rejected by router, and fast gen 2 shuts down.
    assert_eq!(host.current_generation(), 1);
    assert_eq!(
        ui.descriptors_for_session("sess-cancel")[0].text,
        "fast:gen-1"
    );
    assert!(ui.take_updates_for_session("sess-cancel").is_none());
    let stale_call = host
        .router()
        .invoke(ServiceCall {
            service: SERVICE_UI.to_string(),
            method: "clear_descriptors".to_string(),
            params: json!({}),
            extension_id: "ext-fast".to_string(),
            generation: 2,
            scope: scope.clone(),
            cancel: CancellationToken::new(),
            lease: None,
        })
        .await;
    assert!(stale_call.is_err());

    // Subsequent reload waits for teardown, gets fresh generation 3, and commits cleanly.
    let prepared = host
        .prepare_reload(source.as_ref(), &scope, None)
        .await
        .unwrap();
    assert_eq!(fast_shutdowns.load(Ordering::SeqCst), 1);
    assert_eq!(prepared.generation(), 3);
    let report = host.commit_reload(prepared).await.unwrap();
    assert_eq!(report.generation, 3);
    assert_eq!(
        ui.descriptors_for_session("sess-cancel")[0].text,
        "fast:gen-3"
    );
}

struct RecordingUiBroker {
    reject_uri: String,
    declared: std::sync::Mutex<Vec<String>>,
    withdrawn: std::sync::Mutex<Vec<String>>,
}

#[async_trait]
impl loom_ext::abi::UiBrokerBackend for RecordingUiBroker {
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
        if declaration.uri == self.reject_uri {
            return Err(loom_ext::abi::ServiceError::InvalidParams(
                "broker rejected resource".to_string(),
            ));
        }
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
        Ok(())
    }
}

fn ui_resource(extension: &str, path: &str) -> loom_ui_contract::UiResourceDeclaration {
    loom_ui_contract::UiResourceDeclaration {
        uri: format!("ui://{extension}/{path}"),
        extension: extension.to_string(),
        title: Some(path.to_string()),
        fallback_text: format!("fallback {path}"),
        structured_content: None,
        csp: loom_ui_contract::UiCspPolicy::default(),
        permissions: Vec::new(),
    }
}

#[tokio::test]
async fn commit_generation_with_broker_withdraws_evicted_resources_and_drops_rejected_staged_resources()
 {
    use loom_ext::abi::ServiceHandler;

    let broker = Arc::new(RecordingUiBroker {
        reject_uri: "ui://ext-res/rejected".to_string(),
        declared: std::sync::Mutex::new(Vec::new()),
        withdrawn: std::sync::Mutex::new(Vec::new()),
    });
    let ui = Arc::new(ScopedUiService::new());
    ui.set_broker(broker.clone());

    let scope = AbiExecutionScope::root("sess-res");
    // Generation 1 declares a live ui:// resource.
    ui.stage_generation(1);
    ui.invoke(ServiceCall {
        service: SERVICE_UI.to_string(),
        method: "declare_resource".to_string(),
        params: json!({ "declaration": ui_resource("ext-res", "old") }),
        extension_id: "ext-res".to_string(),
        generation: 1,
        scope: scope.clone(),
        cancel: CancellationToken::new(),
        lease: None,
    })
    .await
    .unwrap();
    ui.commit_generation_with_broker(1).await;
    assert_eq!(
        ui.resources_for_session("sess-res")
            .iter()
            .map(|r| r.uri.as_str())
            .collect::<Vec<_>>(),
        vec!["ui://ext-res/old"]
    );

    // Stage generation 2 with one broker-accepted resource and one broker-rejected resource.
    ui.stage_generation(2);
    for path in ["accepted", "rejected"] {
        ui.invoke(ServiceCall {
            service: SERVICE_UI.to_string(),
            method: "declare_resource".to_string(),
            params: json!({ "declaration": ui_resource("ext-res", path) }),
            extension_id: "ext-res".to_string(),
            generation: 2,
            scope: scope.clone(),
            cancel: CancellationToken::new(),
            lease: None,
        })
        .await
        .unwrap();
    }
    // While staged, live state and broker still reflect generation 1 only.
    assert_eq!(
        ui.resources_for_session("sess-res")
            .iter()
            .map(|r| r.uri.as_str())
            .collect::<Vec<_>>(),
        vec!["ui://ext-res/old"]
    );
    assert!(broker.withdrawn.lock().unwrap().is_empty());

    // Commit generation 2: evicted gen-1 resource is withdrawn from broker,
    // accepted gen-2 resource is retained, and broker-rejected resource is dropped.
    ui.commit_generation_with_broker(2).await;
    assert_eq!(
        broker.withdrawn.lock().unwrap().as_slice(),
        &["ui://ext-res/old".to_string()]
    );
    assert_eq!(
        ui.resources_for_session("sess-res")
            .iter()
            .map(|r| r.uri.as_str())
            .collect::<Vec<_>>(),
        vec!["ui://ext-res/accepted"]
    );
}
