mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use common::{MemoryBlobStore, TestClient, prompt_params};
use loom_app_server::{
    BackendFactory, BackendRequest, ServerConfig, SessionBackend, SteerSink, serve,
};
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, ErrorKind, InteractionResolution,
    LoomError, PermissionBroker, PermissionDecision, PermissionMode, PermissionRequest,
    UserInputBroker,
};
use loom_protocol::SessionEvent;
use loom_protocol::params::InteractionResolveParams;
use loom_session::{FileSessionStore, SessionStore};
use serde_json::json;
use tempfile::TempDir;

struct NullSteer;

impl SteerSink for NullSteer {
    fn steer(&self, _input: AgentInput) -> bool {
        true
    }
}

#[derive(Clone, Copy)]
enum BrokerCheckMode {
    Approval,
    UserInput,
}

struct BrokerCheckBackend {
    session_id: String,
    store: Arc<dyn SessionStore>,
    broker: Option<Arc<dyn PermissionBroker>>,
    user_input: Option<Arc<dyn UserInputBroker>>,
    mode: BrokerCheckMode,
    observed_decision: Arc<Mutex<Option<PermissionDecision>>>,
    observed_input_err: Arc<Mutex<Option<ErrorKind>>>,
}

#[async_trait]
impl SessionBackend for BrokerCheckBackend {
    fn session_id(&self) -> String {
        self.session_id.clone()
    }

    fn model(&self) -> Option<String> {
        Some("m".to_string())
    }

    fn store(&self) -> Arc<dyn SessionStore> {
        self.store.clone()
    }

    fn set_permission_broker(&mut self, broker: Option<Arc<dyn PermissionBroker>>) {
        self.broker = broker;
    }

    fn set_user_input_broker(&mut self, broker: Option<Arc<dyn UserInputBroker>>) {
        self.user_input = broker;
    }

    fn steering_handle(&self) -> Box<dyn SteerSink> {
        Box::new(NullSteer)
    }

    async fn run_turn(
        &mut self,
        _input: AgentInput,
        _cancel: CancellationToken,
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        on_event(&AgentEvent::AgentStart);
        on_event(&AgentEvent::TurnStart { turn: 0 });
        match self.mode {
            BrokerCheckMode::Approval => {
                let broker = self.broker.clone().expect("broker installed");
                let req = PermissionRequest::new(
                    "call-1",
                    "write",
                    json!({ "path": "x" }),
                    PermissionMode::default(),
                    false,
                );
                let decision = broker.request_approval(&req).await;
                *self.observed_decision.lock().unwrap() = Some(decision);
            }
            BrokerCheckMode::UserInput => {
                let broker = self
                    .user_input
                    .clone()
                    .expect("user input broker installed");
                let err = broker
                    .request_user_input("confirm?")
                    .await
                    .expect_err("silent user input should time out");
                *self.observed_input_err.lock().unwrap() = Some(err.kind);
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

type SpawnCheckServerResult = (
    TempDir,
    TestClient,
    Arc<Mutex<Option<PermissionDecision>>>,
    Arc<Mutex<Option<ErrorKind>>>,
    tokio::task::JoinHandle<Result<(), LoomError>>,
);

fn spawn_check_server(mode: BrokerCheckMode, timeout: Duration) -> SpawnCheckServerResult {
    let dir = TempDir::new().unwrap();
    let root = dir.path().join("sessions");
    let observed_decision = Arc::new(Mutex::new(None));
    let observed_input_err = Arc::new(Mutex::new(None));
    let dec_cb = Arc::clone(&observed_decision);
    let err_cb = Arc::clone(&observed_input_err);
    let factory: BackendFactory = Arc::new(move |request: BackendRequest| {
        let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(root.clone()));
        let session_id = match &request.session_id {
            Some(id) => {
                store.load(id)?;
                id.clone()
            }
            None => store.create()?.id,
        };
        Ok(Box::new(BrokerCheckBackend {
            session_id,
            store,
            broker: None,
            user_input: None,
            mode,
            observed_decision: Arc::clone(&dec_cb),
            observed_input_err: Arc::clone(&err_cb),
        }))
    });
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (server_read, server_write) = tokio::io::split(server_io);
    let config =
        ServerConfig::new(Arc::new(MemoryBlobStore::default())).with_interaction_timeout(timeout);
    let handle =
        tokio::spawn(async move { serve(server_read, server_write, config, factory).await });
    (
        dir,
        TestClient::new(client_io),
        observed_decision,
        observed_input_err,
        handle,
    )
}

#[tokio::test]
async fn silent_approval_actively_expires_into_timed_out_and_cleans_up_ui_count() {
    let (_dir, mut client, observed_decision, _observed_input_err, server) =
        spawn_check_server(BrokerCheckMode::Approval, Duration::from_millis(80));
    client.initialize().await;
    let session_id = client.call("session/create", json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "go", "follow_up"),
        )
        .await;
    let events = tokio::time::timeout(
        Duration::from_secs(2),
        client.events_until(|params| matches!(params.event, SessionEvent::TurnEnd { .. })),
    )
    .await
    .expect("turn must finish actively without waiting for interaction/resolve");
    assert!(
        events
            .iter()
            .any(|params| matches!(params.event, SessionEvent::InteractionResolved { .. })),
        "expected InteractionResolved on timeout: {events:?}"
    );
    assert!(matches!(
        observed_decision.lock().unwrap().clone(),
        Some(PermissionDecision::TimedOut { .. })
    ));

    let read = client
        .call("session/read", json!({ "session_id": session_id }))
        .await;
    assert_eq!(
        read["snapshot"]
            .get("pending_ui_prompt_count")
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        0
    );

    drop(client);
    let _ = server.await;
}

#[tokio::test]
async fn explicit_denial_returns_user_rejected_decision() {
    let (_dir, mut client, observed_decision, _observed_input_err, server) =
        spawn_check_server(BrokerCheckMode::Approval, Duration::from_secs(5));
    client.initialize().await;
    let session_id = client.call("session/create", json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "go", "follow_up"),
        )
        .await;
    let events = client
        .events_until(|params| matches!(params.event, SessionEvent::InteractionPending { .. }))
        .await;
    let interaction = events
        .into_iter()
        .find_map(|params| match params.event {
            SessionEvent::InteractionPending { interaction } => Some(interaction),
            _ => None,
        })
        .expect("interaction_pending");
    let params = InteractionResolveParams {
        session_id: session_id.clone(),
        interaction_id: interaction.id,
        resolution: InteractionResolution::denied(Some("not now".to_string())),
        invocation_id: interaction.invocation_id.unwrap(),
        operation_id: interaction.operation_id.unwrap(),
        attempt: interaction.attempt.unwrap(),
        argument_digest: interaction.argument_digest.unwrap(),
    };
    let _ = client
        .call("interaction/resolve", serde_json::to_value(params).unwrap())
        .await;
    client
        .events_until(|params| matches!(params.event, SessionEvent::TurnEnd { .. }))
        .await;
    assert!(matches!(
        observed_decision.lock().unwrap().clone(),
        Some(PermissionDecision::UserRejected { ref reason }) if reason == "not now"
    ));

    drop(client);
    let _ = server.await;
}

#[tokio::test]
async fn silent_user_input_actively_expires_with_approval_timeout() {
    let (_dir, mut client, _observed_decision, observed_input_err, server) =
        spawn_check_server(BrokerCheckMode::UserInput, Duration::from_millis(80));
    client.initialize().await;
    let session_id = client.call("session/create", json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "go", "follow_up"),
        )
        .await;
    tokio::time::timeout(
        Duration::from_secs(2),
        client.events_until(|params| matches!(params.event, SessionEvent::TurnEnd { .. })),
    )
    .await
    .expect("user input turn must actively expire");
    assert_eq!(
        *observed_input_err.lock().unwrap(),
        Some(ErrorKind::ApprovalTimeout)
    );

    drop(client);
    let _ = server.await;
}

#[tokio::test]
async fn late_resolve_after_user_input_deadline_returns_approval_timeout() {
    use loom_app_server::broker::{InputWaiterOutcome, resolve_interaction_authoritative};
    use loom_app_server::runtime::RuntimeShared;
    use loom_core::PendingInteraction;
    use loom_session::EntryKind;
    use std::time::Instant;
    use tokio::sync::{mpsc, oneshot};

    let dir = TempDir::new().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path().join("sessions")));
    let session = store.create().unwrap();
    let (out_tx, _out_rx) = mpsc::channel(16);
    let shared = Arc::new(
        RuntimeShared::with_journal(session.id.clone(), store.clone(), out_tx, 64, None, None)
            .unwrap(),
    );
    let interaction_id = "ui-expired-1".to_string();
    let interaction = PendingInteraction::user_input(interaction_id.clone(), "confirm?")
        .with_session_id(&session.id)
        .with_execution_correlation(
            Some("inv-expired".into()),
            Some("op-expired".into()),
            Some(1),
        )
        .with_argument_digest("sha256:expired");
    store
        .append(&session.id, EntryKind::PendingInteraction { interaction })
        .unwrap();
    let (tx, rx) = oneshot::channel();
    {
        let mut state = shared.state.lock().await;
        state.input_waiters.insert(interaction_id.clone(), tx);
        state.interaction_deadlines.insert(
            interaction_id.clone(),
            Instant::now() - Duration::from_secs(1),
        );
    }

    let params = InteractionResolveParams {
        session_id: session.id.clone(),
        interaction_id,
        resolution: InteractionResolution::answered("yes"),
        invocation_id: "inv-expired".into(),
        operation_id: "op-expired".into(),
        attempt: 1,
        argument_digest: "sha256:expired".into(),
    };
    let err = resolve_interaction_authoritative(&shared, &params)
        .await
        .expect_err("expired user input resolution must fail");
    assert_eq!(err.kind, ErrorKind::ApprovalTimeout);
    assert!(!err.retryable);
    assert_eq!(rx.await.unwrap(), InputWaiterOutcome::TimedOut);
}
