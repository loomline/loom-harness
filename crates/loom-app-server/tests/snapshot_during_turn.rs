mod common;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use common::{MemoryBlobStore, TestClient, create_session, prompt_params};
use loom_app_server::{
    BackendFactory, BackendRequest, ServerConfig, SessionBackend, SteerSink, serve,
};
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, LoomError, Message,
    PermissionBroker, Role,
};
use loom_protocol::SessionEvent;
use loom_session::{EntryKind, FileSessionStore, SessionStore};
use serde_json::json;
use tempfile::TempDir;
use tokio::sync::Notify;

struct NullSteer;

impl SteerSink for NullSteer {
    fn steer(&self, _input: AgentInput) -> bool {
        true
    }
}

struct SlowEmitBackend {
    session_id: String,
    store: Arc<dyn SessionStore>,
    appended: Arc<Notify>,
}

#[async_trait]
impl SessionBackend for SlowEmitBackend {
    fn session_id(&self) -> String {
        self.session_id.clone()
    }

    fn model(&self) -> Option<String> {
        Some("slow-model".to_string())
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
        input: AgentInput,
        _cancel: CancellationToken,
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        self.store.append(
            &self.session_id,
            EntryKind::Message {
                message: input.to_user_message(),
            },
        )?;
        let mut emit = |event: AgentEvent| on_event(&event);
        emit(AgentEvent::AgentStart);
        emit(AgentEvent::TurnStart { turn: 0 });
        emit(AgentEvent::MessageStart {
            message: Message::new(Role::Assistant, vec![]),
        });
        let message = Message::assistant_text("late");
        self.store.append(
            &self.session_id,
            EntryKind::Message {
                message: message.clone(),
            },
        )?;
        emit(AgentEvent::MessageEnd { message });
        self.appended.notify_one();
        // Keep the turn task inside this poll while another worker serves
        // session/load, reproducing the store-ahead-of-event window.
        std::thread::sleep(Duration::from_millis(150));
        emit(AgentEvent::TurnEnd { turn: 0 });
        emit(AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed,
        });
        Ok(AgentEndReason::Completed)
    }

    async fn compact(&mut self) -> Result<bool, LoomError> {
        Ok(false)
    }
}

struct GatedPersistBackend {
    session_id: String,
    store: Arc<dyn SessionStore>,
    started: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait]
impl SessionBackend for GatedPersistBackend {
    fn session_id(&self) -> String {
        self.session_id.clone()
    }

    fn model(&self) -> Option<String> {
        Some("gated-model".to_string())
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
        input: AgentInput,
        _cancel: CancellationToken,
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        self.started.notify_one();
        self.release.notified().await;
        self.store.append(
            &self.session_id,
            EntryKind::Message {
                message: input.to_user_message(),
            },
        )?;
        let mut emit = |event: AgentEvent| on_event(&event);
        emit(AgentEvent::AgentStart);
        emit(AgentEvent::TurnStart { turn: 0 });
        emit(AgentEvent::MessageStart {
            message: Message::new(Role::Assistant, vec![]),
        });
        let message = Message::assistant_text("done");
        self.store.append(
            &self.session_id,
            EntryKind::Message {
                message: message.clone(),
            },
        )?;
        emit(AgentEvent::MessageEnd { message });
        emit(AgentEvent::TurnEnd { turn: 0 });
        emit(AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed,
        });
        Ok(AgentEndReason::Completed)
    }

    async fn compact(&mut self) -> Result<bool, LoomError> {
        Ok(false)
    }
}

fn snapshot_has_text(snapshot: &serde_json::Value, role: &str, text: &str) -> bool {
    snapshot["messages"].as_array().is_some_and(|messages| {
        messages.iter().any(|entry| {
            entry["message"]["role"] == role
                && entry["message"]["content"]
                    .as_array()
                    .is_some_and(|blocks| blocks.iter().any(|block| block["text"] == text))
        })
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn snapshot_includes_synthesized_user_message_before_backend_persists_it() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("sessions");
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let shared_started = started.clone();
    let shared_release = release.clone();
    let factory: BackendFactory = Arc::new(move |request: BackendRequest| {
        let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(root.clone()));
        let session_id = match &request.session_id {
            Some(id) => {
                store.load(id)?;
                id.clone()
            }
            None => store.create()?.id,
        };
        Ok(Box::new(GatedPersistBackend {
            session_id,
            store,
            started: shared_started.clone(),
            release: shared_release.clone(),
        }))
    });
    let config = ServerConfig::new(Arc::new(MemoryBlobStore::default()));
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let (server_read, server_write) = tokio::io::split(server_io);
    let _handle =
        tokio::spawn(async move { serve(server_read, server_write, config, factory).await });
    let mut client = TestClient::new(client_io);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "pending prompt", "follow_up"),
        )
        .await;
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("backend turn started");

    // The synthetic user message_end already advanced seq, but the backend has
    // not persisted the input yet. Snapshots must still include it.
    let load = tokio::time::timeout(
        Duration::from_secs(2),
        client.call("session/load", json!({"session_id": session_id})),
    )
    .await
    .expect("load response");
    assert!(
        snapshot_has_text(&load["snapshot"], "user", "pending prompt"),
        "snapshot missing synthesized user message: {load}"
    );
    let pending_entry = load["snapshot"]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["message"]["role"] == "user")
        .expect("pending user message");
    assert!(
        pending_entry.get("entry_id").is_none(),
        "synthetic pending message must not have an entry_id: {pending_entry}"
    );
    let subscribe = tokio::time::timeout(
        Duration::from_secs(2),
        client.call("session/subscribe", json!({"session_id": session_id})),
    )
    .await
    .expect("subscribe response");
    assert!(
        snapshot_has_text(&subscribe["snapshot"], "user", "pending prompt"),
        "subscribe snapshot missing synthesized user message: {subscribe}"
    );

    release.notify_one();
    tokio::time::timeout(Duration::from_secs(2), client.until_agent_end())
        .await
        .expect("turn events");
    let final_load = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    let messages = final_load["snapshot"]["messages"]
        .as_array()
        .expect("snapshot messages");
    let user_prompts = messages
        .iter()
        .filter(|entry| {
            entry["message"]["role"] == "user"
                && entry["message"]["content"]
                    .as_array()
                    .is_some_and(|blocks| {
                        blocks.iter().any(|block| block["text"] == "pending prompt")
                    })
        })
        .count();
    assert_eq!(user_prompts, 1, "persisted prompt must replace pending one");
    assert!(snapshot_has_text(
        &final_load["snapshot"],
        "assistant",
        "done"
    ));
    for entry in final_load["snapshot"]["messages"].as_array().unwrap() {
        assert!(
            entry["entry_id"].as_str().is_some(),
            "persisted snapshot message must carry an entry_id: {entry}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn snapshot_during_turn_does_not_duplicate_pending_message_end() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("sessions");
    let appended = Arc::new(Notify::new());
    let shared_appended = appended.clone();
    let factory: BackendFactory = Arc::new(move |request: BackendRequest| {
        let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(root.clone()));
        let session_id = match &request.session_id {
            Some(id) => {
                store.load(id)?;
                id.clone()
            }
            None => store.create()?.id,
        };
        Ok(Box::new(SlowEmitBackend {
            session_id,
            store,
            appended: shared_appended.clone(),
        }))
    });
    let config = ServerConfig::new(Arc::new(MemoryBlobStore::default()));
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let (server_read, server_write) = tokio::io::split(server_io);
    let _handle =
        tokio::spawn(async move { serve(server_read, server_write, config, factory).await });
    let mut client = TestClient::new(client_io);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "hello", "follow_up"),
        )
        .await;
    tokio::time::timeout(Duration::from_secs(2), appended.notified())
        .await
        .expect("backend appended message");

    let load = tokio::time::timeout(
        Duration::from_secs(2),
        client.call("session/load", json!({"session_id": session_id})),
    )
    .await
    .expect("load response");
    let snapshot_seq = load["snapshot"]["seq"].as_u64().unwrap();
    let snapshot_has_late = load["snapshot"]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .any(|entry| {
            entry["message"]["role"] == "assistant"
                && entry["message"]["content"]
                    .as_array()
                    .is_some_and(|blocks| blocks.iter().any(|block| block["text"] == "late"))
        });
    assert!(
        snapshot_has_late,
        "snapshot must include the persisted message"
    );

    let events = tokio::time::timeout(Duration::from_secs(2), client.until_agent_end())
        .await
        .expect("turn events");
    let message_end_seq = events
        .iter()
        .find_map(|params| match &params.event {
            SessionEvent::MessageEnd { message, .. }
                if message.role == Role::Assistant
                    && message
                        .content
                        .iter()
                        .any(|block| matches!(block, loom_core::ContentBlock::Text { text } if text == "late")) =>
            {
                Some(params.seq)
            }
            _ => None,
        })
        .expect("assistant message_end event");
    assert!(
        message_end_seq <= snapshot_seq,
        "message_end seq {message_end_seq} arrived after snapshot seq {snapshot_seq} \
         for a message already in the snapshot"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn snapshot_keeps_duplicate_pending_prompt_distinct_from_persisted_copy() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("sessions");
    let store_root = root.clone();
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let shared_started = started.clone();
    let shared_release = release.clone();
    let factory: BackendFactory = Arc::new(move |request: BackendRequest| {
        let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(root.clone()));
        let session_id = match &request.session_id {
            Some(id) => {
                store.load(id)?;
                id.clone()
            }
            None => store.create()?.id,
        };
        Ok(Box::new(GatedPersistBackend {
            session_id,
            store,
            started: shared_started.clone(),
            release: shared_release.clone(),
        }))
    });
    let config = ServerConfig::new(Arc::new(MemoryBlobStore::default()));
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let (server_read, server_write) = tokio::io::split(server_io);
    let _handle =
        tokio::spawn(async move { serve(server_read, server_write, config, factory).await });
    let mut client = TestClient::new(client_io);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    let store = FileSessionStore::new(store_root);
    store
        .append(
            &session_id,
            EntryKind::Message {
                message: Message::user("duplicate prompt"),
            },
        )
        .unwrap();

    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "duplicate prompt", "follow_up"),
        )
        .await;
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("backend turn started");

    let count_prompts = |snapshot: &serde_json::Value| {
        snapshot["messages"]
            .as_array()
            .map(|messages| {
                messages
                    .iter()
                    .filter(|entry| {
                        entry["message"]["role"] == "user"
                            && entry["message"]["content"]
                                .as_array()
                                .is_some_and(|blocks| {
                                    blocks
                                        .iter()
                                        .any(|block| block["text"] == "duplicate prompt")
                                })
                    })
                    .count()
            })
            .unwrap_or(0)
    };
    let load = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    assert_eq!(
        count_prompts(&load["snapshot"]),
        2,
        "snapshot must keep the pending duplicate alongside the persisted copy: {load}"
    );

    release.notify_one();
    tokio::time::timeout(Duration::from_secs(2), client.until_agent_end())
        .await
        .expect("turn events");
    let final_load = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    assert_eq!(
        count_prompts(&final_load["snapshot"]),
        2,
        "persisted duplicate must replace the pending copy exactly once: {final_load}"
    );
}

#[tokio::test]
async fn snapshot_before_wake_drain_does_not_duplicate_extension_content_updates() {
    type WakerSlot = Arc<std::sync::Mutex<Option<Arc<dyn Fn() + Send + Sync>>>>;

    struct ContentQueueBackend {
        session_id: String,
        store: Arc<dyn SessionStore>,
        pending: Arc<std::sync::Mutex<Vec<(String, Message)>>>,
        waker: WakerSlot,
    }

    #[async_trait]
    impl SessionBackend for ContentQueueBackend {
        fn session_id(&self) -> String {
            self.session_id.clone()
        }
        fn model(&self) -> Option<String> {
            Some("test-model".to_string())
        }
        fn store(&self) -> Arc<dyn SessionStore> {
            self.store.clone()
        }
        fn set_permission_broker(&mut self, _broker: Option<Arc<dyn PermissionBroker>>) {}
        fn steering_handle(&self) -> Box<dyn SteerSink> {
            Box::new(NullSteer)
        }
        fn set_wake_notifier(&mut self, notifier: Arc<dyn Fn() + Send + Sync>) {
            *self.waker.lock().unwrap() = Some(notifier);
        }
        fn take_extension_content_updates(&mut self) -> Vec<(String, Message)> {
            std::mem::take(&mut *self.pending.lock().unwrap())
        }
        async fn run_turn(
            &mut self,
            _input: AgentInput,
            _cancel: CancellationToken,
            _on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
        ) -> Result<AgentEndReason, LoomError> {
            Ok(AgentEndReason::Completed)
        }
        async fn compact(&mut self) -> Result<bool, LoomError> {
            Ok(false)
        }
    }

    let dir = TempDir::new().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let pending: Arc<std::sync::Mutex<Vec<(String, Message)>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let waker: WakerSlot = Arc::new(std::sync::Mutex::new(None));

    let store_ref = store.clone();
    let pending_ref = pending.clone();
    let waker_ref = waker.clone();
    let factory: BackendFactory = Arc::new(move |request: BackendRequest| {
        let id = request
            .session_id
            .unwrap_or_else(|| store_ref.create().unwrap().id);
        Ok(Box::new(ContentQueueBackend {
            session_id: id,
            store: store_ref.clone(),
            pending: pending_ref.clone(),
            waker: waker_ref.clone(),
        }))
    });
    let config = ServerConfig::new(Arc::new(MemoryBlobStore::default())).with_store(store.clone());
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (sr, sw) = tokio::io::split(server_io);
    let _handle = tokio::spawn(serve(sr, sw, config, factory));
    let mut client = TestClient::new(client_io);
    client.initialize().await;

    let session_id = create_session(&mut client).await;
    let message = Message::user("ext-live-note");
    let entry = store
        .append(
            &session_id,
            EntryKind::Message {
                message: message.clone(),
            },
        )
        .unwrap();
    pending.lock().unwrap().push((entry.id.clone(), message));

    // Client takes snapshot BEFORE wake notification runs.
    let loaded = client
        .call("session/load", json!({ "session_id": session_id }))
        .await;
    let snap_seq = loaded["snapshot"]["seq"].as_u64().unwrap();
    let in_snapshot = loaded["snapshot"]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["entry_id"].as_str() == Some(entry.id.as_str()))
        .count();
    assert_eq!(in_snapshot, 1, "snapshot must contain the persisted entry");

    // Now wake fires after snapshot was already served.
    if let Some(notify) = waker.lock().unwrap().clone() {
        notify();
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    // Barrier RPC flushes any queued session/event notifications into inbox.
    let _ = client
        .call("session/cancel", json!({ "session_id": session_id }))
        .await;

    let mut duplicate_events = 0usize;
    for raw in client.inbox.drain(..) {
        if raw.get("method").and_then(serde_json::Value::as_str) != Some("session/event") {
            continue;
        }
        let event = common::parse_event(raw);
        if event.seq > snap_seq
            && matches!(
                &event.event,
                SessionEvent::MessageEnd { message_id, .. } if message_id == &entry.id
            )
        {
            duplicate_events += 1;
        }
    }
    assert_eq!(
        duplicate_events, 0,
        "entry already included in snapshot must not be re-emitted with seq > snapshot.seq"
    );
}
