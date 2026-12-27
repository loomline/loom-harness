mod common;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use common::{MemoryBlobStore, TestClient, create_session};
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

    async fn compact(&mut self) -> Result<bool, LoomError> {
        Ok(false)
    }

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
