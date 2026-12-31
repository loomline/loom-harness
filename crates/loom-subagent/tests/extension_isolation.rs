use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{
    CancellationToken, ErrorKind, Hook, HookRegistry, LoomError, ProviderHeaderContext,
};
use loom_ext::abi::{
    AbiExecutionScope, AgentKind, EVENT_PUBLISH, HostServiceRouter, JobService, SERVICE_BUS,
    SERVICE_CACHE, SERVICE_INPUT_ADMISSION, SERVICE_SESSION_CONTROL, SERVICE_SESSION_LOG,
    SERVICE_UI, ServiceCall, ServiceError, ServiceHandler,
};
use loom_ext_host::{
    JobStatus, LazyBusService, MemoryCacheService, ScopedJobService, ScopedServiceRouter,
};
use loom_subagent::{
    ChildAgentRunner, ChildExtensionIsolation, ChildJobGuard, ChildNotificationSink,
    ChildRunResult, ChildRunSpec, ChildScopedHeaderHook, ChildSessionHandle, ChildSessionLauncher,
    ChildSessionMode, ChildSessionSpec, SubagentDefinition, SubagentLimits, SubagentProgress,
    SubagentRuntime, merge_subagent_definitions,
};
use serde_json::{Value, json};

mod support;

use support::{CapturingSpawner, IdLauncher, TokioSpawner};

fn noop_sink() -> ChildNotificationSink {
    Arc::new(|_| {})
}

struct FixedLauncher {
    id: String,
}

#[async_trait]
impl ChildSessionLauncher for FixedLauncher {
    async fn spawn_child(&self, spec: ChildSessionSpec) -> Result<ChildSessionHandle, LoomError> {
        Ok(ChildSessionHandle {
            child_session_id: self.id.clone(),
            mode: spec.mode,
        })
    }
}

struct StubService {
    name: &'static str,
    cap_for: fn(&str) -> Option<&'static str>,
}

#[async_trait]
impl ServiceHandler for StubService {
    fn service_name(&self) -> &str {
        self.name
    }

    fn required_capability(&self, method: &str) -> Option<&str> {
        (self.cap_for)(method)
    }

    async fn invoke(&self, _call: ServiceCall) -> Result<Value, ServiceError> {
        Ok(json!({ "ok": true }))
    }
}

struct RecordingSessionLogService {
    entries: Mutex<HashMap<String, Vec<Value>>>,
}

impl RecordingSessionLogService {
    fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }
}

#[async_trait]
impl ServiceHandler for RecordingSessionLogService {
    fn service_name(&self) -> &str {
        SERVICE_SESSION_LOG
    }

    fn required_capability(&self, method: &str) -> Option<&str> {
        match method {
            "append_entry" | "append_content" => Some("session:write"),
            "read_entries" | "bookmarks" => Some("session:read"),
            _ => None,
        }
    }

    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        let mut entries = self.entries.lock().unwrap();
        match call.method.as_str() {
            "append_entry" | "append_content" => {
                entries
                    .entry(call.scope.session_id.clone())
                    .or_default()
                    .push(call.params.clone());
                Ok(json!({ "ok": true, "session_id": call.scope.session_id }))
            }
            "read_entries" => Ok(json!({
                "entries": entries.get(&call.scope.session_id).cloned().unwrap_or_default()
            })),
            other => Err(ServiceError::NotFound(format!("unknown method `{other}`"))),
        }
    }
}

fn call(scope: &AbiExecutionScope, service: &str, method: &str, params: Value) -> ServiceCall {
    ServiceCall {
        extension_id: "ext-alpha".to_string(),
        generation: 1,
        scope: scope.clone(),
        cancel: CancellationToken::new(),
        service: service.to_string(),
        method: method.to_string(),
        params,
        lease: None,
    }
}

fn setup_router(allow_bus_relay: bool) -> (ScopedServiceRouter, Arc<MemoryCacheService>) {
    let router = ScopedServiceRouter::new();
    let cache = Arc::new(MemoryCacheService::new());
    router.register_service(cache.clone());
    router.register_service(Arc::new(RecordingSessionLogService::new()));
    router.register_service(Arc::new(LazyBusService::new()));
    router.register_service(Arc::new(StubService {
        name: SERVICE_SESSION_CONTROL,
        cap_for: |_| Some("session:control"),
    }));
    router.register_service(Arc::new(StubService {
        name: SERVICE_INPUT_ADMISSION,
        cap_for: |_| Some("turn:request"),
    }));
    router.register_service(Arc::new(StubService {
        name: SERVICE_UI,
        cap_for: |method| match method {
            "show" => Some("ui:request"),
            "set_descriptor" => Some("ui:request"),
            "declare_resource" => Some("ui:resource"),
            _ => None,
        },
    }));
    router.set_scope_policy_resolver(Arc::new(move |scope| match scope.agent_kind {
        AgentKind::Root => loom_ext::abi::ScopePolicy::root_unrestricted(),
        AgentKind::Subagent | AgentKind::Custom(_) => {
            ChildExtensionIsolation::child_scope_policy(allow_bus_relay)
        }
    }));

    let mut grants = HashMap::new();
    grants.insert(
        "ext-alpha".to_string(),
        BTreeSet::from([
            "session:control".to_string(),
            "turn:request".to_string(),
            "ui:request".to_string(),
            "ui:descriptor".to_string(),
            "ui:resource".to_string(),
            EVENT_PUBLISH.to_string(),
            "bus:publish".to_string(),
            "cache:read".to_string(),
            "cache:write".to_string(),
            "session:read".to_string(),
            "session:write".to_string(),
        ]),
    );
    router.sync_generation(1, grants);
    (router, cache)
}

#[test]
fn derive_child_scope_binds_worktree_and_clears_parent_host_metadata() {
    let parent = AbiExecutionScope::root("parent-1")
        .with_workspace(PathBuf::from("/repo/main"))
        .with_host_metadata("ui_owner", true)
        .with_host_metadata("session_role", "root");

    let worktree = PathBuf::from("/repo/worktrees/child-1");
    let child =
        ChildExtensionIsolation::derive_child_scope(&parent, "child-1", Some(worktree.clone()));
    assert_eq!(child.session_id, "child-1");
    assert_eq!(child.parent_session_id.as_deref(), Some("parent-1"));
    assert_eq!(child.agent_kind, AgentKind::Subagent);
    assert_eq!(child.workspace, Some(worktree));
    assert!(child.host_metadata.is_empty());

    let inherited = ChildExtensionIsolation::derive_child_scope(&parent, "child-2", None);
    assert_eq!(inherited.workspace, Some(PathBuf::from("/repo/main")));
    assert!(inherited.host_metadata.is_empty());
}

#[tokio::test]
async fn child_scope_fails_closed_on_restricted_caps_and_isolates_cache_and_log() {
    let parent = AbiExecutionScope::root("parent-1");
    let child = ChildExtensionIsolation::derive_child_scope(&parent, "child-1", None);

    let (router, _cache) = setup_router(false);
    let policy = ChildExtensionIsolation::child_scope_policy(false);
    assert!(!policy.is_allowed(EVENT_PUBLISH));
    assert!(!policy.is_allowed("bus:publish"));
    assert!(!policy.is_allowed("session:control"));
    assert!(!policy.is_allowed("turn:request"));
    assert!(!policy.is_allowed("ui:request"));
    assert!(!policy.is_allowed("ui:descriptor"));
    assert!(!policy.is_allowed("ui:resource"));

    let denied_calls = [
        (SERVICE_SESSION_CONTROL, "rename", "session:control"),
        (SERVICE_INPUT_ADMISSION, "request_input", "turn:request"),
        (SERVICE_UI, "show", "ui:request"),
        (SERVICE_UI, "set_descriptor", "ui:request"),
        (SERVICE_UI, "declare_resource", "ui:resource"),
        (SERVICE_BUS, "publish", "event:publish"),
    ];
    for (service, method, expected_cap) in denied_calls {
        let params = if service == SERVICE_BUS {
            json!({ "topic": "subagent.test", "payload": {} })
        } else if service == SERVICE_UI && method == "declare_resource" {
            json!({ "uri": "ui://ext-alpha/panel" })
        } else if service == SERVICE_INPUT_ADMISSION {
            json!({ "trigger": "ext" })
        } else {
            json!({})
        };
        let err = router
            .invoke(call(&child, service, method, params))
            .await
            .expect_err("child scope must deny capability");
        assert!(
            matches!(err, ServiceError::ScopeDenied { ref capability, .. } if capability == expected_cap),
            "expected ScopeDenied({expected_cap}), got {err:?}"
        );
    }

    router
        .invoke(call(
            &parent,
            SERVICE_CACHE,
            "set",
            json!({ "key": "shared-name", "value": "parent-val" }),
        ))
        .await
        .unwrap();
    router
        .invoke(call(
            &child,
            SERVICE_CACHE,
            "set",
            json!({ "key": "shared-name", "value": "child-val" }),
        ))
        .await
        .unwrap();

    let parent_cache = router
        .invoke(call(
            &parent,
            SERVICE_CACHE,
            "get",
            json!({ "key": "shared-name" }),
        ))
        .await
        .unwrap();
    let child_cache = router
        .invoke(call(
            &child,
            SERVICE_CACHE,
            "get",
            json!({ "key": "shared-name" }),
        ))
        .await
        .unwrap();
    assert_eq!(parent_cache, json!({ "value": "parent-val" }));
    assert_eq!(child_cache, json!({ "value": "child-val" }));

    router
        .invoke(call(
            &parent,
            SERVICE_SESSION_LOG,
            "append_entry",
            json!({ "msg": "parent" }),
        ))
        .await
        .unwrap();
    router
        .invoke(call(
            &child,
            SERVICE_SESSION_LOG,
            "append_entry",
            json!({ "msg": "child" }),
        ))
        .await
        .unwrap();

    let parent_log = router
        .invoke(call(
            &parent,
            SERVICE_SESSION_LOG,
            "read_entries",
            json!({}),
        ))
        .await
        .unwrap();
    let child_log = router
        .invoke(call(&child, SERVICE_SESSION_LOG, "read_entries", json!({})))
        .await
        .unwrap();
    assert_eq!(parent_log, json!({ "entries": [{ "msg": "parent" }] }));
    assert_eq!(child_log, json!({ "entries": [{ "msg": "child" }] }));

    let (relay_router, _cache) = setup_router(true);
    let relay_policy = ChildExtensionIsolation::child_scope_policy(true);
    assert!(relay_policy.is_allowed(EVENT_PUBLISH));
    assert!(relay_policy.is_allowed("bus:publish"));
    assert!(!relay_policy.is_allowed("session:control"));
    assert!(
        relay_router
            .invoke(call(
                &child,
                SERVICE_BUS,
                "publish",
                json!({ "topic": "subagent.relay", "payload": { "ok": true } }),
            ))
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn child_job_guard_cancels_only_child_jobs_on_async_cancel_and_drop() {
    let jobs = Arc::new(ScopedJobService::new());
    let parent_scope = AbiExecutionScope::root("parent-1");
    let sibling_scope = AbiExecutionScope::child(&parent_scope, "sibling-1");
    let child_a_scope = AbiExecutionScope::child(&parent_scope, "child-a");
    let child_b_scope = AbiExecutionScope::child(&parent_scope, "child-b");

    let parent_job = jobs
        .submit_model_job(&parent_scope, "ext-a", 1, json!({}))
        .await
        .unwrap();
    let sibling_job = jobs
        .submit_model_job(&sibling_scope, "ext-a", 1, json!({}))
        .await
        .unwrap();
    let child_a_job = jobs
        .submit_model_job(&child_a_scope, "ext-a", 1, json!({}))
        .await
        .unwrap();
    let child_b_job = jobs
        .submit_model_job(&child_b_scope, "ext-a", 1, json!({}))
        .await
        .unwrap();

    let guard_a = ChildJobGuard::new("child-a", Some(jobs.clone()));
    assert!(guard_a.is_armed());
    assert_eq!(guard_a.cancel_child_jobs().await, 1);
    assert!(!guard_a.is_armed());
    assert_eq!(guard_a.cancel_child_jobs().await, 0);

    assert_eq!(
        jobs.get_record("child-a", &child_a_job).unwrap().status,
        JobStatus::Cancelled
    );
    assert_eq!(
        jobs.get_record("child-b", &child_b_job).unwrap().status,
        JobStatus::Pending
    );
    assert_eq!(
        jobs.get_record("parent-1", &parent_job).unwrap().status,
        JobStatus::Pending
    );
    assert_eq!(
        jobs.get_record("sibling-1", &sibling_job).unwrap().status,
        JobStatus::Pending
    );

    {
        let _guard_b = ChildJobGuard::new("child-b", Some(jobs.clone()));
    }
    assert_eq!(
        jobs.get_record("child-b", &child_b_job).unwrap().status,
        JobStatus::Cancelled
    );
    assert_eq!(
        jobs.get_record("parent-1", &parent_job).unwrap().status,
        JobStatus::Pending
    );
    assert_eq!(
        jobs.get_record("sibling-1", &sibling_job).unwrap().status,
        JobStatus::Pending
    );

    let disarmed_job = jobs
        .submit_model_job(&parent_scope, "ext-a", 1, json!({}))
        .await
        .unwrap();
    {
        let guard = ChildJobGuard::new("parent-1", Some(jobs.clone()));
        guard.disarm();
    }
    assert_eq!(
        jobs.get_record("parent-1", &disarmed_job).unwrap().status,
        JobStatus::Pending
    );
}

struct JobSpawningRunner {
    jobs: Arc<ScopedJobService>,
    parent_scope: AbiExecutionScope,
    mode: RunnerMode,
    started: Option<Mutex<Option<tokio::sync::oneshot::Sender<()>>>>,
}

#[derive(Clone, Copy)]
enum RunnerMode {
    Complete,
    Fail,
    WaitUntilCancelled,
}

#[async_trait]
impl ChildAgentRunner for JobSpawningRunner {
    async fn run_child(
        &self,
        spec: ChildRunSpec,
        cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        let child_scope = ChildExtensionIsolation::derive_child_scope(
            &self.parent_scope,
            &spec.child_session_id,
            None,
        );
        self.jobs
            .submit_model_job(&child_scope, "ext-child", 1, json!({ "job_id": "c-job" }))
            .await
            .map_err(|e| e.to_loom_error())?;
        if let Some(started) = &self.started
            && let Some(tx) = started.lock().unwrap().take()
        {
            let _ = tx.send(());
        }
        match self.mode {
            RunnerMode::Complete => Ok(ChildRunResult::new("done")),
            RunnerMode::Fail => Err(LoomError::new(ErrorKind::Internal, "boom")),
            RunnerMode::WaitUntilCancelled => {
                cancel.cancelled().await;
                Err(LoomError::cancel())
            }
        }
    }
}

#[tokio::test]
async fn runtime_with_extension_jobs_cancels_child_jobs_without_touching_parent() {
    let jobs = Arc::new(ScopedJobService::new());
    let parent_scope = AbiExecutionScope::root("parent-root");
    let parent_job = jobs
        .submit_model_job(&parent_scope, "ext-parent", 1, json!({ "job_id": "p-job" }))
        .await
        .unwrap();

    let runtime = SubagentRuntime::with_spawner(SubagentLimits::new(2, 4), Arc::new(TokioSpawner))
        .with_extension_jobs(jobs.clone());
    assert!(runtime.extension_jobs().is_some());

    let launcher = IdLauncher::new();

    let ok_runner = JobSpawningRunner {
        jobs: jobs.clone(),
        parent_scope: parent_scope.clone(),
        mode: RunnerMode::Complete,
        started: None,
    };
    let ok_outcome = runtime
        .delegate(
            &launcher,
            &ok_runner,
            ChildSessionSpec::new("parent-root", ChildSessionMode::Fresh),
            "complete",
            CancellationToken::new(),
            loom_subagent::ForegroundCallbacks::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        jobs.get_record(&ok_outcome.child_session_id, "c-job")
            .unwrap()
            .status,
        JobStatus::Cancelled
    );

    let fail_runner = JobSpawningRunner {
        jobs: jobs.clone(),
        parent_scope: parent_scope.clone(),
        mode: RunnerMode::Fail,
        started: None,
    };
    let _ = runtime
        .delegate(
            &launcher,
            &fail_runner,
            ChildSessionSpec::new("parent-root", ChildSessionMode::Fresh),
            "fail",
            CancellationToken::new(),
            loom_subagent::ForegroundCallbacks::default(),
        )
        .await
        .unwrap_err();
    assert_eq!(
        jobs.get_record("child-2", "c-job").unwrap().status,
        JobStatus::Cancelled
    );

    let (bg_started_tx, bg_started_rx) = tokio::sync::oneshot::channel();
    let bg_runner = Arc::new(JobSpawningRunner {
        jobs: jobs.clone(),
        parent_scope: parent_scope.clone(),
        mode: RunnerMode::WaitUntilCancelled,
        started: Some(Mutex::new(Some(bg_started_tx))),
    });
    let bg_handle = runtime
        .delegate_background(
            Arc::new(FixedLauncher {
                id: "bg-child-1".to_string(),
            }),
            bg_runner,
            ChildSessionSpec::new("parent-root", ChildSessionMode::Fresh),
            "background wait",
            loom_subagent::ChildTarget::new(&SubagentDefinition::named("subagent"), 1),
            loom_subagent::BackgroundCallbacks::new(noop_sink()),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), bg_started_rx)
        .await
        .expect("background child should submit job")
        .expect("started sender should not drop before sending");
    assert_eq!(
        jobs.get_record(&bg_handle.child_session_id, "c-job")
            .unwrap()
            .status,
        JobStatus::Pending
    );

    runtime.stop_child(&bg_handle.child_session_id).unwrap();
    assert_eq!(
        jobs.get_record(&bg_handle.child_session_id, "c-job")
            .unwrap()
            .status,
        JobStatus::Cancelled
    );

    assert_eq!(
        jobs.get_record("parent-root", &parent_job).unwrap().status,
        JobStatus::Pending
    );
}

#[tokio::test]
async fn runtime_abandoned_background_future_cancels_child_jobs() {
    let jobs = Arc::new(ScopedJobService::new());
    let parent_scope = AbiExecutionScope::root("parent-abandon");
    let parent_job = jobs
        .submit_model_job(&parent_scope, "ext-p", 1, json!({}))
        .await
        .unwrap();

    let spawner = Arc::new(CapturingSpawner::new());
    let runtime = SubagentRuntime::with_spawner(SubagentLimits::new(1, 4), spawner.clone())
        .with_extension_jobs(jobs.clone());
    let launcher = Arc::new(FixedLauncher {
        id: "abandoned-child".to_string(),
    });

    let child_scope =
        ChildExtensionIsolation::derive_child_scope(&parent_scope, "abandoned-child", None);
    let child_job = jobs
        .submit_model_job(&child_scope, "ext-c", 1, json!({}))
        .await
        .unwrap();

    let runner = Arc::new(JobSpawningRunner {
        jobs: jobs.clone(),
        parent_scope: parent_scope.clone(),
        mode: RunnerMode::Complete,
        started: None,
    });
    runtime
        .delegate_background(
            launcher,
            runner,
            ChildSessionSpec::new("parent-abandon", ChildSessionMode::Fresh),
            "never polled",
            loom_subagent::ChildTarget::new(&SubagentDefinition::named("subagent"), 1),
            loom_subagent::BackgroundCallbacks::new(noop_sink()),
        )
        .await
        .unwrap();

    drop(spawner.take());
    assert_eq!(
        jobs.get_record("abandoned-child", &child_job)
            .unwrap()
            .status,
        JobStatus::Cancelled
    );
    assert_eq!(
        jobs.get_record("parent-abandon", &parent_job)
            .unwrap()
            .status,
        JobStatus::Pending
    );
}

#[tokio::test]
async fn child_scoped_header_hook_invokes_delegate_under_child_scope() {
    let parent = AbiExecutionScope::root("parent-hdr")
        .with_workspace(PathBuf::from("/parent"))
        .with_host_metadata("secret", true);
    let child = ChildExtensionIsolation::derive_child_scope(
        &parent,
        "child-hdr",
        Some(PathBuf::from("/worktree/child")),
    );

    let observed = Arc::new(Mutex::new(None::<AbiExecutionScope>));
    let observed_ref = observed.clone();
    let hook = ChildScopedHeaderHook::from_fn(child.clone(), move |scope, ctx| {
        let observed_ref = observed_ref.clone();
        async move {
            *observed_ref.lock().unwrap() = Some(scope.clone());
            Ok(vec![
                ("x-session-id".to_string(), scope.session_id),
                ("x-provider".to_string(), ctx.provider),
            ])
        }
    });

    let headers = hook
        .provider_headers(
            &loom_core::ReadonlyContext::default(),
            &ProviderHeaderContext {
                provider: "anthropic".to_string(),
                model: "claude-test".to_string(),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        headers,
        vec![
            ("x-session-id".to_string(), "child-hdr".to_string()),
            ("x-provider".to_string(), "anthropic".to_string()),
        ]
    );
    assert_eq!(observed.lock().unwrap().as_ref(), Some(&child));

    let registry_hook = ChildScopedHeaderHook::with_registry(
        child.clone(),
        HookRegistry::new(),
        |scope, _reg, _ctx| async move {
            Ok(vec![(
                "x-parent".to_string(),
                scope.parent_session_id.unwrap(),
            )])
        },
    );
    let reg_headers = registry_hook
        .provider_headers(
            &loom_core::ReadonlyContext::default(),
            &ProviderHeaderContext {
                provider: "openai".to_string(),
                model: "gpt-test".to_string(),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        reg_headers,
        vec![("x-parent".to_string(), "parent-hdr".to_string())]
    );
}

#[test]
fn merge_subagent_definitions_enforces_builtin_extension_config_precedence() {
    let builtins = vec![
        SubagentDefinition::named("default").with_description("builtin-default"),
        SubagentDefinition::named("shared").with_description("builtin-shared"),
        SubagentDefinition::named("only-builtin").with_description("b"),
    ];
    let extensions = vec![
        SubagentDefinition::named("default").with_description("ext-default"),
        SubagentDefinition::named("shared").with_description("ext-shared-1"),
        SubagentDefinition::named("shared").with_description("ext-shared-2"),
        SubagentDefinition::named("only-ext").with_description("e"),
    ];
    let config = vec![
        SubagentDefinition::named("shared").with_description("cfg-shared"),
        SubagentDefinition::named("only-cfg").with_description("c"),
    ];

    let registry = merge_subagent_definitions(builtins, extensions, config).unwrap();
    assert_eq!(registry.len(), 5);
    assert_eq!(registry.get("default").unwrap().description, "ext-default");
    assert_eq!(registry.get("shared").unwrap().description, "cfg-shared");
    assert_eq!(registry.get("only-builtin").unwrap().description, "b");
    assert_eq!(registry.get("only-ext").unwrap().description, "e");
    assert_eq!(registry.get("only-cfg").unwrap().description, "c");

    let err = merge_subagent_definitions(
        Vec::new(),
        vec![SubagentDefinition::named("bad").with_max_turns(0)],
        Vec::new(),
    )
    .expect_err("invalid extension definition must fail closed");
    assert_eq!(err.kind, ErrorKind::InvalidRequest);
}
