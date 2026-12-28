mod common;

use std::sync::Arc;
use std::time::Duration;

use common::extension_ui::{ExtensionUiCommand, ExtensionUiOutcome};
use common::{RunBehavior, TestClient, TestEnv, create_session, spawn_server_with};
use loom_app_server::ownership::SessionOwnershipRegistry;
use loom_app_server::runtime::RuntimeShared;
use loom_app_server::server::Outbound;
use loom_core::{AgentEndReason, CancellationToken, ErrorKind, LoomError};
use loom_protocol::jsonrpc::Notification;
use loom_protocol::{SessionEvent, ToolUpdate, UiDocument, UiNode};
use loom_session::{
    EntryId, EntryKind, FileSessionStore, Session, SessionEntry, SessionStore, SessionSummary,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;

fn prompt_document(title: &str) -> UiDocument {
    UiDocument {
        title: Some(title.to_string()),
        body: vec![UiNode::Text {
            text: "Confirm action".into(),
            link: None,
        }],
    }
}

async fn init_with_caps(client: &mut TestClient, capabilities: Option<Value>) {
    let mut params = json!({
        "client_info": {"name": "test-client", "version": "0.1.0"},
        "protocol_version": 1
    });
    if let Some(capabilities) = capabilities {
        params["capabilities"] = capabilities;
    }
    let result = client.call("initialize", params).await;
    assert_eq!(result["protocol_version"], 1);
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
            if message.get("id").is_some() && message.get("method").is_none() {
                client.responses.push(message);
            } else {
                client.inbox.push(message);
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {method}"))
}

#[tokio::test]
async fn stalled_subscriber_does_not_block_tool_updates_healthy_subscribers_or_cancel() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let session_id = store.create().expect("create session").id;

    let ownership =
        Arc::new(SessionOwnershipRegistry::new().with_send_timeout(Duration::from_millis(80)));
    let (stalled_tx, _stalled_rx) = mpsc::channel::<Outbound>(1);
    stalled_tx
        .try_send(Outbound::Notification(Notification::new("filler")))
        .expect("fill stalled queue");
    let stalled_sub_id =
        ownership.add_subscriber(&session_id, stalled_tx, CancellationToken::new());

    let (healthy_tx, mut healthy_rx) = mpsc::channel::<Outbound>(16);
    ownership.add_subscriber(&session_id, healthy_tx, CancellationToken::new());

    let shared = Arc::new(
        RuntimeShared::with_ownership_and_journal(
            session_id.clone(),
            store,
            ownership.clone(),
            16,
            None,
            None,
            None,
        )
        .expect("runtime shared"),
    );

    // Transient ToolUpdate bursts must never block on the full subscriber and
    // must still reach the healthy subscriber immediately.
    tokio::time::timeout(Duration::from_millis(200), async {
        for i in 0..5 {
            shared
                .emit(SessionEvent::ToolUpdate {
                    tool_call_id: "call-1".into(),
                    tool_name: "shell".into(),
                    update: ToolUpdate::StdoutDelta {
                        delta: format!("chunk-{i}"),
                    },
                })
                .await;
        }
    })
    .await
    .expect("transient ToolUpdate burst must not block on stalled subscriber");

    let mut received = 0usize;
    while healthy_rx.try_recv().is_ok() {
        received += 1;
    }
    assert_eq!(
        received, 5,
        "healthy subscriber must receive all transient updates"
    );
    assert!(
        ownership.has_subscriber(&session_id, stalled_sub_id),
        "dropping a transient update must keep the subscriber registered"
    );

    // A durable event delivers immediately to the healthy subscriber, times out
    // quickly on the stalled subscriber, prunes it, and never wedges `state`
    // so cancel/lock acquisition proceeds promptly.
    let cancel_token = CancellationToken::new();
    let emit_shared = Arc::clone(&shared);
    let emit_task = tokio::spawn(async move {
        emit_shared
            .emit(SessionEvent::AgentEnd {
                reason: AgentEndReason::Completed,
            })
            .await;
    });
    tokio::time::timeout(Duration::from_millis(500), async {
        emit_task.await.expect("emit task join");
        let _state = shared.state.lock().await;
        cancel_token.cancel();
    })
    .await
    .expect("stalled subscriber must not deadlock runtime state lock");

    assert!(cancel_token.is_cancelled());
    let durable = healthy_rx
        .try_recv()
        .expect("healthy subscriber must receive durable event");
    let Outbound::Notification(notif) = durable else {
        panic!("expected notification");
    };
    assert_eq!(notif.params.unwrap()["event"]["type"], "agent_end");
    assert!(
        !ownership.has_subscriber(&session_id, stalled_sub_id),
        "stalled subscriber must be pruned after durable send timeout"
    );
}

#[tokio::test]
async fn stalled_subscriber_does_not_block_session_cancel_rpc() {
    let env = TestEnv::new(vec![RunBehavior::WaitCancel]);
    let ownership =
        Arc::new(SessionOwnershipRegistry::new().with_send_timeout(Duration::from_millis(80)));
    let mut config = env.server_config().with_ownership(ownership.clone());
    config.outbound_capacity = 16;
    let (mut client, _handle) = spawn_server_with(&env, config, 64 * 1024);
    init_with_caps(&mut client, None).await;
    let session_id = create_session(&mut client).await;

    // Attach a stalled subscriber whose outbound channel is already full.
    let (stalled_tx, _stalled_rx) = mpsc::channel::<Outbound>(1);
    stalled_tx
        .try_send(Outbound::Notification(Notification::new("filler")))
        .expect("fill stalled queue");
    let stalled_id = ownership.add_subscriber(&session_id, stalled_tx, CancellationToken::new());

    // Emit transient updates directly via ownership registry while the stalled
    // subscriber is attached, then verify session/cancel completes promptly.
    tokio::time::timeout(Duration::from_millis(200), async {
        for i in 0..5 {
            ownership.broadcast_transient(
                &session_id,
                Notification::new(loom_protocol::methods::SESSION_EVENT).with_params(json!({
                    "session_id": session_id,
                    "log_epoch": 1,
                    "seq": 0,
                    "event_id": format!("tu-{i}"),
                    "timestamp": 0,
                    "event": {
                        "type": "tool_update",
                        "tool_call_id": "call-1",
                        "tool_name": "exec",
                        "update": { "kind": "stdout_delta", "delta": "output" }
                    }
                })),
            );
        }
    })
    .await
    .expect("tool update must not block on stalled subscriber");

    let cancel = tokio::time::timeout(
        Duration::from_secs(2),
        client.call("session/cancel", json!({"session_id": session_id})),
    )
    .await
    .expect("session/cancel must not deadlock behind stalled subscriber");
    assert_eq!(cancel["status"], "no_active_turn");
    assert!(ownership.has_subscriber(&session_id, stalled_id));
}

struct FailingEntryStore {
    inner: FileSessionStore,
    failing_id: String,
}

impl SessionStore for FailingEntryStore {
    fn create(&self) -> Result<Session, LoomError> {
        self.inner.create()
    }

    fn load(&self, id: &str) -> Result<Session, LoomError> {
        if id == self.failing_id {
            return Err(LoomError::session("corrupt session entry"));
        }
        self.inner.load(id)
    }

    fn append(&self, id: &str, kind: EntryKind) -> Result<SessionEntry, LoomError> {
        self.inner.append(id, kind)
    }

    fn append_from(
        &self,
        id: &str,
        parent_id: &EntryId,
        kind: EntryKind,
    ) -> Result<SessionEntry, LoomError> {
        self.inner.append_from(id, parent_id, kind)
    }

    fn set_leaf(&self, id: &str, leaf: &EntryId) -> Result<(), LoomError> {
        self.inner.set_leaf(id, leaf)
    }

    fn fork(&self, id: &str, entry_id: &EntryId) -> Result<Session, LoomError> {
        self.inner.fork(id, entry_id)
    }

    fn list(&self) -> Result<Vec<SessionSummary>, LoomError> {
        let mut summaries = self.inner.list()?;
        summaries.push(SessionSummary {
            id: self.failing_id.clone(),
            leaf: None,
            entry_count: 1,
            message_count: 0,
            updated_at: Some(999),
        });
        Ok(summaries)
    }

    fn delete(&self, id: &str) -> Result<(), LoomError> {
        self.inner.delete(id)
    }
}

#[tokio::test]
async fn session_list_skips_corrupt_entries_and_returns_valid_sessions() {
    let dir = tempfile::tempdir().expect("tempdir");
    let file_store = FileSessionStore::new(dir.path());
    let valid_a = file_store.create().expect("valid a");
    let valid_b = file_store.create().expect("valid b");
    // Write a corrupt JSONL file directly on disk as well.
    std::fs::write(
        dir.path().join("corrupt-on-disk.jsonl"),
        "{not valid json\n",
    )
    .expect("write corrupt file");

    let store: Arc<dyn SessionStore> = Arc::new(FailingEntryStore {
        inner: file_store,
        failing_id: "corrupt-after-list".to_string(),
    });
    let env = TestEnv::new(vec![]);
    let config = env.server_config().with_store(store);
    let (mut client, _handle) = spawn_server_with(&env, config, 64 * 1024);
    init_with_caps(&mut client, None).await;

    let result = client.call("session/list", json!({})).await;
    let ids: Vec<&str> = result["sessions"]
        .as_array()
        .expect("sessions array")
        .iter()
        .map(|entry| entry["session_id"].as_str().expect("session id"))
        .collect();
    assert!(
        ids.contains(&valid_a.id.as_str()),
        "missing valid_a: {ids:?}"
    );
    assert!(
        ids.contains(&valid_b.id.as_str()),
        "missing valid_b: {ids:?}"
    );
    assert!(
        !ids.contains(&"corrupt-after-list"),
        "failing entry must be skipped: {ids:?}"
    );
    assert!(
        !ids.contains(&"corrupt-on-disk"),
        "corrupt disk file must be skipped: {ids:?}"
    );
}

#[tokio::test]
async fn snapshot_includes_active_extension_ui_prompt_on_reconnect() {
    let env = TestEnv::new(vec![]);
    env.push_extension_ui(ExtensionUiCommand::Submit {
        document: prompt_document("Reconnect Confirm"),
        update: None,
    });
    let ownership = Arc::new(SessionOwnershipRegistry::new());
    let config = env.server_config().with_ownership(ownership.clone());
    let (mut first, _h1) = spawn_server_with(&env, config.clone(), 64 * 1024);
    init_with_caps(&mut first, Some(json!({"extension_ui": true}))).await;
    let session_id = create_session(&mut first).await;

    let command_id = first
        .request_id(
            "command/run",
            json!({"session_id": session_id, "name": "ui"}),
        )
        .await;
    let show = next_notification(&mut first, "extension/ui/show").await;
    let request_id = show["params"]["request_id"]
        .as_str()
        .expect("request id")
        .to_string();

    // A second UI-capable client subscribes while the prompt is still pending.
    let (mut second, _h2) = spawn_server_with(&env, config, 64 * 1024);
    init_with_caps(&mut second, Some(json!({"extension_ui": true}))).await;
    let sub = second
        .call("session/subscribe", json!({"session_id": session_id}))
        .await;
    let pending = sub["snapshot"]["pending_extension_ui"]
        .as_array()
        .expect("pending_extension_ui array");
    assert_eq!(
        pending.len(),
        1,
        "expected active prompt in snapshot: {sub}"
    );
    assert_eq!(pending[0]["request_id"], request_id);
    assert_eq!(pending[0]["session_id"], session_id);
    assert_eq!(pending[0]["document"]["title"], "Reconnect Confirm");
    assert!(
        sub["snapshot"]["pending_ui_prompt_count"]
            .as_u64()
            .unwrap_or(0)
            >= 1
    );

    // Resolving from the reconnected client completes the blocked command.
    let resolved = second
        .call(
            "extension/ui/resolve",
            json!({
                "session_id": session_id,
                "request_id": request_id,
                "action": "submitted",
                "values": {"ok": true}
            }),
        )
        .await;
    assert_eq!(resolved["resolved"], true);
    let reply = first
        .wait_response(command_id)
        .await
        .expect("command completes after reconnect resolve");
    assert_eq!(reply["output"], "ui command complete");
}

#[tokio::test]
async fn attaching_ui_client_to_non_ui_session_enables_extension_ui_delivery() {
    let env = TestEnv::new(vec![]);
    env.push_extension_ui(ExtensionUiCommand::Submit {
        document: prompt_document("Attached UI"),
        update: None,
    });
    env.push_extension_ui(ExtensionUiCommand::Submit {
        document: prompt_document("After UI Detach"),
        update: None,
    });
    let ownership = Arc::new(SessionOwnershipRegistry::new());
    let config = env.server_config().with_ownership(ownership.clone());

    // First client has NO UI capabilities and creates the session.
    let (mut non_ui, _h1) = spawn_server_with(&env, config.clone(), 64 * 1024);
    init_with_caps(&mut non_ui, Some(json!({}))).await;
    let session_id = create_session(&mut non_ui).await;

    // Second client supports extension UI and attaches to the existing session.
    let (mut ui_client, _h2) = spawn_server_with(&env, config, 64 * 1024);
    init_with_caps(&mut ui_client, Some(json!({"extension_ui": true}))).await;
    ui_client
        .call("session/subscribe", json!({"session_id": session_id}))
        .await;

    let command_id = non_ui
        .request_id(
            "command/run",
            json!({"session_id": session_id, "name": "ui"}),
        )
        .await;
    let show = next_notification(&mut ui_client, "extension/ui/show").await;
    let request_id = show["params"]["request_id"]
        .as_str()
        .expect("request id")
        .to_string();
    assert_eq!(show["params"]["document"]["title"], "Attached UI");

    let resolved = ui_client
        .call(
            "extension/ui/resolve",
            json!({
                "session_id": session_id,
                "request_id": request_id,
                "action": "submitted"
            }),
        )
        .await;
    assert_eq!(resolved["resolved"], true);
    let reply = non_ui
        .wait_response(command_id)
        .await
        .expect("command completes via attached UI client");
    assert_eq!(reply["output"], "ui command complete");

    // After the UI client detaches, only the non-UI client remains so UI
    // prompts must fail unsupported again.
    let unsub = ui_client
        .call("session/unsubscribe", json!({"session_id": session_id}))
        .await;
    assert_eq!(unsub["unsubscribed"], true);
    let err = non_ui
        .call_err(
            "command/run",
            json!({"session_id": session_id, "name": "ui"}),
        )
        .await;
    assert_eq!(err["data"]["details"]["reason"], "extension_ui_unsupported");
    let outcomes = env.extension_ui_outcomes();
    assert!(matches!(
        outcomes.last(),
        Some(ExtensionUiOutcome::Error {
            kind: ErrorKind::InvalidRequest,
            ..
        })
    ));
}
