//! Integration tests for lock-free `command/complete` and authoritative UI
//! prompt wait state tracking across interactions and nested extension UI prompts.

mod common;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use common::extension_ui::ExtensionUiCommand;
use common::{RunBehavior, TestClient, TestEnv, create_session, prompt_params, spawn_server};
use loom_app_server::CommandCompleter;
use loom_core::{CancellationToken, LoomError};
use loom_protocol::results::CommandCompleteResult;
use loom_protocol::triggers::{TriggerItem, TriggerKind};
use loom_protocol::{SessionEvent, UiDocument, UiNode};
use serde_json::{Value, json};
use tokio::sync::Notify;

struct StaticCompleter {
    items: Vec<TriggerItem>,
}

#[async_trait]
impl CommandCompleter for StaticCompleter {
    async fn complete(
        &self,
        command: &str,
        prefix: &str,
        _limit: usize,
        _cancel: CancellationToken,
    ) -> Result<CommandCompleteResult, LoomError> {
        let items = self
            .items
            .iter()
            .filter(|item| item.label.starts_with(prefix) || prefix.is_empty())
            .cloned()
            .map(|mut item| {
                item.group = Some(command.to_string());
                item
            })
            .collect();
        Ok(CommandCompleteResult {
            items,
            truncated: false,
        })
    }
}

struct HangingCompleter {
    token: Arc<std::sync::Mutex<Option<CancellationToken>>>,
}

#[async_trait]
impl CommandCompleter for HangingCompleter {
    async fn complete(
        &self,
        _command: &str,
        _prefix: &str,
        _limit: usize,
        cancel: CancellationToken,
    ) -> Result<CommandCompleteResult, LoomError> {
        *self.token.lock().unwrap() = Some(cancel.clone());
        cancel.cancelled().await;
        Err(LoomError::cancel())
    }
}

fn ui_doc(title: &str) -> UiDocument {
    UiDocument {
        title: Some(title.to_string()),
        body: vec![UiNode::Text {
            text: "Choose".to_string(),
            link: None,
        }],
        actions: Vec::new(),
    }
}

async fn next_notification(client: &mut TestClient, method: &str) -> Value {
    if let Some(position) = client
        .inbox
        .iter()
        .position(|message| message.get("method").and_then(Value::as_str) == Some(method))
    {
        return client.inbox.remove(position);
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let message = client.read_raw().await;
            if message.get("method").and_then(Value::as_str) == Some(method) {
                return message;
            }
            if message.get("method").is_some() {
                client.inbox.push(message);
            } else {
                client.responses.push(message);
            }
        }
    })
    .await
    .expect("notification timeout")
}

#[tokio::test]
async fn command_complete_succeeds_while_backend_lock_is_held() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let env = TestEnv::new(vec![RunBehavior::Gated {
        started: started.clone(),
        release: release.clone(),
    }]);
    *env.hooks.command_completer.lock().unwrap() = Some(Arc::new(StaticCompleter {
        items: vec![
            TriggerItem {
                id: "1".to_string(),
                label: "staging".to_string(),
                insert_text: "staging".to_string(),
                description: "Staging env".to_string(),
                kind: TriggerKind::Custom,
                group: None,
                color: None,
                disambiguator: None,
            },
            TriggerItem {
                id: "2".to_string(),
                label: "prod".to_string(),
                insert_text: "prod".to_string(),
                description: "Production env".to_string(),
                kind: TriggerKind::Custom,
                group: None,
                color: None,
                disambiguator: None,
            },
        ],
    }));

    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "hold lock", "follow_up"),
        )
        .await;
    started.notified().await;

    let result = tokio::time::timeout(
        Duration::from_secs(1),
        client.call(
            "command/complete",
            json!({
                "session_id": session_id,
                "command": "deploy",
                "prefix": "st",
            }),
        ),
    )
    .await
    .expect("command/complete must not block on backend lock");
    assert_eq!(result["items"].as_array().unwrap().len(), 1);
    assert_eq!(result["items"][0]["label"], "staging");
    assert_eq!(result["truncated"], false);

    release.notify_waiters();
    client
        .events_until(|p| matches!(p.event, SessionEvent::AgentEnd { .. }))
        .await;
}

#[tokio::test]
async fn command_complete_enforces_bounds_and_cancels_on_timeout() {
    let env = TestEnv::new(vec![]);
    let long = "z".repeat(400);
    let items: Vec<TriggerItem> = (0..80)
        .map(|i| TriggerItem {
            id: format!("id-{i}"),
            label: long.clone(),
            insert_text: format!("v-{i}"),
            description: long.clone(),
            kind: TriggerKind::Custom,
            group: None,
            color: None,
            disambiguator: Some(long.clone()),
        })
        .collect();
    *env.hooks.command_completer.lock().unwrap() = Some(Arc::new(StaticCompleter { items }));

    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    let res = client
        .call(
            "command/complete",
            json!({
                "session_id": session_id,
                "command": "deploy",
                "prefix": "",
                "limit": 100,
            }),
        )
        .await;
    assert_eq!(res["items"].as_array().unwrap().len(), 50);
    assert_eq!(res["truncated"], true);
    assert!(res["items"][0]["label"].as_str().unwrap().len() <= 256);
    assert!(res["items"][0]["description"].as_str().unwrap().len() <= 256);
    assert!(res["items"][0]["disambiguator"].as_str().unwrap().len() <= 256);

    let token = Arc::new(std::sync::Mutex::new(None));
    *env.hooks.command_completer.lock().unwrap() = Some(Arc::new(HangingCompleter {
        token: token.clone(),
    }));
    let session_id_2 = create_session(&mut client).await;
    let err = client
        .call_err(
            "command/complete",
            json!({
                "session_id": session_id_2,
                "command": "slow",
                "prefix": "",
            }),
        )
        .await;
    let msg = err["message"].as_str().unwrap_or("");
    assert!(msg.contains("timed out"), "got: {err}");
    let observed = token
        .lock()
        .unwrap()
        .clone()
        .expect("completer received cancellation token");
    assert!(observed.is_cancelled());
}

#[tokio::test]
async fn nested_ui_prompts_track_exact_depth_and_survive_snapshot_read() {
    let env = TestEnv::new(vec![RunBehavior::Approval {
        call_id: "call-1".to_string(),
        tool_name: "write".to_string(),
    }]);
    let (mut client, _handle) = spawn_server(&env);
    client
        .call(
            "initialize",
            json!({
                "client_info": {"name": "test-client", "version": "0.1.0"},
                "protocol_version": 1,
                "capabilities": { "extension_ui": true }
            }),
        )
        .await;
    let session_id = create_session(&mut client).await;

    // Open extension UI prompt B first (leaves a live modal open while idle).
    env.push_extension_ui(ExtensionUiCommand::ShowOnly {
        document: ui_doc("Prompt B"),
    });
    let _ = client
        .call(
            "command/run",
            json!({ "session_id": session_id, "name": "ui" }),
        )
        .await;
    let show_notif = next_notification(&mut client, "extension/ui/show").await;
    let ext_request_id = show_notif["params"]["request_id"]
        .as_str()
        .unwrap()
        .to_string();
    let _ = client
        .events_until(|p| {
            matches!(
                p.event,
                SessionEvent::UiPromptStateChanged {
                    active_count: 1,
                    depth: 1,
                    waiting_for_input: true,
                }
            )
        })
        .await;

    // Open interaction prompt A while extension UI prompt B is still pending.
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "write it", "follow_up"),
        )
        .await;
    let events = client
        .events_until(|p| {
            matches!(
                p.event,
                SessionEvent::UiPromptStateChanged {
                    active_count: 2,
                    depth: 2,
                    waiting_for_input: true,
                }
            )
        })
        .await;
    let interaction_id = events
        .into_iter()
        .find_map(|p| match p.event {
            SessionEvent::InteractionPending { interaction } => Some(interaction.id),
            _ => None,
        })
        .expect("interaction id");

    // Snapshot reconnect reports authoritative active count = 2.
    let read = client
        .call("session/read", json!({ "session_id": session_id }))
        .await;
    assert_eq!(read["snapshot"]["pending_ui_prompt_count"], 2);

    // Close prompt B -> count drops to 1, still waiting_for_input = true.
    client
        .call(
            "extension/ui/resolve",
            json!({
                "session_id": session_id,
                "request_id": ext_request_id,
                "action": "cancelled",
            }),
        )
        .await;
    let _ = client
        .events_until(|p| {
            matches!(
                p.event,
                SessionEvent::UiPromptStateChanged {
                    active_count: 1,
                    depth: 1,
                    waiting_for_input: true,
                }
            )
        })
        .await;

    // Close prompt A -> count drops to 0, waiting_for_input = false.
    let pending_a = client
        .call("session/read", json!({ "session_id": session_id }))
        .await["snapshot"]["pending_interactions"][0]
        .clone();
    client
        .call(
            "interaction/resolve",
            json!({
                "session_id": session_id,
                "interaction_id": interaction_id,
                "invocation_id": pending_a["invocation_id"],
                "operation_id": pending_a["operation_id"],
                "attempt": pending_a["attempt"],
                "argument_digest": pending_a["argument_digest"],
                "resolution": { "type": "denied", "reason": "done" },
            }),
        )
        .await;
    let _ = client
        .events_until(|p| {
            matches!(
                p.event,
                SessionEvent::UiPromptStateChanged {
                    active_count: 0,
                    depth: 0,
                    waiting_for_input: false,
                }
            )
        })
        .await;

    let read_after = client
        .call("session/read", json!({ "session_id": session_id }))
        .await;
    assert_eq!(
        read_after["snapshot"]
            .get("pending_ui_prompt_count")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        0
    );
}

#[tokio::test]
async fn rejected_suspension_prepare_leaves_sibling_pending_interactions_intact() {
    use loom_app_server::{ServerConfig, SessionBackend, SteerSink, serve};
    use loom_core::{
        AgentEndReason, AgentEvent, AgentInput, ExecutionRef, InteractionResolution,
        PendingInteraction, PermissionBroker, SuspensionRequest,
    };
    use loom_session::{EntryKind, FileSessionStore, SessionStore};
    use tokio::io::{BufReader, split};

    struct RejectPrepareBackend {
        session_id: String,
        store: Arc<dyn SessionStore>,
        settled_calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    struct NoopSteer;
    impl SteerSink for NoopSteer {
        fn steer(&self, _input: AgentInput) -> bool {
            false
        }
    }

    #[async_trait]
    impl SessionBackend for RejectPrepareBackend {
        fn session_id(&self) -> String {
            self.session_id.clone()
        }
        fn model(&self) -> Option<String> {
            Some("test".to_string())
        }
        fn store(&self) -> Arc<dyn SessionStore> {
            self.store.clone()
        }
        fn set_permission_broker(&mut self, _broker: Option<Arc<dyn PermissionBroker>>) {}
        fn steering_handle(&self) -> Box<dyn SteerSink> {
            Box::new(NoopSteer)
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
        async fn resume_suspension(
            &mut self,
            _interaction_id: &str,
            _resolution: InteractionResolution,
            _cancel: CancellationToken,
            on_prepared: Option<tokio::sync::oneshot::Sender<Result<(), LoomError>>>,
            _on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
        ) -> Result<AgentEndReason, LoomError> {
            let err = LoomError::new(loom_core::ErrorKind::Conflict, "stale extension generation");
            if let Some(tx) = on_prepared {
                let _ = tx.send(Err(err.clone()));
            }
            Err(err)
        }
        async fn notify_settled(
            &mut self,
            _reason: Option<AgentEndReason>,
            _error: Option<LoomError>,
        ) {
            self.settled_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let session = store.create().unwrap();
    let session_id = session.id.clone();

    let exec = ExecutionRef::new(&session_id, "runtime", "inv-1")
        .with_branch(Some("main".to_string()))
        .for_operation("op-1");
    store
        .append(
            &session_id,
            EntryKind::SuspensionRecord {
                execution: exec,
                request: SuspensionRequest::UserInput {
                    interaction_id: "ix-bad".to_string(),
                    tool_call_id: "call-1".to_string(),
                    operation_id: "op-1".to_string(),
                    attempt: 1,
                    prompt: "Proceed?".to_string(),
                    options: vec!["yes".to_string()],
                    remaining_timeout_ms: None,
                    argument_digest: None,
                    extension_id: None,
                    extension_generation: None,
                    checkpoint: None,
                },
            },
        )
        .unwrap();
    let settled_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let settled_for_factory = Arc::clone(&settled_calls);
    let store_for_factory = store.clone();
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (server_r, server_w) = split(server_io);
    let blob_store = Arc::new(common::MemoryBlobStore::default());
    let config = ServerConfig::new(blob_store).with_store(store.clone());
    let factory = Arc::new(move |req: loom_app_server::BackendRequest| {
        let sid = req
            .session_id
            .unwrap_or_else(|| store_for_factory.create().unwrap().id);
        Ok(Box::new(RejectPrepareBackend {
            session_id: sid,
            store: store_for_factory.clone(),
            settled_calls: Arc::clone(&settled_for_factory),
        }) as Box<dyn SessionBackend>)
    });
    let server_task = tokio::spawn(async move {
        let _ = serve(BufReader::new(server_r), server_w, config, factory).await;
    });

    let mut client = TestClient::new(client_io);
    client.initialize().await;
    // Load the existing session so `interaction/resolve` hits RejectPrepareBackend.
    let _ = client
        .call("session/load", json!({ "session_id": session_id }))
        .await;
    // Append the sibling ephemeral interaction while the runtime is live so it
    // represents an active concurrent prompt rather than a stale crash leftover.
    store
        .append(
            &session_id,
            EntryKind::PendingInteraction {
                interaction: PendingInteraction::user_input("ix-sibling", "keep me pending")
                    .with_session_id(&session_id),
            },
        )
        .unwrap();
    let pending_bad = client
        .call("session/read", json!({ "session_id": session_id }))
        .await["snapshot"]["pending_interactions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == "ix-bad")
        .cloned()
        .expect("ix-bad pending");
    let err = client
        .call_err(
            "interaction/resolve",
            json!({
                "session_id": session_id,
                "interaction_id": "ix-bad",
                "invocation_id": pending_bad["invocation_id"],
                "operation_id": pending_bad["operation_id"],
                "attempt": pending_bad["attempt"],
                "argument_digest": pending_bad["argument_digest"],
                "resolution": { "type": "answered", "answer": "yes" },
            }),
        )
        .await;
    assert!(
        err["message"]
            .as_str()
            .unwrap_or("")
            .contains("stale extension generation"),
        "got: {err}"
    );
    // Allow the rejected turn task to finish unwinding before checking store state.
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Sibling pending interaction must remain unresolved while the connection is live.
    let loaded = store.load(&session_id).unwrap();
    let remaining = loom_session::pending_ephemeral_interactions(&loaded).unwrap();
    assert!(
        remaining.iter().any(|i| i.id == "ix-sibling"),
        "sibling pending interaction must not be cancelled: {remaining:?}"
    );
    assert_eq!(settled_calls.load(std::sync::atomic::Ordering::SeqCst), 0);

    drop(client);
    let _ = server_task.await;
}

#[tokio::test]
async fn cold_loaded_suspension_abandoned_by_new_prompt_clears_ui_prompt_count() {
    use loom_app_server::runtime::RuntimeShared;
    use loom_app_server::server::Outbound;
    use loom_core::{ExecutionRef, SuspensionRequest};
    use loom_session::{EntryKind, FileSessionStore, SessionStore};
    use tokio::sync::mpsc;

    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let session = store.create().unwrap();
    let session_id = session.id.clone();
    let (outbound, mut rx) = mpsc::channel(16);
    let shared = Arc::new(RuntimeShared::new(
        session_id.clone(),
        store.clone(),
        outbound,
        16,
    ));

    // Seed a cold-loaded suspension as active in pending_ui_prompt_ids.
    let exec = ExecutionRef::new(&session_id, "runtime", "inv-cold")
        .with_branch(Some("main".to_string()))
        .for_operation("op-cold");
    store
        .append(
            &session_id,
            EntryKind::SuspensionRecord {
                execution: exec.clone(),
                request: SuspensionRequest::UserInput {
                    interaction_id: "ix-cold".to_string(),
                    tool_call_id: "call-cold".to_string(),
                    operation_id: "op-cold".to_string(),
                    attempt: 1,
                    prompt: "Continue?".to_string(),
                    options: vec!["yes".to_string()],
                    remaining_timeout_ms: None,
                    argument_digest: None,
                    extension_id: None,
                    extension_generation: None,
                    checkpoint: None,
                },
            },
        )
        .unwrap();
    assert!(
        shared
            .open_ui_prompt("interaction:ix-cold".to_string())
            .await
    );
    assert_eq!(shared.pending_ui_prompt_count(), 1);

    // Abandoning the suspension in the store and reconciling clears the count to 0.
    store
        .append(
            &session_id,
            EntryKind::SuspensionResolved {
                execution: exec,
                interaction_id: "ix-cold".to_string(),
                resolution: loom_core::InteractionResolution::denied(Some("abandoned".to_string())),
                grant_ref: None,
            },
        )
        .unwrap();
    shared.reconcile_interaction_ui_prompts().await;
    assert_eq!(shared.pending_ui_prompt_count(), 0);

    let mut saw_cleared = false;
    while let Ok(outbound) = rx.try_recv() {
        if let Outbound::Notification(notif) = outbound
            && let Some(params) = notif.params
            && let Ok(parsed) = serde_json::from_value::<loom_protocol::SessionEventParams>(params)
            && matches!(
                parsed.event,
                SessionEvent::UiPromptStateChanged {
                    active_count: 0,
                    depth: 0,
                    waiting_for_input: false,
                }
            )
        {
            saw_cleared = true;
        }
    }
    assert!(
        saw_cleared,
        "expected UiPromptStateChanged with active_count=0"
    );
}

#[tokio::test]
async fn extension_ui_show_close_and_close_session_leave_no_leaked_prompt_count() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let env = TestEnv::new(vec![RunBehavior::Gated {
        started: started.clone(),
        release: release.clone(),
    }]);
    let (mut client, _handle) = spawn_server(&env);
    client
        .call(
            "initialize",
            json!({
                "client_info": {"name": "test-client", "version": "0.1.0"},
                "protocol_version": 1,
                "capabilities": { "extension_ui": true }
            }),
        )
        .await;
    let session_id = create_session(&mut client).await;

    // Broker `close` cancels the request and drops the tracked ext_ui entry.
    env.push_extension_ui(ExtensionUiCommand::ShowCloseWait {
        document: ui_doc("Close me"),
        reason: Some("aborted".to_string()),
    });
    let close_err = client
        .call_err(
            "command/run",
            json!({ "session_id": session_id, "name": "ui" }),
        )
        .await;
    assert!(
        close_err["message"]
            .as_str()
            .unwrap_or("")
            .contains("aborted"),
        "expected cancelled close error, got: {close_err}"
    );
    let _ = client
        .events_until(|p| {
            matches!(
                p.event,
                SessionEvent::UiPromptStateChanged {
                    active_count: 1,
                    depth: 1,
                    waiting_for_input: true,
                }
            )
        })
        .await;
    let _ = client
        .events_until(|p| {
            matches!(
                p.event,
                SessionEvent::UiPromptStateChanged {
                    active_count: 0,
                    depth: 0,
                    waiting_for_input: false,
                }
            )
        })
        .await;
    let read_after_close = client
        .call("session/read", json!({ "session_id": session_id }))
        .await;
    assert_eq!(
        read_after_close["snapshot"]
            .get("pending_ui_prompt_count")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        0
    );

    // Open an extension UI prompt, start an active turn, then cancel it so
    // `session/cancel` invokes `ExtensionUiShared::close_session`.
    env.push_extension_ui(ExtensionUiCommand::ShowOnly {
        document: ui_doc("Cancel me"),
    });
    let _ = client
        .call(
            "command/run",
            json!({ "session_id": session_id, "name": "ui" }),
        )
        .await;
    let _ = next_notification(&mut client, "extension/ui/show").await;
    let _ = client
        .events_until(|p| {
            matches!(
                p.event,
                SessionEvent::UiPromptStateChanged {
                    active_count: 1,
                    depth: 1,
                    waiting_for_input: true,
                }
            )
        })
        .await;
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "hold turn", "follow_up"),
        )
        .await;
    started.notified().await;
    let cancel_res = client
        .call("session/cancel", json!({ "session_id": session_id }))
        .await;
    assert_eq!(cancel_res["status"], "cancelling");
    release.notify_waiters();
    let _ = client
        .events_until(|p| {
            matches!(
                p.event,
                SessionEvent::UiPromptStateChanged {
                    active_count: 0,
                    depth: 0,
                    waiting_for_input: false,
                }
            )
        })
        .await;
    let _ = client
        .events_until(|p| matches!(p.event, SessionEvent::AgentEnd { .. }))
        .await;
    let read_after_cancel = client
        .call("session/read", json!({ "session_id": session_id }))
        .await;
    assert_eq!(
        read_after_cancel["snapshot"]
            .get("pending_ui_prompt_count")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        0
    );
}

#[tokio::test]
async fn queued_steer_during_failing_suspension_prepare_is_preserved_as_follow_up() {
    use loom_app_server::{ServerConfig, SessionBackend, SteerSink, serve};
    use loom_core::{
        AgentEndReason, AgentEvent, AgentInput, ExecutionRef, InteractionResolution,
        PermissionBroker, SuspensionRequest,
    };
    use loom_session::{EntryKind, FileSessionStore, SessionStore};
    use std::sync::Mutex;
    use tokio::io::{BufReader, split};

    struct RecordingSteer {
        items: Arc<Mutex<Vec<AgentInput>>>,
        closed: Arc<std::sync::atomic::AtomicBool>,
    }

    impl SteerSink for RecordingSteer {
        fn steer(&self, input: AgentInput) -> bool {
            if self.closed.load(std::sync::atomic::Ordering::SeqCst) {
                return false;
            }
            self.items.lock().unwrap().push(input);
            true
        }

        fn close(&self) {
            self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
        }

        fn drain_undelivered(&self) -> Vec<AgentInput> {
            std::mem::take(&mut *self.items.lock().unwrap())
        }
    }

    struct DelayedRejectPrepareBackend {
        session_id: String,
        store: Arc<dyn SessionStore>,
        resume_entered: Arc<Notify>,
        resume_release: Arc<Notify>,
        follow_up_inputs: Arc<Mutex<Vec<String>>>,
        steer_items: Arc<Mutex<Vec<AgentInput>>>,
        steer_closed: Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait]
    impl SessionBackend for DelayedRejectPrepareBackend {
        fn session_id(&self) -> String {
            self.session_id.clone()
        }
        fn model(&self) -> Option<String> {
            Some("test".to_string())
        }
        fn store(&self) -> Arc<dyn SessionStore> {
            self.store.clone()
        }
        fn set_permission_broker(&mut self, _broker: Option<Arc<dyn PermissionBroker>>) {}
        fn steering_handle(&self) -> Box<dyn SteerSink> {
            Box::new(RecordingSteer {
                items: Arc::clone(&self.steer_items),
                closed: Arc::clone(&self.steer_closed),
            })
        }
        fn prepare_turn_steering(&mut self) -> Box<dyn SteerSink> {
            self.steer_closed
                .store(false, std::sync::atomic::Ordering::SeqCst);
            self.steering_handle()
        }
        async fn run_turn(
            &mut self,
            input: AgentInput,
            _cancel: CancellationToken,
            on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
        ) -> Result<AgentEndReason, LoomError> {
            let text = input
                .to_user_message()
                .content
                .iter()
                .filter_map(|block| match block {
                    loom_core::ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("");
            self.follow_up_inputs.lock().unwrap().push(text);
            on_event(&AgentEvent::AgentEnd {
                reason: AgentEndReason::Completed,
            });
            Ok(AgentEndReason::Completed)
        }
        async fn compact(&mut self, _cancel: CancellationToken) -> Result<bool, LoomError> {
            Ok(false)
        }
        async fn resume_suspension(
            &mut self,
            _interaction_id: &str,
            _resolution: InteractionResolution,
            _cancel: CancellationToken,
            on_prepared: Option<tokio::sync::oneshot::Sender<Result<(), LoomError>>>,
            _on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
        ) -> Result<AgentEndReason, LoomError> {
            self.resume_entered.notify_one();
            self.resume_release.notified().await;
            let err = LoomError::new(loom_core::ErrorKind::Conflict, "prepare failed");
            if let Some(tx) = on_prepared {
                let _ = tx.send(Err(err.clone()));
            }
            Err(err)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let session = store.create().unwrap();
    let session_id = session.id.clone();

    let exec = ExecutionRef::new(&session_id, "runtime", "inv-steer")
        .with_branch(Some("main".to_string()))
        .for_operation("op-steer");
    store
        .append(
            &session_id,
            EntryKind::SuspensionRecord {
                execution: exec,
                request: SuspensionRequest::UserInput {
                    interaction_id: "ix-fail-steer".to_string(),
                    tool_call_id: "call-1".to_string(),
                    operation_id: "op-steer".to_string(),
                    attempt: 1,
                    prompt: "Proceed?".to_string(),
                    options: vec!["yes".to_string()],
                    remaining_timeout_ms: None,
                    argument_digest: None,
                    extension_id: None,
                    extension_generation: None,
                    checkpoint: None,
                },
            },
        )
        .unwrap();

    let resume_entered = Arc::new(Notify::new());
    let resume_release = Arc::new(Notify::new());
    let follow_up_inputs = Arc::new(Mutex::new(Vec::new()));
    let steer_items = Arc::new(Mutex::new(Vec::new()));
    let steer_closed = Arc::new(std::sync::atomic::AtomicBool::new(false));

    let entered_for_factory = Arc::clone(&resume_entered);
    let release_for_factory = Arc::clone(&resume_release);
    let inputs_for_factory = Arc::clone(&follow_up_inputs);
    let steers_for_factory = Arc::clone(&steer_items);
    let closed_for_factory = Arc::clone(&steer_closed);
    let store_for_factory = store.clone();

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (server_r, server_w) = split(server_io);
    let blob_store = Arc::new(common::MemoryBlobStore::default());
    let config = ServerConfig::new(blob_store).with_store(store.clone());
    let factory = Arc::new(move |req: loom_app_server::BackendRequest| {
        let sid = req
            .session_id
            .unwrap_or_else(|| store_for_factory.create().unwrap().id);
        Ok(Box::new(DelayedRejectPrepareBackend {
            session_id: sid,
            store: store_for_factory.clone(),
            resume_entered: Arc::clone(&entered_for_factory),
            resume_release: Arc::clone(&release_for_factory),
            follow_up_inputs: Arc::clone(&inputs_for_factory),
            steer_items: Arc::clone(&steers_for_factory),
            steer_closed: Arc::clone(&closed_for_factory),
        }) as Box<dyn SessionBackend>)
    });
    let server_task = tokio::spawn(async move {
        let _ = serve(BufReader::new(server_r), server_w, config, factory).await;
    });

    let mut client = TestClient::new(client_io);
    client.initialize().await;
    let _ = client
        .call("session/load", json!({ "session_id": session_id }))
        .await;

    // Issue interaction/resolve without blocking the reader so we can send a
    // concurrent steer while `resume_suspension` is active.
    let pending_fail = client
        .call("session/read", json!({ "session_id": session_id }))
        .await["snapshot"]["pending_interactions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == "ix-fail-steer")
        .cloned()
        .expect("ix-fail-steer pending");
    let resolve_id = client
        .request_id(
            "interaction/resolve",
            json!({
                "session_id": session_id,
                "interaction_id": "ix-fail-steer",
                "invocation_id": pending_fail["invocation_id"],
                "operation_id": pending_fail["operation_id"],
                "attempt": pending_fail["attempt"],
                "argument_digest": pending_fail["argument_digest"],
                "resolution": { "type": "answered", "answer": "yes" },
            }),
        )
        .await;
    resume_entered.notified().await;

    let steer_res = client
        .call(
            "session/prompt",
            prompt_params(&session_id, "keep my steer", "steer"),
        )
        .await;
    assert_eq!(steer_res["queued"], true);
    assert_eq!(
        steer_items.lock().unwrap().len(),
        1,
        "steer must be accepted into the active resume turn sink before prepare fails"
    );

    resume_release.notify_one();

    // Wait for both the failing resolve response and the promoted follow-up turn.
    let resolve_err = client
        .wait_response(resolve_id)
        .await
        .expect_err("expected prepare failed error");
    assert!(
        resolve_err["message"]
            .as_str()
            .unwrap_or("")
            .contains("prepare failed"),
        "expected prepare failed error, got: {resolve_err}"
    );
    let _ = client
        .events_until(|p| matches!(p.event, SessionEvent::AgentEnd { .. }))
        .await;

    assert_eq!(
        *follow_up_inputs.lock().unwrap(),
        vec!["keep my steer".to_string()],
        "queued steer accepted before prepare failure must be promoted to a follow-up turn"
    );

    drop(client);
    let _ = server_task.await;
}
