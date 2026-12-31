#![cfg(all(feature = "extensions", feature = "tasks"))]

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::future::BoxFuture;
use loom_core::{
    AgentEndReason, CancellationToken, Hook, HookEvent, LoomError, Message, ModelEvent, Usage,
    Verdict,
};
use loom_ext::abi::{
    AbiExecutionScope, AbiManifest, ExtensionContribution, ExtensionLoadSpec, ExtensionOrigin,
    HostServiceRouter, LifecycleEvent, SERVICE_TASKS, ServiceCall, ServiceError,
    SessionShutdownReason, SessionStartReason, TASKS_READ, TASKS_WRITE, parse_abi_manifest_toml,
};
use loom_ext_host::static_adapter::NATIVE_RUNTIME_KIND;
use loom_ext_host::{NativeExtension, StaticRustAdapter};
use loom_resources::SkillLoadCache;
use loom_runtime::extensions::{ExtensionHostSpec, InMemoryRuntimeSource};
use loom_runtime::{
    EnvKeys, ProviderModelConfig, ProviderSettings, ResolvedModel, RuntimeConfig, RuntimeHooks,
    RuntimeSession, SessionOptions, SessionPaths, build_catalog, no_env, resolve_model,
};
use loom_session::{EntryKind, Summarizer};
use loom_tasks::{
    LaunchAuthorityDescriptor, RunningTask, TaskBackend, TaskClocks, TaskExit, TaskOutcome,
    TaskOutputSink, TaskRegistry, TaskSpec,
};
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};
use serde_json::json;

struct LifecycleRecorderExtension {
    id: String,
    requires: Vec<String>,
    events: Arc<Mutex<Vec<LifecycleEvent>>>,
}

#[async_trait]
impl NativeExtension for LifecycleRecorderExtension {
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
        Ok(ExtensionContribution::new(self.id(), self.origin()))
    }

    async fn on_lifecycle(
        &self,
        event: LifecycleEvent,
        _scope: AbiExecutionScope,
        _generation: u64,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<(), LoomError> {
        self.events.lock().unwrap().push(event);
        Ok(())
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
    config.compaction = Some(loom_runtime::CompactionSettings {
        reserve_ratio: Some(0.0),
        keep_turns: Some(1),
        keep_recent_tokens: Some(1),
    });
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

fn seed_messages(session: &RuntimeSession) {
    session
        .commit_entries(
            vec![
                EntryKind::Message {
                    message: Message::user("first question with enough text for compaction"),
                },
                EntryKind::Message {
                    message: Message::assistant_text(
                        "first answer with enough text for compaction",
                    ),
                },
                EntryKind::Message {
                    message: Message::user("second question with enough text for compaction"),
                },
                EntryKind::Message {
                    message: Message::assistant_text(
                        "second answer with enough text for compaction",
                    ),
                },
            ],
            loom_session::DurabilityLevel::Process,
        )
        .unwrap();
}

struct RecordingCompactionHook {
    before_calls: Arc<AtomicUsize>,
    summary_calls: Arc<AtomicUsize>,
    deny_before: bool,
    claim_summary: Option<String>,
    events: Arc<Mutex<Vec<HookEvent>>>,
}

#[async_trait]
impl Hook for RecordingCompactionHook {
    async fn compact_before(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _messages: &[Message],
    ) -> Result<Verdict, LoomError> {
        self.before_calls.fetch_add(1, Ordering::SeqCst);
        if self.deny_before {
            Ok(Verdict::Deny {
                reason: "blocked by hook".to_string(),
            })
        } else {
            Ok(Verdict::Continue)
        }
    }

    async fn compact_summary(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _messages: &[Message],
    ) -> Result<Option<String>, LoomError> {
        self.summary_calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.claim_summary.clone())
    }

    async fn on_event(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        event: &HookEvent,
    ) -> Result<(), LoomError> {
        self.events.lock().unwrap().push(event.clone());
        Ok(())
    }
}

struct StubSummarizer {
    calls: Arc<AtomicUsize>,
    text: String,
}

#[async_trait]
impl Summarizer for StubSummarizer {
    async fn summarize(&self, _messages: &[Message]) -> Result<String, LoomError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.text.clone())
    }
}

#[test]
fn extension_observes_resume_start_reason_and_idempotent_shutdown() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(MemorySessionStore::new());
    let blob = Arc::new(MemoryBlobStore::new());
    let config = test_config(4096);
    let resolved = resolve_test_model(&config);
    let provider: Arc<dyn loom_core::ModelProvider> = Arc::new(ScriptedProvider::new(vec![]));

    let initial_events = Arc::new(Mutex::new(Vec::new()));
    let initial_ext = Arc::new(LifecycleRecorderExtension {
        id: "life-ext".to_string(),
        requires: Vec::new(),
        events: Arc::clone(&initial_events),
    });
    let options = SessionOptions::new()
        .with_session_store(store.clone())
        .with_blob_store(blob.clone())
        .with_extension_host_spec(extension_spec_for(initial_ext));
    let mut session = RuntimeSession::new(
        test_paths(&dir),
        config.clone(),
        resolved.clone(),
        Some(Arc::clone(&provider)),
        options,
        RuntimeHooks::new(),
    )
    .unwrap();
    let session_id = session.session_id().to_string();

    {
        let recorded = initial_events.lock().unwrap();
        assert!(recorded.iter().any(|ev| matches!(
            ev,
            LifecycleEvent::SessionStart {
                reason: SessionStartReason::Initial,
                ..
            }
        )));
    }

    session.shutdown();
    session.shutdown();
    drop(session);

    let shutdown_count = initial_events
        .lock()
        .unwrap()
        .iter()
        .filter(|ev| {
            matches!(
                ev,
                LifecycleEvent::SessionShutdown {
                    reason: SessionShutdownReason::Shutdown
                }
            )
        })
        .count();
    assert_eq!(shutdown_count, 1, "shutdown event must fire exactly once");

    let resume_events = Arc::new(Mutex::new(Vec::new()));
    let resume_ext = Arc::new(LifecycleRecorderExtension {
        id: "life-ext".to_string(),
        requires: Vec::new(),
        events: Arc::clone(&resume_events),
    });
    let resume_options = SessionOptions::new()
        .with_session_store(store)
        .with_blob_store(blob)
        .with_extension_host_spec(extension_spec_for(resume_ext));
    let mut resumed = RuntimeSession::resume(
        test_paths(&dir),
        config,
        resolved,
        &session_id,
        Some(provider),
        resume_options,
        RuntimeHooks::new(),
    )
    .unwrap();

    assert!(resume_events.lock().unwrap().iter().any(|ev| matches!(
        ev,
        LifecycleEvent::SessionStart {
            reason: SessionStartReason::Resume,
            session_id: Some(id),
        } if id == &session_id
    )));

    resumed.shutdown();
    assert_eq!(
        resume_events
            .lock()
            .unwrap()
            .iter()
            .filter(|ev| matches!(
                ev,
                LifecycleEvent::SessionShutdown {
                    reason: SessionShutdownReason::Shutdown
                }
            ))
            .count(),
        1
    );
}

#[tokio::test]
async fn auto_and_manual_compaction_invoke_before_and_summary_hooks() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(MemorySessionStore::new());
    let blob = Arc::new(MemoryBlobStore::new());
    let config = test_config(1);
    let resolved = resolve_test_model(&config);
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("ok"),
    )]]));

    let before_calls = Arc::new(AtomicUsize::new(0));
    let summary_calls = Arc::new(AtomicUsize::new(0));
    let hook_events = Arc::new(Mutex::new(Vec::new()));
    let summarizer_calls = Arc::new(AtomicUsize::new(0));
    let hooks = RuntimeHooks::new()
        .with_session_compaction(true)
        .without_hard_input_limit()
        .with_hook(Arc::new(RecordingCompactionHook {
            before_calls: Arc::clone(&before_calls),
            summary_calls: Arc::clone(&summary_calls),
            deny_before: false,
            claim_summary: Some("claimed summary".to_string()),
            events: Arc::clone(&hook_events),
        }));
    let options = SessionOptions::new()
        .with_session_store(store.clone())
        .with_blob_store(blob.clone())
        .with_summarizer(Arc::new(StubSummarizer {
            calls: Arc::clone(&summarizer_calls),
            text: "fallback".to_string(),
        }));
    let mut session = RuntimeSession::new(
        test_paths(&dir),
        config.clone(),
        resolved.clone(),
        Some(provider),
        options,
        hooks,
    )
    .unwrap();
    seed_messages(&session);

    // Automatic threshold compaction invokes compact.before and compact.summary.
    let reason = session
        .run_turn("trigger auto", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert!(before_calls.load(Ordering::SeqCst) >= 1);
    assert!(summary_calls.load(Ordering::SeqCst) >= 1);
    assert_eq!(
        summarizer_calls.load(Ordering::SeqCst),
        0,
        "claimed summary should bypass default summarizer"
    );
    let auto_after_count = hook_events
        .lock()
        .unwrap()
        .iter()
        .filter(|ev| matches!(ev, HookEvent::CompactAfter { .. }))
        .count();
    assert_eq!(
        auto_after_count, 1,
        "auto compaction must emit CompactAfter exactly once"
    );

    // Manual compaction with deny verdict returns Ok(None) without calling summarizer.
    let deny_before_calls = Arc::new(AtomicUsize::new(0));
    let deny_summary_calls = Arc::new(AtomicUsize::new(0));
    let deny_summarizer_calls = Arc::new(AtomicUsize::new(0));
    let deny_hooks = RuntimeHooks::new().with_hook(Arc::new(RecordingCompactionHook {
        before_calls: Arc::clone(&deny_before_calls),
        summary_calls: Arc::clone(&deny_summary_calls),
        deny_before: true,
        claim_summary: None,
        events: Arc::new(Mutex::new(Vec::new())),
    }));
    let deny_options = SessionOptions::new()
        .with_session_store(store.clone())
        .with_blob_store(blob)
        .with_summarizer(Arc::new(StubSummarizer {
            calls: Arc::clone(&deny_summarizer_calls),
            text: "should-not-run".to_string(),
        }));
    let mut deny_session = RuntimeSession::new(
        test_paths(&dir),
        config,
        resolved,
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        deny_options,
        deny_hooks,
    )
    .unwrap();
    seed_messages(&deny_session);
    let entry = deny_session.compact(true).await.unwrap();
    assert!(entry.is_none());
    assert_eq!(deny_before_calls.load(Ordering::SeqCst), 1);
    assert_eq!(deny_summary_calls.load(Ordering::SeqCst), 0);
    assert_eq!(deny_summarizer_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn record_usage_attributes_message_model_instead_of_resolved_alias() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(MemorySessionStore::new());
    let blob = Arc::new(MemoryBlobStore::new());
    let config = test_config(4096);
    let resolved = resolve_test_model(&config);
    let mut msg = Message::assistant_text("routed reply");
    msg.model = Some("routed-real-model-v2".to_string());
    msg.usage = Some(Usage {
        input_tokens: 120,
        output_tokens: 30,
        ..Usage::default()
    });
    let mut blank_model_msg = Message::assistant_text("alias reply");
    blank_model_msg.model = Some("   ".to_string());
    blank_model_msg.usage = Some(Usage {
        input_tokens: 10,
        output_tokens: 5,
        ..Usage::default()
    });
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(msg)],
        vec![ModelEvent::Message(blank_model_msg)],
    ]));
    let options = SessionOptions::new()
        .with_session_store(store)
        .with_blob_store(blob);
    let mut session = RuntimeSession::new(
        test_paths(&dir),
        config,
        resolved,
        Some(provider),
        options,
        RuntimeHooks::new(),
    )
    .unwrap();

    session
        .run_turn("first", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    session
        .run_turn("second", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();

    let totals = session.usage_totals().unwrap();
    assert!(
        totals
            .iter()
            .any(|t| t.model.as_deref() == Some("routed-real-model-v2")
                && t.input_tokens == 120
                && t.output_tokens == 30),
        "expected routed model attribution in {totals:?}"
    );
    assert!(
        totals
            .iter()
            .any(|t| t.model.as_deref() == Some("alias-model")
                && t.input_tokens == 10
                && t.output_tokens == 5),
        "expected fallback to resolved model for blank message.model in {totals:?}"
    );
}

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

#[tokio::test]
async fn tasks_service_enforces_capabilities_isolation_and_bridges_lifecycle_events() {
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
            default_wait_ms: 200,
            idle_timeout_ms: None,
            max_lifetime_ms: None,
            retention_ttl_ms: 60_000,
        }),
    );

    let lifecycle_events = Arc::new(Mutex::new(Vec::new()));
    let ext = Arc::new(LifecycleRecorderExtension {
        id: "tasks-ext".to_string(),
        requires: vec![TASKS_READ.to_string(), TASKS_WRITE.to_string()],
        events: Arc::clone(&lifecycle_events),
    });
    let options = SessionOptions::new()
        .with_session_store(store)
        .with_blob_store(blob)
        .with_task_registry(Arc::clone(&registry))
        .with_extension_host_spec(extension_spec_for(ext));
    let mut session = RuntimeSession::new(
        test_paths(&dir),
        config,
        resolved,
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        options,
        RuntimeHooks::new(),
    )
    .unwrap();
    let session_id = session.session_id().to_string();
    let host = session.composite_host().unwrap().clone();
    let router = host.router();
    let generation = host.current_generation();
    assert!(router.supports_service(SERVICE_TASKS));

    // Spawn one task owned by this session and one owned by another session.
    let own_task = registry
        .spawn(TaskSpec::new(
            &session_id,
            "job",
            "own",
            json!({}),
            LaunchAuthorityDescriptor::new(&session_id, "test", "d1", 1),
        ))
        .await
        .unwrap();
    let foreign_task = registry
        .spawn(TaskSpec::new(
            "other-session",
            "job",
            "foreign",
            json!({}),
            LaunchAuthorityDescriptor::new("other-session", "test", "d2", 1),
        ))
        .await
        .unwrap();

    // `list` only exposes the caller session's task.
    let lease = router.leases().mint_guarded(
        loom_ext::abi::CallLeaseClaims {
            extension_id: "tasks-ext".to_string(),
            generation,
            session_id: session_id.clone(),
            invocation_id: "test-tasks-ext".to_string(),
            operation_id: Some("tasks".to_string()),
            scope: AbiExecutionScope::root(&session_id),
        },
        None,
        CancellationToken::new(),
    );
    let listed = router
        .invoke(
            ServiceCall::new(
                "tasks-ext",
                generation,
                AbiExecutionScope::root(&session_id),
                CancellationToken::new(),
                SERVICE_TASKS,
                "list",
                json!({}),
            )
            .with_lease(lease.lease().clone()),
        )
        .await
        .unwrap();
    let items = listed["tasks"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["id"], own_task.record.id.as_str());

    // Accessing another session's task fails closed.
    let cross_err = router
        .invoke(
            ServiceCall::new(
                "tasks-ext",
                generation,
                AbiExecutionScope::root(&session_id),
                CancellationToken::new(),
                SERVICE_TASKS,
                "get",
                json!({ "task_id": foreign_task.record.id.as_str() }),
            )
            .with_lease(lease.lease().clone()),
        )
        .await
        .unwrap_err();
    assert!(matches!(cross_err, ServiceError::OwnershipViolation(_)));

    // `stop` cancels our task and emits TaskEnded.
    let stopped = router
        .invoke(
            ServiceCall::new(
                "tasks-ext",
                generation,
                AbiExecutionScope::root(&session_id),
                CancellationToken::new(),
                SERVICE_TASKS,
                "stop",
                json!({ "task_id": own_task.record.id.as_str() }),
            )
            .with_lease(lease.lease().clone()),
        )
        .await
        .unwrap();
    assert_eq!(stopped["record"]["state"]["state"], "cancelled");

    tokio::time::sleep(Duration::from_millis(25)).await;
    let recorded = lifecycle_events.lock().unwrap().clone();
    assert!(recorded.iter().any(|ev| matches!(
        ev,
        LifecycleEvent::TaskSpawned { task_id } if task_id == own_task.record.id.as_str()
    )));
    assert!(recorded.iter().any(|ev| matches!(
        ev,
        LifecycleEvent::TaskEnded { task_id, .. } if task_id == own_task.record.id.as_str()
    )));
    assert!(
        !recorded.iter().any(|ev| match ev {
            LifecycleEvent::TaskSpawned { task_id }
            | LifecycleEvent::TaskProgress { task_id, .. }
            | LifecycleEvent::TaskEnded { task_id, .. } => {
                task_id == foreign_task.record.id.as_str()
            }
            _ => false,
        }),
        "foreign session task events must not leak: {recorded:?}"
    );

    let _ = registry
        .stop("other-session", foreign_task.record.id.as_str())
        .await;
    session.shutdown();
}

#[tokio::test]
async fn tasks_service_is_absent_when_host_omits_task_registry() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(MemorySessionStore::new());
    let blob = Arc::new(MemoryBlobStore::new());
    let config = test_config(4096);
    let resolved = resolve_test_model(&config);
    let ext = Arc::new(LifecycleRecorderExtension {
        id: "no-tasks-ext".to_string(),
        requires: vec![TASKS_READ.to_string()],
        events: Arc::new(Mutex::new(Vec::new())),
    });
    let options = SessionOptions::new()
        .with_session_store(store)
        .with_blob_store(blob)
        .with_extension_host_spec(extension_spec_for(ext));
    let mut session = RuntimeSession::new(
        test_paths(&dir),
        config,
        resolved,
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        options,
        RuntimeHooks::new(),
    )
    .unwrap();
    let host = session.composite_host().unwrap().clone();
    assert!(!host.router().supports_service(SERVICE_TASKS));
    let generation = host.current_generation();
    let scope = AbiExecutionScope::root(session.session_id());
    let lease = host.router().leases().mint_guarded(
        loom_ext::abi::CallLeaseClaims {
            extension_id: "no-tasks-ext".to_string(),
            generation,
            session_id: scope.session_id.clone(),
            invocation_id: "test-no-tasks".to_string(),
            operation_id: Some("tasks".to_string()),
            scope: scope.clone(),
        },
        None,
        CancellationToken::new(),
    );
    let err = host
        .router()
        .invoke(
            ServiceCall::new(
                "no-tasks-ext",
                generation,
                scope,
                CancellationToken::new(),
                SERVICE_TASKS,
                "list",
                json!({}),
            )
            .with_lease(lease.lease().clone()),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, ServiceError::ServiceUnavailable { .. }));
    session.shutdown();
}

#[tokio::test]
async fn compaction_events_fire_once_extension_handler_persists_and_cache_clears_on_post_commit_cancel()
 {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(MemorySessionStore::new());
    let blob = Arc::new(MemoryBlobStore::new());
    let config = test_config(4096);
    let resolved = resolve_test_model(&config);
    let events = Arc::new(Mutex::new(Vec::new()));
    let hooks = RuntimeHooks::new()
        .with_session_compaction(true)
        .without_hard_input_limit()
        .with_hook(Arc::new(RecordingCompactionHook {
            before_calls: Arc::new(AtomicUsize::new(0)),
            summary_calls: Arc::new(AtomicUsize::new(0)),
            deny_before: false,
            claim_summary: Some("manual summary".to_string()),
            events: Arc::clone(&events),
        }));
    let mut session = RuntimeSession::new(
        test_paths(&dir),
        config.clone(),
        resolved.clone(),
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        SessionOptions::new()
            .with_session_store(store.clone())
            .with_blob_store(blob.clone())
            .with_summarizer(Arc::new(StubSummarizer {
                calls: Arc::new(AtomicUsize::new(0)),
                text: "unused".to_string(),
            })),
        hooks,
    )
    .unwrap();
    seed_messages(&session);

    // Manual compaction emits CompactAfter exactly once.
    let entry = session.compact(true).await.unwrap();
    assert!(entry.is_some());
    assert_eq!(
        events
            .lock()
            .unwrap()
            .iter()
            .filter(|ev| matches!(ev, HookEvent::CompactAfter { .. }))
            .count(),
        1
    );

    // Early cancel emits CompactFailed exactly once.
    events.lock().unwrap().clear();
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let err = session
        .compact_with_cancel(true, cancelled)
        .await
        .unwrap_err();
    assert_eq!(err.kind, loom_core::ErrorKind::Cancelled);
    assert_eq!(
        events
            .lock()
            .unwrap()
            .iter()
            .filter(|ev| matches!(ev, HookEvent::CompactFailed { .. }))
            .count(),
        1
    );
    session.shutdown();

    // Extension AbiCompactionHandler: cancelling before commit aborts without
    // appending an EntryKind::Compaction, while committed compaction clears
    // skill_load_cache and returns the committed entry.
    struct CancellingAbiCompaction;
    #[async_trait]
    impl loom_ext::abi::AbiCompactionHandler for CancellingAbiCompaction {
        async fn compact(
            &self,
            _request: loom_ext::abi::AbiCompactionRequest,
            _scope: &AbiExecutionScope,
            cancel: &CancellationToken,
        ) -> Result<loom_ext::abi::AbiCompactionResult, LoomError> {
            cancel.cancel();
            Ok(loom_ext::abi::AbiCompactionResult {
                messages: Some(vec![Message::user("ext-summary")]),
            })
        }
    }
    struct AbiCompactExt {
        id: String,
        handler: Arc<dyn loom_ext::abi::AbiCompactionHandler>,
    }
    #[async_trait]
    impl NativeExtension for AbiCompactExt {
        fn id(&self) -> &str {
            &self.id
        }
        fn origin(&self) -> ExtensionOrigin {
            ExtensionOrigin::extension(&self.id)
        }
        fn manifest(&self) -> AbiManifest {
            let toml = format!(
                "name = \"{}\"\nversion = \"1.0.0\"\napi_version = 1\nruntime = \"{NATIVE_RUNTIME_KIND}\"\nrequires = [\"{}\"]\n",
                self.id,
                loom_ext::abi::COMPACTION_REGISTER
            );
            parse_abi_manifest_toml(&toml).unwrap()
        }
        fn build_contributions(
            &self,
            _router: Arc<dyn HostServiceRouter>,
        ) -> Result<ExtensionContribution, LoomError> {
            let mut c = ExtensionContribution::new(self.id(), self.origin());
            c.compaction_handler = Some(Arc::clone(&self.handler));
            Ok(c)
        }
    }

    let skill_cache = Arc::new(loom_resources::BoundedSkillLoadCache::new());
    let cache_key = loom_resources::SkillCacheKey::new("demo-skill", "digest", 0, 1024);
    skill_cache.record(cache_key.clone());
    let mut ext_session = RuntimeSession::new(
        test_paths(&dir),
        config.clone(),
        resolved.clone(),
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        SessionOptions::new()
            .with_session_store(store.clone())
            .with_blob_store(blob)
            .with_extension_host_spec(extension_spec_for(Arc::new(AbiCompactExt {
                id: "abi-compact".to_string(),
                handler: Arc::new(CancellingAbiCompaction),
            }))),
        RuntimeHooks::new().with_skill_load_cache(skill_cache.clone()),
    )
    .unwrap();
    seed_messages(&ext_session);
    let cancel_before_commit = CancellationToken::new();
    let res = ext_session
        .compact_with_cancel(true, cancel_before_commit)
        .await;
    assert_eq!(res.unwrap_err().kind, loom_core::ErrorKind::Cancelled);
    assert!(
        skill_cache.contains(&cache_key),
        "aborted pre-commit compaction must not clear skill_load_cache"
    );
    let persisted = ext_session.load_session().unwrap();
    assert!(
        !persisted.entries.iter().any(|e| matches!(
            &e.kind,
            EntryKind::Compaction { summary, .. } if summary == "ext-summary"
        )),
        "pre-commit cancellation must not persist an EntryKind::Compaction entry"
    );
    ext_session.shutdown();

    // Post-commit cancellation on AbiCompactionHandlerAdapter: once the
    // EntryKind::Compaction is appended, compaction completes cleanly, clears
    // skill_load_cache, emits CompactAfter (not CompactFailed), and returns Ok.
    struct SucceedingAbiCompaction;
    #[async_trait]
    impl loom_ext::abi::AbiCompactionHandler for SucceedingAbiCompaction {
        async fn compact(
            &self,
            _request: loom_ext::abi::AbiCompactionRequest,
            _scope: &AbiExecutionScope,
            _cancel: &CancellationToken,
        ) -> Result<loom_ext::abi::AbiCompactionResult, LoomError> {
            Ok(loom_ext::abi::AbiCompactionResult {
                messages: Some(vec![Message::user("ext-committed-summary")]),
            })
        }
    }
    struct PostCommitCancelStore {
        inner: Arc<dyn loom_session::SessionStore>,
        armed: Mutex<Option<CancellationToken>>,
    }
    impl loom_session::SessionStore for PostCommitCancelStore {
        fn create(&self) -> Result<loom_session::Session, LoomError> {
            self.inner.create()
        }
        fn load(&self, id: &str) -> Result<loom_session::Session, LoomError> {
            self.inner.load(id)
        }
        fn list(&self) -> Result<Vec<loom_session::SessionSummary>, LoomError> {
            self.inner.list()
        }
        fn append(
            &self,
            id: &str,
            kind: EntryKind,
        ) -> Result<loom_session::SessionEntry, LoomError> {
            let entry = self.inner.append(id, kind)?;
            if matches!(entry.kind, EntryKind::Compaction { .. })
                && let Some(cancel) = self.armed.lock().unwrap().take()
            {
                cancel.cancel();
            }
            Ok(entry)
        }
        fn append_from(
            &self,
            id: &str,
            parent_id: &loom_session::EntryId,
            kind: EntryKind,
        ) -> Result<loom_session::SessionEntry, LoomError> {
            self.inner.append_from(id, parent_id, kind)
        }
        fn set_leaf(&self, id: &str, leaf: &loom_session::EntryId) -> Result<(), LoomError> {
            self.inner.set_leaf(id, leaf)
        }
        fn fork(
            &self,
            id: &str,
            entry_id: &loom_session::EntryId,
        ) -> Result<loom_session::Session, LoomError> {
            self.inner.fork(id, entry_id)
        }
        fn append_transaction(
            &self,
            id: &str,
            decide: &mut dyn FnMut(&loom_session::Session) -> Result<Option<EntryKind>, LoomError>,
        ) -> Result<Option<loom_session::SessionEntry>, LoomError> {
            let entry = self.inner.append_transaction(id, decide)?;
            if let Some(ref committed) = entry
                && matches!(committed.kind, EntryKind::Compaction { .. })
                && let Some(cancel) = self.armed.lock().unwrap().take()
            {
                cancel.cancel();
            }
            Ok(entry)
        }
    }

    let wrapped_store = Arc::new(PostCommitCancelStore {
        inner: store.clone(),
        armed: Mutex::new(None),
    });
    let committed_cache = Arc::new(loom_resources::BoundedSkillLoadCache::new());
    committed_cache.record(cache_key.clone());
    let committed_events = Arc::new(Mutex::new(Vec::new()));
    let committed_hooks = RuntimeHooks::new()
        .with_skill_load_cache(committed_cache.clone())
        .with_hook(Arc::new(RecordingCompactionHook {
            before_calls: Arc::new(AtomicUsize::new(0)),
            summary_calls: Arc::new(AtomicUsize::new(0)),
            deny_before: false,
            claim_summary: None,
            events: Arc::clone(&committed_events),
        }));
    let mut committed_session = RuntimeSession::new(
        test_paths(&dir),
        config,
        resolved,
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        SessionOptions::new()
            .with_session_store(wrapped_store.clone())
            .with_blob_store(Arc::new(MemoryBlobStore::new()))
            .with_extension_host_spec(extension_spec_for(Arc::new(AbiCompactExt {
                id: "abi-compact-commit".to_string(),
                handler: Arc::new(SucceedingAbiCompaction),
            }))),
        committed_hooks,
    )
    .unwrap();
    seed_messages(&committed_session);
    let post_cancel = CancellationToken::new();
    *wrapped_store.armed.lock().unwrap() = Some(post_cancel.clone());
    let committed = committed_session
        .compact_with_cancel(true, post_cancel.clone())
        .await
        .expect("committed AbiCompactionHandlerAdapter must return Ok on post-commit cancel")
        .expect("committed compaction entry expected");
    assert!(post_cancel.is_cancelled());
    assert!(matches!(
        &committed.kind,
        EntryKind::Compaction { summary, .. } if summary == "ext-committed-summary"
    ));
    assert!(!committed_cache.contains(&cache_key));
    let recorded_after = committed_events.lock().unwrap().clone();
    assert_eq!(
        recorded_after
            .iter()
            .filter(|e| matches!(e, HookEvent::CompactAfter { .. }))
            .count(),
        1
    );
    assert!(
        !recorded_after
            .iter()
            .any(|e| matches!(e, HookEvent::CompactFailed { .. }))
    );
    committed_session.shutdown();
}
