use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use loom_app_server::{ApprovalRecorder, BackendRequest, RememberedApproval, ServerConfig};
use loom_core::{
    ErrorKind, LoomError, PendingInteraction, PermissionDecision, PermissionMode,
    PermissionRequest, ToolAnnotations,
};
use loom_protocol::jsonrpc::{Request, RequestId};
use loom_protocol::results::{CommandInfo, CommandKind};
use loom_runtime::{
    AppServerFactoryBuilder, ApprovalRecorderWrapper, AsyncShutdownHook, CommandSpec,
    PermissionOverlay, PermissionOverlayFn, RuntimeConfig, RuntimeHooks, RuntimeSession,
    RuntimeSessionBackend, SessionAttachContext, SessionContribution, SessionContributor,
    SessionOptions, SessionPaths, resolve_model,
};
use loom_testing::{MemorySessionStore, ScriptedProvider};
use loom_ui_contract::{UiDescriptor, UiSlot};
use serde_json::json;

struct TestEnv {
    _dir: tempfile::TempDir,
    paths: SessionPaths,
    store: Arc<MemorySessionStore>,
}

impl TestEnv {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let state_dir = dir.path().join("state");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&state_dir).unwrap();
        let paths = SessionPaths::new(&workspace, ".test-state").with_state_dir(&state_dir);
        let store = Arc::new(MemorySessionStore::new());
        Self {
            _dir: dir,
            paths,
            store,
        }
    }

    fn options(&self) -> SessionOptions {
        SessionOptions::new()
            .with_session_store(self.store.clone())
            .without_extensions()
    }

    fn config(&self, permission_mode: Option<&str>) -> RuntimeConfig {
        RuntimeConfig {
            model: Some("test-model".to_string()),
            provider: Some("anthropic".to_string()),
            permission_mode: permission_mode.map(str::to_string),
            ..RuntimeConfig::default()
        }
    }

    fn resolved(&self, cfg: &RuntimeConfig) -> loom_runtime::ResolvedModel {
        let catalog = loom_runtime::build_catalog(cfg);
        resolve_model(
            cfg,
            &catalog,
            &loom_runtime::EnvKeys::new("", "", ""),
            "test-model",
            &|_| None,
        )
        .unwrap()
    }
}

fn test_command_info(name: &str, description: &str) -> CommandInfo {
    CommandInfo {
        name: name.to_string(),
        description: description.to_string(),
        kind: CommandKind::Extension,
        source: None,
        argument_hint: None,
        output_action: loom_protocol::results::CommandOutputAction::Display,
        action: None,
        hidden: false,
        overrides_local: false,
        aliases: Vec::new(),
        has_completions: false,
        keybinding_hint: None,
    }
}

fn test_ui_descriptor(extension: &str, id: &str, slot: UiSlot, text: &str) -> UiDescriptor {
    UiDescriptor {
        extension: extension.to_string(),
        id: id.to_string(),
        slot,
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

struct RecordingAsyncShutdown {
    label: String,
    log: Arc<Mutex<Vec<String>>>,
    delay: Duration,
}

#[async_trait]
impl AsyncShutdownHook for RecordingAsyncShutdown {
    async fn shutdown(&self) {
        if !self.delay.is_zero() {
            tokio::time::sleep(self.delay).await;
        }
        self.log.lock().unwrap().push(self.label.clone());
    }
}

struct RecordingSyncShutdown {
    label: String,
    log: Arc<Mutex<Vec<String>>>,
}

impl loom_runtime::session::ShutdownHook for RecordingSyncShutdown {
    fn shutdown(&self) {
        self.log.lock().unwrap().push(self.label.clone());
    }
}

type SeenContexts = Arc<Mutex<Vec<(String, Option<String>, bool)>>>;

struct StaticContributor {
    name: String,
    log: Arc<Mutex<Vec<String>>>,
    seen_contexts: SeenContexts,
    fail: Option<LoomError>,
    contribution_fn: Box<dyn Fn() -> SessionContribution + Send + Sync>,
}

#[async_trait]
impl SessionContributor for StaticContributor {
    async fn attach(
        &self,
        ctx: &SessionAttachContext<'_>,
    ) -> Result<SessionContribution, LoomError> {
        self.log
            .lock()
            .unwrap()
            .push(format!("attach:{}", self.name));
        self.seen_contexts.lock().unwrap().push((
            ctx.session_id.to_string(),
            ctx.parent_session_id.map(str::to_string),
            ctx.interactive,
        ));
        if let Some(error) = &self.fail {
            return Err(error.clone());
        }
        Ok((self.contribution_fn)())
    }
}

struct DummyRecorder {
    label: &'static str,
}

impl ApprovalRecorder for DummyRecorder {
    fn remember_tool_approval(
        &self,
        _interaction: &PendingInteraction,
    ) -> Result<Arc<dyn RememberedApproval>, LoomError> {
        Err(LoomError::new(ErrorKind::Permission, self.label))
    }

    fn always_allow_unavailable_reason(&self, _interaction: &PendingInteraction) -> Option<String> {
        None
    }
}

struct BlockingWrapperRecorder {
    inner: Arc<dyn ApprovalRecorder>,
    reason: String,
}

impl ApprovalRecorder for BlockingWrapperRecorder {
    fn remember_tool_approval(
        &self,
        _interaction: &PendingInteraction,
    ) -> Result<Arc<dyn RememberedApproval>, LoomError> {
        Err(LoomError::new(ErrorKind::Permission, self.reason.clone()))
    }

    fn always_allow_unavailable_reason(&self, interaction: &PendingInteraction) -> Option<String> {
        Some(self.reason.clone())
            .or_else(|| self.inner.always_allow_unavailable_reason(interaction))
    }
}

#[test]
fn permission_overlay_chain_preserves_host_exemption_and_short_circuits_denies() {
    let calls = Arc::new(Mutex::new(Vec::<&'static str>::new()));

    let c1 = calls.clone();
    let host_overlay: Arc<dyn PermissionOverlay> = Arc::new(PermissionOverlayFn::new(
        move |req: &PermissionRequest, base: PermissionDecision, _has_rule: bool| {
            c1.lock().unwrap().push("host");
            if req.tool_name == "exempt-tool" {
                PermissionDecision::allow()
            } else {
                base
            }
        },
    ));

    let c2 = calls.clone();
    let ext_deny: Arc<dyn PermissionOverlay> = Arc::new(PermissionOverlayFn::new(
        move |req: &PermissionRequest, base: PermissionDecision, _has_rule: bool| {
            c2.lock().unwrap().push("ext-deny");
            match req.tool_name.as_str() {
                "blocked" => PermissionDecision::deny("policy denied"),
                "rejected" => PermissionDecision::user_rejected("user said no"),
                "timeout" => PermissionDecision::timed_out("approval timed out"),
                _ => base,
            }
        },
    ));

    let c3 = calls.clone();
    let ext_weaken: Arc<dyn PermissionOverlay> = Arc::new(PermissionOverlayFn::new(
        move |_req: &PermissionRequest, _base: PermissionDecision, _has_rule: bool| {
            c3.lock().unwrap().push("ext-weaken");
            PermissionDecision::allow()
        },
    ));

    let hooks = RuntimeHooks::new()
        .with_permission_overlay(host_overlay)
        .add_permission_overlay(ext_deny)
        .add_permission_overlay(ext_weaken);
    let chain = hooks.effective_permission_overlay().unwrap();

    // Host exemption works in dont-ask mode (base=Deny, has_rule=false).
    let exempt_req = PermissionRequest::new(
        "1",
        "exempt-tool",
        json!({}),
        PermissionMode::new(PermissionMode::DONT_ASK),
        false,
    );
    assert!(matches!(
        chain.overlay(&exempt_req, PermissionDecision::deny("dont-ask"), false),
        PermissionDecision::Allow
    ));
    assert_eq!(
        *calls.lock().unwrap(),
        vec!["host", "ext-deny", "ext-weaken"]
    );

    for (tool, expected_variant) in [
        ("blocked", "deny"),
        ("rejected", "rejected"),
        ("timeout", "timeout"),
    ] {
        calls.lock().unwrap().clear();
        let req = PermissionRequest::new(
            "2",
            tool,
            json!({}),
            PermissionMode::new(PermissionMode::DEFAULT),
            false,
        );
        let decision = chain.overlay(&req, PermissionDecision::allow(), false);
        assert!(
            decision.is_denied(),
            "expected denial for {expected_variant}"
        );
        assert_eq!(
            *calls.lock().unwrap(),
            vec!["host", "ext-deny"],
            "ext-weaken must not run after {expected_variant}"
        );
    }
}

#[test]
fn additive_ui_descriptors_and_command_specs_preserve_existing_entries() {
    let existing = CommandSpec::action_only(test_command_info("Status", "host status"));
    let shadow = CommandSpec::action_only(test_command_info("status", "contributor shadow"));
    let added = CommandSpec::action_only(test_command_info("audit", "contributor audit"));

    let hooks = RuntimeHooks::new()
        .with_command_spec(existing)
        .add_command_specs(vec![shadow, added])
        .with_host_ui_descriptors(Arc::new(|| {
            (
                vec![test_ui_descriptor("host", "h1", UiSlot::Footer, "host")],
                Vec::new(),
            )
        }))
        .add_host_ui_descriptors(Arc::new(|| {
            (
                vec![test_ui_descriptor("ext-a", "a1", UiSlot::Status, "a")],
                Vec::new(),
            )
        }))
        .add_host_ui_descriptors(Arc::new(|| {
            (
                vec![test_ui_descriptor("ext-b", "b1", UiSlot::Header, "b")],
                Vec::new(),
            )
        }));

    assert_eq!(hooks.ui.command_specs.len(), 2);
    assert_eq!(
        hooks
            .ui
            .command_specs
            .get("Status")
            .unwrap()
            .descriptor
            .description,
        "host status"
    );
    assert_eq!(
        hooks
            .ui
            .command_specs
            .get("audit")
            .unwrap()
            .descriptor
            .description,
        "contributor audit"
    );
    let (descriptors, _) = hooks.collect_host_ui_descriptors();
    let ids: Vec<&str> = descriptors.iter().map(|d| d.id.as_str()).collect();
    assert_eq!(ids, vec!["h1", "a1", "b1"]);
}

#[tokio::test]
async fn approval_recorder_wrappers_compose_on_default_and_host_recorders() {
    let env = TestEnv::new();
    let cfg = env.config(Some("default"));
    let resolved = env.resolved(&cfg);
    let provider = Arc::new(ScriptedProvider::new(Vec::new()));
    let order = Arc::new(Mutex::new(Vec::<&'static str>::new()));

    let o1 = order.clone();
    let w1: ApprovalRecorderWrapper = Arc::new(move |inner| {
        o1.lock().unwrap().push("w1");
        Arc::new(BlockingWrapperRecorder {
            inner,
            reason: "blocked by w1".to_string(),
        })
    });
    let o2 = order.clone();
    let w2: ApprovalRecorderWrapper = Arc::new(move |inner| {
        o2.lock().unwrap().push("w2");
        Arc::new(BlockingWrapperRecorder {
            inner,
            reason: "blocked by w2".to_string(),
        })
    });

    let hooks = RuntimeHooks::new()
        .add_approval_recorder_wrapper(w1)
        .add_approval_recorder_wrapper(w2);

    let session = RuntimeSession::new_async(
        env.paths.clone(),
        cfg,
        resolved,
        Some(provider),
        env.options(),
        hooks,
    )
    .await
    .unwrap();

    let interaction = PendingInteraction::tool_approval(
        "int-1",
        "call-1",
        "shell",
        json!({"cmd": "echo hi"}),
        None,
    )
    .with_tool_annotations(ToolAnnotations {
        shell_command_arg: Some("cmd".to_string()),
        ..ToolAnnotations::default()
    });

    let backend = RuntimeSessionBackend::new(session);
    assert_eq!(*order.lock().unwrap(), vec!["w1", "w2"]);
    let recorder = loom_app_server::SessionBackend::approval_recorder(&backend).unwrap();
    assert_eq!(
        recorder
            .always_allow_unavailable_reason(&interaction)
            .as_deref(),
        Some("blocked by w2")
    );

    order.lock().unwrap().clear();
    let backend = backend.with_approval_recorder(Arc::new(DummyRecorder { label: "host" }));
    assert_eq!(*order.lock().unwrap(), vec!["w1", "w2"]);
    let recorder = loom_app_server::SessionBackend::approval_recorder(&backend).unwrap();
    assert_eq!(
        recorder
            .always_allow_unavailable_reason(&interaction)
            .as_deref(),
        Some("blocked by w2")
    );
    assert!(recorder.remember_tool_approval(&interaction).is_err());
}

#[tokio::test]
async fn sync_constructors_fail_closed_when_contributors_are_registered() {
    let env = TestEnv::new();
    let cfg = env.config(Some("default"));
    let resolved = env.resolved(&cfg);
    let provider = Arc::new(ScriptedProvider::new(Vec::new()));
    let log = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let hooks = RuntimeHooks::new().add_session_contributor(Arc::new(StaticContributor {
        name: "c1".to_string(),
        log: log.clone(),
        seen_contexts: seen,
        fail: None,
        contribution_fn: Box::new(SessionContribution::new),
    }));

    let err = match RuntimeSession::new(
        env.paths.clone(),
        cfg.clone(),
        resolved.clone(),
        Some(provider.clone()),
        env.options(),
        hooks.clone(),
    ) {
        Ok(_) => panic!("expected sync new to reject async contributors"),
        Err(err) => err,
    };
    assert_eq!(err.kind, ErrorKind::InvalidRequest);
    assert!(log.lock().unwrap().is_empty());

    let factory = AppServerFactoryBuilder::new(env.paths.clone(), cfg)
        .with_options(env.options())
        .with_hooks(hooks)
        .with_provider(provider)
        .build_sync();
    let err = match (factory)(BackendRequest::default()) {
        Ok(_) => panic!("expected sync factory to reject async contributors"),
        Err(err) => err,
    };
    assert_eq!(err.kind, ErrorKind::InvalidRequest);
}

#[tokio::test]
async fn partial_attach_failure_rolls_back_in_reverse_and_deletes_new_session() {
    let env = TestEnv::new();
    let cfg = env.config(Some("default"));
    let resolved = env.resolved(&cfg);
    let provider = Arc::new(ScriptedProvider::new(Vec::new()));
    let log = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::new(Mutex::new(Vec::new()));

    let c1_log = log.clone();
    let c1 = Arc::new(StaticContributor {
        name: "c1".to_string(),
        log: log.clone(),
        seen_contexts: seen.clone(),
        fail: None,
        contribution_fn: Box::new(move || {
            SessionContribution::new()
                .with_async_shutdown_hook(Arc::new(RecordingAsyncShutdown {
                    label: "c1-async".to_string(),
                    log: c1_log.clone(),
                    delay: Duration::ZERO,
                }))
                .with_shutdown_hook(Arc::new(RecordingSyncShutdown {
                    label: "c1-sync".to_string(),
                    log: c1_log.clone(),
                }))
        }),
    });
    let c2_log = log.clone();
    let c2 = Arc::new(StaticContributor {
        name: "c2".to_string(),
        log: log.clone(),
        seen_contexts: seen.clone(),
        fail: None,
        contribution_fn: Box::new(move || {
            SessionContribution::new()
                .with_async_shutdown_hook(Arc::new(RecordingAsyncShutdown {
                    label: "c2-async".to_string(),
                    log: c2_log.clone(),
                    delay: Duration::ZERO,
                }))
                .with_shutdown_hook(Arc::new(RecordingSyncShutdown {
                    label: "c2-sync".to_string(),
                    log: c2_log.clone(),
                }))
        }),
    });
    let c3 = Arc::new(StaticContributor {
        name: "c3".to_string(),
        log: log.clone(),
        seen_contexts: seen,
        fail: Some(LoomError::new(ErrorKind::Internal, "boom during attach")),
        contribution_fn: Box::new(SessionContribution::new),
    });

    let hooks = RuntimeHooks::new()
        .add_session_contributor(c1)
        .add_session_contributor(c2)
        .add_session_contributor(c3);

    let err = match RuntimeSession::new_async(
        env.paths.clone(),
        cfg,
        resolved,
        Some(provider),
        env.options(),
        hooks,
    )
    .await
    {
        Ok(_) => panic!("expected attach failure"),
        Err(err) => err,
    };
    assert!(err.message.contains("boom during attach"));
    assert_eq!(
        *log.lock().unwrap(),
        vec![
            "attach:c1",
            "attach:c2",
            "attach:c3",
            "c2-async",
            "c2-sync",
            "c1-async",
            "c1-sync",
        ]
    );
    assert!(env.store.sessions().is_empty());
}

#[tokio::test]
async fn shutdown_async_runs_reverse_order_bounds_timeout_and_is_idempotent_with_drop() {
    let env = TestEnv::new();
    let cfg = env.config(Some("default"));
    let resolved = env.resolved(&cfg);
    let provider = Arc::new(ScriptedProvider::new(Vec::new()));
    let log = Arc::new(Mutex::new(Vec::new()));

    let hooks = RuntimeHooks::new()
        .with_async_shutdown_timeout(Duration::from_millis(40))
        .with_shutdown_hook(Arc::new(RecordingSyncShutdown {
            label: "host-sync".to_string(),
            log: log.clone(),
        }))
        .add_shutdown_hook(Arc::new(RecordingSyncShutdown {
            label: "sync-1".to_string(),
            log: log.clone(),
        }))
        .add_shutdown_hook(Arc::new(RecordingSyncShutdown {
            label: "sync-2".to_string(),
            log: log.clone(),
        }))
        .add_async_shutdown_hook(Arc::new(RecordingAsyncShutdown {
            label: "async-1".to_string(),
            log: log.clone(),
            delay: Duration::ZERO,
        }))
        .add_async_shutdown_hook(Arc::new(RecordingAsyncShutdown {
            label: "async-2-slow".to_string(),
            log: log.clone(),
            delay: Duration::from_secs(5),
        }))
        .add_async_shutdown_hook(Arc::new(RecordingAsyncShutdown {
            label: "async-3".to_string(),
            log: log.clone(),
            delay: Duration::ZERO,
        }));

    let session = RuntimeSession::new_async(
        env.paths.clone(),
        cfg,
        resolved,
        Some(provider),
        env.options(),
        hooks,
    )
    .await
    .unwrap();

    session.shutdown_async().await;
    session.shutdown_async().await;
    drop(session);

    assert_eq!(
        *log.lock().unwrap(),
        vec!["async-3", "async-1", "sync-2", "sync-1", "host-sync"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn drop_fallback_runs_async_and_sync_hooks_once() {
    let env = TestEnv::new();
    let cfg = env.config(Some("default"));
    let resolved = env.resolved(&cfg);
    let provider = Arc::new(ScriptedProvider::new(Vec::new()));
    let log = Arc::new(Mutex::new(Vec::new()));

    let hooks = RuntimeHooks::new()
        .add_async_shutdown_hook(Arc::new(RecordingAsyncShutdown {
            label: "drop-async".to_string(),
            log: log.clone(),
            delay: Duration::ZERO,
        }))
        .add_shutdown_hook(Arc::new(RecordingSyncShutdown {
            label: "drop-sync".to_string(),
            log: log.clone(),
        }));

    let session = RuntimeSession::new_async(
        env.paths.clone(),
        cfg,
        resolved,
        Some(provider),
        env.options(),
        hooks,
    )
    .await
    .unwrap();

    drop(session);
    assert_eq!(*log.lock().unwrap(), vec!["drop-async", "drop-sync"]);
}

#[tokio::test]
async fn app_server_factory_async_attaches_wraps_recorder_and_runs_shutdown_on_delete() {
    let env = TestEnv::new();
    let cfg = env.config(Some("default"));
    let provider = Arc::new(ScriptedProvider::new(Vec::new()));
    let log = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let attached_flag = Arc::new(AtomicBool::new(false));
    let attached_count = Arc::new(AtomicUsize::new(0));

    let c_log = log.clone();
    let c_flag = attached_flag.clone();
    let c_count = attached_count.clone();
    let contributor = Arc::new(StaticContributor {
        name: "server-contrib".to_string(),
        log: log.clone(),
        seen_contexts: seen,
        fail: None,
        contribution_fn: Box::new(move || {
            c_flag.store(true, Ordering::SeqCst);
            c_count.fetch_add(1, Ordering::SeqCst);
            let inner_log = c_log.clone();
            SessionContribution::new()
                .with_approval_recorder_wrapper(Arc::new(|inner| {
                    Arc::new(BlockingWrapperRecorder {
                        inner,
                        reason: "contrib denied always-allow".to_string(),
                    })
                }))
                .with_async_shutdown_hook(Arc::new(RecordingAsyncShutdown {
                    label: "server-async-shutdown".to_string(),
                    log: inner_log,
                    delay: Duration::ZERO,
                }))
        }),
    });

    let hooks = RuntimeHooks::new()
        .with_interactive(true)
        .add_session_contributor(contributor);
    let factory = AppServerFactoryBuilder::new(env.paths.clone(), cfg)
        .with_options(env.options())
        .with_hooks(hooks)
        .with_provider(provider)
        .with_approval_recorder(Arc::new(DummyRecorder { label: "base" }))
        .build_async();

    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    let state = Arc::new(loom_app_server::server::ConnectionState::new_async(
        ServerConfig::new(Arc::new(loom_testing::MemoryBlobStore::new())),
        factory,
        tx,
    ));
    let create_req = Request::new(RequestId::Number(1), "session/create").with_params(json!({}));
    loom_app_server::handlers::dispatch(state.clone(), create_req).await;
    let created = match rx.recv().await.unwrap() {
        loom_app_server::server::Outbound::Response(loom_protocol::Response::Success {
            result,
            ..
        }) => result,
        other => panic!("expected success response, got {other:?}"),
    };
    let session_id = created["session_id"].as_str().unwrap().to_string();
    assert!(attached_flag.load(Ordering::SeqCst));
    assert_eq!(attached_count.load(Ordering::SeqCst), 1);

    let delete_req = Request::new(RequestId::Number(2), "session/delete")
        .with_params(json!({ "session_id": session_id }));
    loom_app_server::handlers::dispatch(state, delete_req).await;
    match rx.recv().await.unwrap() {
        loom_app_server::server::Outbound::Response(loom_protocol::Response::Success {
            ..
        }) => {}
        other => panic!("expected delete success response, got {other:?}"),
    }

    assert_eq!(
        *log.lock().unwrap(),
        vec!["attach:server-contrib", "server-async-shutdown"]
    );

    // Also verify plain async builder compiles and works.
    let plain_factory =
        AppServerFactoryBuilder::new(env.paths.clone(), env.config(Some("default")))
            .with_options(env.options())
            .with_hooks(RuntimeHooks::new())
            .with_provider(Arc::new(ScriptedProvider::new(Vec::new())))
            .build_async();
    let backend = (plain_factory)(BackendRequest::default()).await.unwrap();
    assert!(!backend.session_id().is_empty());
}

#[tokio::test]
async fn child_session_inherits_contributors_with_parent_id_and_fails_closed() {
    let env = TestEnv::new();
    let cfg = env.config(Some("default"));
    let resolved = env.resolved(&cfg);
    let provider = Arc::new(ScriptedProvider::new(Vec::new()));
    let log = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let fail_children = Arc::new(AtomicBool::new(false));

    struct ConditionalChildContributor {
        log: Arc<Mutex<Vec<String>>>,
        seen: SeenContexts,
        fail_children: Arc<AtomicBool>,
    }

    #[async_trait]
    impl SessionContributor for ConditionalChildContributor {
        async fn attach(
            &self,
            ctx: &SessionAttachContext<'_>,
        ) -> Result<SessionContribution, LoomError> {
            self.log
                .lock()
                .unwrap()
                .push(format!("attach:{}", ctx.session_id));
            self.seen.lock().unwrap().push((
                ctx.session_id.to_string(),
                ctx.parent_session_id.map(str::to_string),
                ctx.interactive,
            ));
            if ctx.parent_session_id.is_some() && self.fail_children.load(Ordering::SeqCst) {
                return Err(LoomError::new(
                    ErrorKind::Permission,
                    "child contributor denied",
                ));
            }
            let log = self.log.clone();
            let sid = ctx.session_id.to_string();
            Ok(
                SessionContribution::new().with_async_shutdown_hook(Arc::new(
                    RecordingAsyncShutdown {
                        label: format!("shutdown:{sid}"),
                        log,
                        delay: Duration::ZERO,
                    },
                )),
            )
        }
    }

    let contributor = Arc::new(ConditionalChildContributor {
        log: log.clone(),
        seen: seen.clone(),
        fail_children: fail_children.clone(),
    });
    let parent_hooks = RuntimeHooks::new()
        .with_interactive(true)
        .add_session_contributor(contributor);
    let parent = RuntimeSession::new_async(
        env.paths.clone(),
        cfg.clone(),
        resolved.clone(),
        Some(provider.clone()),
        env.options(),
        parent_hooks,
    )
    .await
    .unwrap();
    let parent_id = parent.session_id().to_string();
    assert_eq!(parent.parent_session_id(), None);
    assert_eq!(parent.session_contributors().len(), 1);

    let mut child_hooks = RuntimeHooks::new();
    for contributor in parent.session_contributors() {
        child_hooks = child_hooks.add_session_contributor(Arc::clone(contributor));
    }
    let child = RuntimeSession::new_child_async(
        env.paths.clone(),
        cfg.clone(),
        resolved.clone(),
        &parent_id,
        Some(provider.clone()),
        env.options(),
        child_hooks.clone(),
    )
    .await
    .unwrap();
    assert_eq!(child.parent_session_id(), Some(parent_id.as_str()));

    let contexts = seen.lock().unwrap().clone();
    assert_eq!(contexts.len(), 2);
    assert_eq!(contexts[0].1, None);
    assert_eq!(contexts[1].1.as_deref(), Some(parent_id.as_str()));

    child.shutdown_async().await;

    fail_children.store(true, Ordering::SeqCst);
    let err = match RuntimeSession::new_child_async(
        env.paths.clone(),
        cfg,
        resolved,
        &parent_id,
        Some(provider),
        env.options(),
        child_hooks,
    )
    .await
    {
        Ok(_) => panic!("expected child attach failure"),
        Err(err) => err,
    };
    assert_eq!(err.kind, ErrorKind::Permission);
    parent.shutdown_async().await;
}
