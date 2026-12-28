mod common;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use common::{MemoryBlobStore, TestClient, TestEnv, spawn_server_with};
use loom_app_server::{
    BackendFactory, BackendRequest, ServerConfig, SessionBackend, SteerSink, serve,
};
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, ErrorKind, LoomError,
    PermissionBroker,
};
use loom_session::{
    EntryId, EntryKind, FileSessionStore, Session, SessionEntry, SessionStore, SessionSummary,
};
use serde_json::json;
use tempfile::TempDir;
use tokio::task::JoinHandle;

struct NullSteer;

impl SteerSink for NullSteer {
    fn steer(&self, _input: AgentInput) -> bool {
        true
    }
}

struct StubBackend {
    session_id: String,
    store: Arc<dyn SessionStore>,
    model: Option<String>,
}

#[async_trait]
impl SessionBackend for StubBackend {
    fn session_id(&self) -> String {
        self.session_id.clone()
    }

    fn model(&self) -> Option<String> {
        self.model.clone()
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
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        on_event(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed,
        });
        Ok(AgentEndReason::Completed)
    }

    async fn compact(&mut self, _cancel: CancellationToken) -> Result<bool, LoomError> {
        Ok(false)
    }
}

struct FailingStore {
    inner: FileSessionStore,
}

impl FailingStore {
    fn new(root: impl Into<std::path::PathBuf>) -> Self {
        Self {
            inner: FileSessionStore::new(root),
        }
    }
}

impl SessionStore for FailingStore {
    fn create(&self) -> Result<Session, LoomError> {
        self.inner.create()
    }

    fn load(&self, _id: &str) -> Result<Session, LoomError> {
        Err(LoomError::session("injected store load failure"))
    }

    fn list(&self) -> Result<Vec<SessionSummary>, LoomError> {
        Ok(Vec::new())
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
}

fn spawn(
    config: ServerConfig,
    factory: BackendFactory,
) -> (TestClient, JoinHandle<Result<(), LoomError>>) {
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let (server_read, server_write) = tokio::io::split(server_io);
    let handle =
        tokio::spawn(async move { serve(server_read, server_write, config, factory).await });
    (TestClient::new(client_io), handle)
}

fn blocking_factory(store: Arc<dyn SessionStore>) -> BackendFactory {
    Arc::new(move |request: BackendRequest| {
        let session_id = request
            .session_id
            .unwrap_or_else(|| "failing-session".to_string());
        Ok(Box::new(StubBackend {
            session_id,
            store: store.clone(),
            model: Some("stub-model".to_string()),
        }))
    })
}

#[tokio::test]
async fn journal_directory_failure_maps_to_storage_error() {
    let env = TestEnv::new(vec![]);
    let dir = TempDir::new().expect("tempdir");
    let journal_dir = dir.path().join("journal-file");
    std::fs::write(&journal_dir, "not a directory").unwrap();
    let config = env.server_config().with_journal_dir(journal_dir);
    let (mut client, _handle) = spawn_server_with(&env, config, 64 * 1024);
    client.initialize().await;

    let error = tokio::time::timeout(
        Duration::from_secs(5),
        client.call_err("session/create", json!({})),
    )
    .await
    .expect("session/create response");
    assert_eq!(error["code"], -32008, "{error}");
    assert!(
        error["data"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("journal"),
        "{error}"
    );
}

#[tokio::test]
async fn failing_store_load_maps_load_and_subscribe_to_storage_error() {
    let dir = TempDir::new().expect("tempdir");
    let store: Arc<dyn SessionStore> = Arc::new(FailingStore::new(dir.path()));
    let config = ServerConfig::new(Arc::new(MemoryBlobStore::default()));
    let (mut client, _handle) = spawn(config, blocking_factory(store));
    client.initialize().await;

    let load = tokio::time::timeout(
        Duration::from_secs(5),
        client.call_err("session/load", json!({"session_id": "failing-session"})),
    )
    .await
    .expect("session/load response");
    assert_eq!(load["code"], -32008, "{load}");
    assert_eq!(load["data"]["kind"], "session", "{load}");

    let subscribe = tokio::time::timeout(
        Duration::from_secs(5),
        client.call_err(
            "session/subscribe",
            json!({"session_id": "failing-session"}),
        ),
    )
    .await
    .expect("session/subscribe response");
    assert_eq!(subscribe["code"], -32008, "{subscribe}");
}

#[tokio::test]
async fn factory_store_and_missing_session_errors_keep_their_codes() {
    let dir = TempDir::new().expect("tempdir");
    let root = dir.path().join("sessions");

    let failing_factory: BackendFactory = Arc::new(|_| Err(LoomError::session("disk on fire")));
    let config = ServerConfig::new(Arc::new(MemoryBlobStore::default()));
    let (mut client, _handle) = spawn(config, failing_factory);
    client.initialize().await;
    let storage = client.call_err("session/create", json!({})).await;
    assert_eq!(storage["code"], -32008, "{storage}");
    assert_eq!(storage["data"]["message"], "disk on fire");
    assert_eq!(storage["data"]["kind"], "session");

    let internal_factory: BackendFactory =
        Arc::new(|_| Err(LoomError::new(ErrorKind::Internal, "backend exploded")));
    let config = ServerConfig::new(Arc::new(MemoryBlobStore::default()));
    let (mut internal_client, _handle) = spawn(config, internal_factory);
    internal_client.initialize().await;
    let internal = internal_client.call_err("session/create", json!({})).await;
    assert_eq!(internal["code"], -32603, "{internal}");
    assert_eq!(internal["data"]["kind"], "internal");

    let root_for_factory = root.clone();
    let missing_factory: BackendFactory = Arc::new(move |request: BackendRequest| {
        let store = Arc::new(FileSessionStore::new(root_for_factory.clone()));
        let session_id = match &request.session_id {
            Some(id) => {
                store.load(id)?;
                id.clone()
            }
            None => store.create()?.id,
        };
        Ok(Box::new(StubBackend {
            session_id,
            store,
            model: None,
        }))
    });
    let config = ServerConfig::new(Arc::new(MemoryBlobStore::default()));
    let (mut missing_client, _handle) = spawn(config, missing_factory);
    missing_client.initialize().await;
    let missing = missing_client
        .call_err("session/load", json!({"session_id": "missing-id"}))
        .await;
    assert_eq!(missing["code"], -32002, "{missing}");
}
