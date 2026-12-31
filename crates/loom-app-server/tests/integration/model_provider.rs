use std::sync::{Arc, Mutex};

use crate::common::{MemoryBlobStore, TestClient, create_session};
use async_trait::async_trait;
use loom_app_server::{
    BackendFactory, BackendRequest, ModelSwitchHandle, ModelSwitchOutcome, ServerConfig,
    SessionBackend, SteerSink, serve,
};
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, ErrorKind, LoomError,
    PermissionBroker,
};
use loom_protocol::methods;
use loom_session::{FileSessionStore, SessionStore};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::task::JoinHandle;

struct NullSteer;

impl SteerSink for NullSteer {
    fn steer(&self, _input: AgentInput) -> bool {
        true
    }
}

struct ProviderAwareSwitch {
    model: Arc<Mutex<Option<String>>>,
    provider: Arc<Mutex<Option<String>>>,
}

impl ModelSwitchHandle for ProviderAwareSwitch {
    fn request_model_switch(&self, model: &str) -> Result<ModelSwitchOutcome, LoomError> {
        self.request_model_switch_with_provider(model, None)
    }

    fn request_model_switch_with_provider(
        &self,
        model: &str,
        provider: Option<&str>,
    ) -> Result<ModelSwitchOutcome, LoomError> {
        *self.model.lock().unwrap() = Some(model.to_string());
        *self.provider.lock().unwrap() = provider.map(str::to_string);
        Ok(ModelSwitchOutcome::Queued {
            model: model.to_string(),
            provider: provider.map(str::to_string),
        })
    }
}

struct ProviderAwareBackend {
    session_id: String,
    store: Arc<dyn SessionStore>,
    model: Arc<Mutex<Option<String>>>,
    provider: Arc<Mutex<Option<String>>>,
    supports_explicit_provider: bool,
    hold_turn: Option<Arc<tokio::sync::Notify>>,
    turn_started: Option<Arc<tokio::sync::Notify>>,
}

#[async_trait]
impl SessionBackend for ProviderAwareBackend {
    fn session_id(&self) -> String {
        self.session_id.clone()
    }

    fn model(&self) -> Option<String> {
        self.model.lock().unwrap().clone()
    }

    fn provider(&self) -> Option<String> {
        self.provider.lock().unwrap().clone()
    }

    fn store(&self) -> Arc<dyn SessionStore> {
        self.store.clone()
    }

    fn set_permission_broker(&mut self, _broker: Option<Arc<dyn PermissionBroker>>) {}

    fn steering_handle(&self) -> Box<dyn SteerSink> {
        Box::new(NullSteer)
    }

    fn model_switch_handle(&self) -> Option<Arc<dyn ModelSwitchHandle>> {
        self.supports_explicit_provider.then(|| {
            Arc::new(ProviderAwareSwitch {
                model: self.model.clone(),
                provider: self.provider.clone(),
            }) as Arc<dyn ModelSwitchHandle>
        })
    }

    async fn run_turn(
        &mut self,
        _input: AgentInput,
        cancel: CancellationToken,
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        on_event(&AgentEvent::AgentStart);
        if let Some(started) = &self.turn_started {
            started.notify_one();
        }
        if let Some(hold) = &self.hold_turn {
            tokio::select! {
                _ = hold.notified() => {}
                _ = cancel.cancelled() => {}
            }
        }
        on_event(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed,
        });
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
impl loom_app_server::ControlFacet for ProviderAwareBackend {
    async fn set_model(&mut self, model: &str) -> Result<(), LoomError> {
        *self.model.lock().unwrap() = Some(model.to_string());
        *self.provider.lock().unwrap() = None;
        Ok(())
    }

    async fn set_model_with_provider(
        &mut self,
        model: &str,
        provider: Option<&str>,
    ) -> Result<(), LoomError> {
        if !self.supports_explicit_provider {
            return match provider {
                None => self.set_model(model).await,
                Some(_) => Err(LoomError::new(
                    ErrorKind::InvalidRequest,
                    "backend does not support explicit provider selection",
                )),
            };
        }
        *self.model.lock().unwrap() = Some(model.to_string());
        *self.provider.lock().unwrap() = provider.map(str::to_string);
        Ok(())
    }
}

fn spawn(factory: BackendFactory) -> (TestClient, JoinHandle<Result<(), LoomError>>) {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (server_read, server_write) = tokio::io::split(server_io);
    let config = ServerConfig::new(Arc::new(MemoryBlobStore::default()));
    let handle = tokio::spawn(serve(server_read, server_write, config, factory));
    (TestClient::new(client_io), handle)
}

#[tokio::test]
async fn set_model_routes_explicit_provider_for_idle_and_running_sessions() {
    let _tmp = TempDir::new().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(_tmp.path().to_path_buf()));
    let turn_started = Arc::new(tokio::sync::Notify::new());
    let hold_turn = Arc::new(tokio::sync::Notify::new());
    let started_for_factory = turn_started.clone();
    let hold_for_factory = hold_turn.clone();
    let factory: BackendFactory = Arc::new(move |req: BackendRequest| {
        let session_id = match req.session_id {
            Some(id) => id,
            None => store.create()?.id,
        };
        Ok(Box::new(ProviderAwareBackend {
            session_id,
            store: store.clone(),
            model: Arc::new(Mutex::new(Some("shared".to_string()))),
            provider: Arc::new(Mutex::new(Some("prov-a".to_string()))),
            supports_explicit_provider: true,
            hold_turn: Some(hold_for_factory.clone()),
            turn_started: Some(started_for_factory.clone()),
        }))
    });
    let (mut client, _handle) = spawn(factory);
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    let initial = client
        .call(methods::SESSION_LOAD, json!({"session_id": session_id}))
        .await;
    assert_eq!(initial["snapshot"]["info"]["model"], "shared");
    assert_eq!(initial["snapshot"]["info"]["provider"], "prov-a");

    let blank = client
        .call_err(
            methods::SESSION_SET_MODEL,
            json!({"session_id": session_id, "model": "shared", "provider": "   "}),
        )
        .await;
    assert_eq!(blank["code"], loom_protocol::error_codes::INVALID_PARAMS);

    let idle_set = client
        .call(
            methods::SESSION_SET_MODEL,
            json!({"session_id": session_id, "model": "shared", "provider": "prov-b"}),
        )
        .await;
    assert_eq!(idle_set["model"], "shared");
    assert_eq!(idle_set["provider"], "prov-b");

    // Start a blocking turn and switch provider through the lock-free handle.
    let _ = client
        .call(
            methods::SESSION_PROMPT,
            json!({
                "session_id": session_id,
                "content": [{"type": "text", "text": "hold"}],
                "streaming_behavior": "follow_up"
            }),
        )
        .await;
    turn_started.notified().await;
    let queued = client
        .call(
            methods::SESSION_SET_MODEL,
            json!({"session_id": session_id, "model": "shared", "provider": "prov-c"}),
        )
        .await;
    assert_eq!(queued["model"], "shared");
    assert_eq!(queued["provider"], "prov-c");
    hold_turn.notify_one();
    let _ = client.until_agent_end().await;

    let loaded = client
        .call(methods::SESSION_LOAD, json!({"session_id": session_id}))
        .await;
    assert_eq!(loaded["snapshot"]["info"]["model"], "shared");
    assert_eq!(loaded["snapshot"]["info"]["provider"], "prov-c");
}

#[tokio::test]
async fn set_model_with_explicit_provider_fails_closed_when_unsupported() {
    let _tmp = TempDir::new().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(_tmp.path().to_path_buf()));
    let factory: BackendFactory = Arc::new(move |req: BackendRequest| {
        let session_id = match req.session_id {
            Some(id) => id,
            None => store.create()?.id,
        };
        Ok(Box::new(ProviderAwareBackend {
            session_id,
            store: store.clone(),
            model: Arc::new(Mutex::new(Some("m1".to_string()))),
            provider: Arc::new(Mutex::new(None)),
            supports_explicit_provider: false,
            hold_turn: None,
            turn_started: None,
        }))
    });
    let (mut client, _handle) = spawn(factory);
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    let err: Value = client
        .call_err(
            methods::SESSION_SET_MODEL,
            json!({"session_id": session_id, "model": "m1", "provider": "prov-b"}),
        )
        .await;
    assert!(
        err["message"]
            .as_str()
            .unwrap_or("")
            .contains("explicit provider"),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn session_read_cold_snapshot_populates_provider_from_model_change() {
    let dir = TempDir::new().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path().to_path_buf()));
    let session = store.create().unwrap();
    let session_id = session.id.clone();
    store
        .append(
            &session_id,
            loom_session::EntryKind::ModelChange {
                model: "shared-model".to_string(),
                provider: Some("prov-b".to_string()),
            },
        )
        .unwrap();

    let store_for_factory = store.clone();
    let factory: BackendFactory = Arc::new(move |req: BackendRequest| {
        let id = req
            .session_id
            .unwrap_or_else(|| store_for_factory.create().unwrap().id);
        Ok(Box::new(ProviderAwareBackend {
            session_id: id,
            store: store_for_factory.clone(),
            model: Arc::new(Mutex::new(Some("shared-model".to_string()))),
            provider: Arc::new(Mutex::new(Some("prov-b".to_string()))),
            supports_explicit_provider: true,
            hold_turn: None,
            turn_started: None,
        }))
    });
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (server_read, server_write) = tokio::io::split(server_io);
    let config = ServerConfig::new(Arc::new(MemoryBlobStore::default())).with_store(store.clone());
    let _handle = tokio::spawn(serve(server_read, server_write, config, factory));
    let mut client = TestClient::new(client_io);
    client.initialize().await;

    let read = client
        .call(methods::SESSION_READ, json!({ "session_id": session_id }))
        .await;
    assert_eq!(read["snapshot"]["info"]["model"], "shared-model");
    assert_eq!(read["snapshot"]["info"]["provider"], "prov-b");

    // A later ModelChange without provider must not leak the older provider.
    store
        .append(
            &session_id,
            loom_session::EntryKind::ModelChange {
                model: "other-model".to_string(),
                provider: None,
            },
        )
        .unwrap();
    let read_after = client
        .call(methods::SESSION_READ, json!({ "session_id": session_id }))
        .await;
    assert_eq!(read_after["snapshot"]["info"]["model"], "other-model");
    assert!(
        read_after["snapshot"]["info"].get("provider").is_none(),
        "expected provider absent after provider-less ModelChange, got {}",
        read_after["snapshot"]["info"]
    );
}

#[tokio::test]
async fn turn_end_info_merge_clears_stale_provider_when_model_changes_without_provider() {
    struct SwitchingTurnBackend {
        session_id: String,
        store: Arc<dyn SessionStore>,
        model: Option<String>,
        provider: Option<String>,
    }

    #[async_trait]
    impl SessionBackend for SwitchingTurnBackend {
        fn session_id(&self) -> String {
            self.session_id.clone()
        }
        fn model(&self) -> Option<String> {
            self.model.clone()
        }
        fn provider(&self) -> Option<String> {
            self.provider.clone()
        }
        fn store(&self) -> Arc<dyn SessionStore> {
            self.store.clone()
        }
        fn set_permission_broker(&mut self, _broker: Option<Arc<dyn PermissionBroker>>) {}
        fn steering_handle(&self) -> Box<dyn SteerSink> {
            Box::new(NullSteer)
        }
        fn session_info(&self) -> loom_protocol::SessionInfo {
            if self.provider.is_none() && self.model.as_deref() == Some("compacted") {
                return loom_protocol::SessionInfo::default();
            }
            let mut info = loom_protocol::SessionInfo::default();
            info.model = self.model.clone();
            info.provider = self.provider.clone();
            info
        }
        async fn compact(&mut self, _cancel: CancellationToken) -> Result<bool, LoomError> {
            self.model = Some("compacted".to_string());
            self.provider = None;
            Ok(false)
        }
        async fn run_turn(
            &mut self,
            _input: AgentInput,
            _cancel: CancellationToken,
            on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
        ) -> Result<AgentEndReason, LoomError> {
            on_event(&AgentEvent::AgentStart);
            self.model = Some("next-model".to_string());
            self.provider = None;
            on_event(&AgentEvent::AgentEnd {
                reason: AgentEndReason::Completed,
            });
            Ok(AgentEndReason::Completed)
        }
    }

    let dir = TempDir::new().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path().to_path_buf()));
    let factory: BackendFactory = Arc::new(move |req: BackendRequest| {
        let session_id = req.session_id.unwrap_or_else(|| store.create().unwrap().id);
        Ok(Box::new(SwitchingTurnBackend {
            session_id,
            store: store.clone(),
            model: Some("initial-model".to_string()),
            provider: Some("prov-a".to_string()),
        }))
    });
    let (mut client, _handle) = spawn(factory);
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    let _ = client
        .call(
            methods::SESSION_PROMPT,
            json!({
                "session_id": session_id,
                "content": [{"type": "text", "text": "switch"}],
                "streaming_behavior": "follow_up"
            }),
        )
        .await;
    let _ = client.until_agent_end().await;

    let loaded = client
        .call(methods::SESSION_LOAD, json!({"session_id": session_id}))
        .await;
    assert_eq!(loaded["snapshot"]["info"]["model"], "next-model");
    assert!(
        loaded["snapshot"]["info"].get("provider").is_none(),
        "stale provider leaked across model change at end of turn: {}",
        loaded["snapshot"]["info"]
    );

    // Run a subsequent compact returning an empty SessionInfo so
    // merge_runtime_info_identity reads state.model / state.provider.
    // Without clearing state.provider at turn end, prov-a leaks back in here.
    let _ = client
        .call(methods::SESSION_COMPACT, json!({"session_id": session_id}))
        .await;
    let after_compact = client
        .call(methods::SESSION_LOAD, json!({"session_id": session_id}))
        .await;
    assert_eq!(after_compact["snapshot"]["info"]["model"], "next-model");
    assert!(
        after_compact["snapshot"]["info"].get("provider").is_none(),
        "stale state.provider leaked into post-compact info: {}",
        after_compact["snapshot"]["info"]
    );
}

struct LockFreeWindowBackend {
    session_id: String,
    store: Arc<dyn SessionStore>,
    model: Arc<Mutex<String>>,
    window: Arc<Mutex<u64>>,
    pause_reason: Arc<Mutex<Option<String>>>,
    hold_turn: Option<Arc<tokio::sync::Notify>>,
    turn_started: Option<Arc<tokio::sync::Notify>>,
    apply_immediately: bool,
}

struct LockFreeWindowHandle {
    model: Arc<Mutex<String>>,
    window: Arc<Mutex<u64>>,
    apply_immediately: bool,
}

impl ModelSwitchHandle for LockFreeWindowHandle {
    fn request_model_switch(&self, model: &str) -> Result<ModelSwitchOutcome, LoomError> {
        self.request_model_switch_with_provider(model, None)
    }

    fn request_model_switch_with_provider(
        &self,
        model: &str,
        _provider: Option<&str>,
    ) -> Result<ModelSwitchOutcome, LoomError> {
        if self.apply_immediately {
            *self.model.lock().unwrap() = model.to_string();
            *self.window.lock().unwrap() = 1_000_000;
            Ok(ModelSwitchOutcome::Applied {
                model: model.to_string(),
                provider: None,
                woke_paused: false,
            })
        } else {
            Ok(ModelSwitchOutcome::Queued {
                model: model.to_string(),
                provider: None,
            })
        }
    }
}

#[async_trait]
impl SessionBackend for LockFreeWindowBackend {
    fn session_id(&self) -> String {
        self.session_id.clone()
    }

    fn model(&self) -> Option<String> {
        Some(self.model.lock().unwrap().clone())
    }

    fn store(&self) -> Arc<dyn SessionStore> {
        self.store.clone()
    }

    fn pause_reason(&self) -> Option<String> {
        self.pause_reason.lock().unwrap().clone()
    }

    fn context_window(&self) -> Option<u64> {
        Some(*self.window.lock().unwrap())
    }

    fn context_usage(&self) -> Option<loom_protocol::ContextUsage> {
        let window = *self.window.lock().unwrap();
        Some(loom_protocol::ContextUsage {
            prompt_tokens: 10_000,
            context_window: window,
            ..Default::default()
        })
    }

    fn set_permission_broker(&mut self, _broker: Option<Arc<dyn PermissionBroker>>) {}

    fn steering_handle(&self) -> Box<dyn SteerSink> {
        Box::new(NullSteer)
    }

    fn model_switch_handle(&self) -> Option<Arc<dyn ModelSwitchHandle>> {
        Some(Arc::new(LockFreeWindowHandle {
            model: self.model.clone(),
            window: self.window.clone(),
            apply_immediately: self.apply_immediately,
        }))
    }

    async fn run_turn(
        &mut self,
        _input: AgentInput,
        cancel: CancellationToken,
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        on_event(&AgentEvent::AgentStart);
        if let Some(started) = &self.turn_started {
            started.notify_one();
        }
        if let Some(hold) = &self.hold_turn {
            tokio::select! {
                _ = hold.notified() => {}
                _ = cancel.cancelled() => {}
            }
        }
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
async fn queued_lock_free_model_switch_does_not_replace_active_model_before_boundary() {
    let tmp = TempDir::new().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(tmp.path().to_path_buf()));
    let turn_started = Arc::new(tokio::sync::Notify::new());
    let hold_turn = Arc::new(tokio::sync::Notify::new());
    let started_for_factory = turn_started.clone();
    let hold_for_factory = hold_turn.clone();
    let factory: BackendFactory = Arc::new(move |req: BackendRequest| {
        let session_id = match req.session_id {
            Some(id) => id,
            None => store.create()?.id,
        };
        Ok(Box::new(LockFreeWindowBackend {
            session_id,
            store: store.clone(),
            model: Arc::new(Mutex::new("m1".to_string())),
            window: Arc::new(Mutex::new(200_000)),
            pause_reason: Arc::new(Mutex::new(None)),
            hold_turn: Some(hold_for_factory.clone()),
            turn_started: Some(started_for_factory.clone()),
            apply_immediately: false,
        }))
    });
    let (mut client, _handle) = spawn(factory);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    let _ = client
        .call(
            methods::SESSION_PROMPT,
            json!({
                "session_id": session_id,
                "content": [{"type": "text", "text": "hold"}],
                "streaming_behavior": "follow_up"
            }),
        )
        .await;
    turn_started.notified().await;

    let switched = client
        .call(
            methods::SESSION_SET_MODEL,
            json!({"session_id": session_id, "model": "m2"}),
        )
        .await;
    assert_eq!(switched["model"], "m2");

    let loaded = client
        .call(methods::SESSION_LOAD, json!({"session_id": session_id}))
        .await;
    assert_eq!(
        loaded["snapshot"]["info"]["model"], "m1",
        "queued switch must not report the pending model as the active model: {loaded}"
    );
    assert_eq!(
        loaded["snapshot"]["info"]["context"]["context_window"], 200_000,
        "context window must stay aligned with active model while turn runs: {loaded}"
    );

    hold_turn.notify_one();
    let _ = client.until_agent_end().await;
}

#[tokio::test]
async fn applied_lock_free_model_switch_refreshes_context_window_and_info() {
    let tmp = TempDir::new().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(tmp.path().to_path_buf()));
    let factory: BackendFactory = Arc::new(move |req: BackendRequest| {
        let session_id = match req.session_id {
            Some(id) => id,
            None => store.create()?.id,
        };
        Ok(Box::new(LockFreeWindowBackend {
            session_id,
            store: store.clone(),
            model: Arc::new(Mutex::new("m1".to_string())),
            window: Arc::new(Mutex::new(200_000)),
            pause_reason: Arc::new(Mutex::new(Some("quota_exceeded".to_string()))),
            hold_turn: None,
            turn_started: None,
            apply_immediately: true,
        }))
    });
    let (mut client, _handle) = spawn(factory);
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    let switched = client
        .call(
            methods::SESSION_SET_MODEL,
            json!({"session_id": session_id, "model": "m2"}),
        )
        .await;
    assert_eq!(switched["model"], "m2");

    let loaded = client
        .call(methods::SESSION_LOAD, json!({"session_id": session_id}))
        .await;
    assert_eq!(loaded["snapshot"]["info"]["model"], "m2", "{loaded}");
    assert_eq!(
        loaded["snapshot"]["info"]["context"]["context_window"], 1_000_000,
        "applied lock-free switch must refresh info.context.context_window: {loaded}"
    );
}
