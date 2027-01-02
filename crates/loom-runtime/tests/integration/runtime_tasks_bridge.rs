#![cfg(all(feature = "extensions", feature = "tasks"))]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::future::BoxFuture;
use loom_core::{CancellationToken, LoomError};
use loom_ext::abi::{
    AbiExecutionScope, AbiManifest, CallLeaseClaims, ExtensionContribution, ExtensionLoadSpec,
    ExtensionOrigin, HostServiceRouter, LifecycleEvent, SERVICE_TASKS, ServiceCall, ServiceError,
    TASKS_READ, parse_abi_manifest_toml,
};
use loom_ext_host::static_adapter::NATIVE_RUNTIME_KIND;
use loom_ext_host::{NativeExtension, StaticRustAdapter};
use loom_runtime::extensions::{ExtensionHostSpec, InMemoryRuntimeSource};
use loom_runtime::{
    EnvKeys, ProviderModelConfig, ProviderSettings, ResolvedModel, RuntimeConfig, RuntimeHooks,
    RuntimeSession, SessionOptions, SessionPaths, build_catalog, no_env, resolve_model,
};
use loom_session::SessionStore;
use loom_tasks::{
    LaunchAuthorityDescriptor, RunningTask, TaskBackend, TaskClocks, TaskExit, TaskOutcome,
    TaskOutputSink, TaskRegistry, TaskSpec,
};
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};
use serde_json::json;

struct FakeRunningTask {
    sink: TaskOutputSink,
    stopped: Arc<AtomicBool>,
    done: Arc<tokio::sync::Notify>,
}

impl RunningTask for FakeRunningTask {
    fn wait(&self) -> BoxFuture<'static, Result<TaskOutcome, LoomError>> {
        let sink = self.sink.clone();
        let stopped = Arc::clone(&self.stopped);
        let done = Arc::clone(&self.done);
        Box::pin(async move {
            sink.push(b"chunk-one");
            done.notified().await;
            if stopped.load(Ordering::SeqCst) {
                Ok(TaskOutcome::Cancelled(
                    loom_tasks::TaskCancelReason::Requested,
                ))
            } else {
                Ok(TaskOutcome::Exited(TaskExit::ok()))
            }
        })
    }

    fn stop(&self) -> BoxFuture<'static, Result<(), LoomError>> {
        let stopped = Arc::clone(&self.stopped);
        let done = Arc::clone(&self.done);
        Box::pin(async move {
            stopped.store(true, Ordering::SeqCst);
            done.notify_waiters();
            Ok(())
        })
    }
}

struct FakeTaskBackend {
    done: Arc<tokio::sync::Notify>,
}

impl TaskBackend for FakeTaskBackend {
    fn spawn(
        &self,
        _spec: TaskSpec,
        _cancel: CancellationToken,
        sink: TaskOutputSink,
    ) -> BoxFuture<'static, Result<Box<dyn RunningTask>, LoomError>> {
        let done = Arc::clone(&self.done);
        Box::pin(async move {
            Ok(Box::new(FakeRunningTask {
                sink,
                stopped: Arc::new(AtomicBool::new(false)),
                done,
            }) as Box<dyn RunningTask>)
        })
    }
}

fn extension_spec_for(ext: Arc<dyn NativeExtension>) -> ExtensionHostSpec {
    let adapter = Arc::new(StaticRustAdapter::new().with_extension(ext));
    let specs: Vec<ExtensionLoadSpec> = adapter.extension_specs();
    ExtensionHostSpec::new()
        .with_adapter(adapter)
        .with_source(Arc::new(InMemoryRuntimeSource::new(specs)))
}

fn test_config(context_window: usize) -> RuntimeConfig {
    let mut config = RuntimeConfig {
        model: Some("alias-model".to_string()),
        provider: Some("fake".to_string()),
        ..RuntimeConfig::default()
    };
    config.providers.insert(
        "fake".to_string(),
        ProviderSettings {
            kind: "openai".to_string(),
            models: vec![ProviderModelConfig {
                id: "alias-model".to_string(),
                context_window: Some(context_window),
                max_output_tokens: Some(context_window.min(64)),
                ..ProviderModelConfig::default()
            }],
            ..ProviderSettings::default()
        },
    );
    config
}

fn resolve_test_model(config: &RuntimeConfig) -> ResolvedModel {
    let catalog = build_catalog(config);
    resolve_model(
        config,
        &catalog,
        &EnvKeys::new("TEST_MODEL", "TEST_PROVIDER", "TEST_BASE_URL"),
        "alias-model",
        &no_env,
    )
    .unwrap()
}

fn test_paths(dir: &tempfile::TempDir) -> SessionPaths {
    SessionPaths::new(dir.path().join("ws"), ".test-state").with_config_dir(dir.path().join("cfg"))
}

#[tokio::test]
async fn tasks_bridge_isolates_pruned_tasks_survives_set_hooks_tracks_switch_and_unregisters() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(MemorySessionStore::new());
    let blob = Arc::new(MemoryBlobStore::new());
    let config = test_config(4096);
    let resolved = resolve_test_model(&config);
    let done = Arc::new(tokio::sync::Notify::new());
    let registry = Arc::new(
        TaskRegistry::new(Arc::new(FakeTaskBackend {
            done: Arc::clone(&done),
        }))
        .with_limits(loom_tasks::TaskLimits {
            progress_min_interval_ms: 0,
            ..Default::default()
        })
        .with_clocks(TaskClocks {
            spawn_yield_ms: 0,
            default_wait_ms: 50,
            idle_timeout_ms: None,
            max_lifetime_ms: None,
            retention_ttl_ms: 0,
        }),
    );
    let events_b = Arc::new(Mutex::new(Vec::new()));
    let scopes_b = Arc::new(Mutex::new(Vec::new()));
    struct ScopeRecorderExt {
        id: String,
        requires: Vec<String>,
        events: Arc<Mutex<Vec<LifecycleEvent>>>,
        scopes: Arc<Mutex<Vec<AbiExecutionScope>>>,
    }
    #[async_trait]
    impl NativeExtension for ScopeRecorderExt {
        fn id(&self) -> &str {
            &self.id
        }
        fn origin(&self) -> ExtensionOrigin {
            ExtensionOrigin::extension(&self.id)
        }
        fn manifest(&self) -> AbiManifest {
            let reqs = self
                .requires
                .iter()
                .map(|r| format!("\"{r}\""))
                .collect::<Vec<_>>()
                .join(", ");
            parse_abi_manifest_toml(&format!(
                "name = \"{}\"\nversion = \"1.0.0\"\napi_version = 1\nruntime = \"{NATIVE_RUNTIME_KIND}\"\nrequires = [{reqs}]\n",
                self.id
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
            event: LifecycleEvent,
            scope: AbiExecutionScope,
            _generation: u64,
            _router: Arc<dyn HostServiceRouter>,
        ) -> Result<(), LoomError> {
            self.events.lock().unwrap().push(event);
            self.scopes.lock().unwrap().push(scope);
            Ok(())
        }
    }

    let other_session_id = store.create().unwrap().id;
    let mut session = RuntimeSession::new(
        test_paths(&dir),
        config,
        resolved,
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        SessionOptions::new()
            .with_session_store(store)
            .with_blob_store(blob)
            .with_task_registry(Arc::clone(&registry))
            .with_extension_host_spec(extension_spec_for(Arc::new(ScopeRecorderExt {
                id: "ro-tasks".to_string(),
                requires: vec![TASKS_READ.to_string()],
                events: Arc::clone(&events_b),
                scopes: Arc::clone(&scopes_b),
            }))),
        RuntimeHooks::new(),
    )
    .unwrap();
    let initial_id = session.session_id().to_string();
    assert_eq!(registry.observer_count(), 1);
    let host = session.composite_host().unwrap().clone();
    let router = host.router();
    let generation = host.current_generation();

    // `set_hooks` must not wipe runtime bridge observer.
    registry.set_hooks(loom_core::HookRegistry::new());

    let lease = router.leases().mint_guarded(
        CallLeaseClaims {
            extension_id: "ro-tasks".to_string(),
            generation,
            session_id: initial_id.clone(),
            invocation_id: "test-ro-tasks".to_string(),
            operation_id: Some("tasks".to_string()),
            scope: AbiExecutionScope::root(&initial_id),
        },
        None,
        CancellationToken::new(),
    );
    let call = |method: &str, params, cancel| {
        ServiceCall::new(
            "ro-tasks",
            generation,
            AbiExecutionScope::root(&initial_id),
            cancel,
            SERVICE_TASKS,
            method,
            params,
        )
        .with_lease(lease.lease().clone())
    };
    let task_spec = |sid: &str, label: &str| {
        TaskSpec::new(
            sid,
            "job",
            label,
            json!({}),
            LaunchAuthorityDescriptor::new(sid, "t", "d", 1),
        )
    };
    // Foreign task ends & is pruned immediately (retention_ttl_ms = 0).
    let foreign = registry
        .spawn(task_spec("foreign-session", "f"))
        .await
        .unwrap();
    registry
        .stop("foreign-session", foreign.record.id.as_str())
        .await
        .unwrap();
    registry.prune_expired();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!events_b.lock().unwrap().iter().any(|ev| matches!(
        ev,
        LifecycleEvent::TaskEnded { task_id, .. } if task_id == foreign.record.id.as_str()
    )));
    // Read-only extension can read_output with wait_ms = u64::MAX, denied send_input/stop.
    let own = registry.spawn(task_spec(&initial_id, "own")).await.unwrap();
    let read = router
        .invoke(call(
            "read_output",
            json!({ "task_id": own.record.id.as_str(), "cursor": 0, "wait_ms": 500 }),
            CancellationToken::new(),
        ))
        .await
        .unwrap();
    assert_eq!(read["output"], "chunk-one");
    let wait_cancel = CancellationToken::new();
    let wait_trigger = wait_cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        wait_trigger.cancel();
    });
    let wait_err = tokio::time::timeout(
        Duration::from_secs(2),
        router.invoke(call(
            "read_output",
            json!({ "task_id": own.record.id.as_str(), "cursor": read["next_cursor"], "wait_ms": u64::MAX }),
            wait_cancel,
        )),
    )
    .await
    .expect("read_output wait with u64::MAX must cancel promptly")
    .unwrap_err();
    assert!(matches!(wait_err, ServiceError::Cancelled));
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(events_b.lock().unwrap().iter().any(|ev| matches!(
        ev,
        LifecycleEvent::TaskProgress { task_id, .. } if task_id == own.record.id.as_str()
    )));
    let denied = router
        .invoke(call(
            "send_input",
            json!({ "task_id": own.record.id.as_str(), "data": "hi" }),
            CancellationToken::new(),
        ))
        .await
        .unwrap_err();
    assert!(matches!(denied, ServiceError::CapabilityDenied { .. }));
    // switch_session updates bridge hook ownership and live scope.
    session.switch_session(&other_session_id).await.unwrap();
    let switched = registry
        .spawn(task_spec(&other_session_id, "sw"))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(events_b.lock().unwrap().iter().any(|ev| matches!(
        ev,
        LifecycleEvent::TaskSpawned { task_id } if task_id == switched.record.id.as_str()
    )));
    assert!(
        scopes_b
            .lock()
            .unwrap()
            .iter()
            .any(|s| s.session_id == other_session_id)
    );

    let _ = registry.stop(&initial_id, own.record.id.as_str()).await;
    let _ = registry
        .stop(&other_session_id, switched.record.id.as_str())
        .await;
    session.shutdown();
    assert_eq!(registry.observer_count(), 0);
}

#[tokio::test]
async fn reset_to_new_session_cancels_old_tasks_and_notifies_background_hook() {
    type BranchChanges = Arc<Mutex<Vec<(String, Option<String>)>>>;

    struct RecordingBackgroundHook {
        branch_changes: BranchChanges,
    }

    impl loom_runtime::session::BackgroundInputHook for RecordingBackgroundHook {
        fn on_branch_changed(&self, session_id: &str, new_head: Option<&str>) {
            self.branch_changes
                .lock()
                .unwrap()
                .push((session_id.to_string(), new_head.map(str::to_string)));
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(MemorySessionStore::new());
    let blob = Arc::new(MemoryBlobStore::new());
    let config = test_config(4096);
    let resolved = resolve_test_model(&config);
    let done = Arc::new(tokio::sync::Notify::new());
    let registry = Arc::new(
        TaskRegistry::new(Arc::new(FakeTaskBackend {
            done: Arc::clone(&done),
        }))
        .with_clocks(TaskClocks {
            spawn_yield_ms: 0,
            default_wait_ms: 50,
            idle_timeout_ms: None,
            max_lifetime_ms: None,
            retention_ttl_ms: 60_000,
        }),
    );
    let branch_changes = Arc::new(Mutex::new(Vec::new()));
    let mut hooks = RuntimeHooks::new();
    hooks.lifecycle.background_input_hook = Some(Arc::new(RecordingBackgroundHook {
        branch_changes: Arc::clone(&branch_changes),
    }));

    let mut session = RuntimeSession::new(
        test_paths(&dir),
        config,
        resolved,
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        SessionOptions::new()
            .with_session_store(store)
            .with_blob_store(blob)
            .with_task_registry(Arc::clone(&registry))
            .without_extensions(),
        hooks,
    )
    .unwrap();
    let old_id = session.session_id().to_string();
    let spawned = registry
        .spawn(TaskSpec::new(
            &old_id,
            "job",
            "detached",
            json!({}),
            LaunchAuthorityDescriptor::new(&old_id, "t", "d", 1),
        ))
        .await
        .unwrap();
    assert_eq!(registry.active_count(&old_id), 1);

    let new_id = session.reset_to_new_session().unwrap();
    assert_ne!(new_id, old_id);
    assert_eq!(
        *branch_changes.lock().unwrap(),
        vec![(old_id.clone(), None)]
    );

    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(registry.active_count(&old_id), 0);
    let record = registry
        .get(&old_id, spawned.record.id.as_str())
        .expect("task record remains inspectable");
    assert!(
        matches!(record.state, loom_tasks::TaskState::Cancelled { .. }),
        "expected cancelled status for old session task, got {:?}",
        record.state
    );
}
