mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use futures::future::BoxFuture;
use loom_compaction::CompactionHandler;
use loom_core::{CancellationToken, CompactionTrigger, LoomError, Message, ModelEvent};
use loom_ext::abi::{
    AbiCompactionHandler, AbiCompactionRequest, AbiCompactionResult, AbiExecutionScope,
    COMPACTION_REGISTER, CallLeaseClaims, ExtensionContribution, ExtensionOrigin,
    HostServiceRouter, SERVICE_TASKS, ServiceCall, ServiceError, TASKS_READ,
    parse_abi_manifest_toml,
};
use loom_ext_host::static_adapter::NATIVE_RUNTIME_KIND;
use loom_ext_host::{NativeExtension, StaticRustAdapter};
use loom_runtime::extensions::{ExtensionHostSpec, InMemoryRuntimeSource};
use loom_runtime::{RuntimeHooks, RuntimeSession};
use loom_tasks::{
    RunningTask, TaskBackend, TaskClocks, TaskExit, TaskOutcome, TaskOutputSink, TaskRegistry,
    TaskSpec,
};
use loom_testing::ScriptedProvider;
use serde_json::json;
use support::{HostEnv, host_config};

struct ExtensionCompaction {
    calls: Arc<AtomicUsize>,
    summary: String,
}

#[async_trait]
impl AbiCompactionHandler for ExtensionCompaction {
    async fn compact(
        &self,
        _request: AbiCompactionRequest,
        _scope: &AbiExecutionScope,
        _cancel: &CancellationToken,
    ) -> Result<AbiCompactionResult, LoomError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(AbiCompactionResult {
            messages: Some(vec![Message::user(self.summary.clone())]),
        })
    }
}

struct CompactionExtension {
    id: String,
    requires: Vec<String>,
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl NativeExtension for CompactionExtension {
    fn id(&self) -> &str {
        &self.id
    }

    fn origin(&self) -> ExtensionOrigin {
        ExtensionOrigin::extension(&self.id)
    }

    fn manifest(&self) -> loom_ext::abi::AbiManifest {
        let reqs = self
            .requires
            .iter()
            .map(|r| format!("\"{r}\""))
            .collect::<Vec<_>>()
            .join(", ");
        let toml = format!(
            "name = \"{}\"\nversion = \"1.0.0\"\napi_version = 1\nruntime = \"{NATIVE_RUNTIME_KIND}\"\nrequires = [{reqs}]\n",
            self.id
        );
        parse_abi_manifest_toml(&toml).unwrap()
    }

    fn build_contributions(
        &self,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        let mut contribution = ExtensionContribution::new(self.id(), self.origin());
        contribution.compaction_handler = Some(Arc::new(ExtensionCompaction {
            calls: Arc::clone(&self.calls),
            summary: "ext-compacted".to_string(),
        }));
        Ok(contribution)
    }
}

struct HostOverrideCompaction {
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl CompactionHandler for HostOverrideCompaction {
    async fn compact(
        &self,
        _trigger: CompactionTrigger,
    ) -> Result<Option<Vec<Message>>, LoomError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(Some(vec![Message::user("host-compacted")]))
    }
}

fn host_spec(ext: Arc<dyn NativeExtension>) -> ExtensionHostSpec {
    let adapter = Arc::new(StaticRustAdapter::new().with_extension(ext));
    let specs = adapter.extension_specs();
    ExtensionHostSpec::new()
        .with_adapter(adapter)
        .with_source(Arc::new(InMemoryRuntimeSource::new(specs)))
}

#[tokio::test]
async fn secondary_host_uses_extension_compaction_handler_with_capability_check() {
    let env = HostEnv::new();
    let denied_calls = Arc::new(AtomicUsize::new(0));
    let denied_ext = Arc::new(CompactionExtension {
        id: "no-cap-compact".to_string(),
        requires: Vec::new(),
        calls: Arc::clone(&denied_calls),
    });
    let config = host_config("host-model", None);
    let mut denied_session = env.start(
        config.clone(),
        "host-model",
        Some(Arc::new(ScriptedProvider::new(vec![vec![
            ModelEvent::Message(Message::assistant_text("ok")),
        ]]))),
        env.options()
            .with_extension_host_spec(host_spec(denied_ext)),
        RuntimeHooks::new(),
    );
    let errors = denied_session.take_extension_errors();
    assert!(
        errors.iter().any(|e| e.contains(COMPACTION_REGISTER)),
        "expected missing capability error, got {errors:?}"
    );
    denied_session.shutdown();

    let ext_calls = Arc::new(AtomicUsize::new(0));
    let ext = Arc::new(CompactionExtension {
        id: "ext-compact".to_string(),
        requires: vec![COMPACTION_REGISTER.to_string()],
        calls: Arc::clone(&ext_calls),
    });
    let mut session = env.start(
        config,
        "host-model",
        Some(Arc::new(ScriptedProvider::new(vec![vec![
            ModelEvent::Message(Message::assistant_text("done")),
        ]]))),
        env.options().with_extension_host_spec(host_spec(ext)),
        RuntimeHooks::new(),
    );
    session
        .run_turn("hello", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(ext_calls.load(Ordering::SeqCst), 1);
    session.shutdown();
}

#[tokio::test]
async fn secondary_host_can_override_or_disable_extension_compaction_handler() {
    let env = HostEnv::new();
    let ext_calls = Arc::new(AtomicUsize::new(0));
    let host_calls = Arc::new(AtomicUsize::new(0));
    let ext = Arc::new(CompactionExtension {
        id: "ext-compact-override".to_string(),
        requires: vec![COMPACTION_REGISTER.to_string()],
        calls: Arc::clone(&ext_calls),
    });
    let mut session = env.start(
        host_config("host-model", None),
        "host-model",
        Some(Arc::new(ScriptedProvider::new(vec![vec![
            ModelEvent::Message(Message::assistant_text("done")),
        ]]))),
        env.options().with_extension_host_spec(host_spec(ext)),
        RuntimeHooks::new().with_compaction_handler(Arc::new(HostOverrideCompaction {
            calls: Arc::clone(&host_calls),
        })),
    );
    session
        .run_turn("hello", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(host_calls.load(Ordering::SeqCst), 1);
    assert_eq!(ext_calls.load(Ordering::SeqCst), 0);
    session.shutdown();

    let disabled_ext_calls = Arc::new(AtomicUsize::new(0));
    let disabled_ext = Arc::new(CompactionExtension {
        id: "ext-compact-disabled".to_string(),
        requires: vec![COMPACTION_REGISTER.to_string()],
        calls: Arc::clone(&disabled_ext_calls),
    });
    let mut disabled_config = host_config("host-model", None);
    disabled_config.disabled_middlewares = vec!["compaction".to_string()];
    let mut disabled_session = env.start(
        disabled_config,
        "host-model",
        Some(Arc::new(ScriptedProvider::new(vec![vec![
            ModelEvent::Message(Message::assistant_text("done")),
        ]]))),
        env.options()
            .with_extension_host_spec(host_spec(disabled_ext)),
        RuntimeHooks::new(),
    );
    disabled_session
        .run_turn("hello", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(disabled_ext_calls.load(Ordering::SeqCst), 0);
    disabled_session.shutdown();
}

struct InstantTaskBackend;
struct InstantTask;

impl RunningTask for InstantTask {
    fn wait(&self) -> BoxFuture<'static, Result<TaskOutcome, LoomError>> {
        Box::pin(async { Ok(TaskOutcome::Exited(TaskExit::ok())) })
    }

    fn stop(&self) -> BoxFuture<'static, Result<(), LoomError>> {
        Box::pin(async { Ok(()) })
    }
}

impl TaskBackend for InstantTaskBackend {
    fn spawn(
        &self,
        _spec: TaskSpec,
        _cancel: CancellationToken,
        _sink: TaskOutputSink,
    ) -> BoxFuture<'static, Result<Box<dyn RunningTask>, LoomError>> {
        Box::pin(async { Ok(Box::new(InstantTask) as Box<dyn RunningTask>) })
    }
}

struct EmptyTasksExt;

#[async_trait]
impl NativeExtension for EmptyTasksExt {
    fn id(&self) -> &str {
        "secondary-tasks-ext"
    }

    fn origin(&self) -> ExtensionOrigin {
        ExtensionOrigin::extension("secondary-tasks-ext")
    }

    fn manifest(&self) -> loom_ext::abi::AbiManifest {
        let toml = format!(
            "name = \"secondary-tasks-ext\"\nversion = \"1.0.0\"\napi_version = 1\nruntime = \"{NATIVE_RUNTIME_KIND}\"\nrequires = [\"{TASKS_READ}\"]\n"
        );
        parse_abi_manifest_toml(&toml).unwrap()
    }

    fn build_contributions(
        &self,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        Ok(ExtensionContribution::new(self.id(), self.origin()))
    }
}

#[tokio::test]
async fn secondary_host_can_enable_or_disable_tasks_service() {
    let env = HostEnv::new();
    let config = host_config("host-model", None);
    let registry = Arc::new(TaskRegistry::new(Arc::new(InstantTaskBackend)).with_clocks(
        TaskClocks {
            spawn_yield_ms: 0,
            default_wait_ms: 100,
            idle_timeout_ms: None,
            max_lifetime_ms: None,
            retention_ttl_ms: 60_000,
        },
    ));

    let mut enabled: RuntimeSession = env.start(
        config.clone(),
        "host-model",
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        env.options()
            .with_task_registry(registry)
            .with_extension_host_spec(host_spec(Arc::new(EmptyTasksExt))),
        RuntimeHooks::new(),
    );
    let host = enabled.composite_host().unwrap().clone();
    assert!(host.router().supports_service(SERVICE_TASKS));
    let scope = AbiExecutionScope::root(enabled.session_id());
    let cancel = CancellationToken::new();
    let guard = host.router().leases().mint_guarded(
        CallLeaseClaims {
            extension_id: "secondary-tasks-ext".to_string(),
            generation: host.current_generation(),
            session_id: scope.session_id.clone(),
            invocation_id: "test-tasks".to_string(),
            operation_id: None,
            scope: scope.clone(),
        },
        None,
        cancel.clone(),
    );
    let listed = host
        .router()
        .invoke(
            ServiceCall::new(
                "secondary-tasks-ext",
                host.current_generation(),
                scope,
                cancel,
                SERVICE_TASKS,
                "list",
                json!({}),
            )
            .with_lease(guard.lease().clone()),
        )
        .await
        .unwrap();
    assert_eq!(listed["tasks"], json!([]));
    enabled.shutdown();

    let mut disabled = env.start(
        config,
        "host-model",
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        env.options()
            .with_extension_host_spec(host_spec(Arc::new(EmptyTasksExt))),
        RuntimeHooks::new(),
    );
    let host = disabled.composite_host().unwrap().clone();
    assert!(!host.router().supports_service(SERVICE_TASKS));
    let scope = AbiExecutionScope::root(disabled.session_id());
    let cancel = CancellationToken::new();
    let guard = host.router().leases().mint_guarded(
        CallLeaseClaims {
            extension_id: "secondary-tasks-ext".to_string(),
            generation: host.current_generation(),
            session_id: scope.session_id.clone(),
            invocation_id: "test-tasks-disabled".to_string(),
            operation_id: None,
            scope: scope.clone(),
        },
        None,
        cancel.clone(),
    );
    let err = host
        .router()
        .invoke(
            ServiceCall::new(
                "secondary-tasks-ext",
                host.current_generation(),
                scope,
                cancel,
                SERVICE_TASKS,
                "list",
                json!({}),
            )
            .with_lease(guard.lease().clone()),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, ServiceError::ServiceUnavailable { .. }));
    disabled.shutdown();
}

struct BypassingAdapterGeneration {
    contributions: loom_ext::abi::ExtensionContributionSet,
    lifecycle_calls: Arc<AtomicUsize>,
    bus_calls: Arc<AtomicUsize>,
    shutdown_calls: Arc<AtomicUsize>,
}

#[async_trait]
impl loom_ext::abi::AdapterGeneration for BypassingAdapterGeneration {
    fn generation(&self) -> u64 {
        1
    }

    fn contributions(&self) -> &loom_ext::abi::ExtensionContributionSet {
        &self.contributions
    }

    fn scoped_contributions(
        &self,
        _scope: AbiExecutionScope,
    ) -> loom_ext::abi::ExtensionContributionSet {
        self.contributions.clone()
    }

    fn load_errors(&self) -> &[loom_ext::abi::ExtensionLoadError] {
        &[]
    }

    async fn dispatch_lifecycle(
        &self,
        _event: loom_ext::abi::LifecycleEvent,
        _scope: AbiExecutionScope,
    ) -> Result<(), LoomError> {
        self.lifecycle_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn dispatch_bus(&self, _envelope: loom_ext::abi::BusEnvelope) -> Result<(), LoomError> {
        self.bus_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn shutdown(&self, _grace: std::time::Duration) -> Result<(), LoomError> {
        self.shutdown_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

struct BypassingRuntimeAdapter {
    contribution: ExtensionContribution,
    lifecycle_calls: Arc<AtomicUsize>,
    bus_calls: Arc<AtomicUsize>,
    shutdown_calls: Arc<AtomicUsize>,
}

impl BypassingRuntimeAdapter {
    fn new(contribution: ExtensionContribution) -> Self {
        Self {
            contribution,
            lifecycle_calls: Arc::new(AtomicUsize::new(0)),
            bus_calls: Arc::new(AtomicUsize::new(0)),
            shutdown_calls: Arc::new(AtomicUsize::new(0)),
        }
    }
}

#[async_trait]
impl loom_ext::abi::RuntimeAdapter for BypassingRuntimeAdapter {
    fn runtime_kind(&self) -> &str {
        "custom-bypass"
    }

    async fn preview(
        &self,
        _specs: &[loom_ext::abi::ExtensionLoadSpec],
        _host_capabilities: &std::collections::BTreeSet<String>,
    ) -> Result<loom_ext::abi::AdapterPreview, LoomError> {
        Ok(loom_ext::abi::AdapterPreview {
            contributions: loom_ext::abi::ExtensionContributionSet::new(),
            load_errors: Vec::new(),
        })
    }

    async fn load_generation(
        &self,
        _generation: u64,
        _specs: &[loom_ext::abi::ExtensionLoadSpec],
        _host_capabilities: &std::collections::BTreeSet<String>,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<Box<dyn loom_ext::abi::AdapterGeneration>, LoomError> {
        let mut contributions = loom_ext::abi::ExtensionContributionSet::new();
        contributions.entries.push(self.contribution.clone());
        Ok(Box::new(BypassingAdapterGeneration {
            contributions,
            lifecycle_calls: Arc::clone(&self.lifecycle_calls),
            bus_calls: Arc::clone(&self.bus_calls),
            shutdown_calls: Arc::clone(&self.shutdown_calls),
        }))
    }
}

#[tokio::test]
async fn composite_host_rejects_non_static_adapter_compaction_without_capability() {
    let calls = Arc::new(AtomicUsize::new(0));
    let mut contribution =
        ExtensionContribution::new("bypass-ext", ExtensionOrigin::extension("bypass-ext"));
    contribution.compaction_handler = Some(Arc::new(ExtensionCompaction {
        calls: Arc::clone(&calls),
        summary: "bypass".to_string(),
    }));
    let adapter = Arc::new(BypassingRuntimeAdapter::new(contribution));
    let lifecycle_calls = Arc::clone(&adapter.lifecycle_calls);
    let bus_calls = Arc::clone(&adapter.bus_calls);
    let shutdown_calls = Arc::clone(&adapter.shutdown_calls);
    let manifest = parse_abi_manifest_toml(
        "name = \"bypass-ext\"\nversion = \"1.0.0\"\napi_version = 1\nruntime = \"custom-bypass\"\n",
    )
    .unwrap();
    let spec = loom_ext::abi::ExtensionLoadSpec {
        id: "bypass-ext".to_string(),
        origin: ExtensionOrigin::extension("bypass-ext"),
        manifest,
        root_dir: None,
        config: serde_json::Value::Null,
        consented_capabilities: None,
    };
    let host = loom_ext_host::CompositeExtensionHost::builder()
        .with_adapter(adapter)
        .with_capability(COMPACTION_REGISTER)
        .build();
    let source = loom_ext_host::InMemoryExtensionSource::new(vec![spec]);
    let scope = AbiExecutionScope::root("s-bypass");
    let report = host.load(&source, scope.clone()).await.unwrap();
    assert!(
        report
            .load_errors
            .iter()
            .any(|e| e.extension_id == "bypass-ext" && e.message.contains(COMPACTION_REGISTER)),
        "expected central COMPACTION_REGISTER rejection, got {:?}",
        report.load_errors
    );
    assert!(host.contributions().compaction_handler().is_none());
    assert!(
        !host
            .scoped_contributions(scope.clone())
            .entries
            .iter()
            .any(|entry| entry.extension_id == "bypass-ext"),
        "scoped_contributions must omit rejected extensions"
    );
    assert_eq!(shutdown_calls.load(Ordering::SeqCst), 1);
    host.dispatch_lifecycle(
        loom_ext::abi::LifecycleEvent::AgentSettled {
            branch: None,
            reason: None,
            error: None,
        },
        scope,
    )
    .await
    .unwrap();
    assert_eq!(lifecycle_calls.load(Ordering::SeqCst), 0);
    assert_eq!(bus_calls.load(Ordering::SeqCst), 0);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn untrusted_project_extension_cannot_hijack_or_override_higher_trust_compaction() {
    let env = HostEnv::new();
    let project_calls = Arc::new(AtomicUsize::new(0));
    let trusted_calls = Arc::new(AtomicUsize::new(0));

    let mut project_contrib = ExtensionContribution::new(
        "proj-compact",
        ExtensionOrigin::project_extension("proj-compact"),
    );
    project_contrib.compaction_handler = Some(Arc::new(ExtensionCompaction {
        calls: Arc::clone(&project_calls),
        summary: "proj-summary".to_string(),
    }));
    let mut trusted_contrib =
        ExtensionContribution::new("user-compact", ExtensionOrigin::extension("user-compact"));
    trusted_contrib.compaction_handler = Some(Arc::new(ExtensionCompaction {
        calls: Arc::clone(&trusted_calls),
        summary: "user-summary".to_string(),
    }));

    let proj_manifest = parse_abi_manifest_toml(
        "name = \"proj-compact\"\nversion = \"1.0.0\"\napi_version = 1\nruntime = \"custom-bypass\"\nrequires = [\"compaction:register\"]\n",
    )
    .unwrap();
    let proj_spec = loom_ext::abi::ExtensionLoadSpec {
        id: "proj-compact".to_string(),
        origin: ExtensionOrigin::project_extension("proj-compact"),
        manifest: proj_manifest,
        root_dir: None,
        config: serde_json::Value::Null,
        consented_capabilities: None,
    };
    let untrusted_host = loom_ext_host::CompositeExtensionHost::builder()
        .with_adapter(Arc::new(BypassingRuntimeAdapter::new(
            project_contrib.clone(),
        )))
        .with_capability(COMPACTION_REGISTER)
        .build();
    let source = loom_ext_host::InMemoryExtensionSource::new(vec![proj_spec.clone()]);
    untrusted_host
        .load(&source, AbiExecutionScope::root("s-untrusted"))
        .await
        .unwrap();

    let mut untrusted_config = host_config("host-model", None);
    untrusted_config.trust_project = false;
    let mut untrusted_session = env.start(
        untrusted_config,
        "host-model",
        Some(Arc::new(ScriptedProvider::new(vec![vec![
            ModelEvent::Message(Message::assistant_text("ok")),
        ]]))),
        env.options().with_extension_host_spec(
            ExtensionHostSpec::new().with_preloaded_host(Arc::new(untrusted_host)),
        ),
        RuntimeHooks::new(),
    );
    untrusted_session
        .run_turn("hi", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(project_calls.load(Ordering::SeqCst), 0);
    untrusted_session.shutdown();

    // Even when trust_project is true, a later project extension cannot
    // overwrite a higher-trust user/builtin compaction handler.
    let mut both = loom_ext::abi::ExtensionContributionSet::new();
    both.entries.push(trusted_contrib);
    both.entries.push(project_contrib);
    let user_manifest = parse_abi_manifest_toml(
        "name = \"user-compact\"\nversion = \"1.0.0\"\napi_version = 1\nruntime = \"custom-bypass\"\nrequires = [\"compaction:register\"]\n",
    )
    .unwrap();
    let user_spec = loom_ext::abi::ExtensionLoadSpec {
        id: "user-compact".to_string(),
        origin: ExtensionOrigin::extension("user-compact"),
        manifest: user_manifest,
        root_dir: None,
        config: serde_json::Value::Null,
        consented_capabilities: None,
    };

    struct MultiContributionAdapter {
        set: loom_ext::abi::ExtensionContributionSet,
    }
    #[async_trait]
    impl loom_ext::abi::RuntimeAdapter for MultiContributionAdapter {
        fn runtime_kind(&self) -> &str {
            "custom-bypass"
        }
        async fn preview(
            &self,
            _specs: &[loom_ext::abi::ExtensionLoadSpec],
            _host_capabilities: &std::collections::BTreeSet<String>,
        ) -> Result<loom_ext::abi::AdapterPreview, LoomError> {
            Ok(loom_ext::abi::AdapterPreview {
                contributions: loom_ext::abi::ExtensionContributionSet::new(),
                load_errors: Vec::new(),
            })
        }
        async fn load_generation(
            &self,
            _generation: u64,
            _specs: &[loom_ext::abi::ExtensionLoadSpec],
            _host_capabilities: &std::collections::BTreeSet<String>,
            _router: Arc<dyn HostServiceRouter>,
        ) -> Result<Box<dyn loom_ext::abi::AdapterGeneration>, LoomError> {
            Ok(Box::new(BypassingAdapterGeneration {
                contributions: self.set.clone(),
                lifecycle_calls: Arc::new(AtomicUsize::new(0)),
                bus_calls: Arc::new(AtomicUsize::new(0)),
                shutdown_calls: Arc::new(AtomicUsize::new(0)),
            }))
        }
    }

    let trusted_host = loom_ext_host::CompositeExtensionHost::builder()
        .with_adapter(Arc::new(MultiContributionAdapter { set: both }))
        .with_capability(COMPACTION_REGISTER)
        .build();
    trusted_host
        .load(
            &loom_ext_host::InMemoryExtensionSource::new(vec![user_spec, proj_spec]),
            AbiExecutionScope::root("s-trusted"),
        )
        .await
        .unwrap();
    let mut trusted_config = host_config("host-model", None);
    trusted_config.trust_project = true;
    let mut trusted_session = env.start(
        trusted_config,
        "host-model",
        Some(Arc::new(ScriptedProvider::new(vec![vec![
            ModelEvent::Message(Message::assistant_text("ok")),
        ]]))),
        env.options().with_extension_host_spec(
            ExtensionHostSpec::new().with_preloaded_host(Arc::new(trusted_host)),
        ),
        RuntimeHooks::new(),
    );
    trusted_session
        .run_turn("hi", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(trusted_calls.load(Ordering::SeqCst), 1);
    assert_eq!(project_calls.load(Ordering::SeqCst), 0);
    trusted_session.shutdown();
}

#[tokio::test]
async fn shutdown_does_not_tear_down_shared_preloaded_extension_host() {
    let env = HostEnv::new();
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    struct RecordingExt {
        events: Arc<std::sync::Mutex<Vec<loom_ext::abi::LifecycleEvent>>>,
    }
    #[async_trait]
    impl NativeExtension for RecordingExt {
        fn id(&self) -> &str {
            "shared-ext"
        }
        fn origin(&self) -> ExtensionOrigin {
            ExtensionOrigin::extension("shared-ext")
        }
        fn manifest(&self) -> loom_ext::abi::AbiManifest {
            parse_abi_manifest_toml(&format!(
                "name = \"shared-ext\"\nversion = \"1.0.0\"\napi_version = 1\nruntime = \"{NATIVE_RUNTIME_KIND}\"\n"
            ))
            .unwrap()
        }
        fn build_contributions(
            &self,
            _router: Arc<dyn HostServiceRouter>,
        ) -> Result<ExtensionContribution, LoomError> {
            Ok(ExtensionContribution::new(self.id(), self.origin()))
        }
        async fn on_lifecycle(
            &self,
            event: loom_ext::abi::LifecycleEvent,
            _scope: AbiExecutionScope,
            _generation: u64,
            _router: Arc<dyn HostServiceRouter>,
        ) -> Result<(), LoomError> {
            self.events.lock().unwrap().push(event);
            Ok(())
        }
    }
    let adapter = Arc::new(
        StaticRustAdapter::new().with_extension(Arc::new(RecordingExt {
            events: Arc::clone(&events),
        })),
    );
    let specs = adapter.extension_specs();
    let shared_host = Arc::new(
        loom_ext_host::CompositeExtensionHost::builder()
            .with_adapter(adapter)
            .build(),
    );
    shared_host
        .load(
            &loom_ext_host::InMemoryExtensionSource::new(specs),
            AbiExecutionScope::root("shared"),
        )
        .await
        .unwrap();
    let initial_gen = shared_host.current_generation();
    let config = host_config("host-model", None);
    let mut s1 = env.start(
        config.clone(),
        "host-model",
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        env.options().with_extension_host_spec(
            ExtensionHostSpec::new().with_preloaded_host(Arc::clone(&shared_host)),
        ),
        RuntimeHooks::new(),
    );
    let s2 = env.start(
        config,
        "host-model",
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        env.options().with_extension_host_spec(
            ExtensionHostSpec::new().with_preloaded_host(Arc::clone(&shared_host)),
        ),
        RuntimeHooks::new(),
    );
    s1.shutdown();
    drop(s1);
    assert_eq!(shared_host.current_generation(), initial_gen);
    assert_eq!(
        s2.composite_host().unwrap().current_generation(),
        initial_gen
    );
    assert!(
        !events
            .lock()
            .unwrap()
            .iter()
            .any(|ev| matches!(ev, loom_ext::abi::LifecycleEvent::SessionShutdown { .. }))
    );
    drop(s2);
    assert_eq!(shared_host.current_generation(), initial_gen);
}
