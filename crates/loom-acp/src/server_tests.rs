use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::json;
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinSet;

use super::*;
use crate::protocol::{PermissionOption, PermissionOptionKind, PermissionToolCall};

struct RecordingPermissionBackend {
    resolved: Arc<Mutex<Vec<(String, RequestPermissionOutcome)>>>,
    resolved_notify: Arc<Notify>,
    prompt_entered: Arc<Notify>,
    release_prompt: Arc<Notify>,
}

impl RecordingPermissionBackend {
    fn new() -> Self {
        Self {
            resolved: Arc::new(Mutex::new(Vec::new())),
            resolved_notify: Arc::new(Notify::new()),
            prompt_entered: Arc::new(Notify::new()),
            release_prompt: Arc::new(Notify::new()),
        }
    }
}

#[async_trait]
impl AcpBackend for RecordingPermissionBackend {
    async fn create_session(&self, _cwd: &str) -> Result<String, AcpError> {
        Ok("s1".to_string())
    }

    async fn prompt(
        &self,
        _session_id: &str,
        _blocks: Vec<crate::protocol::AcpPromptBlock>,
        _events: AcpEventSink,
    ) -> Result<AcpStopReason, AcpError> {
        self.prompt_entered.notify_one();
        self.release_prompt.notified().await;
        Ok(AcpStopReason::EndTurn)
    }

    async fn cancel(&self, _session_id: &str) -> Result<(), AcpError> {
        Ok(())
    }

    fn supports_permissions(&self) -> bool {
        true
    }

    async fn resolve_permission(
        &self,
        interaction_id: &str,
        outcome: RequestPermissionOutcome,
    ) -> Result<(), AcpError> {
        self.resolved
            .lock()
            .unwrap()
            .push((interaction_id.to_string(), outcome));
        self.resolved_notify.notify_one();
        Ok(())
    }
}

#[tokio::test]
async fn outbound_closed_permission_request_cancels_backend_and_clears_pending() {
    let backend = Arc::new(RecordingPermissionBackend::new());
    let (outbound, rx) = mpsc::unbounded_channel();
    let state = Arc::new(ServerState::new(
        backend.clone(),
        AcpServerConfig::default(),
        outbound,
    ));
    drop(rx);

    ServerState::emit_backend_event(
        &state,
        "s1",
        AcpEvent::PermissionRequest {
            interaction_id: "int-closed".to_string(),
            tool_call: PermissionToolCall::new("call-1", "run", None),
            options: vec![PermissionOption {
                option_id: "allow".to_string(),
                name: "Allow".to_string(),
                kind: PermissionOptionKind::AllowOnce,
            }],
        },
    );

    assert!(
        state.pending_permissions.lock().unwrap().is_empty(),
        "unsent permission request must not remain in pending_permissions"
    );
    tokio::time::timeout(Duration::from_secs(2), backend.resolved_notify.notified())
        .await
        .expect("backend.resolve_permission(Cancelled) must run when outbound is closed");
    let resolved = backend.resolved.lock().unwrap().clone();
    assert_eq!(
        resolved,
        vec![(
            "int-closed".to_string(),
            RequestPermissionOutcome::Cancelled
        )]
    );
}

#[tokio::test]
async fn prompt_publishes_active_token_before_checking_shutdown_flag() {
    let backend = Arc::new(RecordingPermissionBackend::new());
    let (outbound, _rx) = mpsc::unbounded_channel();
    let state = Arc::new(ServerState::new(
        backend.clone(),
        AcpServerConfig::default(),
        outbound,
    ));
    state.initialized.store(true, Ordering::SeqCst);
    let session = Arc::new(SessionState::new());
    assert!(state.insert_session("s1", session.clone()));

    // Hold prompt_lock so handle_session_prompt parks right before publishing
    // session.active and checking shutting_down.
    let prompt_guard = session.prompt_lock.lock().await;
    let state_task = state.clone();
    let prompt_task = tokio::spawn(async move {
        state_task
            .handle_session_prompt(Some(json!({
                "sessionId": "s1",
                "prompt": [{ "type": "text", "text": "hello" }]
            })))
            .await
    });
    tokio::task::yield_now().await;

    // Begin shutdown and sweep active tokens before releasing prompt_lock.
    state.begin_shutdown();
    state.cancel_all_tokens();
    let mut cancels = JoinSet::new();
    state.spawn_cancels(&mut cancels);
    drop(prompt_guard);

    let err = tokio::time::timeout(Duration::from_secs(2), prompt_task)
        .await
        .expect("prompt task completes")
        .unwrap()
        .expect_err("prompt admitted after shutdown must return invalid_state");
    assert_eq!(err.code(), crate::error::AcpError::invalid_state("").code());
    assert!(
        session.active_token().is_none(),
        "ActiveGuard must clear session.active when shutdown rejects the prompt"
    );

    // Also verify that an already-published token observed before shutdown is
    // cancelled by cancel_all_tokens.
    let state2 = Arc::new(ServerState::new(
        backend,
        AcpServerConfig::default(),
        mpsc::unbounded_channel().0,
    ));
    state2.initialized.store(true, Ordering::SeqCst);
    let session2 = Arc::new(SessionState::new());
    assert!(state2.insert_session("s2", session2.clone()));
    let state2_run = state2.clone();
    let prompt_task2 = tokio::spawn(async move {
        state2_run
            .handle_session_prompt(Some(json!({
                "sessionId": "s2",
                "prompt": [{ "type": "text", "text": "hello" }]
            })))
            .await
    });
    tokio::time::timeout(
        Duration::from_secs(2),
        state2.backend.prompt_entered.notified(),
    )
    .await
    .expect("prompt entered backend");
    let token = session2.active_token().expect("active token must be set");
    state2.begin_shutdown();
    state2.cancel_all_tokens();
    assert!(token.is_cancelled());
    state2.backend.release_prompt.notify_one();
    assert!(prompt_task2.await.unwrap().is_ok());
    assert!(session2.active_token().is_none());
}
