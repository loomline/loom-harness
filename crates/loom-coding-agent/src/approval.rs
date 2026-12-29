use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::{
    ErrorKind, InteractionResolution, LoomError, PendingInteraction, PermissionBroker,
    PermissionDecision, PermissionRequest, UserInputBroker,
};
use loom_session::{EntryKind, SessionStore, resolve_interaction};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

/// Resolves a pending interaction as cancelled if the request future is
/// dropped before it records a resolution (for example when a turn is
/// cancelled while the client is still deciding).
struct PendingInteractionGuard {
    store: Arc<dyn SessionStore>,
    session_id: String,
    interaction_id: String,
    armed: bool,
}

impl PendingInteractionGuard {
    fn new(store: Arc<dyn SessionStore>, session_id: String, interaction_id: String) -> Self {
        Self {
            store,
            session_id,
            interaction_id,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PendingInteractionGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = resolve_interaction(
                self.store.as_ref(),
                &self.session_id,
                &self.interaction_id,
                InteractionResolution::denied(Some("cancelled".to_string())),
            );
        }
    }
}

/// One approval prompt delivered from the broker to an interactive client.
pub struct ApprovalRequest {
    pub request: PermissionRequest,
    pub interaction_id: String,
    pub respond_to: oneshot::Sender<PermissionDecision>,
}

/// One user-input prompt delivered from the broker to an interactive client.
pub struct UserInputRequest {
    pub prompt: String,
    pub interaction_id: String,
    pub respond_to: oneshot::Sender<Result<String, String>>,
}

/// Permission broker that persists the pending interaction, forwards the
/// request to a UI channel, and persists the resolution. Every failure path
/// resolves as `Deny` (fail-closed).
pub struct ChannelPermissionBroker {
    store: Arc<dyn SessionStore>,
    session_id: Arc<Mutex<String>>,
    tx: mpsc::UnboundedSender<ApprovalRequest>,
}

impl ChannelPermissionBroker {
    pub fn new(
        store: Arc<dyn SessionStore>,
        session_id: Arc<Mutex<String>>,
    ) -> (Self, mpsc::UnboundedReceiver<ApprovalRequest>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (
            Self {
                store,
                session_id,
                tx,
            },
            rx,
        )
    }
}

#[async_trait]
impl PermissionBroker for ChannelPermissionBroker {
    async fn request_approval(&self, request: &PermissionRequest) -> PermissionDecision {
        let interaction_id = Uuid::new_v4().simple().to_string();
        let session_id = self
            .session_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let interaction = PendingInteraction::tool_approval(
            interaction_id.clone(),
            request.call_id.clone(),
            request.tool_name.clone(),
            request.arguments.clone(),
            None,
        )
        .with_tool_annotations(request.annotations.clone());
        if let Err(error) = self
            .store
            .append(&session_id, EntryKind::PendingInteraction { interaction })
        {
            return PermissionDecision::deny(format!(
                "failed to record pending interaction: {error}"
            ));
        }
        let mut guard = PendingInteractionGuard::new(
            self.store.clone(),
            session_id.clone(),
            interaction_id.clone(),
        );

        let (respond_to, response) = oneshot::channel();
        let approval = ApprovalRequest {
            request: request.clone(),
            interaction_id: interaction_id.clone(),
            respond_to,
        };
        let decision = if self.tx.send(approval).is_err() {
            PermissionDecision::deny("no approval client available")
        } else {
            match response.await {
                Ok(PermissionDecision::Allow) => PermissionDecision::Allow,
                // A broker cannot bounce an Ask back to the caller; fail closed.
                Ok(PermissionDecision::Ask { reason, .. }) => PermissionDecision::deny(reason),
                Ok(
                    decision @ (PermissionDecision::Deny { .. }
                    | PermissionDecision::UserRejected { .. }
                    | PermissionDecision::TimedOut { .. }),
                ) => decision,
                Err(_) => PermissionDecision::deny("approval client disconnected"),
            }
        };
        guard.disarm();

        let resolution = match &decision {
            PermissionDecision::Allow => InteractionResolution::approved(),
            PermissionDecision::Deny { reason }
            | PermissionDecision::UserRejected { reason }
            | PermissionDecision::TimedOut { reason }
            | PermissionDecision::Ask { reason, .. } => {
                InteractionResolution::denied(Some(reason.clone()))
            }
        };
        if let Err(error) = resolve_interaction(
            self.store.as_ref(),
            &session_id,
            &interaction_id,
            resolution,
        ) {
            return PermissionDecision::deny(format!(
                "failed to record interaction resolution: {error}"
            ));
        }
        decision
    }
}

/// User-input broker that persists the pending interaction, forwards the prompt
/// to a UI channel, and persists the answer or denial. Persistence failures and
/// a missing/disconnected client fail closed with `ErrorKind::ToolError` because
/// the request originates from a tool call.
pub struct ChannelUserInputBroker {
    store: Arc<dyn SessionStore>,
    session_id: Arc<Mutex<String>>,
    tx: mpsc::UnboundedSender<UserInputRequest>,
}

impl ChannelUserInputBroker {
    pub fn new(
        store: Arc<dyn SessionStore>,
        session_id: Arc<Mutex<String>>,
    ) -> (Self, mpsc::UnboundedReceiver<UserInputRequest>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (
            Self {
                store,
                session_id,
                tx,
            },
            rx,
        )
    }
}

#[async_trait]
impl UserInputBroker for ChannelUserInputBroker {
    async fn request_user_input(&self, prompt: &str) -> Result<String, LoomError> {
        let interaction_id = Uuid::new_v4().simple().to_string();
        let session_id = self
            .session_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let interaction = PendingInteraction::user_input(interaction_id.clone(), prompt);
        if let Err(error) = self
            .store
            .append(&session_id, EntryKind::PendingInteraction { interaction })
        {
            return Err(LoomError::new(
                ErrorKind::ToolError,
                format!("failed to record pending interaction: {error}"),
            ));
        }
        let mut guard = PendingInteractionGuard::new(
            self.store.clone(),
            session_id.clone(),
            interaction_id.clone(),
        );

        let (respond_to, response) = oneshot::channel();
        let request = UserInputRequest {
            prompt: prompt.to_string(),
            interaction_id: interaction_id.clone(),
            respond_to,
        };
        let outcome = if self.tx.send(request).is_err() {
            Err("no interactive client available".to_string())
        } else {
            match response.await {
                Ok(Ok(answer)) => Ok(answer),
                Ok(Err(reason)) => Err(reason),
                Err(_) => Err("interactive client disconnected".to_string()),
            }
        };
        guard.disarm();

        let resolution = match &outcome {
            Ok(answer) => InteractionResolution::answered(answer.clone()),
            Err(reason) => InteractionResolution::denied(Some(reason.clone())),
        };
        if let Err(error) = resolve_interaction(
            self.store.as_ref(),
            &session_id,
            &interaction_id,
            resolution,
        ) {
            return Err(LoomError::new(
                ErrorKind::ToolError,
                format!("failed to record interaction resolution: {error}"),
            ));
        }
        outcome.map_err(|reason| LoomError::new(ErrorKind::ToolError, reason))
    }
}
