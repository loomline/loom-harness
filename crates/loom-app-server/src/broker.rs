use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use loom_core::{
    ErrorKind, InteractionResolution, LoomError, PendingInteraction, PermissionBroker,
    PermissionDecision, PermissionRequest, UserInputBroker, canonical_arguments_digest,
};
use loom_protocol::SessionEvent;
use loom_protocol::params::InteractionResolveParams;
use loom_protocol::results::InteractionResolveStatus;
use loom_session::EntryKind;
use tokio::sync::oneshot;
use uuid::Uuid;

use crate::error::is_session_not_found;
use crate::ownership::verify_interaction_correlation;
use crate::runtime::RuntimeShared;

/// Broker that turns permission and user-input requests into
/// `interaction_pending` notifications and waits for a client
/// `interaction/resolve`. Persisting the pending interaction happens before the
/// notification so a reconnect can recover; any persistence failure denies
/// (fail closed).
pub struct ProtocolPermissionBroker {
    shared: Arc<RuntimeShared>,
}

impl ProtocolPermissionBroker {
    pub fn new(shared: Arc<RuntimeShared>) -> Self {
        Self { shared }
    }
}

/// Maximum serialized byte size of tool arguments persisted into an ephemeral
/// `EntryKind::PendingInteraction` record or emitted on `interaction_pending`.
pub const MAX_PERSISTED_APPROVAL_ARG_BYTES: usize = 4096;

/// Redacts secrets and bounds serialized size for approval arguments persisted
/// in `EntryKind::PendingInteraction` and broadcast over the wire. Callers
/// must compute `argument_digest` from the real preflight arguments before
/// calling this helper.
pub fn sanitize_persisted_arguments(arguments: &serde_json::Value) -> serde_json::Value {
    let redacted = loom_core::redact_json(arguments);
    let Ok(serialized) = serde_json::to_string(&redacted) else {
        return serde_json::json!({
            "_truncated": true,
            "original_bytes": 0,
            "preview": "[unserializable arguments]",
        });
    };
    if serialized.len() <= MAX_PERSISTED_APPROVAL_ARG_BYTES {
        return redacted;
    }
    let marker_budget = 160;
    let preview_cap = MAX_PERSISTED_APPROVAL_ARG_BYTES.saturating_sub(marker_budget);
    let mut end = preview_cap.min(serialized.len());
    while end > 0 && !serialized.is_char_boundary(end) {
        end -= 1;
    }
    serde_json::json!({
        "_truncated": true,
        "original_bytes": serialized.len(),
        "preview": format!("{}...", &serialized[..end]),
    })
}

#[async_trait]
impl PermissionBroker for ProtocolPermissionBroker {
    async fn request_approval(&self, request: &PermissionRequest) -> PermissionDecision {
        let interaction_id = Uuid::new_v4().simple().to_string();
        let digest = if request.argument_digest.is_empty() {
            canonical_arguments_digest(&request.arguments)
        } else {
            request.argument_digest.clone()
        };
        let sanitized_args = sanitize_persisted_arguments(&request.arguments);
        let mut interaction = PendingInteraction::tool_approval(
            interaction_id.clone(),
            request.call_id.clone(),
            request.tool_name.clone(),
            sanitized_args,
            request.reason.as_ref().map(format_approval_reason_text),
        )
        .with_tool_annotations(request.annotations.clone())
        .with_session_id(&self.shared.session_id)
        .with_argument_digest(digest)
        .with_approval_mode(request.approval_mode)
        .with_execution_scope(
            request.execution_scope.clone(),
            request.execution_scope_label.clone(),
        )
        .with_suggestions(request.suggestions.clone());
        if let Some(parent_session_id) = self.shared.parent_session_id() {
            interaction = interaction.with_parent_session_id(parent_session_id);
        }
        if let Some(source_label) = self.shared.source_label() {
            interaction = interaction.with_source_label(source_label);
        }
        if let Some(reason) = request.reason.clone() {
            interaction = interaction.with_reason(reason);
        }
        if let Some(timeout) = self.shared.interaction_timeout {
            interaction = interaction.with_remaining_timeout_ms(timeout.as_millis() as u64);
        }
        let (tx, mut rx) = oneshot::channel();
        // Register the waiter and persist the pending entry under the
        // interaction lock so resolution paths cannot miss the waiter or
        // observe a resolution before the pending event.
        let interaction_lock = self.shared.interaction_lock.lock().await;
        if request.approval_mode == loom_core::ApprovalMode::UserOnce {
            interaction = interaction
                .with_scope_options(vec![loom_core::GrantScope::Once])
                .with_suggestions(Vec::new())
                .with_always_allow_unavailable_reason("Requires single-use human confirmation");
        } else if interaction.scope_options.is_empty() {
            let recorder = self.shared.state.lock().await.approval_recorder.clone();
            if let Some(recorder) = recorder {
                let plan = recorder.suggest_approval_scopes(request);
                if !plan.scope_options.is_empty() {
                    interaction = interaction.with_scope_options(plan.scope_options);
                }
                if !plan.suggestions.is_empty() {
                    interaction = interaction.with_suggestions(plan.suggestions);
                }
                if let Some(reason) = plan.always_allow_unavailable_reason {
                    interaction = interaction.with_always_allow_unavailable_reason(reason);
                }
            }
        }
        let deadline = self
            .shared
            .interaction_timeout
            .map(|timeout| Instant::now() + timeout);
        {
            let mut state = self.shared.state.lock().await;
            if request.approval_mode != loom_core::ApprovalMode::UserOnce
                && state
                    .remembered_approvals
                    .iter()
                    .any(|approval| approval.matches(request))
            {
                return PermissionDecision::allow();
            }
            let invocation_id = if !request.execution.invocation_id.is_empty() {
                request.execution.invocation_id.clone()
            } else if let Some(active) = state.active.as_ref() {
                active.turn_id.clone()
            } else {
                format!("inv-{interaction_id}")
            };
            let operation_id = if !request.operation_id.is_empty() {
                request.operation_id.clone()
            } else if let Some(op_id) = request
                .execution
                .operation_id
                .clone()
                .filter(|id| !id.trim().is_empty())
            {
                op_id
            } else if !request.call_id.trim().is_empty() {
                request.call_id.clone()
            } else {
                format!("op-{interaction_id}")
            };
            interaction = interaction.with_execution_correlation(
                Some(invocation_id),
                Some(operation_id),
                Some(1),
            );
            if let Some(deadline) = deadline {
                state
                    .interaction_deadlines
                    .insert(interaction_id.clone(), deadline);
            }
            state.waiters.insert(interaction_id.clone(), tx);
        }
        // Arm cleanup immediately after inserting into state so cancellation
        // during store persistence or `emit(InteractionPending).await` cannot
        // leak a waiter or deadline.
        let mut cleanup = PendingWaiterGuard::new(Arc::clone(&self.shared), interaction_id.clone());
        if let Err(error) = self.shared.store.append(
            &self.shared.session_id,
            EntryKind::PendingInteraction {
                interaction: interaction.clone(),
            },
        ) {
            let mut state = self.shared.state.lock().await;
            state.waiters.remove(&interaction_id);
            state.interaction_deadlines.remove(&interaction_id);
            cleanup.disarm();
            drop(state);
            drop(interaction_lock);
            return PermissionDecision::deny(format!(
                "failed to persist pending interaction: {error}"
            ));
        }
        self.shared
            .emit(SessionEvent::InteractionPending { interaction })
            .await;
        drop(interaction_lock);
        let decision = match deadline {
            Some(std_deadline) => {
                let tokio_deadline = tokio::time::Instant::from_std(std_deadline);
                match tokio::time::timeout_at(tokio_deadline, &mut rx).await {
                    Ok(Ok(decision)) => decision,
                    Ok(Err(_)) => PermissionDecision::deny("approval waiter dropped"),
                    Err(_) => {
                        let _guard = self.shared.interaction_lock.lock().await;
                        // If a concurrent resolver won the race right as the
                        // timer fired, honor that decision instead of expiring.
                        if let Ok(decision) = rx.try_recv() {
                            decision
                        } else {
                            let _ = take_waiter(&self.shared, &interaction_id).await;
                            let resolution =
                                InteractionResolution::denied(Some("timed_out".to_string()));
                            let _ = loom_session::resolve_interaction(
                                self.shared.store.as_ref(),
                                &self.shared.session_id,
                                &interaction_id,
                                resolution.clone(),
                            );
                            self.shared
                                .close_ui_prompt(&format!("interaction:{interaction_id}"))
                                .await;
                            self.shared
                                .emit(SessionEvent::InteractionResolved {
                                    interaction_id: interaction_id.clone(),
                                    resolution,
                                })
                                .await;
                            PermissionDecision::timed_out("approval request timed out")
                        }
                    }
                }
            }
            None => match rx.await {
                Ok(decision) => decision,
                Err(_) => PermissionDecision::deny("approval waiter dropped"),
            },
        };
        cleanup.disarm();
        decision
    }
}

#[async_trait]
impl UserInputBroker for ProtocolPermissionBroker {
    async fn request_user_input(&self, prompt: &str) -> Result<String, LoomError> {
        self.ask_user_input(prompt, &[]).await
    }

    async fn request_user_input_with_options(
        &self,
        prompt: &str,
        options: &[String],
    ) -> Result<String, LoomError> {
        self.ask_user_input(prompt, options).await
    }
}

impl ProtocolPermissionBroker {
    async fn ask_user_input(&self, prompt: &str, options: &[String]) -> Result<String, LoomError> {
        let interaction_id = Uuid::new_v4().simple().to_string();
        let mut interaction =
            PendingInteraction::user_input_with_options(interaction_id.clone(), prompt, options)
                .with_session_id(&self.shared.session_id);
        if let Some(parent_session_id) = self.shared.parent_session_id() {
            interaction = interaction.with_parent_session_id(parent_session_id);
        }
        if let Some(source_label) = self.shared.source_label() {
            interaction = interaction.with_source_label(source_label);
        }
        if let Some(timeout) = self.shared.interaction_timeout {
            interaction = interaction.with_remaining_timeout_ms(timeout.as_millis() as u64);
        }
        let (tx, mut rx) = oneshot::channel();
        // Register the waiter and persist the pending entry under the
        // interaction lock so resolution paths cannot miss the waiter or
        // observe a resolution before the pending event.
        let interaction_lock = self.shared.interaction_lock.lock().await;
        let deadline = self
            .shared
            .interaction_timeout
            .map(|timeout| Instant::now() + timeout);
        {
            let mut state = self.shared.state.lock().await;
            let invocation_id = state
                .active
                .as_ref()
                .map(|active| active.turn_id.clone())
                .unwrap_or_else(|| format!("inv-{interaction_id}"));
            let operation_id = format!("user-input-{interaction_id}");
            let argument_digest = canonical_arguments_digest(&serde_json::json!({
                "prompt": prompt,
                "options": options,
            }));
            interaction = interaction
                .with_execution_correlation(Some(invocation_id), Some(operation_id), Some(1))
                .with_argument_digest(argument_digest);
            if let Some(deadline) = deadline {
                state
                    .interaction_deadlines
                    .insert(interaction_id.clone(), deadline);
            }
            state.input_waiters.insert(interaction_id.clone(), tx);
        }
        // Arm cleanup immediately after inserting into state so cancellation
        // during store persistence or `emit(InteractionPending).await` cannot
        // leak a waiter or deadline.
        let mut cleanup = PendingWaiterGuard::new(Arc::clone(&self.shared), interaction_id.clone());
        if let Err(error) = self.shared.store.append(
            &self.shared.session_id,
            EntryKind::PendingInteraction {
                interaction: interaction.clone(),
            },
        ) {
            let mut state = self.shared.state.lock().await;
            state.input_waiters.remove(&interaction_id);
            state.interaction_deadlines.remove(&interaction_id);
            cleanup.disarm();
            drop(state);
            drop(interaction_lock);
            return Err(LoomError::new(
                ErrorKind::ToolError,
                format!("failed to persist pending interaction: {error}"),
            ));
        }
        self.shared
            .emit(SessionEvent::InteractionPending { interaction })
            .await;
        drop(interaction_lock);
        let result = match deadline {
            Some(std_deadline) => {
                let tokio_deadline = tokio::time::Instant::from_std(std_deadline);
                match tokio::time::timeout_at(tokio_deadline, &mut rx).await {
                    Ok(Ok(outcome)) => input_result_from_outcome(outcome),
                    Ok(Err(_)) => Err(LoomError::new(
                        ErrorKind::ToolError,
                        "user input waiter dropped",
                    )),
                    Err(_) => {
                        let _guard = self.shared.interaction_lock.lock().await;
                        if let Ok(outcome) = rx.try_recv() {
                            input_result_from_outcome(outcome)
                        } else {
                            let _ = take_waiter(&self.shared, &interaction_id).await;
                            let resolution =
                                InteractionResolution::denied(Some("timed_out".to_string()));
                            let _ = loom_session::resolve_interaction(
                                self.shared.store.as_ref(),
                                &self.shared.session_id,
                                &interaction_id,
                                resolution.clone(),
                            );
                            self.shared
                                .close_ui_prompt(&format!("interaction:{interaction_id}"))
                                .await;
                            self.shared
                                .emit(SessionEvent::InteractionResolved {
                                    interaction_id: interaction_id.clone(),
                                    resolution,
                                })
                                .await;
                            Err(LoomError::new(
                                ErrorKind::ApprovalTimeout,
                                "user input request timed out",
                            )
                            .with_retryable(false))
                        }
                    }
                }
            }
            None => match rx.await {
                Ok(outcome) => input_result_from_outcome(outcome),
                Err(_) => Err(LoomError::new(
                    ErrorKind::ToolError,
                    "user input waiter dropped",
                )),
            },
        };
        cleanup.disarm();
        result
    }
}

struct PendingWaiterGuard {
    shared: Arc<RuntimeShared>,
    interaction_id: String,
    armed: bool,
}

impl PendingWaiterGuard {
    fn new(shared: Arc<RuntimeShared>, interaction_id: String) -> Self {
        Self {
            shared,
            interaction_id,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PendingWaiterGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Ok(mut state) = self.shared.state.try_lock() {
            state.waiters.remove(&self.interaction_id);
            state.input_waiters.remove(&self.interaction_id);
            state.interaction_deadlines.remove(&self.interaction_id);
        }
    }
}

/// Outcome delivered to a waiting `UserInputBroker` call so expiration is
/// distinguished from explicit user rejection.
#[derive(Debug, Clone, PartialEq)]
pub enum InputWaiterOutcome {
    Resolved(InteractionResolution),
    TimedOut,
}

fn input_result_from_outcome(outcome: InputWaiterOutcome) -> Result<String, LoomError> {
    match outcome {
        InputWaiterOutcome::Resolved(resolution) => input_result_from_resolution(&resolution),
        InputWaiterOutcome::TimedOut => Err(LoomError::new(
            ErrorKind::ApprovalTimeout,
            "user input request timed out",
        )
        .with_retryable(false)),
    }
}

fn input_result_from_resolution(resolution: &InteractionResolution) -> Result<String, LoomError> {
    match resolution {
        InteractionResolution::Answered { answer } => Ok(answer.clone()),
        InteractionResolution::Denied { reason } => Err(LoomError::new(
            ErrorKind::UserRejected,
            reason
                .clone()
                .unwrap_or_else(|| "user input rejected by user".to_string()),
        )
        .with_retryable(false)),
        InteractionResolution::Approved { .. } | InteractionResolution::ApprovedAlways => Err(
            LoomError::new(ErrorKind::ToolError, "unexpected approval for user input"),
        ),
    }
}

fn format_approval_reason_text(reason: &loom_core::ApprovalReason) -> String {
    match reason {
        loom_core::ApprovalReason::PolicyRule { rule_id, source } => {
            format!("policy rule {rule_id} ({source})")
        }
        loom_core::ApprovalReason::PolicyMessage { detail } => detail.clone(),
        loom_core::ApprovalReason::DangerousCommand { detail } => {
            format!("dangerous command: {detail}")
        }
        loom_core::ApprovalReason::WorkdirOutsideWorkspace { workdir } => {
            format!("workdir outside workspace: {workdir}")
        }
        loom_core::ApprovalReason::ProtectedPath { path } => format!("protected path: {path}"),
        loom_core::ApprovalReason::HookAsk { source } => format!("hook ask ({source})"),
        loom_core::ApprovalReason::ToolRequested => "tool requested confirmation".to_string(),
        loom_core::ApprovalReason::HostPolicy => "host policy".to_string(),
    }
}

pub fn decision_from_resolution(resolution: &InteractionResolution) -> PermissionDecision {
    match resolution {
        InteractionResolution::Approved {
            grant_scope: Some(loom_core::GrantScope::Deny { rule }),
        } => PermissionDecision::user_rejected(
            rule.clone()
                .unwrap_or_else(|| "rejected by user".to_string()),
        ),
        InteractionResolution::Approved { .. } | InteractionResolution::ApprovedAlways => {
            PermissionDecision::allow()
        }
        InteractionResolution::Denied { reason } => PermissionDecision::user_rejected(
            reason
                .clone()
                .unwrap_or_else(|| "rejected by user".to_string()),
        ),
        InteractionResolution::Answered { .. } => {
            PermissionDecision::deny("unexpected answer for tool approval")
        }
    }
}

enum InteractionWaiter {
    Permission(oneshot::Sender<PermissionDecision>),
    Input(oneshot::Sender<InputWaiterOutcome>),
}

fn deny_waiter(waiter: Option<InteractionWaiter>, reason: &str) {
    match waiter {
        Some(InteractionWaiter::Permission(tx)) => {
            let _ = tx.send(PermissionDecision::deny(reason));
        }
        Some(InteractionWaiter::Input(tx)) => {
            let _ = tx.send(InputWaiterOutcome::Resolved(InteractionResolution::denied(
                Some(reason.to_string()),
            )));
        }
        None => {}
    }
}

/// Authoritatively resolves `params.interaction_id` on its owning runtime,
/// verifying supplied correlation fields (`invocation_id`, `operation_id`,
/// `attempt`, `argument_digest`) fail-closed before resolving.
pub async fn resolve_interaction_authoritative(
    shared: &Arc<RuntimeShared>,
    params: &InteractionResolveParams,
) -> Result<Option<InteractionResolveStatus>, LoomError> {
    let interaction_id = params.interaction_id.as_str();
    let resolution = params.resolution.clone();
    let _guard = shared.interaction_lock.lock().await;
    let session = match shared.store.load(&shared.session_id) {
        Ok(session) => session,
        Err(error) => {
            let waiter = take_waiter(shared, interaction_id).await;
            deny_waiter(waiter, "failed to load session");
            if is_session_not_found(&error) {
                return Ok(None);
            }
            return Err(error);
        }
    };
    let already_resolved = session.entries.iter().any(|entry| {
        matches!(
            &entry.kind,
            EntryKind::InteractionResolved { interaction_id: resolved_id, .. }
                if resolved_id == interaction_id
        )
    });
    let pending_interaction = loom_session::pending_ephemeral_interactions(&session)?
        .into_iter()
        .find(|interaction| interaction.id == interaction_id);
    let has_waiter = {
        let state = shared.state.lock().await;
        state.waiters.contains_key(interaction_id)
            || state.input_waiters.contains_key(interaction_id)
    };

    if pending_interaction.is_some() || has_waiter {
        let Some(pending_interaction) = pending_interaction else {
            // A waiter without a persisted pending interaction is unexpected;
            // fail closed instead of leaving the waiter hanging.
            let waiter = take_waiter(shared, interaction_id).await;
            deny_waiter(waiter, "interaction is not pending");
            if already_resolved {
                return Ok(Some(InteractionResolveStatus::AlreadyResolved));
            }
            return Ok(None);
        };
        if let Err(rpc_err) = verify_interaction_correlation(&pending_interaction, params) {
            return Err(LoomError::new(ErrorKind::InvalidRequest, rpc_err.message));
        }
        // Expire timed-out interactions cleanly before allowing resolution.
        let expired = {
            let state = shared.state.lock().await;
            state
                .interaction_deadlines
                .get(interaction_id)
                .is_some_and(|deadline| Instant::now() >= *deadline)
        };
        if expired {
            let waiter = take_waiter(shared, interaction_id).await;
            let resolution = InteractionResolution::denied(Some("timed_out".to_string()));
            let _ = loom_session::resolve_interaction(
                shared.store.as_ref(),
                &shared.session_id,
                interaction_id,
                resolution.clone(),
            );
            shared
                .close_ui_prompt(&format!("interaction:{interaction_id}"))
                .await;
            shared
                .emit(SessionEvent::InteractionResolved {
                    interaction_id: interaction_id.to_string(),
                    resolution,
                })
                .await;
            match waiter {
                Some(InteractionWaiter::Permission(tx)) => {
                    let _ = tx.send(PermissionDecision::timed_out("interaction timed out"));
                }
                Some(InteractionWaiter::Input(tx)) => {
                    let _ = tx.send(InputWaiterOutcome::TimedOut);
                }
                None => {}
            }
            return Err(LoomError::new(
                ErrorKind::ApprovalTimeout,
                format!("interaction {interaction_id} expired"),
            )
            .with_retryable(false));
        }
        let mut effective_resolution = resolution.clone();
        match &resolution {
            InteractionResolution::ApprovedAlways => {
                if !matches!(
                    pending_interaction.kind,
                    loom_core::InteractionKind::ToolApproval { .. }
                ) {
                    return Err(LoomError::new(
                        ErrorKind::InvalidRequest,
                        "approved_always is only valid for tool approvals",
                    ));
                }
                if shared.is_narrowed_child()
                    || pending_interaction.approval_mode == loom_core::ApprovalMode::UserOnce
                {
                    // Narrowed child sessions and UserOnce approvals never
                    // create reusable grants; clamp to a single-use approval.
                    effective_resolution = InteractionResolution::approved();
                } else {
                    let recorder = {
                        let state = shared.state.lock().await;
                        state.approval_recorder.clone()
                    };
                    let Some(recorder) = recorder else {
                        return Err(LoomError::new(
                            ErrorKind::InvalidRequest,
                            "backend does not support remembered approvals",
                        ));
                    };
                    let approval = recorder.remember_tool_approval(&pending_interaction)?;
                    let mut state = shared.state.lock().await;
                    state.remembered_approvals.push(approval);
                }
            }
            InteractionResolution::Approved {
                grant_scope: Some(scope),
            } => {
                if !matches!(
                    pending_interaction.kind,
                    loom_core::InteractionKind::ToolApproval { .. }
                ) {
                    return Err(LoomError::new(
                        ErrorKind::InvalidRequest,
                        "approval grant_scope is only valid for tool approvals",
                    ));
                }
                match scope {
                    loom_core::GrantScope::Once => {}
                    loom_core::GrantScope::Deny { rule } => {
                        effective_resolution = InteractionResolution::Denied {
                            reason: Some(
                                rule.clone().unwrap_or_else(|| "denied by user".to_string()),
                            ),
                        };
                    }
                    loom_core::GrantScope::Session { .. }
                    | loom_core::GrantScope::RuleAmendment { .. }
                    | loom_core::GrantScope::Persistent { .. } => {
                        if shared.is_narrowed_child()
                            || pending_interaction.approval_mode
                                == loom_core::ApprovalMode::UserOnce
                        {
                            effective_resolution = InteractionResolution::approved_with_scope(
                                loom_core::GrantScope::Once,
                            );
                        } else {
                            let recorder = {
                                let state = shared.state.lock().await;
                                state.approval_recorder.clone()
                            };
                            let Some(recorder) = recorder else {
                                return Err(LoomError::new(
                                    ErrorKind::InvalidRequest,
                                    "backend does not support remembered approvals",
                                ));
                            };
                            let approval = recorder
                                .remember_tool_approval_with_scope(&pending_interaction, scope)?;
                            let mut state = shared.state.lock().await;
                            state.remembered_approvals.push(approval);
                        }
                    }
                }
            }
            _ => {}
        }
        let waiter = take_waiter(shared, interaction_id).await;
        if let Err(error) = loom_session::resolve_interaction(
            shared.store.as_ref(),
            &shared.session_id,
            interaction_id,
            effective_resolution.clone(),
        ) {
            deny_waiter(waiter, "failed to resolve interaction");
            return Err(error);
        }
        shared
            .emit(SessionEvent::InteractionResolved {
                interaction_id: interaction_id.to_string(),
                resolution: effective_resolution.clone(),
            })
            .await;
        match waiter {
            Some(InteractionWaiter::Permission(tx)) => {
                let _ = tx.send(decision_from_resolution(&effective_resolution));
            }
            Some(InteractionWaiter::Input(tx)) => {
                let _ = tx.send(InputWaiterOutcome::Resolved(effective_resolution));
            }
            None => {}
        }
        return Ok(Some(InteractionResolveStatus::Resolved));
    }
    if already_resolved {
        return Ok(Some(InteractionResolveStatus::AlreadyResolved));
    }
    Ok(None)
}

async fn take_waiter(
    shared: &Arc<RuntimeShared>,
    interaction_id: &str,
) -> Option<InteractionWaiter> {
    let mut state = shared.state.lock().await;
    state.interaction_deadlines.remove(interaction_id);
    let permission = state.waiters.remove(interaction_id);
    let input = state.input_waiters.remove(interaction_id);
    permission
        .map(InteractionWaiter::Permission)
        .or_else(|| input.map(InteractionWaiter::Input))
}

/// Denies every pending interaction for a session (cancel, turn failure, or
/// shutdown), notifying waiters and emitting `interaction_resolved`.
pub async fn resolve_all_pending(
    shared: &Arc<RuntimeShared>,
    reason: &str,
) -> Result<(), LoomError> {
    let _guard = shared.interaction_lock.lock().await;
    let session = match shared.store.load(&shared.session_id) {
        Ok(session) => session,
        Err(error) => {
            deny_all_waiters(shared, reason).await;
            return Err(error);
        }
    };
    let pending = match loom_session::pending_ephemeral_interactions(&session) {
        Ok(pending) => pending,
        Err(error) => {
            deny_all_waiters(shared, reason).await;
            return Err(error);
        }
    };
    for interaction in pending {
        let resolution = InteractionResolution::denied(Some(reason.to_string()));
        let (permission_waiter, input_waiter) = {
            let mut state = shared.state.lock().await;
            state.interaction_deadlines.remove(&interaction.id);
            (
                state.waiters.remove(&interaction.id),
                state.input_waiters.remove(&interaction.id),
            )
        };
        let resolved = loom_session::resolve_interaction(
            shared.store.as_ref(),
            &shared.session_id,
            &interaction.id,
            resolution.clone(),
        );
        if let Err(_error) = resolved {
            // Already resolved through another path or store error: still
            // unblock the waiters and clear the UI prompt entry fail-closed.
            shared
                .close_ui_prompt(&format!("interaction:{}", interaction.id))
                .await;
            if let Some(tx) = permission_waiter {
                let _ = tx.send(PermissionDecision::deny(reason));
            }
            if let Some(tx) = input_waiter {
                let _ = tx.send(InputWaiterOutcome::Resolved(resolution));
            }
            continue;
        }
        shared
            .emit(SessionEvent::InteractionResolved {
                interaction_id: interaction.id.clone(),
                resolution: resolution.clone(),
            })
            .await;
        if let Some(tx) = permission_waiter {
            let _ = tx.send(PermissionDecision::deny(reason));
        }
        if let Some(tx) = input_waiter {
            let _ = tx.send(InputWaiterOutcome::Resolved(resolution));
        }
    }
    deny_all_waiters(shared, reason).await;
    Ok(())
}

/// Unblocks any waiter whose pending interaction was not found in the store so
/// shutdown paths never leave a waiter hanging, and clears matching
/// `interaction:<id>` UI prompt entries.
async fn deny_all_waiters(shared: &Arc<RuntimeShared>, reason: &str) {
    let (permission_waiters, input_waiters) = {
        let mut state = shared.state.lock().await;
        state.interaction_deadlines.clear();
        (
            std::mem::take(&mut state.waiters),
            std::mem::take(&mut state.input_waiters),
        )
    };
    let mut cleared_ids = Vec::with_capacity(permission_waiters.len() + input_waiters.len());
    for (id, tx) in permission_waiters {
        cleared_ids.push(id);
        let _ = tx.send(PermissionDecision::deny(reason));
    }
    for (id, tx) in input_waiters {
        cleared_ids.push(id);
        let _ = tx.send(InputWaiterOutcome::Resolved(InteractionResolution::denied(
            Some(reason.to_string()),
        )));
    }
    for id in cleared_ids {
        shared.close_ui_prompt(&format!("interaction:{id}")).await;
    }
}
