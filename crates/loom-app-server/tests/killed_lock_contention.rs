//! Regression tests ensuring mutating RPCs recheck `is_killed()` after
//! acquiring the backend lock so concurrent transitions to killed fail closed.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use common::{MemoryBlobStore, TestClient};
use loom_app_server::{
    BackendFactory, BackendRequest, ServerConfig, SessionBackend, SteerSink, serve,
};
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, LoomError, PermissionBroker,
};
use loom_protocol::methods;
use loom_session::{EntryKind, FileSessionStore, SessionStore};
use serde_json::json;
use tokio::sync::Notify;

struct NoopSteer;

impl SteerSink for NoopSteer {
    fn steer(&self, _input: AgentInput) -> bool {
        true
    }
}

struct NotifySettledKillBackend {
    session_id: String,
    store: Arc<dyn SessionStore>,
    killed: Arc<AtomicBool>,
    violated: Arc<AtomicBool>,
    pause_reason: Arc<std::sync::Mutex<Option<String>>>,
    settled_started: Arc<Notify>,
    settled_release: Arc<Notify>,
}

#[async_trait]
impl SessionBackend for NotifySettledKillBackend {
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

    fn is_killed(&self) -> bool {
        self.killed.load(Ordering::SeqCst)
    }

    fn pause_reason(&self) -> Option<String> {
        self.pause_reason.lock().unwrap().clone()
    }

    async fn run_turn(
        &mut self,
        _input: AgentInput,
        _cancel: CancellationToken,
        _on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        Ok(AgentEndReason::Completed)
    }

    async fn notify_settled(&mut self, _reason: Option<AgentEndReason>, _error: Option<LoomError>) {
        self.settled_started.notify_one();
        self.settled_release.notified().await;
        // Transition to killed while holding the backend lock after active is cleared.
        self.killed.store(true, Ordering::SeqCst);
    }

    async fn compact(&mut self, _cancel: CancellationToken) -> Result<bool, LoomError> {
        self.violated.store(true, Ordering::SeqCst);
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
impl loom_app_server::ControlFacet for NotifySettledKillBackend {
    async fn set_permission_mode(&mut self, _mode: &str) -> Result<(), LoomError> {
        self.violated.store(true, Ordering::SeqCst);
        Ok(())
    }

    async fn set_thinking_level(&mut self, _level: &str) -> Result<(), LoomError> {
        self.violated.store(true, Ordering::SeqCst);
        Ok(())
    }

    async fn switch_leaf(
        &mut self,
        _entry_id: &str,
        _summarize: bool,
    ) -> Result<Option<String>, LoomError> {
        self.violated.store(true, Ordering::SeqCst);
        Ok(None)
    }
}

#[tokio::test]
async fn contended_killed_session_rejects_control_compact_and_continue_rpcs() {
    for (method, params, check_pause) in [
        (
            methods::SESSION_SET_PERMISSION_MODE,
            json!({ "mode": "bypass" }),
            false,
        ),
        (
            methods::SESSION_SET_THINKING,
            json!({ "level": "high" }),
            false,
        ),
        (
            methods::SESSION_SWITCH_LEAF,
            json!({ "summarize": false }),
            false,
        ),
        (methods::SESSION_COMPACT, json!({}), false),
        (methods::SESSION_CONTINUE, json!({}), true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
        let killed = Arc::new(AtomicBool::new(false));
        let violated = Arc::new(AtomicBool::new(false));
        let pause_reason = Arc::new(std::sync::Mutex::new(if check_pause {
            Some("quota_exhausted".to_string())
        } else {
            None
        }));
        let settled_started = Arc::new(Notify::new());
        let settled_release = Arc::new(Notify::new());

        let store_ref = store.clone();
        let killed_ref = killed.clone();
        let violated_ref = violated.clone();
        let pause_ref = pause_reason.clone();
        let started_ref = settled_started.clone();
        let release_ref = settled_release.clone();
        let factory: BackendFactory = Arc::new(move |req: BackendRequest| {
            let id = req
                .session_id
                .unwrap_or_else(|| store_ref.create().unwrap().id);
            Ok(Box::new(NotifySettledKillBackend {
                session_id: id,
                store: store_ref.clone(),
                killed: killed_ref.clone(),
                violated: violated_ref.clone(),
                pause_reason: pause_ref.clone(),
                settled_started: started_ref.clone(),
                settled_release: release_ref.clone(),
            }))
        });
        let config =
            ServerConfig::new(Arc::new(MemoryBlobStore::default())).with_store(store.clone());
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (sr, sw) = tokio::io::split(server_io);
        let _handle = tokio::spawn(serve(sr, sw, config, factory));
        let mut client = TestClient::new(client_io);
        client.initialize().await;

        let session_id = client.call(methods::SESSION_CREATE, json!({})).await["session_id"]
            .as_str()
            .unwrap()
            .to_string();
        let entry = store
            .append(
                &session_id,
                EntryKind::Message {
                    message: loom_core::Message::user("anchor"),
                },
            )
            .unwrap();

        let _ = client
            .call(
                methods::SESSION_PROMPT,
                json!({
                    "session_id": session_id,
                    "content": [{ "type": "text", "text": "trigger settled" }],
                    "streaming_behavior": "follow_up"
                }),
            )
            .await;
        // Wait until `notify_settled` holds `backend.lock()` while `state.active` is None
        // and cached `shared.is_killed()` is still false.
        tokio::time::timeout(Duration::from_secs(5), settled_started.notified())
            .await
            .expect("notify_settled started");
        let _ = client.until_agent_end().await;

        let mut full_params = params;
        full_params["session_id"] = json!(session_id);
        if method == methods::SESSION_SWITCH_LEAF {
            full_params["entry_id"] = json!(entry.id);
        }
        let req = json!({
            "jsonrpc": "2.0",
            "id": 99,
            "method": method,
            "params": full_params,
        });
        client.send_line(&req.to_string()).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        settled_release.notify_one();

        let err = loop {
            let msg = client.read_raw().await;
            if msg.get("id") == Some(&json!(99)) {
                break msg["error"].clone();
            }
        };
        assert_eq!(
            err["code"], -32003,
            "{method} must fail with session_killed under lock contention: {err}"
        );
        assert_eq!(
            err["data"]["details"]["reason"], "session_killed",
            "{method} must return reason=session_killed under lock contention: {err}"
        );
        assert!(
            !violated.load(Ordering::SeqCst),
            "{method} executed backend mutation on a killed session"
        );
        if check_pause {
            let read = client
                .call(methods::SESSION_READ, json!({ "session_id": session_id }))
                .await;
            assert_eq!(
                read["snapshot"]["pause_reason"], "quota_exhausted",
                "rejected session/continue must not clear pause_reason: {read}"
            );
        }
    }
}

#[tokio::test]
async fn compact_with_wake_input_across_kill_starts_no_wake_turn() {
    use loom_app_server::WakeInput;
    use std::sync::atomic::AtomicUsize;

    type WakerSlot = Arc<std::sync::Mutex<Option<Arc<dyn Fn() + Send + Sync>>>>;

    struct WakeKillBackend {
        session_id: String,
        store: Arc<dyn SessionStore>,
        killed: Arc<AtomicBool>,
        turn_runs: Arc<AtomicUsize>,
        settled_started: Arc<Notify>,
        settled_release: Arc<Notify>,
        waker: WakerSlot,
        wake_inputs: Arc<std::sync::Mutex<Vec<WakeInput>>>,
    }

    #[async_trait]
    impl SessionBackend for WakeKillBackend {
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
        fn set_wake_notifier(&mut self, notifier: Arc<dyn Fn() + Send + Sync>) {
            *self.waker.lock().unwrap() = Some(notifier);
        }
        fn take_wake_inputs(&mut self) -> Vec<WakeInput> {
            std::mem::take(&mut *self.wake_inputs.lock().unwrap())
        }
        fn is_killed(&self) -> bool {
            self.killed.load(Ordering::SeqCst)
        }
        async fn run_turn(
            &mut self,
            _input: AgentInput,
            _cancel: CancellationToken,
            _on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
        ) -> Result<AgentEndReason, LoomError> {
            self.turn_runs.fetch_add(1, Ordering::SeqCst);
            Ok(AgentEndReason::Completed)
        }
        async fn notify_settled(
            &mut self,
            _reason: Option<AgentEndReason>,
            _error: Option<LoomError>,
        ) {
            self.settled_started.notify_one();
            self.settled_release.notified().await;
            self.wake_inputs
                .lock()
                .unwrap()
                .push(WakeInput::new(AgentInput::text("late-wake")));
            self.killed.store(true, Ordering::SeqCst);
            if let Some(notify) = self.waker.lock().unwrap().clone() {
                notify();
            }
        }
        async fn compact(&mut self, _cancel: CancellationToken) -> Result<bool, LoomError> {
            Ok(false)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    let killed = Arc::new(AtomicBool::new(false));
    let turn_runs = Arc::new(AtomicUsize::new(0));
    let settled_started = Arc::new(Notify::new());
    let settled_release = Arc::new(Notify::new());
    let waker = Arc::new(std::sync::Mutex::new(None));
    let wake_inputs = Arc::new(std::sync::Mutex::new(Vec::new()));

    let store_ref = store.clone();
    let killed_ref = killed.clone();
    let turn_runs_ref = turn_runs.clone();
    let started_ref = settled_started.clone();
    let release_ref = settled_release.clone();
    let waker_ref = waker.clone();
    let wake_inputs_ref = wake_inputs.clone();
    let factory: BackendFactory = Arc::new(move |req: BackendRequest| {
        let id = req
            .session_id
            .unwrap_or_else(|| store_ref.create().unwrap().id);
        Ok(Box::new(WakeKillBackend {
            session_id: id,
            store: store_ref.clone(),
            killed: killed_ref.clone(),
            turn_runs: turn_runs_ref.clone(),
            settled_started: started_ref.clone(),
            settled_release: release_ref.clone(),
            waker: waker_ref.clone(),
            wake_inputs: wake_inputs_ref.clone(),
        }))
    });
    let config = ServerConfig::new(Arc::new(MemoryBlobStore::default())).with_store(store);
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (sr, sw) = tokio::io::split(server_io);
    let _handle = tokio::spawn(serve(sr, sw, config, factory));
    let mut client = TestClient::new(client_io);
    client.initialize().await;

    let session_id = client.call(methods::SESSION_CREATE, json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let _ = client
        .call(
            methods::SESSION_PROMPT,
            json!({
                "session_id": session_id,
                "content": [{ "type": "text", "text": "trigger settled" }],
                "streaming_behavior": "follow_up"
            }),
        )
        .await;
    tokio::time::timeout(Duration::from_secs(5), settled_started.notified())
        .await
        .expect("notify_settled started");
    let _ = client.until_agent_end().await;

    let req = json!({
        "jsonrpc": "2.0",
        "id": 100,
        "method": methods::SESSION_COMPACT,
        "params": { "session_id": session_id },
    });
    client.send_line(&req.to_string()).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    settled_release.notify_one();

    let err = loop {
        let msg = client.read_raw().await;
        if msg.get("id") == Some(&json!(100)) {
            break msg["error"].clone();
        }
    };
    assert_eq!(err["code"], -32003);
    assert_eq!(err["data"]["details"]["reason"], "session_killed");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        turn_runs.load(Ordering::SeqCst),
        1,
        "wake input queued during kill transition must not start a second turn"
    );
}
