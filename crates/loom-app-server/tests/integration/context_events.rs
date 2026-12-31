use crate::common;
use std::sync::{Arc, Mutex};

use crate::common::{MemoryBlobStore, TestClient, prompt_params};
use async_trait::async_trait;
use loom_app_server::{
    BackendFactory, BackendRequest, ContextEventDrainer, ServerConfig, SessionBackend, SteerSink,
    serve,
};
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, LoomError, Message,
    PermissionBroker, StopReason, Usage,
};
use loom_protocol::{ContextUsage, SessionEvent};
use loom_session::{EntryKind, FileSessionStore, SessionStore};
use tempfile::TempDir;

struct NoopSteer;
impl SteerSink for NoopSteer {
    fn steer(&self, _input: AgentInput) -> bool {
        true
    }
}

struct ContextEventBackend {
    session_id: String,
    store: Arc<dyn SessionStore>,
    pending_events: Arc<Mutex<Vec<SessionEvent>>>,
}

#[async_trait]
impl SessionBackend for ContextEventBackend {
    fn session_id(&self) -> String {
        self.session_id.clone()
    }

    fn model(&self) -> Option<String> {
        Some("test-model".to_string())
    }

    fn store(&self) -> Arc<dyn SessionStore> {
        Arc::clone(&self.store)
    }

    fn set_permission_broker(&mut self, _broker: Option<Arc<dyn PermissionBroker>>) {}

    fn steering_handle(&self) -> Box<dyn SteerSink> {
        Box::new(NoopSteer)
    }

    fn context_window(&self) -> Option<u64> {
        Some(200_000)
    }

    fn context_usage(&self) -> Option<ContextUsage> {
        let session = self.store.load(&self.session_id).ok()?;
        let usage = loom_session::latest_usage(&session).ok()??;
        let cache = loom_session::cache_usage_telemetry(&session).ok()?;
        Some(ContextUsage {
            prompt_tokens: usage.prompt_tokens(),
            context_window: 200_000,
            cache_read_input_tokens: usage.cache_read_input_tokens,
            cache_creation_input_tokens: usage.cache_creation_input_tokens,
            session_cache_read_tokens: cache
                .reported_cache
                .then_some(cache.session_cache_read_tokens),
            session_prompt_tokens: cache.reported_cache.then_some(cache.session_prompt_tokens),
            prev_prompt_tokens: cache.prev_prompt_tokens,
            missed_cache_tokens: cache.missed_cache_tokens,
            session_missed_cache_tokens: cache
                .reported_cache
                .then_some(cache.session_missed_cache_tokens),
        })
    }

    fn take_context_events(&mut self) -> Vec<SessionEvent> {
        std::mem::take(&mut *self.pending_events.lock().unwrap())
    }

    fn context_event_drainer(&self) -> Option<ContextEventDrainer> {
        let events = Arc::clone(&self.pending_events);
        Some(Arc::new(move || {
            std::mem::take(&mut *events.lock().unwrap())
        }))
    }

    async fn run_turn(
        &mut self,
        input: AgentInput,
        _cancel: CancellationToken,
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        let user = input.to_user_message();
        self.store
            .append(
                &self.session_id,
                EntryKind::Message {
                    message: user.clone(),
                },
            )
            .unwrap();
        let u1 = Usage {
            input_tokens: 2_000,
            output_tokens: 20,
            cache_read_input_tokens: Some(48_000),
            cache_creation_input_tokens: Some(0),
            ..Default::default()
        };
        loom_session::record_usage(
            self.store.as_ref(),
            &self.session_id,
            &u1,
            Some("test-model"),
        )
        .unwrap();

        let mut assistant = Message::assistant_text("first reply");
        assistant.usage = Some(u1);
        assistant.stop_reason = Some(StopReason::EndTurn);

        on_event(&AgentEvent::AgentStart);
        on_event(&AgentEvent::TurnStart { turn: 0 });
        on_event(&AgentEvent::MessageStart {
            message: assistant.clone(),
        });
        on_event(&AgentEvent::MessageEnd { message: assistant });
        self.pending_events
            .lock()
            .unwrap()
            .push(SessionEvent::ContextEpochSwitched {
                epoch_id: 2,
                reason: "microcompact".into(),
                tokens_before_est: 120_000,
                tokens_after_est: 62_000,
                saved_tokens_est: 58_000,
                compacted_batches: 3,
                omitted_media_delta: 0,
                invalidated_prefix_tokens_est: 90_000,
            });
        on_event(&AgentEvent::TurnEnd { turn: 0 });
        on_event(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed,
        });
        Ok(AgentEndReason::Completed)
    }

    async fn compact(&mut self, _cancel: CancellationToken) -> Result<bool, LoomError> {
        Ok(false)
    }
}

#[tokio::test]
async fn app_server_journals_context_epoch_switched_and_enriches_context_usage() {
    let tmp = TempDir::new().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(tmp.path().join("sessions")));
    let blobs = Arc::new(MemoryBlobStore::default());
    let factory_store = Arc::clone(&store);
    let factory: BackendFactory = Arc::new(move |req: BackendRequest| {
        let session_id = match req.session_id {
            Some(id) => id,
            None => factory_store.create()?.id,
        };
        Ok(Box::new(ContextEventBackend {
            session_id,
            store: Arc::clone(&factory_store),
            pending_events: Arc::new(Mutex::new(Vec::new())),
        }))
    });

    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let (read, write) = tokio::io::split(server_io);
    let mut config = ServerConfig::new(blobs);
    config.journal_dir = Some(tmp.path().join("journals"));
    let handle = tokio::spawn(async move {
        let _ = serve(read, write, config, factory).await;
    });

    let mut client = TestClient::new(client_io);
    client.initialize().await;
    let session_id = common::create_session(&mut client).await;
    client
        .call(
            "session/load",
            serde_json::json!({ "session_id": session_id }),
        )
        .await;
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "hello", "follow_up"),
        )
        .await;

    let events = client.until_agent_end().await;
    let saw_epoch_switch = events.iter().any(|params| {
        matches!(
            &params.event,
            SessionEvent::ContextEpochSwitched {
                epoch_id: 2,
                reason,
                saved_tokens_est: 58_000,
                ..
            } if reason == "microcompact"
        )
    });
    assert!(
        saw_epoch_switch,
        "expected ContextEpochSwitched in stream: {events:?}"
    );

    let loaded = client
        .call(
            "session/load",
            serde_json::json!({ "session_id": session_id }),
        )
        .await;
    assert_eq!(
        loaded["snapshot"]["info"]["context"]["session_cache_read_tokens"],
        48_000
    );
    assert_eq!(
        loaded["snapshot"]["info"]["context"]["session_prompt_tokens"],
        50_000
    );

    // Drop client and await server shutdown so the background journal worker
    // flushes all durable lines before reading the file.
    drop(client);
    let _ = handle.await;

    // Verify durable journal persisted ContextEpochSwitched (non-transient).
    let journal_path = tmp
        .path()
        .join("journals")
        .join(format!("{session_id}.jsonl"));
    let journal_text = std::fs::read_to_string(&journal_path).unwrap();
    assert!(
        journal_text.contains("\"context_epoch_switched\""),
        "journal missing context_epoch_switched: {journal_text}"
    );
}

#[tokio::test]
async fn flush_context_events_preserves_order_when_racing_with_backend_flush() {
    use loom_app_server::runtime::RuntimeShared;
    use loom_app_server::server::Outbound;
    use tokio::sync::Notify;

    let tmp = TempDir::new().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(tmp.path().join("sessions")));
    let session = store.create().unwrap();
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel(64);
    let shared = Arc::new(RuntimeShared::new(
        session.id.clone(),
        Arc::clone(&store),
        out_tx,
        64,
    ));

    let backend_events = Arc::new(Mutex::new(Vec::<SessionEvent>::new()));
    let drain_events = Arc::clone(&backend_events);
    let first_drain_entered = Arc::new(Notify::new());
    let drain_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));

    let entered_clone = Arc::clone(&first_drain_entered);
    let calls_clone = Arc::clone(&drain_calls);
    shared.set_context_event_drainer(Some(Arc::new(move || {
        let call = calls_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let drained = std::mem::take(&mut *drain_events.lock().unwrap());
        if call == 0 {
            entered_clone.notify_one();
            // Brief window so a racing `flush_backend_updates_locked`-style
            // task interleaves ahead of epoch 1 if `self.state` is not held
            // across drain + emit.
            let start = std::time::Instant::now();
            while start.elapsed() < std::time::Duration::from_millis(40) {
                std::hint::spin_loop();
            }
        }
        drained
    })));

    let epoch_event = |epoch_id: u64| SessionEvent::ContextEpochSwitched {
        epoch_id,
        reason: "microcompact".into(),
        tokens_before_est: 100,
        tokens_after_est: 50,
        saved_tokens_est: 50,
        compacted_batches: 1,
        omitted_media_delta: 0,
        invalidated_prefix_tokens_est: 20,
    };

    backend_events.lock().unwrap().push(epoch_event(1));
    let shared_flush = Arc::clone(&shared);
    let flush_task = tokio::spawn(async move {
        shared_flush.flush_context_events().await;
    });

    first_drain_entered.notified().await;
    // Mirror `flush_backend_updates_locked`: acquire `state`, drain, emit_locked.
    backend_events.lock().unwrap().push(epoch_event(2));
    let mut state = shared.state.lock().await;
    if let Some(drainer) = shared.context_event_drainer() {
        for event in drainer() {
            shared.emit_locked(&mut state, event).await;
        }
    }
    drop(state);

    flush_task.await.unwrap();

    let mut observed = Vec::new();
    while let Ok(msg) = out_rx.try_recv() {
        if let Outbound::Notification(notification) = msg
            && let Some(event) = notification
                .params
                .as_ref()
                .and_then(|p| p.get("event"))
                .cloned()
            && let Ok(SessionEvent::ContextEpochSwitched { epoch_id, .. }) =
                serde_json::from_value::<SessionEvent>(event)
        {
            observed.push(epoch_id);
        }
    }
    assert_eq!(
        observed,
        vec![1, 2],
        "flush_context_events must hold state lock across drain and emit to preserve seq order"
    );
}
