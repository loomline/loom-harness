use crate::common;
use crate::common::{create_session, prompt_params};
use crate::support::{
    Behavior, assistant_texts, collect_agent_ends, history_texts, snapshot_texts,
    spawn_support_server, text_of, user_texts,
};
use loom_protocol::{
    ExtensionStateLevel, ExtensionStateSnapshot, ExtensionStateStatus, SessionEvent,
};
use loom_session::{
    EntryKind, ExtensionInputVisibility, ExtensionStateLevel as SessionStateLevel,
    ExtensionStateStatus as SessionStateStatus, SessionStore,
};
use serde_json::json;

fn protocol_status(text: &str, level: ExtensionStateLevel) -> ExtensionStateStatus {
    ExtensionStateStatus {
        text: text.to_string(),
        level,
    }
}

fn session_status(text: &str, level: SessionStateLevel) -> SessionStateStatus {
    SessionStateStatus {
        text: text.to_string(),
        level,
    }
}

#[tokio::test]
async fn snapshot_hydrates_latest_extension_states_sorted_by_key() {
    let (mut client, _handle, env) = spawn_support_server();
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    let store = env.store();
    store
        .append(
            &session_id,
            EntryKind::ExtensionState {
                extension: "alpha".to_string(),
                key: "alpha".to_string(),
                value: json!(1),
                status: None,
            },
        )
        .unwrap();
    store
        .append(
            &session_id,
            EntryKind::ExtensionState {
                extension: "alpha".to_string(),
                key: "alpha".to_string(),
                value: json!({"step": 2}),
                status: Some(session_status("alpha updated", SessionStateLevel::Warning)),
            },
        )
        .unwrap();
    store
        .append(
            &session_id,
            EntryKind::ExtensionState {
                extension: "loom-goal".to_string(),
                key: "goal".to_string(),
                value: json!({"status": "active", "objective": "ship it"}),
                status: Some(session_status("Goal active", SessionStateLevel::Success)),
            },
        )
        .unwrap();
    store
        .append(
            &session_id,
            EntryKind::ExtensionState {
                extension: "alpha".to_string(),
                key: "zeta".to_string(),
                value: json!("last"),
                status: None,
            },
        )
        .unwrap();

    let loaded = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    assert_eq!(
        loaded["snapshot"]["extension_states"],
        json!([
            {
                "extension": "alpha",
                "key": "alpha",
                "revision": 2,
                "value": {"step": 2},
                "status": {"text": "alpha updated", "level": "warning"}
            },
            {
                "extension": "alpha",
                "key": "zeta",
                "revision": 4,
                "value": "last"
            },
            {
                "extension": "loom-goal",
                "key": "goal",
                "revision": 3,
                "value": {"status": "active", "objective": "ship it"},
                "status": {"text": "Goal active", "level": "success"}
            }
        ])
    );

    let subscribed = client
        .call("session/subscribe", json!({"session_id": session_id}))
        .await;
    assert_eq!(
        subscribed["snapshot"]["extension_states"],
        loaded["snapshot"]["extension_states"]
    );
}

#[tokio::test]
async fn model_only_extension_input_filtered_from_snapshot_and_history() {
    let (mut client, _handle, env) = spawn_support_server();
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    let store = env.store();
    store
        .append(
            &session_id,
            EntryKind::Message {
                message: loom_core::Message::user("question"),
            },
        )
        .unwrap();
    store
        .append(
            &session_id,
            EntryKind::ExtensionInput {
                extension: "loom-goal".to_string(),
                source: "extension:loom-goal".to_string(),
                trigger: "auto_continue".to_string(),
                visibility: ExtensionInputVisibility::User,
                idempotency_key: "visible-1".to_string(),
                message: loom_core::Message::user("visible note"),
            },
        )
        .unwrap();
    store
        .append(
            &session_id,
            EntryKind::Message {
                message: loom_core::Message::assistant_text("answer"),
            },
        )
        .unwrap();
    store
        .append(
            &session_id,
            EntryKind::ExtensionInput {
                extension: "loom-goal".to_string(),
                source: "extension:loom-goal".to_string(),
                trigger: "auto_continue".to_string(),
                visibility: ExtensionInputVisibility::ModelOnly,
                idempotency_key: "hidden-1".to_string(),
                message: loom_core::Message::user("hidden continuation"),
            },
        )
        .unwrap();
    store
        .append(
            &session_id,
            EntryKind::Message {
                message: loom_core::Message::assistant_text("after hidden"),
            },
        )
        .unwrap();

    let expected = vec![
        "question".to_string(),
        "visible note".to_string(),
        "answer".to_string(),
        "after hidden".to_string(),
    ];
    let loaded = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    assert_eq!(snapshot_texts(&loaded), expected);

    let subscribed = client
        .call("session/subscribe", json!({"session_id": session_id}))
        .await;
    assert_eq!(snapshot_texts(&subscribed), expected);

    let history = client
        .call(
            "session/history",
            json!({"session_id": session_id, "limit": 100}),
        )
        .await;
    assert_eq!(history_texts(&history), expected);
}

#[tokio::test]
async fn live_extension_state_event_is_journaled_and_replayable() {
    let (mut client, _handle, env) = spawn_support_server();
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    let loaded = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    let epoch = loaded["snapshot"]["log_epoch"].as_u64().expect("epoch");
    assert!(
        loaded["snapshot"].get("extension_states").is_none(),
        "empty extension state list is omitted: {loaded}"
    );

    env.store()
        .append(
            &session_id,
            EntryKind::ExtensionState {
                extension: "loom-goal".to_string(),
                key: "goal".to_string(),
                value: json!({"status": "active"}),
                status: Some(session_status("Goal active", SessionStateLevel::Warning)),
            },
        )
        .unwrap();
    let update = ExtensionStateSnapshot {
        extension: "loom-goal".to_string(),
        key: "goal".to_string(),
        revision: 1,
        value: json!({"status": "active"}),
        status: Some(protocol_status("Goal active", ExtensionStateLevel::Warning)),
    };
    env.hooks.queue_extension_update(update.clone());

    let event = tokio::time::timeout(std::time::Duration::from_secs(2), client.next_event())
        .await
        .expect("extension state event before timeout");
    assert_eq!(event.seq, 1);
    assert_eq!(event.session_id, session_id);
    match &event.event {
        SessionEvent::ExtensionState {
            extension,
            key,
            revision,
            value,
            status,
        } => {
            assert_eq!(extension, "loom-goal");
            assert_eq!(key, "goal");
            assert_eq!(*revision, 1);
            assert_eq!(value, &json!({"status": "active"}));
            assert_eq!(
                status,
                &Some(protocol_status("Goal active", ExtensionStateLevel::Warning))
            );
        }
        other => panic!("expected extension state event, got {other:?}"),
    }

    let reloaded = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    assert_eq!(reloaded["snapshot"]["seq"], 1);
    assert_eq!(
        reloaded["snapshot"]["extension_states"][0],
        serde_json::to_value(&update).unwrap()
    );

    let subscribed = client
        .call(
            "session/subscribe",
            json!({
                "session_id": session_id,
                "after_seq": 0,
                "log_epoch": epoch
            }),
        )
        .await;
    assert_eq!(subscribed["replayed"], true);
    let replayed = tokio::time::timeout(std::time::Duration::from_secs(2), client.next_event())
        .await
        .expect("replayed event before timeout");
    assert_eq!(replayed.seq, 1);
    assert!(matches!(
        replayed.event,
        SessionEvent::ExtensionState { .. }
    ));
}

#[tokio::test]
async fn extension_state_updates_appended_during_turn_are_emitted_at_completion() {
    let (mut client, _handle, _env) = spawn_support_server();
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    let update = ExtensionStateSnapshot {
        extension: "loom-goal".to_string(),
        key: "goal".to_string(),
        revision: 2,
        value: json!({"status": "complete"}),
        status: Some(protocol_status(
            "Goal complete",
            ExtensionStateLevel::Success,
        )),
    };
    _env.hooks.push_behavior(Behavior::UpdatesDuringTurn {
        entries: vec![EntryKind::ExtensionState {
            extension: "loom-goal".to_string(),
            key: "goal".to_string(),
            value: json!({"status": "complete"}),
            status: Some(session_status("Goal complete", SessionStateLevel::Success)),
        }],
        updates: vec![update],
        reply: "done".to_string(),
    });

    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "finish the goal", "follow_up"),
        )
        .await;
    let mut events = collect_agent_ends(&mut client, 1).await;
    let state_event = tokio::time::timeout(std::time::Duration::from_secs(2), client.next_event())
        .await
        .expect("extension state event after turn before timeout");
    events.push(state_event);
    assert_eq!(user_texts(&events), vec!["finish the goal"]);
    assert_eq!(assistant_texts(&events), vec!["done"]);
    assert!(events.iter().any(|params| matches!(
        &params.event,
        SessionEvent::ExtensionState {
            extension,
            key,
            value,
            ..
        } if extension == "loom-goal"
            && key == "goal"
            && value == &json!({"status": "complete"})
    )));

    let loaded = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    let states = loaded["snapshot"]["extension_states"].as_array().unwrap();
    assert_eq!(states.len(), 1);
    assert_eq!(states[0]["extension"], "loom-goal");
    assert_eq!(states[0]["value"], json!({"status": "complete"}));
    // The path is: user message (1), extension state (2), assistant (3).
    assert_eq!(states[0]["revision"], 2);
}

#[tokio::test]
async fn visible_extension_input_wake_input_emits_user_message_once() {
    let (mut client, _handle, env) = spawn_support_server();
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    env.hooks.push_behavior(Behavior::ReplyWithEntries {
        entries: vec![EntryKind::ExtensionInput {
            extension: "loom-goal".to_string(),
            source: "extension:loom-goal".to_string(),
            trigger: "auto_continue".to_string(),
            visibility: ExtensionInputVisibility::User,
            idempotency_key: "visible-wake".to_string(),
            message: loom_core::Message::user("visible continuation"),
        }],
        reply: "visible reply".to_string(),
    });
    env.hooks.queue_wake_input(loom_app_server::WakeInput::new(
        loom_core::AgentInput::text("visible continuation"),
    ));

    let events = collect_agent_ends(&mut client, 1).await;
    assert_eq!(user_texts(&events), vec!["visible continuation"]);
    assert_eq!(assistant_texts(&events), vec!["visible reply"]);

    let loaded = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    assert_eq!(
        snapshot_texts(&loaded),
        vec![
            "visible continuation".to_string(),
            "visible reply".to_string()
        ],
        "visible extension input must appear once in the snapshot"
    );
    let messages = loaded["snapshot"]["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    let user: loom_core::Message = serde_json::from_value(messages[0]["message"].clone()).unwrap();
    assert_eq!(text_of(&user), Some("visible continuation".to_string()));
    assert_eq!(
        user.provenance.as_ref().map(|p| p.source.as_str()),
        Some("extension:loom-goal")
    );

    let history = client
        .call(
            "session/history",
            json!({"session_id": session_id, "limit": 100}),
        )
        .await;
    assert_eq!(
        history_texts(&history),
        vec![
            "visible continuation".to_string(),
            "visible reply".to_string()
        ]
    );
}

#[tokio::test]
async fn live_extension_content_update_emits_message_events_without_reload() {
    let (mut client, _handle, env) = spawn_support_server();
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    let prov = loom_core::MessageProvenance {
        source: "extension:demo".to_string(),
        trust: loom_core::ContextTrust::Untrusted,
        kind: "note".to_string(),
    };
    let entry = loom_session::append_extension_content(
        &env.store(),
        &session_id,
        loom_session::ExtensionContentInput {
            extension: "demo",
            custom_type: "note",
            visibility: loom_session::ExtensionContentVisibility::UserOnly,
            provenance: prov.clone(),
            content: vec![loom_core::ContentBlock::text("live extension note")],
        },
    )
    .unwrap();
    let msg = loom_core::Message::new(
        loom_core::Role::User,
        vec![loom_core::ContentBlock::text("live extension note")],
    )
    .with_provenance(prov.clone());
    env.hooks
        .queue_extension_content_update(entry.id.clone(), msg);

    let first = tokio::time::timeout(std::time::Duration::from_secs(2), client.next_event())
        .await
        .expect("message_start before timeout");
    let second = tokio::time::timeout(std::time::Duration::from_secs(2), client.next_event())
        .await
        .expect("message_end before timeout");
    assert!(matches!(
        &first.event,
        SessionEvent::MessageStart {
            message_id,
            role: loom_core::Role::User,
            ..
        } if message_id == &entry.id
    ));
    assert!(matches!(
        &second.event,
        SessionEvent::MessageEnd {
            message_id,
            message,
            ..
        } if message_id == &entry.id
            && message.provenance.as_ref() == Some(&prov)
            && text_of(message).as_deref() == Some("live extension note")
    ));

    let loaded = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    assert_eq!(snapshot_texts(&loaded), vec!["live extension note"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_snapshot_does_not_suppress_concurrent_extension_content_persisted_after_drain() {
    use std::sync::Arc;
    use std::time::Duration;

    use crate::common::{MemoryBlobStore, TestClient};
    use async_trait::async_trait;
    use loom_app_server::{
        BackendFactory, BackendRequest, ServerConfig, SessionBackend, SteerSink, serve,
    };
    use loom_core::{
        AgentEndReason, AgentEvent, AgentInput, CancellationToken, LoomError, Message,
        PermissionBroker,
    };
    use loom_session::FileSessionStore;
    use tempfile::TempDir;

    type WakerSlot = Arc<std::sync::Mutex<Option<Arc<dyn Fn() + Send + Sync>>>>;

    struct NullSteer;
    impl SteerSink for NullSteer {
        fn steer(&self, _input: AgentInput) -> bool {
            true
        }
    }

    struct RaceAfterDrainBackend {
        session_id: String,
        store: Arc<dyn SessionStore>,
        pending: Arc<std::sync::Mutex<Vec<(String, Message)>>>,
        waker: WakerSlot,
        race_armed: Arc<std::sync::atomic::AtomicBool>,
        entry_id: Arc<std::sync::Mutex<Option<String>>>,
    }

    #[async_trait]
    impl SessionBackend for RaceAfterDrainBackend {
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
        fn extension_facet(&self) -> Option<&dyn loom_app_server::ExtensionFacet> {
            Some(self)
        }
        fn extension_facet_mut(&mut self) -> Option<&mut dyn loom_app_server::ExtensionFacet> {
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

    #[async_trait]
    impl loom_app_server::ExtensionFacet for RaceAfterDrainBackend {
        fn take_extension_content_updates(&mut self) -> Vec<(String, Message)> {
            let drained = std::mem::take(&mut *self.pending.lock().unwrap());
            // Simulate concurrent append_content persisting to the store right
            // after the idle drain returns and before snapshot_locked calls
            // store.load().
            if self
                .race_armed
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                let message = Message::user("ext-after-drain");
                let entry = self
                    .store
                    .append(
                        &self.session_id,
                        EntryKind::Message {
                            message: message.clone(),
                        },
                    )
                    .unwrap();
                *self.entry_id.lock().unwrap() = Some(entry.id.clone());
                self.pending.lock().unwrap().push((entry.id, message));
            }
            drained
        }
    }

    let dir = TempDir::new().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let ownership = Arc::new(loom_app_server::SessionOwnershipRegistry::new());
    let pending: Arc<std::sync::Mutex<Vec<(String, Message)>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let waker: WakerSlot = Arc::new(std::sync::Mutex::new(None));
    let race_armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let entry_id = Arc::new(std::sync::Mutex::new(None));

    let store_ref = store.clone();
    let pending_ref = pending.clone();
    let waker_ref = waker.clone();
    let race_ref = race_armed.clone();
    let entry_id_ref = entry_id.clone();
    let factory: BackendFactory = Arc::new(move |request: BackendRequest| {
        let id = request
            .session_id
            .unwrap_or_else(|| store_ref.create().unwrap().id);
        Ok(Box::new(RaceAfterDrainBackend {
            session_id: id,
            store: store_ref.clone(),
            pending: pending_ref.clone(),
            waker: waker_ref.clone(),
            race_armed: race_ref.clone(),
            entry_id: entry_id_ref.clone(),
        }))
    });
    let blobs = Arc::new(MemoryBlobStore::default());
    let config_a = ServerConfig::new(blobs.clone())
        .with_store(store.clone())
        .with_ownership(ownership.clone());
    let config_b = ServerConfig::new(blobs)
        .with_store(store)
        .with_ownership(ownership);
    let (client_a_io, server_a_io) = tokio::io::duplex(64 * 1024);
    let (sr_a, sw_a) = tokio::io::split(server_a_io);
    let factory_b = factory.clone();
    let _task_a = tokio::spawn(serve(sr_a, sw_a, config_a, factory));
    let (client_b_io, server_b_io) = tokio::io::duplex(64 * 1024);
    let (sr_b, sw_b) = tokio::io::split(server_b_io);
    let _task_b = tokio::spawn(serve(sr_b, sw_b, config_b, factory_b));

    let mut client_a = TestClient::new(client_a_io);
    let mut client_b = TestClient::new(client_b_io);
    client_a.initialize().await;
    client_b.initialize().await;

    let session_id = create_session(&mut client_a).await;
    race_armed.store(true, std::sync::atomic::Ordering::SeqCst);
    let loaded_b = client_b
        .call("session/load", json!({ "session_id": session_id }))
        .await;
    assert_eq!(
        snapshot_texts(&loaded_b),
        vec!["ext-after-drain"],
        "client B snapshot saw the concurrently persisted entry"
    );
    let target_id = entry_id.lock().unwrap().clone().expect("entry persisted");

    if let Some(notify) = waker.lock().unwrap().clone() {
        notify();
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    let _ = client_a
        .call("session/cancel", json!({ "session_id": session_id }))
        .await;

    let live_count_a = client_a
        .inbox
        .drain(..)
        .filter(|raw| {
            raw.get("method").and_then(serde_json::Value::as_str) == Some("session/event")
        })
        .map(common::parse_event)
        .filter(|ev| {
            matches!(
                &ev.event,
                SessionEvent::MessageEnd { message_id, .. } if message_id == &target_id
            )
        })
        .count();
    assert_eq!(
        live_count_a, 1,
        "existing subscriber must still receive entry persisted between drain and store.load()"
    );
}
