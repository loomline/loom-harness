//! Regression tests for Batch 2 app-server invariants:
//! - delayed steer transcript (no eager `MessageStart`/`MessageEnd` on steer submit)
//! - cancel clears pending steers and cancels in-flight branch ops
//! - parent subscribe/load surfaces live child pending approvals

use crate::common;
use std::sync::Arc;

use crate::common::{RunBehavior, TestEnv, create_session, spawn_server};
use async_trait::async_trait;
use loom_app_server::runtime::RuntimeShared;
use loom_app_server::{BackendFactory, BackendRequest, ServerConfig, SessionBackend, SteerSink};
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, ContentBlock, LoomError,
    PendingInteraction, PermissionBroker,
};
use loom_protocol::SessionEvent;
use loom_session::{EntryKind, FileSessionStore, SessionStore};
use serde_json::json;
use tokio::sync::Notify;

#[tokio::test]
async fn steer_submit_does_not_emit_eager_user_message_before_delivery() {
    let env = TestEnv::new(vec![RunBehavior::WaitCancel]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    let _ = client
        .call(
            "session/prompt",
            json!({
                "session_id": session_id,
                "content": [{"type": "text", "text": "initial"}],
                "streaming_behavior": "follow_up"
            }),
        )
        .await;
    // Wait until turn 1 has started.
    let _ = client
        .events_until(|params| matches!(params.event, SessionEvent::TurnStart { .. }))
        .await;

    // Submit a steer while turn 1 is active.
    let steer_resp = client
        .call(
            "session/prompt",
            json!({
                "session_id": session_id,
                "content": [{"type": "text", "text": "steer-text"}],
                "streaming_behavior": "steer"
            }),
        )
        .await;
    assert_eq!(steer_resp["queued"], true);

    // Cancel immediately; no eager user MessageEnd for "steer-text" should have
    // been emitted, and QueuedInputsUpdated should clear the queued steer.
    let cancel_resp = client
        .call("session/cancel", json!({"session_id": session_id}))
        .await;
    assert_eq!(cancel_resp["status"], "cancelling");

    let events = client.until_agent_end().await;
    let saw_eager_steer_msg = events.iter().any(|params| match &params.event {
        SessionEvent::MessageEnd { message, .. } => message.content.iter().any(
            |block| matches!(block, ContentBlock::Text { text } if text.contains("steer-text")),
        ),
        _ => false,
    });
    assert!(
        !saw_eager_steer_msg,
        "steer submit must not emit phantom user message before agent loop consumes it"
    );
    let last_queue = events.iter().rev().find_map(|params| match &params.event {
        SessionEvent::QueuedInputsUpdated { items } => Some(items),
        _ => None,
    });
    assert!(
        last_queue.is_some_and(|items| items.is_empty()),
        "cancel must clear tracked steers and emit QueuedInputsUpdated"
    );
}

struct BlockingSwitchLeafBackend {
    session_id: String,
    store: Arc<dyn SessionStore>,
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

struct NoopSteer;
impl SteerSink for NoopSteer {
    fn steer(&self, _input: AgentInput) -> bool {
        false
    }
}

#[async_trait]
impl SessionBackend for BlockingSwitchLeafBackend {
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
    fn control_facet(&self) -> Option<&dyn loom_app_server::ControlFacet> {
        Some(self)
    }
    fn control_facet_mut(&mut self) -> Option<&mut dyn loom_app_server::ControlFacet> {
        Some(self)
    }
}

#[async_trait]
impl loom_app_server::ControlFacet for BlockingSwitchLeafBackend {
    async fn switch_leaf(
        &mut self,
        _entry_id: &str,
        _summarize: bool,
    ) -> Result<Option<String>, LoomError> {
        self.entered.notify_waiters();
        self.release.notified().await;
        Ok(None)
    }
}

#[tokio::test]
async fn branch_op_blocks_concurrent_prompt_and_is_cancellable() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path().join("sessions")));
    let blobs = Arc::new(loom_artifacts::FileBlobStore::for_dir(
        dir.path().join("blobs"),
    ));
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let factory: BackendFactory = Arc::new({
        let store = store.clone();
        let entered = entered.clone();
        let release = release.clone();
        move |req: BackendRequest| {
            let sid = match req.session_id {
                Some(id) => id,
                None => store.create().unwrap().id,
            };
            Ok(Box::new(BlockingSwitchLeafBackend {
                session_id: sid,
                store: store.clone(),
                entered: entered.clone(),
                release: release.clone(),
            }))
        }
    });
    let config = ServerConfig::new(blobs).with_store(store);
    let (client_io, server_io) = tokio::io::duplex(256 * 1024);
    let (read, write) = tokio::io::split(server_io);
    let handle = tokio::spawn(loom_app_server::serve(read, write, config, factory));
    let mut client = common::TestClient::new(client_io);
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    let switch_id = client
        .request_id(
            "session/switch_leaf",
            json!({
                "session_id": session_id,
                "entry_id": "e-1",
                "summarize": true
            }),
        )
        .await;
    entered.notified().await;

    // Concurrent prompt is rejected while branch op is active.
    let prompt_err = client
        .call_err(
            "session/prompt",
            json!({
                "session_id": session_id,
                "content": [{"type": "text", "text": "hello"}],
                "streaming_behavior": "follow_up"
            }),
        )
        .await;
    assert_eq!(prompt_err["code"], -32003);

    // Concurrent compact is rejected while branch op is active.
    let compact_err = client
        .call_err("session/compact", json!({"session_id": session_id}))
        .await;
    assert_eq!(compact_err["code"], -32003);

    // Concurrent unsubscribe is rejected while branch op is active.
    let unsub_err = client
        .call_err("session/unsubscribe", json!({"session_id": session_id}))
        .await;
    assert_eq!(unsub_err["code"], -32003);

    // session/cancel cancels the active branch op.
    let cancel = client
        .call("session/cancel", json!({"session_id": session_id}))
        .await;
    assert_eq!(cancel["status"], "cancelling");

    let switch_resp = client.wait_response(switch_id).await;
    assert!(
        switch_resp.is_err(),
        "expected cancelled switch_leaf error, got {switch_resp:?}"
    );
    release.notify_waiters();
    drop(client);
    let _ = handle.await;
}

fn pending_approval_fixture(id: &str, session_id: &str, parent_id: &str) -> PendingInteraction {
    PendingInteraction::tool_approval(
        id,
        "tc-1",
        "shell",
        json!({"command": "ls"}),
        Some("list".to_string()),
    )
    .with_session_id(session_id)
    .with_parent_session_id(parent_id)
}

#[tokio::test]
async fn parent_subscribe_includes_pending_child_approvals() {
    let env = TestEnv::new(vec![]);
    let config = env.server_config();
    let ownership = config.ownership.clone();
    let store: Arc<dyn SessionStore> = Arc::new(env.store());
    let (mut client, _handle) = common::spawn_server_with(&env, config, 64 * 1024);
    client.initialize().await;
    let parent_id = create_session(&mut client).await;

    // Register a child broker with a durable pending approval in its store.
    let child_id = store.create().unwrap().id;
    store
        .append(
            &child_id,
            EntryKind::PendingInteraction {
                interaction: pending_approval_fixture("int-child-1", &child_id, &parent_id),
            },
        )
        .unwrap();
    let child_shared = Arc::new(
        RuntimeShared::with_ownership_and_journal(
            child_id.clone(),
            store,
            ownership.clone(),
            64,
            None,
            None,
            None,
        )
        .unwrap(),
    );
    child_shared.set_parent_session_id(Some(parent_id.clone()));
    ownership
        .register_child_shared(child_id.clone(), child_shared)
        .await;

    let sub = client
        .call("session/subscribe", json!({"session_id": parent_id}))
        .await;
    let pending = sub["snapshot"]["pending_interactions"]
        .as_array()
        .expect("pending_interactions array");
    assert!(
        pending.iter().any(|item| item["id"] == "int-child-1"
            && item["session_id"] == child_id
            && item["parent_session_id"] == parent_id),
        "parent subscribe snapshot must include live child approval: {pending:?}"
    );
}

struct ObservingChildStore {
    inner: Arc<dyn SessionStore>,
    ownership: Arc<loom_app_server::SessionOwnershipRegistry>,
    parent_id: String,
    child_id: String,
    subscriber_seen_on_load: Arc<std::sync::atomic::AtomicBool>,
    persisted_once: std::sync::atomic::AtomicBool,
}

impl SessionStore for ObservingChildStore {
    fn create(&self) -> Result<loom_session::Session, LoomError> {
        self.inner.create()
    }
    fn load(&self, id: &str) -> Result<loom_session::Session, LoomError> {
        if id == self.child_id {
            let subscribed = self.ownership.has_other_subscribers(&self.parent_id, None);
            self.subscriber_seen_on_load
                .store(subscribed, std::sync::atomic::Ordering::SeqCst);
            if subscribed
                && !self
                    .persisted_once
                    .swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                self.inner.append(
                    id,
                    EntryKind::PendingInteraction {
                        interaction: pending_approval_fixture(
                            "int-child-race",
                            &self.child_id,
                            &self.parent_id,
                        ),
                    },
                )?;
            }
        }
        self.inner.load(id)
    }
    fn list(&self) -> Result<Vec<loom_session::SessionSummary>, LoomError> {
        self.inner.list()
    }
    fn append(&self, id: &str, kind: EntryKind) -> Result<loom_session::SessionEntry, LoomError> {
        self.inner.append(id, kind)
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
}

#[tokio::test]
async fn parent_subscribe_collects_child_approvals_after_registering_subscriber() {
    let env = TestEnv::new(vec![]);
    let config = env.server_config();
    let ownership = config.ownership.clone();
    let inner_store: Arc<dyn SessionStore> = Arc::new(env.store());
    let (mut client, _handle) = common::spawn_server_with(&env, config, 64 * 1024);
    client.initialize().await;
    let parent_id = create_session(&mut client).await;

    // Detach the subscriber created by `session/create`? We can simply open a
    // second client to verify subscribe registers its own subscriber before
    // collecting child interactions. Even better, `session/unsubscribe` first
    // so `has_other_subscribers` is strictly false until `try_subscribe` runs.
    let _ = client
        .call("session/unsubscribe", json!({"session_id": parent_id}))
        .await;

    let child_id = inner_store.create().unwrap().id;
    let subscriber_seen = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let observing_store: Arc<dyn SessionStore> = Arc::new(ObservingChildStore {
        inner: inner_store,
        ownership: ownership.clone(),
        parent_id: parent_id.clone(),
        child_id: child_id.clone(),
        subscriber_seen_on_load: subscriber_seen.clone(),
        persisted_once: std::sync::atomic::AtomicBool::new(false),
    });
    let child_shared = Arc::new(
        RuntimeShared::with_ownership_and_journal(
            child_id.clone(),
            observing_store,
            ownership.clone(),
            64,
            None,
            None,
            None,
        )
        .unwrap(),
    );
    child_shared.set_parent_session_id(Some(parent_id.clone()));
    ownership
        .register_child_shared(child_id.clone(), child_shared)
        .await;

    let sub = client
        .call("session/subscribe", json!({"session_id": parent_id}))
        .await;
    assert!(
        subscriber_seen.load(std::sync::atomic::Ordering::SeqCst),
        "child interactions must be collected after parent subscriber registration"
    );
    let pending = sub["snapshot"]["pending_interactions"]
        .as_array()
        .expect("pending_interactions array");
    assert!(
        pending.iter().any(|item| item["id"] == "int-child-race"
            && item["session_id"] == child_id
            && item["parent_session_id"] == parent_id),
        "child approval persisted right after subscribe registration must not be missed: {pending:?}"
    );
}
