use super::*;
use async_trait::async_trait;
use loom_artifacts::FileBlobStore;
use loom_core::{AgentEndReason, AgentEvent, AgentInput, CancellationToken, PermissionBroker};
use loom_protocol::results::ResourceReloadResult;
use loom_session::{FileSessionStore, SessionStore};
use serde_json::json;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Mutex as AsyncMutex;

use crate::backend::{BackendRequest, SteerSink};
use crate::facets::{CommandFacet, ExtensionFacet};
use crate::runtime::{RuntimeShared, SessionRuntime};
use crate::server::ServerConfig;

struct NullSteer;
impl SteerSink for NullSteer {
    fn steer(&self, _input: AgentInput) -> bool {
        true
    }
}

struct GuardTestBackend {
    session_id: String,
    store: Arc<dyn SessionStore>,
    command_calls: Arc<AtomicUsize>,
    ext_reload_calls: Arc<AtomicUsize>,
    res_reload_calls: Arc<AtomicUsize>,
}

#[async_trait]
impl CommandFacet for GuardTestBackend {
    async fn run_command(
        &mut self,
        _session_id: &str,
        _name: &str,
        _arguments: &str,
    ) -> Result<CommandRunResult, LoomError> {
        self.command_calls.fetch_add(1, Ordering::SeqCst);
        Ok(CommandRunResult::display(""))
    }
}

#[async_trait]
impl ExtensionFacet for GuardTestBackend {
    fn try_reload_extensions(&mut self) -> Result<bool, LoomError> {
        self.ext_reload_calls.fetch_add(1, Ordering::SeqCst);
        Ok(true)
    }
}

#[async_trait]
impl SessionBackend for GuardTestBackend {
    fn session_id(&self) -> String {
        self.session_id.clone()
    }
    fn model(&self) -> Option<String> {
        None
    }
    fn store(&self) -> Arc<dyn SessionStore> {
        self.store.clone()
    }
    fn set_permission_broker(&mut self, _broker: Option<Arc<dyn PermissionBroker>>) {}
    fn steering_handle(&self) -> Box<dyn SteerSink> {
        Box::new(NullSteer)
    }
    fn command_facet(&self) -> Option<&dyn CommandFacet> {
        Some(self)
    }
    fn command_facet_mut(&mut self) -> Option<&mut dyn CommandFacet> {
        Some(self)
    }
    fn extension_facet(&self) -> Option<&dyn ExtensionFacet> {
        Some(self)
    }
    fn extension_facet_mut(&mut self) -> Option<&mut dyn ExtensionFacet> {
        Some(self)
    }
    async fn reload_resources(
        &mut self,
        _session_id: &str,
    ) -> Result<ResourceReloadResult, LoomError> {
        self.res_reload_calls.fetch_add(1, Ordering::SeqCst);
        Ok(ResourceReloadResult {
            added: Vec::new(),
            updated: Vec::new(),
            removed: Vec::new(),
            invalid: Vec::new(),
            generation: 1,
            diagnostics: Vec::new(),
            model_index_changed: false,
            commands_changed: false,
        })
    }
    async fn run_turn(
        &mut self,
        _input: AgentInput,
        _cancel: CancellationToken,
        _on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        Ok(AgentEndReason::Completed)
    }
    async fn compact(&mut self, _cancel: CancellationToken) -> Result<bool, LoomError> {
        Ok(false)
    }
}

async fn setup_guard_state() -> (
    tempfile::TempDir,
    Arc<ConnectionState>,
    Arc<SessionRuntime>,
    Arc<AtomicUsize>,
    Arc<AtomicUsize>,
    Arc<AtomicUsize>,
) {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let session_id = store.create().unwrap().id;
    let (outbound, _rx) = tokio::sync::mpsc::channel(8);
    let config = ServerConfig::new(Arc::new(FileBlobStore::for_dir(dir.path().join("blobs"))))
        .with_store(store.clone());
    let factory: crate::backend::BackendFactory = Arc::new(|_req: BackendRequest| {
        Err(LoomError::new(loom_core::ErrorKind::Internal, "unused"))
    });
    let state = Arc::new(ConnectionState::new(config, factory, outbound.clone()));
    let command_calls = Arc::new(AtomicUsize::new(0));
    let ext_reload_calls = Arc::new(AtomicUsize::new(0));
    let res_reload_calls = Arc::new(AtomicUsize::new(0));
    let runtime = Arc::new(SessionRuntime {
        shared: Arc::new(RuntimeShared::new(
            session_id.clone(),
            store.clone(),
            outbound,
            8,
        )),
        backend: AsyncMutex::new(Box::new(GuardTestBackend {
            session_id: session_id.clone(),
            store,
            command_calls: command_calls.clone(),
            ext_reload_calls: ext_reload_calls.clone(),
            res_reload_calls: res_reload_calls.clone(),
        })),
        extension_ui: None,
        extensions_enabled: true,
        ownership: crate::runtime::RuntimeOwnership::Standalone,
        detached: std::sync::atomic::AtomicBool::new(false),
        background_tasks: StdMutex::new(Vec::new()),
    });
    state
        .ownership
        .insert(session_id.clone(), runtime.clone())
        .await;
    (
        dir,
        state,
        runtime,
        command_calls,
        ext_reload_calls,
        res_reload_calls,
    )
}

#[tokio::test]
async fn command_run_and_reloads_reject_deleting_and_deleted_sessions() {
    let (_dir, state, runtime, command_calls, ext_reload_calls, res_reload_calls) =
        setup_guard_state().await;
    let session_id = runtime.shared.session_id.clone();

    // Race case: mark_deleting while each handler waits on the backend lock.
    let held = runtime.backend.lock().await;
    let (s1, s2, s3) = (state.clone(), state.clone(), state.clone());
    let (id1, id2, id3) = (session_id.clone(), session_id.clone(), session_id.clone());
    let t1 = tokio::spawn(async move {
        command_run(
            &s1,
            &Request::new(1, methods::COMMAND_RUN).with_params(json!({
                "session_id": id1,
                "name": "demo"
            })),
        )
        .await
    });
    let t2 = tokio::spawn(async move {
        extension_reload(
            &s2,
            &Request::new(2, methods::EXTENSION_RELOAD).with_params(json!({
                "session_id": id2
            })),
        )
        .await
    });
    let t3 = tokio::spawn(async move {
        resource_reload(
            &s3,
            &Request::new(3, methods::RESOURCE_RELOAD).with_params(json!({
                "session_id": id3
            })),
        )
        .await
    });
    tokio::task::yield_now().await;
    runtime.shared.mark_deleting();
    drop(held);

    for (label, res) in [
        ("command/run", t1.await.unwrap()),
        ("extension/reload", t2.await.unwrap()),
        ("resource/reload", t3.await.unwrap()),
    ] {
        let err = res.unwrap_err();
        assert_eq!(
            err.code,
            error_codes::SESSION_NOT_FOUND,
            "{label} must reject deleting session"
        );
    }

    // Deleted case after releasing lock.
    runtime.shared.mark_deleted();
    let err_cmd = command_run(
        &state,
        &Request::new(4, methods::COMMAND_RUN).with_params(json!({
            "session_id": session_id,
            "name": "demo"
        })),
    )
    .await
    .unwrap_err();
    let err_ext = extension_reload(
        &state,
        &Request::new(5, methods::EXTENSION_RELOAD).with_params(json!({
            "session_id": session_id
        })),
    )
    .await
    .unwrap_err();
    let err_res = resource_reload(
        &state,
        &Request::new(6, methods::RESOURCE_RELOAD).with_params(json!({
            "session_id": session_id
        })),
    )
    .await
    .unwrap_err();
    assert_eq!(err_cmd.code, error_codes::SESSION_NOT_FOUND);
    assert_eq!(err_ext.code, error_codes::SESSION_NOT_FOUND);
    assert_eq!(err_res.code, error_codes::SESSION_NOT_FOUND);

    assert_eq!(command_calls.load(Ordering::SeqCst), 0);
    assert_eq!(ext_reload_calls.load(Ordering::SeqCst), 0);
    assert_eq!(res_reload_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn cached_commands_and_extensions_survive_transient_list_errors() {
    struct TransientFailBackend {
        session_id: String,
        store: Arc<dyn SessionStore>,
        fail: Arc<std::sync::atomic::AtomicBool>,
    }
    #[async_trait]
    impl CommandFacet for TransientFailBackend {
        async fn list_commands(
            &mut self,
            _session_id: &str,
        ) -> Result<Vec<CommandInfo>, LoomError> {
            if self.fail.load(Ordering::SeqCst) {
                return Err(LoomError::new(
                    loom_core::ErrorKind::Internal,
                    "transient command error",
                ));
            }
            Ok(vec![CommandInfo {
                name: "cached-cmd".to_string(),
                description: "ok".to_string(),
                kind: loom_protocol::results::CommandKind::Extension,
                source: None,
                argument_hint: None,
                output_action: loom_protocol::results::CommandOutputAction::Display,
                action: None,
                hidden: false,
                overrides_local: false,
                aliases: Vec::new(),
                has_completions: false,
                keybinding_hint: None,
            }])
        }
    }
    #[async_trait]
    impl ExtensionFacet for TransientFailBackend {
        async fn list_extensions(
            &mut self,
            _session_id: &str,
        ) -> Result<(u64, Vec<loom_protocol::results::ExtensionInfo>), LoomError> {
            if self.fail.load(Ordering::SeqCst) {
                return Err(LoomError::new(
                    loom_core::ErrorKind::Internal,
                    "transient ext error",
                ));
            }
            Ok((
                7,
                vec![loom_protocol::results::ExtensionInfo {
                    name: "cached-ext".to_string(),
                    version: "1.0.0".to_string(),
                    source: None,
                    api_version: None,
                    capabilities: Vec::new(),
                    errors: Vec::new(),
                }],
            ))
        }
    }
    #[async_trait]
    impl SessionBackend for TransientFailBackend {
        fn session_id(&self) -> String {
            self.session_id.clone()
        }
        fn model(&self) -> Option<String> {
            None
        }
        fn store(&self) -> Arc<dyn SessionStore> {
            self.store.clone()
        }
        fn set_permission_broker(&mut self, _broker: Option<Arc<dyn PermissionBroker>>) {}
        fn steering_handle(&self) -> Box<dyn SteerSink> {
            Box::new(NullSteer)
        }
        fn command_facet(&self) -> Option<&dyn CommandFacet> {
            Some(self)
        }
        fn command_facet_mut(&mut self) -> Option<&mut dyn CommandFacet> {
            Some(self)
        }
        fn extension_facet(&self) -> Option<&dyn ExtensionFacet> {
            Some(self)
        }
        fn extension_facet_mut(&mut self) -> Option<&mut dyn ExtensionFacet> {
            Some(self)
        }
        async fn run_turn(
            &mut self,
            _input: AgentInput,
            _cancel: CancellationToken,
            _on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
        ) -> Result<AgentEndReason, LoomError> {
            Ok(AgentEndReason::Completed)
        }
        async fn compact(&mut self, _cancel: CancellationToken) -> Result<bool, LoomError> {
            Ok(false)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let session_id = store.create().unwrap().id;
    let (outbound, _rx) = tokio::sync::mpsc::channel(8);
    let config = ServerConfig::new(Arc::new(FileBlobStore::for_dir(dir.path().join("blobs"))))
        .with_store(store.clone());
    let factory: crate::backend::BackendFactory = Arc::new(|_req: BackendRequest| {
        Err(LoomError::new(loom_core::ErrorKind::Internal, "unused"))
    });
    let state = Arc::new(ConnectionState::new(config, factory, outbound.clone()));
    let fail = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let runtime = Arc::new(SessionRuntime {
        shared: Arc::new(RuntimeShared::new(
            session_id.clone(),
            store.clone(),
            outbound,
            8,
        )),
        backend: AsyncMutex::new(Box::new(TransientFailBackend {
            session_id: session_id.clone(),
            store,
            fail: fail.clone(),
        })),
        extension_ui: None,
        extensions_enabled: true,
        ownership: crate::runtime::RuntimeOwnership::Standalone,
        detached: std::sync::atomic::AtomicBool::new(false),
        background_tasks: StdMutex::new(Vec::new()),
    });
    state
        .ownership
        .insert(session_id.clone(), runtime.clone())
        .await;

    let cmds_ok = command_list(
        &state,
        &Request::new(1, methods::COMMAND_LIST).with_params(json!({ "session_id": session_id })),
    )
    .await
    .expect("initial command_list succeeds");
    assert_eq!(cmds_ok["commands"][0]["name"], "cached-cmd");
    let exts_ok = extension_list(
        &state,
        &Request::new(2, methods::EXTENSION_LIST).with_params(json!({ "session_id": session_id })),
    )
    .await
    .expect("initial extension_list succeeds");
    assert_eq!(exts_ok["generation"], 7);

    // Transient errors must not wipe cached commands or extensions.
    fail.store(true, Ordering::SeqCst);
    assert!(
        command_list(
            &state,
            &Request::new(3, methods::COMMAND_LIST)
                .with_params(json!({ "session_id": session_id })),
        )
        .await
        .is_err()
    );
    assert!(
        extension_list(
            &state,
            &Request::new(4, methods::EXTENSION_LIST)
                .with_params(json!({ "session_id": session_id })),
        )
        .await
        .is_err()
    );

    let rt_state = runtime.shared.state.lock().await;
    assert_eq!(
        rt_state.commands.as_ref().unwrap()[0].name,
        "cached-cmd",
        "cached commands must survive transient list_commands error"
    );
    let cached_ext = rt_state.extensions.as_ref().unwrap();
    assert_eq!(cached_ext.0, 7);
    assert_eq!(
        cached_ext.1[0].name, "cached-ext",
        "cached extensions must survive transient list_extensions error"
    );
}

#[tokio::test]
async fn active_command_blocks_unsubscribe_prompt_and_continue_while_cancel_succeeds() {
    struct BlockingCommandBackend {
        session_id: String,
        store: Arc<dyn SessionStore>,
        broker: Option<Arc<dyn PermissionBroker>>,
        entered: Arc<tokio::sync::Notify>,
        cancelled: Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait]
    impl CommandFacet for BlockingCommandBackend {
        async fn run_command_cancellable(
            &mut self,
            _session_id: &str,
            _name: &str,
            _arguments: &str,
            cancel: CancellationToken,
        ) -> Result<CommandRunResult, LoomError> {
            self.entered.notify_one();
            let broker = self.broker.clone().expect("broker attached");
            let req = loom_core::PermissionRequest::new(
                "cmd-call-1",
                "cmd_action",
                json!({ "arg": "v" }),
                loom_core::PermissionMode::new("ask"),
                false,
            );
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    self.cancelled.store(true, Ordering::SeqCst);
                    Err(LoomError::cancel())
                }
                decision = broker.request_approval(&req) => {
                    if matches!(decision, loom_core::PermissionDecision::Allow) {
                        Ok(CommandRunResult::display("done"))
                    } else {
                        self.cancelled.store(true, Ordering::SeqCst);
                        Err(LoomError::cancel())
                    }
                }
            }
        }
    }

    #[async_trait]
    impl SessionBackend for BlockingCommandBackend {
        fn session_id(&self) -> String {
            self.session_id.clone()
        }
        fn model(&self) -> Option<String> {
            None
        }
        fn store(&self) -> Arc<dyn SessionStore> {
            self.store.clone()
        }
        fn set_permission_broker(&mut self, broker: Option<Arc<dyn PermissionBroker>>) {
            self.broker = broker;
        }
        fn steering_handle(&self) -> Box<dyn SteerSink> {
            Box::new(NullSteer)
        }
        fn command_facet(&self) -> Option<&dyn CommandFacet> {
            Some(self)
        }
        fn command_facet_mut(&mut self) -> Option<&mut dyn CommandFacet> {
            Some(self)
        }
        async fn run_turn(
            &mut self,
            _input: AgentInput,
            _cancel: CancellationToken,
            _on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
        ) -> Result<AgentEndReason, LoomError> {
            Ok(AgentEndReason::Completed)
        }
        async fn compact(&mut self, _cancel: CancellationToken) -> Result<bool, LoomError> {
            Ok(false)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let journal_dir = dir.path().join("journals");
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let session_id = store.create().unwrap().id;
    let (outbound, mut rx) = tokio::sync::mpsc::channel(16);
    let config = ServerConfig::new(Arc::new(FileBlobStore::for_dir(dir.path().join("blobs"))))
        .with_store(store.clone())
        .with_journal_dir(&journal_dir);
    let factory: crate::backend::BackendFactory = Arc::new(|_req: BackendRequest| {
        Err(LoomError::new(loom_core::ErrorKind::Internal, "unused"))
    });
    let state = Arc::new(ConnectionState::new(config, factory, outbound.clone()));
    let shared = Arc::new(
        RuntimeShared::with_ownership_and_journal(
            session_id.clone(),
            store.clone(),
            state.ownership.clone(),
            16,
            None,
            Some(&journal_dir),
            None,
        )
        .expect("shared with journal"),
    );
    let broker: Arc<dyn PermissionBroker> =
        Arc::new(crate::broker::ProtocolPermissionBroker::new(shared.clone()));
    let entered = Arc::new(tokio::sync::Notify::new());
    let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let runtime = Arc::new(SessionRuntime {
        shared: shared.clone(),
        backend: AsyncMutex::new(Box::new(BlockingCommandBackend {
            session_id: session_id.clone(),
            store,
            broker: Some(broker),
            entered: entered.clone(),
            cancelled: cancelled.clone(),
        })),
        extension_ui: None,
        extensions_enabled: true,
        ownership: crate::runtime::RuntimeOwnership::Standalone,
        detached: std::sync::atomic::AtomicBool::new(false),
        background_tasks: StdMutex::new(Vec::new()),
    });
    state
        .ownership
        .insert(session_id.clone(), runtime.clone())
        .await;
    state.ensure_subscribed(&session_id).await;

    let cmd_state = state.clone();
    let cmd_sid = session_id.clone();
    let cmd_task = tokio::spawn(async move {
        command_run(
            &cmd_state,
            &Request::new(1, methods::COMMAND_RUN).with_params(json!({
                "session_id": cmd_sid,
                "name": "slow"
            })),
        )
        .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified())
        .await
        .expect("command entered backend");
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while shared.pending_ui_prompt_count() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("command blocked on pending approval");

    // Simulate a queued follow-up present alongside the running command to
    // verify session/cancel still targets the running Command.
    runtime
        .shared
        .state
        .lock()
        .await
        .follow_ups
        .push_back(crate::runtime::QueuedTurn {
            turn_id: "queued-1".to_string(),
            input: AgentInput::text("later"),
            wake: false,
            entry_backed: false,
        });

    let unsub_err = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        crate::handlers::session::unsubscribe(
            &state,
            &Request::new(2, methods::SESSION_UNSUBSCRIBE)
                .with_params(json!({ "session_id": session_id })),
        ),
    )
    .await
    .expect("unsubscribe must not deadlock")
    .expect_err("unsubscribe must reject while command is running");
    assert_eq!(unsub_err.code, error_codes::INVALID_STATE);
    assert!(!runtime.is_detached());
    assert!(!runtime.shared.is_unsubscribed());

    let continue_err = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        crate::handlers::session::continue_work(
            &state,
            &Request::new(3, methods::SESSION_CONTINUE)
                .with_params(json!({ "session_id": session_id })),
        ),
    )
    .await
    .expect("continue must not deadlock")
    .expect_err("continue must reject while command is running");
    assert_eq!(continue_err.code, error_codes::INVALID_STATE);

    tokio::time::timeout(
        std::time::Duration::from_secs(1),
        crate::handlers::session::prompt(
            &state,
            &Request::new(4, methods::SESSION_PROMPT).with_params(json!({
                "session_id": session_id,
                "content": [{ "type": "text", "text": "hi" }],
                "streaming_behavior": "follow_up"
            })),
            loom_protocol::jsonrpc::RequestId::Number(4),
        ),
    )
    .await
    .expect("prompt must not deadlock");
    // Drain any prior notifications (e.g. InteractionPending from the approval)
    // and assert the prompt response itself is INVALID_STATE.
    let prompt_error_code = loop {
        match rx.recv().await.expect("prompt error response") {
            crate::server::Outbound::Response(loom_protocol::jsonrpc::Response::Error {
                error,
                ..
            }) => break error.code,
            crate::server::Outbound::Response(other) => {
                panic!("expected error response, got {other:?}");
            }
            crate::server::Outbound::Notification(_) => continue,
        }
    };
    assert_eq!(prompt_error_code, error_codes::INVALID_STATE);

    let cancel_val = crate::handlers::session::cancel(
        &state,
        &Request::new(5, methods::SESSION_CANCEL).with_params(json!({ "session_id": session_id })),
    )
    .await
    .expect("session/cancel succeeds while command runs");
    assert_eq!(cancel_val["status"], "cancelling");

    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), cmd_task)
        .await
        .expect("command finishes after cancel")
        .unwrap()
        .expect_err("cancelled command returns error");
    assert!(cancelled.load(Ordering::SeqCst));
    assert!(runtime.shared.state.lock().await.is_idle());
}

#[tokio::test]
async fn wake_queued_during_command_run_promotes_to_turn_on_completion() {
    struct WakePromotingCommandBackend {
        session_id: String,
        store: Arc<dyn SessionStore>,
        shared: Arc<RuntimeShared>,
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
        wake_ran: Arc<tokio::sync::Notify>,
        post_command: bool,
        check_guard: bool,
        commands_changed: bool,
        ext_updates: Vec<loom_protocol::ExtensionStateSnapshot>,
    }

    #[async_trait]
    impl CommandFacet for WakePromotingCommandBackend {
        async fn list_commands(
            &mut self,
            _session_id: &str,
        ) -> Result<Vec<CommandInfo>, LoomError> {
            if std::mem::take(&mut self.check_guard) {
                let op = self
                    .shared
                    .state
                    .try_lock()
                    .expect("state lock uncontended while backend lock is held")
                    .exclusive_op_kind();
                assert_eq!(
                    op,
                    Some(crate::runtime::ExclusiveOpKind::Command),
                    "Command guard must stay active through post-command drains"
                );
            }
            Ok(Vec::new())
        }
        async fn run_command_cancellable(
            &mut self,
            _session_id: &str,
            _name: &str,
            _arguments: &str,
            _cancel: CancellationToken,
        ) -> Result<CommandRunResult, LoomError> {
            self.entered.notify_one();
            self.release.notified().await;
            self.post_command = true;
            self.check_guard = true;
            self.commands_changed = true;
            self.ext_updates
                .push(loom_protocol::ExtensionStateSnapshot {
                    extension: "demo".to_string(),
                    key: "status".to_string(),
                    revision: 1,
                    value: json!({ "ready": true }),
                    status: None,
                });
            Ok(CommandRunResult::display("ok"))
        }
        fn take_commands_changed(&mut self) -> bool {
            std::mem::take(&mut self.commands_changed)
        }
    }

    impl ExtensionFacet for WakePromotingCommandBackend {
        fn take_extension_state_updates(&mut self) -> Vec<loom_protocol::ExtensionStateSnapshot> {
            std::mem::take(&mut self.ext_updates)
        }
    }

    #[async_trait]
    impl SessionBackend for WakePromotingCommandBackend {
        fn session_id(&self) -> String {
            self.session_id.clone()
        }
        fn model(&self) -> Option<String> {
            self.post_command.then(|| "post-cmd-model".to_string())
        }
        fn store(&self) -> Arc<dyn SessionStore> {
            self.store.clone()
        }
        fn set_permission_broker(&mut self, _broker: Option<Arc<dyn PermissionBroker>>) {}
        fn steering_handle(&self) -> Box<dyn SteerSink> {
            Box::new(NullSteer)
        }
        fn command_facet(&self) -> Option<&dyn CommandFacet> {
            Some(self)
        }
        fn command_facet_mut(&mut self) -> Option<&mut dyn CommandFacet> {
            Some(self)
        }
        fn extension_facet(&self) -> Option<&dyn ExtensionFacet> {
            Some(self)
        }
        fn extension_facet_mut(&mut self) -> Option<&mut dyn ExtensionFacet> {
            Some(self)
        }
        async fn run_turn(
            &mut self,
            _input: AgentInput,
            _cancel: CancellationToken,
            _on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
        ) -> Result<AgentEndReason, LoomError> {
            Ok(AgentEndReason::Completed)
        }
        async fn run_wake_turn(
            &mut self,
            _input: AgentInput,
            _cancel: CancellationToken,
            on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
        ) -> Result<AgentEndReason, LoomError> {
            let msg = loom_core::Message::assistant(vec![loom_core::ContentBlock::text("woke")]);
            on_event(&AgentEvent::MessageStart {
                message: msg.clone(),
            });
            on_event(&AgentEvent::MessageEnd { message: msg });
            self.wake_ran.notify_one();
            Ok(AgentEndReason::Completed)
        }
        async fn compact(&mut self, _cancel: CancellationToken) -> Result<bool, LoomError> {
            Ok(false)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let session_id = store.create().unwrap().id;
    let (outbound, mut rx) = tokio::sync::mpsc::channel(32);
    let config = ServerConfig::new(Arc::new(FileBlobStore::for_dir(dir.path().join("blobs"))))
        .with_store(store.clone());
    let factory: crate::backend::BackendFactory = Arc::new(|_req: BackendRequest| {
        Err(LoomError::new(loom_core::ErrorKind::Internal, "unused"))
    });
    let state = Arc::new(ConnectionState::new(config, factory, outbound.clone()));
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let wake_ran = Arc::new(tokio::sync::Notify::new());
    let shared = Arc::new(RuntimeShared::new(
        session_id.clone(),
        store.clone(),
        outbound,
        32,
    ));
    let runtime = Arc::new(SessionRuntime {
        shared: shared.clone(),
        backend: AsyncMutex::new(Box::new(WakePromotingCommandBackend {
            session_id: session_id.clone(),
            store,
            shared,
            entered: entered.clone(),
            release: release.clone(),
            wake_ran: wake_ran.clone(),
            post_command: false,
            check_guard: false,
            commands_changed: false,
            ext_updates: Vec::new(),
        })),
        extension_ui: None,
        extensions_enabled: false,
        ownership: crate::runtime::RuntimeOwnership::Standalone,
        detached: std::sync::atomic::AtomicBool::new(false),
        background_tasks: StdMutex::new(Vec::new()),
    });
    state
        .ownership
        .insert(session_id.clone(), runtime.clone())
        .await;

    let cmd_state = state.clone();
    let cmd_sid = session_id.clone();
    let cmd_task = tokio::spawn(async move {
        command_run(
            &cmd_state,
            &Request::new(1, methods::COMMAND_RUN).with_params(json!({
                "session_id": cmd_sid,
                "name": "demo",
                "client_request_id": "cmd-wake-1"
            })),
        )
        .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified())
        .await
        .expect("command entered backend");

    {
        let mut rt_state = runtime.shared.state.lock().await;
        assert_eq!(
            rt_state.exclusive_op_kind(),
            Some(crate::runtime::ExclusiveOpKind::Command)
        );
        rt_state.follow_ups.push_back(crate::runtime::QueuedTurn {
            turn_id: "wake-during-command".to_string(),
            input: AgentInput::text("wake after command"),
            wake: true,
            entry_backed: false,
        });
        runtime.shared.sync_user_input_pending(&rt_state);
    }
    assert!(runtime.shared.user_input_pending.load(Ordering::SeqCst));

    release.notify_one();
    cmd_task.await.unwrap().expect("command/run must succeed");

    tokio::time::timeout(std::time::Duration::from_secs(2), wake_ran.notified())
        .await
        .expect("queued wake input must be promoted once command/run completes");
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let idle = runtime.shared.state.lock().await.is_idle();
            if idle {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("promoted wake turn finishes");
    assert!(
        !runtime.shared.user_input_pending.load(Ordering::SeqCst),
        "user_input_pending must clear after promoted wake turn runs"
    );
    assert!(
        runtime
            .shared
            .state
            .lock()
            .await
            .idempotency
            .get(methods::COMMAND_RUN, "cmd-wake-1")
            .is_some(),
        "command/run idempotency entry must be recorded"
    );

    let mut types = Vec::new();
    while let Ok(item) = rx.try_recv() {
        if let crate::server::Outbound::Notification(notif) = item
            && let Some(kind) = notif
                .params
                .as_ref()
                .and_then(|p| p.pointer("/event/type"))
                .and_then(Value::as_str)
        {
            types.push(kind.to_string());
        }
    }
    let pos = |name: &str| {
        types
            .iter()
            .position(|t| t == name)
            .unwrap_or_else(|| panic!("missing event {name} in {types:?}"))
    };
    let msg_start = pos("message_start");
    let msg_end = pos("message_end");
    for post_evt in ["extension_state", "state_changed", "commands_changed"] {
        let idx = pos(post_evt);
        assert!(
            idx < msg_start && idx < msg_end,
            "{post_evt} must precede wake message events: {types:?}"
        );
    }
}

#[tokio::test]
async fn exclusive_op_guard_drop_promotes_queued_wake_input() {
    struct DropWakeBackend {
        session_id: String,
        store: Arc<dyn SessionStore>,
        wake_ran: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl SessionBackend for DropWakeBackend {
        fn session_id(&self) -> String {
            self.session_id.clone()
        }
        fn model(&self) -> Option<String> {
            None
        }
        fn store(&self) -> Arc<dyn SessionStore> {
            self.store.clone()
        }
        fn set_permission_broker(&mut self, _broker: Option<Arc<dyn PermissionBroker>>) {}
        fn steering_handle(&self) -> Box<dyn SteerSink> {
            Box::new(NullSteer)
        }
        async fn run_turn(
            &mut self,
            _input: AgentInput,
            _cancel: CancellationToken,
            _on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
        ) -> Result<AgentEndReason, LoomError> {
            Ok(AgentEndReason::Completed)
        }
        async fn run_wake_turn(
            &mut self,
            _input: AgentInput,
            _cancel: CancellationToken,
            _on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
        ) -> Result<AgentEndReason, LoomError> {
            self.wake_ran.notify_one();
            Ok(AgentEndReason::Completed)
        }
        async fn compact(&mut self, _cancel: CancellationToken) -> Result<bool, LoomError> {
            Ok(false)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let session_id = store.create().unwrap().id;
    let (outbound, _rx) = tokio::sync::mpsc::channel(16);
    let wake_ran = Arc::new(tokio::sync::Notify::new());
    let runtime = Arc::new(SessionRuntime {
        shared: Arc::new(RuntimeShared::new(
            session_id.clone(),
            store.clone(),
            outbound,
            16,
        )),
        backend: AsyncMutex::new(Box::new(DropWakeBackend {
            session_id,
            store,
            wake_ran: wake_ran.clone(),
        })),
        extension_ui: None,
        extensions_enabled: false,
        ownership: crate::runtime::RuntimeOwnership::Standalone,
        detached: std::sync::atomic::AtomicBool::new(false),
        background_tasks: StdMutex::new(Vec::new()),
    });

    let guard = crate::runtime::ExclusiveOpGuard::begin(
        &runtime,
        crate::runtime::ExclusiveOpKind::BranchOp,
        CancellationToken::new(),
        "busy",
    )
    .await
    .expect("guard begins");
    {
        let mut rt_state = runtime.shared.state.lock().await;
        rt_state.follow_ups.push_back(crate::runtime::QueuedTurn {
            turn_id: "wake-on-drop".to_string(),
            input: AgentInput::text("wake after drop"),
            wake: true,
            entry_backed: false,
        });
        runtime.shared.sync_user_input_pending(&rt_state);
    }
    drop(guard);

    tokio::time::timeout(std::time::Duration::from_secs(2), wake_ran.notified())
        .await
        .expect("ExclusiveOpGuard drop must promote queued wake input");
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let idle = runtime.shared.state.lock().await.is_idle();
            if idle {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("promoted wake turn finishes");
    assert!(!runtime.shared.user_input_pending.load(Ordering::SeqCst));
}
